//! IMAP access for mail data (folders now; messages in the Sync phase).
//!
//! Each request opens its own logged-in session. Connection reuse comes with
//! the push phase, where sessions are long-lived.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::types::NameAttribute;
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

/// Boxed future returned by [`MailStore`] methods.
pub type MailFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, ImapError>> + Send + 'a>>;

/// The mail operations handlers need, so they can be tested without a server.
pub trait MailStore: Send + Sync {
    /// Lists the user's mailboxes.
    fn mailboxes<'a>(&'a self, user: &'a str, password: &'a str) -> MailFuture<'a, Vec<Mailbox>>;
}

impl MailStore for ImapConnector {
    fn mailboxes<'a>(&'a self, user: &'a str, password: &'a str) -> MailFuture<'a, Vec<Mailbox>> {
        Box::pin(async move {
            let mut session = self.login(user, password).await?;
            let list = list_mailboxes(&mut session).await;
            // Best effort: the answer is already known.
            let _ = session.logout().await;
            list
        })
    }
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
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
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
