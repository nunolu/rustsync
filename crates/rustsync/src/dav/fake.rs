//! An in-memory DAV server for tests.

#![allow(
    clippy::unwrap_used,
    clippy::must_use_candidate,
    clippy::missing_panics_doc
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::{Collection, DavError, DavFuture, DavStore, Kind, Login, Object, Resource, TimeRange};

/// The server's content.
#[derive(Debug, Default)]
pub struct Server {
    /// Collections.
    pub collections: Vec<Collection>,
    /// Objects by href: (etag, data).
    pub objects: BTreeMap<String, (String, String)>,
    /// Counter for etags and ctags.
    pub version: u64,
    /// Make every call fail.
    pub down: bool,
    /// Requests seen, as `METHOD href`.
    pub log: Vec<String>,
    /// Shared address books searched as the GAL.
    pub gal: Vec<String>,
}

impl Server {
    /// Adds or replaces an object, as another client would.
    pub fn store(&mut self, href: &str, data: &str) -> String {
        self.version += 1;
        let etag = format!("\"{}\"", self.version);
        self.objects
            .insert(href.to_owned(), (etag.clone(), data.to_owned()));
        etag
    }

    fn knows(&self, href: &str) -> bool {
        self.collections.iter().any(|c| c.href == href) || self.gal.iter().any(|g| g == href)
    }

    fn check(&self) -> Result<(), DavError> {
        if self.down {
            Err(DavError::Io(std::io::Error::other("down")))
        } else {
            Ok(())
        }
    }

    fn ctag(&self, href: &str) -> String {
        let mut h = 0u64;
        for (k, (e, _)) in self.objects.range(href.to_owned()..) {
            if !k.starts_with(href) {
                break;
            }
            for b in k.bytes().chain(e.bytes()) {
                h = h.wrapping_mul(31).wrapping_add(u64::from(b));
            }
        }
        format!("ctag-{h}")
    }
}

/// A shared fake server.
#[derive(Debug, Clone, Default)]
pub struct FakeDav(pub Arc<Mutex<Server>>);

impl FakeDav {
    /// A server with one address book `/u/contacts/`.
    pub fn with_addressbook() -> Self {
        let dav = Self::default();
        dav.server().collections.push(Collection {
            href: "/u/contacts/".into(),
            name: "Contacts".into(),
            kind: Kind::Contacts,
        });
        dav
    }

    /// A server with an address book and a calendar `/u/calendar/` for
    /// events and tasks.
    pub fn with_calendar() -> Self {
        let dav = Self::with_addressbook();
        for kind in [Kind::Calendar, Kind::Tasks] {
            dav.server().collections.push(Collection {
                href: "/u/calendar/".into(),
                name: "Calendar".into(),
                kind,
            });
        }
        dav
    }

    /// The server content.
    pub fn server(&self) -> MutexGuard<'_, Server> {
        self.0.lock().unwrap()
    }
}

fn ready<'a, T: Send + 'a>(r: Result<T, DavError>) -> DavFuture<'a, T> {
    Box::pin(async move { r })
}

impl DavStore for FakeDav {
    fn gal_collections(&self) -> Vec<String> {
        self.server().gal.clone()
    }

    fn collections<'a>(&'a self, _login: Login<'a>) -> DavFuture<'a, Vec<Collection>> {
        let s = self.server();
        ready(s.check().map(|()| s.collections.clone()))
    }

    fn ctag<'a>(&'a self, _login: Login<'a>, href: &'a str) -> DavFuture<'a, Option<String>> {
        let mut s = self.server();
        s.log.push(format!("CTAG {href}"));
        let r = s.check().and_then(|()| {
            if s.knows(href) {
                Ok(Some(s.ctag(href)))
            } else {
                Err(DavError::NotFound)
            }
        });
        ready(r)
    }

    fn list<'a>(
        &'a self,
        _login: Login<'a>,
        collection: &'a Collection,
        _range: Option<&'a TimeRange>,
    ) -> DavFuture<'a, Vec<Resource>> {
        let href = collection.href.as_str();
        let want = match collection.kind {
            Kind::Contacts => "BEGIN:VCARD",
            Kind::Calendar => "BEGIN:VEVENT",
            Kind::Tasks => "BEGIN:VTODO",
        };
        let mut s = self.server();
        s.log.push(format!("LIST {href}"));
        let r = s.check().and_then(|()| {
            if !s.knows(href) {
                return Err(DavError::NotFound);
            }
            Ok(s.objects
                .iter()
                .filter(|(k, (_, d))| k.starts_with(href) && d.contains(want))
                .map(|(k, (e, _))| Resource {
                    href: k.clone(),
                    etag: e.clone(),
                })
                .collect())
        });
        ready(r)
    }

    fn fetch<'a>(
        &'a self,
        _login: Login<'a>,
        _collection: &'a Collection,
        hrefs: &'a [String],
    ) -> DavFuture<'a, Vec<Object>> {
        let mut s = self.server();
        s.log.push(format!("FETCH {}", hrefs.len()));
        let r = s.check().map(|()| {
            hrefs
                .iter()
                .filter_map(|h| {
                    s.objects.get(h).map(|(e, d)| Object {
                        href: h.clone(),
                        etag: e.clone(),
                        data: d.clone(),
                    })
                })
                .collect()
        });
        ready(r)
    }

    fn put<'a>(
        &'a self,
        _login: Login<'a>,
        href: &'a str,
        _kind: Kind,
        data: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, Option<String>> {
        let mut s = self.server();
        s.log.push(format!("PUT {href}"));
        if let Err(e) = s.check() {
            return ready(Err(e));
        }
        let current = s.objects.get(href).map(|(e, _)| e.clone());
        let ok = match (etag, current.as_deref()) {
            (None, None) => true,
            (Some(want), Some(have)) => want == have,
            _ => false,
        };
        if !ok {
            return ready(Err(DavError::Conflict));
        }
        let new = s.store(href, data);
        ready(Ok(Some(new)))
    }

    fn delete<'a>(
        &'a self,
        _login: Login<'a>,
        href: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, ()> {
        let mut s = self.server();
        s.log.push(format!("DELETE {href}"));
        if let Err(e) = s.check() {
            return ready(Err(e));
        }
        if let (Some(want), Some((have, _))) = (etag, s.objects.get(href))
            && want != have
        {
            return ready(Err(DavError::Conflict));
        }
        s.objects.remove(href);
        ready(Ok(()))
    }
}
