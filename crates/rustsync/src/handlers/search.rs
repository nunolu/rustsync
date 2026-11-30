//! Search (MS-ASCMD 2.2.1.16).
//!
//! Ported from Z-Push 2.7.7 `lib/request/search.php`, with the IMAP
//! mailbox search of `backend/imap/imap.php` and the CardDAV GAL search of
//! `backend/carddav/carddav.php` (see [`crate::search`] and [`crate::gal`]
//! for where rustsync differs).
//!
//! - Mailbox: `And` with `airsync:Class`, any number of
//!   `airsync:CollectionId`, `FreeText`, and `GreaterThan`/`LessThan` on
//!   `email:DateReceived`. Results carry Class, LongId (`folder:uid`),
//!   CollectionId and the message as a Sync Add would, with the Search's
//!   own body preferences. An empty `Result` stands for no matches.
//! - GAL: the GAL fields in Z-Push's order. FirstName, LastName and
//!   EmailAddress are always sent (empty if unknown), as Z-Push does for
//!   Nokia devices. Pictures (14.1) honour MaxSize and MaxPictures.
//! - DocumentLibrary is not supported (Status 3, as in Z-Push).
//! - Range defaults to `0-99` and is cut to 100 results; Range is sent
//!   when there are results, Total always.

use std::collections::BTreeMap;

use rustsync_eas::ProtocolVersion;
use rustsync_eas::codepage::{air_sync as s, email as em, gal as g, search as sr};
use rustsync_wbxml::Element;

use super::sync::parse_options;
use super::{Backends, Context, HandlerError, Reply};
use crate::gal;
use crate::imap::{ImapError, MailSession, RawMessage};
use crate::mail::{self, BodyPreference, Rendering};
use crate::search::{self as find, Hit, MailQuery, Range, Scope};

/// Search `Status` values (MS-ASCMD 2.2.3.177.13).
mod status {
    pub const SUCCESS: &str = "1";
    pub const INVALID: &str = "2";
    pub const SERVER_ERROR: &str = "3";
    pub const TOO_COMPLEX: &str = "8";
    pub const TIMED_OUT: &str = "10";
    pub const FOLDER_SYNC: &str = "11";
    /// gal:Picture: no photo.
    pub const NO_PICTURE: &str = "173";
    /// gal:Picture: larger than MaxSize.
    pub const PICTURE_TOO_LARGE: &str = "174";
    /// gal:Picture: more than MaxPictures.
    pub const TOO_MANY_PICTURES: &str = "175";
}

/// A parsed Search request.
#[derive(Debug, Default)]
struct Request {
    store: String,
    /// GAL query text.
    text: Option<String>,
    /// Mailbox restriction.
    query: MailQuery,
    collections: Vec<String>,
    deep: bool,
    range: Option<Range>,
    bad_range: bool,
    too_complex: bool,
    prefs: Vec<BodyPreference>,
    picture: Option<PictureLimits>,
}

/// `Picture` options for GAL results.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PictureLimits {
    /// Largest picture in bytes.
    pub max_size: Option<usize>,
    /// Most pictures in one response.
    pub max_pictures: Option<usize>,
}

impl PictureLimits {
    /// Reads `MaxSize` and `MaxPictures` from a `Picture` element.
    pub(crate) fn parse(e: &Element, page: u8, size_tag: u8, count_tag: u8) -> Self {
        let num = |tag| {
            e.child(page, tag)
                .and_then(Element::text)
                .and_then(|t| t.trim().parse().ok())
        };
        Self {
            max_size: num(size_tag),
            max_pictures: num(count_tag),
        }
    }
}

/// Handles a Search request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let store = body
        .filter(|r| r.page == sr::PAGE && r.tag == sr::SEARCH)
        .and_then(|r| r.child(sr::PAGE, sr::STORE));
    let Some(store) = store else {
        return Ok(top(status::SERVER_ERROR));
    };
    let req = parse(store);
    let reply = match req.store.as_str() {
        "MAILBOX" => mailbox(ctx, backends, &req).await?,
        "GAL" => gal_search(ctx, backends, &req).await,
        _ => {
            tracing::info!(user = %ctx.device.user, store = %req.store, "unsupported Search store");
            return Ok(top(status::SERVER_ERROR));
        }
    };
    Ok(Reply::Wbxml(
        el(sr::SEARCH)
            .with(text(sr::STATUS, status::SUCCESS))
            .with(el(sr::RESPONSE).with(reply)),
    ))
}

fn top(code: &str) -> Reply {
    Reply::Wbxml(el(sr::SEARCH).with(text(sr::STATUS, code)))
}

fn parse(store: &Element) -> Request {
    let mut req = Request::default();
    for e in store.elements() {
        match (e.page, e.tag) {
            (sr::PAGE, sr::NAME) => {
                req.store = e.text().unwrap_or_default().trim().to_ascii_uppercase();
            }
            (sr::PAGE, sr::QUERY) => {
                if e.elements().next().is_none() {
                    req.text = e.text();
                } else {
                    for q in e.elements() {
                        query_part(&mut req, q, true);
                    }
                }
            }
            (sr::PAGE, sr::OPTIONS) => {
                for o in e.elements().filter(|o| o.page == sr::PAGE) {
                    match o.tag {
                        sr::RANGE => {
                            req.range = o.text().as_deref().and_then(Range::parse);
                            req.bad_range = req.range.is_none();
                        }
                        sr::DEEP_TRAVERSAL => req.deep = true,
                        sr::PICTURE => {
                            req.picture = Some(PictureLimits::parse(
                                o,
                                sr::PAGE,
                                sr::MAX_SIZE,
                                sr::MAX_PICTURES,
                            ));
                        }
                        _ => {}
                    }
                }
                req.prefs = parse_options(e).body_prefs;
            }
            _ => {}
        }
    }
    req
}

/// One part of a mailbox query. `top` is true directly under Query or
/// And, where CollectionId is allowed.
fn query_part(req: &mut Request, e: &Element, top: bool) {
    match (e.page, e.tag) {
        (sr::PAGE, sr::AND) if top => {
            for c in e.elements() {
                query_part(req, c, true);
            }
        }
        (s::PAGE, s::COLLECTION_ID) => {
            if top {
                req.collections
                    .extend(e.text().map(|t| t.trim().to_owned()));
            } else {
                req.too_complex = true;
            }
        }
        (s::PAGE, s::CLASS) => {
            if e.text()
                .is_some_and(|c| !c.trim().eq_ignore_ascii_case("Email"))
            {
                req.too_complex = true;
            }
        }
        (sr::PAGE, sr::FREE_TEXT) => {
            let terms = find::free_text(&e.text().unwrap_or_default());
            req.query.terms.extend(terms);
        }
        (sr::PAGE, tag @ (sr::GREATER_THAN | sr::LESS_THAN)) => {
            let on_date = e.child(em::PAGE, em::DATE_RECEIVED).is_some();
            let value = e
                .child(sr::PAGE, sr::VALUE)
                .and_then(Element::text)
                .as_deref()
                .and_then(find::parse_time);
            match (on_date, value) {
                (true, Some(t)) if tag == sr::GREATER_THAN => req.query.since = Some(t),
                (true, Some(t)) => req.query.before = Some(t),
                _ => req.too_complex = true,
            }
        }
        // ConversationId, Or, EqualTo and anything else.
        _ => req.too_complex = true,
    }
}

/// The mailboxes to search: the given folders (and their subfolders
/// with `deep`), or every mailbox. `Err(status)` for folders that are
/// not mailboxes.
///
/// # Errors
///
/// The outer error is a state store failure; the inner one an IMAP
/// failure.
pub(crate) async fn scopes(
    ctx: &Context,
    backends: Backends<'_>,
    session: &mut dyn MailSession,
    collections: &[String],
    deep: bool,
) -> Result<Result<Result<Vec<Scope>, &'static str>, ImapError>, HandlerError> {
    let user = &ctx.device.user;
    let mailboxes = match session.mailboxes().await {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    let selectable: Vec<_> = mailboxes.iter().filter(|m| m.selectable).collect();
    let mut wanted: Vec<String> = Vec::new();
    if collections.is_empty() {
        wanted.extend(selectable.iter().map(|m| m.name.clone()));
    } else {
        for id in collections {
            let Some(name) = backends.state.mailbox_name(user, id).await? else {
                return Ok(Ok(Err(status::FOLDER_SYNC)));
            };
            if deep {
                for m in &selectable {
                    let below = m
                        .delimiter
                        .is_some_and(|d| m.name.starts_with(&format!("{name}{d}")));
                    if m.name == name || below {
                        wanted.push(m.name.clone());
                    }
                }
            } else {
                wanted.push(name);
            }
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    wanted.retain(|m| seen.insert(m.clone()));
    let ids = backends.state.folder_ids(user, wanted.clone()).await?;
    Ok(Ok(Ok(wanted
        .into_iter()
        .map(|mailbox| Scope {
            folder_id: ids.get(&mailbox).map(u64::to_string).unwrap_or_default(),
            mailbox,
        })
        .collect())))
}

/// Fetches the messages of `hits`; the result is in the order of `hits`,
/// with messages that vanished left out.
pub(crate) async fn fetch_hits(
    session: &mut dyn MailSession,
    scopes: &[Scope],
    hits: &[Hit],
) -> Result<Vec<(usize, RawMessage)>, ImapError> {
    let mut by_scope: BTreeMap<usize, Vec<u32>> = BTreeMap::new();
    for h in hits {
        by_scope.entry(h.scope).or_default().push(h.uid);
    }
    let mut got: BTreeMap<(usize, u32), RawMessage> = BTreeMap::new();
    for (scope, uids) in by_scope {
        for m in session.fetch(&scopes[scope].mailbox, &uids).await? {
            got.insert((scope, m.uid), m);
        }
    }
    Ok(hits
        .iter()
        .filter_map(|h| got.remove(&(h.scope, h.uid)).map(|m| (h.scope, m)))
        .collect())
}

/// A Store element with just a status.
fn store_status(code: &str) -> Element {
    el(sr::STORE).with(text(sr::STATUS, code))
}

fn imap_status(e: &ImapError) -> &'static str {
    if matches!(e, ImapError::Timeout) {
        status::TIMED_OUT
    } else {
        status::SERVER_ERROR
    }
}

async fn mailbox(
    ctx: &Context,
    backends: Backends<'_>,
    req: &Request,
) -> Result<Element, HandlerError> {
    if req.bad_range {
        return Ok(store_status(status::INVALID));
    }
    if req.too_complex {
        return Ok(store_status(status::TOO_COMPLEX));
    }
    let c = &ctx.credentials;
    let mut session = match backends.mail.open(&c.user, &c.password).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "Search: {e}");
            return Ok(store_status(imap_status(&e)));
        }
    };
    let result = mailbox_in(ctx, backends, session.as_mut(), req).await;
    let _ = session.logout().await;
    match result? {
        Ok(store) => Ok(store),
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "Search: {e}");
            Ok(store_status(imap_status(&e)))
        }
    }
}

async fn mailbox_in(
    ctx: &Context,
    backends: Backends<'_>,
    session: &mut dyn MailSession,
    req: &Request,
) -> Result<Result<Element, ImapError>, HandlerError> {
    let scopes = match scopes(ctx, backends, session, &req.collections, req.deep).await? {
        Ok(Ok(s)) => s,
        Ok(Err(code)) => return Ok(Ok(store_status(code))),
        Err(e) => return Ok(Err(e)),
    };
    let (total, hits) = match find::search_mail(session, &scopes, &req.query).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let range = req.range.unwrap_or(Range::DEFAULT);
    let page = range.slice(&hits);
    let messages = match fetch_hits(session, &scopes, page).await {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };
    tracing::info!(user = %ctx.device.user, total, returned = messages.len(), "mailbox search");

    let zone = backends
        .dav
        .map_or_else(crate::tz::Zone::utc, crate::dav::DavStore::zone);
    let mut store = el(sr::STORE).with(text(sr::STATUS, status::SUCCESS));
    for (scope, msg) in &messages {
        let folder_id = &scopes[*scope].folder_id;
        let render = Rendering {
            prefs: &req.prefs,
            ios: Rendering::is_ios(&ctx.device_type),
            collection_id: folder_id,
            meetings: Some(mail::Meetings::new(ctx, &zone, &req.prefs)),
        };
        let mut props = el(sr::PROPERTIES);
        props.children = mail::application_data(msg, render).children;
        store = store.with(
            el(sr::RESULT)
                .with(Element::new(s::PAGE, s::CLASS).with("Email"))
                .with(text(sr::LONG_ID, &find::long_id(folder_id, msg.uid)))
                .with(Element::new(s::PAGE, s::COLLECTION_ID).with(folder_id.as_str()))
                .with(props),
        );
    }
    if messages.is_empty() {
        store = store.with(el(sr::RESULT));
    }
    if let Some(r) = range.returned(messages.len()) {
        store = store.with(text(sr::RANGE, &r));
    }
    Ok(Ok(store.with(text(sr::TOTAL, &total.to_string()))))
}

async fn gal_search(ctx: &Context, backends: Backends<'_>, req: &Request) -> Element {
    if req.bad_range {
        return store_status(status::INVALID);
    }
    let range = req.range.unwrap_or(Range::DEFAULT);
    let found = match backends.dav {
        None => gal::Found::default(),
        Some(dav) => {
            let query = req.text.as_deref().unwrap_or_default();
            match gal::search(dav, backends.gal, ctx.dav_login(), query, range).await {
                Ok(f) => f,
                Err(e) => {
                    tracing::error!(user = %ctx.device.user, "GAL search: {e}");
                    return store_status(status::SERVER_ERROR);
                }
            }
        }
    };
    let pictures = if ctx.version >= ProtocolVersion::V14_1 {
        req.picture
    } else {
        None
    };
    let mut store = el(sr::STORE).with(text(sr::STATUS, status::SUCCESS));
    let mut sent_pictures = 0;
    for entry in &found.entries {
        let mut props = gal_properties(entry);
        if let (Some(limits), Some(dav)) = (pictures, backends.dav) {
            props =
                props.with(gal_picture(dav, ctx, entry, limits, &mut sent_pictures, g::PAGE).await);
        }
        store = store.with(el(sr::RESULT).with(props.retagged(sr::PAGE, sr::PROPERTIES)));
    }
    if let Some(r) = range.returned(found.entries.len()) {
        store = store.with(text(sr::RANGE, &r));
    }
    store.with(text(sr::TOTAL, &found.total.to_string()))
}

/// The GAL properties of an entry, in a container to be retagged.
/// DisplayName, FirstName, LastName and EmailAddress are always present.
pub(crate) fn gal_properties(e: &gal::Entry) -> Element {
    let mut p = Element::new(sr::PAGE, sr::PROPERTIES);
    let mut add = |tag: u8, v: Option<&str>, always: bool| {
        if let Some(v) = v.filter(|v| !v.is_empty()) {
            p.children.push(Element::new(g::PAGE, tag).with(v).into());
        } else if always {
            p.children.push(Element::new(g::PAGE, tag).with("").into());
        }
    };
    add(g::DISPLAY_NAME, Some(&e.display_name), true);
    add(g::PHONE, e.phone.as_deref(), false);
    add(g::OFFICE, e.office.as_deref(), false);
    add(g::TITLE, e.title.as_deref(), false);
    add(g::COMPANY, e.company.as_deref(), false);
    add(g::ALIAS, e.alias.as_deref(), false);
    add(g::FIRST_NAME, Some(&e.first_name), true);
    add(g::LAST_NAME, Some(&e.last_name), true);
    add(g::HOME_PHONE, e.home_phone.as_deref(), false);
    add(g::MOBILE_PHONE, e.mobile_phone.as_deref(), false);
    add(g::EMAIL_ADDRESS, Some(&e.email), true);
    p
}

/// The `gal:Picture` of an entry, within the request's limits.
pub(crate) async fn gal_picture(
    dav: &dyn crate::dav::DavStore,
    ctx: &Context,
    entry: &gal::Entry,
    limits: PictureLimits,
    sent: &mut usize,
    page: u8,
) -> Element {
    let pic = |code: &str| {
        Element::new(page, g::PICTURE).with(Element::new(g::PAGE, g::STATUS).with(code))
    };
    if !entry.has_picture {
        return pic(status::NO_PICTURE);
    }
    if limits.max_pictures.is_some_and(|m| *sent >= m) {
        return pic(status::TOO_MANY_PICTURES);
    }
    let Some(data) = gal::picture(dav, ctx.dav_login(), entry).await else {
        return pic(status::NO_PICTURE);
    };
    // Base64 holds 3 bytes in 4 characters.
    if limits.max_size.is_some_and(|m| data.len() / 4 * 3 > m) {
        return pic(status::PICTURE_TOO_LARGE);
    }
    *sent += 1;
    pic(status::SUCCESS).with(Element::new(g::PAGE, g::DATA).with(data))
}

fn el(tag: u8) -> Element {
    Element::new(sr::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(sr::PAGE, tag).with(value)
}

/// Gives an element another page and tag, keeping its children.
trait Retag {
    fn retagged(self, page: u8, tag: u8) -> Self;
}

impl Retag for Element {
    fn retagged(mut self, page: u8, tag: u8) -> Self {
        self.page = page;
        self.tag = tag;
        self
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{
        air_sync as s, air_sync_base as asb, email as em, gal as g, search as sr,
    };
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::dav::fake::FakeDav;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    fn msg(subject: &str, from: &str) -> String {
        format!(
            "From: {from}\r\nTo: nuno@example.org\r\nSubject: {subject}\r\n\
             Date: Mon, 30 Nov 2026 10:00:00 +0000\r\nContent-Type: text/plain\r\n\r\n\
             body of {subject}\r\n"
        )
    }

    fn t(page: u8, tag: u8, v: &str) -> Element {
        Element::new(page, tag).with(v)
    }

    fn mailbox_req(and: Vec<Element>, options: Vec<Element>) -> Element {
        let mut a = Element::new(sr::PAGE, sr::AND);
        a.children = and.into_iter().map(Into::into).collect();
        let mut o = Element::new(sr::PAGE, sr::OPTIONS);
        o.children = options.into_iter().map(Into::into).collect();
        Element::new(sr::PAGE, sr::SEARCH).with(
            Element::new(sr::PAGE, sr::STORE)
                .with(t(sr::PAGE, sr::NAME, "Mailbox"))
                .with(Element::new(sr::PAGE, sr::QUERY).with(a))
                .with(o),
        )
    }

    struct Env {
        state: StateStore,
        mail: FakeMail,
        dav: FakeDav,
        gal: crate::gal::Cache,
        ids: std::collections::HashMap<String, u64>,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids(
                "nuno@example.org",
                vec!["INBOX".into(), "Archive".into(), "Archive.2025".into()],
            )
            .await
            .unwrap();
        let mail =
            FakeMail::with_mailboxes(&[("INBOX", None), ("Archive", None), ("Archive.2025", None)]);
        {
            let mut s = mail.server();
            s.append(
                "INBOX",
                1_000,
                0,
                &msg("Budget 2027", "Anna <anna@example.org>"),
            );
            s.append(
                "INBOX",
                3_000,
                0,
                &msg("Lunch", "Bruno <bruno@example.org>"),
            );
            s.append(
                "Archive",
                2_000,
                0,
                &msg("Old budget", "Anna <anna@example.org>"),
            );
            s.append(
                "Archive.2025",
                500,
                0,
                &msg("Budget 2025", "Anna <anna@example.org>"),
            );
        }
        Env {
            state,
            mail,
            dav: FakeDav::with_addressbook(),
            gal: crate::gal::Cache::default(),
            ids,
        }
    }

    impl Env {
        async fn run(&self, req: Element) -> Element {
            let backends = Backends {
                state: &self.state,
                mail: &self.mail,
                smtp: &crate::smtp::fake::NoSubmission,
                push: &crate::push::Push::new(crate::config::PushConfig::default()),
                dav: Some(&self.dav),
                gal: &self.gal,
                sieve: None,
            };
            match handle(&test_context(Command::Search), backends, Some(&req))
                .await
                .unwrap()
            {
                Reply::Wbxml(e) => e,
                r => panic!("{r:?}"),
            }
        }

        fn id(&self, mailbox: &str) -> String {
            self.ids[mailbox].to_string()
        }
    }

    fn store(resp: &Element) -> &Element {
        assert_eq!(
            resp.child(sr::PAGE, sr::STATUS).unwrap().text().unwrap(),
            "1"
        );
        resp.child(sr::PAGE, sr::RESPONSE)
            .unwrap()
            .child(sr::PAGE, sr::STORE)
            .unwrap()
    }

    fn val(e: &Element, page: u8, tag: u8) -> Option<String> {
        e.child(page, tag).and_then(Element::text)
    }

    fn subjects(store: &Element) -> Vec<String> {
        store
            .elements()
            .filter(|e| e.tag == sr::RESULT)
            .filter_map(|r| r.child(sr::PAGE, sr::PROPERTIES))
            .map(|p| val(p, em::PAGE, em::SUBJECT).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn mailbox_search_in_folder() {
        let env = env().await;
        let resp = env
            .run(mailbox_req(
                vec![
                    t(s::PAGE, s::CLASS, "Email"),
                    t(s::PAGE, s::COLLECTION_ID, &env.id("INBOX")),
                    t(sr::PAGE, sr::FREE_TEXT, "budget"),
                ],
                vec![
                    t(sr::PAGE, sr::RANGE, "0-9"),
                    Element::new(asb::PAGE, asb::BODY_PREFERENCE)
                        .with(t(asb::PAGE, asb::TYPE, "1"))
                        .with(t(asb::PAGE, asb::TRUNCATION_SIZE, "5000")),
                ],
            ))
            .await;
        let st = store(&resp);
        assert_eq!(val(st, sr::PAGE, sr::STATUS).unwrap(), "1");
        assert_eq!(subjects(st), ["Budget 2027"]);
        let r = st.child(sr::PAGE, sr::RESULT).unwrap();
        let order: Vec<(u8, u8)> = r.elements().map(|e| (e.page, e.tag)).collect();
        assert_eq!(
            order,
            [
                (s::PAGE, s::CLASS),
                (sr::PAGE, sr::LONG_ID),
                (s::PAGE, s::COLLECTION_ID),
                (sr::PAGE, sr::PROPERTIES)
            ]
        );
        assert_eq!(
            val(r, sr::PAGE, sr::LONG_ID).unwrap(),
            format!("{}:1", env.id("INBOX"))
        );
        let body = r
            .child(sr::PAGE, sr::PROPERTIES)
            .unwrap()
            .child(asb::PAGE, asb::BODY)
            .unwrap();
        assert!(
            val(body, asb::PAGE, asb::DATA)
                .unwrap()
                .contains("body of Budget")
        );
        assert_eq!(val(st, sr::PAGE, sr::RANGE).unwrap(), "0-0");
        assert_eq!(val(st, sr::PAGE, sr::TOTAL).unwrap(), "1");
    }

    #[tokio::test]
    async fn deep_traversal_and_dates_sorted_newest_first() {
        let env = env().await;
        let deep = || Element::new(sr::PAGE, sr::DEEP_TRAVERSAL);
        let resp = env
            .run(mailbox_req(
                vec![
                    t(s::PAGE, s::COLLECTION_ID, &env.id("Archive")),
                    t(sr::PAGE, sr::FREE_TEXT, "budget"),
                ],
                vec![deep()],
            ))
            .await;
        assert_eq!(subjects(store(&resp)), ["Old budget", "Budget 2025"]);

        // Every mailbox, newest first; then a date limit.
        let resp = env
            .run(mailbox_req(
                vec![t(sr::PAGE, sr::FREE_TEXT, "budget")],
                vec![],
            ))
            .await;
        assert_eq!(
            subjects(store(&resp)),
            ["Old budget", "Budget 2027", "Budget 2025"]
        );
        let after = |secs: i64| {
            Element::new(sr::PAGE, sr::GREATER_THAN)
                .with(Element::new(em::PAGE, em::DATE_RECEIVED))
                .with(t(
                    sr::PAGE,
                    sr::VALUE,
                    &chrono::DateTime::from_timestamp(secs, 0)
                        .unwrap()
                        .format("%Y-%m-%dT%H:%M:%S.000Z")
                        .to_string(),
                ))
        };
        let resp = env
            .run(mailbox_req(
                vec![t(sr::PAGE, sr::FREE_TEXT, "budget"), after(1_000)],
                vec![],
            ))
            .await;
        assert_eq!(subjects(store(&resp)), ["Old budget", "Budget 2027"]);

        // Paging.
        let resp = env
            .run(mailbox_req(
                vec![t(sr::PAGE, sr::FREE_TEXT, "budget")],
                vec![t(sr::PAGE, sr::RANGE, "1-1")],
            ))
            .await;
        let st = store(&resp);
        assert_eq!(subjects(st), ["Budget 2027"]);
        assert_eq!(val(st, sr::PAGE, sr::RANGE).unwrap(), "1-1");
        assert_eq!(val(st, sr::PAGE, sr::TOTAL).unwrap(), "3");
    }

    #[tokio::test]
    async fn no_match_unknown_folder_and_complex_queries() {
        let env = env().await;
        let resp = env
            .run(mailbox_req(
                vec![t(sr::PAGE, sr::FREE_TEXT, "nothing")],
                vec![],
            ))
            .await;
        let st = store(&resp);
        let r = st.child(sr::PAGE, sr::RESULT).unwrap();
        assert!(r.children.is_empty(), "an empty Result for no matches");
        assert!(st.child(sr::PAGE, sr::RANGE).is_none());
        assert_eq!(val(st, sr::PAGE, sr::TOTAL).unwrap(), "0");

        let resp = env
            .run(mailbox_req(
                vec![t(s::PAGE, s::COLLECTION_ID, "999")],
                vec![],
            ))
            .await;
        assert_eq!(val(store(&resp), sr::PAGE, sr::STATUS).unwrap(), "11");

        let or = Element::new(sr::PAGE, sr::OR).with(t(sr::PAGE, sr::FREE_TEXT, "x"));
        let resp = env.run(mailbox_req(vec![or], vec![])).await;
        assert_eq!(val(store(&resp), sr::PAGE, sr::STATUS).unwrap(), "8");

        let resp = env
            .run(mailbox_req(vec![], vec![t(sr::PAGE, sr::RANGE, "9-1")]))
            .await;
        assert_eq!(val(store(&resp), sr::PAGE, sr::STATUS).unwrap(), "2");

        env.mail.server().down = true;
        let resp = env
            .run(mailbox_req(vec![t(sr::PAGE, sr::FREE_TEXT, "x")], vec![]))
            .await;
        assert_eq!(val(store(&resp), sr::PAGE, sr::STATUS).unwrap(), "10");
    }

    fn gal_req(query: &str, picture: Option<Element>) -> Element {
        let mut o = Element::new(sr::PAGE, sr::OPTIONS).with(t(sr::PAGE, sr::RANGE, "0-49"));
        if let Some(p) = picture {
            o = o.with(p);
        }
        Element::new(sr::PAGE, sr::SEARCH).with(
            Element::new(sr::PAGE, sr::STORE)
                .with(t(sr::PAGE, sr::NAME, "GAL"))
                .with(t(sr::PAGE, sr::QUERY, query))
                .with(o),
        )
    }

    const PHOTO: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    #[tokio::test]
    async fn gal_search_with_pictures() {
        let env = env().await;
        env.dav.server().store(
            "/u/contacts/a.vcf",
            &format!(
                "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:a\r\nFN:Anna Almeida\r\nN:Almeida;Anna;;;\r\n\
                 EMAIL:anna@example.org\r\nTEL;TYPE=WORK:+352 2\r\n\
                 PHOTO;ENCODING=b;TYPE=PNG:{PHOTO}\r\nEND:VCARD\r\n"
            ),
        );
        env.dav.server().store(
            "/u/contacts/b.vcf",
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:b\r\nFN:Anabela\r\nEND:VCARD\r\n",
        );
        let resp = env.run(gal_req("ana", None)).await;
        let st = store(&resp);
        let results: Vec<&Element> = st.elements().filter(|e| e.tag == sr::RESULT).collect();
        assert_eq!(results.len(), 1, "\"ana\" is not a prefix of Anna");
        let p = results[0].child(sr::PAGE, sr::PROPERTIES).unwrap();
        let order: Vec<u8> = p.elements().map(|e| e.tag).collect();
        assert_eq!(
            order,
            [
                g::DISPLAY_NAME,
                g::FIRST_NAME,
                g::LAST_NAME,
                g::EMAIL_ADDRESS
            ]
        );
        assert_eq!(val(p, g::PAGE, g::DISPLAY_NAME).unwrap(), "Anabela");
        assert_eq!(
            val(p, g::PAGE, g::EMAIL_ADDRESS).unwrap(),
            "",
            "empty, but present"
        );

        let picture = || {
            Element::new(sr::PAGE, sr::PICTURE)
                .with(t(sr::PAGE, sr::MAX_SIZE, "1000"))
                .with(t(sr::PAGE, sr::MAX_PICTURES, "1"))
        };
        let resp = env.run(gal_req("an", Some(picture()))).await;
        assert_eq!(
            val(store(&resp), sr::PAGE, sr::TOTAL).unwrap(),
            "0",
            "too short"
        );

        let resp = env.run(gal_req("anna alm", Some(picture()))).await;
        let st = store(&resp);
        let p = st
            .child(sr::PAGE, sr::RESULT)
            .unwrap()
            .child(sr::PAGE, sr::PROPERTIES)
            .unwrap();
        assert_eq!(val(p, g::PAGE, g::PHONE).unwrap(), "+352 2");
        let pic = p.child(g::PAGE, g::PICTURE).unwrap();
        assert_eq!(val(pic, g::PAGE, g::STATUS).unwrap(), "1");
        assert_eq!(val(pic, g::PAGE, g::DATA).unwrap(), PHOTO);
        assert_eq!(val(st, sr::PAGE, sr::RANGE).unwrap(), "0-0");
        assert_eq!(val(st, sr::PAGE, sr::TOTAL).unwrap(), "1");

        let small = Element::new(sr::PAGE, sr::PICTURE).with(t(sr::PAGE, sr::MAX_SIZE, "10"));
        let resp = env.run(gal_req("anna", Some(small))).await;
        let pic = store(&resp)
            .child(sr::PAGE, sr::RESULT)
            .unwrap()
            .child(sr::PAGE, sr::PROPERTIES)
            .unwrap()
            .child(g::PAGE, g::PICTURE)
            .unwrap();
        assert_eq!(val(pic, g::PAGE, g::STATUS).unwrap(), "174");
    }

    #[tokio::test]
    async fn unsupported_store() {
        let env = env().await;
        let req = Element::new(sr::PAGE, sr::SEARCH)
            .with(Element::new(sr::PAGE, sr::STORE).with(t(sr::PAGE, sr::NAME, "DocumentLibrary")));
        let resp = env.run(req).await;
        assert_eq!(val(&resp, sr::PAGE, sr::STATUS).unwrap(), "3");
        assert!(resp.child(sr::PAGE, sr::RESPONSE).is_none());
    }
}
