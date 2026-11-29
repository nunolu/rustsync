//! IMAP access for mail data: mailboxes, message state, messages, flags.
//!
//! Each request opens its own logged-in session. Connection reuse comes with
//! the push phase, where sessions are long-lived.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::types::{Flag, NameAttribute};
use chrono::NaiveDate;
use futures_util::TryStreamExt as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::config::{ImapConfig, ImapSecurity};

/// Upper bound for connecting and logging in.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// A byte stream async-imap can run on (plain TCP or TLS).
pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + fmt::Debug> Stream for T {}

/// A logged-in IMAP session.
pub type Session = async_imap::Session<Box<dyn Stream>>;

/// Errors talking to the IMAP server.
#[derive(Debug)]
pub enum ImapError {
    /// Network or TLS failure.
    Io(std::io::Error),
    /// IMAP protocol error or a NO/BAD reply.
    Imap(async_imap::error::Error),
    /// Connecting or logging in took too long.
    Timeout,
    /// The server rejected the credentials.
    LoginRejected,
}

impl fmt::Display for ImapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IMAP I/O error: {e}"),
            Self::Imap(e) => write!(f, "IMAP error: {e}"),
            Self::Timeout => f.write_str("IMAP connection timed out"),
            Self::LoginRejected => f.write_str("IMAP login rejected"),
        }
    }
}

impl std::error::Error for ImapError {}

impl From<std::io::Error> for ImapError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<async_imap::error::Error> for ImapError {
    fn from(e: async_imap::error::Error) -> Self {
        Self::Imap(e)
    }
}

/// Opens IMAP sessions for users.
#[derive(Clone)]
pub struct ImapConnector {
    config: ImapConfig,
    tls: TlsConnector,
}

impl fmt::Debug for ImapConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapConnector")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ImapConnector {
    /// Creates a connector using the system's trusted root certificates.
    #[must_use]
    pub fn new(config: ImapConfig) -> Self {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            config,
            tls: TlsConnector::from(Arc::new(tls)),
        }
    }

    /// Connects and logs in.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on network failure, timeout or rejected login.
    pub async fn login(&self, user: &str, password: &str) -> Result<Session, ImapError> {
        timeout(CONNECT_TIMEOUT, self.login_inner(user, password))
            .await
            .map_err(|_| ImapError::Timeout)?
    }

    async fn login_inner(&self, user: &str, password: &str) -> Result<Session, ImapError> {
        let tcp = TcpStream::connect((self.config.host.as_str(), self.config.port())).await?;
        let stream: Box<dyn Stream> = match self.config.security {
            ImapSecurity::None => Box::new(tcp),
            ImapSecurity::Tls => Box::new(self.tls.connect(self.server_name()?, tcp).await?),
            ImapSecurity::Starttls => {
                let tcp = starttls(tcp).await?;
                Box::new(self.tls.connect(self.server_name()?, tcp).await?)
            }
        };
        let mut client = async_imap::Client::new(stream);
        if self.config.security != ImapSecurity::Starttls {
            // The greeting was already consumed before STARTTLS.
            client.read_response().await?;
        }
        client
            .login(user, password)
            .await
            .map_err(|(e, _)| match e {
                async_imap::error::Error::No(_) => ImapError::LoginRejected,
                other => ImapError::Imap(other),
            })
    }

    fn server_name(&self) -> Result<ServerName<'static>, ImapError> {
        ServerName::try_from(self.config.host.clone())
            .map_err(|e| ImapError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)))
    }
}

/// Boxed future returned by [`MailStore`] and [`MailSession`] methods.
pub type MailFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ImapError>> + Send + 'a>>;

/// Opens mail sessions, so handlers can be tested without a server.
pub trait MailStore: Send + Sync {
    /// Logs in as the user.
    fn open<'a>(&'a self, user: &'a str, password: &'a str)
    -> MailFuture<'a, Box<dyn MailSession>>;
}

/// Message flags ActiveSync cares about, as a bit set.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct Flags(pub u8);

impl Flags {
    /// `\Seen`
    pub const SEEN: u8 = 1;
    /// `\Flagged`
    pub const FLAGGED: u8 = 2;
    /// `\Answered`
    pub const ANSWERED: u8 = 4;
    /// `$Forwarded`
    pub const FORWARDED: u8 = 8;

    /// Whether all bits of `bit` are set.
    #[must_use]
    pub const fn has(self, bit: u8) -> bool {
        self.0 & bit == bit
    }

    fn from_imap<'a>(flags: impl Iterator<Item = Flag<'a>>) -> Self {
        let mut bits = 0;
        for f in flags {
            bits |= match f {
                Flag::Seen => Self::SEEN,
                Flag::Flagged => Self::FLAGGED,
                Flag::Answered => Self::ANSWERED,
                Flag::Custom(c) if c.eq_ignore_ascii_case("$Forwarded") => Self::FORWARDED,
                _ => 0,
            };
        }
        Self(bits)
    }
}

/// The messages of a mailbox, as far as a sync needs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderState {
    /// `UIDVALIDITY`; a change invalidates all UIDs.
    pub uid_validity: u32,
    /// Every UID in the mailbox.
    pub all: BTreeSet<u32>,
    /// Flags of the messages inside the sync window.
    pub window: BTreeMap<u32, Flags>,
}

/// One message as fetched from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawMessage {
    /// The message UID.
    pub uid: u32,
    /// Current flags.
    pub flags: Flags,
    /// `INTERNALDATE` as a Unix timestamp.
    pub internal_date: Option<i64>,
    /// The full RFC 5322 message.
    pub raw: Vec<u8>,
}

/// The outcome of [`MailSession::move_message`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Moved {
    /// The message does not exist.
    NotFound,
    /// Moved; the UID in the target, if it could be determined.
    To(Option<u32>),
}

/// A logged-in mail session.
pub trait MailSession: Send {
    /// Lists all mailboxes.
    fn mailboxes(&mut self) -> MailFuture<'_, Vec<Mailbox>>;

    /// Reads the UIDs of a mailbox and the flags of messages received on or
    /// after `since` (all messages when `None`).
    fn folder_state<'a>(
        &'a mut self,
        mailbox: &'a str,
        since: Option<NaiveDate>,
    ) -> MailFuture<'a, FolderState>;

    /// Fetches complete messages. UIDs that no longer exist are left out.
    fn fetch<'a>(
        &'a mut self,
        mailbox: &'a str,
        uids: &'a [u32],
    ) -> MailFuture<'a, Vec<RawMessage>>;

    /// Sets (`on`) or clears a flag bit ([`Flags::SEEN`] or [`Flags::FLAGGED`]).
    fn set_flag<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        bit: u8,
        on: bool,
    ) -> MailFuture<'a, ()>;

    /// Moves a message to `target`, or deletes it for good when `target` is
    /// `None`.
    fn remove<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        target: Option<&'a str>,
    ) -> MailFuture<'a, ()>;

    /// Moves a message to `target`.
    fn move_message<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        target: &'a str,
    ) -> MailFuture<'a, Moved>;

    /// Deletes every message in a mailbox (subfolders are kept).
    fn empty<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, ()>;

    /// Stores a message (APPEND) with the given [`Flags`] bits.
    fn append<'a>(
        &'a mut self,
        mailbox: &'a str,
        flags: Flags,
        raw: &'a [u8],
    ) -> MailFuture<'a, ()>;

    /// Ends the session (best effort).
    fn logout(self: Box<Self>) -> MailFuture<'static, ()>;
}

impl MailStore for ImapConnector {
    fn open<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
    ) -> MailFuture<'a, Box<dyn MailSession>> {
        Box::pin(async move {
            let session = self.login(user, password).await?;
            Ok(Box::new(ImapSession {
                session,
                selected: None,
            }) as Box<dyn MailSession>)
        })
    }
}

/// Longest time one IMAP command may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

async fn bounded<T>(f: impl Future<Output = Result<T, ImapError>>) -> Result<T, ImapError> {
    timeout(COMMAND_TIMEOUT, f)
        .await
        .map_err(|_| ImapError::Timeout)?
}

/// [`MailSession`] over a real IMAP connection.
struct ImapSession {
    session: Session,
    /// The selected mailbox and its UIDVALIDITY.
    selected: Option<(String, u32)>,
}

impl ImapSession {
    async fn select(&mut self, mailbox: &str) -> Result<u32, ImapError> {
        if let Some((name, validity)) = &self.selected
            && name == mailbox
        {
            return Ok(*validity);
        }
        self.selected = None;
        let mb = self.session.select(mailbox).await?;
        let validity = mb.uid_validity.unwrap_or(0);
        self.selected = Some((mailbox.to_owned(), validity));
        Ok(validity)
    }
}

/// Formats a UID set: `1,3,5`. Callers keep lists short (one window).
fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

impl MailSession for ImapSession {
    fn mailboxes(&mut self) -> MailFuture<'_, Vec<Mailbox>> {
        Box::pin(bounded(list_mailboxes(&mut self.session)))
    }

    fn folder_state<'a>(
        &'a mut self,
        mailbox: &'a str,
        since: Option<NaiveDate>,
    ) -> MailFuture<'a, FolderState> {
        Box::pin(bounded(async move {
            let uid_validity = self.select(mailbox).await?;
            let all: BTreeSet<u32> = self.session.uid_search("ALL").await?.into_iter().collect();
            let in_window: Vec<u32> = match since {
                None => all.iter().copied().collect(),
                Some(date) => {
                    let query = format!("SINCE {}", date.format("%-d-%b-%Y"));
                    let mut v: Vec<u32> =
                        self.session.uid_search(query).await?.into_iter().collect();
                    v.sort_unstable();
                    v
                }
            };
            let mut window = BTreeMap::new();
            if !in_window.is_empty() {
                // One range covers everything; we keep only the window's UIDs.
                let (first, last) = (in_window[0], in_window[in_window.len() - 1]);
                let wanted: BTreeSet<u32> = in_window.into_iter().collect();
                let fetches: Vec<_> = self
                    .session
                    .uid_fetch(format!("{first}:{last}"), "(UID FLAGS)")
                    .await?
                    .try_collect()
                    .await?;
                for f in &fetches {
                    if let Some(uid) = f.uid.filter(|u| wanted.contains(u)) {
                        window.insert(uid, Flags::from_imap(f.flags()));
                    }
                }
            }
            Ok(FolderState {
                uid_validity,
                all,
                window,
            })
        }))
    }

    fn fetch<'a>(
        &'a mut self,
        mailbox: &'a str,
        uids: &'a [u32],
    ) -> MailFuture<'a, Vec<RawMessage>> {
        Box::pin(bounded(async move {
            if uids.is_empty() {
                return Ok(Vec::new());
            }
            self.select(mailbox).await?;
            let fetches: Vec<_> = self
                .session
                .uid_fetch(uid_set(uids), "(UID FLAGS INTERNALDATE BODY.PEEK[])")
                .await?
                .try_collect()
                .await?;
            Ok(fetches
                .iter()
                .filter_map(|f| {
                    Some(RawMessage {
                        uid: f.uid?,
                        flags: Flags::from_imap(f.flags()),
                        internal_date: f.internal_date().map(|d| d.timestamp()),
                        raw: f.body()?.to_vec(),
                    })
                })
                .collect())
        }))
    }

    fn set_flag<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        bit: u8,
        on: bool,
    ) -> MailFuture<'a, ()> {
        Box::pin(bounded(async move {
            let flag = match bit {
                Flags::SEEN => "\\Seen",
                Flags::FLAGGED => "\\Flagged",
                Flags::ANSWERED => "\\Answered",
                Flags::FORWARDED => "$Forwarded",
                _ => return Ok(()),
            };
            self.select(mailbox).await?;
            let op = if on { "+FLAGS.SILENT" } else { "-FLAGS.SILENT" };
            let _: Vec<_> = self
                .session
                .uid_store(uid.to_string(), format!("{op} ({flag})"))
                .await?
                .try_collect()
                .await?;
            Ok(())
        }))
    }

    fn remove<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        target: Option<&'a str>,
    ) -> MailFuture<'a, ()> {
        Box::pin(bounded(async move {
            self.select(mailbox).await?;
            if let Some(target) = target {
                // Dovecot has MOVE (RFC 6851).
                self.session.uid_mv(uid.to_string(), target).await?;
            } else {
                let _: Vec<_> = self
                    .session
                    .uid_store(uid.to_string(), "+FLAGS.SILENT (\\Deleted)")
                    .await?
                    .try_collect()
                    .await?;
                // UID EXPUNGE (RFC 4315) only removes this message.
                let _: Vec<_> = self
                    .session
                    .uid_expunge(uid.to_string())
                    .await?
                    .try_collect()
                    .await?;
            }
            Ok(())
        }))
    }

    fn move_message<'a>(
        &'a mut self,
        mailbox: &'a str,
        uid: u32,
        target: &'a str,
    ) -> MailFuture<'a, Moved> {
        Box::pin(bounded(async move {
            // Ported from Z-Push 2.7.7 backend/imap/imap.php (MoveMessage):
            // the new UID is the destination's UIDNEXT before the move. We
            // confirm it with a search afterwards, which Z-Push does not.
            self.select(mailbox).await?;
            if self
                .session
                .uid_search(format!("UID {uid}"))
                .await?
                .is_empty()
            {
                return Ok(Moved::NotFound);
            }
            let before = self.session.status(target, "(UIDNEXT)").await?.uid_next;
            self.session.uid_mv(uid.to_string(), target).await?;
            let Some(next) = before else {
                return Ok(Moved::To(None));
            };
            self.select(target).await?;
            let found = self.session.uid_search(format!("UID {next}:*")).await?;
            Ok(Moved::To(match found.len() {
                // "UID n:*" also matches the highest UID when n is above it.
                1 => found.into_iter().next().filter(|u| *u >= next),
                _ => None,
            }))
        }))
    }

    fn empty<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, ()> {
        Box::pin(bounded(async move {
            self.select(mailbox).await?;
            if self.session.uid_search("ALL").await?.is_empty() {
                return Ok(());
            }
            let _: Vec<_> = self
                .session
                .store("1:*", "+FLAGS.SILENT (\\Deleted)")
                .await?
                .try_collect()
                .await?;
            let _: Vec<_> = self.session.expunge().await?.try_collect().await?;
            Ok(())
        }))
    }

    fn append<'a>(
        &'a mut self,
        mailbox: &'a str,
        flags: Flags,
        raw: &'a [u8],
    ) -> MailFuture<'a, ()> {
        Box::pin(bounded(async move {
            let names: Vec<&str> = [
                (Flags::SEEN, "\\Seen"),
                (Flags::FLAGGED, "\\Flagged"),
                (Flags::ANSWERED, "\\Answered"),
                (Flags::FORWARDED, "$Forwarded"),
            ]
            .iter()
            .filter(|(bit, _)| flags.has(*bit))
            .map(|(_, name)| *name)
            .collect();
            let list = format!("({})", names.join(" "));
            self.session.append(mailbox, Some(&list), None, raw).await?;
            Ok(())
        }))
    }

    fn logout(mut self: Box<Self>) -> MailFuture<'static, ()> {
        Box::pin(async move {
            let _ = timeout(Duration::from_secs(5), self.session.logout()).await;
            Ok(())
        })
    }
}

/// Logs in, lists the mailboxes and logs out.
///
/// # Errors
///
/// Returns [`ImapError`] if login or LIST fails.
pub async fn list_for(
    store: &dyn MailStore,
    user: &str,
    password: &str,
) -> Result<Vec<Mailbox>, ImapError> {
    let mut session = store.open(user, password).await?;
    let list = session.mailboxes().await;
    session.logout().await?;
    list
}

/// Reads the greeting and upgrades with STARTTLS.
async fn starttls(tcp: TcpStream) -> Result<TcpStream, ImapError> {
    let mut conn = BufReader::new(tcp);
    let mut line = String::new();
    conn.read_line(&mut line).await?;
    conn.get_mut().write_all(b"s1 STARTTLS\r\n").await?;
    loop {
        line.clear();
        if conn.read_line(&mut line).await? == 0 {
            return Err(ImapError::Io(std::io::ErrorKind::UnexpectedEof.into()));
        }
        if let Some(rest) = line.strip_prefix("s1 ") {
            if rest.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("OK")) {
                return Ok(conn.into_inner());
            }
            return Err(ImapError::Io(std::io::Error::other(format!(
                "STARTTLS refused: {}",
                rest.trim_end()
            ))));
        }
    }
}

/// RFC 6154 special-use roles that ActiveSync cares about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecialUse {
    /// `\Drafts`
    Drafts,
    /// `\Sent`
    Sent,
    /// `\Trash`
    Trash,
    /// `\Junk`
    Junk,
    /// `\Archive`
    Archive,
}

/// One IMAP mailbox from LIST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mailbox {
    /// Raw (modified UTF-7) mailbox name, as used in IMAP commands.
    pub name: String,
    /// Hierarchy delimiter, if the server has one.
    pub delimiter: Option<char>,
    /// Special-use role from the server, if any.
    pub special: Option<SpecialUse>,
    /// Whether the mailbox can be selected.
    pub selectable: bool,
}

/// Lists all mailboxes of the logged-in user.
///
/// # Errors
///
/// Returns [`ImapError`] if LIST fails.
pub async fn list_mailboxes(session: &mut Session) -> Result<Vec<Mailbox>, ImapError> {
    let names: Vec<_> = session
        .list(Some(""), Some("*"))
        .await?
        .try_collect()
        .await?;
    Ok(names
        .iter()
        .map(|n| {
            let mut special = None;
            let mut selectable = true;
            for attr in n.attributes() {
                match attr {
                    NameAttribute::NoSelect => selectable = false,
                    NameAttribute::Drafts => special = Some(SpecialUse::Drafts),
                    NameAttribute::Sent => special = Some(SpecialUse::Sent),
                    NameAttribute::Trash => special = Some(SpecialUse::Trash),
                    NameAttribute::Junk => special = Some(SpecialUse::Junk),
                    NameAttribute::Archive => special = Some(SpecialUse::Archive),
                    NameAttribute::Extension(e) if e.eq_ignore_ascii_case("\\NonExistent") => {
                        selectable = false;
                    }
                    _ => {}
                }
            }
            Mailbox {
                name: n.name().to_owned(),
                delimiter: n.delimiter().and_then(|d| d.chars().next()),
                special,
                selectable,
            }
        })
        .collect())
}

/// Decodes an IMAP modified UTF-7 mailbox name (RFC 3501 5.1.3).
/// Invalid sequences are kept as-is.
#[must_use]
pub fn decode_mutf7(name: &str) -> String {
    use base64::Engine as _;
    use base64::alphabet::IMAP_MUTF7;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

    let engine = GeneralPurpose::new(
        &IMAP_MUTF7,
        GeneralPurposeConfig::new()
            .with_encode_padding(false)
            .with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let mut out = String::with_capacity(name.len());
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let chunk = &after[..end];
        if chunk.is_empty() {
            out.push('&');
        } else {
            let decoded = engine.decode(chunk).ok().and_then(|bytes| {
                let (pairs, _) = bytes.as_chunks::<2>();
                let units: Vec<u16> = pairs.iter().map(|c| u16::from_be_bytes(*c)).collect();
                (bytes.len() % 2 == 0)
                    .then(|| String::from_utf16(&units).ok())
                    .flatten()
            });
            match decoded {
                Some(s) => out.push_str(&s),
                None => out.push_str(&rest[start..=start + 1 + end]),
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// An in-memory mail server for handler tests.
#[cfg(test)]
pub mod fake {
    #![allow(
        clippy::unwrap_used,
        clippy::must_use_candidate,
        clippy::missing_panics_doc
    )]

    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::{Arc, Mutex};

    use chrono::NaiveDate;

    use super::{
        Flags, FolderState, ImapError, MailFuture, MailSession, MailStore, Mailbox, RawMessage,
    };

    /// One stored message.
    #[derive(Debug, Clone)]
    pub struct Message {
        /// Flags.
        pub flags: Flags,
        /// Received, as Unix time.
        pub date: i64,
        /// RFC 5322 source.
        pub raw: Vec<u8>,
    }

    /// One mailbox's messages.
    #[derive(Debug, Clone, Default)]
    pub struct Folder {
        /// UIDVALIDITY.
        pub validity: u32,
        /// Next UID to assign.
        pub next_uid: u32,
        /// Messages by UID.
        pub messages: BTreeMap<u32, Message>,
    }

    /// The server's content.
    #[derive(Debug, Default)]
    pub struct Server {
        /// Mailboxes as LIST returns them.
        pub mailboxes: Vec<Mailbox>,
        /// Message stores by mailbox name.
        pub folders: BTreeMap<String, Folder>,
        /// Make every call fail.
        pub down: bool,
    }

    impl Server {
        /// Appends a message and returns its UID.
        pub fn append(&mut self, mailbox: &str, date: i64, flags: u8, raw: &str) -> u32 {
            let f = self
                .folders
                .entry(mailbox.to_owned())
                .or_insert_with(|| Folder {
                    validity: 1,
                    next_uid: 1,
                    ..Folder::default()
                });
            let uid = f.next_uid;
            f.next_uid += 1;
            f.messages.insert(
                uid,
                Message {
                    flags: Flags(flags),
                    date,
                    raw: raw.as_bytes().to_vec(),
                },
            );
            uid
        }
    }

    /// A [`MailStore`] backed by a shared [`Server`].
    #[derive(Clone, Default)]
    pub struct FakeMail(pub Arc<Mutex<Server>>);

    impl FakeMail {
        /// A server with the given mailboxes (no delimiter tricks: `.`).
        pub fn with_mailboxes(names: &[(&str, Option<super::SpecialUse>)]) -> Self {
            let server = Server {
                mailboxes: names
                    .iter()
                    .map(|(n, s)| Mailbox {
                        name: (*n).to_owned(),
                        delimiter: Some('.'),
                        special: *s,
                        selectable: true,
                    })
                    .collect(),
                ..Server::default()
            };
            Self(Arc::new(Mutex::new(server)))
        }

        /// Locks the server for inspection or changes.
        pub fn server(&self) -> std::sync::MutexGuard<'_, Server> {
            self.0.lock().unwrap()
        }
    }

    impl MailStore for FakeMail {
        fn open<'a>(&'a self, _: &'a str, _: &'a str) -> MailFuture<'a, Box<dyn MailSession>> {
            let down = self.server().down;
            let session = Box::new(self.clone()) as Box<dyn MailSession>;
            Box::pin(async move {
                if down {
                    Err(ImapError::Timeout)
                } else {
                    Ok(session)
                }
            })
        }
    }

    fn ready<'a, T: Send + 'a>(v: Result<T, ImapError>) -> MailFuture<'a, T> {
        Box::pin(async move { v })
    }

    impl MailSession for FakeMail {
        fn mailboxes(&mut self) -> MailFuture<'_, Vec<Mailbox>> {
            let s = self.server();
            ready(if s.down {
                Err(ImapError::Timeout)
            } else {
                Ok(s.mailboxes.clone())
            })
        }

        fn folder_state<'a>(
            &'a mut self,
            mailbox: &'a str,
            since: Option<NaiveDate>,
        ) -> MailFuture<'a, FolderState> {
            let s = self.server();
            if s.down {
                return ready(Err(ImapError::Timeout));
            }
            let f = s.folders.get(mailbox).cloned().unwrap_or(Folder {
                validity: 1,
                ..Folder::default()
            });
            let cutoff = since.map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp());
            let all: BTreeSet<u32> = f.messages.keys().copied().collect();
            let window = f
                .messages
                .iter()
                .filter(|(_, m)| cutoff.is_none_or(|c| m.date >= c))
                .map(|(u, m)| (*u, m.flags))
                .collect();
            ready(Ok(FolderState {
                uid_validity: f.validity,
                all,
                window,
            }))
        }

        fn fetch<'a>(
            &'a mut self,
            mailbox: &'a str,
            uids: &'a [u32],
        ) -> MailFuture<'a, Vec<RawMessage>> {
            let s = self.server();
            let out = s.folders.get(mailbox).map_or_else(Vec::new, |f| {
                uids.iter()
                    .filter_map(|u| {
                        f.messages.get(u).map(|m| RawMessage {
                            uid: *u,
                            flags: m.flags,
                            internal_date: Some(m.date),
                            raw: m.raw.clone(),
                        })
                    })
                    .collect()
            });
            ready(Ok(out))
        }

        fn set_flag<'a>(
            &'a mut self,
            mailbox: &'a str,
            uid: u32,
            bit: u8,
            on: bool,
        ) -> MailFuture<'a, ()> {
            let mut s = self.server();
            if let Some(m) = s
                .folders
                .get_mut(mailbox)
                .and_then(|f| f.messages.get_mut(&uid))
            {
                m.flags = Flags(if on {
                    m.flags.0 | bit
                } else {
                    m.flags.0 & !bit
                });
            }
            ready(Ok(()))
        }

        fn remove<'a>(
            &'a mut self,
            mailbox: &'a str,
            uid: u32,
            target: Option<&'a str>,
        ) -> MailFuture<'a, ()> {
            let mut s = self.server();
            let msg = s
                .folders
                .get_mut(mailbox)
                .and_then(|f| f.messages.remove(&uid));
            if let (Some(m), Some(t)) = (msg, target) {
                let raw = String::from_utf8(m.raw).unwrap();
                s.append(t, m.date, m.flags.0, &raw);
            }
            ready(Ok(()))
        }

        fn move_message<'a>(
            &'a mut self,
            mailbox: &'a str,
            uid: u32,
            target: &'a str,
        ) -> MailFuture<'a, super::Moved> {
            let mut s = self.server();
            let msg = s
                .folders
                .get_mut(mailbox)
                .and_then(|f| f.messages.remove(&uid));
            let moved = msg.map_or(super::Moved::NotFound, |m| {
                let raw = String::from_utf8(m.raw).unwrap();
                super::Moved::To(Some(s.append(target, m.date, m.flags.0, &raw)))
            });
            ready(Ok(moved))
        }

        fn empty<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, ()> {
            if let Some(f) = self.server().folders.get_mut(mailbox) {
                f.messages.clear();
            }
            ready(Ok(()))
        }

        fn append<'a>(
            &'a mut self,
            mailbox: &'a str,
            flags: Flags,
            raw: &'a [u8],
        ) -> MailFuture<'a, ()> {
            let mut s = self.server();
            if s.down {
                return ready(Err(ImapError::Timeout));
            }
            s.append(mailbox, 0, flags.0, &String::from_utf8_lossy(raw));
            ready(Ok(()))
        }

        fn logout(self: Box<Self>) -> MailFuture<'static, ()> {
            ready(Ok(()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::decode_mutf7;

    #[test]
    fn decodes_modified_utf7() {
        assert_eq!(decode_mutf7("INBOX"), "INBOX");
        assert_eq!(decode_mutf7("Entw&APw-rfe"), "Entwürfe");
        assert_eq!(decode_mutf7("Gel&APY-schte Elemente"), "Gelöschte Elemente");
        assert_eq!(decode_mutf7("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_mutf7("&ZeVnLIqe-"), "日本語");
        assert_eq!(decode_mutf7("broken &AAA"), "broken &AAA");
    }
}
