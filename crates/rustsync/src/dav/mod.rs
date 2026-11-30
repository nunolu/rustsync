//! CalDAV and CardDAV: the backend for contacts, calendars and tasks.
//!
//! [`DavStore`] is what the handlers use; [`client::DavClient`] talks to
//! the DAV server (Radicale) over HTTP with the user's own login, and
//! `fake::FakeDav` (test builds only) serves tests.
//!
//! Collections are found as RFC 6764/4791/6352 describe it and as Z-Push
//! 2.7.7 `backend/carddav/carddav.php` (`discoverAddressbooks`) does: the
//! principal from `current-user-principal`, the home sets from it, and the
//! address books and calendars as members of the homes. A user without an
//! address book gets one, since ActiveSync devices expect a default
//! Contacts folder.

pub mod client;
#[cfg(test)]
pub mod fake;
pub mod xml;

use std::fmt::Write as _;
use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};

/// What a collection holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Kind {
    /// An address book (vCards).
    Contacts,
    /// A calendar with events.
    Calendar,
    /// A calendar with tasks (VTODO).
    Tasks,
}

impl Kind {
    /// The short name used in folder keys.
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::Contacts => "card",
            Self::Calendar => "cal",
            Self::Tasks => "task",
        }
    }

    /// Parses [`Kind::tag`].
    #[must_use]
    pub fn from_tag(s: &str) -> Option<Self> {
        match s {
            "card" => Some(Self::Contacts),
            "cal" => Some(Self::Calendar),
            "task" => Some(Self::Tasks),
            _ => None,
        }
    }

    /// Content type of the objects.
    #[must_use]
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Contacts => "text/vcard; charset=utf-8",
            Self::Calendar | Self::Tasks => "text/calendar; charset=utf-8",
        }
    }

    /// File extension of new objects.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Self::Contacts => "vcf",
            Self::Calendar | Self::Tasks => "ics",
        }
    }
}

/// A collection on the DAV server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    /// Path, percent-decoded, ending in `/`.
    pub href: String,
    /// Display name (the last path segment if the server has none).
    pub name: String,
    /// What it holds.
    pub kind: Kind,
}

/// A member of a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    /// Path, percent-decoded.
    pub href: String,
    /// Entity tag.
    pub etag: String,
}

/// A member with its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    /// Path, percent-decoded.
    pub href: String,
    /// Entity tag.
    pub etag: String,
    /// vCard or iCalendar text.
    pub data: String,
}

/// A time range for calendar listings, in UTC (`YYYYMMDDTHHMMSSZ`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeRange {
    /// Start.
    pub start: String,
}

/// DAV failures.
#[derive(Debug)]
pub enum DavError {
    /// Network failure.
    Io(std::io::Error),
    /// HTTP protocol failure.
    Http(String),
    /// The server took too long.
    Timeout,
    /// The response was larger than allowed.
    TooLarge,
    /// The server rejected the login (401/403).
    Unauthorized,
    /// The resource does not exist (404/410).
    NotFound,
    /// The resource changed since it was read (412).
    Conflict,
    /// Another unexpected status.
    Status(u16),
    /// The response body is not valid WebDAV XML.
    Xml(xml::XmlError),
    /// The configured URL is not usable.
    Config(String),
}

impl std::fmt::Display for DavError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "DAV connection: {e}"),
            Self::Http(e) => write!(f, "DAV HTTP: {e}"),
            Self::Timeout => f.write_str("DAV server timed out"),
            Self::TooLarge => f.write_str("DAV response too large"),
            Self::Unauthorized => f.write_str("DAV server rejected the login"),
            Self::NotFound => f.write_str("DAV resource not found"),
            Self::Conflict => f.write_str("DAV resource changed meanwhile"),
            Self::Status(s) => write!(f, "DAV server answered {s}"),
            Self::Xml(e) => e.fmt(f),
            Self::Config(e) => write!(f, "DAV configuration: {e}"),
        }
    }
}

impl std::error::Error for DavError {}

impl From<xml::XmlError> for DavError {
    fn from(e: xml::XmlError) -> Self {
        Self::Xml(e)
    }
}

/// Boxed future returned by [`DavStore`] methods.
pub type DavFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, DavError>> + Send + 'a>>;

/// A user's login, passed to the DAV server as HTTP Basic.
#[derive(Clone, Copy)]
pub struct Login<'a> {
    /// User name.
    pub user: &'a str,
    /// Password.
    pub password: &'a str,
}

/// Access to the user's address books and calendars.
pub trait DavStore: Send + Sync {
    /// The zone for floating times and all-day items (`[dav] timezone`).
    fn zone(&self) -> crate::tz::Zone {
        crate::tz::Zone::utc()
    }

    /// Shared address books searched as the Global Address List besides
    /// the user's own (`[dav] gal`).
    fn gal_collections(&self) -> Vec<String> {
        Vec::new()
    }

    /// The user's collections, creating a default address book, calendar
    /// and task list if there is none.
    fn collections<'a>(&'a self, login: Login<'a>) -> DavFuture<'a, Vec<Collection>>;

    /// A tag that changes whenever the collection's content changes
    /// (`getctag` or `sync-token`); `None` if the server has neither.
    fn ctag<'a>(&'a self, login: Login<'a>, href: &'a str) -> DavFuture<'a, Option<String>>;

    /// The members of a collection of its kind: events of a calendar,
    /// to-dos of a task list. With a range, only events that end after its
    /// start.
    fn list<'a>(
        &'a self,
        login: Login<'a>,
        collection: &'a Collection,
        range: Option<&'a TimeRange>,
    ) -> DavFuture<'a, Vec<Resource>>;

    /// Fetches members of `collection` with their content. Members that are
    /// gone are left out.
    fn fetch<'a>(
        &'a self,
        login: Login<'a>,
        collection: &'a Collection,
        hrefs: &'a [String],
    ) -> DavFuture<'a, Vec<Object>>;

    /// Stores an object. `etag` `None` creates it (failing if it exists);
    /// otherwise it must still have that tag. Returns the new tag when the
    /// server sends one.
    fn put<'a>(
        &'a self,
        login: Login<'a>,
        href: &'a str,
        kind: Kind,
        data: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, Option<String>>;

    /// Deletes an object; gone already counts as done.
    fn delete<'a>(
        &'a self,
        login: Login<'a>,
        href: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, ()>;
}

/// A server path as rustsync keeps it: no scheme or host, percent-decoded.
#[must_use]
pub fn normalize_href(href: &str) -> String {
    let href = href.trim();
    let path = match href.find("://") {
        Some(i) => href[i + 3..].find('/').map_or("/", |j| &href[i + 3 + j..]),
        None => href,
    };
    percent_decode(path)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(h) = b.get(i + 1..i + 3)
            && let Ok(h) = std::str::from_utf8(h)
            && let Ok(v) = u8::from_str_radix(h, 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Percent-encodes a decoded path for a request line.
#[must_use]
pub fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// A new random object name, e.g. `3f2a...c1.vcf`.
#[must_use]
pub fn new_name(kind: Kind) -> String {
    let mut bytes = [0u8; 16];
    // Without randomness the name falls back to the time; collisions are
    // caught by the create precondition.
    if getrandom::fill(&mut bytes).is_err() {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        bytes = t.to_le_bytes();
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        let _ = write!(hex, "{b:02x}");
    }
    format!(
        "{}-{}-{}-{}-{}.{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
        kind.extension()
    )
}

#[cfg(test)]
mod tests {
    use super::{Kind, encode_path, new_name, normalize_href};

    #[test]
    fn hrefs() {
        assert_eq!(
            normalize_href("/nuno%40example.org/a%20b/"),
            "/nuno@example.org/a b/"
        );
        assert_eq!(normalize_href("https://dav.example/x/y.vcf"), "/x/y.vcf");
        assert_eq!(normalize_href("http://h"), "/");
        assert_eq!(
            encode_path("/nuno@example.org/a b/é"),
            "/nuno@example.org/a%20b/%C3%A9"
        );
        let n = new_name(Kind::Contacts);
        assert!(n.rsplit('.').next() == Some("vcf") && n.len() == 40, "{n}");
    }
}
