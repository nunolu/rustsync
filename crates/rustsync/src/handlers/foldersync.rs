//! FolderSync (MS-ASCMD 2.2.1.5).
//!
//! Ported from Z-Push 2.7.7 `lib/request/foldersync.php`:
//!
//! - SyncKey `0` starts over: every folder is sent as an Add, and the reply
//!   carries the `MS-ASProtocolVersions`/`MS-ASProtocolCommands` headers.
//! - Otherwise the folders sent under that key are compared with the
//!   current IMAP mailboxes. A new key is issued only when something changed.
//! - An unknown key is Status 9, so the device starts over with `0`.
//! - Status, SyncKey, then Changes with Count (also when 0), in that order.
//! - The Android "validate" pseudo device gets Status 6 (`IsValidDeviceID`).
//!
//! Folder changes sent by the device inside FolderSync are ignored, as in
//! Z-Push; devices use FolderCreate/FolderUpdate/FolderDelete for that.

use rustsync_eas::Command;
use rustsync_eas::codepage::folder_hierarchy as fh;
use rustsync_wbxml::Element;

use super::{Backends, Context, HandlerError, Reply};
use crate::hierarchy::{self, Folder};
use crate::imap;
use crate::loopdetect::HIERARCHY;

/// FolderSync `Status` values (MS-ASCMD 2.2.3.177.5).
mod status {
    pub const SUCCESS: &str = "1";
    pub const SERVER_ERROR: &str = "6";
    pub const INVALID_SYNC_KEY: &str = "9";
    pub const MALFORMED_REQUEST: &str = "10";
}

/// Handles a FolderSync request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(sync_key) = body
        .filter(|r| r.page == fh::PAGE && r.tag == fh::FOLDER_SYNC)
        .and_then(|r| r.child(fh::PAGE, fh::SYNC_KEY))
        .map(|k| k.text().unwrap_or_default())
    else {
        return Ok(Reply::Wbxml(status_only(status::MALFORMED_REQUEST)));
    };
    let initial = sync_key == "0";
    let wrap = |doc| {
        if initial {
            Reply::WbxmlWithProtocolHeaders(doc)
        } else {
            Reply::Wbxml(doc)
        }
    };

    if ctx.device.device_id.eq_ignore_ascii_case("validate") {
        return Ok(wrap(status_only(status::SERVER_ERROR)));
    }

    let (key, known) = if initial {
        (0, Vec::new())
    } else {
        let parsed = sync_key.parse::<u64>().ok().filter(|k| *k > 0);
        let snapshot = match parsed {
            Some(k) => backends.state.hierarchy(&ctx.device, k).await?,
            None => None,
        };
        let Some(known) = parsed.zip(snapshot) else {
            tracing::info!(user = %ctx.device.user, device_id = %ctx.device.device_id,
                %sync_key, "unknown hierarchy sync key");
            return Ok(wrap(status_only(status::INVALID_SYNC_KEY)));
        };
        known
    };

    // Ported from Z-Push 2.7.7 foldersync.php (ZP-5): Sync keeps failing on
    // a folder although the device ran FolderSync: make it start over.
    let loops = &backends.push.loops;
    if !initial && loops.hierarchy_resync_required(&ctx.device) {
        loops.record(
            &ctx.device,
            Command::FolderSync,
            vec![(HIERARCHY.into(), status::INVALID_SYNC_KEY.into())],
        );
        return Ok(wrap(status_only(status::INVALID_SYNC_KEY)));
    }
    loops.record(
        &ctx.device,
        Command::FolderSync,
        vec![(HIERARCHY.into(), status::SUCCESS.into())],
    );

    let creds = &ctx.credentials;
    let mailboxes = match imap::list_for(backends.mail, &creds.user, &creds.password).await {
        Ok(m) => m,
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "listing mailboxes: {e}");
            return Ok(wrap(status_only(status::SERVER_ERROR)));
        }
    };
    let names = mailboxes.iter().map(|m| m.name.clone()).collect();
    let ids = backends.state.folder_ids(&ctx.device.user, names).await?;
    let mut current = hierarchy::build(&mailboxes, &ids);
    current.extend(dav_folders(ctx, backends, &known).await?);
    let changes = hierarchy::diff(&known, &current);

    let new_key = if initial || changes.count() > 0 {
        let k = key + 1;
        backends
            .state
            .set_hierarchy(&ctx.device, k, &current)
            .await?;
        k
    } else {
        key
    };

    let mut list = el(fh::CHANGES).with(text(fh::COUNT, &changes.count().to_string()));
    for f in &changes.updated {
        list = list.with(folder(fh::UPDATE, f));
    }
    for id in &changes.deleted {
        list = list.with(el(fh::REMOVE).with(text(fh::SERVER_ID, id)));
    }
    for f in &changes.added {
        list = list.with(folder(fh::ADD, f));
    }
    Ok(wrap(
        el(fh::FOLDER_SYNC)
            .with(text(fh::STATUS, status::SUCCESS))
            .with(text(fh::SYNC_KEY, &new_key.to_string()))
            .with(list),
    ))
}

/// The DAV collections as folders. When the DAV server cannot be reached,
/// the DAV folders the device already has are kept, so that its contacts
/// and calendars are not deleted.
async fn dav_folders(
    ctx: &Context,
    backends: Backends<'_>,
    known: &[Folder],
) -> Result<Vec<Folder>, HandlerError> {
    let Some(dav) = backends.dav else {
        return Ok(Vec::new());
    };
    match dav.collections(ctx.dav_login()).await {
        Ok(collections) => {
            let keys = collections
                .iter()
                .map(|c| hierarchy::dav_key(c.kind, &c.href))
                .collect();
            let ids = backends.state.folder_ids(&ctx.device.user, keys).await?;
            Ok(hierarchy::build_dav(&collections, &ids))
        }
        Err(e) => {
            tracing::warn!(user = %ctx.device.user, "listing DAV collections: {e}");
            Ok(known
                .iter()
                .filter(|f| hierarchy::is_dav_key(&f.imap_name))
                .cloned()
                .collect())
        }
    }
}

fn folder(tag: u8, f: &Folder) -> Element {
    el(tag)
        .with(text(fh::SERVER_ID, &f.server_id))
        .with(text(fh::PARENT_ID, &f.parent_id))
        .with(text(fh::DISPLAY_NAME, &f.display_name))
        .with(text(fh::TYPE, &f.kind.to_string()))
}

fn status_only(code: &str) -> Element {
    el(fh::FOLDER_SYNC).with(text(fh::STATUS, code))
}

fn el(tag: u8) -> Element {
    Element::new(fh::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(fh::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::folder_hierarchy as fh;
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::imap::{Mailbox, SpecialUse};
    use crate::state::StateStore;

    fn mb(name: &str, special: Option<SpecialUse>) -> Mailbox {
        Mailbox {
            name: name.into(),
            delimiter: Some('.'),
            special,
            selectable: true,
        }
    }

    fn fake(list: Vec<Mailbox>) -> FakeMail {
        let mail = FakeMail::default();
        mail.server().mailboxes = list;
        mail
    }

    fn request(key: &str) -> Element {
        Element::new(fh::PAGE, fh::FOLDER_SYNC).with(Element::new(fh::PAGE, fh::SYNC_KEY).with(key))
    }

    struct Outcome {
        status: String,
        key: Option<String>,
        headers: bool,
        doc: Element,
    }

    async fn run(state: &StateStore, mail: &FakeMail, body: Option<Element>) -> Outcome {
        let backends = Backends {
            state,
            mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &crate::push::Push::new(crate::config::PushConfig::default()),
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        let reply = handle(&test_context(Command::FolderSync), backends, body.as_ref())
            .await
            .unwrap();
        let (doc, headers) = match reply {
            Reply::Wbxml(d) => (d, false),
            Reply::WbxmlWithProtocolHeaders(d) => (d, true),
            Reply::NotImplemented | Reply::Empty => panic!("unexpected reply"),
        };
        // Must encode, and must survive a round trip.
        let bytes = rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), doc);
        let field = |t| doc.child(fh::PAGE, t).and_then(Element::text);
        Outcome {
            status: field(fh::STATUS).unwrap(),
            key: field(fh::SYNC_KEY),
            headers,
            doc,
        }
    }

    fn changes(doc: &Element) -> Vec<(u8, String)> {
        let list = doc.child(fh::PAGE, fh::CHANGES).unwrap();
        assert_eq!(
            list.elements().next().map(|e| e.tag),
            Some(fh::COUNT),
            "Count comes first"
        );
        let count: usize = list
            .child(fh::PAGE, fh::COUNT)
            .unwrap()
            .text()
            .unwrap()
            .parse()
            .unwrap();
        let items: Vec<_> = list
            .elements()
            .skip(1)
            .map(|e| {
                let name = e
                    .child(fh::PAGE, fh::DISPLAY_NAME)
                    .or_else(|| e.child(fh::PAGE, fh::SERVER_ID))
                    .and_then(Element::text)
                    .unwrap();
                (e.tag, name)
            })
            .collect();
        assert_eq!(items.len(), count);
        items
    }

    #[tokio::test]
    async fn initial_sync_then_incremental() {
        let state = StateStore::in_memory().unwrap();
        let mail = fake(vec![
            mb("INBOX", None),
            mb("Sent", Some(SpecialUse::Sent)),
            mb("Work", None),
            mb("Work.Clients", None),
        ]);

        let r = run(&state, &mail, Some(request("0"))).await;
        assert_eq!(
            (r.status.as_str(), r.key.as_deref(), r.headers),
            ("1", Some("1"), true)
        );
        let added = changes(&r.doc);
        assert_eq!(added.len(), 4);
        assert!(added.iter().all(|(t, _)| *t == fh::ADD));
        let inbox = r
            .doc
            .child(fh::PAGE, fh::CHANGES)
            .unwrap()
            .elements()
            .nth(1)
            .unwrap();
        assert_eq!(
            inbox.child(fh::PAGE, fh::TYPE).unwrap().text().as_deref(),
            Some("2")
        );
        assert_eq!(
            inbox
                .child(fh::PAGE, fh::PARENT_ID)
                .unwrap()
                .text()
                .as_deref(),
            Some("0")
        );

        // Nothing changed: same key, empty Changes with Count 0.
        let r = run(&state, &mail, Some(request("1"))).await;
        assert_eq!(
            (r.status.as_str(), r.key.as_deref(), r.headers),
            ("1", Some("1"), false)
        );
        assert_eq!(changes(&r.doc), []);

        // A folder was deleted and one created.
        mail.server().mailboxes = vec![
            mb("INBOX", None),
            mb("Sent", Some(SpecialUse::Sent)),
            mb("Work", None),
            mb("Receipts", None),
        ];
        let r = run(&state, &mail, Some(request("1"))).await;
        assert_eq!(r.key.as_deref(), Some("2"));
        let ch = changes(&r.doc);
        assert_eq!(ch.len(), 2);
        assert_eq!(ch[0].0, fh::REMOVE);
        assert_eq!(ch[1], (fh::ADD, "Receipts".to_owned()));

        // The device lost that reply and repeats key 1: same answer.
        let again = run(&state, &mail, Some(request("1"))).await;
        assert_eq!(again.doc, r.doc);

        // Key 2 is now current and clean.
        let r = run(&state, &mail, Some(request("2"))).await;
        assert_eq!(r.key.as_deref(), Some("2"));
        assert_eq!(changes(&r.doc), []);
    }

    #[tokio::test]
    async fn unknown_key_and_malformed_request() {
        let state = StateStore::in_memory().unwrap();
        let mail = fake(vec![mb("INBOX", None)]);
        for key in ["7", "abc", ""] {
            let r = run(&state, &mail, Some(request(key))).await;
            assert_eq!((r.status.as_str(), r.key), ("9", None), "key {key:?}");
        }
        let r = run(&state, &mail, None).await;
        assert_eq!(r.status, "10");
        let r = run(&state, &mail, Some(Element::new(fh::PAGE, fh::FOLDER_SYNC))).await;
        assert_eq!(r.status, "10");
    }

    #[tokio::test]
    async fn dav_collections_become_folders_and_survive_outages() {
        let state = StateStore::in_memory().unwrap();
        let mail = fake(vec![mb("INBOX", None)]);
        let dav = crate::dav::fake::FakeDav::with_addressbook();
        let run = |key: &'static str| {
            let (state, mail, dav) = (&state, &mail, &dav);
            async move {
                let backends = Backends {
                    state,
                    mail,
                    smtp: &crate::smtp::fake::NoSubmission,
                    push: &crate::push::Push::new(crate::config::PushConfig::default()),
                    dav: Some(dav),
                    gal: &crate::gal::Cache::default(),
                    sieve: None,
                };
                match handle(
                    &test_context(Command::FolderSync),
                    backends,
                    Some(&request(key)),
                )
                .await
                .unwrap()
                {
                    Reply::Wbxml(d) | Reply::WbxmlWithProtocolHeaders(d) => d,
                    Reply::NotImplemented | Reply::Empty => panic!(),
                }
            }
        };
        let doc = run("0").await;
        let ch = doc.child(fh::PAGE, fh::CHANGES).unwrap();
        let contacts = ch
            .elements()
            .find(|e| {
                e.child(fh::PAGE, fh::DISPLAY_NAME)
                    .and_then(Element::text)
                    .as_deref()
                    == Some("Contacts")
            })
            .unwrap();
        assert_eq!(
            contacts
                .child(fh::PAGE, fh::TYPE)
                .unwrap()
                .text()
                .as_deref(),
            Some("9")
        );

        // Radicale is down: nothing is removed.
        dav.server().down = true;
        let doc = run("1").await;
        assert_eq!(
            doc.child(fh::PAGE, fh::SYNC_KEY).unwrap().text().as_deref(),
            Some("1")
        );
        assert_eq!(changes(&doc), []);
    }

    #[tokio::test]
    async fn imap_failure_is_server_error() {
        let state = StateStore::in_memory().unwrap();
        let mail = fake(Vec::new());
        mail.server().down = true;
        let r = run(&state, &mail, Some(request("0"))).await;
        assert_eq!((r.status.as_str(), r.headers), ("6", true));
    }
}
