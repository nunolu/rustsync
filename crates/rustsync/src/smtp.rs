//! SMTP submission (RFC 6409) for outgoing mail.
//!
//! A small client: EHLO, STARTTLS, AUTH PLAIN with the user's own
//! credentials, MAIL/RCPT/DATA, QUIT. Postfix on port 587 then applies its
//! normal checks (sender login maps, quotas, rate limits), as it does for
//! Roundcube. Z-Push 2.7.7 hands mail to PHP's `mail()` or PEAR Mail
//! instead (`backend/imap/imap.php` `sendMessage`).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::config::{ImapSecurity, SmtpConfig};

/// Upper bound for a whole submission.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest reply line accepted (RFC 5321 allows 512).
const MAX_LINE: usize = 2048;
/// Most lines in one multi-line reply.
const MAX_REPLY_LINES: usize = 100;

/// Sender and recipients of one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    /// `MAIL FROM` address.
    pub from: String,
    /// `RCPT TO` addresses.
    pub to: Vec<String>,
}

/// Errors submitting a message.
#[derive(Debug)]
pub enum SmtpError {
    /// Network or TLS failure.
    Io(std::io::Error),
    /// The submission took too long.
    Timeout,
    /// The server rejected the login.
    AuthFailed,
    /// The server refused a recipient.
    RecipientRejected {
        /// The refused address.
        address: String,
        /// The server's reply.
        reply: Reply,
    },
    /// The server refused another step.
    Rejected(Reply),
    /// An address that cannot be used in an SMTP command.
    InvalidAddress(String),
    /// The server sent something that is not SMTP.
    Protocol(&'static str),
}

impl SmtpError {
    /// Whether trying again later may work (4xx replies, network trouble).
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Io(_) | Self::Timeout | Self::Protocol(_) => true,
            Self::Rejected(r) | Self::RecipientRejected { reply: r, .. } => r.code / 100 == 4,
            Self::AuthFailed | Self::InvalidAddress(_) => false,
        }
    }
}

impl fmt::Display for SmtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "SMTP I/O error: {e}"),
            Self::Timeout => f.write_str("SMTP submission timed out"),
            Self::AuthFailed => f.write_str("SMTP login rejected"),
            Self::RecipientRejected { address, reply } => {
                write!(f, "recipient {address:?} rejected: {reply}")
            }
            Self::Rejected(r) => write!(f, "SMTP server refused: {r}"),
            Self::InvalidAddress(a) => write!(f, "invalid address {a:?}"),
            Self::Protocol(m) => write!(f, "SMTP protocol error: {m}"),
        }
    }
}

impl std::error::Error for SmtpError {}

impl From<std::io::Error> for SmtpError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// An SMTP reply: code and the text of its last line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    /// Three-digit reply code.
    pub code: u16,
    /// Text of all lines, joined by newlines.
    pub text: String,
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.code, self.text)
    }
}

/// Boxed future returned by [`Submission::submit`].
pub type SmtpFuture<'a> = Pin<Box<dyn Future<Output = Result<(), SmtpError>> + Send + 'a>>;

/// Sends mail, so handlers can be tested without a server.
pub trait Submission: Send + Sync {
    /// Logs in as the user and submits one message.
    fn submit<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
        envelope: &'a Envelope,
        message: &'a [u8],
    ) -> SmtpFuture<'a>;
}

/// Submits mail to the configured server.
#[derive(Clone)]
pub struct SmtpClient {
    config: SmtpConfig,
    tls: TlsConnector,
}

impl fmt::Debug for SmtpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl SmtpClient {
    /// Creates a client using the system's trusted root certificates.
    #[must_use]
    pub fn new(config: SmtpConfig) -> Self {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            config,
            tls: TlsConnector::from(Arc::new(tls)),
        }
    }

    async fn run(
        &self,
        user: &str,
        password: &str,
        envelope: &Envelope,
        message: &[u8],
    ) -> Result<(), SmtpError> {
        for a in std::iter::once(&envelope.from).chain(&envelope.to) {
            check_address(a)?;
        }
        if envelope.to.is_empty() {
            return Err(SmtpError::InvalidAddress(String::new()));
        }
        let tcp = TcpStream::connect((self.config.host.as_str(), self.config.port())).await?;
        let name = ServerName::try_from(self.config.host.clone())
            .map_err(|e| SmtpError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)))?;
        match self.config.security {
            ImapSecurity::None => transact(Conn::new(tcp), user, password, envelope, message).await,
            ImapSecurity::Tls => {
                let tls = self.tls.connect(name, tcp).await?;
                transact(Conn::new(tls), user, password, envelope, message).await
            }
            ImapSecurity::Starttls => {
                let mut conn = Conn::new(tcp);
                expect(conn.read_reply().await?, 220)?;
                let ext = conn.ehlo().await?;
                if !ext.has("STARTTLS") {
                    return Err(SmtpError::Protocol("server does not offer STARTTLS"));
                }
                conn.command("STARTTLS").await?;
                expect(conn.read_reply().await?, 220)?;
                let tls = self.tls.connect(name, conn.into_inner()).await?;
                let mut conn = Conn::new(tls);
                let ext = conn.ehlo().await?;
                session(&mut conn, &ext, user, password, envelope, message).await
            }
        }
    }
}

impl Submission for SmtpClient {
    fn submit<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
        envelope: &'a Envelope,
        message: &'a [u8],
    ) -> SmtpFuture<'a> {
        Box::pin(async move {
            timeout(SUBMIT_TIMEOUT, self.run(user, password, envelope, message))
                .await
                .map_err(|_| SmtpError::Timeout)?
        })
    }
}

/// Greeting, EHLO, then the mail session.
async fn transact<S: AsyncRead + AsyncWrite + Unpin>(
    mut conn: Conn<S>,
    user: &str,
    password: &str,
    envelope: &Envelope,
    message: &[u8],
) -> Result<(), SmtpError> {
    expect(conn.read_reply().await?, 220)?;
    let ext = conn.ehlo().await?;
    session(&mut conn, &ext, user, password, envelope, message).await
}

/// AUTH, MAIL, RCPT, DATA and QUIT on a greeted connection.
async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    conn: &mut Conn<S>,
    ext: &Extensions,
    user: &str,
    password: &str,
    envelope: &Envelope,
    message: &[u8],
) -> Result<(), SmtpError> {
    let token = STANDARD.encode(format!("\0{user}\0{password}"));
    conn.command(&format!("AUTH PLAIN {token}")).await?;
    let r = conn.read_reply().await?;
    if r.code != 235 {
        tracing::info!(user, reply = %r, "SMTP AUTH refused");
        return Err(SmtpError::AuthFailed);
    }

    let mut mail = format!("MAIL FROM:<{}>", envelope.from);
    if ext.has("8BITMIME") && !message.is_ascii() {
        mail.push_str(" BODY=8BITMIME");
    }
    let utf8_addresses = std::iter::once(&envelope.from)
        .chain(&envelope.to)
        .any(|a| !a.is_ascii());
    if utf8_addresses && ext.has("SMTPUTF8") {
        mail.push_str(" SMTPUTF8");
    }
    conn.command(&mail).await?;
    expect(conn.read_reply().await?, 250)?;
    for to in &envelope.to {
        conn.command(&format!("RCPT TO:<{to}>")).await?;
        let r = conn.read_reply().await?;
        if r.code != 250 && r.code != 251 {
            if conn.command("QUIT").await.is_ok() {
                let _ = conn.read_reply().await;
            }
            return Err(SmtpError::RecipientRejected {
                address: to.clone(),
                reply: r,
            });
        }
    }
    conn.command("DATA").await?;
    expect(conn.read_reply().await?, 354)?;
    conn.write(&dot_stuffed(message)).await?;
    expect(conn.read_reply().await?, 250)?;
    conn.command("QUIT").await?;
    let _ = conn.read_reply().await;
    Ok(())
}

fn expect(r: Reply, code: u16) -> Result<(), SmtpError> {
    if r.code == code {
        Ok(())
    } else {
        Err(SmtpError::Rejected(r))
    }
}

/// Refuses addresses that would break the SMTP command line.
fn check_address(a: &str) -> Result<(), SmtpError> {
    let bad = a.is_empty()
        || a.len() > 320
        || a.chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>');
    if bad || !a.contains('@') {
        return Err(SmtpError::InvalidAddress(a.to_owned()));
    }
    Ok(())
}

/// The message as DATA content: CRLF line ends, leading dots doubled, and
/// the terminating `.` line.
#[must_use]
pub fn dot_stuffed(message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(message.len() + message.len() / 50 + 5);
    let mut line_start = true;
    let mut prev = 0u8;
    for &b in message {
        if b == b'\n' && prev != b'\r' {
            out.push(b'\r');
        }
        if line_start && b == b'.' {
            out.push(b'.');
        }
        out.push(b);
        line_start = b == b'\n';
        prev = b;
    }
    if !line_start {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// EHLO keywords the server announced.
struct Extensions(Vec<String>);

impl Extensions {
    fn has(&self, keyword: &str) -> bool {
        self.0.iter().any(|k| k.eq_ignore_ascii_case(keyword))
    }
}

/// A buffered SMTP connection.
struct Conn<S> {
    inner: BufReader<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    fn new(stream: S) -> Self {
        Self {
            inner: BufReader::new(stream),
        }
    }

    fn into_inner(self) -> S {
        self.inner.into_inner()
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), SmtpError> {
        let s = self.inner.get_mut();
        s.write_all(data).await?;
        s.flush().await?;
        Ok(())
    }

    async fn command(&mut self, line: &str) -> Result<(), SmtpError> {
        self.write(format!("{line}\r\n").as_bytes()).await
    }

    async fn ehlo(&mut self) -> Result<Extensions, SmtpError> {
        self.command("EHLO rustsync").await?;
        let r = self.read_reply().await?;
        if r.code != 250 {
            return Err(SmtpError::Rejected(r));
        }
        // The first line is the greeting; each later line starts with a
        // keyword.
        Ok(Extensions(
            r.text
                .lines()
                .skip(1)
                .filter_map(|l| l.split_whitespace().next())
                .map(str::to_owned)
                .collect(),
        ))
    }

    /// Reads one (possibly multi-line) reply.
    async fn read_reply(&mut self) -> Result<Reply, SmtpError> {
        let mut text = String::new();
        for _ in 0..MAX_REPLY_LINES {
            let mut raw = Vec::new();
            let n = (&mut self.inner)
                .take(MAX_LINE as u64)
                .read_until(b'\n', &mut raw)
                .await?;
            if n == 0 {
                return Err(SmtpError::Io(std::io::ErrorKind::UnexpectedEof.into()));
            }
            if raw.last() != Some(&b'\n') {
                return Err(SmtpError::Protocol("reply line too long"));
            }
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\r', '\n']);
            let (code, more, rest) = parse_line(line).ok_or(SmtpError::Protocol("bad reply"))?;
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(rest);
            if !more {
                return Ok(Reply { code, text });
            }
        }
        Err(SmtpError::Protocol("reply too long"))
    }
}

/// Splits `250-text` / `250 text` into code, continuation and text.
fn parse_line(line: &str) -> Option<(u16, bool, &str)> {
    let code = line.get(..3)?;
    if !code.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let code: u16 = code.parse().ok()?;
    match line.as_bytes().get(3) {
        None => Some((code, false, "")),
        Some(b'-') => Some((code, true, line.get(4..)?)),
        Some(b' ') => Some((code, false, line.get(4..)?)),
        Some(_) => None,
    }
}

#[cfg(test)]
pub mod fake {
    //! An in-memory [`Submission`] for handler tests.

    #![allow(clippy::unwrap_used, clippy::missing_panics_doc)]

    use std::sync::{Arc, Mutex, MutexGuard};

    use super::{Envelope, Reply, SmtpError, SmtpFuture, Submission};

    /// A submission server that is never reached.
    #[derive(Debug, Clone, Copy)]
    pub struct NoSubmission;

    impl Submission for NoSubmission {
        fn submit<'a>(
            &'a self,
            _user: &'a str,
            _password: &'a str,
            _envelope: &'a Envelope,
            _message: &'a [u8],
        ) -> SmtpFuture<'a> {
            Box::pin(std::future::ready(Err(SmtpError::Protocol(
                "no SMTP in this test",
            ))))
        }
    }

    /// What the fake server does with the next submission.
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub enum Mode {
        /// Accept it.
        #[default]
        Accept,
        /// Refuse the login.
        AuthFail,
        /// Refuse every recipient with 550.
        RejectRecipients,
        /// Fail with a network error.
        Down,
    }

    /// The fake's shared state.
    #[derive(Debug, Default)]
    pub struct Outbox {
        /// Accepted messages.
        pub sent: Vec<(Envelope, Vec<u8>)>,
        /// Behaviour.
        pub mode: Mode,
    }

    /// An in-memory submission server.
    #[derive(Clone, Default)]
    pub struct FakeSmtp(pub Arc<Mutex<Outbox>>);

    impl FakeSmtp {
        /// The shared state.
        pub fn outbox(&self) -> MutexGuard<'_, Outbox> {
            self.0.lock().unwrap()
        }
    }

    impl Submission for FakeSmtp {
        fn submit<'a>(
            &'a self,
            _user: &'a str,
            _password: &'a str,
            envelope: &'a Envelope,
            message: &'a [u8],
        ) -> SmtpFuture<'a> {
            let mut o = self.outbox();
            let result = match o.mode {
                Mode::Accept => {
                    o.sent.push((envelope.clone(), message.to_vec()));
                    Ok(())
                }
                Mode::AuthFail => Err(SmtpError::AuthFailed),
                Mode::RejectRecipients => Err(SmtpError::RecipientRejected {
                    address: envelope.to[0].clone(),
                    reply: Reply {
                        code: 550,
                        text: "no such user".into(),
                    },
                }),
                Mode::Down => Err(SmtpError::Io(std::io::ErrorKind::ConnectionRefused.into())),
            };
            Box::pin(std::future::ready(result))
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    use super::{Conn, Envelope, check_address, dot_stuffed, parse_line, transact};

    #[test]
    fn stuffing() {
        assert_eq!(dot_stuffed(b"a\n.b\r\n..c"), b"a\r\n..b\r\n...c\r\n.\r\n");
        assert_eq!(dot_stuffed(b".\r\n"), b"..\r\n.\r\n");
        assert_eq!(dot_stuffed(b""), b".\r\n");
    }

    #[test]
    fn reply_lines() {
        assert_eq!(
            parse_line("250-PIPELINING"),
            Some((250, true, "PIPELINING"))
        );
        assert_eq!(parse_line("250 OK"), Some((250, false, "OK")));
        assert_eq!(parse_line("354"), Some((354, false, "")));
        assert_eq!(parse_line("25x OK"), None);
        assert_eq!(parse_line("250xOK"), None);
    }

    #[test]
    fn addresses() {
        assert!(check_address("a@example.org").is_ok());
        assert!(check_address("a@example.org>\r\nRCPT TO:<b@x").is_err());
        assert!(check_address("a b@x").is_err());
        assert!(check_address("nobody").is_err());
    }

    /// A scripted server: answers each command and records what it got.
    async fn server(stream: tokio::io::DuplexStream, rcpt_reply: &'static str) -> Vec<String> {
        let mut s = BufReader::new(stream);
        let mut seen = Vec::new();
        s.get_mut().write_all(b"220 test ESMTP\r\n").await.unwrap();
        let mut in_data = false;
        loop {
            let mut line = String::new();
            if s.read_line(&mut line).await.unwrap() == 0 {
                return seen;
            }
            let l = line.trim_end().to_owned();
            if in_data {
                seen.push(format!("D:{l}"));
                if l == "." {
                    in_data = false;
                    s.get_mut()
                        .write_all(b"250 2.0.0 queued\r\n")
                        .await
                        .unwrap();
                }
                continue;
            }
            seen.push(l.clone());
            let reply: &[u8] = match l.split(' ').next().unwrap() {
                "EHLO" => b"250-test\r\n250-8BITMIME\r\n250 AUTH PLAIN LOGIN\r\n",
                "AUTH" => b"235 2.7.0 ok\r\n",
                "MAIL" => b"250 ok\r\n",
                "RCPT" => rcpt_reply.as_bytes(),
                "DATA" => {
                    in_data = true;
                    b"354 go\r\n"
                }
                "QUIT" => {
                    s.get_mut().write_all(b"221 bye\r\n").await.unwrap();
                    return seen;
                }
                _ => b"500 what\r\n",
            };
            s.get_mut().write_all(reply).await.unwrap();
        }
    }

    #[tokio::test]
    async fn full_transaction() {
        let (client, srv) = tokio::io::duplex(4096);
        let server = tokio::spawn(server(srv, "250 ok\r\n"));
        let env = Envelope {
            from: "nuno@example.org".into(),
            to: vec!["a@example.org".into(), "b@example.org".into()],
        };
        transact(
            Conn::new(client),
            "nuno@example.org",
            "pw",
            &env,
            "Subject: hé\n\n.dot\n".as_bytes(),
        )
        .await
        .unwrap();
        let seen = server.await.unwrap();
        assert_eq!(
            seen,
            [
                "EHLO rustsync",
                "AUTH PLAIN AG51bm9AZXhhbXBsZS5vcmcAcHc=",
                "MAIL FROM:<nuno@example.org> BODY=8BITMIME",
                "RCPT TO:<a@example.org>",
                "RCPT TO:<b@example.org>",
                "DATA",
                "D:Subject: hé",
                "D:",
                "D:..dot",
                "D:.",
                "QUIT",
            ]
        );
    }

    #[tokio::test]
    async fn rejected_recipient() {
        let (client, srv) = tokio::io::duplex(4096);
        let server = tokio::spawn(server(srv, "550 5.1.1 unknown user\r\n"));
        let env = Envelope {
            from: "nuno@example.org".into(),
            to: vec!["x@example.org".into()],
        };
        let err = transact(Conn::new(client), "u", "p", &env, b"x")
            .await
            .unwrap_err();
        assert!(!err.is_transient(), "{err}");
        assert!(err.to_string().contains("x@example.org"));
        server.await.unwrap();
    }
}
