//! Waiting for mailbox changes: the engine behind Ping and long-poll Sync.
//!
//! Ported in spirit from Z-Push 2.7.7 `lib/core/synccollections.php`
//! (`CheckForChanges`) and `lib/core/pingtracking.php`:
//!
//! - Before waiting, every watched collection is checked once. A collection
//!   the device has never synced counts as changed, so the device syncs it.
//! - A newer Ping from the same device ends the older one, which answers as
//!   if its heartbeat had expired (Z-Push `OBSOLETE_CONNECTION`).
//! - A created, deleted or renamed mailbox ends the wait with "hierarchy
//!   changed" (Z-Push `HIERARCHY_CHANGED`).
//!
//! Unlike Z-Push, which polls every 30 seconds, the wait is event driven:
//! one IMAP connection per waiting device listens with NOTIFY (see
//! [`crate::imap::MailWatch`]). A change is only reported when a Sync would
//! really send something, so a flag nobody syncs (`\Answered`) or the
//! device's own change does not wake the phone.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;

use crate::config::PushConfig;
use crate::handlers::sync::{CollectionState, cutoff, pending};
use crate::handlers::{Backends, Context, HandlerError};
use crate::imap::{ImapError, MailSession, MailWatch, MailboxStat, WatchEvent};
use crate::loopdetect::LoopDetector;
use crate::state::DeviceKey;

/// Longest pause between reconnect attempts after the IMAP connection broke.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// The devices that are waiting, so that a newer request can end an older
/// one and shutdown can end them all.
pub struct Push {
    /// Heartbeat and folder limits.
    pub config: PushConfig,
    /// Loop detection (in memory, per device).
    pub loops: LoopDetector,
    waiting: Mutex<HashMap<DeviceKey, (u64, Arc<Notify>)>>,
    next_id: AtomicU64,
    shutting_down: AtomicBool,
}

impl Push {
    /// Creates the registry.
    #[must_use]
    pub fn new(config: PushConfig) -> Self {
        Self {
            config,
            loops: LoopDetector::new(),
            waiting: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
        }
    }

    fn waiting(&self) -> std::sync::MutexGuard<'_, HashMap<DeviceKey, (u64, Arc<Notify>)>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers a wait for `device`, ending the device's previous wait.
    #[must_use]
    pub fn register(&self, device: &DeviceKey) -> Registration<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let notify = Arc::new(Notify::new());
        if self.shutting_down.load(Ordering::SeqCst) {
            notify.notify_one();
        }
        let old = self
            .waiting()
            .insert(device.clone(), (id, Arc::clone(&notify)));
        if let Some((_, old)) = old {
            tracing::debug!(user = %device.user, device_id = %device.device_id,
                "newer request ends the waiting one");
            old.notify_one();
        }
        Registration {
            push: self,
            device: device.clone(),
            id,
            notify,
        }
    }

    /// Ends every wait (on shutdown) and every wait registered from now on.
    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        for (_, notify) in self.waiting().values() {
            notify.notify_one();
        }
    }

    /// Number of devices waiting right now.
    #[must_use]
    pub fn waiting_count(&self) -> usize {
        self.waiting().len()
    }
}

/// One waiting request. Dropping it unregisters it.
pub struct Registration<'a> {
    push: &'a Push,
    device: DeviceKey,
    id: u64,
    notify: Arc<Notify>,
}

impl Registration<'_> {
    /// Resolves when a newer request or shutdown ends this wait.
    pub async fn interrupted(&self) {
        self.notify.notified().await;
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut waiting = self.push.waiting();
        if waiting
            .get(&self.device)
            .is_some_and(|(id, _)| *id == self.id)
        {
            waiting.remove(&self.device);
        }
    }
}

/// A collection to watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Watched {
    /// The device's collection (folder) id.
    pub collection_id: String,
    /// The IMAP mailbox behind it (raw name).
    pub mailbox: String,
}

/// How a wait ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// These collections have changes (in request order).
    Changed(Vec<String>),
    /// The time ran out without changes.
    Expired,
    /// A newer request or shutdown ended the wait.
    Interrupted,
    /// The folder hierarchy changed: the device must run FolderSync.
    Hierarchy,
    /// The mail server could not be reached at the start.
    Failed,
}

/// Waits until one of `folders` has changes, for at most `lifetime`.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn wait_for_changes(
    ctx: &Context,
    backends: Backends<'_>,
    folders: &[Watched],
    lifetime: Duration,
    registration: &Registration<'_>,
) -> Result<Outcome, HandlerError> {
    let deadline = Instant::now() + lifetime;
    let interrupted = registration.interrupted();
    tokio::pin!(interrupted);
    let mut backoff = Duration::from_secs(2);
    let mut first = true;
    loop {
        let attempt = tokio::select! {
            r = watch_once(ctx, backends, folders, deadline) => r,
            () = &mut interrupted => return Ok(Outcome::Interrupted),
        };
        match attempt {
            Ok(outcome) => return Ok(outcome),
            Err(Failure::State(e)) => return Err(e.into()),
            Err(Failure::Imap(e)) => {
                tracing::warn!(user = %ctx.device.user, device_id = %ctx.device.device_id,
                    "push: IMAP: {e}");
                if first {
                    return Ok(Outcome::Failed);
                }
            }
        }
        first = false;
        // The connection broke mid-wait (Dovecot restarted?): try again
        // until the heartbeat ends. Changes in between are caught by the
        // initial check of the next attempt.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Outcome::Expired);
        }
        tokio::select! {
            () = tokio::time::sleep(backoff.min(left)) => {}
            () = &mut interrupted => return Ok(Outcome::Interrupted),
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

enum Failure {
    Imap(ImapError),
    State(crate::state::StateError),
}

impl From<ImapError> for Failure {
    fn from(e: ImapError) -> Self {
        Self::Imap(e)
    }
}

impl From<crate::state::StateError> for Failure {
    fn from(e: crate::state::StateError) -> Self {
        Self::State(e)
    }
}

/// One connection's worth of waiting.
async fn watch_once(
    ctx: &Context,
    backends: Backends<'_>,
    folders: &[Watched],
    deadline: Instant,
) -> Result<Outcome, Failure> {
    let c = &ctx.credentials;
    let mut watch = backends.mail.watch(&c.user, &c.password).await?;
    let result = watch_on(ctx, backends, folders, deadline, watch.as_mut()).await;
    if !matches!(result, Err(Failure::Imap(_))) {
        let _ = tokio::time::timeout(Duration::from_secs(5), watch.logout()).await;
    }
    result
}

async fn watch_on(
    ctx: &Context,
    backends: Backends<'_>,
    folders: &[Watched],
    deadline: Instant,
    watch: &mut dyn MailWatch,
) -> Result<Outcome, Failure> {
    // Check everything once: changes may have arrived before this request.
    let mut verified: HashMap<String, MailboxStat> = HashMap::new();
    let mut changed = Vec::new();
    for f in folders {
        match check(ctx, backends, watch.session()?, f).await? {
            Check::Changed => changed.push(f.collection_id.clone()),
            Check::Gone => return Ok(Outcome::Hierarchy),
            Check::Unchanged(stat) => {
                verified.insert(f.mailbox.clone(), stat);
            }
        }
    }
    if !changed.is_empty() {
        return Ok(Outcome::Changed(changed));
    }
    if verified.is_empty() {
        // Nothing to watch (Z-Push: "policies only"): wait out the time.
        tokio::time::sleep_until(deadline).await;
        return Ok(Outcome::Expired);
    }

    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Outcome::Expired);
        }
        match watch.wait(&verified, left).await? {
            WatchEvent::Timeout => {}
            WatchEvent::Hierarchy => return Ok(Outcome::Hierarchy),
            WatchEvent::Changed(mailboxes) => {
                for f in folders.iter().filter(|f| mailboxes.contains(&f.mailbox)) {
                    match check(ctx, backends, watch.session()?, f).await? {
                        Check::Changed => changed.push(f.collection_id.clone()),
                        Check::Gone => return Ok(Outcome::Hierarchy),
                        Check::Unchanged(stat) => {
                            verified.insert(f.mailbox.clone(), stat);
                        }
                    }
                }
                if !changed.is_empty() {
                    return Ok(Outcome::Changed(changed));
                }
            }
        }
    }
}

enum Check {
    /// A Sync would send something.
    Changed,
    /// Nothing to send; the mailbox stat read before checking.
    Unchanged(MailboxStat),
    /// The mailbox no longer exists.
    Gone,
}

/// Whether a Sync of `f` with the device's newest key would send anything.
async fn check(
    ctx: &Context,
    backends: Backends<'_>,
    session: &mut dyn MailSession,
    f: &Watched,
) -> Result<Check, Failure> {
    let Some((_, st)) = backends
        .state
        .latest_collection::<CollectionState>(&ctx.device, &f.collection_id)
        .await?
    else {
        // Never synced: make the device sync it (Z-Push "fake changes").
        return Ok(Check::Changed);
    };
    let now = match session.status(&f.mailbox).await {
        Ok(s) => s,
        Err(ImapError::Imap(async_imap::error::Error::No(_))) => return Ok(Check::Gone),
        Err(e) => return Err(e.into()),
    };
    if st.stat.is_some_and(|before| before.unchanged(&now)) {
        return Ok(Check::Unchanged(now));
    }
    let fs = session
        .folder_state(&f.mailbox, cutoff(st.options.filter_type))
        .await?;
    if st.uid_validity != 0 && st.uid_validity != fs.uid_validity {
        // The Sync will answer "invalid key" and the device starts over.
        return Ok(Check::Changed);
    }
    if pending(&st, &fs).is_empty() {
        Ok(Check::Unchanged(now))
    } else {
        Ok(Check::Changed)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Duration;

    use super::Push;
    use crate::config::PushConfig;
    use crate::state::DeviceKey;

    fn device(id: &str) -> DeviceKey {
        DeviceKey {
            user: "nuno@example.org".into(),
            device_id: id.into(),
        }
    }

    #[tokio::test]
    async fn newer_registration_interrupts_older() {
        let push = Push::new(PushConfig::default());
        let old = push.register(&device("a"));
        let other = push.register(&device("b"));
        let new = push.register(&device("a"));
        tokio::time::timeout(Duration::from_secs(1), old.interrupted())
            .await
            .unwrap();
        drop(old);
        // Dropping the old one must not unregister the new one.
        assert_eq!(push.waiting_count(), 2);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), new.interrupted())
                .await
                .is_err()
        );
        drop((new, other));
        assert_eq!(push.waiting_count(), 0);
    }

    #[tokio::test]
    async fn shutdown_interrupts_all() {
        let push = Push::new(PushConfig::default());
        let a = push.register(&device("a"));
        push.shutdown();
        tokio::time::timeout(Duration::from_secs(1), a.interrupted())
            .await
            .unwrap();
        let late = push.register(&device("b"));
        tokio::time::timeout(Duration::from_secs(1), late.interrupted())
            .await
            .unwrap();
    }
}
