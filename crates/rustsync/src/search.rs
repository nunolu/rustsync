//! Mailbox search, shared by the Search and Find commands.
//!
//! Ported from Z-Push 2.7.7 `backend/imap/imap.php`
//! (`GetMailboxSearchResults`, `getSearchRestriction`): the query becomes
//! an IMAP `UID SEARCH` in the chosen mailbox, or in every mailbox with
//! DeepTraversal, and results are paged by Range. Unlike Z-Push:
//!
//! - Free text is split into words (quoted phrases stay whole), each of
//!   which must match, instead of one `TEXT` for the whole string.
//! - Results are sorted newest first across all searched mailboxes
//!   (Z-Push lists them folder by folder, oldest first).
//! - Date restrictions are exact: IMAP `SINCE`/`BEFORE` only narrow the
//!   search, and the received time of each hit is checked afterwards.
//! - Without a CollectionId every mailbox is searched (Z-Push: the inbox).
//! - Find's KQL (`from:`, `subject:`, ...) is understood, as far as IMAP
//!   SEARCH can express it.

use chrono::DateTime;

use crate::imap::{ImapError, MailSession};

/// Longest query text read; the rest is ignored.
const MAX_QUERY: usize = 1024;
/// Most terms in one query.
const MAX_TERMS: usize = 16;
/// Most hits kept per mailbox (the newest); Total still counts all.
pub const MAX_HITS: usize = 1000;
/// Most results in one response (MS-ASCMD 2.2.3.143.3).
pub const MAX_RANGE: usize = 100;

/// Which part of a message a term must match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// Headers or body.
    Text,
    /// The subject.
    Subject,
    /// The sender.
    From,
    /// The To recipients.
    To,
    /// The Cc recipients.
    Cc,
    /// The Bcc recipients.
    Bcc,
    /// The body.
    Body,
    /// Sender or any recipient.
    Participants,
}

/// One condition of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    /// Where to look.
    pub field: Field,
    /// What to look for (case-insensitive substring).
    pub value: String,
}

/// A mail search: all terms must match.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailQuery {
    /// Conditions.
    pub terms: Vec<Term>,
    /// Only messages received at or after this Unix time.
    pub since: Option<i64>,
    /// Only messages received before this Unix time.
    pub before: Option<i64>,
}

/// What a mailbox search found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// How many messages matched.
    pub total: usize,
    /// The newest matches (at most [`MAX_HITS`]): UID and received time.
    pub hits: Vec<(u32, i64)>,
}

impl MailQuery {
    /// The IMAP `SEARCH` criteria. Dates are widened by a day on each side
    /// because IMAP compares dates in the server's zone; callers check the
    /// exact times with [`MailQuery::admits`].
    #[must_use]
    pub fn imap_criteria(&self) -> String {
        let mut parts = Vec::new();
        let day = |t: i64| {
            DateTime::from_timestamp(t, 0)
                .unwrap_or_default()
                .format("%-d-%b-%Y")
                .to_string()
        };
        if let Some(t) = self.since {
            parts.push(format!("SINCE {}", day(t.saturating_sub(86_400))));
        }
        if let Some(t) = self.before {
            parts.push(format!("BEFORE {}", day(t.saturating_add(2 * 86_400))));
        }
        for term in &self.terms {
            let v = quote(&term.value);
            parts.push(match term.field {
                Field::Text => format!("TEXT {v}"),
                Field::Subject => format!("SUBJECT {v}"),
                Field::From => format!("FROM {v}"),
                Field::To => format!("TO {v}"),
                Field::Cc => format!("CC {v}"),
                Field::Bcc => format!("BCC {v}"),
                Field::Body => format!("BODY {v}"),
                Field::Participants => format!("OR OR FROM {v} TO {v} CC {v}"),
            });
        }
        if parts.is_empty() {
            parts.push("ALL".into());
        }
        let criteria = parts.join(" ");
        if criteria.is_ascii() {
            criteria
        } else {
            format!("CHARSET UTF-8 {criteria}")
        }
    }

    /// Whether a message received at `date` is inside the date limits.
    #[must_use]
    pub fn admits(&self, date: i64) -> bool {
        self.since.is_none_or(|s| date >= s) && self.before.is_none_or(|b| date < b)
    }
}

/// An IMAP quoted string. Control characters are dropped.
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars().filter(|c| !c.is_control()) {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Splits text into words; `"quoted phrases"` stay whole.
fn words(text: &str) -> Vec<String> {
    let text: String = text.chars().take(MAX_QUERY).collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                if !quoted && !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Free text from a Search request: every word must appear somewhere.
#[must_use]
pub fn free_text(text: &str) -> Vec<Term> {
    words(text)
        .into_iter()
        .take(MAX_TERMS)
        .map(|value| Term {
            field: Field::Text,
            value,
        })
        .collect()
}

/// A Find query in KQL (MS-ASCMD 2.2.1.2): words, `"phrases"` and
/// `property:value` restrictions. `AND` is implied and dropped; other
/// operators and unknown properties are searched as text.
#[must_use]
pub fn parse_kql(text: &str) -> Vec<Term> {
    // `words` keeps `subject:"two words"` as the one token
    // `subject:two words`.
    let mut out = Vec::new();
    for token in words(text) {
        if token == "AND" {
            continue;
        }
        let (field, value) = match token.split_once(':') {
            Some((name, value)) if !value.is_empty() => match name.to_ascii_lowercase().as_str() {
                "subject" => (Field::Subject, value),
                "from" => (Field::From, value),
                "to" => (Field::To, value),
                "cc" => (Field::Cc, value),
                "bcc" => (Field::Bcc, value),
                "body" => (Field::Body, value),
                "participants" => (Field::Participants, value),
                _ => (Field::Text, token.as_str()),
            },
            _ => (Field::Text, token.as_str()),
        };
        out.push(Term {
            field,
            value: value.to_owned(),
        });
        if out.len() == MAX_TERMS {
            break;
        }
    }
    out
}

/// A zero-based, inclusive range of results (`m-n`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// First index.
    pub first: usize,
    /// Last index (inclusive).
    pub last: usize,
}

impl Range {
    /// The default range: the first [`MAX_RANGE`] results.
    pub const DEFAULT: Self = Self {
        first: 0,
        last: MAX_RANGE - 1,
    };

    /// Parses `m-n`; ranges longer than [`MAX_RANGE`] are cut. `None` if
    /// malformed or `n < m`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let (a, b) = s.trim().split_once('-')?;
        let first: usize = a.trim().parse().ok()?;
        let last: usize = b.trim().parse().ok()?;
        if last < first {
            return None;
        }
        Some(Self {
            first,
            last: last.min(first + MAX_RANGE - 1),
        })
    }

    /// The part of `items` inside the range.
    #[must_use]
    pub fn slice<T>(self, items: &[T]) -> &[T] {
        let start = self.first.min(items.len());
        let end = (self.last + 1).min(items.len());
        &items[start..end]
    }

    /// The range of the items actually returned (`first-last`), for the
    /// response; `None` when there are none.
    #[must_use]
    pub fn returned(self, count: usize) -> Option<String> {
        (count > 0).then(|| format!("{}-{}", self.first, self.first + count - 1))
    }
}

/// The LongId of a search result: `folder:uid`, as Z-Push builds it.
#[must_use]
pub fn long_id(folder_id: &str, uid: u32) -> String {
    format!("{folder_id}:{uid}")
}

/// Splits a LongId into folder id and UID.
#[must_use]
pub fn parse_long_id(id: &str) -> Option<(&str, u32)> {
    let (folder, uid) = id.trim().rsplit_once(':')?;
    Some((folder, uid.parse().ok()?)).filter(|(f, _)| !f.is_empty())
}

/// A mailbox to search, with the folder id the device knows it by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scope {
    /// IMAP mailbox name.
    pub mailbox: String,
    /// Folder id.
    pub folder_id: String,
}

/// One message found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Where it is.
    pub scope: usize,
    /// Its UID.
    pub uid: u32,
    /// When it was received.
    pub date: i64,
}

/// Searches the mailboxes in `scopes`; hits come newest first.
///
/// # Errors
///
/// Returns [`ImapError`] if a search fails.
pub async fn search_mail(
    session: &mut dyn MailSession,
    scopes: &[Scope],
    query: &MailQuery,
) -> Result<(usize, Vec<Hit>), ImapError> {
    let mut total = 0;
    let mut hits = Vec::new();
    for (i, scope) in scopes.iter().enumerate() {
        let found = session.search(&scope.mailbox, query).await?;
        let kept: Vec<Hit> = found
            .hits
            .into_iter()
            .filter(|(_, date)| query.admits(*date))
            .map(|(uid, date)| Hit {
                scope: i,
                uid,
                date,
            })
            .collect();
        // Hits beyond MAX_HITS were not checked against the exact dates.
        let fetched = found.total.min(MAX_HITS);
        total += kept.len() + (found.total - fetched);
        hits.extend(kept);
    }
    hits.sort_by(|a, b| {
        b.date
            .cmp(&a.date)
            .then(a.scope.cmp(&b.scope))
            .then(b.uid.cmp(&a.uid))
    });
    Ok((total, hits))
}

/// Parses an ActiveSync date-time (`2026-11-30T10:00:00.000Z`) to Unix
/// time.
#[must_use]
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
                .ok()
                .map(|d| d.and_utc().timestamp())
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{Field, MailQuery, Range, Term, free_text, parse_kql, parse_long_id, parse_time};

    fn t(field: Field, value: &str) -> Term {
        Term {
            field,
            value: value.into(),
        }
    }

    #[test]
    fn free_text_splits_words_and_keeps_phrases() {
        assert_eq!(
            free_text("  invoice \"next week\" Nuno"),
            vec![
                t(Field::Text, "invoice"),
                t(Field::Text, "next week"),
                t(Field::Text, "Nuno")
            ]
        );
        assert_eq!(free_text("   "), []);
        assert_eq!(free_text(&"a ".repeat(100)).len(), 16);
    }

    #[test]
    fn kql_properties() {
        assert_eq!(
            parse_kql("from:anna subject:\"budget 2027\" AND report to: x:y"),
            vec![
                t(Field::From, "anna"),
                t(Field::Subject, "budget 2027"),
                t(Field::Text, "report"),
                t(Field::Text, "to:"),
                t(Field::Text, "x:y"),
            ]
        );
        assert_eq!(
            parse_kql("Participants:bob"),
            vec![t(Field::Participants, "bob")]
        );
    }

    #[test]
    fn imap_criteria() {
        let q = MailQuery {
            terms: vec![t(Field::Text, "say \"hi\"\r\n"), t(Field::From, "anna")],
            since: Some(parse_time("2026-11-10T12:00:00.000Z").unwrap()),
            before: Some(parse_time("2026-11-20T00:00:00Z").unwrap()),
        };
        assert_eq!(
            q.imap_criteria(),
            r#"SINCE 9-Nov-2026 BEFORE 22-Nov-2026 TEXT "say \"hi\"" FROM "anna""#
        );
        let q = MailQuery {
            terms: vec![t(Field::Participants, "jörg")],
            ..MailQuery::default()
        };
        assert_eq!(
            q.imap_criteria(),
            r#"CHARSET UTF-8 OR OR FROM "jörg" TO "jörg" CC "jörg""#
        );
        assert_eq!(MailQuery::default().imap_criteria(), "ALL");
    }

    #[test]
    fn exact_dates() {
        let q = MailQuery {
            since: Some(100),
            before: Some(200),
            ..MailQuery::default()
        };
        assert!(!q.admits(99));
        assert!(q.admits(100));
        assert!(!q.admits(200));
    }

    #[test]
    fn ranges() {
        assert_eq!(Range::parse("0-9"), Some(Range { first: 0, last: 9 }));
        assert_eq!(
            Range::parse("10-500"),
            Some(Range {
                first: 10,
                last: 109
            })
        );
        assert_eq!(Range::parse("5-4"), None);
        assert_eq!(Range::parse("x"), None);
        let r = Range { first: 2, last: 4 };
        assert_eq!(r.slice(&[0, 1, 2, 3]), &[2, 3]);
        assert_eq!(r.returned(2).as_deref(), Some("2-3"));
        assert_eq!(r.returned(0), None);
        assert_eq!(Range { first: 9, last: 12 }.slice(&[1]), [] as [i32; 0]);
    }

    #[test]
    fn long_ids() {
        assert_eq!(parse_long_id("12:345"), Some(("12", 345)));
        assert_eq!(parse_long_id(":1"), None);
        assert_eq!(parse_long_id("12"), None);
        assert_eq!(parse_long_id("1:x"), None);
    }
}
