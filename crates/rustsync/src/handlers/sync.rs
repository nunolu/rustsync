//! Sync (MS-ASCMD 2.2.1.21) for email folders; DAV collections (contacts)
//! are synced by the `dav` submodule with the same key handling.
//!
//! Ported from Z-Push 2.7.7 `lib/request/sync.php` and the IMAP backend:
//!
//! - SyncKey `0` starts a collection over: the reply carries key 1 and no
//!   items. The device then asks for changes with key 1.
//! - The state behind each key is what the device holds: the UIDVALIDITY
//!   and the UIDs with their flags. Changes are the difference to the
//!   mailbox within the filter window: Delete (gone), SoftDelete (outside
//!   the window), Change (Read or Flag changed) and Add (new, newest first).
//! - At most WindowSize changes go out (default 100, 0 or more than 512
//!   means 512); `MoreAvailable` says there are more.
//! - The current and the previous key are valid, so a device that lost a
//!   reply can repeat its request.
//! - Options (filter type, body preferences) are remembered until the
//!   device sends new ones. GetChanges defaults to true unless the request
//!   carries device commands.
//! - Device commands: Change sets `\Seen` and `\Flagged`; Delete moves to
//!   Trash (or expunges in Trash, or with DeletesAsMoves 0); Fetch returns
//!   the full item. Adding mail from the device is not supported (Status 6).
//! - Responses come before MoreAvailable and Commands, as Z-Push sends them.
//! - An empty request asks for the previous request again, with the
//!   newest sync keys; without a cached request that is Status 13, as
//!   Z-Push answers it. `Partial` merges the request into the cached one.
//! - `Wait` (minutes) or `HeartbeatInterval` (seconds) make the request a
//!   long poll: when nothing is pending the server waits (see
//!   [`crate::push`]) and answers with the changes, or with an empty
//!   HTTP 200 when the time runs out. Out-of-bounds values get Status 14
//!   with the bound in `Limit`. A request that carries device commands or
//!   a SyncKey 0 is answered at once.
//!
//! Unlike Z-Push, the cached request also keeps its heartbeat, so an empty
//! Sync long-polls again, as MS-ASCMD describes for Exchange.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Days, NaiveDate, Utc};
use rustsync_eas::Command;
use rustsync_eas::codepage::{air_sync as s, air_sync_base as asb, email as em};
use rustsync_wbxml::{Element, Node};
use serde::{Deserialize, Serialize};

use super::{Backends, Context, HandlerError, Reply};
use crate::hierarchy;
use crate::imap::{Flags, FolderState, ImapError, MailSession, Mailbox, MailboxStat};
use crate::loopdetect::Window as LoopWindow;
use crate::mail::{self, BodyPreference, Rendering};
use crate::push::{self, Outcome, Watched};

mod dav;

pub use dav::{DavItem, DavState, dav_pending, dav_range};

/// Sync `Status` values (MS-ASCMD 2.2.3.177.16).
mod status {
    pub const SUCCESS: &str = "1";
    pub const INVALID_SYNC_KEY: &str = "3";
    pub const PROTOCOL_ERROR: &str = "4";
    pub const SERVER_ERROR: &str = "5";
    pub const CONVERSION_ERROR: &str = "6";
    pub const CONFLICT: &str = "7";
    pub const OBJECT_NOT_FOUND: &str = "8";
    pub const FOLDER_HIERARCHY_CHANGED: &str = "12";
    pub const REQUEST_INCOMPLETE: &str = "13";
    pub const INVALID_WAIT_OR_HEARTBEAT: &str = "14";
}

/// Key of the cached request in the device data table.
const CACHE_KIND: &str = "sync";

/// WindowSize when the device sends none (MS-ASCMD 2.2.3.199).
const DEFAULT_WINDOW: usize = 100;
/// Largest WindowSize (Z-Push `WINDOW_SIZE_MAX`).
const MAX_WINDOW: usize = 512;
/// Flags whose change is sent to the device.
const SYNCED_FLAGS: u8 = Flags::SEEN | Flags::FLAGGED;

/// Remembered per-collection options.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOptions {
    /// FilterType (0 = everything).
    #[serde(rename = "f")]
    pub filter_type: u8,
    /// Body preferences.
    #[serde(rename = "b")]
    pub body_prefs: Vec<BodyPreference>,
}

/// What the device holds for one collection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollectionState {
    /// UIDVALIDITY the UIDs belong to; 0 before the first change sync.
    #[serde(rename = "v")]
    pub uid_validity: u32,
    /// UIDs on the device, with the flags it was last sent.
    #[serde(rename = "i")]
    pub items: BTreeMap<u32, Flags>,
    /// Current options.
    #[serde(rename = "o")]
    pub options: SyncOptions,
    /// The mailbox stat when the device was last brought fully up to date
    /// (`None` while changes are left): Ping skips the full check of a
    /// mailbox that still has this stat.
    #[serde(rename = "s", default, skip_serializing_if = "Option::is_none")]
    pub stat: Option<MailboxStat>,
    /// Items loop detection skipped: the device never got them, so their
    /// flag changes are not sent either.
    #[serde(rename = "b", default, skip_serializing_if = "BTreeSet::is_empty")]
    pub broken: BTreeSet<u32>,
}

/// A command the device sends inside a collection.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceCommand {
    Change {
        server_id: String,
        read: Option<bool>,
        flagged: Option<bool>,
        /// The ApplicationData (contacts, calendar items).
        data: Option<Element>,
        /// The occurrence of a recurring event (16.x).
        instance_id: Option<String>,
    },
    Delete {
        server_id: String,
        /// The occurrence of a recurring event (16.x).
        instance_id: Option<String>,
    },
    Add {
        client_id: String,
        data: Option<Element>,
    },
    Fetch {
        server_id: String,
    },
}

/// The parts of a Sync request that an empty or partial Sync reuses.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct CachedRequest {
    #[serde(rename = "c")]
    collections: Vec<CachedCollection>,
    #[serde(rename = "w", default, skip_serializing_if = "Option::is_none")]
    global_window: Option<usize>,
    #[serde(rename = "h", default, skip_serializing_if = "Option::is_none")]
    heartbeat: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedCollection {
    #[serde(rename = "i")]
    id: String,
    #[serde(rename = "w", default, skip_serializing_if = "Option::is_none")]
    window_size: Option<usize>,
    #[serde(rename = "d")]
    deletes_as_moves: bool,
}

/// A parsed Sync request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SyncRequest {
    collections: Vec<CollectionRequest>,
    global_window: Option<usize>,
    /// Long-poll time in seconds (`Wait` is converted from minutes).
    heartbeat: Option<u32>,
    partial: bool,
}

/// One `Collection` of the request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CollectionRequest {
    sync_key: String,
    collection_id: String,
    deletes_as_moves: bool,
    get_changes: Option<bool>,
    window_size: Option<usize>,
    options: Option<SyncOptions>,
    commands: Vec<DeviceCommand>,
}

/// Handles a Sync request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let state = backends.state;
    let cached: Option<CachedRequest> = state.device_data(&ctx.device, CACHE_KIND).await?;
    let request = match body {
        None => match cached {
            Some(c) if !c.collections.is_empty() => from_cache(ctx, backends, &c).await?,
            _ => return Ok(top_status(status::REQUEST_INCOMPLETE)),
        },
        Some(root) => {
            let Some(mut r) = parse_request(root) else {
                return Ok(top_status(status::PROTOCOL_ERROR));
            };
            if r.partial {
                let Some(c) = cached else {
                    return Ok(top_status(status::REQUEST_INCOMPLETE));
                };
                merge_partial(ctx, backends, &mut r, &c).await?;
            }
            r
        }
    };

    let config = &backends.push.config;
    if let Some(h) = request.heartbeat
        && !(config.min_heartbeat..=config.max_heartbeat).contains(&h)
    {
        let limit = if h > config.max_heartbeat {
            config.max_heartbeat
        } else {
            config.min_heartbeat
        };
        return Ok(Reply::Wbxml(
            el(s::SYNC)
                .with(text(s::STATUS, status::INVALID_WAIT_OR_HEARTBEAT))
                .with(text(s::LIMIT, &limit.to_string())),
        ));
    }
    if body.is_some() {
        let cache = CachedRequest {
            collections: request
                .collections
                .iter()
                .map(|c| CachedCollection {
                    id: c.collection_id.clone(),
                    window_size: c.window_size,
                    deletes_as_moves: c.deletes_as_moves,
                })
                .collect(),
            global_window: request.global_window,
            heartbeat: request.heartbeat,
        };
        state
            .set_device_data(&ctx.device, CACHE_KIND, &cache)
            .await?;
    }

    if let Some(h) = request.heartbeat
        && request
            .collections
            .iter()
            .all(|c| c.commands.is_empty() && c.sync_key != "0")
    {
        match long_poll(ctx, backends, &request.collections, h).await? {
            Some(Outcome::Changed(_) | Outcome::Failed) | None => {}
            Some(Outcome::Expired | Outcome::Interrupted) => return Ok(Reply::Empty),
            Some(Outcome::Hierarchy) => {
                return Ok(top_status(status::FOLDER_HIERARCHY_CHANGED));
            }
        }
    }

    let mut run = Run {
        ctx,
        backends,
        session: None,
        mailboxes: None,
        budget: request.global_window.unwrap_or(usize::MAX),
    };
    let mut out = el(s::COLLECTIONS);
    let mut statuses = Vec::new();
    for c in &request.collections {
        let reply = run.collection(c).await?;
        if let Some(code) = reply.child(s::PAGE, s::STATUS).and_then(Element::text) {
            statuses.push((c.collection_id.clone(), code));
        }
        out = out.with(reply);
    }
    if let Some(session) = run.session.take() {
        let _ = session.logout().await;
    }
    backends
        .push
        .loops
        .record(&ctx.device, Command::Sync, statuses);
    Ok(Reply::Wbxml(el(s::SYNC).with(out)))
}

/// Waits until one of the collections has changes. `None` when there is
/// nothing to wait on (an unknown folder: the Sync itself answers that).
async fn long_poll(
    ctx: &Context,
    backends: Backends<'_>,
    collections: &[CollectionRequest],
    heartbeat: u32,
) -> Result<Option<Outcome>, HandlerError> {
    let mut watched = Vec::new();
    for c in collections {
        let Some(target) = backends
            .state
            .folder_target(&ctx.device.user, &c.collection_id)
            .await?
        else {
            return Ok(None);
        };
        watched.push(Watched {
            collection_id: c.collection_id.clone(),
            target,
        });
    }
    let registration = backends.push.register(&ctx.device);
    let lifetime = std::time::Duration::from_secs(heartbeat.into());
    let outcome = push::wait_for_changes(ctx, backends, &watched, lifetime, &registration).await?;
    tracing::debug!(user = %ctx.device.user, device_id = %ctx.device.device_id,
        ?outcome, "Sync long poll done");
    Ok(Some(outcome))
}

/// Rebuilds a request from the cache, with each collection's newest key.
async fn from_cache(
    ctx: &Context,
    backends: Backends<'_>,
    cache: &CachedRequest,
) -> Result<SyncRequest, HandlerError> {
    let mut collections = Vec::new();
    for c in &cache.collections {
        collections.push(cached_collection(ctx, backends, c).await?);
    }
    Ok(SyncRequest {
        collections,
        global_window: cache.global_window,
        heartbeat: cache.heartbeat,
        partial: false,
    })
}

/// Adds the cached collections the partial request leaves out, and the
/// cached heartbeat and window if the request has none.
async fn merge_partial(
    ctx: &Context,
    backends: Backends<'_>,
    r: &mut SyncRequest,
    cache: &CachedRequest,
) -> Result<(), HandlerError> {
    for c in &cache.collections {
        if !r.collections.iter().any(|x| x.collection_id == c.id) {
            r.collections
                .push(cached_collection(ctx, backends, c).await?);
        }
    }
    r.heartbeat = r.heartbeat.or(cache.heartbeat);
    r.global_window = r.global_window.or(cache.global_window);
    Ok(())
}

async fn cached_collection(
    ctx: &Context,
    backends: Backends<'_>,
    c: &CachedCollection,
) -> Result<CollectionRequest, HandlerError> {
    let key = backends
        .state
        .latest_collection_key(&ctx.device, &c.id)
        .await?
        // Without a state the key is unknown; Status 3 makes the device
        // start the collection over.
        .map_or_else(|| "invalid".to_owned(), |k| k.to_string());
    Ok(CollectionRequest {
        sync_key: key,
        collection_id: c.id.clone(),
        deletes_as_moves: c.deletes_as_moves,
        get_changes: None,
        window_size: c.window_size,
        options: None,
        commands: Vec::new(),
    })
}

fn top_status(code: &str) -> Reply {
    Reply::Wbxml(el(s::SYNC).with(text(s::STATUS, code)))
}

/// State shared by the collections of one request.
struct Run<'a> {
    ctx: &'a Context,
    backends: Backends<'a>,
    session: Option<Box<dyn MailSession>>,
    mailboxes: Option<Vec<Mailbox>>,
    /// Items left under the request-wide WindowSize.
    budget: usize,
}

impl Run<'_> {
    async fn session(&mut self) -> Result<&mut Box<dyn MailSession>, ImapError> {
        if self.session.is_none() {
            let c = &self.ctx.credentials;
            self.session = Some(self.backends.mail.open(&c.user, &c.password).await?);
        }
        self.session.as_mut().ok_or(ImapError::Timeout)
    }

    async fn trash(&mut self) -> Result<Option<String>, ImapError> {
        if self.mailboxes.is_none() {
            let list = self.session().await?.mailboxes().await?;
            self.mailboxes = Some(list);
        }
        Ok(self
            .mailboxes
            .as_deref()
            .and_then(hierarchy::trash)
            .map(str::to_owned))
    }

    async fn collection(&mut self, req: &CollectionRequest) -> Result<Element, HandlerError> {
        let reply = |key: &str, code: &str| {
            el(s::COLLECTION)
                .with(text(s::SYNC_KEY, key))
                .with(text(s::COLLECTION_ID, &req.collection_id))
                .with(text(s::STATUS, code))
        };
        let device = &self.ctx.device;
        let state = self.backends.state;
        let mailbox = match state
            .folder_target(&device.user, &req.collection_id)
            .await?
        {
            Some(hierarchy::Target::Mailbox(m)) => m,
            Some(hierarchy::Target::Dav(c)) if self.backends.dav.is_some() => {
                return self.dav_collection(req, &c).await;
            }
            _ => return Ok(reply(&req.sync_key, status::FOLDER_HIERARCHY_CHANGED)),
        };

        if req.sync_key == "0" {
            self.backends.push.loops.restart(device, &req.collection_id);
            let fresh = CollectionState {
                options: req.options.clone().unwrap_or_default(),
                ..CollectionState::default()
            };
            state
                .set_collection(device, &req.collection_id, 1, &fresh)
                .await?;
            return Ok(reply("1", status::SUCCESS));
        }
        let loaded = match req.sync_key.parse::<u64>().ok().filter(|k| *k > 0) {
            Some(k) => state
                .collection::<CollectionState>(device, &req.collection_id, k)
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
        if let Some(o) = &req.options {
            st.options = o.clone();
        }
        match self.sync(req, key, &mailbox, &mut st).await {
            Ok(Synced::Done {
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
            Ok(Synced::Invalid) => Ok(reply(&req.sync_key, status::INVALID_SYNC_KEY)),
            Err(e) => {
                tracing::error!(user = %device.user, %mailbox, "sync failed: {e}");
                Ok(reply(&req.sync_key, status::SERVER_ERROR))
            }
        }
    }

    /// The number of changes to send, after loop detection had its say.
    fn window(&self, req: &CollectionRequest, key: u64, total: usize) -> usize {
        let window = match req.window_size {
            None => DEFAULT_WINDOW,
            Some(0) => MAX_WINDOW,
            Some(n) => n.min(MAX_WINDOW),
        }
        .min(self.budget);
        let loops = &self.backends.push.loops;
        match loops.detect(&self.ctx.device, &req.collection_id, key, window, total) {
            LoopWindow::Normal => window,
            LoopWindow::Limit(n) => window.min(n),
            LoopWindow::OneByOne { skipping } => window.min(1 + usize::from(skipping)),
        }
    }

    /// Applies device commands and collects server changes into `st`.
    #[allow(clippy::too_many_lines)]
    async fn sync(
        &mut self,
        req: &CollectionRequest,
        key: u64,
        mailbox: &str,
        st: &mut CollectionState,
    ) -> Result<Synced, ImapError> {
        let render_prefs = st.options.body_prefs.clone();
        let zone = self
            .backends
            .dav
            .map_or_else(crate::tz::Zone::utc, crate::dav::DavStore::zone);
        let render = Rendering {
            prefs: &render_prefs,
            ios: Rendering::is_ios(&self.ctx.device_type),
            collection_id: &req.collection_id,
            meetings: Some(crate::mail::Meetings::new(self.ctx, &zone, &render_prefs)),
        };
        let mut responses = Vec::new();
        let mut applied = false;
        for cmd in &req.commands {
            if let Some(r) = self
                .apply(cmd, mailbox, req.deletes_as_moves, st, render)
                .await?
            {
                responses.push(r);
            }
            applied |= !matches!(cmd, DeviceCommand::Fetch { .. });
        }

        let get_changes = req.get_changes.unwrap_or(req.commands.is_empty());
        let mut commands = Vec::new();
        let mut more = false;
        if get_changes {
            let since = cutoff(st.options.filter_type);
            let fs = self.session().await?.folder_state(mailbox, since).await?;
            if st.uid_validity != 0 && st.uid_validity != fs.uid_validity {
                tracing::info!(%mailbox, "UIDVALIDITY changed; device must resync");
                return Ok(Synced::Invalid);
            }
            st.uid_validity = fs.uid_validity;
            st.stat = None;

            let Pending {
                deletes,
                changes,
                adds,
            } = pending(st, &fs);

            let total = deletes.len() + changes.len() + adds.len();
            let window = self.window(req, key, total);
            let loops = &self.backends.push.loops;
            let (device, id) = (&self.ctx.device, req.collection_id.as_str());
            more = total > window;
            let mut left = window;

            for (uid, soft) in deletes.into_iter().take(left) {
                st.items.remove(&uid);
                st.broken.remove(&uid);
                let tag = if soft { s::SOFT_DELETE } else { s::DELETE };
                commands.push(el(tag).with(text(s::SERVER_ID, &uid.to_string())));
                left -= 1;
            }
            for (uid, now) in changes.into_iter().take(left) {
                st.items.insert(uid, now);
                left -= 1;
                if loops.skip_item(device, id, uid) {
                    continue;
                }
                commands.push(
                    el(s::CHANGE)
                        .with(text(s::SERVER_ID, &uid.to_string()))
                        .with(mail::flag_change(now)),
                );
            }
            let mut wanted: Vec<u32> = adds.into_iter().take(left).collect();
            let offered = wanted.len();
            wanted.retain(|uid| {
                if !loops.skip_item(device, id, *uid) {
                    return true;
                }
                // Marked as on the device so it is not offered again.
                st.items
                    .insert(*uid, fs.window.get(uid).copied().unwrap_or_default());
                st.broken.insert(*uid);
                false
            });
            let skipped = offered - wanted.len();
            let mut fetched = self.session().await?.fetch(mailbox, &wanted).await?;
            // Newest first, as selected.
            fetched.sort_by_key(|m| std::cmp::Reverse(m.uid));
            for msg in &fetched {
                st.items.insert(msg.uid, msg.flags);
                commands.push(
                    el(s::ADD)
                        .with(text(s::SERVER_ID, &msg.uid.to_string()))
                        .with(mail::application_data(msg, render)),
                );
            }
            self.budget = self
                .budget
                .saturating_sub(window - left + skipped + fetched.len());
            if !more {
                st.stat = fs.stat;
            }
        }
        Ok(Synced::Done {
            responses,
            commands,
            more,
            applied,
        })
    }

    /// Applies one device command; returns its response element, if any.
    async fn apply(
        &mut self,
        cmd: &DeviceCommand,
        mailbox: &str,
        deletes_as_moves: bool,
        st: &mut CollectionState,
        render: Rendering<'_>,
    ) -> Result<Option<Element>, ImapError> {
        let failed = |tag, id: &str, code| {
            Some(
                el(tag)
                    .with(text(s::SERVER_ID, id))
                    .with(text(s::STATUS, code)),
            )
        };
        match cmd {
            DeviceCommand::Change {
                server_id,
                read,
                flagged,
                ..
            } => {
                let Some(uid) = known_uid(st, server_id) else {
                    return Ok(failed(s::CHANGE, server_id, status::OBJECT_NOT_FOUND));
                };
                let mut flags = st.items.get(&uid).copied().unwrap_or_default();
                for (bit, value) in [(Flags::SEEN, read), (Flags::FLAGGED, flagged)] {
                    if let Some(on) = *value {
                        self.session()
                            .await?
                            .set_flag(mailbox, uid, bit, on)
                            .await?;
                        flags = Flags(if on { flags.0 | bit } else { flags.0 & !bit });
                    }
                }
                st.items.insert(uid, flags);
                Ok(None)
            }
            DeviceCommand::Delete { server_id, .. } => {
                let Some(uid) = known_uid(st, server_id) else {
                    return Ok(failed(s::DELETE, server_id, status::OBJECT_NOT_FOUND));
                };
                let target = if deletes_as_moves {
                    self.trash().await?.filter(|t| t != mailbox)
                } else {
                    None
                };
                self.session()
                    .await?
                    .remove(mailbox, uid, target.as_deref())
                    .await?;
                st.items.remove(&uid);
                Ok(None)
            }
            DeviceCommand::Add { client_id, .. } => Ok(Some(
                el(s::ADD)
                    .with(text(s::CLIENT_ID, client_id))
                    .with(text(s::STATUS, status::CONVERSION_ERROR)),
            )),
            DeviceCommand::Fetch { server_id } => {
                let uid = server_id.parse::<u32>().ok();
                let msg = match uid {
                    Some(u) => self.session().await?.fetch(mailbox, &[u]).await?.pop(),
                    None => None,
                };
                let Some(msg) = msg else {
                    return Ok(failed(s::FETCH, server_id, status::OBJECT_NOT_FOUND));
                };
                Ok(Some(
                    el(s::FETCH)
                        .with(text(s::SERVER_ID, server_id))
                        .with(text(s::STATUS, status::SUCCESS))
                        .with(mail::application_data(&msg, render)),
                ))
            }
        }
    }
}

/// The outcome of syncing one collection.
enum Synced {
    Done {
        responses: Vec<Element>,
        commands: Vec<Element>,
        more: bool,
        /// Device commands changed the state.
        applied: bool,
    },
    /// The mailbox was recreated; the device must start over.
    Invalid,
}

/// Server changes the device has not seen yet.
pub(crate) struct Pending {
    /// UIDs to delete, with `true` when the message still exists (outside
    /// the filter window: SoftDelete).
    pub deletes: Vec<(u32, bool)>,
    /// UIDs whose Read or Flag state changed, with the new flags.
    pub changes: Vec<(u32, Flags)>,
    /// New UIDs, newest first.
    pub adds: Vec<u32>,
}

impl Pending {
    /// Number of changes.
    pub fn len(&self) -> usize {
        self.deletes.len() + self.changes.len() + self.adds.len()
    }

    /// Whether there are no changes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Compares what the device holds with the mailbox.
pub(crate) fn pending(st: &CollectionState, fs: &FolderState) -> Pending {
    let mut deletes = Vec::new();
    let mut changes = Vec::new();
    for (uid, flags) in &st.items {
        match fs.window.get(uid) {
            None => deletes.push((*uid, fs.all.contains(uid))),
            Some(now)
                if now.0 & SYNCED_FLAGS != flags.0 & SYNCED_FLAGS && !st.broken.contains(uid) =>
            {
                changes.push((*uid, *now));
            }
            Some(_) => {}
        }
    }
    let adds = fs
        .window
        .keys()
        .rev()
        .filter(|u| !st.items.contains_key(u))
        .copied()
        .collect();
    Pending {
        deletes,
        changes,
        adds,
    }
}

fn known_uid(st: &CollectionState, server_id: &str) -> Option<u32> {
    server_id
        .parse::<u32>()
        .ok()
        .filter(|u| st.items.contains_key(u))
}

/// The first day inside the window of a FilterType (Z-Push
/// `Utils::GetFiltertypeInterval`); `None` syncs everything.
pub(crate) fn cutoff(filter_type: u8) -> Option<NaiveDate> {
    let days = match filter_type {
        1 => 1,
        2 => 3,
        3 => 7,
        4 => 14,
        5 => 31,
        6 => 93,
        7 => 186,
        _ => return None,
    };
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    now.date_naive().checked_sub_days(Days::new(days))
}

/// Parses the request; `None` if it is not a Sync document.
fn parse_request(root: &Element) -> Option<SyncRequest> {
    if root.page != s::PAGE || root.tag != s::SYNC {
        return None;
    }
    let number = |tag| match root.child(s::PAGE, tag) {
        None => Some(None),
        Some(e) => e.text()?.trim().parse::<u32>().ok().map(Some),
    };
    let heartbeat = match (number(s::HEARTBEAT_INTERVAL)?, number(s::WAIT)?) {
        (Some(h), _) => Some(h),
        (None, Some(minutes)) => Some(minutes.saturating_mul(60)),
        (None, None) => None,
    };
    let partial = root.child(s::PAGE, s::PARTIAL).is_some_and(flag_value);
    let global_window = root
        .child(s::PAGE, s::WINDOW_SIZE)
        .and_then(Element::text)
        .and_then(|t| t.parse::<usize>().ok())
        .map(|n| {
            if n == 0 {
                MAX_WINDOW
            } else {
                n.min(MAX_WINDOW)
            }
        });
    let mut out = Vec::new();
    let collections = root.child(s::PAGE, s::COLLECTIONS);
    if collections.is_none() && !partial {
        return None;
    }
    for c in collections
        .into_iter()
        .flat_map(Element::elements)
        .filter(|e| e.page == s::PAGE && e.tag == s::COLLECTION)
    {
        let field = |tag| c.child(s::PAGE, tag).and_then(Element::text);
        out.push(CollectionRequest {
            sync_key: field(s::SYNC_KEY)?,
            collection_id: field(s::COLLECTION_ID)?,
            deletes_as_moves: c.child(s::PAGE, s::DELETES_AS_MOVES).is_none_or(flag_value),
            get_changes: c.child(s::PAGE, s::GET_CHANGES).map(flag_value),
            window_size: field(s::WINDOW_SIZE).and_then(|t| t.parse().ok()),
            options: c.child(s::PAGE, s::OPTIONS).map(parse_options),
            commands: c
                .child(s::PAGE, s::COMMANDS)
                .map(parse_commands)
                .unwrap_or_default(),
        });
    }
    Some(SyncRequest {
        collections: out,
        global_window,
        heartbeat,
        partial,
    })
}

/// An element that is true when empty or "1".
fn flag_value(e: &Element) -> bool {
    e.text().is_none_or(|t| t.trim() != "0")
}

pub(crate) fn parse_options(o: &Element) -> SyncOptions {
    let mut opts = SyncOptions::default();
    for e in o.elements() {
        match (e.page, e.tag) {
            (s::PAGE, s::FILTER_TYPE) => {
                opts.filter_type = e.text().and_then(|t| t.parse().ok()).unwrap_or(0);
            }
            (asb::PAGE, asb::BODY_PREFERENCE) => {
                let num = |tag| {
                    e.child(asb::PAGE, tag)
                        .and_then(Element::text)
                        .and_then(|t| t.trim().parse::<u32>().ok())
                };
                let Some(kind) = num(asb::TYPE).and_then(|k| u8::try_from(k).ok()) else {
                    continue;
                };
                opts.body_prefs.push(BodyPreference {
                    kind,
                    truncation: num(asb::TRUNCATION_SIZE),
                    all_or_none: e.child(asb::PAGE, asb::ALL_OR_NONE).is_some_and(flag_value),
                    preview: num(asb::PREVIEW),
                });
            }
            _ => {}
        }
    }
    opts
}

/// `airsyncbase:InstanceId` of a Change or Delete.
fn instance(c: &Element) -> Option<String> {
    c.child(
        rustsync_eas::codepage::air_sync_base::PAGE,
        rustsync_eas::codepage::air_sync_base::INSTANCE_ID,
    )
    .and_then(Element::text)
    .map(|t| t.trim().to_owned())
    .filter(|t| !t.is_empty())
}

fn parse_commands(cmds: &Element) -> Vec<DeviceCommand> {
    let mut out = Vec::new();
    for c in cmds.elements().filter(|e| e.page == s::PAGE) {
        let id = |tag| {
            c.child(s::PAGE, tag)
                .and_then(Element::text)
                .unwrap_or_default()
        };
        match c.tag {
            s::CHANGE => {
                let data = c.child(s::PAGE, s::DATA);
                let read = data
                    .and_then(|d| d.child(em::PAGE, em::READ))
                    .and_then(Element::text)
                    .map(|t| t.trim() == "1");
                let flagged = data.and_then(|d| d.child(em::PAGE, em::FLAG)).map(|f| {
                    f.child(em::PAGE, em::FLAG_STATUS)
                        .and_then(Element::text)
                        .is_some_and(|t| t.trim() == "2")
                });
                out.push(DeviceCommand::Change {
                    server_id: id(s::SERVER_ID),
                    read,
                    flagged,
                    data: data.cloned(),
                    instance_id: instance(c),
                });
            }
            s::DELETE => out.push(DeviceCommand::Delete {
                server_id: id(s::SERVER_ID),
                instance_id: instance(c),
            }),
            s::ADD => out.push(DeviceCommand::Add {
                client_id: id(s::CLIENT_ID),
                data: c.child(s::PAGE, s::DATA).cloned(),
            }),
            s::FETCH => out.push(DeviceCommand::Fetch {
                server_id: id(s::SERVER_ID),
            }),
            _ => {}
        }
    }
    out
}

fn el(tag: u8) -> Element {
    Element::new(s::PAGE, tag)
}

fn el_with(tag: u8, children: Vec<Element>) -> Element {
    let mut e = el(tag);
    e.children = children.into_iter().map(Node::Element).collect();
    e
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(s::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{air_sync as s, air_sync_base as asb, email as em};
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::handlers::{Backends, Reply, test_context};
    use crate::imap::fake::FakeMail;
    use crate::imap::{Flags, SpecialUse};
    use crate::state::StateStore;

    struct Env {
        state: StateStore,
        mail: FakeMail,
        push: crate::push::Push,
        inbox: String,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".into(), "Trash".into()])
            .await
            .unwrap();
        let mail = FakeMail::with_mailboxes(&[("INBOX", None), ("Trash", Some(SpecialUse::Trash))]);
        Env {
            state,
            mail,
            push: crate::push::Push::new(crate::config::PushConfig {
                min_heartbeat: 1,
                ..crate::config::PushConfig::default()
            }),
            inbox: ids["INBOX"].to_string(),
        }
    }

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .cast_signed()
    }

    fn message(subject: &str) -> String {
        format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nbody of {subject}\r\n")
    }

    fn t(tag: u8, v: &str) -> Element {
        Element::new(s::PAGE, tag).with(v)
    }

    /// Builds a one-collection Sync request.
    fn request(key: &str, id: &str, extra: Vec<Element>) -> Element {
        let mut c = Element::new(s::PAGE, s::COLLECTION)
            .with(t(s::SYNC_KEY, key))
            .with(t(s::COLLECTION_ID, id));
        for e in extra {
            c = c.with(e);
        }
        Element::new(s::PAGE, s::SYNC).with(Element::new(s::PAGE, s::COLLECTIONS).with(c))
    }

    fn options(filter: &str) -> Element {
        Element::new(s::PAGE, s::OPTIONS)
            .with(t(s::FILTER_TYPE, filter))
            .with(
                Element::new(asb::PAGE, asb::BODY_PREFERENCE)
                    .with(Element::new(asb::PAGE, asb::TYPE).with("1"))
                    .with(Element::new(asb::PAGE, asb::TRUNCATION_SIZE).with("200")),
            )
    }

    /// The parts of a collection reply the tests look at.
    #[derive(Debug)]
    struct Out {
        status: String,
        key: String,
        more: bool,
        /// (command tag, server id) in order.
        commands: Vec<(u8, String)>,
        responses: Vec<(u8, String)>,
        collection: Element,
    }

    async fn reply(env: &Env, body: Option<Element>) -> Reply {
        let backends = Backends {
            state: &env.state,
            mail: &env.mail,
            smtp: &crate::smtp::fake::NoSubmission,
            push: &env.push,
            dav: None,
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        handle(&test_context(Command::Sync), backends, body.as_ref())
            .await
            .unwrap()
    }

    async fn sync(env: &Env, body: Option<Element>) -> Element {
        let Reply::Wbxml(doc) = reply(env, body).await else {
            panic!("unexpected reply");
        };
        let bytes = rustsync_wbxml::encode(&doc).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), doc);
        doc
    }

    async fn run(env: &Env, key: &str, extra: Vec<Element>) -> Out {
        let doc = sync(env, Some(request(key, &env.inbox, extra))).await;
        let c = doc
            .child(s::PAGE, s::COLLECTIONS)
            .and_then(|c| c.child(s::PAGE, s::COLLECTION))
            .unwrap()
            .clone();
        let get = |tag| c.child(s::PAGE, tag).and_then(Element::text).unwrap();
        let list = |tag| {
            c.child(s::PAGE, tag).map_or_else(Vec::new, |l| {
                l.elements()
                    .map(|e| {
                        let id = e
                            .child(s::PAGE, s::SERVER_ID)
                            .or_else(|| e.child(s::PAGE, s::CLIENT_ID))
                            .and_then(Element::text)
                            .unwrap();
                        (e.tag, id)
                    })
                    .collect()
            })
        };
        let order: Vec<u8> = c.elements().map(|e| e.tag).collect();
        let pos = |tag| order.iter().position(|t| *t == tag);
        if let (Some(r), Some(m)) = (pos(s::RESPONSES), pos(s::MORE_AVAILABLE)) {
            assert!(r < m, "Responses before MoreAvailable");
        }
        if let (Some(m), Some(cmds)) = (pos(s::MORE_AVAILABLE), pos(s::COMMANDS)) {
            assert!(m < cmds, "MoreAvailable before Commands");
        }
        Out {
            status: get(s::STATUS),
            key: get(s::SYNC_KEY),
            more: c.child(s::PAGE, s::MORE_AVAILABLE).is_some(),
            commands: list(s::COMMANDS),
            responses: list(s::RESPONSES),
            collection: c,
        }
    }

    fn ids(cmds: &[(u8, String)], tag: u8) -> Vec<&str> {
        cmds.iter()
            .filter(|(t, _)| *t == tag)
            .map(|(_, id)| id.as_str())
            .collect()
    }

    #[tokio::test]
    async fn initial_sync_in_windows() {
        let env = env().await;
        for subject in ["one", "two", "three"] {
            env.mail
                .server()
                .append("INBOX", now(), 0, &message(subject));
        }
        let r = run(&env, "0", vec![options("0")]).await;
        assert_eq!((r.status.as_str(), r.key.as_str()), ("1", "1"));
        assert!(r.commands.is_empty(), "key 0 sends no items");

        let r = run(&env, "1", vec![t(s::WINDOW_SIZE, "2")]).await;
        assert_eq!((r.key.as_str(), r.more), ("2", true));
        assert_eq!(ids(&r.commands, s::ADD), ["3", "2"], "newest first");
        let add = r
            .collection
            .child(s::PAGE, s::COMMANDS)
            .unwrap()
            .elements()
            .next()
            .unwrap();
        let data = add.child(s::PAGE, s::DATA).unwrap();
        assert_eq!(
            data.child(em::PAGE, em::SUBJECT).unwrap().text().as_deref(),
            Some("three")
        );
        let b = data.child(asb::PAGE, asb::BODY).unwrap();
        assert_eq!(
            b.child(asb::PAGE, asb::TYPE).unwrap().text().as_deref(),
            Some("1"),
            "options are remembered"
        );

        let r = run(&env, "2", vec![t(s::WINDOW_SIZE, "2")]).await;
        assert_eq!((r.key.as_str(), r.more), ("3", false));
        assert_eq!(ids(&r.commands, s::ADD), ["1"]);

        // Nothing new: same key, no Commands.
        let r = run(&env, "3", vec![]).await;
        assert_eq!((r.key.as_str(), r.commands.len()), ("3", 0));

        // A lost reply: repeating key 2 gives the same items again.
        let r = run(&env, "2", vec![t(s::WINDOW_SIZE, "2")]).await;
        assert_eq!((r.key.as_str(), ids(&r.commands, s::ADD)), ("3", vec!["1"]));
    }

    #[tokio::test]
    async fn server_changes_deletes_and_filter_window() {
        let env = env().await;
        let old = env
            .mail
            .server()
            .append("INBOX", now() - 30 * 86_400, 0, &message("old"));
        let a = env.mail.server().append("INBOX", now(), 0, &message("a"));
        let b = env.mail.server().append("INBOX", now(), 0, &message("b"));
        run(&env, "0", vec![options("0")]).await;
        let r = run(&env, "1", vec![]).await;
        assert_eq!(r.commands.len(), 3);

        {
            let mut srv = env.mail.server();
            let inbox = srv.folders.get_mut("INBOX").unwrap();
            inbox.messages.get_mut(&a).unwrap().flags = Flags(Flags::SEEN);
            inbox.messages.remove(&b);
        }
        // Narrow the filter to one week: "old" leaves the window.
        let r = run(&env, "2", vec![options("3")]).await;
        assert_eq!(r.key, "3");
        assert_eq!(ids(&r.commands, s::DELETE), [b.to_string()]);
        assert_eq!(ids(&r.commands, s::SOFT_DELETE), [old.to_string()]);
        assert_eq!(ids(&r.commands, s::CHANGE), [a.to_string()]);
        let change = r
            .collection
            .child(s::PAGE, s::COMMANDS)
            .unwrap()
            .elements()
            .find(|e| e.tag == s::CHANGE)
            .unwrap();
        let read = change
            .child(s::PAGE, s::DATA)
            .unwrap()
            .child(em::PAGE, em::READ)
            .unwrap();
        assert_eq!(read.text().as_deref(), Some("1"));
    }

    #[tokio::test]
    async fn device_changes_reach_imap_without_echo() {
        let env = env().await;
        let a = env.mail.server().append("INBOX", now(), 0, &message("a"));
        let b = env.mail.server().append("INBOX", now(), 0, &message("b"));
        run(&env, "0", vec![]).await;
        run(&env, "1", vec![]).await;

        let change = Element::new(s::PAGE, s::CHANGE)
            .with(t(s::SERVER_ID, &a.to_string()))
            .with(
                Element::new(s::PAGE, s::DATA)
                    .with(Element::new(em::PAGE, em::READ).with("1"))
                    .with(
                        Element::new(em::PAGE, em::FLAG)
                            .with(Element::new(em::PAGE, em::FLAG_STATUS).with("2")),
                    ),
            );
        let delete = Element::new(s::PAGE, s::DELETE).with(t(s::SERVER_ID, &b.to_string()));
        let bogus = Element::new(s::PAGE, s::DELETE).with(t(s::SERVER_ID, "999"));
        let cmds = Element::new(s::PAGE, s::COMMANDS)
            .with(change)
            .with(delete)
            .with(bogus);
        let r = run(&env, "2", vec![cmds]).await;
        assert_eq!(r.key, "3");
        assert_eq!(
            r.responses,
            [(s::DELETE, "999".to_owned())],
            "only failures get a response"
        );
        {
            let srv = env.mail.server();
            let flags = srv.folders["INBOX"].messages[&a].flags;
            assert!(flags.has(Flags::SEEN | Flags::FLAGGED));
            assert!(!srv.folders["INBOX"].messages.contains_key(&b));
            assert_eq!(
                srv.folders["Trash"].messages.len(),
                1,
                "deleted mail goes to Trash"
            );
        }
        // The device's own changes are not sent back.
        let r = run(&env, "3", vec![]).await;
        assert!(r.commands.is_empty(), "{:?}", r.commands);

        // Fetch returns the full item in Responses; Add from the device is refused.
        let fetch = Element::new(s::PAGE, s::FETCH).with(t(s::SERVER_ID, &a.to_string()));
        let add = Element::new(s::PAGE, s::ADD).with(t(s::CLIENT_ID, "c1"));
        let r = run(
            &env,
            "3",
            vec![Element::new(s::PAGE, s::COMMANDS).with(fetch).with(add)],
        )
        .await;
        assert_eq!(
            r.responses,
            [(s::FETCH, a.to_string()), (s::ADD, "c1".to_owned())]
        );
    }

    #[tokio::test]
    async fn bad_keys_folders_and_requests() {
        let env = env().await;
        let r = run(&env, "5", vec![]).await;
        assert_eq!((r.status.as_str(), r.key.as_str()), ("3", "5"));

        let doc = sync(&env, Some(request("0", "4242", vec![]))).await;
        let c = doc
            .child(s::PAGE, s::COLLECTIONS)
            .unwrap()
            .child(s::PAGE, s::COLLECTION)
            .unwrap();
        assert_eq!(
            c.child(s::PAGE, s::STATUS).unwrap().text().as_deref(),
            Some("12")
        );

        let fresh = super::tests::env().await;
        let doc = sync(&fresh, None).await;
        assert_eq!(
            doc.child(s::PAGE, s::STATUS).unwrap().text().as_deref(),
            Some("13"),
            "empty Sync without a cached request"
        );

        // UIDVALIDITY changes force a resync.
        env.mail.server().append("INBOX", now(), 0, &message("a"));
        run(&env, "0", vec![]).await;
        run(&env, "1", vec![]).await;
        env.mail.server().folders.get_mut("INBOX").unwrap().validity = 2;
        env.mail.server().append("INBOX", now(), 0, &message("b"));
        let r = run(&env, "2", vec![]).await;
        assert_eq!(r.status, "3");

        // IMAP down: server error, key unchanged.
        env.mail.server().down = true;
        run(&env, "0", vec![]).await;
        let r = run(&env, "1", vec![]).await;
        assert_eq!((r.status.as_str(), r.key.as_str()), ("5", "1"));
    }

    /// A Sync request with a heartbeat (seconds) on the INBOX.
    fn heartbeat_request(env: &Env, key: &str, heartbeat: &str) -> Element {
        let mut r = request(key, &env.inbox, vec![]);
        r = r.with(t(s::HEARTBEAT_INTERVAL, heartbeat));
        r
    }

    fn top_status(doc: &Element) -> Option<String> {
        doc.child(s::PAGE, s::STATUS).and_then(Element::text)
    }

    #[tokio::test]
    async fn empty_sync_repeats_the_cached_request_with_new_keys() {
        let env = env().await;
        env.mail.server().append("INBOX", now(), 0, &message("a"));
        run(&env, "0", vec![]).await;
        let r = run(&env, "1", vec![]).await;
        assert_eq!((r.key.as_str(), r.commands.len()), ("2", 1));
        env.mail.server().append("INBOX", now(), 0, &message("b"));
        let doc = sync(&env, None).await;
        let c = doc
            .child(s::PAGE, s::COLLECTIONS)
            .and_then(|c| c.child(s::PAGE, s::COLLECTION))
            .unwrap();
        assert_eq!(
            c.child(s::PAGE, s::SYNC_KEY)
                .and_then(Element::text)
                .as_deref(),
            Some("3")
        );
        assert_eq!(c.child(s::PAGE, s::COMMANDS).unwrap().elements().count(), 1);
    }

    #[tokio::test]
    async fn heartbeat_sync_waits_for_changes() {
        let env = std::sync::Arc::new(env().await);
        run(&env, "0", vec![]).await;
        run(&env, "1", vec![]).await;
        let mail = env.mail.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            mail.server().append("INBOX", now(), 0, &message("late"));
        });
        let start = std::time::Instant::now();
        let doc = sync(&env, Some(heartbeat_request(&env, "1", "600"))).await;
        assert!(start.elapsed() >= std::time::Duration::from_millis(40));
        let c = doc
            .child(s::PAGE, s::COLLECTIONS)
            .and_then(|c| c.child(s::PAGE, s::COLLECTION))
            .unwrap();
        assert_eq!(c.child(s::PAGE, s::COMMANDS).unwrap().elements().count(), 1);
    }

    #[tokio::test]
    async fn heartbeat_sync_without_changes_is_empty() {
        let env = env().await;
        run(&env, "0", vec![]).await;
        run(&env, "1", vec![]).await;
        let r = reply(&env, Some(heartbeat_request(&env, "1", "1"))).await;
        assert!(matches!(r, Reply::Empty), "{r:?}");
        // The empty Sync that follows waits again with the cached heartbeat.
        let r = reply(&env, None).await;
        assert!(matches!(r, Reply::Empty), "{r:?}");
    }

    #[tokio::test]
    async fn heartbeat_sync_with_pending_changes_answers_at_once() {
        let env = env().await;
        env.mail.server().append("INBOX", now(), 0, &message("a"));
        run(&env, "0", vec![]).await;
        let doc = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            sync(&env, Some(heartbeat_request(&env, "1", "600"))),
        )
        .await
        .unwrap();
        assert!(top_status(&doc).is_none());
    }

    #[tokio::test]
    async fn heartbeat_out_of_bounds_is_status_14_with_limit() {
        let env = env().await;
        let doc = sync(&env, Some(heartbeat_request(&env, "1", "4000"))).await;
        assert_eq!(top_status(&doc).as_deref(), Some("14"));
        assert_eq!(
            doc.child(s::PAGE, s::LIMIT)
                .and_then(Element::text)
                .as_deref(),
            Some("3540")
        );
        // Wait is in minutes: 60 minutes is above the limit too.
        let r = request("1", &env.inbox, vec![]).with(t(s::WAIT, "60"));
        let doc = sync(&env, Some(r)).await;
        assert_eq!(top_status(&doc).as_deref(), Some("14"));
    }

    #[tokio::test]
    async fn partial_sync_adds_cached_collections() {
        let env = env().await;
        let trash = env
            .state
            .folder_ids("nuno@example.org", vec!["Trash".into()])
            .await
            .unwrap()["Trash"]
            .to_string();
        let two = Element::new(s::PAGE, s::SYNC).with(
            Element::new(s::PAGE, s::COLLECTIONS)
                .with(
                    Element::new(s::PAGE, s::COLLECTION)
                        .with(t(s::SYNC_KEY, "0"))
                        .with(t(s::COLLECTION_ID, &env.inbox)),
                )
                .with(
                    Element::new(s::PAGE, s::COLLECTION)
                        .with(t(s::SYNC_KEY, "0"))
                        .with(t(s::COLLECTION_ID, &trash)),
                ),
        );
        sync(&env, Some(two)).await;
        let partial = request("1", &env.inbox, vec![]).with(Element::new(s::PAGE, s::PARTIAL));
        let doc = sync(&env, Some(partial)).await;
        let ids: Vec<String> = doc
            .child(s::PAGE, s::COLLECTIONS)
            .unwrap()
            .elements()
            .filter_map(|c| c.child(s::PAGE, s::COLLECTION_ID).and_then(Element::text))
            .collect();
        assert_eq!(ids, [env.inbox.clone(), trash]);
    }

    #[tokio::test]
    async fn repeated_key_finds_and_skips_the_broken_message() {
        let env = env().await;
        let a = env.mail.server().append("INBOX", now(), 0, &message("a"));
        let b = env.mail.server().append("INBOX", now(), 0, &message("b"));
        let broken = env
            .mail
            .server()
            .append("INBOX", now(), 0, &message("broken"));
        let win = || vec![t(s::WINDOW_SIZE, "10")];
        run(&env, "0", win()).await;
        let r = run(&env, "1", win()).await;
        assert_eq!(r.commands.len(), 3);
        // The device fails on the batch and asks with key 1 again: one by one.
        let r = run(&env, "1", win()).await;
        assert_eq!(ids(&r.commands, s::ADD), [broken.to_string()]);
        assert!(r.more);
        let r = run(&env, "1", win()).await;
        assert_eq!(ids(&r.commands, s::ADD), [broken.to_string()]);
        // Third time on the same item: it is skipped, the next one is sent.
        let r = run(&env, "1", win()).await;
        assert_eq!(ids(&r.commands, s::ADD), [b.to_string()]);
        // The device moves on; the rest comes normally.
        let r = run(&env, &r.key, win()).await;
        assert_eq!(ids(&r.commands, s::ADD), [a.to_string()]);
        let r = run(&env, &r.key, win()).await;
        assert_eq!(r.commands.len(), 0);
        // A flag change on the skipped message is not sent either.
        env.mail
            .server()
            .folders
            .get_mut("INBOX")
            .unwrap()
            .messages
            .get_mut(&broken)
            .unwrap()
            .flags = Flags(Flags::SEEN);
        let r = run(&env, &r.key, win()).await;
        assert_eq!(r.commands.len(), 0);
    }
}
