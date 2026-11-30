//! Out-of-office replies as a block in the user's Sieve script.
//!
//! The device's settings (MS-ASCMD 2.2.3.119 OofState, 2.2.3.123
//! OofMessage) become a Sieve `vacation` rule between two marker
//! comments, placed after the script's `require` lines so the rest of the
//! script (Roundcube's filters, for example) keeps working. The settings
//! themselves are kept, base64 JSON, in a comment of the block, so Get
//! returns exactly what was set.
//!
//! Sieve cannot tell known external senders (in the user's contacts) from
//! unknown ones: internal means the sender's domain is the user's own, and
//! every other sender gets the external reply (the ExternalKnown text if
//! that is enabled, else the ExternalUnknown one). A time-based reply is
//! limited with `currentdate`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::DateTime;
use serde::{Deserialize, Serialize};

/// First line of the block.
const BEGIN: &str = "# rustsync-oof begin: out-of-office set from a phone; edits here are replaced";
/// Last line of the block.
const END: &str = "# rustsync-oof end";
/// Prefix of the settings comment.
const DATA: &str = "# rustsync-oof-data: ";
/// Longest reply text kept.
pub const MAX_TEXT: usize = 16 * 1024;
/// Subject of the replies.
const SUBJECT: &str = "Automatic reply";

/// Who a reply is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Audience {
    /// Senders of the user's own domain.
    Internal,
    /// External senders in the user's contacts.
    ExternalKnown,
    /// Other external senders.
    ExternalUnknown,
}

/// One reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Who it is for.
    pub audience: Audience,
    /// Whether it is sent.
    pub enabled: bool,
    /// The text.
    pub text: String,
    /// Whether the text is HTML.
    pub html: bool,
}

/// Out-of-office settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// 0 off, 1 on, 2 on between `start` and `end`.
    pub state: u8,
    /// Start (Unix time) for state 2.
    pub start: Option<i64>,
    /// End (Unix time) for state 2.
    pub end: Option<i64>,
    /// The replies.
    pub messages: Vec<Message>,
}

impl Settings {
    fn message(&self, a: Audience) -> Option<&Message> {
        self.messages
            .iter()
            .find(|m| m.audience == a && m.enabled && !m.text.trim().is_empty())
    }

    /// Whether any reply would be sent.
    #[must_use]
    pub fn active(&self) -> bool {
        self.state != 0
            && (self.message(Audience::Internal).is_some()
                || self.message(Audience::ExternalKnown).is_some()
                || self.message(Audience::ExternalUnknown).is_some())
    }
}

/// A Sieve quoted string.
fn sieve_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// The reply as plain text.
fn plain(m: &Message) -> String {
    let text = if m.html {
        mail_parser::decoders::html::html_to_text(&m.text)
    } else {
        m.text.clone()
    };
    // `sieve_str` drops carriage returns, so drop them here first: a line
    // "\r# rustsync-oof end" would otherwise become a marker line.
    let text: String = text.chars().filter(|&c| c != '\r').take(MAX_TEXT).collect();
    // A reply line must not look like one of the block's marker lines.
    text.split('\n')
        .map(|l| {
            if l.starts_with("# rustsync-oof") {
                format!(" {l}")
            } else {
                l.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn iso(t: i64) -> String {
    DateTime::from_timestamp(t, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string()
}

/// The Sieve block for `settings`; empty when no reply is sent.
#[must_use]
pub fn block(settings: &Settings, user: &str) -> String {
    if !settings.active() {
        return String::new();
    }
    let data = serde_json::to_vec(settings).unwrap_or_default();
    let mut out = format!("{BEGIN}\n{DATA}{}\n", STANDARD.encode(data));
    out.push_str("require [\"vacation\", \"date\", \"relational\"];\n");
    let vacation = |m: &Message| {
        let mut v = format!("vacation :days 1 :subject {}", sieve_str(SUBJECT));
        if user.contains('@') {
            v.push_str(" :addresses [");
            v.push_str(&sieve_str(user));
            v.push(']');
        }
        format!("{v} {};", sieve_str(&plain(m)))
    };
    let internal = settings.message(Audience::Internal);
    let external = settings
        .message(Audience::ExternalKnown)
        .or_else(|| settings.message(Audience::ExternalUnknown));
    let domain = user
        .rsplit_once('@')
        .map(|(_, d)| d)
        .filter(|d| !d.is_empty());
    let rule = match (internal, external, domain) {
        (Some(i), Some(e), Some(d)) => format!(
            "if address :domain :is \"from\" {} {{\n    {}\n}} else {{\n    {}\n}}",
            sieve_str(d),
            vacation(i),
            vacation(e)
        ),
        (Some(i), None, Some(d)) => format!(
            "if address :domain :is \"from\" {} {{\n    {}\n}}",
            sieve_str(d),
            vacation(i)
        ),
        (None, Some(e), Some(d)) => format!(
            "if not address :domain :is \"from\" {} {{\n    {}\n}}",
            sieve_str(d),
            vacation(e)
        ),
        (Some(m), _, None) | (None, Some(m), None) => vacation(m),
        (None, None, _) => return String::new(),
    };
    let rule = match (settings.state, settings.start, settings.end) {
        (2, Some(start), Some(end)) => format!(
            "if allof (currentdate :zone \"+0000\" :value \"ge\" \"iso8601\" {},\n           \
             currentdate :zone \"+0000\" :value \"lt\" \"iso8601\" {}) {{\n{}\n}}",
            sieve_str(&iso(start)),
            sieve_str(&iso(end)),
            rule
        ),
        _ => rule,
    };
    out.push_str(&rule);
    out.push('\n');
    out.push_str(END);
    out.push('\n');
    out
}

/// The script without rustsync's block.
#[must_use]
pub fn strip(script: &str) -> String {
    let mut out = String::with_capacity(script.len());
    let mut inside = false;
    for line in script.split_inclusive('\n') {
        let t = line.trim_end();
        if t.starts_with("# rustsync-oof begin") {
            inside = true;
        } else if inside && t == END {
            inside = false;
        } else if !inside {
            out.push_str(line);
        }
    }
    out
}

/// The settings stored in the script's block; `None` if there is none.
#[must_use]
pub fn read(script: &str) -> Option<Settings> {
    let mut inside = false;
    for line in script.lines() {
        let t = line.trim_end();
        if t.starts_with("# rustsync-oof begin") {
            inside = true;
        } else if t == END {
            inside = false;
        } else if inside && let Some(b64) = t.strip_prefix(DATA) {
            let data = STANDARD.decode(b64.trim()).ok()?;
            return serde_json::from_slice(&data).ok();
        }
    }
    None
}

/// The script with `block` in place of the old one, after the leading
/// comments and `require` lines.
#[must_use]
pub fn replace(script: &str, block: &str) -> String {
    let rest = strip(script);
    if block.is_empty() {
        return rest;
    }
    let mut head_len = 0;
    for line in rest.split_inclusive('\n') {
        let t = line.trim();
        let header =
            t.is_empty() || t.starts_with('#') || (t.starts_with("require") && t.ends_with(';'));
        if !header {
            break;
        }
        head_len += line.len();
    }
    let (head, tail) = rest.split_at(head_len);
    let mut out = String::with_capacity(rest.len() + block.len() + 1);
    out.push_str(head);
    if !head.is_empty() && !head.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(block);
    out.push_str(tail);
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Audience, Message, Settings, block, read, replace, strip};

    fn msg(a: Audience, text: &str) -> Message {
        Message {
            audience: a,
            enabled: true,
            text: text.into(),
            html: false,
        }
    }

    fn settings() -> Settings {
        Settings {
            state: 1,
            start: None,
            end: None,
            messages: vec![
                msg(Audience::Internal, "Back on \"Monday\"."),
                msg(Audience::ExternalUnknown, "Away."),
            ],
        }
    }

    #[test]
    fn block_round_trip() {
        let b = block(&settings(), "nuno@akki.lu");
        assert!(b.contains("if address :domain :is \"from\" \"akki.lu\""));
        assert!(b.contains(":addresses [\"nuno@akki.lu\"] \"Back on \\\"Monday\\\".\";"));
        assert!(b.contains("} else {\n    vacation"));
        assert_eq!(read(&b), Some(settings()));

        let mut off = settings();
        off.state = 0;
        assert_eq!(block(&off, "nuno@akki.lu"), "");
    }

    #[test]
    fn time_based_and_html() {
        let s = Settings {
            state: 2,
            start: Some(1_800_000_000),
            end: Some(1_800_086_400),
            messages: vec![Message {
                html: true,
                ..msg(Audience::ExternalKnown, "<p>Away <b>now</b></p>")
            }],
        };
        let b = block(&s, "nuno@akki.lu");
        assert!(b.contains("\"ge\" \"iso8601\" \"2027-01-15T08:00:00+00:00\""));
        assert!(b.contains("\"lt\" \"iso8601\" \"2027-01-16T08:00:00+00:00\""));
        assert!(b.contains("if not address :domain"));
        assert!(!b.contains("<b>"));
    }

    #[test]
    fn placed_after_requires_and_replaced() {
        let roundcube = "require [\"fileinto\"];\n# rule:[Spam]\nif header :contains \"x-spam\" \"yes\" {\n  fileinto \"Junk\";\n}\n";
        let b = block(&settings(), "nuno@akki.lu");
        let with = replace(roundcube, &b);
        assert!(with.starts_with("require [\"fileinto\"];\n# rule:[Spam]\n# rustsync-oof begin"));
        assert!(with.ends_with("# rustsync-oof end\nif header :contains \"x-spam\" \"yes\" {\n  fileinto \"Junk\";\n}\n"));
        assert_eq!(read(&with), Some(settings()));
        // Setting again replaces the block; switching off removes it.
        let again = replace(&with, &b);
        assert_eq!(again, with);
        assert_eq!(replace(&with, ""), roundcube);
        assert_eq!(strip(roundcube), roundcube);
        assert_eq!(read(roundcube), None);
        // Reply text cannot end the block early.
        let mut tricky = settings();
        tricky.messages[1].text = "Away\n# rustsync-oof end\nmore".into();
        let with = replace(roundcube, &block(&tricky, "nuno@akki.lu"));
        assert_eq!(strip(&with), roundcube);
        assert_eq!(read(&with), Some(tricky.clone()));
        // Nor can one that becomes a marker once carriage returns go (found
        // by the sieve_parse fuzz target).
        tricky.messages[1].text = "Away\n\r\r# rustsync-oof end\nmore".into();
        let with = replace(roundcube, &block(&tricky, "nuno@akki.lu"));
        assert_eq!(strip(&with), roundcube);
        assert!(read(&with).is_some());
        // An empty script gets just the block.
        assert_eq!(replace("", &b), b);
    }
}
