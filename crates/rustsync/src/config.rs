//! Configuration, loaded from a TOML file.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Top-level configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// HTTP listener. rustsync expects a reverse proxy (the ISPConfig vhost)
    /// in front of it for TLS, so this is normally a localhost address.
    #[serde(default = "default_listen")]
    pub listen: SocketAddr,
    /// IMAP server used for authentication and mail.
    pub imap: ImapConfig,
    /// SMTP submission server for outgoing mail. Defaults to the IMAP host,
    /// port 587 with STARTTLS (Postfix submission on ISPConfig).
    pub smtp: Option<SmtpConfig>,
    /// Where device and sync state is stored.
    #[serde(default)]
    pub state: StateConfig,
    /// Authentication settings.
    #[serde(default)]
    pub auth: AuthConfig,
    /// Push (Ping and long-poll Sync) settings.
    #[serde(default)]
    pub push: PushConfig,
    /// CalDAV/CardDAV server for contacts and calendars. Without it,
    /// devices see mail folders only.
    pub dav: Option<DavConfig>,
    /// ManageSieve, for out-of-office replies set from devices. Without
    /// it, devices see out of office as off and cannot change it.
    pub sieve: Option<crate::sieve::SieveConfig>,
    /// Autodiscover settings.
    #[serde(default)]
    pub autodiscover: AutodiscoverConfig,
}

/// Autodiscover: the URL devices are sent to.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutodiscoverConfig {
    /// The public ActiveSync URL, on the host name of the TLS certificate
    /// (`https://mail.example.org/Microsoft-Server-ActiveSync`). Without
    /// it, the URL is built from the request's `X-Forwarded-Host` or `Host`
    /// header, which is wrong when the proxy rewrites the host or when
    /// other domains' sites forward their autodiscover requests here.
    pub url: Option<String>,
}

/// CalDAV/CardDAV server (Radicale). Users log in with their own mail
/// address and password, which Radicale checks against Dovecot.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DavConfig {
    /// Base URL, e.g. `http://127.0.0.1:5232/`.
    pub url: String,
    /// Name of the address book created for users who have none.
    #[serde(default = "default_contacts_name")]
    pub contacts_name: String,
    /// Name of the calendar created for users who have none.
    #[serde(default = "default_calendar_name")]
    pub calendar_name: String,
    /// Name of the task list created for users who have none.
    #[serde(default = "default_tasks_name")]
    pub tasks_name: String,
    /// IANA zone for all-day items and times without a zone (before
    /// ActiveSync 16.0, devices see all-day items in it). Default: the
    /// server's zone.
    #[serde(default)]
    pub timezone: Option<String>,
    /// Seconds between checks of address books and calendars while a
    /// device waits for changes (DAV has no push).
    #[serde(default = "default_poll_interval")]
    pub poll_interval: u64,
    /// Shared address books searched as the Global Address List, as
    /// paths on the DAV server (e.g. `/shared/directory/`), besides the
    /// user's own address books. Users need read access to them.
    #[serde(default)]
    pub gal: Vec<String>,
}

impl Default for DavConfig {
    fn default() -> Self {
        Self {
            url: "http://127.0.0.1:5232/".into(),
            contacts_name: default_contacts_name(),
            calendar_name: default_calendar_name(),
            tasks_name: default_tasks_name(),
            timezone: None,
            poll_interval: default_poll_interval(),
            gal: Vec::new(),
        }
    }
}

fn default_contacts_name() -> String {
    "Contacts".into()
}

fn default_calendar_name() -> String {
    "Calendar".into()
}

fn default_tasks_name() -> String {
    "Tasks".into()
}

fn default_poll_interval() -> u64 {
    60
}

/// Push (Ping and long-poll Sync) settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushConfig {
    /// Shortest heartbeat accepted, in seconds. Shorter requests get Ping
    /// Status 5 (or Sync Status 14) with this value.
    #[serde(default = "default_min_heartbeat")]
    pub min_heartbeat: u32,
    /// Longest heartbeat accepted, in seconds. Keep it below the reverse
    /// proxy's read timeout. Longer requests get this value back.
    #[serde(default = "default_max_heartbeat")]
    pub max_heartbeat: u32,
    /// Most folders one Ping may watch (Ping Status 6 above).
    #[serde(default = "default_max_folders")]
    pub max_folders: usize,
    /// Seconds between checks of DAV collections while a device waits.
    /// Set from `[dav] poll_interval`.
    #[serde(skip, default = "default_poll_interval")]
    pub dav_poll_interval: u64,
}

impl Default for PushConfig {
    fn default() -> Self {
        Self {
            min_heartbeat: default_min_heartbeat(),
            max_heartbeat: default_max_heartbeat(),
            max_folders: default_max_folders(),
            dav_poll_interval: default_poll_interval(),
        }
    }
}

/// Exchange's default minimum heartbeat (MS-ASCMD 2.2.3.79.1).
fn default_min_heartbeat() -> u32 {
    60
}

/// Exchange's default maximum heartbeat: 59 minutes.
fn default_max_heartbeat() -> u32 {
    3540
}

fn default_max_folders() -> usize {
    300
}

/// Authentication settings.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    /// Seconds a successful login is remembered, so that every request
    /// (a phone sends one at least every heartbeat) does not cost an IMAP
    /// LOGIN. 0 checks every request against Dovecot.
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl: u64,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            cache_ttl: default_cache_ttl(),
        }
    }
}

fn default_cache_ttl() -> u64 {
    300
}

/// State database location.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateConfig {
    /// Path of the SQLite database file.
    #[serde(default = "default_state_path")]
    pub path: PathBuf,
}

impl Default for StateConfig {
    fn default() -> Self {
        Self {
            path: default_state_path(),
        }
    }
}

fn default_state_path() -> PathBuf {
    PathBuf::from("/var/lib/rustsync/state.db")
}

/// How to reach the IMAP server.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImapConfig {
    /// Host name, also used for TLS certificate verification.
    pub host: String,
    /// Port. Defaults to 993 for `tls`, 143 otherwise.
    pub port: Option<u16>,
    /// Transport security.
    #[serde(default)]
    pub security: ImapSecurity,
}

/// IMAP transport security.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImapSecurity {
    /// Implicit TLS (IMAPS, port 993).
    #[default]
    Tls,
    /// Plain connection upgraded with STARTTLS (port 143).
    Starttls,
    /// No TLS. Only acceptable for a Dovecot on localhost.
    None,
}

impl ImapConfig {
    /// The port to connect to.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.security {
            ImapSecurity::Tls => 993,
            ImapSecurity::Starttls | ImapSecurity::None => 143,
        })
    }
}

/// How to reach the SMTP submission server. Users log in with their own
/// credentials (SMTP AUTH), so Postfix applies its usual sender checks.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SmtpConfig {
    /// Host name, also used for TLS certificate verification.
    pub host: String,
    /// Port. Defaults to 465 for `tls`, 587 otherwise.
    pub port: Option<u16>,
    /// Transport security (same values as for IMAP). Defaults to `starttls`.
    #[serde(default = "default_smtp_security")]
    pub security: ImapSecurity,
}

fn default_smtp_security() -> ImapSecurity {
    ImapSecurity::Starttls
}

impl SmtpConfig {
    /// The port to connect to.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(match self.security {
            ImapSecurity::Tls => 465,
            ImapSecurity::Starttls | ImapSecurity::None => 587,
        })
    }
}

impl Config {
    /// The SMTP settings, falling back to the IMAP host on port 587.
    #[must_use]
    pub fn smtp(&self) -> SmtpConfig {
        self.smtp.clone().unwrap_or_else(|| SmtpConfig {
            host: self.imap.host.clone(),
            port: None,
            security: default_smtp_security(),
        })
    }
}

fn default_listen() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8080))
}

/// Errors while loading configuration.
#[derive(Debug)]
pub enum ConfigError {
    /// The file could not be read.
    Io(std::io::Error),
    /// The file is not valid TOML or does not match the schema.
    Parse(toml::de::Error),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "cannot read config: {e}"),
            Self::Parse(e) => write!(f, "invalid config: {e}"),
        }
    }
}

impl std::error::Error for ConfigError {}

impl Config {
    /// Loads configuration from a TOML file.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] if the file cannot be read or parsed.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        Self::parse(&text)
    }

    /// Parses configuration from TOML text.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::Parse`] if the text is invalid.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(ConfigError::Parse)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Config, ImapSecurity};

    #[test]
    fn parses_minimal_config() {
        let c = Config::parse("[imap]\nhost = \"localhost\"\nsecurity = \"none\"\n").unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:8080");
        assert_eq!(c.imap.security, ImapSecurity::None);
        assert_eq!(c.imap.port(), 143);
        assert_eq!(c.auth.cache_ttl, 300);
        assert_eq!((c.push.min_heartbeat, c.push.max_heartbeat), (60, 3540));
        let smtp = c.smtp();
        assert_eq!(
            (smtp.host.as_str(), smtp.port(), smtp.security),
            ("localhost", 587, ImapSecurity::Starttls)
        );
        let c = Config::parse("[imap]\nhost = \"a\"\n[smtp]\nhost = \"b\"\nsecurity = \"tls\"\n")
            .unwrap();
        assert_eq!(c.smtp().port(), 465);
    }

    #[test]
    fn example_config_parses() {
        let c = Config::parse(include_str!("../../../rustsync.example.toml")).unwrap();
        assert_eq!(c.smtp().host, "mail.example.org");
        assert_eq!(c.smtp().port(), 587);
        let dav = c.dav.unwrap();
        assert_eq!(dav.url, "http://127.0.0.1:5232/");
        assert_eq!(
            (dav.contacts_name.as_str(), dav.poll_interval),
            ("Contacts", 60)
        );
    }

    #[test]
    fn rejects_unknown_keys() {
        assert!(Config::parse("[imap]\nhost = \"x\"\nhots = 1\n").is_err());
    }
}
