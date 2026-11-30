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
use crate::dav::{Collection, DavError, Kind, Object, Resource, TimeRange, new_name};
use crate::handlers::HandlerError;
use crate::vobject;
use crate::{contact, event, meeting, task};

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

/// The time range a calendar's FilterType asks for (MS-ASCMD 2.2.3.69.2:
/// 4 two weeks back, 5 one month, 6 three months, 7 six months).
#[must_use]
pub fn dav_range(kind: Kind, filter_type: u8) -> Option<TimeRange> {
    if kind != Kind::Calendar {
        return None;
    }
    let days: i64 = match filter_type {
        4 => 14,
        5 => 31,
        6 => 92,
        7 => 183,
        _ => return None,
    };
    let start = jiff::Timestamp::now()
        .checked_sub(jiff::SignedDuration::from_hours(days * 24))
        .ok()?;
    Some(TimeRange {
        start: crate::tz::compact(start),
    })
}

/// An object as `ApplicationData`; `None` if it cannot be read.
fn to_device(kind: Kind, data: &str, o: &event::Options<'_>) -> Option<Element> {
    let obj = vobject::parse(data).ok()?;
    match kind {
        Kind::Contacts => Some(contact::application_data(
            &contact::from_vcard(&obj).contact,
            o.prefs,
        )),
        Kind::Calendar => event::application_data(&obj, o),
        Kind::Tasks => task::application_data(&obj, o),
    }
}

/// What the device sent, written into the stored object `old`.
struct Written {
    body: String,
    /// The calendar item's UID.
    uid: Option<String>,
}

/// The device's `ApplicationData` as object text, merged into `old`;
/// `instance` is the occurrence a 16.x Change is for.
fn from_device(
    kind: Kind,
    data: &Element,
    old: Option<&str>,
    uid: &str,
    instance: Option<jiff::Timestamp>,
    o: &event::Options<'_>,
) -> Option<Written> {
    let old = match old {
        Some(text) => Some(vobject::parse(text).ok()?),
        None => None,
    };
    match kind {
        Kind::Contacts => {
            let ct = contact::from_application_data(data);
            Some(Written {
                body: contact::to_vcard(&ct, old.as_ref(), uid).to_text(),
                uid: None,
            })
        }
        Kind::Calendar => {
            let p = event::from_application_data(data);
            let cal = event::to_vcalendar(&p, old.as_ref(), uid, instance, o)?;
            Some(Written {
                uid: event::uid(&cal),
                body: cal.to_text(),
            })
        }
        Kind::Tasks => {
            let p = task::from_application_data(data);
            Some(Written {
                body: task::to_vcalendar(&p, old.as_ref(), uid, o).to_text(),
                uid: None,
            })
        }
    }
}

/// A file name for a new calendar item from the device's ClientUid or
/// UID, so that the same item sent twice is the same object.
fn name_from_uid(kind: Kind, data: &Element) -> Option<String> {
    use rustsync_eas::codepage::calendar as cal;
    if kind != Kind::Calendar {
        return None;
    }
    let uid = data
        .child(cal::PAGE, cal::CLIENT_UID)
        .or_else(|| data.child(cal::PAGE, cal::UID))
        .and_then(Element::text)?;
    let uid = uid.trim();
    let safe = !uid.is_empty()
        && uid.len() <= 200
        && uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'))
        && !uid.starts_with('.');
    safe.then(|| format!("{uid}.{}", kind.extension()))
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
        let zone = dav.zone();
        let o = event::Options {
            v16: self.ctx.version >= rustsync_eas::ProtocolVersion::V16_0,
            user: &self.ctx.credentials.user,
            zone: &zone,
            prefs: &prefs,
        };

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
        // 16.x: invitations the user's changes call for (MS-ASCAL 3.1.4.4).
        let mut outgoing = Vec::new();
        for cmd in &req.commands {
            match cmd {
                DeviceCommand::Add { client_id, data } => {
                    applied = true;
                    let (code, id, uid) = if let Some(id) = repeated.get(client_id) {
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
                        (status::SUCCESS, Some(*id), None)
                    } else {
                        match data {
                            Some(d) => {
                                Self::dav_add(dav, login, coll, d, st, &o, &mut outgoing).await?
                            }
                            None => (status::PROTOCOL_ERROR, None, None),
                        }
                    };
                    if let Some(id) = id {
                        st.added.insert(client_id.clone(), id);
                    }
                    let mut r = el(s::ADD).with(text(s::CLIENT_ID, client_id));
                    if let Some(id) = id {
                        r = r.with(text(s::SERVER_ID, &id.to_string()));
                    }
                    r = r.with(text(s::STATUS, code));
                    // 16.x: the server makes the UID and returns it
                    // (MS-ASCAL 2.2.2.46).
                    if let Some(uid) = uid.filter(|_| o.v16) {
                        use rustsync_eas::codepage::calendar as cal;
                        r = r.with(
                            el(s::DATA).with(Element::new(cal::PAGE, cal::UID).with(uid.as_str())),
                        );
                    }
                    responses.push(r);
                }
                DeviceCommand::Change {
                    server_id,
                    data,
                    instance_id,
                    ..
                } => {
                    applied = true;
                    let instance = instance_id.as_deref().map(crate::tz::parse_device);
                    let code = match (known(st, server_id), data, instance) {
                        (None, _, _) => status::OBJECT_NOT_FOUND,
                        (Some(_), None, _) | (Some(_), _, Some(None)) => status::PROTOCOL_ERROR,
                        (Some(id), Some(d), instance) => {
                            let edit = Edit::Change(d, instance.flatten());
                            Self::dav_change(dav, login, coll, id, edit, st, &o, &mut outgoing)
                                .await?
                        }
                    };
                    if code != status::SUCCESS {
                        let mut r = el(s::CHANGE).with(text(s::SERVER_ID, server_id));
                        if let Some(i) = instance_id {
                            r = r.with(instance_el(i));
                        }
                        responses.push(r.with(text(s::STATUS, code)));
                    }
                }
                DeviceCommand::Delete {
                    server_id,
                    instance_id,
                } => {
                    applied = true;
                    let failed = |code: &str| {
                        let mut r = el(s::DELETE).with(text(s::SERVER_ID, server_id));
                        if let Some(i) = instance_id {
                            r = r.with(instance_el(i));
                        }
                        r.with(text(s::STATUS, code))
                    };
                    let Some(id) = known(st, server_id) else {
                        responses.push(failed(status::OBJECT_NOT_FOUND));
                        continue;
                    };
                    if let Some(i) = instance_id {
                        // One occurrence (16.x): an EXDATE.
                        let code = match crate::tz::parse_device(i) {
                            Some(at) if coll.kind == Kind::Calendar => {
                                Self::dav_change(
                                    dav,
                                    login,
                                    coll,
                                    id,
                                    Edit::DeleteInstance(at),
                                    st,
                                    &o,
                                    &mut outgoing,
                                )
                                .await?
                            }
                            _ => status::PROTOCOL_ERROR,
                        };
                        if code != status::SUCCESS {
                            responses.push(failed(code));
                        }
                        continue;
                    }
                    if let Some(item) = st.items.get(&id) {
                        if invites(coll, &o) {
                            let old = dav
                                .fetch(login, coll, std::slice::from_ref(&item.href))
                                .await?
                                .pop()
                                .and_then(|obj| vobject::parse(&obj.data).ok());
                            outgoing.extend(meeting::organizer_messages(
                                old.as_ref(),
                                None,
                                o.user,
                            ));
                        }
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
                            .and_then(|obj| to_device(coll.kind, &obj.data, &o)),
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

        self.send_invitations(outgoing).await;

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
                let range = dav_range(coll.kind, st.options.filter_type);
                let listing = dav.list(login, coll, range.as_ref()).await?;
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
                        to_device(coll.kind, &obj.data, &o)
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
        o: &event::Options<'_>,
        outgoing: &mut Vec<meeting::Outgoing>,
    ) -> Result<(&'static str, Option<u32>, Option<String>), Failure> {
        let by_uid = name_from_uid(coll.kind, data);
        let name = by_uid.clone().unwrap_or_else(|| new_name(coll.kind));
        let href = format!("{}{name}", coll.href);
        let Some(w) = from_device(coll.kind, data, None, uid_of(&href), None, o) else {
            return Ok((status::CONVERSION_ERROR, None, None));
        };
        let etag = match dav.put(login, &href, coll.kind, &w.body, None).await {
            Ok(Some(e)) => e,
            Ok(None) => current_etag(dav, login, coll, &href).await?,
            // The same item again (ClientUid, MS-ASCAL 2.2.2.13): it is
            // the one already there.
            Err(DavError::Conflict) if by_uid.is_some() => {
                if let Some((id, _)) = st.items.iter().find(|(_, i)| i.href == href) {
                    return Ok((status::SUCCESS, Some(*id), w.uid));
                }
                current_etag(dav, login, coll, &href).await?
            }
            Err(e) => return Err(e.into()),
        };
        if invites(coll, o)
            && let Ok(new) = vobject::parse(&w.body)
        {
            outgoing.extend(meeting::organizer_messages(None, Some(&new), o.user));
        }
        let id = st.allocate();
        st.items.insert(id, DavItem { href, etag });
        Ok((status::SUCCESS, Some(id), w.uid))
    }

    #[allow(clippy::too_many_arguments)]
    async fn dav_change(
        dav: &dyn crate::dav::DavStore,
        login: crate::dav::Login<'_>,
        coll: &Collection,
        id: u32,
        edit: Edit<'_>,
        st: &mut DavState,
        o: &event::Options<'_>,
        outgoing: &mut Vec<meeting::Outgoing>,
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
        let body = match edit {
            Edit::Change(data, instance) => from_device(
                coll.kind,
                data,
                Some(&old.data),
                uid_of(&item.href),
                instance,
                o,
            )
            .map(|w| w.body),
            Edit::DeleteInstance(at) => vobject::parse(&old.data)
                .ok()
                .and_then(|cal| event::delete_instance(&cal, at, o))
                .map(|cal| cal.to_text()),
        };
        let Some(body) = body else {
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
        if invites(coll, o)
            && let (Ok(before), Ok(after)) = (vobject::parse(&old.data), vobject::parse(&body))
        {
            outgoing.extend(meeting::organizer_messages(
                Some(&before),
                Some(&after),
                o.user,
            ));
        }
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

/// Whether the server sends the user's meeting invitations: 16.x
/// calendars (MS-ASCAL 3.1.4.4).
fn invites(coll: &Collection, o: &event::Options<'_>) -> bool {
    o.v16 && coll.kind == Kind::Calendar
}

impl Run<'_> {
    /// Sends invitations and cancellations over SMTP. A failure is logged:
    /// the calendar change itself has been made.
    async fn send_invitations(&mut self, outgoing: Vec<meeting::Outgoing>) {
        let c = &self.ctx.credentials;
        for msg in outgoing {
            let summary = meeting::summary(&msg.cal);
            let subject = meeting::subject(msg.method, None, &summary);
            let text = if msg.method == "CANCEL" {
                format!("This meeting has been canceled: {summary}\r\n")
            } else {
                let desc = crate::event::split(&msg.cal)
                    .0
                    .and_then(|e| e.text_of("DESCRIPTION"))
                    .map(|d| crate::vobject::unescape(&d))
                    .unwrap_or_default();
                format!("{summary}\r\n\r\n{desc}")
            };
            let Some((envelope, raw)) = meeting::message(&msg, &c.user, &subject, &text) else {
                continue;
            };
            match self
                .backends
                .smtp
                .submit(&c.user, &c.password, &envelope, &raw)
                .await
            {
                Ok(()) => tracing::info!(user = %self.ctx.device.user, method = msg.method,
                    recipients = envelope.to.len(), "meeting message sent"),
                Err(e) => tracing::error!(user = %self.ctx.device.user, method = msg.method,
                    "meeting message not sent: {e}"),
            }
        }
    }
}

/// A change to a stored object.
enum Edit<'a> {
    /// New data, for the whole item or one occurrence.
    Change(&'a Element, Option<jiff::Timestamp>),
    /// Removes one occurrence.
    DeleteInstance(jiff::Timestamp),
}

fn instance_el(id: &str) -> Element {
    Element::new(
        rustsync_eas::codepage::air_sync_base::PAGE,
        rustsync_eas::codepage::air_sync_base::INSTANCE_ID,
    )
    .with(id)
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
        smtp: crate::smtp::fake::FakeSmtp,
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
            smtp: crate::smtp::fake::FakeSmtp::default(),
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
            smtp: &env.smtp,
            push: &env.push,
            dav: Some(&env.dav),
            gal: &crate::gal::Cache::default(),
            sieve: None,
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

    async fn calendar_env() -> (Env, String) {
        let state = StateStore::in_memory().unwrap();
        let cal = dav_key(Kind::Calendar, "/u/calendar/");
        let tasks = dav_key(Kind::Tasks, "/u/calendar/");
        let ids = state
            .folder_ids("nuno@example.org", vec![cal.clone(), tasks.clone()])
            .await
            .unwrap();
        let env = Env {
            state,
            mail: FakeMail::with_mailboxes(&[("INBOX", None)]),
            dav: FakeDav::with_calendar(),
            smtp: crate::smtp::fake::FakeSmtp::default(),
            push: crate::push::Push::new(crate::config::PushConfig::default()),
            id: ids[&cal].to_string(),
        };
        (env, ids[&tasks].to_string())
    }

    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:series\r\n\
        DTSTART:20261102T080000Z\r\nDTEND:20261102T083000Z\r\nSUMMARY:Stand-up\r\n\
        RRULE:FREQ=WEEKLY;BYDAY=MO\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    const TODO: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:todo\r\n\
        SUMMARY:Buy milk\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn calendar_and_tasks_sync() {
        use rustsync_eas::codepage::{air_sync_base as asb, calendar as cal, tasks as tk};
        let (mut env, tasks_id) = calendar_env().await;
        env.dav.server().store("/u/calendar/series.ics", SERIES);
        env.dav.server().store("/u/calendar/todo.ics", TODO);

        // Events and to-dos share the calendar but not the folder.
        let r = sync(&env, request(&env, "0", vec![])).await;
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![])).await;
        let adds: Vec<&Element> = r.child(s::PAGE, s::COMMANDS).unwrap().elements().collect();
        assert_eq!(adds.len(), 1);
        let data = adds[0].child(s::PAGE, s::DATA).unwrap();
        assert_eq!(
            data.child(cal::PAGE, cal::SUBJECT)
                .and_then(Element::text)
                .as_deref(),
            Some("Stand-up")
        );
        let series_id = get(adds[0], s::SERVER_ID);
        let cal_id = std::mem::replace(&mut env.id, tasks_id);
        let tr = sync(&env, request(&env, "0", vec![])).await;
        let tr = sync(&env, request(&env, &get(&tr, s::SYNC_KEY), vec![])).await;
        let tadds: Vec<&Element> = tr.child(s::PAGE, s::COMMANDS).unwrap().elements().collect();
        assert_eq!(tadds.len(), 1);
        assert_eq!(
            tadds[0]
                .child(s::PAGE, s::DATA)
                .and_then(|d| d.child(tk::PAGE, tk::SUBJECT))
                .and_then(Element::text)
                .as_deref(),
            Some("Buy milk")
        );
        env.id = cal_id;

        // A new event (16.1): the reply carries the UID; the same
        // ClientUid again is the same event.
        let new = |client: &str| {
            Element::new(s::PAGE, s::ADD)
                .with(t(s::CLIENT_ID, client))
                .with(
                    Element::new(s::PAGE, s::DATA)
                        .with(Element::new(cal::PAGE, cal::SUBJECT).with("Dentist"))
                        .with(Element::new(cal::PAGE, cal::START_TIME).with("20261203T090000Z"))
                        .with(Element::new(cal::PAGE, cal::END_TIME).with("20261203T100000Z"))
                        .with(Element::new(cal::PAGE, cal::CLIENT_UID).with("dev-1")),
                )
        };
        let key = get(&r, s::SYNC_KEY);
        let r = sync(&env, request(&env, &key, vec![new("c1")])).await;
        let added = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::ADD)
            .unwrap();
        assert_eq!(get(added, s::STATUS), "1");
        let uid = added
            .child(s::PAGE, s::DATA)
            .and_then(|d| d.child(cal::PAGE, cal::UID))
            .and_then(Element::text);
        assert_eq!(uid.as_deref(), Some("dev-1"));
        assert!(
            env.dav
                .server()
                .objects
                .contains_key("/u/calendar/dev-1.ics")
        );
        let first = get(added, s::SERVER_ID);
        let key = get(&r, s::SYNC_KEY);
        let r = sync(&env, request(&env, &key, vec![new("c2")])).await;
        let again = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::ADD)
            .unwrap();
        assert_eq!(get(again, s::SERVER_ID), first, "not a second event");
        assert_eq!(env.dav.server().objects.len(), 3);

        // One occurrence changed, another deleted (16.x InstanceId).
        let inst = |v: &str| Element::new(asb::PAGE, asb::INSTANCE_ID).with(v);
        let change = Element::new(s::PAGE, s::CHANGE)
            .with(t(s::SERVER_ID, &series_id))
            .with(inst("20261109T080000Z"))
            .with(
                Element::new(s::PAGE, s::DATA)
                    .with(Element::new(cal::PAGE, cal::SUBJECT).with("Retro")),
            );
        let delete = Element::new(s::PAGE, s::DELETE)
            .with(t(s::SERVER_ID, &series_id))
            .with(inst("20261116T080000Z"));
        let key = get(&r, s::SYNC_KEY);
        let r = sync(&env, request(&env, &key, vec![change, delete])).await;
        assert!(r.child(s::PAGE, s::RESPONSES).is_none(), "{r:?}");
        let stored = env.dav.server().objects["/u/calendar/series.ics"].1.clone();
        assert!(
            stored.contains("RECURRENCE-ID:20261109T080000Z"),
            "{stored}"
        );
        assert!(stored.contains("SUMMARY:Retro"), "{stored}");
        assert!(stored.contains("EXDATE:20261116T080000Z"), "{stored}");
        // The whole series still exists for the device.
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![])).await;
        assert!(
            r.child(s::PAGE, s::COMMANDS).is_none(),
            "own changes are not echoed"
        );

        // A bad InstanceId.
        let bad = Element::new(s::PAGE, s::DELETE)
            .with(t(s::SERVER_ID, &series_id))
            .with(inst("yesterday"));
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![bad])).await;
        let resp = r
            .child(s::PAGE, s::RESPONSES)
            .unwrap()
            .child(s::PAGE, s::DELETE)
            .unwrap();
        assert_eq!(get(resp, s::STATUS), "4");
        assert!(resp.child(asb::PAGE, asb::INSTANCE_ID).is_some());
    }

    #[tokio::test]
    async fn organizers_send_invitations_in_16() {
        use rustsync_eas::codepage::calendar as cal;
        let (env, _) = calendar_env().await;
        let r = sync(&env, request(&env, "0", vec![])).await;
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![])).await;
        let attendee = |email: &str| {
            Element::new(cal::PAGE, cal::ATTENDEE)
                .with(Element::new(cal::PAGE, cal::EMAIL).with(email))
                .with(Element::new(cal::PAGE, cal::NAME).with("Rui"))
                .with(Element::new(cal::PAGE, cal::ATTENDEE_TYPE).with("1"))
        };
        let data = |start: &str, subject: &str| {
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(cal::PAGE, cal::SUBJECT).with(subject))
                .with(Element::new(cal::PAGE, cal::START_TIME).with(start))
                .with(Element::new(cal::PAGE, cal::END_TIME).with("20261203T100000Z"))
                .with(Element::new(cal::PAGE, cal::MEETING_STATUS).with("1"))
                .with(Element::new(cal::PAGE, cal::ATTENDEES).with(attendee("rui@example.org")))
                .with(Element::new(cal::PAGE, cal::CLIENT_UID).with("meet-1"))
        };
        let add = Element::new(s::PAGE, s::ADD)
            .with(t(s::CLIENT_ID, "c1"))
            .with(data("20261203T090000Z", "Review"));
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![add])).await;
        let id = get(
            r.child(s::PAGE, s::RESPONSES)
                .unwrap()
                .child(s::PAGE, s::ADD)
                .unwrap(),
            s::SERVER_ID,
        );
        {
            let out = env.smtp.outbox();
            assert_eq!(out.sent.len(), 1);
            assert_eq!(out.sent[0].0.to, ["rui@example.org"]);
            let inv = crate::meeting::invitation(&out.sent[0].1).unwrap();
            assert_eq!(inv.method, "REQUEST");
            assert_eq!(
                crate::meeting::organizer_of(&inv.cal).as_deref(),
                Some("nuno@example.org")
            );
        }

        // The same item again sends nothing; a new time sends an update.
        let same = Element::new(s::PAGE, s::CHANGE)
            .with(t(s::SERVER_ID, &id))
            .with(data("20261203T090000Z", "Review"));
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![same])).await;
        assert_eq!(env.smtp.outbox().sent.len(), 1);
        let moved = Element::new(s::PAGE, s::CHANGE)
            .with(t(s::SERVER_ID, &id))
            .with(data("20261203T083000Z", "Review"));
        let r = sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![moved])).await;
        assert_eq!(env.smtp.outbox().sent.len(), 2);

        // Deleting it cancels it.
        let delete = Element::new(s::PAGE, s::DELETE).with(t(s::SERVER_ID, &id));
        sync(&env, request(&env, &get(&r, s::SYNC_KEY), vec![delete])).await;
        let out = env.smtp.outbox();
        assert_eq!(out.sent.len(), 3);
        let inv = crate::meeting::invitation(&out.sent[2].1).unwrap();
        assert_eq!(inv.method, "CANCEL");
        assert!(env.dav.server().objects.is_empty());
    }

    #[test]
    fn filter_types_become_ranges() {
        assert!(super::dav_range(Kind::Contacts, 4).is_none());
        assert!(super::dav_range(Kind::Calendar, 0).is_none());
        assert!(super::dav_range(Kind::Tasks, 5).is_none());
        let r = super::dav_range(Kind::Calendar, 4).unwrap();
        assert_eq!(r.start.len(), 16);
    }
}
