//! GetItemEstimate (MS-ASCMD 2.2.1.9).
//!
//! Ported from Z-Push 2.7.7 `lib/request/getitemestimate.php`:
//!
//! - Each Collection is answered with a Response holding Status, then
//!   Collection with CollectionId and Estimate.
//! - The estimate is what the next Sync with that key would send, using the
//!   options in the request, else the remembered ones.
//! - SyncKey `0` is Status 3 (not primed), an unknown key or a changed
//!   UIDVALIDITY is Status 4, and an unknown folder is Status 2.

use rustsync_eas::codepage::{air_sync as s, get_item_estimate as gie};
use rustsync_wbxml::Element;

use super::sync::{
    CollectionState, DavState, cutoff, dav_pending, dav_range, parse_options, pending,
};
use super::{Backends, Context, HandlerError, Reply};
use crate::dav::Collection;
use crate::hierarchy::Target;
use crate::imap::{ImapError, MailSession};

/// GetItemEstimate `Status` values (MS-ASCMD 2.2.3.177.7).
mod status {
    pub const SUCCESS: &str = "1";
    pub const INVALID_COLLECTION: &str = "2";
    pub const NOT_PRIMED: &str = "3";
    pub const INVALID_SYNC_KEY: &str = "4";
}

/// Handles a GetItemEstimate request.
///
/// # Errors
///
/// Returns [`HandlerError::BadRequest`] for a document that is not a
/// GetItemEstimate, and [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(collections) = body
        .filter(|r| r.page == gie::PAGE && r.tag == gie::GET_ITEM_ESTIMATE)
        .and_then(|r| r.child(gie::PAGE, gie::COLLECTIONS))
    else {
        return Err(HandlerError::BadRequest(
            "GetItemEstimate without Collections",
        ));
    };
    let mut session: Option<Box<dyn MailSession>> = None;
    let mut out = el(gie::GET_ITEM_ESTIMATE);
    for c in collections
        .elements()
        .filter(|e| e.page == gie::PAGE && e.tag == gie::COLLECTION)
    {
        let id = c
            .child(gie::PAGE, gie::COLLECTION_ID)
            .and_then(Element::text)
            .unwrap_or_default();
        let (code, estimate) = estimate(ctx, backends, &mut session, c, &id).await?;
        let mut coll = el(gie::COLLECTION).with(text(gie::COLLECTION_ID, &id));
        if let Some(n) = estimate {
            coll = coll.with(text(gie::ESTIMATE, &n.to_string()));
        }
        out = out.with(el(gie::RESPONSE).with(text(gie::STATUS, code)).with(coll));
    }
    if let Some(s) = session.take() {
        let _ = s.logout().await;
    }
    Ok(Reply::Wbxml(out))
}

async fn estimate(
    ctx: &Context,
    backends: Backends<'_>,
    session: &mut Option<Box<dyn MailSession>>,
    c: &Element,
    id: &str,
) -> Result<(&'static str, Option<usize>), HandlerError> {
    let device = &ctx.device;
    let mailbox = match backends.state.folder_target(&device.user, id).await? {
        Some(Target::Mailbox(m)) => m,
        Some(Target::Dav(coll)) if backends.dav.is_some() => {
            return dav_estimate(ctx, backends, c, id, &coll).await;
        }
        _ => return Ok((status::INVALID_COLLECTION, None)),
    };
    let key = c.child(s::PAGE, s::SYNC_KEY).and_then(Element::text);
    let key = match key.as_deref().map(str::trim) {
        Some("0") | None => return Ok((status::NOT_PRIMED, None)),
        Some(k) => k.parse::<u64>().ok().filter(|k| *k > 0),
    };
    let loaded = match key {
        Some(k) => {
            backends
                .state
                .collection::<CollectionState>(device, id, k)
                .await?
        }
        None => None,
    };
    let Some(mut st) = loaded else {
        return Ok((status::INVALID_SYNC_KEY, None));
    };
    if let Some(o) = c.child(s::PAGE, s::OPTIONS) {
        st.options = parse_options(o);
    }

    let result: Result<_, ImapError> = async {
        if session.is_none() {
            let cr = &ctx.credentials;
            *session = Some(backends.mail.open(&cr.user, &cr.password).await?);
        }
        let s = session.as_mut().ok_or(ImapError::Timeout)?;
        s.folder_state(&mailbox, cutoff(st.options.filter_type))
            .await
    }
    .await;
    match result {
        Ok(fs) if st.uid_validity != 0 && st.uid_validity != fs.uid_validity => {
            Ok((status::INVALID_SYNC_KEY, None))
        }
        Ok(fs) => Ok((status::SUCCESS, Some(pending(&st, &fs).len()))),
        Err(e) => {
            // Z-Push answers backend failures with Status 2, which makes
            // the device run FolderSync and try again.
            tracing::error!(user = %device.user, %mailbox, "estimate: {e}");
            Ok((status::INVALID_COLLECTION, None))
        }
    }
}

/// The estimate for a DAV collection: its pending changes.
async fn dav_estimate(
    ctx: &Context,
    backends: Backends<'_>,
    c: &Element,
    id: &str,
    coll: &Collection,
) -> Result<(&'static str, Option<usize>), HandlerError> {
    let key = c.child(s::PAGE, s::SYNC_KEY).and_then(Element::text);
    let key = match key.as_deref().map(str::trim) {
        Some("0") | None => return Ok((status::NOT_PRIMED, None)),
        Some(k) => k.parse::<u64>().ok().filter(|k| *k > 0),
    };
    let loaded = match key {
        Some(k) => {
            backends
                .state
                .collection::<DavState>(&ctx.device, id, k)
                .await?
        }
        None => None,
    };
    let (Some(st), Some(dav)) = (loaded, backends.dav) else {
        return Ok((status::INVALID_SYNC_KEY, None));
    };
    let login = ctx.dav_login();
    let result = async {
        let ctag = dav.ctag(login, &coll.href).await?;
        if ctag.is_some() && ctag == st.ctag {
            return Ok(0);
        }
        let listing = dav
            .list(
                login,
                coll,
                dav_range(coll.kind, st.options.filter_type).as_ref(),
            )
            .await?;
        Ok::<_, crate::dav::DavError>(dav_pending(&st, &listing).len())
    }
    .await;
    match result {
        Ok(n) => Ok((status::SUCCESS, Some(n))),
        Err(e) => {
            tracing::error!(user = %ctx.device.user, href = %coll.href, "estimate: {e}");
            Ok((status::INVALID_COLLECTION, None))
        }
    }
}

fn el(tag: u8) -> Element {
    Element::new(gie::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(gie::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{air_sync as s, get_item_estimate as gie};
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::handlers::sync::CollectionState;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::Flags;
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    const MSG: &str = "From: a@example.org\r\nSubject: hi\r\n\r\nbody\r\n";

    fn coll(key: &str, id: &str, filter: Option<&str>) -> Element {
        let mut c = Element::new(gie::PAGE, gie::COLLECTION)
            .with(Element::new(s::PAGE, s::SYNC_KEY).with(key))
            .with(Element::new(gie::PAGE, gie::COLLECTION_ID).with(id));
        if let Some(f) = filter {
            c = c.with(
                Element::new(s::PAGE, s::OPTIONS)
                    .with(Element::new(s::PAGE, s::FILTER_TYPE).with(f)),
            );
        }
        c
    }

    async fn run(
        state: &StateStore,
        mail: &FakeMail,
        cs: Vec<Element>,
    ) -> Vec<(String, Option<String>)> {
        let mut list = Element::new(gie::PAGE, gie::COLLECTIONS);
        for c in cs {
            list = list.with(c);
        }
        let root = Element::new(gie::PAGE, gie::GET_ITEM_ESTIMATE).with(list);
        let backends = Backends {
            state,
            mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        let Reply::Wbxml(doc) = handle(
            &test_context(Command::GetItemEstimate),
            backends,
            Some(&root),
        )
        .await
        .unwrap() else {
            panic!()
        };
        let bytes = rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), doc);
        doc.elements()
            .map(|r| {
                let tags: Vec<u8> = r.elements().map(|e| e.tag).collect();
                assert_eq!(tags, [gie::STATUS, gie::COLLECTION]);
                let c = r.child(gie::PAGE, gie::COLLECTION).unwrap();
                (
                    r.child(gie::PAGE, gie::STATUS).unwrap().text().unwrap(),
                    c.child(gie::PAGE, gie::ESTIMATE).and_then(Element::text),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn estimates() {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into()])
            .await
            .unwrap();
        let inbox = ids["INBOX"].to_string();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None)]);
        let old = mail.server().append("INBOX", 0, 0, MSG);
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let a = mail.server().append("INBOX", now, 0, MSG);
        mail.server().append("INBOX", now, 0, MSG);

        let device = test_context(Command::GetItemEstimate).device;
        // Key 1: nothing on the device yet.
        state
            .set_collection(&device, &inbox, 1, &CollectionState::default())
            .await
            .unwrap();
        // Key 2: the device holds `old` and `a`; `a` became read.
        let validity = mail.server().folders["INBOX"].validity;
        let st = CollectionState {
            uid_validity: validity,
            items: [(old, Flags(0)), (a, Flags(0))].into(),
            ..CollectionState::default()
        };
        state.set_collection(&device, &inbox, 2, &st).await.unwrap();
        mail.server()
            .folders
            .get_mut("INBOX")
            .unwrap()
            .messages
            .get_mut(&a)
            .unwrap()
            .flags = Flags(Flags::SEEN);

        let r = run(
            &state,
            &mail,
            vec![
                coll("1", &inbox, None),
                coll("1", &inbox, Some("3")),
                coll("2", &inbox, None),
                coll("0", &inbox, None),
                coll("9", &inbox, None),
                coll("1", "77", None),
            ],
        )
        .await;
        let some = |s: &str, n: &str| (s.to_owned(), Some(n.to_owned()));
        let none = |s: &str| (s.to_owned(), None);
        assert_eq!(
            r,
            [
                some("1", "3"),
                // Within 7 days only the two new messages count.
                some("1", "2"),
                // One add and one change.
                some("1", "2"),
                none("3"),
                none("4"),
                none("2"),
            ]
        );
    }
}
