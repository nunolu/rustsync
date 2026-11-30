//! IMAP access for mail data: mailboxes, message state, messages, flags.
//!
//! Each request opens its own logged-in session. Push (Ping, long-poll Sync)
//! holds one more connection per waiting device: a [`MailWatch`], which
//! listens with NOTIFY (RFC 5465, which Dovecot has) on all of the user's
//! mailboxes at once, and falls back to polling STATUS where NOTIFY is
//! missing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::extensions::idle::IdleResponse;
use async_imap::imap_proto::{MailboxDatum, Response};
use async_imap::types::{Flag, NameAttribute, UnsolicitedResponse};
use chrono::NaiveDate;
use futures_util::TryStreamExt as _;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::config::{ImapConfig, ImapSecurity};
use crate::search::{Found, MAX_HITS, MailQuery};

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

    /// Logs in as the user for waiting on changes (push).
    fn watch<'a>(&'a self, user: &'a str, password: &'a str) -> MailFuture<'a, Box<dyn MailWatch>>;
}

/// What [`MailWatch::wait`] saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// These watched mailboxes may have changed (a hint: the caller checks).
    Changed(BTreeSet<String>),
    /// A mailbox was created, deleted or renamed.
    Hierarchy,
    /// Nothing happened before the timeout.
    Timeout,
}

/// A connection that waits for changes, and can look at mailboxes in between.
pub trait MailWatch: Send {
    /// The session, for checking what changed. Using it between waits is fine.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] if the connection was lost.
    fn session(&mut self) -> Result<&mut dyn MailSession, ImapError>;

    /// Waits up to `timeout` for a change in one of the `watched` mailboxes
    /// (raw names), each given with the stat the caller last verified. The
    /// stat is read before the check, so a change during the check shows.
    fn wait<'a>(
        &'a mut self,
        watched: &'a HashMap<String, MailboxStat>,
        timeout: Duration,
    ) -> MailFuture<'a, WatchEvent>;

    /// Ends the session (best effort).
    fn logout(self: Box<Self>) -> MailFuture<'static, ()>;
}

/// A cheap fingerprint of a mailbox (STATUS, or the SELECT response).
///
/// If a mailbox's stat equals the one recorded when the device last synced
/// it, nothing changed. `highest_modseq` (CONDSTORE) is what catches flag
/// changes; without it a stat never proves "unchanged".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MailboxStat {
    /// `UIDVALIDITY`.
    #[serde(rename = "v")]
    pub uid_validity: u32,
    /// `UIDNEXT`.
    #[serde(rename = "n")]
    pub uid_next: u32,
    /// `MESSAGES` (or `EXISTS`).
    #[serde(rename = "m")]
    pub messages: u32,
    /// `HIGHESTMODSEQ`, if the server has CONDSTORE.
    #[serde(rename = "h")]
    pub highest_modseq: Option<u64>,
}

impl MailboxStat {
    /// Whether `self` (recorded at sync time) proves that `now` holds no
    /// change.
    #[must_use]
    pub fn unchanged(&self, now: &Self) -> bool {
        self.highest_modseq.is_some() && self == now
    }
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
    /// The mailbox stat from before the UIDs were read: if the mailbox
    /// still has this stat later, it still has this content.
    pub stat: Option<MailboxStat>,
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

    /// Reads a mailbox's stat (STATUS).
    fn status<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, MailboxStat>;

    /// Searches a mailbox (`UID SEARCH`). Date limits are applied by the
    /// day; the caller checks the exact times of the hits.
    fn search<'a>(&'a mut self, mailbox: &'a str, query: &'a MailQuery) -> MailFuture<'a, Found>;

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
                touched: BTreeSet::new(),
            }) as Box<dyn MailSession>)
        })
    }

    fn watch<'a>(&'a self, user: &'a str, password: &'a str) -> MailFuture<'a, Box<dyn MailWatch>> {
        Box::pin(async move {
            let mut session = self.login(user, password).await?;
            let caps = bounded(async { Ok(session.capabilities().await?) }).await?;
            let notify = caps.has_str("NOTIFY");
            if notify {
                // Before the caller's first check, so nothing falls between.
                bounded(async { Ok(session.run_command_and_check_ok(NOTIFY_SET).await?) }).await?;
            }
            Ok(Box::new(ImapWatch {
                notify,
                unselect: caps.has_str("UNSELECT"),
                inner: Some(ImapSession {
                    session,
                    selected: None,
                    touched: BTreeSet::new(),
                }),
            }) as Box<dyn MailWatch>)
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
    /// The selected mailbox and its stat at SELECT time.
    selected: Option<(String, MailboxStat)>,
    /// Mailboxes selected since the watch last waited: NOTIFY reports a
    /// selected mailbox's changes as EXISTS/EXPUNGE/FETCH, which do not
    /// name it.
    touched: BTreeSet<String>,
}

impl ImapSession {
    /// Selects `mailbox` (if it is not selected already) and returns its
    /// stat as of the SELECT.
    async fn select(&mut self, mailbox: &str) -> Result<MailboxStat, ImapError> {
        if let Some((name, stat)) = &self.selected
            && name == mailbox
        {
            return Ok(*stat);
        }
        self.selected = None;
        self.touched.insert(mailbox.to_owned());
        let mb = self.session.select(mailbox).await?;
        let stat = MailboxStat {
            uid_validity: mb.uid_validity.unwrap_or(0),
            uid_next: mb.uid_next.unwrap_or(0),
            messages: mb.exists,
            highest_modseq: mb.highest_modseq,
        };
        self.selected = Some((mailbox.to_owned(), stat));
        Ok(stat)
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
            let stat = self.select(mailbox).await?;
            let uid_validity = stat.uid_validity;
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
                // The cached SELECT may predate our own changes in this
                // session; an older stat only costs an extra check later.
                stat: Some(stat),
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

    fn status<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, MailboxStat> {
        Box::pin(bounded(async move {
            let mb = self
                .session
                .status(mailbox, "(MESSAGES UIDNEXT UIDVALIDITY HIGHESTMODSEQ)")
                .await?;
            Ok(MailboxStat {
                uid_validity: mb.uid_validity.unwrap_or(0),
                uid_next: mb.uid_next.unwrap_or(0),
                messages: mb.exists,
                highest_modseq: mb.highest_modseq,
            })
        }))
    }

    fn search<'a>(&'a mut self, mailbox: &'a str, query: &'a MailQuery) -> MailFuture<'a, Found> {
        Box::pin(bounded(async move {
            self.select(mailbox).await?;
            let mut uids: Vec<u32> = self
                .session
                .uid_search(query.imap_criteria())
                .await?
                .into_iter()
                .collect();
            let total = uids.len();
            // The newest messages have the highest UIDs.
            uids.sort_unstable_by(|a, b| b.cmp(a));
            uids.truncate(MAX_HITS);
            let mut hits = Vec::with_capacity(uids.len());
            if !uids.is_empty() {
                let fetches: Vec<_> = self
                    .session
                    .uid_fetch(uid_set(&uids), "(UID INTERNALDATE)")
                    .await?
                    .try_collect()
                    .await?;
                hits.extend(fetches.iter().filter_map(|f| {
                    Some((f.uid?, f.internal_date().map_or(0, |d| d.timestamp())))
                }));
            }
            Ok(Found { total, hits })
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

/// How often IDLE is renewed (RFC 9051: at most every 29 minutes).
const IDLE_RENEW: Duration = Duration::from_secs(25 * 60);
/// How often STATUS is polled when the server has no NOTIFY.
const POLL_INTERVAL: Duration = Duration::from_secs(30);
/// NOTIFY events. MailboxName reports created, deleted and renamed folders.
const NOTIFY_SET: &str = "NOTIFY SET (personal (MessageNew MessageExpunge FlagChange MailboxName))";

/// [`MailWatch`] over a real IMAP connection.
///
/// With NOTIFY the connection sits in IDLE with no mailbox selected, and
/// Dovecot sends a STATUS line for every mailbox that changes. Without it,
/// the watched mailboxes are polled with STATUS every 30 seconds, which is
/// what Z-Push 2.7.7's IMAP backend does (`ChangesSink`), minus its
/// reconnect on every poll.
struct ImapWatch {
    /// The server has NOTIFY (and NOTIFY SET was sent).
    notify: bool,
    /// The server has UNSELECT.
    unselect: bool,
    /// `None` once the connection broke.
    inner: Option<ImapSession>,
}

impl ImapWatch {
    fn lost() -> ImapError {
        ImapError::Io(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "watch connection lost",
        ))
    }

    /// Collects the events that arrived while commands ran.
    fn drain(
        inner: &mut ImapSession,
        watched: &HashMap<String, MailboxStat>,
    ) -> Option<WatchEvent> {
        let rx = &inner.session.unsolicited_responses;
        // A full queue has dropped events: assume everything changed.
        let overflow = rx.is_full();
        let mut changed = BTreeSet::new();
        let mut hierarchy = false;
        let mut selected_changed = false;
        while let Ok(r) = rx.try_recv() {
            match r {
                UnsolicitedResponse::Status { mailbox, .. } => {
                    if watched.contains_key(&mailbox) {
                        changed.insert(mailbox);
                    }
                }
                UnsolicitedResponse::Exists(_) | UnsolicitedResponse::Expunge(_) => {
                    selected_changed = true;
                }
                UnsolicitedResponse::Other(data) => match data.parsed() {
                    Response::MailboxData(MailboxDatum::List { .. }) => hierarchy = true,
                    Response::Fetch(..) | Response::Vanished { .. } => selected_changed = true,
                    _ => {}
                },
                UnsolicitedResponse::Recent(_) => {}
            }
        }
        let touched = std::mem::take(&mut inner.touched);
        if hierarchy {
            return Some(WatchEvent::Hierarchy);
        }
        if overflow {
            changed.extend(watched.keys().cloned());
        } else if selected_changed {
            changed.extend(touched.into_iter().filter(|m| watched.contains_key(m)));
        }
        (!changed.is_empty()).then_some(WatchEvent::Changed(changed))
    }

    async fn wait_notify(
        &mut self,
        watched: &HashMap<String, MailboxStat>,
        timeout: Duration,
    ) -> Result<WatchEvent, ImapError> {
        let mut inner = self.inner.take().ok_or_else(Self::lost)?;
        if inner.selected.is_some() {
            // UNSELECT leaves the mailbox without expunging. (CLOSE would
            // expunge \Deleted messages, so it is no substitute.) Without
            // UNSELECT the mailbox stays selected and its changes come as
            // EXISTS/FETCH, which drain() attributes to it.
            if self.unselect {
                bounded(async { Ok(inner.session.run_command_and_check_ok("UNSELECT").await?) })
                    .await?;
                inner.selected = None;
            }
        }
        if let Some(event) = Self::drain(&mut inner, watched) {
            self.inner = Some(inner);
            return Ok(event);
        }
        let still_selected = inner.selected.clone();

        let deadline = tokio::time::Instant::now() + timeout;
        let mut idle = inner.session.idle();
        bounded(async { Ok(idle.init().await?) }).await?;
        let event = loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                break WatchEvent::Timeout;
            }
            // Any line (Dovecot sends "* OK Still here" every 2 minutes)
            // restarts this timer. IDLE is renewed at most every IDLE_RENEW
            // because Timeout ends this call and the caller waits again.
            let (fut, _stop) = idle.wait_with_timeout(left.min(IDLE_RENEW));
            match fut.await? {
                IdleResponse::Timeout | IdleResponse::ManualInterrupt => {
                    break WatchEvent::Timeout;
                }
                IdleResponse::NewData(data) => match data.parsed() {
                    Response::MailboxData(MailboxDatum::Status { mailbox, .. }) => {
                        if watched.contains_key(mailbox.as_ref()) {
                            break WatchEvent::Changed(BTreeSet::from([mailbox.to_string()]));
                        }
                    }
                    Response::MailboxData(MailboxDatum::List { .. }) => {
                        break WatchEvent::Hierarchy;
                    }
                    Response::MailboxData(MailboxDatum::Exists(_))
                    | Response::Expunge(_)
                    | Response::Fetch(..) => {
                        if let Some((name, _)) = &still_selected
                            && watched.contains_key(name)
                        {
                            break WatchEvent::Changed(BTreeSet::from([name.clone()]));
                        }
                    }
                    _ => {}
                },
            }
        };
        let session = bounded(async { Ok(idle.done().await?) }).await?;
        self.inner = Some(ImapSession {
            session,
            selected: still_selected,
            touched: BTreeSet::new(),
        });
        Ok(event)
    }

    async fn wait_poll(
        &mut self,
        watched: &HashMap<String, MailboxStat>,
        timeout: Duration,
    ) -> Result<WatchEvent, ImapError> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let inner = self.inner.as_mut().ok_or_else(Self::lost)?;
            let mut changed = BTreeSet::new();
            for (mb, known) in watched {
                if inner.status(mb).await? != *known {
                    changed.insert(mb.clone());
                }
            }
            if !changed.is_empty() {
                return Ok(WatchEvent::Changed(changed));
            }
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(WatchEvent::Timeout);
            }
            tokio::time::sleep(left.min(POLL_INTERVAL)).await;
        }
    }
}

impl MailWatch for ImapWatch {
    fn session(&mut self) -> Result<&mut dyn MailSession, ImapError> {
        match self.inner.as_mut() {
            Some(s) => Ok(s),
            None => Err(Self::lost()),
        }
    }

    fn wait<'a>(
        &'a mut self,
        watched: &'a HashMap<String, MailboxStat>,
        timeout: Duration,
    ) -> MailFuture<'a, WatchEvent> {
        Box::pin(async move {
            let result = if self.notify {
                self.wait_notify(watched, timeout).await
            } else {
                self.wait_poll(watched, timeout).await
            };
            if result.is_err() {
                // The protocol state is unknown now.
                self.inner = None;
            }
            result
        })
    }

    fn logout(self: Box<Self>) -> MailFuture<'static, ()> {
        match self.inner {
            Some(s) => Box::new(s).logout(),
            None => Box::pin(async { Ok(()) }),
        }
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

    use std::collections::{BTreeMap, BTreeSet, HashMap};
    use std::sync::{Arc, Mutex};

    use chrono::NaiveDate;

    use std::hash::{Hash, Hasher};
    use std::time::Duration;

    use super::{
        Flags, FolderState, ImapError, MailFuture, MailSession, MailStore, MailWatch, Mailbox,
        MailboxStat, RawMessage, WatchEvent,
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
        /// The stat of a mailbox; the "modseq" is a hash of the content.
        pub fn stat(&self, mailbox: &str) -> MailboxStat {
            let Some(f) = self.folders.get(mailbox) else {
                return MailboxStat {
                    uid_validity: 1,
                    uid_next: 1,
                    messages: 0,
                    highest_modseq: Some(0),
                };
            };
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for (uid, m) in &f.messages {
                (uid, m.flags.0).hash(&mut h);
            }
            MailboxStat {
                uid_validity: f.validity,
                uid_next: f.next_uid,
                messages: u32::try_from(f.messages.len()).unwrap(),
                highest_modseq: Some(h.finish()),
            }
        }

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

    /// Whether a message matches a query, roughly as Dovecot decides:
    /// case-insensitive substrings of the raw header lines or body. Dates
    /// are by the day, as IMAP compares them.
    fn fake_matches(m: &Message, q: &crate::search::MailQuery) -> bool {
        use crate::search::Field;
        let day = |t: i64| t.div_euclid(86_400);
        if q.since.is_some_and(|s| day(m.date) < day(s) - 1)
            || q.before.is_some_and(|b| day(m.date) > day(b) + 1)
        {
            return false;
        }
        let raw = String::from_utf8_lossy(&m.raw).to_lowercase();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let header = |name: &str, v: &str| {
            head.lines()
                .any(|l| l.starts_with(&format!("{name}:")) && l.contains(v))
        };
        q.terms.iter().all(|t| {
            let v = t.value.to_lowercase();
            match t.field {
                Field::Text => raw.contains(&v),
                Field::Body => body.contains(&v),
                Field::Subject => header("subject", &v),
                Field::From => header("from", &v),
                Field::To => header("to", &v),
                Field::Cc => header("cc", &v),
                Field::Bcc => header("bcc", &v),
                Field::Participants => ["from", "to", "cc"].iter().any(|h| header(h, &v)),
            }
        })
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

    /// A [`MailWatch`] that polls the fake server every few milliseconds.
    pub struct FakeWatch {
        mail: FakeMail,
        mailboxes: Vec<Mailbox>,
    }

    impl MailWatch for FakeWatch {
        fn session(&mut self) -> Result<&mut dyn MailSession, ImapError> {
            if self.mail.server().down {
                return Err(ImapError::Timeout);
            }
            Ok(&mut self.mail)
        }

        fn wait<'a>(
            &'a mut self,
            watched: &'a HashMap<String, MailboxStat>,
            timeout: Duration,
        ) -> MailFuture<'a, WatchEvent> {
            Box::pin(async move {
                let deadline = tokio::time::Instant::now() + timeout;
                loop {
                    {
                        let s = self.mail.server();
                        if s.down {
                            return Err(ImapError::Timeout);
                        }
                        if s.mailboxes != self.mailboxes {
                            return Ok(WatchEvent::Hierarchy);
                        }
                        let changed: std::collections::BTreeSet<String> = watched
                            .iter()
                            .filter(|(mb, known)| s.stat(mb) != **known)
                            .map(|(mb, _)| mb.clone())
                            .collect();
                        if !changed.is_empty() {
                            return Ok(WatchEvent::Changed(changed));
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Ok(WatchEvent::Timeout);
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
        }

        fn logout(self: Box<Self>) -> MailFuture<'static, ()> {
            ready(Ok(()))
        }
    }

    impl MailStore for FakeMail {
        fn watch<'a>(&'a self, _: &'a str, _: &'a str) -> MailFuture<'a, Box<dyn MailWatch>> {
            let s = self.server();
            let result = if s.down {
                Err(ImapError::Timeout)
            } else {
                Ok(Box::new(FakeWatch {
                    mail: self.clone(),
                    mailboxes: s.mailboxes.clone(),
                }) as Box<dyn MailWatch>)
            };
            drop(s);
            ready(result)
        }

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
            let stat = Some(s.stat(mailbox));
            ready(Ok(FolderState {
                uid_validity: f.validity,
                all,
                window,
                stat,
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

        fn status<'a>(&'a mut self, mailbox: &'a str) -> MailFuture<'a, MailboxStat> {
            let s = self.server();
            ready(if s.down {
                Err(ImapError::Timeout)
            } else {
                Ok(s.stat(mailbox))
            })
        }

        fn search<'a>(
            &'a mut self,
            mailbox: &'a str,
            query: &'a crate::search::MailQuery,
        ) -> MailFuture<'a, crate::search::Found> {
            let s = self.server();
            if s.down {
                return ready(Err(ImapError::Timeout));
            }
            let hits: Vec<(u32, i64)> = s
                .folders
                .get(mailbox)
                .map(|f| {
                    f.messages
                        .iter()
                        .rev()
                        .filter(|(_, m)| fake_matches(m, query))
                        .map(|(u, m)| (*u, m.date))
                        .collect()
                })
                .unwrap_or_default();
            ready(Ok(crate::search::Found {
                total: hits.len(),
                hits,
            }))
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
