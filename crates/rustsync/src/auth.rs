//! Authentication: HTTP Basic credentials checked by IMAP LOGIN.
//!
//! ISPConfig users authenticate against Dovecot, so rustsync never stores
//! passwords. Each check opens an IMAP connection, sends LOGIN, and LOGOUTs.
//! [`CachedAuthenticator`] remembers successful logins for a few minutes, so
//! a phone's steady stream of Ping and Sync requests does not cost a LOGIN
//! each.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ring::hmac;

use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use crate::config::{ImapConfig, ImapSecurity};

/// Upper bound for one complete login exchange.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest IMAP response line we read.
const MAX_LINE: usize = 8 * 1024;

/// The outcome of a credential check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResult {
    /// The server accepted the credentials.
    Accepted,
    /// The server rejected the credentials.
    Rejected,
}

/// A failure to reach a verdict (as opposed to a rejected password).
#[derive(Debug)]
pub enum AuthError {
    /// Network or TLS error talking to the IMAP server.
    Io(std::io::Error),
    /// The IMAP server sent something unexpected.
    Protocol(String),
    /// The exchange took longer than the timeout.
    Timeout,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "IMAP connection failed: {e}"),
            Self::Protocol(m) => write!(f, "IMAP protocol error: {m}"),
            Self::Timeout => f.write_str("IMAP login timed out"),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<std::io::Error> for AuthError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Boxed future returned by [`Authenticator::verify`].
pub type AuthFuture<'a> = Pin<Box<dyn Future<Output = Result<AuthResult, AuthError>> + Send + 'a>>;

/// Checks a user name and password.
pub trait Authenticator: Send + Sync {
    /// Verifies the credentials.
    fn verify<'a>(&'a self, user: &'a str, password: &'a str) -> AuthFuture<'a>;
}

/// Verifies credentials with IMAP LOGIN.
#[derive(Clone)]
pub struct ImapAuthenticator {
    config: ImapConfig,
    tls: TlsConnector,
}

impl ImapAuthenticator {
    /// Creates an authenticator, loading the system's trusted root certificates.
    #[must_use]
    pub fn new(config: ImapConfig) -> Self {
        let mut roots = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for err in &native.errors {
            tracing::warn!("loading system root certificate: {err}");
        }
        let (added, ignored) = roots.add_parsable_certificates(native.certs);
        tracing::debug!(added, ignored, "loaded root certificates");
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Self {
            config,
            tls: TlsConnector::from(Arc::new(tls)),
        }
    }

    async fn login(&self, user: &str, password: &str) -> Result<AuthResult, AuthError> {
        let (Some(user_q), Some(pass_q)) = (quote(user), quote(password)) else {
            // CR, LF or NUL can never be part of valid credentials.
            return Ok(AuthResult::Rejected);
        };
        let tcp = TcpStream::connect((self.config.host.as_str(), self.config.port())).await?;
        let server_name = ServerName::try_from(self.config.host.clone())
            .map_err(|e| AuthError::Protocol(format!("invalid IMAP host name: {e}")))?;
        match self.config.security {
            ImapSecurity::None => run_login(tcp, &user_q, &pass_q).await,
            ImapSecurity::Tls => {
                let tls = self.tls.connect(server_name, tcp).await?;
                run_login(tls, &user_q, &pass_q).await
            }
            ImapSecurity::Starttls => {
                let mut conn = BufReader::new(tcp);
                expect_greeting(&mut conn).await?;
                conn.get_mut().write_all(b"s1 STARTTLS\r\n").await?;
                expect_tagged_ok(&mut conn, "s1").await?;
                let tcp = conn.into_inner();
                let tls = self.tls.connect(server_name, tcp).await?;
                run_login_after_greeting(BufReader::new(tls), &user_q, &pass_q).await
            }
        }
    }
}

impl Authenticator for ImapAuthenticator {
    fn verify<'a>(&'a self, user: &'a str, password: &'a str) -> AuthFuture<'a> {
        Box::pin(async move {
            timeout(LOGIN_TIMEOUT, self.login(user, password))
                .await
                .map_err(|_| AuthError::Timeout)?
        })
    }
}

/// Most logins the cache holds; beyond that, new logins are not cached.
const CACHE_MAX_ENTRIES: usize = 10_000;

/// Remembers successful logins for a while.
///
/// Only an HMAC-SHA256 of the password is kept, under a key drawn at start-up,
/// so the cache never holds a password and dies with the process. Rejected
/// logins are never cached (every bad password reaches Dovecot, and the
/// fail2ban log line), and a rejection drops the user's cached login.
pub struct CachedAuthenticator<A> {
    inner: A,
    ttl: Duration,
    key: hmac::Key,
    entries: Mutex<HashMap<String, CacheEntry>>,
}

struct CacheEntry {
    tag: hmac::Tag,
    expires: Instant,
}

impl<A: Authenticator> CachedAuthenticator<A> {
    /// Wraps `inner`, remembering successful logins for `ttl`.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError::Io`] if the system random generator fails.
    pub fn new(inner: A, ttl: Duration) -> Result<Self, AuthError> {
        let key = hmac::Key::generate(hmac::HMAC_SHA256, &ring::rand::SystemRandom::new())
            .map_err(|_| AuthError::Io(std::io::Error::other("no system randomness")))?;
        Ok(Self {
            inner,
            ttl,
            key,
            entries: Mutex::new(HashMap::new()),
        })
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, CacheEntry>> {
        // A panic while holding the lock cannot leave the map inconsistent.
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cached(&self, user: &str, password: &str) -> bool {
        let entries = self.entries();
        entries.get(user).is_some_and(|e| {
            e.expires > Instant::now()
                && hmac::verify(&self.key, password.as_bytes(), e.tag.as_ref()).is_ok()
        })
    }

    fn remember(&self, user: &str, password: &str) {
        let now = Instant::now();
        let mut entries = self.entries();
        if entries.len() >= CACHE_MAX_ENTRIES {
            entries.retain(|_, e| e.expires > now);
            if entries.len() >= CACHE_MAX_ENTRIES && !entries.contains_key(user) {
                return;
            }
        }
        entries.insert(
            user.to_owned(),
            CacheEntry {
                tag: hmac::sign(&self.key, password.as_bytes()),
                expires: now + self.ttl,
            },
        );
    }

    fn forget(&self, user: &str) {
        self.entries().remove(user);
    }
}

impl<A: Authenticator> Authenticator for CachedAuthenticator<A> {
    fn verify<'a>(&'a self, user: &'a str, password: &'a str) -> AuthFuture<'a> {
        Box::pin(async move {
            if self.ttl.is_zero() {
                return self.inner.verify(user, password).await;
            }
            if self.cached(user, password) {
                return Ok(AuthResult::Accepted);
            }
            let result = self.inner.verify(user, password).await?;
            match result {
                AuthResult::Accepted => self.remember(user, password),
                AuthResult::Rejected => self.forget(user),
            }
            Ok(result)
        })
    }
}

async fn run_login<S>(stream: S, user: &str, pass: &str) -> Result<AuthResult, AuthError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut conn = BufReader::new(stream);
    expect_greeting(&mut conn).await?;
    run_login_after_greeting(conn, user, pass).await
}

async fn run_login_after_greeting<S>(
    mut conn: BufReader<S>,
    user: &str,
    pass: &str,
) -> Result<AuthResult, AuthError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let cmd = format!("a1 LOGIN {user} {pass}\r\n");
    conn.get_mut().write_all(cmd.as_bytes()).await?;
    let result = loop {
        let line = read_line(&mut conn).await?;
        if let Some(rest) = line.strip_prefix("a1 ") {
            break if starts_with_ci(rest, "OK") {
                AuthResult::Accepted
            } else if starts_with_ci(rest, "NO") {
                AuthResult::Rejected
            } else {
                return Err(AuthError::Protocol(format!(
                    "unexpected LOGIN reply: {rest}"
                )));
            };
        }
        // Untagged lines (capabilities, alerts) are skipped.
    };
    // Best effort; the verdict is already known.
    let _ = conn.get_mut().write_all(b"a2 LOGOUT\r\n").await;
    Ok(result)
}

async fn expect_greeting<S: AsyncRead + Unpin>(conn: &mut BufReader<S>) -> Result<(), AuthError> {
    let line = read_line(conn).await?;
    if starts_with_ci(&line, "* OK") {
        Ok(())
    } else {
        Err(AuthError::Protocol(format!("unexpected greeting: {line}")))
    }
}

async fn expect_tagged_ok<S: AsyncRead + Unpin>(
    conn: &mut BufReader<S>,
    tag: &str,
) -> Result<(), AuthError> {
    loop {
        let line = read_line(conn).await?;
        if let Some(rest) = line.strip_prefix(tag).and_then(|r| r.strip_prefix(' ')) {
            return if starts_with_ci(rest, "OK") {
                Ok(())
            } else {
                Err(AuthError::Protocol(format!("{tag} failed: {rest}")))
            };
        }
    }
}

async fn read_line<S: AsyncRead + Unpin>(conn: &mut BufReader<S>) -> Result<String, AuthError> {
    let mut buf = Vec::new();
    let mut limited = (&mut *conn).take(MAX_LINE as u64);
    let n = limited.read_until(b'\n', &mut buf).await?;
    if n == 0 {
        return Err(AuthError::Protocol("connection closed".into()));
    }
    if !buf.ends_with(b"\n") {
        return Err(AuthError::Protocol("response line too long".into()));
    }
    let s = String::from_utf8_lossy(&buf);
    Ok(s.trim_end_matches(['\r', '\n']).to_owned())
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// Quotes a string as an IMAP quoted string (RFC 3501/9051).
/// Returns `None` for values that cannot be quoted (CR, LF, NUL).
fn quote(s: &str) -> Option<String> {
    if s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return None;
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    Some(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::{
        AuthFuture, AuthResult, Authenticator, CachedAuthenticator, ImapAuthenticator, quote,
    };
    use crate::config::{ImapConfig, ImapSecurity};

    #[test]
    fn quotes_imap_strings() {
        assert_eq!(quote("bob").as_deref(), Some("\"bob\""));
        assert_eq!(quote(r#"p"a\ss"#).as_deref(), Some(r#""p\"a\\ss""#));
        assert_eq!(quote("a\r\nb"), None);
    }

    /// A one-connection fake IMAP server that accepts one password.
    async fn fake_imap(password: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut conn = BufReader::new(sock);
            conn.get_mut()
                .write_all(b"* OK [CAPABILITY IMAP4rev1] ready\r\n")
                .await
                .unwrap();
            let mut line = String::new();
            conn.read_line(&mut line).await.unwrap();
            let ok = line == format!("a1 LOGIN \"nuno@example.org\" \"{password}\"\r\n");
            let reply: &[u8] = if ok {
                b"* CAPABILITY IMAP4rev1\r\na1 OK Logged in\r\n"
            } else {
                b"a1 NO [AUTHENTICATIONFAILED] Authentication failed.\r\n"
            };
            conn.get_mut().write_all(reply).await.unwrap();
        });
        port
    }

    fn auth(port: u16) -> ImapAuthenticator {
        ImapAuthenticator::new(ImapConfig {
            host: "127.0.0.1".into(),
            port: Some(port),
            security: ImapSecurity::None,
        })
    }

    #[tokio::test]
    async fn accepts_correct_password() {
        let port = fake_imap("s3cret").await;
        let r = auth(port)
            .verify("nuno@example.org", "s3cret")
            .await
            .unwrap();
        assert_eq!(r, AuthResult::Accepted);
    }

    #[tokio::test]
    async fn rejects_wrong_password() {
        let port = fake_imap("s3cret").await;
        let r = auth(port)
            .verify("nuno@example.org", "wrong")
            .await
            .unwrap();
        assert_eq!(r, AuthResult::Rejected);
    }

    #[tokio::test]
    async fn rejects_crlf_injection_without_connecting() {
        // Port 9 (discard) would fail to connect: proves no connection is made.
        let r = auth(9).verify("x", "a\r\na2 LOGOUT").await.unwrap();
        assert_eq!(r, AuthResult::Rejected);
    }

    /// Accepts one password and counts the checks that reach it.
    struct Counting {
        password: &'static str,
        calls: Arc<AtomicUsize>,
    }

    impl Authenticator for Counting {
        fn verify<'a>(&'a self, _: &'a str, password: &'a str) -> AuthFuture<'a> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let ok = password == self.password;
            Box::pin(async move {
                Ok(if ok {
                    AuthResult::Accepted
                } else {
                    AuthResult::Rejected
                })
            })
        }
    }

    fn cached(ttl: Duration) -> (CachedAuthenticator<Counting>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let inner = Counting {
            password: "right",
            calls: calls.clone(),
        };
        (CachedAuthenticator::new(inner, ttl).unwrap(), calls)
    }

    #[tokio::test]
    async fn cache_skips_repeated_logins() {
        let (auth, calls) = cached(Duration::from_secs(60));
        for _ in 0..3 {
            assert_eq!(
                auth.verify("u", "right").await.unwrap(),
                AuthResult::Accepted
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Another user is checked separately.
        assert_eq!(
            auth.verify("v", "right").await.unwrap(),
            AuthResult::Accepted
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn cache_never_accepts_another_password() {
        let (auth, calls) = cached(Duration::from_secs(60));
        auth.verify("u", "right").await.unwrap();
        assert_eq!(
            auth.verify("u", "wrong").await.unwrap(),
            AuthResult::Rejected
        );
        assert_eq!(
            auth.verify("u", "wrong").await.unwrap(),
            AuthResult::Rejected
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3, "rejections are not cached");
        // The rejection dropped the cached login, so this goes to the server.
        assert_eq!(
            auth.verify("u", "right").await.unwrap(),
            AuthResult::Accepted
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn cache_entries_expire() {
        let (auth, calls) = cached(Duration::from_millis(20));
        auth.verify("u", "right").await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        auth.verify("u", "right").await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn zero_ttl_disables_the_cache() {
        let (auth, calls) = cached(Duration::ZERO);
        auth.verify("u", "right").await.unwrap();
        auth.verify("u", "right").await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
