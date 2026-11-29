//! WebDAV XML: `multistatus` responses (RFC 4918 13) and request bodies.
//!
//! The parser keeps only what rustsync asks for: each `response` with its
//! `href`, its own `status`, and the properties of its successful
//! `propstat`s. External entities are never resolved (quick-xml has no DTD
//! support), and element count and depth are limited.

use std::borrow::Cow;

use quick_xml::NsReader;
use quick_xml::events::Event;
use quick_xml::name::ResolveResult;

/// The DAV namespace.
pub const DAV: &str = "DAV:";
/// CardDAV (RFC 6352).
pub const CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
/// CalDAV (RFC 4791).
pub const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
/// Calendar Server extensions (`getctag`).
pub const CS: &str = "http://calendarserver.org/ns/";

/// Most elements in one response body.
const MAX_ELEMENTS: usize = 2_000_000;
/// Deepest element nesting.
const MAX_DEPTH: usize = 64;

/// A malformed or oversized response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlError(pub String);

impl std::fmt::Display for XmlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid WebDAV XML: {}", self.0)
    }
}

impl std::error::Error for XmlError {}

/// One property of a response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prop {
    /// Namespace URI.
    pub ns: String,
    /// Local name.
    pub name: String,
    /// All text inside it.
    pub text: String,
    /// Texts of `DAV:href` elements inside it.
    pub hrefs: Vec<String>,
    /// Namespaced names of its child elements (`resourcetype`).
    pub children: Vec<(String, String)>,
    /// `name` attributes of CalDAV `comp` elements inside it.
    pub comps: Vec<String>,
}

/// One `response` element.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Response {
    /// The resource.
    pub href: String,
    /// The response's own status code, if it has one (a 404 in a
    /// `sync-collection` report).
    pub status: Option<u16>,
    /// Properties from `propstat`s with a 2xx status.
    pub props: Vec<Prop>,
}

impl Response {
    /// The property `ns`:`name`.
    #[must_use]
    pub fn prop(&self, ns: &str, name: &str) -> Option<&Prop> {
        self.props.iter().find(|p| p.ns == ns && p.name == name)
    }

    /// The trimmed text of a property, if not empty.
    #[must_use]
    pub fn text(&self, ns: &str, name: &str) -> Option<&str> {
        self.prop(ns, name)
            .map(|p| p.text.trim())
            .filter(|t| !t.is_empty())
    }

    /// Whether `resourcetype` contains `ns`:`name`.
    #[must_use]
    pub fn is(&self, ns: &str, name: &str) -> bool {
        self.prop(DAV, "resourcetype")
            .is_some_and(|p| p.children.iter().any(|(n, l)| n == ns && l == name))
    }
}

/// Where the parser is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Level {
    Other,
    Response,
    ResponseHref,
    ResponseStatus,
    Propstat,
    Prop,
    PropstatStatus,
    /// Inside a property, at this depth below it (0 = the property).
    Property(usize),
}

/// Parses a `multistatus` body.
///
/// # Errors
///
/// Returns [`XmlError`] if the body is not well-formed or breaks a limit.
#[allow(clippy::too_many_lines)]
pub fn parse_multistatus(body: &str) -> Result<Vec<Response>, XmlError> {
    let mut reader = NsReader::from_str(body);
    reader.config_mut().trim_text(false);
    let mut out = Vec::new();
    let mut stack: Vec<Level> = Vec::new();
    let mut cur = Response::default();
    let mut pending: Vec<Prop> = Vec::new();
    let mut prop = Prop::default();
    let mut propstat_ok = false;
    let mut status_text = String::new();
    let mut in_href = false;
    let mut count = 0usize;

    loop {
        let (ns, ev) = reader
            .read_resolved_event()
            .map_err(|e| XmlError(e.to_string()))?;
        let ns: Option<String> = match ns {
            ResolveResult::Bound(n) => Some(n.as_ref().to_owned()),
            _ => None,
        };
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                count += 1;
                if count > MAX_ELEMENTS || stack.len() >= MAX_DEPTH {
                    return Err(XmlError("too many elements".into()));
                }
                let empty = matches!(ev, Event::Empty(_));
                let local = e.local_name().as_ref().to_owned();
                let is_dav = ns.as_deref() == Some(DAV);
                let parent = stack.last().copied();
                let level = match (parent, is_dav, local.as_str()) {
                    (None | Some(Level::Other), true, "response") => {
                        cur = Response::default();
                        Level::Response
                    }
                    (Some(Level::Response), true, "href") => Level::ResponseHref,
                    (Some(Level::Response), true, "status") => {
                        status_text.clear();
                        Level::ResponseStatus
                    }
                    (Some(Level::Response), true, "propstat") => {
                        pending.clear();
                        propstat_ok = false;
                        Level::Propstat
                    }
                    (Some(Level::Propstat), true, "prop") => Level::Prop,
                    (Some(Level::Propstat), true, "status") => {
                        status_text.clear();
                        Level::PropstatStatus
                    }
                    (Some(Level::Prop), _, _) => {
                        prop = Prop {
                            ns: ns.clone().unwrap_or_default(),
                            name: local.clone(),
                            ..Prop::default()
                        };
                        Level::Property(0)
                    }
                    (Some(Level::Property(d)), _, _) => {
                        if d == 0 {
                            prop.children
                                .push((ns.clone().unwrap_or_default(), local.clone()));
                        }
                        if is_dav && local == "href" {
                            in_href = true;
                            prop.hrefs.push(String::new());
                        }
                        if ns.as_deref() == Some(CALDAV)
                            && local == "comp"
                            && let Ok(Some(a)) = e.try_get_attribute("name")
                        {
                            prop.comps.push(a.value.into_owned());
                        }
                        Level::Property(d + 1)
                    }
                    _ => Level::Other,
                };
                if empty {
                    close(
                        level,
                        &mut cur,
                        &mut pending,
                        &mut prop,
                        &mut propstat_ok,
                        &status_text,
                        &mut out,
                        &mut in_href,
                    );
                } else {
                    stack.push(level);
                }
            }
            Event::End(_) => {
                let Some(level) = stack.pop() else {
                    return Err(XmlError("unbalanced end tag".into()));
                };
                close(
                    level,
                    &mut cur,
                    &mut pending,
                    &mut prop,
                    &mut propstat_ok,
                    &status_text,
                    &mut out,
                    &mut in_href,
                );
            }
            Event::Text(ref t) => {
                let s = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                push_text(
                    stack.last().copied(),
                    &s,
                    &mut cur,
                    &mut prop,
                    &mut status_text,
                    in_href,
                );
            }
            Event::CData(ref t) => {
                let s = t.xml_content(quick_xml::XmlVersion::Implicit1_0);
                push_text(
                    stack.last().copied(),
                    &s,
                    &mut cur,
                    &mut prop,
                    &mut status_text,
                    in_href,
                );
            }
            Event::GeneralRef(ref r) => {
                let s: Cow<'_, str> = match r.resolve_char_ref() {
                    Ok(Some(c)) => Cow::Owned(c.to_string()),
                    Ok(None) => {
                        let name = r.xml_content(quick_xml::XmlVersion::Implicit1_0);
                        match name.as_ref() {
                            "amp" => "&".into(),
                            "lt" => "<".into(),
                            "gt" => ">".into(),
                            "quot" => "\"".into(),
                            "apos" => "'".into(),
                            _ => return Err(XmlError(format!("unknown entity &{name};"))),
                        }
                    }
                    Err(e) => return Err(XmlError(e.to_string())),
                };
                push_text(
                    stack.last().copied(),
                    &s,
                    &mut cur,
                    &mut prop,
                    &mut status_text,
                    in_href,
                );
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err(XmlError("unexpected end of document".into()));
    }
    Ok(out)
}

fn push_text(
    level: Option<Level>,
    s: &str,
    cur: &mut Response,
    prop: &mut Prop,
    status: &mut String,
    in_href: bool,
) {
    match level {
        Some(Level::ResponseHref) => cur.href.push_str(s),
        Some(Level::ResponseStatus | Level::PropstatStatus) => status.push_str(s),
        Some(Level::Property(_)) => {
            prop.text.push_str(s);
            if in_href && let Some(h) = prop.hrefs.last_mut() {
                h.push_str(s);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn close(
    level: Level,
    cur: &mut Response,
    pending: &mut Vec<Prop>,
    prop: &mut Prop,
    propstat_ok: &mut bool,
    status: &str,
    out: &mut Vec<Response>,
    in_href: &mut bool,
) {
    match level {
        Level::Response => {
            cur.href = cur.href.trim().to_owned();
            out.push(std::mem::take(cur));
        }
        Level::ResponseStatus => cur.status = status_code(status),
        Level::PropstatStatus => {
            *propstat_ok = status_code(status).is_some_and(|c| (200..300).contains(&c));
        }
        Level::Propstat => {
            if *propstat_ok {
                cur.props.append(pending);
            }
            pending.clear();
        }
        Level::Property(0) => pending.push(std::mem::take(prop)),
        Level::Property(_) if *in_href => {
            *in_href = false;
            if let Some(h) = prop.hrefs.last_mut() {
                *h = h.trim().to_owned();
            }
        }
        _ => {}
    }
}

/// `HTTP/1.1 200 OK` to 200.
fn status_code(line: &str) -> Option<u16> {
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Escapes text for an XML element.
#[must_use]
pub fn escape(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}

/// PROPFIND for the principal.
pub const PROPFIND_PRINCIPAL: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:current-user-principal/></d:prop></d:propfind>"#;

/// PROPFIND for the home sets of a principal.
pub const PROPFIND_HOMES: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav" xmlns:cal="urn:ietf:params:xml:ns:caldav">
<d:prop><card:addressbook-home-set/><cal:calendar-home-set/></d:prop></d:propfind>"#;

/// PROPFIND for the collections in a home.
pub const PROPFIND_COLLECTIONS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/" xmlns:cal="urn:ietf:params:xml:ns:caldav">
<d:prop><d:resourcetype/><d:displayname/><cs:getctag/><d:sync-token/><cal:supported-calendar-component-set/></d:prop></d:propfind>"#;

/// PROPFIND for a collection's change tag.
pub const PROPFIND_CTAG: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:" xmlns:cs="http://calendarserver.org/ns/">
<d:prop><cs:getctag/><d:sync-token/></d:prop></d:propfind>"#;

/// PROPFIND for the members of a collection and their ETags.
pub const PROPFIND_ETAGS: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<d:propfind xmlns:d="DAV:"><d:prop><d:resourcetype/><d:getetag/></d:prop></d:propfind>"#;

/// Extended MKCOL body for a new address book (RFC 5689).
#[must_use]
pub fn mkcol_addressbook(name: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<d:mkcol xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav"><d:set><d:prop>
<d:resourcetype><d:collection/><card:addressbook/></d:resourcetype>
<d:displayname>{}</d:displayname></d:prop></d:set></d:mkcol>"#,
        escape(name)
    )
}

/// MKCALENDAR body for a calendar of the given components (RFC 4791 5.3.1).
#[must_use]
pub fn mkcalendar(name: &str, comps: &[&str]) -> String {
    let mut set = String::new();
    for c in comps {
        set.push_str(r#"<c:comp name=""#);
        set.push_str(&escape(c));
        set.push_str(r#""/>"#);
    }
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:mkcalendar xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:set><d:prop>
<d:displayname>{}</d:displayname><c:supported-calendar-component-set>{set}</c:supported-calendar-component-set>
</d:prop></d:set></c:mkcalendar>"#,
        escape(name)
    )
}

/// A calendar-query REPORT for the ETags of one component type, from
/// `start` on (RFC 4791 7.8).
#[must_use]
pub fn calendar_query(comp: &str, start: Option<&str>) -> String {
    let range = start.map_or_else(String::new, |s| {
        format!(r#"<c:time-range start="{}"/>"#, escape(s))
    });
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/></d:prop>
<c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="{}">{range}</c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
        escape(comp)
    )
}

/// `addressbook-multiget` or `calendar-multiget` for `hrefs`.
#[must_use]
pub fn multiget(calendar: bool, hrefs: &[String]) -> String {
    let (ns, root, data) = if calendar {
        (CALDAV, "calendar-multiget", "calendar-data")
    } else {
        (CARDDAV, "addressbook-multiget", "address-data")
    };
    let mut body = format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<x:{root} xmlns:d="DAV:" xmlns:x="{ns}"><d:prop><d:getetag/><x:{data}/></d:prop>"#
    );
    for h in hrefs {
        body.push_str("<d:href>");
        body.push_str(&escape(h));
        body.push_str("</d:href>");
    }
    body.push_str("</x:");
    body.push_str(root);
    body.push('>');
    body
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{CALDAV, CARDDAV, CS, DAV, multiget, parse_multistatus};

    #[test]
    fn parses_radicale_collections() {
        let body = r#"<?xml version='1.0' encoding='utf-8'?>
<multistatus xmlns="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:CR="urn:ietf:params:xml:ns:carddav" xmlns:CS="http://calendarserver.org/ns/">
<response><href>/nuno%40example.org/</href><propstat><prop><resourcetype><principal /><collection /></resourcetype></prop><status>HTTP/1.1 200 OK</status></propstat>
<propstat><prop><CS:getctag /></prop><status>HTTP/1.1 404 Not Found</status></propstat></response>
<response><href>/nuno%40example.org/contacts/</href><propstat><prop><resourcetype><CR:addressbook /><collection /></resourcetype>
<displayname>Contacts &amp; friends</displayname><CS:getctag>"abc"</CS:getctag></prop><status>HTTP/1.1 200 OK</status></propstat></response>
<response><href>/nuno%40example.org/cal/</href><propstat><prop><resourcetype><C:calendar /><collection /></resourcetype>
<C:supported-calendar-component-set><C:comp name="VEVENT" /><C:comp name="VTODO" /></C:supported-calendar-component-set></prop><status>HTTP/1.1 200 OK</status></propstat></response>
</multistatus>"#;
        let r = parse_multistatus(body).unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].href, "/nuno%40example.org/");
        assert!(r[0].prop(CS, "getctag").is_none(), "404 propstat dropped");
        assert!(r[1].is(CARDDAV, "addressbook"));
        assert_eq!(r[1].text(DAV, "displayname"), Some("Contacts & friends"));
        assert_eq!(r[1].text(CS, "getctag"), Some("\"abc\""));
        assert!(r[2].is(CALDAV, "calendar"));
        assert_eq!(
            r[2].prop(CALDAV, "supported-calendar-component-set")
                .unwrap()
                .comps,
            ["VEVENT", "VTODO"]
        );
    }

    #[test]
    fn parses_hrefs_status_and_data() {
        let body = r#"<d:multistatus xmlns:d="DAV:" xmlns:card="urn:ietf:params:xml:ns:carddav">
<d:response><d:href>/a/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/nuno/</d:href></d:current-user-principal></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
<d:response><d:href>/a/x.vcf</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>
<d:response><d:href>/a/y.vcf</d:href><d:propstat><d:prop><d:getetag>"1"</d:getetag><card:address-data><![CDATA[BEGIN:VCARD
END:VCARD]]></card:address-data></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
</d:multistatus>"#;
        let r = parse_multistatus(body).unwrap();
        assert_eq!(
            r[0].prop(DAV, "current-user-principal").unwrap().hrefs,
            ["/nuno/"]
        );
        assert_eq!(r[1].status, Some(404));
        assert_eq!(
            r[2].text(CARDDAV, "address-data"),
            Some("BEGIN:VCARD\nEND:VCARD")
        );
    }

    #[test]
    fn rejects_bad_xml() {
        assert!(parse_multistatus("<d:multistatus xmlns:d=\"DAV:\"><d:response>").is_err());
        assert!(parse_multistatus("<a>&foo;</a>").is_err());
        let deep = "<a>".repeat(100) + &"</a>".repeat(100);
        assert!(parse_multistatus(&deep).is_err());
    }

    #[test]
    fn multiget_escapes_hrefs() {
        let b = multiget(false, &["/a/b&c.vcf".into()]);
        assert!(b.contains("<d:href>/a/b&amp;c.vcf</d:href>"));
        assert!(b.contains("addressbook-multiget"));
    }
}
