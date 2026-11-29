//! Loop detection: devices that get stuck repeating the same request.
//!
//! Ported from Z-Push 2.7.7 `lib/core/loopdetection.php`. Z-Push keeps this
//! data in shared memory; here it lives in memory too, and is lost on
//! restart, which only means a stuck device is detected again.
//!
//! Two kinds of loops are caught:
//!
//! - **Message loops** (`Detect`, `IgnoreNextMessage`): a device that
//!   cannot store an item (a broken message makes some phones fail the
//!   whole batch) asks again with the same SyncKey, forever. When the same
//!   key comes back after items were sent, the window is first cut to 25
//!   (if it was above 40), then items go one by one. The item that is
//!   re-requested three times in one-by-one mode is skipped for good, and
//!   the sync moves on.
//! - **Process loops** (`ProcessLoopDetectionIsHierarchySyncAdvised`,
//!   `ProcessLoopDetectionIsHierarchyResyncRequired`): Ping keeps reporting
//!   a folder that the device never syncs, or Sync keeps failing on a
//!   folder despite FolderSync. Ping then asks for FolderSync (Status 7),
//!   and FolderSync asks for a full resync (Status 9).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustsync_eas::Command;

use crate::state::DeviceKey;

/// How far back the process checks look (Z-Push: 600 seconds).
const LOOKBACK: Duration = Duration::from_secs(600);
/// Requests remembered per device for the process checks.
const MAX_ACTIVITY: usize = 64;
/// Above this many tracked collections, idle ones are dropped.
const MAX_TRACKED: usize = 50_000;
/// A collection idle this long is forgotten when the table is full.
const IDLE: Duration = Duration::from_secs(24 * 3600);

/// The "folder" key under which FolderSync records its status.
pub const HIERARCHY: &str = "hierarchy";

/// FolderSync Status 9: the device must start the hierarchy over.
const FOLDERSYNC_INVALID_KEY: &str = "9";

/// What the window of a Sync must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// No loop: the requested window.
    Normal,
    /// A possible loop with a big window: at most this many items.
    Limit(usize),
    /// Loop mode: one item at a time; plus one if an item will be skipped.
    OneByOne {
        /// An item is about to be skipped.
        skipping: bool,
    },
}

/// Message-loop data of one collection (Z-Push's per-folder array).
#[derive(Debug, Clone, Default)]
struct LoopData {
    /// Last request key seen.
    count: u64,
    /// Changes that were pending on that request.
    queued: usize,
    /// Repetitions in loop mode.
    loopcount: Option<u32>,
    /// The key beyond which the loop is resolved.
    max_count: Option<u64>,
    /// The item sent in the last one-by-one round.
    potential: Option<u32>,
    /// The item that was skipped.
    ignored: Option<u32>,
    /// Window was cut before entering loop mode.
    window_limit: Option<usize>,
    /// The item to skip when it comes up next.
    ignore_next: Option<u32>,
    /// The device restarted the collection (SyncKey 0).
    new_chain: bool,
    touched: Option<Instant>,
}

impl LoopData {
    fn clear_loop(&mut self) {
        self.loopcount = None;
        self.ignored = None;
        self.max_count = None;
        self.potential = None;
        self.window_limit = None;
    }
}

/// One request in a device's recent activity.
#[derive(Debug, Clone)]
struct Activity {
    at: Instant,
    command: Command,
    /// (folder id or [`HIERARCHY`], status) pairs.
    statuses: Vec<(String, String)>,
}

/// Loop detection for all devices.
#[derive(Default)]
pub struct LoopDetector {
    collections: Mutex<HashMap<(DeviceKey, String), LoopData>>,
    activity: Mutex<HashMap<DeviceKey, VecDeque<Activity>>>,
}

impl LoopDetector {
    /// Creates an empty detector.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn collections(&self) -> std::sync::MutexGuard<'_, HashMap<(DeviceKey, String), LoopData>> {
        self.collections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn activity(&self) -> std::sync::MutexGuard<'_, HashMap<DeviceKey, VecDeque<Activity>>> {
        self.activity.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The device sent SyncKey 0 for a collection.
    pub fn restart(&self, device: &DeviceKey, collection: &str) {
        if let Some(d) = self
            .collections()
            .get_mut(&(device.clone(), collection.to_owned()))
        {
            d.new_chain = true;
        }
    }

    /// Ported from Z-Push `LoopDetection::Detect`: called for every Sync of
    /// a collection with the request key, the window and the number of
    /// pending changes.
    #[allow(clippy::too_many_lines)]
    pub fn detect(
        &self,
        device: &DeviceKey,
        collection: &str,
        counter: u64,
        max_items: usize,
        queued: usize,
    ) -> Window {
        let mut map = self.collections();
        let now = Instant::now();
        if map.len() >= MAX_TRACKED {
            map.retain(|_, d| d.touched.is_some_and(|t| now.duration_since(t) < IDLE));
        }
        let cur = map
            .entry((device.clone(), collection.to_owned()))
            .or_insert_with(|| LoopData {
                count: counter.saturating_sub(1),
                queued,
                ..LoopData::default()
            });
        cur.touched = Some(now);
        cur.ignore_next = None;
        let mut looping = false;

        // The device started the collection over (Z-Push: the UUID changed).
        if cur.new_chain {
            cur.new_chain = false;
            // Some devices (iPhones) restart after a broken item was sent
            // several times: stay in loop mode.
            let resolving = cur.max_count.is_some_and(|m| cur.count + 1 < m);
            if cur.queued > 0 && (resolving || counter == 1) {
                looping = true;
                cur.queued = queued;
            } else {
                cur.queued = 0;
            }
            cur.count = counter;
            cur.clear_loop();
        }

        if cur.count < counter {
            // Case 1: normal progress, or progress while resolving a loop.
            cur.count = counter;
            cur.queued = queued;
            if let Some(max) = cur.max_count {
                if cur.ignored.is_none() && counter < max {
                    // 1.2.1: broken item not found yet, stay in loop mode.
                    cur.loopcount = Some(1);
                    looping = true;
                } else {
                    // 1.2.2: past the broken item, back to normal.
                    cur.clear_loop();
                }
            }
        } else if cur.count == counter && cur.queued == 0 && queued > 0 {
            // Case 2: same key, but now there is something to send.
            cur.queued = queued;
        } else if cur.count == counter && cur.queued > 0 {
            // Case 3: the same key again after items were sent: a loop.
            match cur.loopcount {
                None => {
                    if max_items > 40 && cur.window_limit.is_none() {
                        // 3.0: a big window; try a smaller one first.
                        cur.window_limit = Some(25);
                        tracing::info!(user = %device.user, device_id = %device.device_id,
                            collection, "possible sync loop: window cut to 25");
                        return Window::Limit(25);
                    }
                    // 3.1: enter loop mode.
                    let items = cur.window_limit.take().unwrap_or(max_items);
                    cur.loopcount = Some(1);
                    cur.max_count = Some(counter + items.min(queued) as u64);
                    looping = true;
                    tracing::warn!(user = %device.user, device_id = %device.device_id,
                        collection, sync_key = counter, "sync loop: sending items one by one");
                }
                Some(_) if queued == 0 => {
                    // 3.2: the changes are gone.
                    cur.queued = 0;
                    cur.clear_loop();
                }
                Some(n) => {
                    // 3.3: still looping on the same item.
                    let n = n + 1;
                    cur.loopcount = Some(n);
                    if n >= 3
                        && let Some(p) = cur.potential
                    {
                        // 3.3.1: this is the broken item.
                        cur.ignore_next = Some(p);
                    }
                    cur.max_count = Some(counter + max_items.min(queued) as u64);
                    looping = true;
                }
            }
        }

        if looping {
            Window::OneByOne {
                skipping: cur.ignore_next.is_some(),
            }
        } else {
            Window::Normal
        }
    }

    /// Ported from Z-Push `LoopDetection::IgnoreNextMessage`: called for
    /// every item about to be sent. Returns `true` if the item is the
    /// broken one and must be skipped.
    pub fn skip_item(&self, device: &DeviceKey, collection: &str, uid: u32) -> bool {
        let mut map = self.collections();
        let Some(cur) = map.get_mut(&(device.clone(), collection.to_owned())) else {
            return false;
        };
        if cur.ignore_next == Some(uid) {
            cur.ignore_next = None;
            cur.ignored = Some(uid);
            tracing::warn!(user = %device.user, device_id = %device.device_id,
                collection, uid, "skipping an item the device keeps failing on");
            return true;
        }
        if cur.loopcount.is_some() {
            if cur.ignore_next.is_some() {
                // This should have been the broken one, but is not.
                cur.loopcount = Some(1);
                cur.ignore_next = None;
            }
            cur.potential = Some(uid);
        }
        false
    }

    /// Records the per-folder statuses of a finished request.
    pub fn record(&self, device: &DeviceKey, command: Command, statuses: Vec<(String, String)>) {
        let now = Instant::now();
        let mut all = self.activity();
        let list = all.entry(device.clone()).or_default();
        while list
            .front()
            .is_some_and(|a| now.duration_since(a.at) > LOOKBACK)
            || list.len() >= MAX_ACTIVITY
        {
            list.pop_front();
        }
        list.push_back(Activity {
            at: now,
            command,
            statuses,
        });
    }

    fn recent(&self, device: &DeviceKey) -> Vec<Activity> {
        let now = Instant::now();
        self.activity().get(device).map_or_else(Vec::new, |l| {
            l.iter()
                .filter(|a| now.duration_since(a.at) <= LOOKBACK)
                .cloned()
                .collect()
        })
    }

    /// Ported from `ProcessLoopDetectionIsHierarchySyncAdvised`: Ping keeps
    /// reporting a folder (3 times in 10 minutes) that Sync never asks for,
    /// or that Sync keeps answering with Status 12.
    #[must_use]
    pub fn hierarchy_sync_advised(&self, device: &DeviceKey) -> bool {
        let mut folders: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for a in self.recent(device) {
            for (folder, status) in &a.statuses {
                let (pings, syncs, sync_12) = folders.entry(folder.clone()).or_default();
                match a.command {
                    Command::Ping if status == "2" => *pings += 1,
                    Command::Sync => {
                        *syncs += 1;
                        if status == "12" {
                            *sync_12 += 1;
                        }
                    }
                    _ => {}
                }
            }
        }
        folders.iter().any(|(folder, (pings, syncs, sync_12))| {
            let advised = *pings >= 3 && (*syncs == 0 || *sync_12 > 3);
            if advised {
                tracing::info!(user = %device.user, device_id = %device.device_id,
                    folder, "Ping/Sync loop: asking for FolderSync");
            }
            advised
        })
    }

    /// Ported from `ProcessLoopDetectionIsHierarchyResyncRequired`: a folder
    /// failed in Sync or Ping more than once, with a FolderSync in between
    /// that did not fix it. FolderSync then asks for a full resync.
    #[must_use]
    pub fn hierarchy_resync_required(&self, device: &DeviceKey) -> bool {
        let mut failed: HashMap<String, usize> = HashMap::new();
        let mut seen_foldersync = false;
        for a in self.recent(device) {
            match a.command {
                Command::Sync | Command::Ping => {
                    for (folder, status) in &a.statuses {
                        let ok = matches!(
                            (a.command, status.as_str()),
                            (Command::Ping, "2") | (Command::Sync, "1")
                        );
                        if !ok {
                            *failed.entry(folder.clone()).or_default() += 1;
                        }
                    }
                }
                Command::FolderSync if !failed.is_empty() => {
                    let full_resync = a
                        .statuses
                        .iter()
                        .any(|(f, s)| f == HIERARCHY && s == FOLDERSYNC_INVALID_KEY);
                    if full_resync {
                        failed.clear();
                    } else {
                        seen_foldersync = true;
                    }
                }
                _ => {}
            }
        }
        let required = seen_foldersync && failed.values().any(|n| *n > 1);
        if required {
            tracing::info!(user = %device.user, device_id = %device.device_id,
                "Sync/FolderSync loop: asking for a full folder resync");
        }
        required
    }
}

#[cfg(test)]
mod tests {
    use rustsync_eas::Command;

    use super::{HIERARCHY, LoopDetector, Window};
    use crate::state::DeviceKey;

    fn dev() -> DeviceKey {
        DeviceKey {
            user: "u".into(),
            device_id: "d".into(),
        }
    }

    #[test]
    fn progress_is_not_a_loop() {
        let l = LoopDetector::new();
        assert_eq!(l.detect(&dev(), "1", 1, 100, 10), Window::Normal);
        assert_eq!(l.detect(&dev(), "1", 2, 100, 3), Window::Normal);
        assert_eq!(l.detect(&dev(), "1", 3, 100, 0), Window::Normal);
        // The same key with nothing sent before is no loop either.
        assert_eq!(l.detect(&dev(), "1", 3, 100, 0), Window::Normal);
    }

    #[test]
    fn repeated_key_cuts_window_then_goes_one_by_one_then_skips() {
        let l = LoopDetector::new();
        let d = dev();
        assert_eq!(l.detect(&d, "1", 5, 100, 10), Window::Normal);
        // Same key again after 10 items were offered.
        assert_eq!(l.detect(&d, "1", 5, 100, 10), Window::Limit(25));
        assert_eq!(
            l.detect(&d, "1", 5, 25, 10),
            Window::OneByOne { skipping: false }
        );
        assert!(!l.skip_item(&d, "1", 42));
        // The device fails on item 42 again and again.
        assert_eq!(
            l.detect(&d, "1", 5, 25, 10),
            Window::OneByOne { skipping: false }
        );
        assert!(!l.skip_item(&d, "1", 42));
        assert_eq!(
            l.detect(&d, "1", 5, 25, 10),
            Window::OneByOne { skipping: true }
        );
        assert!(l.skip_item(&d, "1", 42), "the broken item is skipped");
        assert!(!l.skip_item(&d, "1", 43));
        // The device accepts the next key: loop resolved after max_count.
        assert_eq!(l.detect(&d, "1", 6, 25, 9), Window::Normal);
    }

    #[test]
    fn small_window_goes_straight_to_one_by_one() {
        let l = LoopDetector::new();
        let d = dev();
        l.detect(&d, "1", 2, 10, 4);
        assert_eq!(
            l.detect(&d, "1", 2, 10, 4),
            Window::OneByOne { skipping: false }
        );
        // Progress while resolving stays one by one until max_count.
        assert!(!l.skip_item(&d, "1", 7));
        assert_eq!(
            l.detect(&d, "1", 3, 10, 3),
            Window::OneByOne { skipping: false }
        );
    }

    #[test]
    fn restart_after_failures_stays_in_loop_mode() {
        let l = LoopDetector::new();
        let d = dev();
        l.detect(&d, "1", 4, 10, 4);
        l.detect(&d, "1", 4, 10, 4);
        l.restart(&d, "1");
        assert_eq!(
            l.detect(&d, "1", 1, 10, 4),
            Window::OneByOne { skipping: false }
        );
    }

    #[test]
    fn ping_reporting_an_unsynced_folder_advises_foldersync() {
        let l = LoopDetector::new();
        let d = dev();
        for _ in 0..2 {
            l.record(&d, Command::Ping, vec![("7".into(), "2".into())]);
        }
        assert!(!l.hierarchy_sync_advised(&d));
        l.record(&d, Command::Ping, vec![("7".into(), "2".into())]);
        assert!(l.hierarchy_sync_advised(&d));
        // Once Sync asks for the folder, it is fine.
        l.record(&d, Command::Sync, vec![("7".into(), "1".into())]);
        assert!(!l.hierarchy_sync_advised(&d));
    }

    #[test]
    fn failing_sync_around_foldersync_requires_resync() {
        let l = LoopDetector::new();
        let d = dev();
        l.record(&d, Command::Sync, vec![("7".into(), "12".into())]);
        l.record(
            &d,
            Command::FolderSync,
            vec![(HIERARCHY.into(), "1".into())],
        );
        assert!(!l.hierarchy_resync_required(&d));
        l.record(&d, Command::Sync, vec![("7".into(), "12".into())]);
        assert!(l.hierarchy_resync_required(&d));
        // After a full resync was requested, counting starts over.
        l.record(
            &d,
            Command::FolderSync,
            vec![(HIERARCHY.into(), "9".into())],
        );
        assert!(!l.hierarchy_resync_required(&d));
    }
}
