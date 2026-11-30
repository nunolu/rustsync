//! The DAV client: HTTP/1.1 over TCP or TLS with hyper, one connection per
//! request (the DAV server normally runs on the same host).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};

use super::xml::{self, CALDAV, CARDDAV, CS, DAV, Response};
use super::{
    Collection, DavError, DavFuture, DavStore, Kind, Login, Object, Resource, TimeRange,
    encode_path, normalize_href,
};
use crate::config::DavConfig;
use crate::tz::Zone;

/// Longest a request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest response body accepted.
const MAX_RESPONSE: usize = 64 * 1024 * 1024;
/// Members fetched per multiget report.
const MULTIGET_BATCH: usize = 100;

/// Talks to the DAV server.
#[derive(Clone)]
pub struct DavClient {
    https: bool,
    host: String,
    port: u16,
    /// Base path, decoded, ending in `/`.
    base: String,
    /// Display names for collections rustsync creates.
    contacts_name: String,
    calendar_name: String,
    tasks_name: String,
    zone: Zone,
    /// Shared address books searched as the GAL.
    gal: Vec<String>,
    tls: TlsConnector,
}

impl std::fmt::Debug for DavClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DavClient")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

/// A response with its body.
struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl DavClient {
    /// Creates a client for the configured server, trusting the system's
    /// root certificates.
    ///
    /// # Errors
    ///
    /// Returns [`DavError::Config`] if the URL is not an `http` or `https`
    /// URL with a host, or the time zone is unknown.
    pub fn new(config: &DavConfig) -> Result<Self, DavError> {
        let uri: http::Uri = config
            .url
            .parse()
            .map_err(|e| DavError::Config(format!("{}: {e}", config.url)))?;
        let https = match uri.scheme_str() {
            Some("https") => true,
            Some("http") => false,
            _ => {
                return Err(DavError::Config(format!(
                    "{}: not an http(s) URL",
                    config.url
                )));
            }
        };
        let host = uri
            .host()
            .ok_or_else(|| DavError::Config(format!("{}: no host", config.url)))?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let mut base = normalize_href(uri.path());
        if !base.ends_with('/') {
            base.push('/');
        }
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let tls = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let zone = match &config.timezone {
            Some(name) => Zone::named(name)
                .ok_or_else(|| DavError::Config(format!("unknown time zone {name}")))?,
            None => Zone::system(),
        };
        let gal = config
            .gal
            .iter()
            .map(|h| {
                let mut h = normalize_href(h);
                if !h.ends_with('/') {
                    h.push('/');
                }
                h
            })
            .collect();
        Ok(Self {
            gal,
            https,
            host,
            port,
            base,
            contacts_name: config.contacts_name.clone(),
            calendar_name: config.calendar_name.clone(),
            tasks_name: config.tasks_name.clone(),
            zone,
            tls: TlsConnector::from(Arc::new(tls)),
        })
    }

    async fn send(
        &self,
        login: Login<'_>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<(&str, String)>,
    ) -> Result<Reply, DavError> {
        tokio::time::timeout(
            REQUEST_TIMEOUT,
            self.send_inner(login, method, path, headers, body),
        )
        .await
        .map_err(|_| DavError::Timeout)?
    }

    async fn send_inner(
        &self,
        login: Login<'_>,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Option<(&str, String)>,
    ) -> Result<Reply, DavError> {
        let tcp = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .map_err(DavError::Io)?;
        let method =
            Method::from_bytes(method.as_bytes()).map_err(|e| DavError::Http(e.to_string()))?;
        let host_header = if (self.https && self.port == 443) || (!self.https && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        };
        let auth = base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", login.user, login.password));
        let mut req = Request::builder()
            .method(method)
            .uri(encode_path(path))
            .header(http::header::HOST, host_header)
            .header(http::header::AUTHORIZATION, format!("Basic {auth}"))
            .header(
                http::header::USER_AGENT,
                concat!("rustsync/", env!("CARGO_PKG_VERSION")),
            );
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let (content_type, bytes) = match body {
            Some((ct, b)) => (Some(ct), Bytes::from(b)),
            None => (None, Bytes::new()),
        };
        if let Some(ct) = content_type {
            req = req.header(http::header::CONTENT_TYPE, ct);
        }
        let req = req
            .body(Full::new(bytes))
            .map_err(|e| DavError::Http(e.to_string()))?;

        let resp = if self.https {
            let name = ServerName::try_from(self.host.clone())
                .map_err(|e| DavError::Config(e.to_string()))?;
            let tls = self.tls.connect(name, tcp).await.map_err(DavError::Io)?;
            exchange(TokioIo::new(tls), req).await?
        } else {
            exchange(TokioIo::new(tcp), req).await?
        };
        match resp.status.as_u16() {
            401 | 403 => Err(DavError::Unauthorized),
            404 | 410 => Err(DavError::NotFound),
            412 => Err(DavError::Conflict),
            _ => Ok(resp),
        }
    }

    async fn propfind(
        &self,
        login: Login<'_>,
        path: &str,
        depth: &str,
        body: &str,
    ) -> Result<Vec<Response>, DavError> {
        let r = self
            .send(
                login,
                "PROPFIND",
                path,
                &[("Depth", depth)],
                Some(("application/xml; charset=utf-8", body.to_owned())),
            )
            .await?;
        if r.status.as_u16() != 207 {
            return Err(DavError::Status(r.status.as_u16()));
        }
        Ok(xml::parse_multistatus(&r.body)?)
    }

    async fn report(
        &self,
        login: Login<'_>,
        path: &str,
        depth: &str,
        body: String,
    ) -> Result<Vec<Response>, DavError> {
        let r = self
            .send(
                login,
                "REPORT",
                path,
                &[("Depth", depth)],
                Some(("application/xml; charset=utf-8", body)),
            )
            .await?;
        if r.status.as_u16() != 207 {
            return Err(DavError::Status(r.status.as_u16()));
        }
        Ok(xml::parse_multistatus(&r.body)?)
    }

    async fn discover(&self, login: Login<'_>) -> Result<Vec<Collection>, DavError> {
        // The principal; Radicale's is /<user>/.
        let principal = match self
            .propfind(login, &self.base, "0", xml::PROPFIND_PRINCIPAL)
            .await
        {
            Ok(r) => r
                .iter()
                .find_map(|x| x.prop(DAV, "current-user-principal"))
                .and_then(|p| p.hrefs.first())
                .map(|h| normalize_href(h)),
            Err(DavError::NotFound) => None,
            Err(e) => return Err(e),
        }
        .unwrap_or_else(|| format!("{}{}/", self.base, login.user));

        let homes = self
            .propfind(login, &principal, "0", xml::PROPFIND_HOMES)
            .await?;
        let mut home_paths: Vec<String> = Vec::new();
        for (ns, name) in [
            (CARDDAV, "addressbook-home-set"),
            (CALDAV, "calendar-home-set"),
        ] {
            for h in homes
                .iter()
                .filter_map(|r| r.prop(ns, name))
                .flat_map(|p| &p.hrefs)
            {
                let h = normalize_href(h);
                if !home_paths.contains(&h) {
                    home_paths.push(h);
                }
            }
        }
        if home_paths.is_empty() {
            home_paths.push(principal.clone());
        }

        let mut found = Vec::new();
        for home in &home_paths {
            let members = self
                .propfind(login, home, "1", xml::PROPFIND_COLLECTIONS)
                .await?;
            for r in &members {
                found.extend(collections_of(r));
            }
        }
        // ActiveSync devices expect a default folder of each kind.
        let home = home_paths[0].clone();
        if !found.iter().any(|c| c.kind == Kind::Contacts) {
            let href = format!("{home}contacts/");
            tracing::info!(user = %login.user, %href, "creating the default address book");
            let body = xml::mkcol_addressbook(&self.contacts_name);
            self.create(login, "MKCOL", &href, body).await?;
            found.push(Collection {
                href,
                name: self.contacts_name.clone(),
                kind: Kind::Contacts,
            });
        }
        if !found.iter().any(|c| c.kind == Kind::Calendar) {
            let href = format!("{home}calendar/");
            tracing::info!(user = %login.user, %href, "creating the default calendar");
            let body = xml::mkcalendar(&self.calendar_name, &["VEVENT", "VTODO"]);
            self.create(login, "MKCALENDAR", &href, body).await?;
            for kind in [Kind::Calendar, Kind::Tasks] {
                if kind == Kind::Calendar || !found.iter().any(|c| c.kind == Kind::Tasks) {
                    found.push(Collection {
                        href: href.clone(),
                        name: self.calendar_name.clone(),
                        kind,
                    });
                }
            }
        }
        if !found.iter().any(|c| c.kind == Kind::Tasks) {
            let href = format!("{home}tasks/");
            tracing::info!(user = %login.user, %href, "creating the default task list");
            let body = xml::mkcalendar(&self.tasks_name, &["VTODO"]);
            self.create(login, "MKCALENDAR", &href, body).await?;
            found.push(Collection {
                href,
                name: self.tasks_name.clone(),
                kind: Kind::Tasks,
            });
        }
        found.sort_by(|a, b| a.href.cmp(&b.href));
        Ok(found)
    }
}

impl DavClient {
    /// Creates a collection; one that exists already (405) is fine.
    async fn create(
        &self,
        login: Login<'_>,
        method: &str,
        href: &str,
        body: String,
    ) -> Result<(), DavError> {
        let r = self
            .send(
                login,
                method,
                href,
                &[],
                Some(("application/xml; charset=utf-8", body)),
            )
            .await?;
        if r.status.is_success() || r.status.as_u16() == 405 {
            Ok(())
        } else {
            Err(DavError::Status(r.status.as_u16()))
        }
    }
}

/// Sends one request on a new connection and reads the whole response.
async fn exchange<T>(io: TokioIo<T>, req: Request<Full<Bytes>>) -> Result<Reply, DavError>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| DavError::Http(e.to_string()))?;
    let driver = tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| DavError::Http(e.to_string()))?;
    let (parts, body) = resp.into_parts();
    let collected = Limited::new(body, MAX_RESPONSE).collect().await;
    driver.abort();
    let bytes = match collected {
        Ok(c) => c.to_bytes(),
        Err(e) if e.is::<http_body_util::LengthLimitError>() => return Err(DavError::TooLarge),
        Err(e) => return Err(DavError::Http(e.to_string())),
    };
    Ok(Reply {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// The collections a PROPFIND member describes (a calendar with both
/// events and tasks is both).
fn collections_of(r: &Response) -> Vec<Collection> {
    let href = normalize_href(&r.href);
    let href = if href.ends_with('/') {
        href
    } else {
        format!("{href}/")
    };
    let name = r.text(DAV, "displayname").map_or_else(
        || {
            href.trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned()
        },
        str::to_owned,
    );
    let mut out = Vec::new();
    if r.is(CARDDAV, "addressbook") {
        out.push(Collection {
            href: href.clone(),
            name: name.clone(),
            kind: Kind::Contacts,
        });
    }
    if r.is(CALDAV, "calendar") {
        let comps = r
            .prop(CALDAV, "supported-calendar-component-set")
            .map(|p| p.comps.clone())
            .unwrap_or_default();
        // No set means every component type (RFC 4791 5.2.3).
        let has = |c: &str| comps.is_empty() || comps.iter().any(|x| x.eq_ignore_ascii_case(c));
        if has("VEVENT") {
            out.push(Collection {
                href: href.clone(),
                name: name.clone(),
                kind: Kind::Calendar,
            });
        }
        if has("VTODO") {
            out.push(Collection {
                href,
                name,
                kind: Kind::Tasks,
            });
        }
    }
    out
}

fn etag_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(http::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

impl DavStore for DavClient {
    fn zone(&self) -> Zone {
        self.zone.clone()
    }

    fn gal_collections(&self) -> Vec<String> {
        self.gal.clone()
    }

    fn collections<'a>(&'a self, login: Login<'a>) -> DavFuture<'a, Vec<Collection>> {
        Box::pin(self.discover(login))
    }

    fn ctag<'a>(&'a self, login: Login<'a>, href: &'a str) -> DavFuture<'a, Option<String>> {
        Box::pin(async move {
            let r = self.propfind(login, href, "0", xml::PROPFIND_CTAG).await?;
            Ok(r.iter().find_map(|x| {
                x.text(CS, "getctag")
                    .or_else(|| x.text(DAV, "sync-token"))
                    .map(str::to_owned)
            }))
        })
    }

    fn list<'a>(
        &'a self,
        login: Login<'a>,
        collection: &'a Collection,
        range: Option<&'a TimeRange>,
    ) -> DavFuture<'a, Vec<Resource>> {
        Box::pin(async move {
            let href = collection.href.as_str();
            let comp = match collection.kind {
                Kind::Contacts => None,
                Kind::Calendar => Some("VEVENT"),
                Kind::Tasks => Some("VTODO"),
            };
            let responses = match comp {
                None => self.propfind(login, href, "1", xml::PROPFIND_ETAGS).await?,
                Some(comp) => {
                    let body = xml::calendar_query(comp, range.map(|r| r.start.as_str()));
                    self.report(login, href, "1", body).await?
                }
            };
            let me = normalize_href(href);
            Ok(responses
                .iter()
                .filter(|r| r.status.is_none_or(|s| (200..300).contains(&s)))
                .filter(|r| !r.is(DAV, "collection"))
                .filter_map(|r| {
                    let h = normalize_href(&r.href);
                    let etag = r.text(DAV, "getetag")?.to_owned();
                    (h != me).then_some(Resource { href: h, etag })
                })
                .collect())
        })
    }

    fn fetch<'a>(
        &'a self,
        login: Login<'a>,
        collection: &'a Collection,
        hrefs: &'a [String],
    ) -> DavFuture<'a, Vec<Object>> {
        Box::pin(async move {
            let calendar = collection.kind != Kind::Contacts;
            let (ns, data) = if calendar {
                (CALDAV, "calendar-data")
            } else {
                (CARDDAV, "address-data")
            };
            let mut out = Vec::new();
            for batch in hrefs.chunks(MULTIGET_BATCH) {
                let encoded: Vec<String> = batch.iter().map(|h| encode_path(h)).collect();
                let r = self
                    .report(
                        login,
                        &collection.href,
                        "1",
                        xml::multiget(calendar, &encoded),
                    )
                    .await?;
                for x in &r {
                    let (Some(etag), Some(text)) = (x.text(DAV, "getetag"), x.prop(ns, data))
                    else {
                        continue;
                    };
                    out.push(Object {
                        href: normalize_href(&x.href),
                        etag: etag.to_owned(),
                        data: text.text.clone(),
                    });
                }
            }
            Ok(out)
        })
    }

    fn put<'a>(
        &'a self,
        login: Login<'a>,
        href: &'a str,
        kind: Kind,
        data: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, Option<String>> {
        Box::pin(async move {
            let condition = match etag {
                None => ("If-None-Match", "*"),
                Some(e) => ("If-Match", e),
            };
            let r = self
                .send(
                    login,
                    "PUT",
                    href,
                    &[condition],
                    Some((kind.content_type(), data.to_owned())),
                )
                .await?;
            if !r.status.is_success() {
                return Err(DavError::Status(r.status.as_u16()));
            }
            Ok(etag_of(&r.headers))
        })
    }

    fn delete<'a>(
        &'a self,
        login: Login<'a>,
        href: &'a str,
        etag: Option<&'a str>,
    ) -> DavFuture<'a, ()> {
        Box::pin(async move {
            let headers: Vec<(&str, &str)> = etag.map(|e| ("If-Match", e)).into_iter().collect();
            match self.send(login, "DELETE", href, &headers, None).await {
                Ok(r) if r.status.is_success() => Ok(()),
                Ok(r) => Err(DavError::Status(r.status.as_u16())),
                Err(DavError::NotFound) => Ok(()),
                Err(e) => Err(e),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{DavClient, collections_of};
    use crate::config::DavConfig;
    use crate::dav::Kind;
    use crate::dav::xml::parse_multistatus;

    #[test]
    fn config_urls() {
        let c = |url: &str| {
            DavClient::new(&DavConfig {
                url: url.into(),
                ..DavConfig::default()
            })
        };
        let x = c("http://127.0.0.1:5232").unwrap();
        assert_eq!(
            (x.host.as_str(), x.port, x.base.as_str(), x.https),
            ("127.0.0.1", 5232, "/", false)
        );
        let x = c("https://dav.example.org/radicale").unwrap();
        assert_eq!(
            (x.port, x.base.as_str(), x.https),
            (443, "/radicale/", true)
        );
        assert!(c("ftp://x/").is_err());
        assert!(c("/just/a/path").is_err());
    }

    #[test]
    fn calendar_with_events_and_tasks_is_two_collections() {
        let r = parse_multistatus(
            r#"<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav"><response><href>/u/c</href>
<propstat><prop><resourcetype><collection/><C:calendar/></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat></response></multistatus>"#,
        )
        .unwrap();
        let cols = collections_of(&r[0]);
        assert_eq!(
            cols.iter().map(|c| c.kind).collect::<Vec<_>>(),
            [Kind::Calendar, Kind::Tasks]
        );
        assert_eq!(cols[0].href, "/u/c/");
        assert_eq!(cols[0].name, "c");
    }
}
