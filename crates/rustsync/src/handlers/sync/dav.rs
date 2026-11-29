//! Sync for DAV collections: address books (and, later, calendars).
//!
//! Ported from Z-Push 2.7.7 `backend/carddav/carddav.php` and the
//! differential sync of `lib/core/` (ExportChangesDiff): the state behind a
//! sync key is the device's view, each item's href and ETag under a
//! numeric server id. Changes are the difference to the collection's
//! listing: Delete (gone), Change (new ETag), Add (new href). A collection
//! whose `getctag` is the one of the last complete sync is not listed at
//! all.
//!
//! Device commands write through to the DAV server: Add creates a new
//! object (`If-None-Match: *`), Change merges into the stored object
//! (`If-Match` its current ETag; a race is Status 7), Delete removes it.
//! A repeated request (the device lost the reply) does not create an Add
//! twice: the ClientIds of the request that made the newer key are
//! remembered with it.

use std::collections::{BTreeMap, BTreeSet};

use rustsync_eas::codepage::air_sync as s;
use rustsync_wbxml::Element;
use serde::{Deserialize, Serialize};

use super::{CollectionRequest, DeviceCommand, Run, SyncOptions, el, el_with, status, text};
use crate::contact;
use crate::dav::{Collection, DavError, Kind, Object, Resource, new_name};
use crate::handlers::HandlerError;
use crate::mail::BodyPreference;
use crate::vobject;

/// One item on the device.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DavItem {
    /// The object's path.
    #[serde(rename = "h")]
    pub href: String,
    /// The ETag the device's copy has.
    #[serde(rename = "e")]
    pub etag: String,
}

/// What the device holds for one DAV collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DavState {
    /// Items by server id.
    #[serde(rename = "d")]
    pub items: BTreeMap<u32, DavItem>,
    /// Next server id.
    #[serde(rename = "n")]
    pub next: u32,
    /// Current options.
    #[serde(rename = "o")]
    pub options: SyncOptions,
    /// The collection's ctag when the device was last brought fully up to
    /// date.
    #[serde(rename = "c", default, skip_serializing_if = "Option::is_none")]
    pub ctag: Option<String>,
    /// Items known but not sent: objects that cannot be converted, or that
    /// loop detection skipped.
    #[serde(rename = "b", default, skip_serializing_if = "BTreeSet::is_empty")]
    pub broken: BTreeSet<u32>,
    /// ClientId to server id for the Adds of the request that made this key.
    #[serde(rename = "a", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub added: BTreeMap<String, u32>,
}

impl DavState {
    fn allocate(&mut self) -> u32 {
        self.next = self.next.max(1);
        let id = self.next;
        self.next += 1;
        id
    }
}

/// Server changes the device has not seen yet.
#[derive(Debug, Default)]
pub struct DavPending {
    /// Server ids to delete.
    pub deletes: Vec<u32>,
    /// Server ids whose object changed, with the listing entry.
    pub changes: Vec<(u32, Resource)>,
    /// New objects.
    pub adds: Vec<Resource>,
}

impl DavPending {
    /// Number of changes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.deletes.len() + self.changes.len() + self.adds.len()
    }

    /// Whether there are no changes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Compares the device's view with a collection listing.
#[must_use]
pub fn dav_pending(st: &DavState, listing: &[Resource]) -> DavPending {
    let by_href: BTreeMap<&str, &Resource> = listing.iter().map(|r| (r.href.as_str(), r)).collect();
    let known: BTreeSet<&str> = st.items.values().map(|i| i.href.as_str()).collect();
    let mut p = DavPending::default();
    for (id, item) in &st.items {
        match by_href.get(item.href.as_str()) {
            None => p.deletes.push(*id),
            Some(r) if r.etag != item.etag => p.changes.push((*id, (*r).clone())),
            Some(_) => {}
        }
    }
    p.adds = listing
        .iter()
        .filter(|r| !known.contains(r.href.as_str()))
        .cloned()
        .collect();
    p
}

/// An object as `ApplicationData`; `None` if it cannot be read.
fn to_device(kind: Kind, data: &str, prefs: &[BodyPreference]) -> Option<Element> {
    match kind {
        Kind::Contacts => {
            let card = vobject::parse(data).ok()?;
            Some(contact::application_data(
                &contact::from_vcard(&card).contact,
                prefs,
            ))
        }
        Kind::Calendar | Kind::Tasks => None,
    }
}

/// The device's `ApplicationData` as object text, merged into `old`.
fn from_device(kind: Kind, data: &Element, old: Option<&str>, uid: &str) -> Option<String> {
    match kind {
        Kind::Contacts => {
            let old = old.and_then(|o| vobject::parse(o).ok());
            let ct = contact::from_application_data(data);
            Some(contact::to_vcard(&ct, old.as_ref(), uid).to_text())
        }
        Kind::Calendar | Kind::Tasks => None,
    }
}

/// The UID for a new object: its file name without the extension.
fn uid_of(href: &str) -> &str {
    let name = href.rsplit('/').next().unwrap_or(href);
    name.rsplit_once('.').map_or(name, |(n, _)| n)
}

enum DavSynced {
    Done {
        responses: Vec<Element>,
        commands: Vec<Element>,
        more: bool,
        applied: bool,
    },
    /// The collection no longer exists.
    Gone,
}

impl Run<'_> {
    /// Syncs one DAV collection (the counterpart of `Run::collection`).
    pub(super) async fn dav_collection(
        &mut self,
        req: &CollectionRequest,
        coll: &Collection,
    ) -> Result<Element, HandlerError> {
        let reply = |key: &str, code: &str| {
            el(s::COLLECTION)
                .with(text(s::SYNC_KEY, key))
                .with(text(s::COLLECTION_ID, &req.collection_id))
                .with(text(s::STATUS, code))
        };
        let device = &self.ctx.device;
        let state = self.backends.state;
        if req.sync_key == "0" {
            self.backends.push.loops.restart(device, &req.collection_id);
            let fresh = DavState {
                options: req.options.clone().unwrap_or_default(),
                next: 1,
                ..DavState::default()
            };
            state
                .set_collection(device, &req.collection_id, 1, &fresh)
                .await?;
            return Ok(reply("1", status::SUCCESS));
        }
        let loaded = match req.sync_key.parse::<u64>().ok().filter(|k| *k > 0) {
            Some(k) => state
                .collection::<DavState>(device, &req.collection_id, k)
                .await?
                .map(|st| (k, st)),
            None => None,
        };
        let Some((key, before)) = loaded else {
            tracing::info!(user = %device.user, collection = %req.collection_id,
                sync_key = %req.sync_key, "unknown sync key");
            return Ok(reply(&req.sync_key, status::INVALID_SYNC_KEY));
        };
        let mut st = before.clone();
        st.added.clear();
        if let Some(o) = &req.options {
            st.options = o.clone();
        }
        match self.dav_sync(req, key, coll, &mut st).await {
            Ok(DavSynced::Done {
                responses,
                commands,
                more,
                applied,
            }) => {
                let new_key = if applied || !commands.is_empty() {
                    key + 1
                } else {
                    key
                };
                if new_key != key || st != before {
                    state
                        .set_collection(device, &req.collection_id, new_key, &st)
                        .await?;
                }
                let mut c = reply(&new_key.to_string(), status::SUCCESS);
                if !responses.is_empty() {
                    c = c.with(el_with(s::RESPONSES, responses));
                }
                if more {
                    c = c.with(el(s::MORE_AVAILABLE));
                }
                if !commands.is_empty() {
                    c = c.with(el_with(s::COMMANDS, commands));
                }
                Ok(c)
            }
            Ok(DavSynced::Gone) => Ok(reply(&req.sync_key, status::FOLDER_HIERARCHY_CHANGED)),
            Err(Failure::State(e)) => Err(e.into()),
            Err(Failure::Dav(e)) => {
                tracing::error!(user = %device.user, href = %coll.href, "DAV sync failed: {e}");
                Ok(reply(&req.sync_key, status::SERVER_ERROR))
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn dav_sync(
        &mut self,
        req: &CollectionRequest,
        key: u64,
        coll: &Collection,
        st: &mut DavState,
    ) -> Result<DavSynced, Failure> {
        let Some(dav) = self.backends.dav else {
            return Ok(DavSynced::Gone);
        };
        let login = self.ctx.dav_login();
        let prefs = st.options.body_prefs.clone();

        // Adds the newer key already has (a repeated request).
        let repeated: BTreeMap<String, u32> = if req
            .commands
            .iter()
            .any(|c| matches!(c, DeviceCommand::Add { .. }))
        {
            self.backends
                .state
                .collection::<DavState>(&self.ctx.device, &req.collection_id, key + 1)
                .await?
                .map(|n| n.added)
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };

        let mut responses = Vec::new();
        let mut applied = false;
        for cmd in &req.commands {
            match cmd {
                DeviceCommand::Add { client_id, data } => {
                    applied = true;
                    let (code, id) = if let Some(id) = repeated.get(client_id) {
                        // Already created; the newer state has the item.
                        if let Some(n) = self
                            .backends
                            .state
                            .collection::<DavState>(&self.ctx.device, &req.collection_id, key + 1)
                            .await?
                            .and_then(|n| n.items.get(id).cloned())
                        {
                            st.items.insert(*id, n);
                            st.next = st.next.max(id + 1);
                        }
                        (status::SUCCESS, Some(*id))
                    } else {
                        match data {
                            Some(d) => Self::dav_add(dav, login, coll, d, st).await?,
                            None => (status::PROTOCOL_ERROR, None),
                        }
                    };
                    if let Some(id) = id {
                        st.added.insert(client_id.clone(), id);
                    }
                    let mut r = el(s::ADD).with(text(s::CLIENT_ID, client_id));
                    if let Some(id) = id {
                        r = r.with(text(s::SERVER_ID, &id.to_string()));
                    }
                    responses.push(r.with(text(s::STATUS, code)));
                }
                DeviceCommand::Change {
                    server_id, data, ..
                } => {
                    applied = true;
                    let code = match (known(st, server_id), data) {
                        (None, _) => status::OBJECT_NOT_FOUND,
                        (Some(_), None) => status::PROTOCOL_ERROR,
                        (Some(id), Some(d)) => {
                            Self::dav_change(dav, login, coll, id, d, st).await?
                        }
                    };
                    if code != status::SUCCESS {
                        responses.push(
                            el(s::CHANGE)
                                .with(text(s::SERVER_ID, server_id))
                                .with(text(s::STATUS, code)),
                        );
                    }
                }
                DeviceCommand::Delete { server_id } => {
                    applied = true;
                    let Some(id) = known(st, server_id) else {
                        responses.push(
                            el(s::DELETE)
                                .with(text(s::SERVER_ID, server_id))
                                .with(text(s::STATUS, status::OBJECT_NOT_FOUND)),
                        );
                        continue;
                    };
                    if let Some(item) = st.items.get(&id) {
                        dav.delete(login, &item.href, None).await?;
                    }
                    st.items.remove(&id);
                    st.broken.remove(&id);
                }
                DeviceCommand::Fetch { server_id } => {
                    let found = match known(st, server_id).and_then(|id| st.items.get(&id)) {
                        Some(item) => dav
                            .fetch(login, coll, std::slice::from_ref(&item.href))
                            .await?
                            .pop()
                            .and_then(|o| to_device(coll.kind, &o.data, &prefs)),
                        None => None,
                    };
                    let mut r = el(s::FETCH).with(text(s::SERVER_ID, server_id));
                    r = match found {
                        Some(data) => r.with(text(s::STATUS, status::SUCCESS)).with(data),
                        None => r.with(text(s::STATUS, status::OBJECT_NOT_FOUND)),
                    };
                    responses.push(r);
                }
            }
        }

        let get_changes = req.get_changes.unwrap_or(req.commands.is_empty());
        let mut commands = Vec::new();
        let mut more = false;
        if get_changes {
            let ctag = match dav.ctag(login, &coll.href).await {
                Ok(c) => c,
                Err(DavError::NotFound) => return Ok(DavSynced::Gone),
                Err(e) => return Err(e.into()),
            };
            if ctag.is_none() || st.ctag != ctag {
                let listing = dav.list(login, &coll.href, None).await?;
                let pending = dav_pending(st, &listing);
                st.ctag = None;
                let total = pending.len();
                let window = self.window(req, key, total);
                more = total > window;
                let mut left = window;

                for id in pending.deletes.into_iter().take(left) {
                    st.items.remove(&id);
                    left -= 1;
                    if !st.broken.remove(&id) {
                        commands.push(el(s::DELETE).with(text(s::SERVER_ID, &id.to_string())));
                    }
                }
                let changes: Vec<(u32, Resource)> =
                    pending.changes.into_iter().take(left).collect();
                left -= changes.len();
                let mut adds: Vec<(u32, Resource)> = Vec::new();
                for r in pending.adds.into_iter().take(left) {
                    adds.push((st.allocate(), r));
                }
                left -= adds.len();
                let wanted: Vec<String> = changes
                    .iter()
                    .chain(&adds)
                    .map(|(_, r)| r.href.clone())
                    .collect();
                let objects: BTreeMap<String, Object> = if wanted.is_empty() {
                    BTreeMap::new()
                } else {
                    dav.fetch(login, coll, &wanted)
                        .await?
                        .into_iter()
                        .map(|o| (o.href.clone(), o))
                        .collect()
                };
                let loops = &self.backends.push.loops;
                let (device, cid) = (&self.ctx.device, req.collection_id.as_str());
                for (tag, (id, r)) in changes
                    .into_iter()
                    .map(|c| (s::CHANGE, c))
                    .chain(adds.into_iter().map(|a| (s::ADD, a)))
                {
                    let Some(obj) = objects.get(&r.href) else {
                        // Gone since the listing: a later sync sees that.
                        continue;
                    };
                    st.items.insert(
                        id,
                        DavItem {
                            href: obj.href.clone(),
                            etag: obj.etag.clone(),
                        },
                    );
                    let data = if loops.skip_item(device, cid, id) {
                        None
                    } else {
                        to_device(coll.kind, &obj.data, &prefs)
                    };
                    let Some(data) = data else {
                        tracing::warn!(href = %obj.href, "object not sent to the device");
                        st.broken.insert(id);
                        continue;
                    };
                    if tag == s::CHANGE && st.broken.remove(&id) {
                        // The device never got it: now it is new to it.
                        commands.push(
                            el(s::ADD)
                                .with(text(s::SERVER_ID, &id.to_string()))
                                .with(data),
                        );
                        continue;
                    }
                    commands.push(el(tag).with(text(s::SERVER_ID, &id.to_string())).with(data));
                }
                self.budget = self.budget.saturating_sub(window - left);
                if !more {
                    st.ctag = ctag;
                }
            }
        }
        Ok(DavSynced::Done {
            responses,
            commands,
            more,
            applied,
        })
    }

    async fn dav_add(
        dav: &dyn crate::dav::DavStore,
        login: crate::dav::Login<'_>,
        coll: &Collection,
        data: &Element,
        st: &mut DavState,
    ) -> Result<(&'static str, Option<u32>), Failure> {
        let href = format!("{}{}", coll.href, new_name(coll.kind));
        let Some(body) = from_device(coll.kind, data, None, uid_of(&href)) else {
            return Ok((status::CONVERSION_ERROR, None));
        };
        let etag = match dav.put(login, &href, coll.kind, &body, None).await? {
            Some(e) => e,
            None => current_etag(dav, login, coll, &href).await?,
        };
        let id = st.allocate();
        st.items.insert(id, DavItem { href, etag });
        Ok((status::SUCCESS, Some(id)))
    }

    async fn dav_change(
        dav: &dyn crate::dav::DavStore,
        login: crate::dav::Login<'_>,
        coll: &Collection,
        id: u32,
        data: &Element,
        st: &mut DavState,
    ) -> Result<&'static str, Failure> {
        let Some(item) = st.items.get(&id).cloned() else {
            return Ok(status::OBJECT_NOT_FOUND);
        };
        let Some(old) = dav
            .fetch(login, coll, std::slice::from_ref(&item.href))
            .await?
            .pop()
        else {
            return Ok(status::OBJECT_NOT_FOUND);
        };
        let Some(body) = from_device(coll.kind, data, Some(&old.data), uid_of(&item.href)) else {
            return Ok(status::CONVERSION_ERROR);
        };
        let etag = match dav
            .put(login, &item.href, coll.kind, &body, Some(&old.etag))
            .await
        {
            Ok(Some(e)) => e,
            Ok(None) => current_etag(dav, login, coll, &item.href).await?,
            Err(DavError::Conflict) => return Ok(status::CONFLICT),
            Err(DavError::NotFound) => return Ok(status::OBJECT_NOT_FOUND),
            Err(e) => return Err(e.into()),
        };
        st.items.insert(
            id,
            DavItem {
                href: item.href,
                etag,
            },
        );
        st.broken.remove(&id);
        Ok(status::SUCCESS)
    }
}

/// The ETag of an object, for servers that answer a PUT without one.
async fn current_etag(
    dav: &dyn crate::dav::DavStore,
    login: crate::dav::Login<'_>,
    coll: &Collection,
    href: &str,
) -> Result<String, DavError> {
    Ok(dav
        .fetch(login, coll, &[href.to_owned()])
        .await?
        .pop()
        .map(|o| o.etag)
        .unwrap_or_default())
}

fn known(st: &DavState, server_id: &str) -> Option<u32> {
    server_id
        .parse::<u32>()
        .ok()
        .filter(|id| st.items.contains_key(id))
}

enum Failure {
    Dav(DavError),
    State(crate::state::StateError),
}

impl From<DavError> for Failure {
    fn from(e: DavError) -> Self {
        Self::Dav(e)
    }
}

impl From<crate::state::StateError> for Failure {
    fn from(e: crate::state::StateError) -> Self {
        Self::State(e)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{air_sync as s, contacts as c};
    use rustsync_wbxml::Element;

    use crate::dav::Kind;
    use crate::dav::fake::FakeDav;
    use crate::handlers::sync::handle;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::hierarchy::dav_key;
    use crate::imap::fake::FakeMail;
    use crate::state::StateStore;

    struct Env {
        state: StateStore,
        mail: FakeMail,
        dav: FakeDav,
        push: crate::push::Push,
        id: String,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let key = dav_key(Kind::Contacts, "/u/contacts/");
        let ids = state
            .folder_ids("nuno@example.org", vec![key.clone()])
            .await
            .unwrap();
        Env {
            state,
            mail: FakeMail::with_mailboxes(&[("INBOX", None)]),
            dav: FakeDav::with_addressbook(),
            push: crate::push::Push::new(crate::config::PushConfig::default()),
            id: ids[&key].to_string(),
        }
    }

    fn card(uid: &str, name: &str) -> String {
        format!(
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:{uid}\r\nFN:{name}\r\nN:{name};;;;\r\nX-OTHER-CLIENT:keep\r\nEND:VCARD\r\n"
        )
    }

    fn t(tag: u8, v: &str) -> Element {
        Element::new(s::PAGE, tag).with(v)
    }

    fn request(env: &Env, key: &str, commands: Vec<Element>) -> Element {
        let mut coll = Element::new(s::PAGE, s::COLLECTION)
            .with(t(s::SYNC_KEY, key))
            .with(t(s::COLLECTION_ID, &env.id));
        if !commands.is_empty() {
            let mut cmds = Element::new(s::PAGE, s::COMMANDS);
            for c in commands {
                cmds = cmds.with(c);
            }
            coll = coll.with(cmds);
        }
        Element::new(s::PAGE, s::SYNC).with(Element::new(s::PAGE, s::COLLECTIONS).with(coll))
    }

    async fn sync(env: &Env, body: Element) -> Element {
        let backends = Backends {
            state: &env.state,
            mail: &env.mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &env.push,
            dav: Some(&env.dav),
        };
        let Reply::Wbxml(doc) = handle(&test_context(Command::Sync), backends, Some(&body))
            .await
            .unwrap()
        else {
            panic!("unexpected reply");
        };
        let bytes = rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), doc);
        doc.child(s::PAGE, s::COLLECTIONS)
            .and_then(|c| c.child(s::PAGE, s::COLLECTION))
            .unwrap()
            .clone()
    }

    fn get(c: &Element, tag: u8) -> String {
        c.child(s::PAGE, tag).and_then(Element::text).unwrap()
    }

    /// (tag, server id, FileAs) of each command.
    fn commands(c: &Element) -> Vec<(u8, String, Option<String>)> {
        c.child(s::PAGE, s::COMMANDS).map_or_else(Vec::new, |l| {
            l.elements()
                .map(|e| {
                    let name = e
                        .child(s::PAGE, s::DATA)
                        .and_then(|d| d.child(c::PAGE, c::FILE_AS))
                        .and_then(Element::text);
                    (e.tag, get(e, s::SERVER_ID), name)
                })
                .collect()
        })
    }

    fn contact(name: &str) -> Element {
        Element::new(s::PAGE, s::DATA)
            .with(Element::new(c::PAGE, c::FILE_AS).with(name))
            .with(Element::new(c::PAGE, c::LAST_NAME).with(name))
    }

    #[tokio::test]
    async fn server_changes_reach_the_device() {
        let env = env().await;
        env.dav
            .server()
            .store("/u/contacts/a.vcf", &card("a", "Alice"));
        env.dav
            .server()
            .store("/u/contacts/b.vcf", &card("b", "Bob"));

        let r = sync(&env, request(&env, "0", vec![])).await;
        assert_eq!(
            (get(&r, s::STATUS).as_str(), get(&r, s::SYNC_KEY).as_str()),
            ("1", "1")
        );
        let r = sync(&env, request(&env, "1", vec![])).await;
        assert_eq!(get(&r, s::SYNC_KEY), "2");
        assert_eq!(
            commands(&r),
            [
                (s::ADD, "1".into(), Some("Alice".into())),
                (s::ADD, "2".into(), Some("Bob".into()))
            ]
        );

        // Nothing changed: the ctag answers, no listing.
        env.dav.server().log.clear();
        let r = sync(&env, request(&env, "2", vec![])).await;
        assert_eq!(
            (get(&r, s::SYNC_KEY).as_str(), commands(&r).len()),
            ("2", 0)
        );
        assert_eq!(env.dav.server().log, ["CTAG /u/contacts/"]);

        // Changed, deleted and added on the server.
        env.dav
            .server()
            .store("/u/contacts/a.vcf", &card("a", "Alice B."));
        env.dav.server().objects.remove("/u/contacts/b.vcf");
        env.dav
            .server()
            .store("/u/contacts/c.vcf", &card("c", "Carol"));
        let r = sync(&env, request(&env, "2", vec![])).await;
        assert_eq!(get(&r, s::SYNC_KEY), "3");
        assert_eq!(
            commands(&r),
            [
                (s::DELETE, "2".into(), None),
                (s::CHANGE, "1".into(), Some("Alice B.".into())),
                (s::ADD, "3".into(), Some("Carol".into()))
            ]
        );
    }

    #[tokio::test]
    async fn device_changes_reach_the_server() {
        let env = env().await;
        env.dav
            .server()
            .store("/u/contacts/a.vcf", &card("a", "Alice"));
        sync(&env, request(&env, "0", vec![])).await;
        sync(&env, request(&env, "1", vec![])).await;

        // Add from the device.
        let add = Element::new(s::PAGE, s::ADD)
            .with(t(s::CLIENT_ID, "c-1"))
            .with(contact("Dan"));
        let r = sync(&env, request(&env, "2", vec![add.clone()])).await;
        assert_eq!(get(&r, s::SYNC_KEY), "3");
        let resp = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::ADD)
            .unwrap();
        assert_eq!(
            (
                get(resp, s::CLIENT_ID).as_str(),
                get(resp, s::STATUS).as_str()
            ),
            ("c-1", "1")
        );
        let new_id = get(resp, s::SERVER_ID);
        let created: Vec<(String, String)> = env
            .dav
            .server()
            .objects
            .iter()
            .filter(|(k, _)| k.as_str() != "/u/contacts/a.vcf")
            .map(|(k, (_, d))| (k.clone(), d.clone()))
            .collect();
        assert_eq!(created.len(), 1);
        assert!(created[0].1.contains("FN:Dan\r\n"));
        let uid = created[0]
            .0
            .trim_start_matches("/u/contacts/")
            .trim_end_matches(".vcf");
        assert!(created[0].1.contains(&format!("UID:{uid}\r\n")));

        // The device lost the reply and repeats it: no second contact.
        let r = sync(&env, request(&env, "2", vec![add])).await;
        let resp = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::ADD)
            .unwrap();
        assert_eq!(get(resp, s::SERVER_ID), new_id);
        assert_eq!(env.dav.server().objects.len(), 2);

        // Its own Add does not come back.
        let r = sync(&env, request(&env, "3", vec![])).await;
        assert_eq!(commands(&r), []);

        // Change: merged into the stored card.
        let change = Element::new(s::PAGE, s::CHANGE)
            .with(t(s::SERVER_ID, "1"))
            .with(contact("Alice C."));
        let r = sync(&env, request(&env, "3", vec![change])).await;
        assert!(
            r.child(s::PAGE, s::RESPONSES).is_none(),
            "no response on success"
        );
        let stored = env.dav.server().objects["/u/contacts/a.vcf"].1.clone();
        assert!(stored.contains("FN:Alice C.\r\n") && stored.contains("UID:a\r\n"));
        assert!(stored.contains("X-OTHER-CLIENT:keep"));
        let r = sync(&env, request(&env, "4", vec![])).await;
        assert_eq!(commands(&r), [], "the device's change is not echoed");

        // Delete, and a Change of an unknown item.
        let r = sync(
            &env,
            request(
                &env,
                "4",
                vec![
                    Element::new(s::PAGE, s::DELETE).with(t(s::SERVER_ID, "1")),
                    Element::new(s::PAGE, s::CHANGE)
                        .with(t(s::SERVER_ID, "99"))
                        .with(contact("x")),
                ],
            ),
        )
        .await;
        assert!(!env.dav.server().objects.contains_key("/u/contacts/a.vcf"));
        let resp = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::CHANGE)
            .unwrap();
        assert_eq!(get(resp, s::STATUS), "8");
    }

    #[tokio::test]
    async fn broken_cards_and_outages() {
        let env = env().await;
        env.dav
            .server()
            .store("/u/contacts/bad.vcf", "BEGIN:VCARD\r\nFN:x\r\n");
        sync(&env, request(&env, "0", vec![])).await;
        let r = sync(&env, request(&env, "1", vec![])).await;
        assert_eq!(commands(&r), [], "an unreadable card is not sent");
        // Fixed on the server: now it arrives as new.
        env.dav
            .server()
            .store("/u/contacts/bad.vcf", &card("bad", "Fixed"));
        let key = get(&r, s::SYNC_KEY);
        let r = sync(&env, request(&env, &key, vec![])).await;
        assert_eq!(commands(&r), [(s::ADD, "1".into(), Some("Fixed".into()))]);

        env.dav.server().down = true;
        let key = get(&r, s::SYNC_KEY);
        let r = sync(&env, request(&env, &key, vec![])).await;
        assert_eq!(
            (get(&r, s::STATUS).as_str(), get(&r, s::SYNC_KEY)),
            ("5", key.clone())
        );
        env.dav.server().down = false;
        env.dav.server().collections.clear();
        let r = sync(&env, request(&env, &key, vec![])).await;
        assert_eq!(get(&r, s::STATUS), "12");
    }
}
