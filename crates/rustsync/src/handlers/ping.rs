//! Ping (MS-ASCMD 2.2.1.13): the device waits for changes.
//!
//! Ported from Z-Push 2.7.7 `lib/request/ping.php`:
//!
//! - The request names the heartbeat (seconds) and the folders to watch.
//!   Both are remembered per device, and an empty Ping reuses them.
//! - Status 1: the heartbeat expired without changes. Status 2: changes,
//!   with the changed folders listed. Status 3: the parameters are missing
//!   (an empty Ping before any full one). Status 4: malformed request.
//!   Status 5: heartbeat out of bounds, with the bound to use. Status 6: too
//!   many folders, with the limit. Status 7: run FolderSync first. Status 8:
//!   server error.
//! - A folder the device has not synced yet is reported as changed at once,
//!   so the device syncs it; an unknown folder id asks for FolderSync.
//! - Mail folders of other classes than Email are ignored (Z-Push ignores
//!   classes that do not match too); address books, calendars and task
//!   lists are polled every `[dav] poll_interval`.
//! - A newer Ping from the device ends the older one with Status 1.
//!
//! The bounds are configurable (`[push]`, default 60 to 3540 seconds, as
//! Exchange); Z-Push has them unset by default.

use std::time::Duration;

use rustsync_eas::Command;
use rustsync_eas::codepage::ping as p;
use rustsync_wbxml::Element;
use serde::{Deserialize, Serialize};

use super::{Backends, Context, HandlerError, Reply};
use crate::hierarchy::Target;
use crate::loopdetect::HIERARCHY;
use crate::push::{self, Outcome, Watched};

/// Ping `Status` values (MS-ASCMD 2.2.3.177.11).
mod status {
    pub const EXPIRED: &str = "1";
    pub const CHANGES: &str = "2";
    pub const MISSING_PARAMETERS: &str = "3";
    pub const SYNTAX_ERROR: &str = "4";
    pub const HEARTBEAT_OUT_OF_BOUNDS: &str = "5";
    pub const TOO_MANY_FOLDERS: &str = "6";
    pub const FOLDER_SYNC_REQUIRED: &str = "7";
    pub const SERVER_ERROR: &str = "8";
}

/// Key of the remembered parameters in the device data table.
const STATE_KIND: &str = "ping";

/// The parameters of the last full Ping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingParams {
    /// Heartbeat in seconds.
    #[serde(rename = "h")]
    pub heartbeat: Option<u32>,
    /// Folders to watch.
    #[serde(rename = "f")]
    pub folders: Vec<PingFolder>,
}

/// One folder of a Ping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingFolder {
    /// Folder (collection) id.
    #[serde(rename = "i")]
    pub id: String,
    /// Class, e.g. `Email`.
    #[serde(rename = "c")]
    pub class: String,
}

/// What the request body carried.
#[derive(Debug, Default, PartialEq, Eq)]
struct Request {
    heartbeat: Option<u32>,
    folders: Option<Vec<PingFolder>>,
}

/// Handles a Ping request.
///
/// # Errors
///
/// Returns [`HandlerError::State`] if the state store fails.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let request = match body.map(parse) {
        None => None,
        Some(Some(r)) => Some(r),
        Some(None) => return Ok(only(status::SYNTAX_ERROR)),
    };
    let config = &backends.push.config;
    let saved: Option<PingParams> = backends.state.device_data(&ctx.device, STATE_KIND).await?;

    let params = match request {
        Some(r) => {
            if let Some(h) = r.heartbeat
                && !(config.min_heartbeat..=config.max_heartbeat).contains(&h)
            {
                let bound = if h > config.max_heartbeat {
                    config.max_heartbeat
                } else {
                    config.min_heartbeat
                };
                return Ok(Reply::Wbxml(
                    el(p::PING)
                        .with(text(p::STATUS, status::HEARTBEAT_OUT_OF_BOUNDS))
                        .with(text(p::HEARTBEAT_INTERVAL, &bound.to_string())),
                ));
            }
            let mut params = saved.unwrap_or_default();
            if r.heartbeat.is_some() {
                params.heartbeat = r.heartbeat;
            }
            if let Some(f) = r.folders {
                params.folders = f;
            }
            backends
                .state
                .set_device_data(&ctx.device, STATE_KIND, &params)
                .await?;
            params
        }
        None => match saved {
            Some(s) if !s.folders.is_empty() => s,
            _ => return Ok(only(status::MISSING_PARAMETERS)),
        },
    };
    let Some(heartbeat) = params
        .heartbeat
        .filter(|h| (config.min_heartbeat..=config.max_heartbeat).contains(h))
    else {
        return Ok(only(status::MISSING_PARAMETERS));
    };
    if params.folders.is_empty() {
        return Ok(only(status::MISSING_PARAMETERS));
    }
    if params.folders.len() > config.max_folders {
        return Ok(Reply::Wbxml(
            el(p::PING)
                .with(text(p::STATUS, status::TOO_MANY_FOLDERS))
                .with(text(p::MAX_FOLDERS, &config.max_folders.to_string())),
        ));
    }

    let mut watched = Vec::new();
    for f in &params.folders {
        let Some(target) = backends
            .state
            .folder_target(&ctx.device.user, &f.id)
            .await?
        else {
            tracing::info!(user = %ctx.device.user, folder = %f.id, "Ping on unknown folder");
            return Ok(only(status::FOLDER_SYNC_REQUIRED));
        };
        let watch = match &target {
            Target::Mailbox(_) => f.class.eq_ignore_ascii_case("Email"),
            Target::Dav(_) => backends.dav.is_some(),
        };
        if watch {
            watched.push(Watched {
                collection_id: f.id.clone(),
                target,
            });
        }
    }

    // Ported from Z-Push 2.7.7 ping.php / DeviceManager::IsHierarchySyncRequired.
    if backends.push.loops.hierarchy_sync_advised(&ctx.device) {
        backends.push.loops.record(
            &ctx.device,
            Command::Ping,
            vec![(HIERARCHY.into(), status::FOLDER_SYNC_REQUIRED.into())],
        );
        return Ok(only(status::FOLDER_SYNC_REQUIRED));
    }

    let registration = backends.push.register(&ctx.device);
    let lifetime = Duration::from_secs(heartbeat.into());
    tracing::debug!(user = %ctx.device.user, device_id = %ctx.device.device_id,
        heartbeat, folders = watched.len(), "Ping waiting");
    let outcome = push::wait_for_changes(ctx, backends, &watched, lifetime, &registration).await?;
    tracing::debug!(user = %ctx.device.user, device_id = %ctx.device.device_id,
        ?outcome, "Ping done");
    record(backends, ctx, &outcome);
    Ok(reply(outcome))
}

/// Remembers what Ping reported, for loop detection.
fn record(backends: Backends<'_>, ctx: &Context, outcome: &Outcome) {
    let recorded: Vec<(String, String)> = match outcome {
        Outcome::Changed(ids) => ids
            .iter()
            .map(|id| (id.clone(), status::CHANGES.to_owned()))
            .collect(),
        Outcome::Hierarchy => vec![(HIERARCHY.into(), status::FOLDER_SYNC_REQUIRED.into())],
        _ => Vec::new(),
    };
    if !recorded.is_empty() {
        backends
            .push
            .loops
            .record(&ctx.device, Command::Ping, recorded);
    }
}

fn reply(outcome: Outcome) -> Reply {
    match outcome {
        Outcome::Changed(ids) => {
            let mut folders = el(p::FOLDERS);
            for id in &ids {
                folders = folders.with(text(p::FOLDER, id));
            }
            Reply::Wbxml(
                el(p::PING)
                    .with(text(p::STATUS, status::CHANGES))
                    .with(folders),
            )
        }
        Outcome::Expired | Outcome::Interrupted => only(status::EXPIRED),
        Outcome::Hierarchy => only(status::FOLDER_SYNC_REQUIRED),
        Outcome::Failed => only(status::SERVER_ERROR),
    }
}

/// Parses a Ping document; `None` if it is malformed.
fn parse(root: &Element) -> Option<Request> {
    if root.page != p::PAGE || root.tag != p::PING {
        return None;
    }
    let heartbeat = match root.child(p::PAGE, p::HEARTBEAT_INTERVAL) {
        Some(e) => Some(e.text()?.trim().parse::<u32>().ok()?),
        None => None,
    };
    let folders = root.child(p::PAGE, p::FOLDERS).map(|fs| {
        fs.elements()
            .filter(|e| e.page == p::PAGE && e.tag == p::FOLDER)
            .filter_map(|f| {
                let field = |tag| f.child(p::PAGE, tag).and_then(Element::text);
                Some(PingFolder {
                    id: field(p::ID)?.trim().to_owned(),
                    class: field(p::CLASS).unwrap_or_default().trim().to_owned(),
                })
            })
            .collect()
    });
    Some(Request { heartbeat, folders })
}

fn only(code: &str) -> Reply {
    Reply::Wbxml(el(p::PING).with(text(p::STATUS, code)))
}

fn el(tag: u8) -> Element {
    Element::new(p::PAGE, tag)
}

fn text(tag: u8, value: &str) -> Element {
    Element::new(p::PAGE, tag).with(value)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::time::Duration;

    use rustsync_eas::Command;
    use rustsync_eas::codepage::{air_sync as s, ping as p};
    use rustsync_wbxml::Element;

    use super::handle;
    use crate::config::PushConfig;
    use crate::handlers::{Backends, Reply, sync, test_context};
    use crate::imap::fake::FakeMail;
    use crate::push::Push;
    use crate::state::StateStore;

    struct Env {
        state: StateStore,
        mail: FakeMail,
        dav: crate::dav::fake::FakeDav,
        push: Push,
        inbox: String,
        trash: String,
        contacts: String,
        gal: crate::gal::Cache,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let card = crate::hierarchy::dav_key(crate::dav::Kind::Contacts, "/u/contacts/");
        let ids = state
            .folder_ids(
                "nuno@example.org",
                vec!["INBOX".into(), "Trash".into(), card.clone()],
            )
            .await
            .unwrap();
        Env {
            state,
            mail: FakeMail::with_mailboxes(&[("INBOX", None), ("Trash", None)]),
            dav: crate::dav::fake::FakeDav::with_addressbook(),
            push: Push::new(PushConfig {
                dav_poll_interval: 1,
                ..PushConfig::default()
            }),
            inbox: ids["INBOX"].to_string(),
            trash: ids["Trash"].to_string(),
            contacts: ids[&card].to_string(),
            gal: crate::gal::Cache::default(),
        }
    }

    impl Env {
        fn backends(&self) -> Backends<'_> {
            Backends {
                state: &self.state,
                mail: &self.mail,
                smtp: &crate::smtp::fake::NoSubmission,
                push: &self.push,
                dav: Some(&self.dav),
                gal: &self.gal,
                sieve: None,
            }
        }

        async fn ping(&self, body: Option<Element>) -> Element {
            let ctx = test_context(Command::Ping);
            match handle(&ctx, self.backends(), body.as_ref()).await.unwrap() {
                Reply::Wbxml(e) => e,
                other => panic!("unexpected reply {other:?}"),
            }
        }

        /// Runs Sync on a collection until it is up to date.
        async fn sync_up(&self, id: &str) {
            let ctx = test_context(Command::Sync);
            let mut key = "0".to_owned();
            for _ in 0..5 {
                let req = Element::new(s::PAGE, s::SYNC).with(
                    Element::new(s::PAGE, s::COLLECTIONS).with(
                        Element::new(s::PAGE, s::COLLECTION)
                            .with(Element::new(s::PAGE, s::SYNC_KEY).with(key.as_str()))
                            .with(Element::new(s::PAGE, s::COLLECTION_ID).with(id)),
                    ),
                );
                let Reply::Wbxml(r) = sync::handle(&ctx, self.backends(), Some(&req))
                    .await
                    .unwrap()
                else {
                    panic!()
                };
                let c = r
                    .child(s::PAGE, s::COLLECTIONS)
                    .and_then(|c| c.child(s::PAGE, s::COLLECTION))
                    .unwrap();
                let new = c
                    .child(s::PAGE, s::SYNC_KEY)
                    .and_then(Element::text)
                    .unwrap();
                if new == key && c.child(s::PAGE, s::COMMANDS).is_none() {
                    return;
                }
                key = new;
            }
            panic!("sync did not settle");
        }
    }

    fn request(heartbeat: Option<&str>, folders: &[(&str, &str)]) -> Element {
        let mut root = Element::new(p::PAGE, p::PING);
        if let Some(h) = heartbeat {
            root = root.with(Element::new(p::PAGE, p::HEARTBEAT_INTERVAL).with(h));
        }
        if !folders.is_empty() {
            let mut fs = Element::new(p::PAGE, p::FOLDERS);
            for (id, class) in folders {
                fs = fs.with(
                    Element::new(p::PAGE, p::FOLDER)
                        .with(Element::new(p::PAGE, p::ID).with(*id))
                        .with(Element::new(p::PAGE, p::CLASS).with(*class)),
                );
            }
            root = root.with(fs);
        }
        root
    }

    fn status(e: &Element) -> String {
        e.child(p::PAGE, p::STATUS).and_then(Element::text).unwrap()
    }

    fn folders(e: &Element) -> Vec<String> {
        e.child(p::PAGE, p::FOLDERS)
            .map(|f| f.elements().filter_map(Element::text).collect())
            .unwrap_or_default()
    }

    fn message(subject: &str) -> String {
        format!("From: a@example.org\r\nSubject: {subject}\r\n\r\nbody\r\n")
    }

    #[tokio::test]
    async fn contacts_changes_end_the_ping() {
        let env = env().await;
        env.dav
            .server()
            .store("/u/contacts/a.vcf", "BEGIN:VCARD\r\nFN:A\r\nEND:VCARD\r\n");
        env.sync_up(&env.contacts).await;
        env.sync_up(&env.inbox).await;
        let dav = env.dav.clone();
        let change = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            dav.server()
                .store("/u/contacts/b.vcf", "BEGIN:VCARD\r\nFN:B\r\nEND:VCARD\r\n");
        });
        let started = std::time::Instant::now();
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            env.ping(Some(request(
                Some("60"),
                &[(&env.inbox, "Email"), (&env.contacts, "Contacts")],
            ))),
        )
        .await
        .unwrap();
        change.await.unwrap();
        assert_eq!(status(&r), "2");
        assert_eq!(folders(&r), std::slice::from_ref(&env.contacts));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn empty_ping_without_saved_parameters_is_status_3() {
        let env = env().await;
        assert_eq!(status(&env.ping(None).await), "3");
    }

    #[tokio::test]
    async fn heartbeat_out_of_bounds_is_status_5_with_bound() {
        let env = env().await;
        let r = env
            .ping(Some(request(Some("30"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(status(&r), "5");
        let hb = |r: &Element| {
            r.child(p::PAGE, p::HEARTBEAT_INTERVAL)
                .and_then(Element::text)
                .unwrap()
        };
        assert_eq!(hb(&r), "60");
        let r = env
            .ping(Some(request(Some("9999"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(hb(&r), "3540");
    }

    #[tokio::test]
    async fn too_many_folders_is_status_6() {
        let mut env = env().await;
        env.push.config.max_folders = 1;
        let r = env
            .ping(Some(request(
                Some("60"),
                &[(&env.inbox, "Email"), (&env.trash, "Email")],
            )))
            .await;
        assert_eq!(status(&r), "6");
        assert_eq!(
            r.child(p::PAGE, p::MAX_FOLDERS)
                .and_then(Element::text)
                .unwrap(),
            "1"
        );
    }

    #[tokio::test]
    async fn unknown_folder_asks_for_foldersync() {
        let env = env().await;
        let r = env
            .ping(Some(request(Some("60"), &[("999", "Email")])))
            .await;
        assert_eq!(status(&r), "7");
    }

    #[tokio::test]
    async fn unsynced_folder_is_reported_at_once() {
        let env = env().await;
        let r = env
            .ping(Some(request(Some("600"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(status(&r), "2");
        assert_eq!(folders(&r), std::slice::from_ref(&env.inbox));
    }

    #[tokio::test]
    async fn pending_changes_are_reported_at_once() {
        let env = env().await;
        env.sync_up(&env.inbox).await;
        env.mail.server().append("INBOX", 0, 0, &message("a"));
        let r = env
            .ping(Some(request(Some("600"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(status(&r), "2");
    }

    #[tokio::test]
    async fn new_mail_ends_the_wait() {
        let env = env().await;
        env.sync_up(&env.inbox).await;
        env.sync_up(&env.trash).await;
        let mail = env.mail.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            mail.server().append("Trash", 0, 0, &message("a"));
        });
        let body = request(Some("600"), &[(&env.inbox, "Email"), (&env.trash, "Email")]);
        let r = tokio::time::timeout(Duration::from_secs(5), env.ping(Some(body)))
            .await
            .unwrap();
        assert_eq!(status(&r), "2");
        assert_eq!(folders(&r), std::slice::from_ref(&env.trash));
    }

    #[tokio::test]
    async fn changes_a_sync_would_not_send_do_not_wake() {
        let env = env().await;
        let uid = env.mail.server().append("INBOX", 0, 0, &message("a"));
        env.sync_up(&env.inbox).await;
        let mail = env.mail.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            // \Answered is not synced: the stat changes, the content does not.
            let mut s = mail.server();
            let m = s
                .folders
                .get_mut("INBOX")
                .unwrap()
                .messages
                .get_mut(&uid)
                .unwrap();
            m.flags.0 |= crate::imap::Flags::ANSWERED;
        });
        let mut env = env;
        env.push.config.min_heartbeat = 0;
        let body = request(Some("1"), &[(&env.inbox, "Email")]);
        let r = env.ping(Some(body)).await;
        assert_eq!(status(&r), "1", "heartbeat expires");
    }

    #[tokio::test]
    async fn empty_ping_reuses_saved_parameters() {
        let mut env = env().await;
        env.push.config.min_heartbeat = 0;
        env.sync_up(&env.inbox).await;
        let r = env
            .ping(Some(request(Some("1"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(status(&r), "1");
        env.mail.server().append("INBOX", 0, 0, &message("a"));
        let r = env.ping(None).await;
        assert_eq!(status(&r), "2");
        assert_eq!(folders(&r), std::slice::from_ref(&env.inbox));
    }

    #[tokio::test]
    async fn newer_ping_ends_the_older_one() {
        let env = std::sync::Arc::new(env().await);
        env.sync_up(&env.inbox).await;
        let first = {
            let env = env.clone();
            tokio::spawn(async move {
                env.ping(Some(request(Some("600"), &[(&env.inbox, "Email")])))
                    .await
            })
        };
        while env.push.waiting_count() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let second = {
            let env = env.clone();
            tokio::spawn(async move { env.ping(None).await })
        };
        let r = tokio::time::timeout(Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status(&r), "1");
        env.mail.server().append("INBOX", 0, 0, &message("a"));
        let r = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status(&r), "2");
    }

    #[tokio::test]
    async fn folder_hierarchy_change_is_status_7() {
        let env = env().await;
        env.sync_up(&env.inbox).await;
        let mail = env.mail.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            mail.server().mailboxes.pop();
        });
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            env.ping(Some(request(Some("600"), &[(&env.inbox, "Email")]))),
        )
        .await
        .unwrap();
        assert_eq!(status(&r), "7");
    }

    #[tokio::test]
    async fn mail_server_down_is_status_8() {
        let env = env().await;
        env.sync_up(&env.inbox).await;
        env.mail.server().down = true;
        let r = env
            .ping(Some(request(Some("600"), &[(&env.inbox, "Email")])))
            .await;
        assert_eq!(status(&r), "8");
    }

    #[tokio::test]
    async fn malformed_request_is_status_4() {
        let env = env().await;
        let r = env
            .ping(Some(Element::new(p::PAGE, p::PING).with(
                Element::new(p::PAGE, p::HEARTBEAT_INTERVAL).with("soon"),
            )))
            .await;
        assert_eq!(status(&r), "4");
    }
}
