//! Find (MS-ASCMD 2.2.1.2, ActiveSync 16.1).
//!
//! Z-Push 2.7.7 has no Find command; this follows MS-ASCMD and reuses the
//! Search machinery ([`crate::search`], [`crate::gal`]):
//!
//! - Mailbox: the Query's FreeText is KQL (`from:`, `to:`, `subject:`,
//!   `body:`, phrases, words); `airsync:CollectionId` picks the folder
//!   (with DeepTraversal its subfolders too), otherwise every mailbox is
//!   searched. Results carry Class, ServerId and CollectionId, so the
//!   device can fetch a message with ItemOperations, and the Find
//!   properties: Subject, DateReceived, DisplayTo, DisplayCc, Importance,
//!   Read, Preview, HasAttachments and From.
//! - GAL: as in Search, with only the non-empty properties.
//! - Range defaults to `0-99` (at most 100 results); Total is always sent.
//!   Results are not kept between requests: a later Range runs the query
//!   again, so the SearchId is not needed.

use rustsync_eas::codepage::{
    air_sync as s, air_sync_base as asb, email as em, find as f, item_operations as io,
};
use rustsync_wbxml::Element;

use super::search::{PictureLimits, fetch_hits, gal_picture, gal_properties, scopes};
use super::{Backends, Context, HandlerError, Reply};
use crate::gal;
use crate::imap::{ImapError, MailSession, RawMessage};
use crate::mail::{self, BodyPreference, Rendering, body_type};
use crate::search::{self, MailQuery, Range};

/// Find `Status` values (MS-ASCMD 2.2.3.177.2).
mod status {
    pub const SUCCESS: &str = "1";
    pub const INVALID: &str = "2";
    pub const FOLDER_SYNC: &str = "3";
}

/// What to search.
#[derive(Debug)]
enum Criterion {
    Mailbox {
        query: MailQuery,
        collections: Vec<String>,
        deep: bool,
    },
    Gal {
        query: String,
        picture: Option<PictureLimits>,
    },
}

/// Handles a Find request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some((criterion, range)) = body
        .filter(|r| r.page == f::PAGE && r.tag == f::FIND)
        .and_then(parse)
    else {
        return Ok(top(status::INVALID));
    };
    let response = match &criterion {
        Criterion::Mailbox {
            query,
            collections,
            deep,
        } => match mailbox(ctx, backends, query, collections, *deep, range).await? {
            Ok(r) => r,
            Err(code) => return Ok(top(code)),
        },
        Criterion::Gal { query, picture } => {
            match gal_find(ctx, backends, query, *picture, range).await {
                Ok(r) => r,
                Err(code) => return Ok(top(code)),
            }
        }
    };
    Ok(Reply::Wbxml(
        el(f::FIND)
            .with(text(f::STATUS, status::SUCCESS))
            .with(response),
    ))
}

fn top(code: &str) -> Reply {
    Reply::Wbxml(el(f::FIND).with(text(f::STATUS, code)))
}

fn parse(root: &Element) -> Option<(Criterion, Range)> {
    let exec = root.child(f::PAGE, f::EXECUTE_SEARCH)?;
    let range_of = |options: Option<&Element>| -> Option<Range> {
        match options
            .and_then(|o| o.child(f::PAGE, f::RANGE))
            .and_then(Element::text)
        {
            Some(r) => Range::parse(&r),
            None => Some(Range::DEFAULT),
        }
    };
    if let Some(mb) = exec.child(f::PAGE, f::MAIL_BOX_SEARCH_CRITERION) {
        let q = mb.child(f::PAGE, f::QUERY)?;
        let options = mb.child(f::PAGE, f::OPTIONS);
        let mut query = MailQuery::default();
        let mut collections = Vec::new();
        for e in q.elements() {
            match (e.page, e.tag) {
                (f::PAGE, f::FREE_TEXT) => {
                    query
                        .terms
                        .extend(search::parse_kql(&e.text().unwrap_or_default()));
                }
                (s::PAGE, s::COLLECTION_ID) => {
                    collections.extend(e.text().map(|t| t.trim().to_owned()));
                }
                (s::PAGE, s::CLASS)
                    if e.text()
                        .is_some_and(|c| !c.trim().eq_ignore_ascii_case("Email")) =>
                {
                    return None;
                }
                _ => {}
            }
        }
        let deep = options
            .and_then(|o| o.child(f::PAGE, f::DEEP_TRAVERSAL))
            .is_some();
        return Some((
            Criterion::Mailbox {
                query,
                collections,
                deep,
            },
            range_of(options)?,
        ));
    }
    let g = exec.child(f::PAGE, f::GAL_SEARCH_CRITERION)?;
    let options = g.child(f::PAGE, f::OPTIONS);
    let picture = options
        .and_then(|o| o.child(f::PAGE, f::PICTURE))
        .map(|p| PictureLimits::parse(p, f::PAGE, f::MAX_SIZE, f::MAX_PICTURES));
    Some((
        Criterion::Gal {
            query: g.child(f::PAGE, f::QUERY).and_then(Element::text)?,
            picture,
        },
        range_of(options)?,
    ))
}

/// The Response element with its store, status, results, range and total.
fn response(store: &str, results: Vec<Element>, range: Range, total: usize) -> Element {
    let mut r = el(f::RESPONSE)
        .with(Element::new(io::PAGE, io::STORE).with(store))
        .with(text(f::STATUS, status::SUCCESS));
    let count = results.len();
    for x in results {
        r = r.with(x);
    }
    if let Some(returned) = range.returned(count) {
        r = r.with(text(f::RANGE, &returned));
    }
    r.with(text(f::TOTAL, &total.to_string()))
}

async fn mailbox(
    ctx: &Context,
    backends: Backends<'_>,
    query: &MailQuery,
    collections: &[String],
    deep: bool,
    range: Range,
) -> Result<Result<Element, &'static str>, HandlerError> {
    let c = &ctx.credentials;
    let mut session = match backends.mail.open(&c.user, &c.password).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "Find: {e}");
            return Ok(Err(status::INVALID));
        }
    };
    let result = mailbox_in(
        ctx,
        backends,
        session.as_mut(),
        query,
        collections,
        deep,
        range,
    )
    .await;
    let _ = session.logout().await;
    match result? {
        Ok(r) => Ok(r),
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "Find: {e}");
            // Find has no server-error status; 2 is the closest.
            Ok(Err(status::INVALID))
        }
    }
}

async fn mailbox_in(
    ctx: &Context,
    backends: Backends<'_>,
    session: &mut dyn MailSession,
    query: &MailQuery,
    collections: &[String],
    deep: bool,
    range: Range,
) -> Result<Result<Result<Element, &'static str>, ImapError>, HandlerError> {
    let scopes = match scopes(ctx, backends, session, collections, deep).await? {
        Ok(Ok(s)) => s,
        Ok(Err(_)) => return Ok(Ok(Err(status::FOLDER_SYNC))),
        Err(e) => return Ok(Err(e)),
    };
    let (total, hits) = match search::search_mail(session, &scopes, query).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let messages = match fetch_hits(session, &scopes, range.slice(&hits)).await {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    tracing::info!(user = %ctx.device.user, total, returned = messages.len(), "Find");
    let results = messages
        .iter()
        .map(|(scope, msg)| {
            let folder = &scopes[*scope].folder_id;
            let mut props = el(f::PROPERTIES);
            props.children = properties(msg, folder)
                .into_iter()
                .map(Into::into)
                .collect();
            el(f::RESULT)
                .with(Element::new(s::PAGE, s::CLASS).with("Email"))
                .with(Element::new(s::PAGE, s::SERVER_ID).with(msg.uid.to_string()))
                .with(Element::new(s::PAGE, s::COLLECTION_ID).with(folder.as_str()))
                .with(props)
        })
        .collect();
    Ok(Ok(Ok(response("Mailbox", results, range, total))))
}

/// The Find properties of a message (MS-ASCMD 6.8 `FindProperties`).
fn properties(msg: &RawMessage, folder: &str) -> Vec<Element> {
    let prefs = [BodyPreference {
        kind: body_type::PLAIN,
        truncation: Some(0),
        all_or_none: false,
        preview: Some(255),
    }];
    let render = Rendering {
        prefs: &prefs,
        ios: false,
        collection_id: folder,
        meetings: None,
    };
    let data = mail::application_data(msg, render);
    let pick = |page: u8, tag: u8| data.child(page, tag).cloned();
    let mut out: Vec<Element> = [
        pick(em::PAGE, em::SUBJECT),
        pick(em::PAGE, em::DATE_RECEIVED),
        pick(em::PAGE, em::DISPLAY_TO),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Some(cc) = display_cc(&msg.raw) {
        out.push(text(f::DISPLAY_CC, &cc));
    }
    out.extend(
        [pick(em::PAGE, em::IMPORTANCE), pick(em::PAGE, em::READ)]
            .into_iter()
            .flatten(),
    );
    if let Some(p) = data
        .child(asb::PAGE, asb::BODY)
        .and_then(|b| b.child(asb::PAGE, asb::PREVIEW))
        .and_then(Element::text)
    {
        out.push(text(f::PREVIEW, &p));
    }
    let attached = data.child(asb::PAGE, asb::ATTACHMENTS).is_some();
    out.push(text(f::HAS_ATTACHMENTS, if attached { "1" } else { "0" }));
    out.extend(pick(em::PAGE, em::FROM));
    out
}

/// The display names of the Cc recipients, `;`-separated like DisplayTo.
fn display_cc(raw: &[u8]) -> Option<String> {
    let m = mail_parser::MessageParser::default().parse_headers(raw)?;
    let names: Vec<String> = m
        .cc()?
        .iter()
        .filter_map(|a| {
            a.name()
                .map(str::to_owned)
                .or_else(|| a.address().map(str::to_owned))
        })
        .collect();
    (!names.is_empty()).then(|| names.join("; "))
}

async fn gal_find(
    ctx: &Context,
    backends: Backends<'_>,
    query: &str,
    picture: Option<PictureLimits>,
    range: Range,
) -> Result<Element, &'static str> {
    let found = match backends.dav {
        None => gal::Found::default(),
        Some(dav) => gal::search(dav, backends.gal, ctx.dav_login(), query, range)
            .await
            .map_err(|e| {
                tracing::error!(user = %ctx.device.user, "Find GAL: {e}");
                status::INVALID
            })?,
    };
    let mut results = Vec::with_capacity(found.entries.len());
    let mut sent = 0;
    for entry in &found.entries {
        let mut props = gal_properties(entry);
        // Find sends only the properties that have a value.
        props.children.retain(
            |n| !matches!(n, rustsync_wbxml::Node::Element(e) if e.text().as_deref() == Some("")),
        );
        props.page = f::PAGE;
        props.tag = f::PROPERTIES;
        if let (Some(limits), Some(dav)) = (picture, backends.dav) {
            props = props.with(
                gal_picture(
                    dav,
                    ctx,
                    entry,
                    limits,
                    &mut sent,
                    rustsync_eas::codepage::gal::PAGE,
                )
                .await,
            );
        }
        results.push(el(f::RESULT).with(props));
    }
    Ok(response("GAL", results, range, found.total))
}

fn el(tag: u8) -> Element {
    Element::new(f::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(f::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{
        air_sync as s, email as em, find as f, gal as g, item_operations as io,
    };
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::dav::fake::FakeDav;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    const SEARCH_ID: &str = "3a1f0b38-6a5e-4d9c-9d3c-1b2a3c4d5e6f";

    fn t(page: u8, tag: u8, v: &str) -> Element {
        Element::new(page, tag).with(v)
    }

    fn mailbox_find(free: &str, collection: Option<&str>, range: Option<&str>) -> Element {
        let mut q = Element::new(f::PAGE, f::QUERY)
            .with(t(s::PAGE, s::CLASS, "Email"))
            .with(t(f::PAGE, f::FREE_TEXT, free));
        if let Some(c) = collection {
            q = q.with(t(s::PAGE, s::COLLECTION_ID, c));
        }
        let mut crit = Element::new(f::PAGE, f::MAIL_BOX_SEARCH_CRITERION).with(q);
        if let Some(r) = range {
            crit = crit.with(Element::new(f::PAGE, f::OPTIONS).with(t(f::PAGE, f::RANGE, r)));
        }
        Element::new(f::PAGE, f::FIND)
            .with(t(f::PAGE, f::SEARCH_ID, SEARCH_ID))
            .with(Element::new(f::PAGE, f::EXECUTE_SEARCH).with(crit))
    }

    async fn run(state: &StateStore, mail: &FakeMail, dav: &FakeDav, req: Element) -> Element {
        let backends = Backends {
            state,
            mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: Some(dav),
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        let Reply::Wbxml(doc) = handle(&test_context(Command::Find), backends, Some(&req))
            .await
            .unwrap()
        else {
            panic!()
        };
        rustsync_wbxml::encode(&doc).unwrap();
        doc
    }

    fn val(e: &Element, page: u8, tag: u8) -> Option<String> {
        e.child(page, tag).and_then(Element::text)
    }

    #[tokio::test]
    async fn finds_mail_with_kql() {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into()])
            .await
            .unwrap();
        let inbox = ids["INBOX"].to_string();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None)]);
        mail.server().append(
            "INBOX",
            2_000,
            0,
            "From: Anna <anna@example.org>\r\nTo: Nuno <nuno@example.org>\r\n\
             Cc: Bruno <bruno@example.org>\r\nSubject: Budget 2027\r\n\
             Content-Type: text/plain\r\n\r\nThe numbers are in.\r\n",
        );
        mail.server().append(
            "INBOX",
            1_000,
            0,
            "From: Bruno <bruno@example.org>\r\nSubject: Budget lunch\r\n\r\nPizza?\r\n",
        );
        let dav = FakeDav::with_addressbook();

        let doc = run(
            &state,
            &mail,
            &dav,
            mailbox_find("budget from:anna", Some(&inbox), None),
        )
        .await;
        assert_eq!(val(&doc, f::PAGE, f::STATUS).unwrap(), "1");
        let resp = doc.child(f::PAGE, f::RESPONSE).unwrap();
        assert_eq!(val(resp, io::PAGE, io::STORE).unwrap(), "Mailbox");
        assert_eq!(val(resp, f::PAGE, f::STATUS).unwrap(), "1");
        assert_eq!(val(resp, f::PAGE, f::TOTAL).unwrap(), "1");
        assert_eq!(val(resp, f::PAGE, f::RANGE).unwrap(), "0-0");
        let r = resp.child(f::PAGE, f::RESULT).unwrap();
        assert_eq!(val(r, s::PAGE, s::SERVER_ID).unwrap(), "1");
        assert_eq!(val(r, s::PAGE, s::COLLECTION_ID).unwrap(), inbox);
        let p = r.child(f::PAGE, f::PROPERTIES).unwrap();
        assert_eq!(val(p, em::PAGE, em::SUBJECT).unwrap(), "Budget 2027");
        assert_eq!(val(p, f::PAGE, f::DISPLAY_CC).unwrap(), "Bruno");
        assert_eq!(val(p, f::PAGE, f::PREVIEW).unwrap(), "The numbers are in.");
        assert_eq!(val(p, f::PAGE, f::HAS_ATTACHMENTS).unwrap(), "0");
        assert!(
            val(p, em::PAGE, em::FROM)
                .unwrap()
                .contains("anna@example.org")
        );

        // Every folder, paged.
        let doc = run(
            &state,
            &mail,
            &dav,
            mailbox_find("budget", None, Some("1-5")),
        )
        .await;
        let resp = doc.child(f::PAGE, f::RESPONSE).unwrap();
        assert_eq!(val(resp, f::PAGE, f::TOTAL).unwrap(), "2");
        assert_eq!(val(resp, f::PAGE, f::RANGE).unwrap(), "1-1");
        let p = resp
            .child(f::PAGE, f::RESULT)
            .and_then(|r| r.child(f::PAGE, f::PROPERTIES))
            .unwrap();
        assert_eq!(val(p, em::PAGE, em::SUBJECT).unwrap(), "Budget lunch");

        // Nothing found: no Result, Total 0.
        let doc = run(
            &state,
            &mail,
            &dav,
            mailbox_find("subject:holiday", None, None),
        )
        .await;
        let resp = doc.child(f::PAGE, f::RESPONSE).unwrap();
        assert!(resp.child(f::PAGE, f::RESULT).is_none());
        assert_eq!(val(resp, f::PAGE, f::TOTAL).unwrap(), "0");

        // Unknown folder, bad range, malformed request.
        let doc = run(&state, &mail, &dav, mailbox_find("x", Some("999"), None)).await;
        assert_eq!(val(&doc, f::PAGE, f::STATUS).unwrap(), "3");
        let doc = run(&state, &mail, &dav, mailbox_find("x", None, Some("5-1"))).await;
        assert_eq!(val(&doc, f::PAGE, f::STATUS).unwrap(), "2");
        let doc = run(&state, &mail, &dav, Element::new(f::PAGE, f::FIND)).await;
        assert_eq!(val(&doc, f::PAGE, f::STATUS).unwrap(), "2");
    }

    #[tokio::test]
    async fn finds_people() {
        let state = StateStore::in_memory().unwrap();
        let mail = FakeMail::default();
        let dav = FakeDav::with_addressbook();
        dav.server().store(
            "/u/contacts/a.vcf",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:a\r\nFN:Anna Almeida\r\nN:Almeida;Anna;;;\r\n\
             EMAIL:anna@example.org\r\nEND:VCARD\r\n",
        );
        dav.server().store(
            "/u/contacts/b.vcf",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b\r\nFN:Annabel\r\nEND:VCARD\r\n",
        );
        let req = Element::new(f::PAGE, f::FIND)
            .with(t(f::PAGE, f::SEARCH_ID, SEARCH_ID))
            .with(
                Element::new(f::PAGE, f::EXECUTE_SEARCH).with(
                    Element::new(f::PAGE, f::GAL_SEARCH_CRITERION)
                        .with(t(f::PAGE, f::QUERY, "anna"))
                        .with(
                            Element::new(f::PAGE, f::OPTIONS)
                                .with(t(f::PAGE, f::RANGE, "0-9"))
                                .with(Element::new(f::PAGE, f::PICTURE)),
                        ),
                ),
            );
        let doc = run(&state, &mail, &dav, req).await;
        let resp = doc.child(f::PAGE, f::RESPONSE).unwrap();
        assert_eq!(val(resp, io::PAGE, io::STORE).unwrap(), "GAL");
        assert_eq!(val(resp, f::PAGE, f::TOTAL).unwrap(), "2");
        let results: Vec<&Element> = resp.elements().filter(|e| e.tag == f::RESULT).collect();
        let annabel = results[1].child(f::PAGE, f::PROPERTIES).unwrap();
        let tags: Vec<u8> = annabel.elements().map(|e| e.tag).collect();
        assert_eq!(tags, [g::DISPLAY_NAME, g::PICTURE], "no empty properties");
        assert_eq!(
            val(
                annabel.child(g::PAGE, g::PICTURE).unwrap(),
                g::PAGE,
                g::STATUS
            )
            .unwrap(),
            "173"
        );
    }
}
