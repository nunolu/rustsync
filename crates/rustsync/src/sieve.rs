//! ManageSieve (RFC 5804) for the user's Sieve script, which holds the
//! out-of-office reply.
//!
//! A small client: capabilities, STARTTLS, `AUTHENTICATE "PLAIN"` with the
//! user's own credentials, LISTSCRIPTS, GETSCRIPT, PUTSCRIPT, SETACTIVE,
//! LOGOUT. Dovecot's Pigeonhole serves it on port 4190, next to the
//! scripts ISPConfig writes itself (`sieve_before`/`sieve_after`), which
//! are left alone. Z-Push 2.7.7 has no out-of-office support for IMAP
//! (`backend/imap/imap.php` `settingsOOF` reports it off).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::config::ImapSecurity;

/// Upper bound for a whole exchange with the server.
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest response line accepted.
pub const MAX_LINE: usize = 8 * 1024;
/// Largest literal (script) accepted.
pub const MAX_LITERAL: usize = 1024 * 1024;
/// Most lines in one response.
const MAX_RESPONSE_LINES: usize = 1000;

/// How to reach ManageSieve (`[sieve]`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SieveConfig {
    /// Host name, also used for TLS certificate verification.
    pub host: String,
    /// Port. Defaults to 4190.
    pub port: Option<u16>,
    /// `starttls` (the default), `tls` or `none`.
    #[serde(default = "default_security")]
    pub security: ImapSecurity,
    /// Name of the script rustsync creates when the user has no active
    /// one.
    #[serde(default = "default_script")]
    pub script: String,
}

fn default_security() -> ImapSecurity {
    ImapSecurity::Starttls
}

fn default_script() -> String {
    "rustsync".into()
}

impl SieveConfig {
    /// The port to connect to.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(4190)
    }
}

/// ManageSieve failures.
#[derive(Debug)]
pub enum SieveError {
    /// Network or TLS failure.
    Io(std::io::Error),
    /// The server took too long.
    Timeout,
    /// The login was refused.
    AuthFailed,
    /// The server answered NO or BYE.
    Rejected(String),
    /// The server sent something that is not ManageSieve, or too much.
    Protocol(&'static str),
}

impl fmt::Display for SieveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "ManageSieve I/O error: {e}"),
            Self::Timeout => f.write_str("ManageSieve timed out"),
            Self::AuthFailed => f.write_str("ManageSieve login rejected"),
            Self::Rejected(m) => write!(f, "ManageSieve refused: {m}"),
            Self::Protocol(m) => write!(f, "ManageSieve protocol error: {m}"),
        }
    }
}

impl std::error::Error for SieveError {}

impl From<std::io::Error> for SieveError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Boxed future returned by [`ScriptStore`] methods.
pub type SieveFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SieveError>> + Send + 'a>>;

/// The user's active Sieve script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    /// Its name.
    pub name: String,
    /// Its text.
    pub text: String,
}

/// Access to the user's Sieve scripts.
pub trait ScriptStore: Send + Sync {
    /// The active script, if there is one.
    fn active<'a>(&'a self, user: &'a str, password: &'a str) -> SieveFuture<'a, Option<Script>>;

    /// Stores a script and makes it the active one.
    fn put_active<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
        script: &'a Script,
    ) -> SieveFuture<'a, ()>;

    /// The name for a new script when the user has none.
    fn new_script_name(&self) -> String {
        default_script()
    }
}

/// One token of a response line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// An atom such as `OK` or `ACTIVE`.
    Atom(String),
    /// A quoted string or literal.
    Str(String),
    /// A response code in parentheses, as raw text.
    Code(String),
}

/// A tokenized line, and the size of the literal that follows it, if it
/// ends with one (`{n}` or `{n+}`).
///
/// # Errors
///
/// Returns [`SieveError::Protocol`] for malformed lines or oversized
/// literals.
pub fn tokenize(line: &[u8]) -> Result<(Vec<Token>, Option<usize>), SieveError> {
    let bad = SieveError::Protocol;
    let line = std::str::from_utf8(line).map_err(|_| bad("response is not UTF-8"))?;
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some(&(i, c)) = chars.peek() {
        match c {
            ' ' => {
                chars.next();
            }
            '"' => {
                chars.next();
                let mut s = String::new();
                loop {
                    match chars.next() {
                        Some((_, '"')) => break,
                        Some((_, '\\')) => match chars.next() {
                            Some((_, e)) => s.push(e),
                            None => return Err(bad("unterminated string")),
                        },
                        Some((_, ch)) => s.push(ch),
                        None => return Err(bad("unterminated string")),
                    }
                }
                out.push(Token::Str(s));
            }
            '(' => {
                let end = line[i..]
                    .find(')')
                    .ok_or(bad("unterminated response code"))?;
                out.push(Token::Code(line[i + 1..i + end].to_owned()));
                for _ in line[i..=i + end].chars() {
                    chars.next();
                }
            }
            '{' => {
                let end = line[i..].find('}').ok_or(bad("unterminated literal"))?;
                if i + end + 1 != line.len() {
                    return Err(bad("literal not at end of line"));
                }
                let n: usize = line[i + 1..i + end]
                    .trim_end_matches('+')
                    .parse()
                    .map_err(|_| bad("bad literal length"))?;
                if n > MAX_LITERAL {
                    return Err(bad("literal too large"));
                }
                return Ok((out, Some(n)));
            }
            _ => {
                let rest = &line[i..];
                let end = rest.find([' ', '(', '"', '{']).unwrap_or(rest.len());
                out.push(Token::Atom(rest[..end].to_owned()));
                for _ in rest[..end].chars() {
                    chars.next();
                }
            }
        }
    }
    Ok((out, None))
}

/// A complete response: data lines, then the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Lines before the status.
    pub lines: Vec<Vec<Token>>,
    /// Whether the status is OK.
    pub ok: bool,
    /// The status line's text.
    pub text: String,
}

/// A ManageSieve connection.
struct Conn<S> {
    io: BufReader<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    fn new(s: S) -> Self {
        Self {
            io: BufReader::new(s),
        }
    }

    fn into_inner(self) -> S {
        self.io.into_inner()
    }

    async fn line(&mut self) -> Result<Vec<u8>, SieveError> {
        let mut buf = Vec::new();
        let n = (&mut self.io)
            .take(MAX_LINE as u64 + 2)
            .read_until(b'\n', &mut buf)
            .await?;
        if n == 0 {
            return Err(SieveError::Protocol("connection closed"));
        }
        if !buf.ends_with(b"\n") {
            return Err(SieveError::Protocol("line too long"));
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        Ok(buf)
    }

    /// Reads one logical line, with literals folded in as strings.
    async fn tokens(&mut self) -> Result<Vec<Token>, SieveError> {
        let mut all = Vec::new();
        loop {
            let (mut toks, literal) = tokenize(&self.line().await?)?;
            all.append(&mut toks);
            let Some(n) = literal else {
                return Ok(all);
            };
            let mut data = vec![0u8; n];
            self.io.read_exact(&mut data).await?;
            let s =
                String::from_utf8(data).map_err(|_| SieveError::Protocol("script is not UTF-8"))?;
            all.push(Token::Str(s));
        }
    }

    async fn response(&mut self) -> Result<Response, SieveError> {
        let mut lines = Vec::new();
        for _ in 0..MAX_RESPONSE_LINES {
            let toks = self.tokens().await?;
            let status = match toks.first() {
                Some(Token::Atom(a)) => a.to_ascii_uppercase(),
                _ => String::new(),
            };
            if matches!(status.as_str(), "OK" | "NO" | "BYE") {
                let text = toks
                    .iter()
                    .skip(1)
                    .map(|t| match t {
                        Token::Str(s) | Token::Atom(s) | Token::Code(s) => s.as_str(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                return Ok(Response {
                    lines,
                    ok: status == "OK",
                    text,
                });
            }
            lines.push(toks);
        }
        Err(SieveError::Protocol("response too long"))
    }

    async fn ok(&mut self) -> Result<Response, SieveError> {
        let r = self.response().await?;
        if r.ok {
            Ok(r)
        } else {
            Err(SieveError::Rejected(r.text))
        }
    }

    async fn send(&mut self, data: &[u8]) -> Result<(), SieveError> {
        let w = self.io.get_mut();
        w.write_all(data).await?;
        w.flush().await?;
        Ok(())
    }
}

/// A ManageSieve quoted string.
fn quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars().filter(|c| *c != '\r' && *c != '\n') {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Whether the capability lines offer `name` (`"STARTTLS"`).
fn offers(r: &Response, name: &str) -> bool {
    r.lines.iter().any(|l| {
        matches!(l.first(), Some(Token::Str(s) | Token::Atom(s)) if s.eq_ignore_ascii_case(name))
    })
}

/// The ManageSieve client.
#[derive(Clone)]
pub struct ManageSieve {
    config: SieveConfig,
    tls: TlsConnector,
}

impl fmt::Debug for ManageSieve {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManageSieve")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// What one session does after logging in.
enum Job<'a> {
    Active,
    Put(&'a Script),
}

impl ManageSieve {
    /// Creates a client using the system's trusted root certificates.
    #[must_use]
    pub fn new(config: SieveConfig) -> Self {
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
        job: Job<'_>,
    ) -> Result<Option<Script>, SieveError> {
        let tcp = TcpStream::connect((self.config.host.as_str(), self.config.port())).await?;
        let name = ServerName::try_from(self.config.host.clone()).map_err(|e| {
            SieveError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;
        match self.config.security {
            ImapSecurity::None => {
                let mut c = Conn::new(tcp);
                c.ok().await?;
                session(&mut c, user, password, job).await
            }
            ImapSecurity::Tls => {
                let mut c = Conn::new(self.tls.connect(name, tcp).await?);
                c.ok().await?;
                session(&mut c, user, password, job).await
            }
            ImapSecurity::Starttls => {
                let mut c = Conn::new(tcp);
                let caps = c.ok().await?;
                if !offers(&caps, "STARTTLS") {
                    return Err(SieveError::Protocol("server does not offer STARTTLS"));
                }
                c.send(b"STARTTLS\r\n").await?;
                c.ok().await?;
                let mut c = Conn::new(self.tls.connect(name, c.into_inner()).await?);
                // RFC 5804 2.2: the server sends its capabilities again.
                c.ok().await?;
                session(&mut c, user, password, job).await
            }
        }
    }
}

async fn session<S: AsyncRead + AsyncWrite + Unpin>(
    c: &mut Conn<S>,
    user: &str,
    password: &str,
    job: Job<'_>,
) -> Result<Option<Script>, SieveError> {
    let token = STANDARD.encode(format!("\0{user}\0{password}"));
    c.send(format!("AUTHENTICATE \"PLAIN\" {}\r\n", quoted(&token)).as_bytes())
        .await?;
    let r = c.response().await?;
    if !r.ok {
        tracing::info!(user, reply = %r.text, "ManageSieve login refused");
        return Err(SieveError::AuthFailed);
    }
    let out = match job {
        Job::Active => {
            c.send(b"LISTSCRIPTS\r\n").await?;
            let list = c.ok().await?;
            let active = list.lines.iter().find_map(|l| match l.as_slice() {
                [Token::Str(name), Token::Atom(a)] if a.eq_ignore_ascii_case("ACTIVE") => {
                    Some(name.clone())
                }
                _ => None,
            });
            match active {
                None => None,
                Some(name) => {
                    c.send(format!("GETSCRIPT {}\r\n", quoted(&name)).as_bytes())
                        .await?;
                    let got = c.ok().await?;
                    let text = got
                        .lines
                        .iter()
                        .flatten()
                        .find_map(|t| match t {
                            Token::Str(s) => Some(s.clone()),
                            _ => None,
                        })
                        .unwrap_or_default();
                    Some(Script { name, text })
                }
            }
        }
        Job::Put(script) => {
            let body = script.text.replace("\r\n", "\n").replace('\n', "\r\n");
            c.send(
                format!(
                    "PUTSCRIPT {} {{{}+}}\r\n{body}\r\n",
                    quoted(&script.name),
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
            c.ok().await?;
            c.send(format!("SETACTIVE {}\r\n", quoted(&script.name)).as_bytes())
                .await?;
            c.ok().await?;
            None
        }
    };
    if c.send(b"LOGOUT\r\n").await.is_ok() {
        let _ = c.response().await;
    }
    Ok(out)
}

impl ScriptStore for ManageSieve {
    fn active<'a>(&'a self, user: &'a str, password: &'a str) -> SieveFuture<'a, Option<Script>> {
        Box::pin(async move {
            timeout(SESSION_TIMEOUT, self.run(user, password, Job::Active))
                .await
                .map_err(|_| SieveError::Timeout)?
        })
    }

    fn put_active<'a>(
        &'a self,
        user: &'a str,
        password: &'a str,
        script: &'a Script,
    ) -> SieveFuture<'a, ()> {
        Box::pin(async move {
            timeout(SESSION_TIMEOUT, self.run(user, password, Job::Put(script)))
                .await
                .map_err(|_| SieveError::Timeout)?
                .map(drop)
        })
    }

    fn new_script_name(&self) -> String {
        self.config.script.clone()
    }
}

/// An in-memory script store for tests.
#[cfg(test)]
pub mod fake {
    #![allow(
        clippy::unwrap_used,
        clippy::missing_panics_doc,
        clippy::must_use_candidate
    )]

    use std::sync::{Arc, Mutex};

    use super::{Script, ScriptStore, SieveError, SieveFuture};

    /// The active script, shared with the test.
    #[derive(Debug, Clone, Default)]
    pub struct FakeSieve(pub Arc<Mutex<(Option<Script>, bool)>>);

    impl FakeSieve {
        /// Makes every call fail (`true`).
        pub fn set_down(&self, down: bool) {
            self.0.lock().unwrap().1 = down;
        }

        /// The active script.
        pub fn script(&self) -> Option<Script> {
            self.0.lock().unwrap().0.clone()
        }
    }

    impl ScriptStore for FakeSieve {
        fn active<'a>(&'a self, _: &'a str, _: &'a str) -> SieveFuture<'a, Option<Script>> {
            let g = self.0.lock().unwrap();
            let r = if g.1 {
                Err(SieveError::Timeout)
            } else {
                Ok(g.0.clone())
            };
            Box::pin(async move { r })
        }

        fn put_active<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            script: &'a Script,
        ) -> SieveFuture<'a, ()> {
            let mut g = self.0.lock().unwrap();
            let r = if g.1 {
                Err(SieveError::Timeout)
            } else {
                g.0 = Some(script.clone());
                Ok(())
            };
            Box::pin(async move { r })
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Conn, Token, tokenize};

    fn s(v: &str) -> Token {
        Token::Str(v.into())
    }

    fn a(v: &str) -> Token {
        Token::Atom(v.into())
    }

    #[test]
    fn tokens() {
        assert_eq!(
            tokenize(br#""SIEVE" "fileinto vacation""#).unwrap(),
            (vec![s("SIEVE"), s("fileinto vacation")], None)
        );
        assert_eq!(
            tokenize(br#"NO (QUOTA/MAXSIZE) "Too \"big\"""#).unwrap(),
            (
                vec![
                    a("NO"),
                    Token::Code("QUOTA/MAXSIZE".into()),
                    s("Too \"big\"")
                ],
                None
            )
        );
        assert_eq!(tokenize(b"{12}").unwrap(), (vec![], Some(12)));
        assert_eq!(tokenize(br#""x" {3+}"#).unwrap(), (vec![s("x")], Some(3)));
        assert!(tokenize(b"\"open").is_err());
        assert!(tokenize(b"{9999999999}").is_err());
        assert!(tokenize(b"{3} x").is_err());
    }

    #[tokio::test]
    async fn responses_with_literals() {
        let data: &[u8] = b"\"roundcube\" ACTIVE\r\n\"old\"\r\nOK \"Listscripts completed.\"\r\n\
            {11}\r\nrequire [];\r\nOK\r\nNO (NONEXISTENT) \"no such script\"\r\n";
        let mut c = Conn::new(tokio::io::join(data, tokio::io::sink()));
        let r = c.response().await.unwrap();
        assert!(r.ok);
        assert_eq!(
            r.lines,
            vec![vec![s("roundcube"), a("ACTIVE")], vec![s("old")]]
        );
        let r = c.response().await.unwrap();
        assert_eq!(r.lines, vec![vec![s("require [];")]]);
        let r = c.response().await.unwrap();
        assert!(!r.ok);
        assert_eq!(r.text, "NONEXISTENT no such script");
    }
}
