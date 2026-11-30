//! Converts an RFC 5322 message into ActiveSync Email `ApplicationData`.
//!
//! Ported from Z-Push 2.7.7 `backend/imap/imap.php` (`GetMessage`) and the
//! field order of `lib/syncobjects/syncmail.php` (ActiveSync 14.0 and later):
//!
//! - The body type is the best of the requested types: HTML, then MIME,
//!   then plain text. MIME wins whenever the device asked for it, for iOS
//!   devices that prefer HTML, and for S/MIME messages.
//! - MIME bodies are the original message and are never truncated; plain
//!   and HTML bodies are cut at the requested size on a character boundary.
//! - `DateReceived` comes from the `Date` header, falling back to the IMAP
//!   INTERNALDATE.
//! - Importance comes from `Importance` or `X-Priority`; normal otherwise.
//!
//! - Attachments are listed with a file reference
//!   `<collection>:<uid>:<part>` that ItemOperations resolves (Z-Push uses
//!   the same `folderid:id:part` shape). Inline parts are marked inline.

use std::fmt::Write as _;

use mail_parser::{Address, Message, MessageParser, MimeHeaders as _, PartType};
use rustsync_eas::codepage::{air_sync_base as asb, email as em, email2 as em2};
use rustsync_wbxml::{Element, Node};
use serde::{Deserialize, Serialize};

use crate::imap::{Flags, RawMessage};

/// ActiveSync body types (MS-ASAIRS 2.2.2.22.1).
pub mod body_type {
    /// Plain text.
    pub const PLAIN: u8 = 1;
    /// HTML.
    pub const HTML: u8 = 2;
    /// RTF (not produced).
    pub const RTF: u8 = 3;
    /// Full MIME message.
    pub const MIME: u8 = 4;
}

/// Longest preview the protocol allows (MS-ASAIRS 2.2.2.37).
const MAX_PREVIEW: usize = 255;
/// Code page id for UTF-8.
const CPID_UTF8: &str = "65001";

/// One `BodyPreference` from the device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BodyPreference {
    /// Requested body type.
    pub kind: u8,
    /// Truncate the body to this many bytes.
    pub truncation: Option<u32>,
    /// Send no data at all when the body would be truncated.
    pub all_or_none: bool,
    /// Preview length (ActiveSync 14.0 and later).
    pub preview: Option<u32>,
}

/// How the device wants messages rendered.
#[derive(Debug, Clone, Copy)]
pub struct Rendering<'a> {
    /// The device's body preferences.
    pub prefs: &'a [BodyPreference],
    /// iOS devices (`iPhone`, `iPad`, `iPod`) get MIME instead of HTML.
    pub ios: bool,
    /// Collection the message is in, for attachment file references.
    pub collection_id: &'a str,
    /// How to show meeting invitations; `None` shows them as plain mail.
    pub meetings: Option<Meetings<'a>>,
}

/// What showing a meeting invitation needs.
#[derive(Debug, Clone, Copy)]
pub struct Meetings<'a> {
    /// The calendar conversion settings.
    pub calendar: crate::event::Options<'a>,
    /// Whether the device knows `email2:MeetingMessageType` (14.1 and
    /// later).
    pub message_type: bool,
}

impl<'a> Meetings<'a> {
    /// The settings for a request.
    #[must_use]
    pub fn new(
        ctx: &'a crate::handlers::Context,
        zone: &'a crate::tz::Zone,
        prefs: &'a [BodyPreference],
    ) -> Self {
        use rustsync_eas::ProtocolVersion as V;
        Self {
            calendar: crate::event::Options {
                v16: ctx.version >= V::V16_0,
                user: &ctx.credentials.user,
                zone,
                prefs,
            },
            message_type: ctx.version >= V::V14_1,
        }
    }
}

impl Rendering<'_> {
    /// Whether `device_type` is an Apple iOS device, as Z-Push checks.
    #[must_use]
    pub fn is_ios(device_type: &str) -> bool {
        ["iphone", "ipad", "ipod"]
            .iter()
            .any(|t| device_type.eq_ignore_ascii_case(t))
    }

    fn pref(&self, kind: u8) -> Option<&BodyPreference> {
        self.prefs.iter().find(|p| p.kind == kind)
    }
}

/// S/MIME classification of a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Smime {
    None,
    Signed,
    Encrypted,
}

/// Detects S/MIME by the top-level content type.
fn smime_kind(m: &Message<'_>) -> Smime {
    match m.content_type() {
        Some(ct)
            if ct.ctype().eq_ignore_ascii_case("multipart")
                && ct
                    .subtype()
                    .is_some_and(|s| s.eq_ignore_ascii_case("signed")) =>
        {
            Smime::Signed
        }
        Some(ct)
            if ct.ctype().eq_ignore_ascii_case("application")
                && ct.subtype().is_some_and(|s| {
                    s.eq_ignore_ascii_case("pkcs7-mime") || s.eq_ignore_ascii_case("x-pkcs7-mime")
                }) =>
        {
            Smime::Encrypted
        }
        _ => Smime::None,
    }
}

/// Builds the Email `ApplicationData` for a full Add or Fetch.
#[must_use]
pub fn application_data(msg: &RawMessage, render: Rendering<'_>) -> Element {
    let parsed = MessageParser::default().parse(&msg.raw);
    let mut data = Element::new(asb_page_airsync(), rustsync_eas::codepage::air_sync::DATA);

    let Some(m) = parsed else {
        // Unparseable: still give the device something it can show.
        data = data
            .with(text(em::PAGE, em::SUBJECT, ""))
            .with(text(
                em::PAGE,
                em::DATE_RECEIVED,
                &date(msg.internal_date.unwrap_or(0)),
            ))
            .with(text(em::PAGE, em::READ, read(msg.flags)))
            .with(text(em::PAGE, em::MESSAGE_CLASS, "IPM.Note"));
        return data.with(body(body_type::MIME, &msg.raw, None, false));
    };

    let smime = smime_kind(&m);

    let mut display_to = None;
    let to = m.to().map(|a| addresses(a, &mut display_to));
    let cc = m.cc().map(|a| addresses(a, &mut None));
    let from = m.from().map(|a| addresses(a, &mut None));
    let reply_to = m.reply_to().map(|a| addresses(a, &mut None));
    let subject = m.subject().unwrap_or_default();
    let thread_topic = m
        .header_raw("Thread-Topic")
        .map_or_else(|| subject.to_owned(), |t| t.trim().to_owned());
    let received = m
        .date()
        .map(mail_parser::DateTime::to_timestamp)
        .or(msg.internal_date)
        .unwrap_or(0);

    for (tag, value) in [(em::TO, &to), (em::CC, &cc), (em::FROM, &from)] {
        if let Some(v) = value.as_deref().filter(|v| !v.is_empty()) {
            data = data.with(text(em::PAGE, tag, v));
        }
    }
    data = data
        .with(text(em::PAGE, em::SUBJECT, subject))
        .with(text(em::PAGE, em::THREAD_TOPIC, &thread_topic))
        .with(text(em::PAGE, em::DATE_RECEIVED, &date(received)));
    if let Some(d) = display_to.filter(|d: &String| !d.is_empty()) {
        data = data.with(text(em::PAGE, em::DISPLAY_TO, &d));
    }
    data = data
        .with(text(em::PAGE, em::IMPORTANCE, importance(&m)))
        .with(text(em::PAGE, em::READ, read(msg.flags)));
    let invitation = match (smime, render.meetings) {
        (Smime::None, Some(mt)) => crate::meeting::invitation(&msg.raw).map(|i| (i, mt)),
        _ => None,
    };
    let class = match (&invitation, smime) {
        (Some((inv, _)), _) => crate::meeting::message_class(inv),
        (None, Smime::None) => "IPM.Note",
        (None, Smime::Signed) => "IPM.Note.SMIME.MultipartSigned",
        (None, Smime::Encrypted) => "IPM.Note.SMIME",
    };
    data = data.with(text(em::PAGE, em::MESSAGE_CLASS, class));
    if let Some((inv, mt)) = &invitation
        && crate::meeting::wants_meeting_request(inv)
        && let Some(mr) =
            crate::event::meeting_request(&inv.cal, mt.message_type.then_some(1), &mt.calendar)
    {
        data = data.with(mr);
    }
    if let Some(r) = reply_to.as_deref().filter(|v| !v.is_empty()) {
        data = data.with(text(em::PAGE, em::REPLY_TO, r));
    }
    data = data.with(text(em::PAGE, em::INTERNET_CPID, CPID_UTF8));

    let (kind, body_el) = message_body(&m, msg, render, smime);
    data = data.with(body_el);
    if let Some(list) = attachments(&m, msg.uid, render.collection_id) {
        data = data.with(list);
    }

    data = data
        .with(text(
            em::PAGE,
            em::CONTENT_CLASS,
            "urn:content-classes:message",
        ))
        .with(flag(msg.flags))
        .with(text(
            asb::PAGE,
            asb::NATIVE_BODY_TYPE,
            digit(if kind == body_type::MIME {
                body_type::PLAIN
            } else {
                kind
            }),
        ))
        .with(text(
            em2::PAGE,
            em2::LAST_VERB_EXECUTED,
            last_verb(msg.flags),
        ));
    data
}

/// Chooses the body type (Z-Push `GetBodyPreferenceBestMatch` and
/// `GetMessage`) and builds the `Body` element.
fn message_body(
    m: &mail_parser::Message<'_>,
    msg: &RawMessage,
    render: Rendering<'_>,
    smime: Smime,
) -> (u8, Element) {
    // Body type selection (Z-Push GetBodyPreferenceBestMatch + GetMessage).
    let requested = |k| render.prefs.iter().any(|p| p.kind == k);
    let mut kind = if requested(body_type::HTML) {
        body_type::HTML
    } else if requested(body_type::MIME) {
        body_type::MIME
    } else {
        body_type::PLAIN
    };
    if kind == body_type::MIME
        || (kind == body_type::HTML && render.ios)
        || smime != Smime::None
        || requested(body_type::MIME)
    {
        kind = body_type::MIME;
    }
    let html = m.html_bodies().find_map(|p| match &p.body {
        PartType::Html(h) => Some(h.as_ref()),
        _ => None,
    });
    if kind != body_type::MIME {
        kind = if html.is_some() {
            body_type::HTML
        } else {
            body_type::PLAIN
        };
    }
    let plain = || {
        m.body_text(0)
            .map(std::borrow::Cow::into_owned)
            .unwrap_or_default()
    };
    let preview_len = render
        .pref(kind)
        .and_then(|p| p.preview)
        .map(|n| (n as usize).min(MAX_PREVIEW))
        .filter(|n| *n > 0);
    let preview = preview_len.map(|n| truncate(&collapse_whitespace(&plain()), n).0.to_owned());

    let el = if kind == body_type::MIME {
        let raw = if smime == Smime::Encrypted {
            // Z-Push sends only the headers of encrypted mail as the body.
            header_block(&msg.raw)
        } else {
            &msg.raw
        };
        body(kind, raw, preview.as_deref(), smime == Smime::Encrypted)
    } else {
        let content = match html.filter(|_| kind == body_type::HTML) {
            Some(h) => h.to_owned(),
            None => plain(),
        };
        let pref = render.pref(kind).or_else(|| render.prefs.first());
        text_body(kind, &content, pref, preview.as_deref())
    };
    (kind, el)
}

/// Lists the message's attachments (Z-Push `GetMessage`).
fn attachments(m: &mail_parser::Message<'_>, uid: u32, collection_id: &str) -> Option<Element> {
    let mut list = Element::new(asb::PAGE, asb::ATTACHMENTS);
    for &id in &m.attachments {
        let Some(part) = m.parts.get(id as usize) else {
            continue;
        };
        let inline = part
            .content_disposition()
            .is_some_and(|d| d.ctype().eq_ignore_ascii_case("inline"));
        let name = part
            .attachment_name()
            .or_else(|| part.content_description())
            .map_or_else(
                || {
                    let ext = part
                        .content_type()
                        .and_then(|ct| extension(ct.ctype(), ct.subtype()));
                    match ext {
                        Some(e) if inline => format!("inline_{id}.{e}"),
                        Some(e) => format!("attachment_{id}.{e}"),
                        None => "unknown attachment".to_owned(),
                    }
                },
                str::to_owned,
            );
        let mut a = Element::new(asb::PAGE, asb::ATTACHMENT)
            .with(text(asb::PAGE, asb::DISPLAY_NAME, &name))
            .with(text(
                asb::PAGE,
                asb::FILE_REFERENCE,
                &file_reference(collection_id, uid, id),
            ))
            .with(text(asb::PAGE, asb::METHOD, "1"))
            .with(text(
                asb::PAGE,
                asb::ESTIMATED_DATA_SIZE,
                &part.contents().len().to_string(),
            ));
        if let Some(cid) = part.content_id() {
            a = a.with(text(
                asb::PAGE,
                asb::CONTENT_ID,
                cid.trim_matches(['<', '>']),
            ));
        }
        a = a.with(text(
            asb::PAGE,
            asb::IS_INLINE,
            if inline { "1" } else { "0" },
        ));
        list = list.with(a);
    }
    (!list.children.is_empty()).then_some(list)
}

/// A file extension for common inline types (Z-Push `$mimeTypes`, abridged).
fn extension(ctype: &str, subtype: Option<&str>) -> Option<&'static str> {
    let sub = subtype?.to_ascii_lowercase();
    Some(match (ctype.to_ascii_lowercase().as_str(), sub.as_str()) {
        ("image", "jpeg" | "jpg" | "pjpeg") => "jpg",
        ("image", "png") => "png",
        ("image", "gif") => "gif",
        ("image", "bmp") => "bmp",
        ("image", "webp") => "webp",
        ("image", "heic") => "heic",
        ("image", "svg+xml") => "svg",
        ("image", "tiff") => "tif",
        ("application", "pdf") => "pdf",
        ("text", "calendar") => "ics",
        ("message", "rfc822") => "eml",
        _ => return None,
    })
}

/// Attachment file reference: `<collection>:<uid>:<part>`.
#[must_use]
pub fn file_reference(collection_id: &str, uid: u32, part: u32) -> String {
    format!("{collection_id}:{uid}:{part}")
}

/// Splits a file reference into collection id, UID and part.
#[must_use]
pub fn parse_file_reference(reference: &str) -> Option<(&str, u32, u32)> {
    let mut it = reference.rsplitn(3, ':');
    let part = it.next()?.parse().ok()?;
    let uid = it.next()?.parse().ok()?;
    let collection = it.next().filter(|c| !c.is_empty())?;
    Some((collection, uid, part))
}

/// The decoded content and media type of one attachment part. `None` if
/// the message does not parse or `part` is not one of its attachments.
#[must_use]
pub fn attachment_content(raw: &[u8], part: u32) -> Option<(String, Vec<u8>)> {
    let m = MessageParser::default().parse(raw)?;
    if !m.attachments.contains(&part) {
        return None;
    }
    let p = m.parts.get(part as usize)?;
    let ctype = p.content_type().map_or_else(
        || "application/octet-stream".to_owned(),
        |ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub),
            None => ct.ctype().to_owned(),
        },
    );
    Some((ctype, p.contents().to_vec()))
}

/// The `ApplicationData` of a server-side flag change: Read and Flag only.
#[must_use]
pub fn flag_change(flags: Flags) -> Element {
    Element::new(asb_page_airsync(), rustsync_eas::codepage::air_sync::DATA)
        .with(text(em::PAGE, em::READ, read(flags)))
        .with(flag(flags))
}

const fn asb_page_airsync() -> u8 {
    rustsync_eas::codepage::air_sync::PAGE
}

fn read(flags: Flags) -> &'static str {
    if flags.has(Flags::SEEN) { "1" } else { "0" }
}

fn digit(kind: u8) -> &'static str {
    match kind {
        body_type::HTML => "2",
        body_type::RTF => "3",
        body_type::MIME => "4",
        _ => "1",
    }
}

/// `Flag` element; flag status 2 is active, 0 is cleared.
fn flag(flags: Flags) -> Element {
    let f = Element::new(em::PAGE, em::FLAG);
    if flags.has(Flags::FLAGGED) {
        f.with(text(em::PAGE, em::FLAG_STATUS, "2"))
            .with(text(em::PAGE, em::FLAG_TYPE, "FollowUp"))
    } else {
        f.with(text(em::PAGE, em::FLAG_STATUS, "0"))
    }
}

/// LastVerbExecuted: 1 reply to sender, 3 forward, 0 unknown.
fn last_verb(flags: Flags) -> &'static str {
    if flags.has(Flags::ANSWERED) {
        "1"
    } else if flags.has(Flags::FORWARDED) {
        "3"
    } else {
        "0"
    }
}

fn importance(m: &mail_parser::Message<'_>) -> &'static str {
    if let Some(v) = m.header_raw("Importance") {
        return match v.trim().to_ascii_lowercase().as_str() {
            "high" => "2",
            "low" => "0",
            _ => "1",
        };
    }
    if let Some(v) = m.header_raw("X-Priority") {
        let digits: String = v.chars().filter(char::is_ascii_digit).collect();
        return match digits.parse::<u32>() {
            Ok(1 | 2) => "2",
            Ok(4 | 5) => "0",
            _ => "1",
        };
    }
    "1"
}

/// Formats an address list as `"Name" <addr>, addr`, remembering the first
/// display name in `first_name`.
fn addresses(list: &Address<'_>, first_name: &mut Option<String>) -> String {
    let mut out = String::new();
    let mut push = |name: Option<&str>, addr: Option<&str>| {
        let Some(addr) = addr.filter(|a| !a.is_empty()) else {
            return;
        };
        if !out.is_empty() {
            out.push_str(", ");
        }
        match name.map(str::trim).filter(|n| !n.is_empty() && *n != addr) {
            Some(n) => {
                if first_name.is_none() {
                    *first_name = Some(n.trim_matches('"').to_owned());
                }
                let n = n.trim_matches('"').replace('"', "'");
                let _ = write!(out, "\"{n}\" <{addr}>");
            }
            None => out.push_str(addr),
        }
    };
    match list {
        Address::List(addrs) => {
            for a in addrs {
                push(a.name.as_deref(), a.address.as_deref());
            }
        }
        Address::Group(groups) => {
            for g in groups {
                for a in &g.addresses {
                    push(a.name.as_deref(), a.address.as_deref());
                }
            }
        }
    }
    out
}

/// ActiveSync date: `2026-11-29T17:00:00.000Z`.
fn date(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S.000Z")
        .to_string()
}

/// The header block of a raw message (up to the first empty line).
fn header_block(raw: &[u8]) -> &[u8] {
    raw.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| &raw[..i + 4])
        .or_else(|| {
            raw.windows(2)
                .position(|w| w == b"\n\n")
                .map(|i| &raw[..i + 2])
        })
        .unwrap_or(raw)
}

/// Cuts `s` to at most `max` bytes on a character boundary.
fn truncate(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A plain or HTML `Body`.
pub(crate) fn text_body(
    kind: u8,
    content: &str,
    pref: Option<&BodyPreference>,
    preview: Option<&str>,
) -> Element {
    let limit = pref.and_then(|p| p.truncation).map(|t| t as usize);
    let (cut, truncated) = limit.map_or((content, false), |l| truncate(content, l));
    let mut b = Element::new(asb::PAGE, asb::BODY)
        .with(text(asb::PAGE, asb::TYPE, digit(kind)))
        .with(text(
            asb::PAGE,
            asb::ESTIMATED_DATA_SIZE,
            &content.len().to_string(),
        ))
        .with(text(
            asb::PAGE,
            asb::TRUNCATED,
            if truncated { "1" } else { "0" },
        ));
    if !(truncated && pref.is_some_and(|p| p.all_or_none)) {
        b = b.with(text(asb::PAGE, asb::DATA, cut));
    }
    if let Some(p) = preview {
        b = b.with(text(asb::PAGE, asb::PREVIEW, p));
    }
    b
}

/// A MIME `Body` with the message bytes as data.
fn body(kind: u8, raw: &[u8], preview: Option<&str>, truncated: bool) -> Element {
    // Z-Push writes MIME as an inline string. Bytes that are not UTF-8 (or
    // contain NUL) cannot be an inline string, so they go as opaque data.
    let data: Node = match std::str::from_utf8(raw) {
        Ok(s) if !s.contains('\0') => Node::Text(s.to_owned()),
        _ => Node::Opaque(raw.to_vec()),
    };
    let mut b = Element::new(asb::PAGE, asb::BODY)
        .with(text(asb::PAGE, asb::TYPE, digit(kind)))
        .with(text(
            asb::PAGE,
            asb::ESTIMATED_DATA_SIZE,
            &raw.len().to_string(),
        ))
        .with(text(
            asb::PAGE,
            asb::TRUNCATED,
            if truncated { "1" } else { "0" },
        ))
        .with(Element::new(asb::PAGE, asb::DATA).with(data));
    if let Some(p) = preview {
        b = b.with(text(asb::PAGE, asb::PREVIEW, p));
    }
    b
}

/// A text element. NUL bytes (which decoded headers or bodies can contain)
/// cannot travel in a WBXML inline string, so they are dropped.
fn text(page: u8, tag: u8, value: &str) -> Element {
    if value.contains('\0') {
        Element::new(page, tag).with(value.replace('\0', ""))
    } else {
        Element::new(page, tag).with(value)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::codepage::{air_sync_base as asb, email as em, email2 as em2};
    use rustsync_wbxml::{Element, Node};

    use super::{BodyPreference, Rendering, application_data, body_type};
    use crate::imap::{Flags, RawMessage};

    const ALT: &str = "From: \"Nuno Lu\" <nuno@example.org>\r\n\
To: Ana <ana@example.org>, bob@example.org\r\n\
Subject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe?=\r\n\
Date: Sun, 29 Nov 2026 17:00:00 +0100\r\n\
X-Priority: 1\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/alternative; boundary=b\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Hello   there,\r\nsecond line\r\n\
--b\r\n\
Content-Type: text/html; charset=utf-8\r\n\
\r\n\
<p>Hello there</p>\r\n\
--b--\r\n";

    fn raw(src: &str, flags: u8) -> RawMessage {
        RawMessage {
            uid: 7,
            flags: Flags(flags),
            internal_date: Some(0),
            raw: src.as_bytes().to_vec(),
        }
    }

    fn pref(kind: u8, truncation: Option<u32>) -> BodyPreference {
        BodyPreference {
            kind,
            truncation,
            ..BodyPreference::default()
        }
    }

    fn get(e: &Element, page: u8, tag: u8) -> Option<String> {
        e.child(page, tag).and_then(Element::text)
    }

    fn tags(e: &Element) -> Vec<(u8, u8)> {
        e.elements().map(|c| (c.page, c.tag)).collect()
    }

    const INVITE: &str = "From: rui@example.org\r\nTo: nuno@example.org\r\nSubject: Planning\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n\
--b\r\nContent-Type: text/plain\r\n\r\nCome along.\r\n\
--b\r\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\n\
BEGIN:VCALENDAR\r\nVERSION:2.0\r\nMETHOD:REQUEST\r\n\
BEGIN:VTIMEZONE\r\nTZID:Europe/Luxembourg\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\n\
END:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\n\
END:DAYLIGHT\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:plan-1@example.org\r\nDTSTAMP:20261130T090000Z\r\n\
DTSTART;TZID=Europe/Luxembourg:20261202T100000\r\n\
DTEND;TZID=Europe/Luxembourg:20261202T110000\r\nSUMMARY:Planning\r\nLOCATION:Room 4\r\n\
RRULE:FREQ=WEEKLY;COUNT=4\r\nCLASS:PRIVATE\r\n\
ORGANIZER;CN=Rui:mailto:rui@example.org\r\n\
ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:nuno@example.org\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n--b--\r\n";

    #[test]
    fn invitations_carry_a_meeting_request() {
        use rustsync_eas::codepage::calendar as cal;
        let prefs = [pref(body_type::PLAIN, None)];
        let zone = crate::tz::Zone::utc();
        let render = |v16: bool| Rendering {
            prefs: &prefs,
            ios: false,
            collection_id: "5",
            meetings: Some(super::Meetings {
                calendar: crate::event::Options {
                    v16,
                    user: "nuno@example.org",
                    zone: &zone,
                    prefs: &prefs,
                },
                message_type: true,
            }),
        };
        let d = application_data(&raw(INVITE, 0), render(false));
        assert_eq!(
            get(&d, em::PAGE, em::MESSAGE_CLASS).as_deref(),
            Some("IPM.Schedule.Meeting.Request")
        );
        let m = d.child(em::PAGE, em::MEETING_REQUEST).unwrap();
        assert_eq!(
            tags(m),
            [
                (em::PAGE, em::ALL_DAY_EVENT),
                (em::PAGE, em::START_TIME),
                (em::PAGE, em::DT_STAMP),
                (em::PAGE, em::END_TIME),
                (em::PAGE, em::INSTANCE_TYPE),
                (em::PAGE, em::LOCATION),
                (em::PAGE, em::ORGANIZER),
                (em::PAGE, em::REMINDER),
                (em::PAGE, em::RESPONSE_REQUESTED),
                (em::PAGE, em::RECURRENCES),
                (em::PAGE, em::SENSITIVITY),
                (em::PAGE, em::BUSY_STATUS),
                (em::PAGE, em::TIME_ZONE),
                (em::PAGE, em::GLOBAL_OBJ_ID),
                (em::PAGE, em::DISALLOW_NEW_TIME_PROPOSAL),
                (em2::PAGE, em2::MEETING_MESSAGE_TYPE),
            ]
        );
        assert_eq!(
            get(m, em::PAGE, em::START_TIME).as_deref(),
            Some("2026-12-02T09:00:00.000Z")
        );
        assert_eq!(get(m, em::PAGE, em::INSTANCE_TYPE).as_deref(), Some("1"));
        assert_eq!(get(m, em::PAGE, em::REMINDER).as_deref(), Some("300"));
        assert_eq!(get(m, em::PAGE, em::SENSITIVITY).as_deref(), Some("2"));
        assert_eq!(
            get(m, em::PAGE, em::ORGANIZER).as_deref(),
            Some("rui@example.org")
        );
        let rec = m
            .child(em::PAGE, em::RECURRENCES)
            .and_then(|r| r.child(em::PAGE, em::RECURRENCE))
            .unwrap();
        assert_eq!(get(rec, em::PAGE, em::OCCURRENCES).as_deref(), Some("4"));
        assert_eq!(get(rec, em::PAGE, em::INTERVAL).as_deref(), Some("1"));
        let goid = base64::Engine::decode(
            &base64::engine::general_purpose::STANDARD,
            get(m, em::PAGE, em::GLOBAL_OBJ_ID).unwrap(),
        )
        .unwrap();
        assert_eq!(&goid[..4], &[4, 0, 0, 0]);
        assert!(goid.ends_with(b"vCal-Uid\x01\x00\x00\x00plan-1@example.org\x00"));

        // 16.x: calendar:UID and airsyncbase:Location instead.
        let d = application_data(&raw(INVITE, 0), render(true));
        let m = d.child(em::PAGE, em::MEETING_REQUEST).unwrap();
        assert!(m.child(em::PAGE, em::GLOBAL_OBJ_ID).is_none());
        assert!(m.child(asb::PAGE, asb::LOCATION).is_some());
        assert_eq!(
            get(m, cal::PAGE, cal::UID).as_deref(),
            Some("plan-1@example.org")
        );

        // Without meeting support it is plain mail.
        let mut plain = render(false);
        plain.meetings = None;
        let d = application_data(&raw(INVITE, 0), plain);
        assert_eq!(
            get(&d, em::PAGE, em::MESSAGE_CLASS).as_deref(),
            Some("IPM.Note")
        );
        assert!(d.child(em::PAGE, em::MEETING_REQUEST).is_none());
    }

    #[test]
    fn headers_and_field_order() {
        let prefs = [pref(body_type::HTML, Some(32_768))];
        let d = application_data(
            &raw(ALT, Flags::SEEN | Flags::FLAGGED),
            Rendering {
                prefs: &prefs,
                ios: false,
                collection_id: "5",
                meetings: None,
            },
        );
        assert_eq!(
            get(&d, em::PAGE, em::FROM).as_deref(),
            Some("\"Nuno Lu\" <nuno@example.org>")
        );
        assert_eq!(
            get(&d, em::PAGE, em::TO).as_deref(),
            Some("\"Ana\" <ana@example.org>, bob@example.org")
        );
        assert_eq!(get(&d, em::PAGE, em::DISPLAY_TO).as_deref(), Some("Ana"));
        assert_eq!(get(&d, em::PAGE, em::SUBJECT).as_deref(), Some("Grüße"));
        assert_eq!(
            get(&d, em::PAGE, em::DATE_RECEIVED).as_deref(),
            Some("2026-11-29T16:00:00.000Z")
        );
        assert_eq!(get(&d, em::PAGE, em::IMPORTANCE).as_deref(), Some("2"));
        assert_eq!(get(&d, em::PAGE, em::READ).as_deref(), Some("1"));
        let flag = d.child(em::PAGE, em::FLAG).unwrap();
        assert_eq!(get(flag, em::PAGE, em::FLAG_STATUS).as_deref(), Some("2"));
        assert_eq!(
            tags(&d),
            [
                (em::PAGE, em::TO),
                (em::PAGE, em::FROM),
                (em::PAGE, em::SUBJECT),
                (em::PAGE, em::THREAD_TOPIC),
                (em::PAGE, em::DATE_RECEIVED),
                (em::PAGE, em::DISPLAY_TO),
                (em::PAGE, em::IMPORTANCE),
                (em::PAGE, em::READ),
                (em::PAGE, em::MESSAGE_CLASS),
                (em::PAGE, em::INTERNET_CPID),
                (asb::PAGE, asb::BODY),
                (em::PAGE, em::CONTENT_CLASS),
                (em::PAGE, em::FLAG),
                (asb::PAGE, asb::NATIVE_BODY_TYPE),
                (em2::PAGE, em2::LAST_VERB_EXECUTED),
            ]
        );
    }

    #[test]
    fn html_preference_gives_html_and_truncates() {
        let prefs = [pref(body_type::HTML, Some(10))];
        let d = application_data(
            &raw(ALT, 0),
            Rendering {
                prefs: &prefs,
                ios: false,
                collection_id: "5",
                meetings: None,
            },
        );
        let b = d.child(asb::PAGE, asb::BODY).unwrap();
        assert_eq!(get(b, asb::PAGE, asb::TYPE).as_deref(), Some("2"));
        assert_eq!(get(b, asb::PAGE, asb::TRUNCATED).as_deref(), Some("1"));
        assert_eq!(get(b, asb::PAGE, asb::DATA).as_deref(), Some("<p>Hello t"));
    }

    #[test]
    fn ios_gets_mime_untruncated() {
        let prefs = [pref(body_type::HTML, Some(10))];
        let d = application_data(
            &raw(ALT, 0),
            Rendering {
                prefs: &prefs,
                ios: true,
                collection_id: "5",
                meetings: None,
            },
        );
        let b = d.child(asb::PAGE, asb::BODY).unwrap();
        assert_eq!(get(b, asb::PAGE, asb::TYPE).as_deref(), Some("4"));
        assert_eq!(get(b, asb::PAGE, asb::TRUNCATED).as_deref(), Some("0"));
        assert_eq!(get(b, asb::PAGE, asb::DATA).as_deref(), Some(ALT));
        assert_eq!(
            get(&d, asb::PAGE, asb::NATIVE_BODY_TYPE).as_deref(),
            Some("1")
        );
    }

    #[test]
    fn plain_preference_with_preview_and_all_or_none() {
        let prefs = [BodyPreference {
            kind: body_type::PLAIN,
            truncation: Some(5),
            all_or_none: true,
            preview: Some(11),
        }];
        let plain_only = "Subject: hi\r\n\r\nHello   there, world\r\n";
        let d = application_data(
            &raw(plain_only, 0),
            Rendering {
                prefs: &prefs,
                ios: false,
                collection_id: "5",
                meetings: None,
            },
        );
        let b = d.child(asb::PAGE, asb::BODY).unwrap();
        assert_eq!(get(b, asb::PAGE, asb::TYPE).as_deref(), Some("1"));
        assert_eq!(get(b, asb::PAGE, asb::TRUNCATED).as_deref(), Some("1"));
        assert!(
            b.child(asb::PAGE, asb::DATA).is_none(),
            "AllOrNone sends no data"
        );
        assert_eq!(
            get(b, asb::PAGE, asb::PREVIEW).as_deref(),
            Some("Hello there")
        );
    }

    #[test]
    fn non_utf8_mime_is_opaque_and_garbage_is_survivable() {
        let latin1 = b"Subject: x\r\nContent-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: 8bit\r\n\r\nGr\xfc\xdfe\r\n";
        let msg = RawMessage {
            uid: 1,
            flags: Flags(0),
            internal_date: Some(0),
            raw: latin1.to_vec(),
        };
        let prefs = [pref(body_type::MIME, None)];
        let d = application_data(
            &msg,
            Rendering {
                prefs: &prefs,
                ios: false,
                collection_id: "5",
                meetings: None,
            },
        );
        let data = d
            .child(asb::PAGE, asb::BODY)
            .unwrap()
            .child(asb::PAGE, asb::DATA)
            .unwrap();
        assert!(matches!(data.children.first(), Some(Node::Opaque(_))));

        for junk in [
            &b""[..],
            b"\0\0\0",
            b"From:\r\n\r\n",
            b"Content-Type: multipart/mixed; boundary=\r\n\r\n--",
        ] {
            let msg = RawMessage {
                uid: 1,
                flags: Flags(0),
                internal_date: None,
                raw: junk.to_vec(),
            };
            let d = application_data(
                &msg,
                Rendering {
                    prefs: &[],
                    ios: true,
                    collection_id: "5",
                    meetings: None,
                },
            );
            rustsync_wbxml::encode(&d).unwrap();
        }
    }
}

#[cfg(test)]
mod attachment_tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::codepage::air_sync_base as asb;
    use rustsync_wbxml::Element;

    use super::{Rendering, application_data, attachment_content, parse_file_reference};
    use crate::imap::{Flags, RawMessage};

    pub const MIXED: &str = "From: a@example.org\r\n\
Subject: files\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/mixed; boundary=m\r\n\
\r\n\
--m\r\n\
Content-Type: multipart/related; boundary=r\r\n\
\r\n\
--r\r\n\
Content-Type: text/html\r\n\
\r\n\
<p>see <img src=\"cid:logo@x\"></p>\r\n\
--r\r\n\
Content-Type: image/png\r\n\
Content-ID: <logo@x>\r\n\
Content-Disposition: inline\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
iVBORw0K\r\n\
--r--\r\n\
--m\r\n\
Content-Type: application/pdf; name=\"Rechnung März.pdf\"\r\n\
Content-Disposition: attachment; filename*=UTF-8''Rechnung%20M%C3%A4rz.pdf\r\n\
Content-Transfer-Encoding: base64\r\n\
\r\n\
JVBERi0xLjQK\r\n\
--m--\r\n";

    #[test]
    fn lists_and_resolves_attachments() {
        let msg = RawMessage {
            uid: 42,
            flags: Flags(0),
            internal_date: Some(0),
            raw: MIXED.as_bytes().to_vec(),
        };
        let d = application_data(
            &msg,
            Rendering {
                prefs: &[],
                ios: false,
                collection_id: "9",
                meetings: None,
            },
        );
        let order: Vec<u8> = d
            .elements()
            .filter(|e| e.page == asb::PAGE)
            .map(|e| e.tag)
            .collect();
        assert_eq!(order, [asb::BODY, asb::ATTACHMENTS, asb::NATIVE_BODY_TYPE]);
        let list: Vec<&Element> = d
            .child(asb::PAGE, asb::ATTACHMENTS)
            .unwrap()
            .elements()
            .collect();
        assert_eq!(list.len(), 2);
        let get = |a: &Element, t| a.child(asb::PAGE, t).and_then(Element::text).unwrap();
        let (inline, pdf) = (list[0], list[1]);
        assert_eq!(get(inline, asb::IS_INLINE), "1");
        assert_eq!(get(inline, asb::CONTENT_ID), "logo@x");
        assert!(
            std::path::Path::new(&get(inline, asb::DISPLAY_NAME))
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        );
        assert_eq!(get(pdf, asb::DISPLAY_NAME), "Rechnung März.pdf");
        assert_eq!(get(pdf, asb::IS_INLINE), "0");

        let reference = get(pdf, asb::FILE_REFERENCE);
        let (coll, uid, part) = parse_file_reference(&reference).unwrap();
        assert_eq!((coll, uid), ("9", 42));
        let (ctype, bytes) = attachment_content(MIXED.as_bytes(), part).unwrap();
        assert_eq!(
            (ctype.as_str(), bytes.as_slice()),
            ("application/pdf", &b"%PDF-1.4\n"[..])
        );
        assert!(
            attachment_content(MIXED.as_bytes(), 0).is_none(),
            "the root is no attachment"
        );
        assert!(parse_file_reference("9:x:1").is_none());
        assert!(parse_file_reference(":1:1").is_none());
    }
}
