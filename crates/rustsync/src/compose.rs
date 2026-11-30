//! Outgoing mail: envelope, headers, and SmartReply/SmartForward bodies.
//!
//! Ported from Z-Push 2.7.7 `backend/imap/imap.php` (`SendMail`,
//! `addTextParts`) with these differences:
//!
//! - A new message (or one with ReplaceMime) is sent as the device wrote
//!   it, not rebuilt as multipart/mixed. Only the headers are touched.
//! - Bcc is removed from the copy that is transmitted and kept in the copy
//!   saved to Sent. From, Date and Message-ID are added when missing.
//! - SmartReply and SmartForward are rebuilt as in Z-Push: the new text
//!   followed by the original (quoted with `> ` in plain text, in a
//!   blockquote for a reply in HTML), the new message's attachments, and
//!   for a forward the original's attachments (`IMAP_INLINE_FORWARD`,
//!   Z-Push's default). Plain text turned into HTML is escaped.

use std::fmt::Write as _;
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use mail_parser::decoders::html::html_to_text;
use mail_parser::{Address, Message, MessageParser, MimeHeaders as _, PartType};

use crate::smtp::Envelope;

/// What the device asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SendMail.
    New,
    /// SmartReply.
    Reply,
    /// SmartForward.
    Forward,
}

/// A message ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composed {
    /// Sender and recipients.
    pub envelope: Envelope,
    /// The message as transmitted (no Bcc).
    pub transmit: Vec<u8>,
    /// The message as saved to Sent (with Bcc).
    pub sent_copy: Vec<u8>,
}

/// Why a message cannot be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComposeError {
    /// The MIME could not be parsed.
    InvalidMime,
    /// No To, Cc or Bcc address.
    NoRecipients,
}

/// Builds the message to send from the device's MIME. `source` is the
/// original message for a SmartReply or SmartForward without ReplaceMime.
///
/// # Errors
///
/// Returns [`ComposeError`] when the MIME is unusable or has no recipients.
pub fn compose(
    mime: &[u8],
    user: &str,
    kind: Kind,
    source: Option<&[u8]>,
) -> Result<Composed, ComposeError> {
    let m = MessageParser::default()
        .parse(mime)
        .ok_or(ComposeError::InvalidMime)?;
    let to = recipients(&m);
    if to.is_empty() {
        return Err(ComposeError::NoRecipients);
    }
    let from = m
        .from()
        .and_then(|a| addresses(a).into_iter().next())
        .unwrap_or_else(|| user.to_owned());
    let (fields, body_start) = header_fields(mime);
    let body = &mime[body_start..];
    let has = |name: &str| fields.iter().any(|f| f.is(name));

    let mut extra = String::new();
    if !has("From") {
        let _ = write!(extra, "From: {user}\r\n");
    }
    if !has("Date") {
        let now: DateTime<Utc> = SystemTime::now().into();
        let _ = write!(extra, "Date: {}\r\n", now.to_rfc2822());
    }
    if !has("Message-ID") {
        let domain = from.rsplit_once('@').map_or("localhost", |(_, d)| d);
        let _ = write!(extra, "Message-ID: <{}@{domain}>\r\n", token());
    }

    let rebuilt = match (kind, source) {
        (Kind::Reply | Kind::Forward, Some(src)) => {
            let original = MessageParser::default().parse(src);
            Some(rebuild(&m, mime, original.as_ref(), src, kind))
        }
        _ => None,
    };

    let assemble = |keep_bcc: bool| {
        let mut out = Vec::with_capacity(mime.len() + 256);
        for f in &fields {
            let content_header =
                f.is("Content-Type") || f.is("Content-Transfer-Encoding") || f.is("MIME-Version");
            if (f.is("Bcc") && !keep_bcc) || (rebuilt.is_some() && content_header) {
                continue;
            }
            out.extend_from_slice(f.raw);
            if !f.raw.ends_with(b"\n") {
                out.extend_from_slice(b"\r\n");
            }
        }
        out.extend_from_slice(extra.as_bytes());
        if let Some((content_type, new_body)) = &rebuilt {
            out.extend_from_slice(b"MIME-Version: 1.0\r\n");
            out.extend_from_slice(content_type.as_bytes());
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(new_body);
        } else {
            out.extend_from_slice(b"\r\n");
            out.extend_from_slice(body);
        }
        out
    };
    Ok(Composed {
        envelope: Envelope { from, to },
        transmit: assemble(false),
        sent_copy: assemble(true),
    })
}

/// Unique addresses of To, Cc and Bcc.
fn recipients(m: &Message<'_>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for list in [m.to(), m.cc(), m.bcc()].into_iter().flatten() {
        for a in addresses(list) {
            if !out.iter().any(|o| o.eq_ignore_ascii_case(&a)) {
                out.push(a);
            }
        }
    }
    out
}

fn addresses(list: &Address<'_>) -> Vec<String> {
    list.iter()
        .filter_map(|a| a.address())
        .map(str::trim)
        .filter(|a| a.contains('@'))
        .map(str::to_owned)
        .collect()
}

/// One header field with its raw bytes (folding kept).
struct Field<'a> {
    name: &'a [u8],
    raw: &'a [u8],
}

impl Field<'_> {
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name.as_bytes())
    }
}

/// Splits the header block into fields, and returns where the body starts
/// (after the empty line).
fn header_fields(head: &[u8]) -> (Vec<Field<'_>>, usize) {
    let mut fields: Vec<Field<'_>> = Vec::new();
    let mut pos = 0;
    let mut start: Option<usize> = None;
    while pos < head.len() {
        let end = head[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(head.len(), |i| pos + i + 1);
        let line = &head[pos..end];
        let blank = line == b"\r\n" || line == b"\n";
        let continuation = line.first().is_some_and(|b| *b == b' ' || *b == b'\t');
        if !continuation {
            if let Some(s) = start.take() {
                push_field(&mut fields, &head[s..pos]);
            }
            if blank {
                return (fields, end);
            }
            start = Some(pos);
        }
        pos = end;
    }
    if let Some(s) = start {
        push_field(&mut fields, &head[s..]);
    }
    (fields, head.len())
}

fn push_field<'a>(fields: &mut Vec<Field<'a>>, raw: &'a [u8]) {
    if let Some(colon) = raw.iter().position(|&b| b == b':') {
        fields.push(Field {
            name: raw[..colon].trim_ascii(),
            raw,
        });
    }
}

/// The first text body of a subtype (`plain` or `html`) that is not an
/// attachment.
fn text_body(m: &Message<'_>, html: bool) -> Option<String> {
    m.parts.iter().enumerate().find_map(|(i, p)| {
        if m.attachments.iter().any(|a| *a as usize == i) {
            return None;
        }
        match &p.body {
            PartType::Html(h) if html => Some(h.to_string()),
            PartType::Text(t)
                if !html
                    && p.content_type().is_none_or(|ct| {
                        ct.subtype().is_none_or(|s| s.eq_ignore_ascii_case("plain"))
                    }) =>
            {
                Some(t.to_string())
            }
            _ => None,
        }
    })
}

/// Raw attachment parts (headers and body), skipping the root part.
fn attachment_parts<'a>(m: &Message<'_>, raw: &'a [u8]) -> Vec<&'a [u8]> {
    m.attachments
        .iter()
        .filter(|id| **id != 0)
        .filter_map(|id| m.parts.get(*id as usize))
        .filter_map(|p| raw.get(p.raw_header_offset() as usize..p.raw_end_offset() as usize))
        .collect()
}

/// The new body of a SmartReply/SmartForward: its Content-Type header and
/// the body after it (starting with the blank line).
fn rebuild(
    new: &Message<'_>,
    new_raw: &[u8],
    original: Option<&Message<'_>>,
    original_raw: &[u8],
    kind: Kind,
) -> (String, Vec<u8>) {
    let reply = kind == Kind::Reply;
    let new_html = text_body(new, true);
    let mut new_plain = text_body(new, false);
    if new_html.is_none() && new_plain.is_none() {
        new_plain = Some(String::new());
    }
    let src_html = original.and_then(|o| text_body(o, true));
    let src_plain = original.and_then(|o| text_body(o, false));

    let mut alternatives: Vec<(&str, String)> = Vec::new();
    if let Some(plain) = new_plain {
        let src = src_plain
            .clone()
            .or_else(|| src_html.as_deref().map(html_to_text))
            .unwrap_or_default();
        let separator = if reply { ">\r\n" } else { "" };
        alternatives.push(("plain", format!("{plain}{separator}{}", quote(&src))));
    }
    if let Some(html) = new_html {
        let src = src_html.unwrap_or_else(|| {
            format!(
                "<p>{}</p>",
                escape_html(src_plain.as_deref().unwrap_or_default()).replace('\n', "<br>\n")
            )
        });
        let (open, close) = if reply {
            ("<blockquote>", "</blockquote>")
        } else {
            ("<div>", "</div>")
        };
        let inserted = format!("{open}{src}{close}");
        let at = find_ci(&html, "</body>").unwrap_or(html.len());
        let mut combined = html;
        combined.insert_str(at, &inserted);
        alternatives.push(("html", combined));
    }

    let mixed = format!("=_rs{}", token());
    let alt = format!("=_rs{}", token());
    let mut body = Vec::new();
    body.extend_from_slice(b"\r\nThis is a multi-part message in MIME format.\r\n");
    let _ = write!(
        Raw(&mut body),
        "--{mixed}\r\nContent-Type: multipart/alternative; boundary=\"{alt}\"\r\n\r\n"
    );
    for (subtype, text) in &alternatives {
        let _ = write!(
            Raw(&mut body),
            "--{alt}\r\nContent-Type: text/{subtype}; charset=utf-8\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{}",
            base64_lines(text.as_bytes())
        );
    }
    let _ = write!(Raw(&mut body), "--{alt}--\r\n");
    let mut parts = attachment_parts(new, new_raw);
    if kind == Kind::Forward
        && let Some(o) = original
    {
        parts.extend(attachment_parts(o, original_raw));
    }
    for p in parts {
        let _ = write!(Raw(&mut body), "--{mixed}\r\n");
        body.extend_from_slice(p);
        if !p.ends_with(b"\n") {
            body.extend_from_slice(b"\r\n");
        }
    }
    let _ = write!(Raw(&mut body), "--{mixed}--\r\n");
    (
        format!("Content-Type: multipart/mixed; boundary=\"{mixed}\""),
        body,
    )
}

/// `> ` before every line (Z-Push quotes forwards too).
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 20 + 2);
    for line in text.split('\n') {
        out.push_str("> ");
        out.push_str(line);
        out.push('\n');
    }
    out.pop();
    out
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Byte index of the last case-insensitive match of an ASCII needle.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    (0..=h.len().checked_sub(n.len())?)
        .rev()
        .find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

/// Base64 in lines of 76 characters, each ending in CRLF.
fn base64_lines(data: &[u8]) -> String {
    let encoded = STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 38 + 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push_str("\r\n");
    }
    out
}

/// 16 random bytes as hex, for boundaries and Message-IDs.
pub(crate) fn token() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        // Uniqueness, not secrecy, matters here.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    bytes.iter().fold(String::with_capacity(32), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Lets `write!` append to a byte buffer.
struct Raw<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for Raw<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use mail_parser::{MessageParser, MimeHeaders as _};

    use super::{ComposeError, Kind, compose, find_ci, header_fields, quote};

    const NEW: &str = "From: Nuno <nuno@example.org>\r\nTo: a@example.org, \"B\" <b@example.org>\r\n\
Cc: a@example.org\r\nBcc: secret@example.org\r\nSubject: Re: hi\r\nMIME-Version: 1.0\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\nThanks!\r\n";

    const ORIGINAL: &str = "From: a@example.org\r\nTo: nuno@example.org\r\nSubject: hi\r\n\
MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n--m\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\nline one\r\nline <two>\r\n--m\r\n\
Content-Type: text/csv; name=data.csv\r\nContent-Disposition: attachment; filename=data.csv\r\n\r\n\
a,b\r\n--m--\r\n";

    fn text(raw: &[u8]) -> String {
        String::from_utf8(raw.to_vec()).unwrap()
    }

    #[test]
    fn new_message_keeps_body_and_drops_bcc() {
        let c = compose(NEW.as_bytes(), "nuno@example.org", Kind::New, None).unwrap();
        assert_eq!(c.envelope.from, "nuno@example.org");
        assert_eq!(
            c.envelope.to,
            ["a@example.org", "b@example.org", "secret@example.org"]
        );
        let t = text(&c.transmit);
        assert!(!t.contains("secret@"), "{t}");
        assert!(t.contains("Date: ") && t.contains("Message-ID: <"));
        assert!(t.ends_with("\r\n\r\nThanks!\r\n"), "{t}");
        let blank_first = compose(b"To: a@x.org\n\n\nsecond", "u@x.org", Kind::New, None).unwrap();
        assert!(text(&blank_first.transmit).ends_with("\r\n\r\n\nsecond"));
        assert!(text(&c.sent_copy).contains("Bcc: secret@example.org"));
        let parsed = MessageParser::default().parse(&c.transmit).unwrap();
        assert_eq!(parsed.body_text(0).unwrap().trim(), "Thanks!");
        assert_eq!(parsed.subject(), Some("Re: hi"));
    }

    #[test]
    fn missing_from_uses_login_and_errors() {
        let c = compose(
            b"To: a@example.org\r\n\r\nx",
            "nuno@example.org",
            Kind::New,
            None,
        )
        .unwrap();
        assert!(text(&c.transmit).starts_with("To: a@example.org\r\nFrom: nuno@example.org\r\n"));
        assert_eq!(
            compose(b"Subject: x\r\n\r\nx", "u@x", Kind::New, None),
            Err(ComposeError::NoRecipients)
        );
    }

    #[test]
    fn smart_reply_quotes_and_drops_attachments() {
        let c = compose(
            NEW.as_bytes(),
            "nuno@example.org",
            Kind::Reply,
            Some(ORIGINAL.as_bytes()),
        )
        .unwrap();
        let p = MessageParser::default().parse(&c.transmit).unwrap();
        assert_eq!(
            p.content_type().unwrap().subtype(),
            Some("mixed"),
            "{}",
            text(&c.transmit)
        );
        let body = p.body_text(0).unwrap();
        assert!(body.starts_with("Thanks!\r\n>\r\n> line one"), "{body:?}");
        assert!(p.attachment(0).is_none());
        assert_eq!(p.subject(), Some("Re: hi"));
        assert!(!text(&c.transmit).contains("secret@"));
    }

    #[test]
    fn smart_forward_html_keeps_original_attachments() {
        let new = "From: nuno@example.org\r\nTo: c@example.org\r\nSubject: Fwd: hi\r\n\
MIME-Version: 1.0\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><p>FYI</p></body></html>\r\n";
        let c = compose(
            new.as_bytes(),
            "nuno@example.org",
            Kind::Forward,
            Some(ORIGINAL.as_bytes()),
        )
        .unwrap();
        let p = MessageParser::default().parse(&c.transmit).unwrap();
        let html = p.body_html(0).unwrap();
        assert!(
            html.contains("<p>FYI</p><div><p>line one\r<br>\nline &lt;two&gt;"),
            "{html}"
        );
        assert!(html.trim_end().ends_with("</div></body></html>"), "{html}");
        assert_eq!(p.attachments.len(), 1);
        let a = p.attachment(0).unwrap();
        assert_eq!(a.attachment_name(), Some("data.csv"));
        assert_eq!(a.contents(), b"a,b");
    }

    #[test]
    fn helpers() {
        assert_eq!(quote("a\nb"), "> a\n> b");
        assert_eq!(find_ci("x</BODY>y</body>", "</body>"), Some(9));
        assert_eq!(find_ci("ab", "abc"), None);
        let (f, body) = header_fields(b"A: 1\r\nB: 2\r\n x\r\n\r\nC: 3\r\n");
        assert_eq!(body, 18);
        let names: Vec<&[u8]> = f.iter().map(|f| f.name).collect();
        assert_eq!(names, [b"A".as_slice(), b"B"]);
        assert_eq!(f[1].raw, b"B: 2\r\n x\r\n");
    }
}
