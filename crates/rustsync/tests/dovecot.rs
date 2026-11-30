//! Push against a real Dovecot (NOTIFY, IDLE, CONDSTORE).
//!
//! Start one with `tools/test-dovecot.sh` and set `RUSTSYNC_TEST_IMAP` to
//! its address (`127.0.0.1:1143`). Without the variable the tests pass
//! without doing anything, so `cargo test` works anywhere.

#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

use std::time::Duration;

use rustsync::config::{ImapConfig, ImapSecurity, PushConfig};
use rustsync::handlers::{self, Backends, Context, Credentials, Reply};
use rustsync::imap::{Flags, ImapConnector, MailStore};
use rustsync::push::Push;
use rustsync::state::{DeviceKey, StateStore};
use rustsync_eas::codepage::{air_sync as s, ping as p};
use rustsync_eas::{Command, ProtocolVersion};
use rustsync_wbxml::Element;

struct Env {
    connector: ImapConnector,
    state: StateStore,
    push: Push,
    user: String,
    password: String,
    inbox: String,
    gal: rustsync::gal::Cache,
}

/// Sets up user `n` with an empty INBOX; `None` without a test server.
async fn env(n: u32) -> Option<Env> {
    let addr = std::env::var("RUSTSYNC_TEST_IMAP").ok()?;
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    let connector = ImapConnector::new(ImapConfig {
        host: host.into(),
        port: Some(port.parse().unwrap()),
        security: ImapSecurity::None,
    });
    let (user, password) = (format!("user{n}@example.org"), format!("pw{n}"));
    let mut session = connector.open(&user, &password).await.unwrap();
    session.empty("INBOX").await.unwrap();
    session.logout().await.unwrap();
    let mut raw = connector.login(&user, &password).await.unwrap();
    let _ = raw.delete("PushTest").await;
    let _ = raw.logout().await;

    let state = StateStore::open(std::path::Path::new(":memory:")).unwrap();
    let ids = state.folder_ids(&user, vec!["INBOX".into()]).await.unwrap();
    Some(Env {
        connector,
        state,
        push: Push::new(PushConfig {
            min_heartbeat: 1,
            ..PushConfig::default()
        }),
        inbox: ids["INBOX"].to_string(),
        user,
        password,
        gal: rustsync::gal::Cache::default(),
    })
}

impl Env {
    fn ctx(&self, command: Command) -> Context {
        Context {
            device: DeviceKey {
                user: self.user.clone(),
                device_id: "test".into(),
            },
            credentials: Credentials {
                user: self.user.clone(),
                password: self.password.clone(),
            },
            device_type: "iPhone".into(),
            version: ProtocolVersion::V16_1,
            command,
        }
    }

    fn backends(&self) -> Backends<'_> {
        Backends {
            state: &self.state,
            mail: &self.connector,
            smtp: &NoSmtp,
            push: &self.push,
            dav: None,
            gal: &self.gal,
            sieve: None,
        }
    }

    async fn run(&self, command: Command, body: &Element) -> Element {
        let ctx = self.ctx(command);
        match handlers::dispatch(&ctx, self.backends(), Some(body))
            .await
            .unwrap()
        {
            Reply::Wbxml(e) => e,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Syncs INBOX until nothing is left.
    async fn sync_up(&self) {
        let mut key = "0".to_owned();
        for _ in 0..10 {
            let req = Element::new(s::PAGE, s::SYNC).with(
                Element::new(s::PAGE, s::COLLECTIONS).with(
                    Element::new(s::PAGE, s::COLLECTION)
                        .with(Element::new(s::PAGE, s::SYNC_KEY).with(key.as_str()))
                        .with(Element::new(s::PAGE, s::COLLECTION_ID).with(self.inbox.as_str())),
                ),
            );
            let r = self.run(Command::Sync, &req).await;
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

    async fn ping(&self, heartbeat: u32) -> (String, Duration) {
        let req = Element::new(p::PAGE, p::PING)
            .with(Element::new(p::PAGE, p::HEARTBEAT_INTERVAL).with(heartbeat.to_string()))
            .with(
                Element::new(p::PAGE, p::FOLDERS).with(
                    Element::new(p::PAGE, p::FOLDER)
                        .with(Element::new(p::PAGE, p::ID).with(self.inbox.as_str()))
                        .with(Element::new(p::PAGE, p::CLASS).with("Email")),
                ),
            );
        let start = std::time::Instant::now();
        let r = self.run(Command::Ping, &req).await;
        let status = r.child(p::PAGE, p::STATUS).and_then(Element::text).unwrap();
        (status, start.elapsed())
    }

    async fn append(&self, flags: u8) {
        let mut s = self
            .connector
            .open(&self.user, &self.password)
            .await
            .unwrap();
        let msg = b"From: a@example.org\r\nSubject: push\r\n\r\nbody\r\n";
        s.append("INBOX", Flags(flags), msg).await.unwrap();
        s.logout().await.unwrap();
    }
}

struct NoSmtp;

impl rustsync::smtp::Submission for NoSmtp {
    fn submit<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a rustsync::smtp::Envelope,
        _: &'a [u8],
    ) -> rustsync::smtp::SmtpFuture<'a> {
        Box::pin(async { Ok(()) })
    }
}

/// Runs `f` after `delay`, in the background.
fn later<F: std::future::Future<Output = ()> + Send + 'static>(delay: Duration, f: F) {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        f.await;
    });
}

#[tokio::test]
async fn new_mail_wakes_ping_at_once() {
    let Some(env) = env(1).await else { return };
    env.sync_up().await;
    let env = std::sync::Arc::new(env);
    let e = env.clone();
    later(Duration::from_millis(500), async move { e.append(0).await });
    let (status, took) = env.ping(30).await;
    assert_eq!(status, "2");
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

#[tokio::test]
async fn flag_change_wakes_ping() {
    let Some(env) = env(2).await else { return };
    env.append(0).await;
    env.sync_up().await;
    let (connector, user, password) = (
        env.connector.clone(),
        env.user.clone(),
        env.password.clone(),
    );
    later(Duration::from_millis(500), async move {
        let mut s = connector.open(&user, &password).await.unwrap();
        // UIDs start at 1 in a fresh mailbox, but the INBOX may be reused.
        let fs = s.folder_state("INBOX", None).await.unwrap();
        let uid = *fs.all.iter().next().unwrap();
        s.set_flag("INBOX", uid, Flags::SEEN, true).await.unwrap();
        s.logout().await.unwrap();
    });
    let (status, took) = env.ping(30).await;
    assert_eq!(status, "2");
    assert!(took < Duration::from_secs(5), "took {took:?}");
}

#[tokio::test]
async fn unsynced_flag_does_not_wake_ping() {
    let Some(env) = env(3).await else { return };
    env.append(0).await;
    env.sync_up().await;
    let (connector, user, password) = (
        env.connector.clone(),
        env.user.clone(),
        env.password.clone(),
    );
    later(Duration::from_millis(300), async move {
        let mut s = connector.open(&user, &password).await.unwrap();
        let fs = s.folder_state("INBOX", None).await.unwrap();
        let uid = *fs.all.iter().next().unwrap();
        s.set_flag("INBOX", uid, Flags::ANSWERED, true)
            .await
            .unwrap();
        s.logout().await.unwrap();
    });
    let (status, took) = env.ping(3).await;
    assert_eq!(status, "1", "an \\Answered flag is not synced");
    assert!(took >= Duration::from_secs(3));
}

#[tokio::test]
async fn new_folder_asks_for_foldersync() {
    let Some(env) = env(4).await else { return };
    env.sync_up().await;
    let (connector, user, password) = (
        env.connector.clone(),
        env.user.clone(),
        env.password.clone(),
    );
    later(Duration::from_millis(500), async move {
        let mut raw = connector.login(&user, &password).await.unwrap();
        raw.create("PushTest").await.unwrap();
        let _ = raw.logout().await;
    });
    let (status, _) = env.ping(30).await;
    assert_eq!(status, "7");
}

#[tokio::test]
async fn quiet_mailbox_expires() {
    let Some(env) = env(5).await else { return };
    env.sync_up().await;
    let (status, took) = env.ping(2).await;
    assert_eq!(status, "1");
    assert!(took >= Duration::from_secs(2) && took < Duration::from_secs(4));
}

#[tokio::test]
async fn heartbeat_sync_returns_new_mail() {
    let Some(env) = env(6).await else { return };
    env.sync_up().await;
    let key = {
        let (k, _) = env
            .state
            .latest_collection::<serde_json::Value>(&env.ctx(Command::Sync).device, &env.inbox)
            .await
            .unwrap()
            .unwrap();
        k.to_string()
    };
    let env = std::sync::Arc::new(env);
    let e = env.clone();
    later(Duration::from_millis(500), async move { e.append(0).await });
    let req = Element::new(s::PAGE, s::SYNC)
        .with(
            Element::new(s::PAGE, s::COLLECTIONS).with(
                Element::new(s::PAGE, s::COLLECTION)
                    .with(Element::new(s::PAGE, s::SYNC_KEY).with(key.as_str()))
                    .with(Element::new(s::PAGE, s::COLLECTION_ID).with(env.inbox.as_str())),
            ),
        )
        .with(Element::new(s::PAGE, s::HEARTBEAT_INTERVAL).with("30"));
    let start = std::time::Instant::now();
    let r = env.run(Command::Sync, &req).await;
    assert!(start.elapsed() < Duration::from_secs(5));
    let commands = r
        .child(s::PAGE, s::COLLECTIONS)
        .and_then(|c| c.child(s::PAGE, s::COLLECTION))
        .and_then(|c| c.child(s::PAGE, s::COMMANDS))
        .expect("the new message");
    assert_eq!(commands.elements().count(), 1);
}

#[tokio::test]
async fn search_finds_mail_with_utf8_and_dates() {
    use rustsync_eas::codepage::{email as em, search as sr};
    let Some(env) = env(7).await else { return };
    let mut s = env.connector.open(&env.user, &env.password).await.unwrap();
    for (subject, from) in [
        ("Grüße aus Köln", "Jörg <joerg@example.org>"),
        ("Budget \"2027\"", "Anna <anna@example.org>"),
        ("Lunch", "Bruno <bruno@example.org>"),
    ] {
        let msg = format!(
            "From: {from}\r\nTo: user7@example.org\r\nSubject: =?UTF-8?B?{}?=\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\r\nHallo {subject}\r\n",
            base64_encode(subject)
        );
        s.append("INBOX", Flags(0), msg.as_bytes()).await.unwrap();
    }
    s.logout().await.unwrap();

    let search = |text: &str, after: Option<&str>| {
        let mut and = Element::new(sr::PAGE, sr::AND)
            .with(Element::new(s::PAGE, s::CLASS).with("Email"))
            .with(Element::new(s::PAGE, s::COLLECTION_ID).with(env.inbox.as_str()))
            .with(Element::new(sr::PAGE, sr::FREE_TEXT).with(text));
        if let Some(t) = after {
            and = and.with(
                Element::new(sr::PAGE, sr::GREATER_THAN)
                    .with(Element::new(em::PAGE, em::DATE_RECEIVED))
                    .with(Element::new(sr::PAGE, sr::VALUE).with(t)),
            );
        }
        Element::new(sr::PAGE, sr::SEARCH).with(
            Element::new(sr::PAGE, sr::STORE)
                .with(Element::new(sr::PAGE, sr::NAME).with("Mailbox"))
                .with(Element::new(sr::PAGE, sr::QUERY).with(and)),
        )
    };
    let subjects = |r: &Element| -> Vec<String> {
        let store = r
            .child(sr::PAGE, sr::RESPONSE)
            .and_then(|x| x.child(sr::PAGE, sr::STORE))
            .unwrap();
        assert_eq!(
            store
                .child(sr::PAGE, sr::STATUS)
                .and_then(Element::text)
                .as_deref(),
            Some("1")
        );
        store
            .elements()
            .filter_map(|e| e.child(sr::PAGE, sr::PROPERTIES))
            .filter_map(|p| p.child(em::PAGE, em::SUBJECT).and_then(Element::text))
            .collect()
    };
    let r = env.run(Command::Search, &search("köln", None)).await;
    assert_eq!(subjects(&r), ["Grüße aus Köln"]);
    let r = env
        .run(Command::Search, &search("\"2027\" anna", None))
        .await;
    assert_eq!(subjects(&r), ["Budget \"2027\""]);
    let r = env.run(Command::Search, &search("hallo", None)).await;
    assert_eq!(subjects(&r).len(), 3);
    let r = env
        .run(
            Command::Search,
            &search("hallo", Some("2100-01-01T00:00:00.000Z")),
        )
        .await;
    assert_eq!(subjects(&r), [] as [String; 0]);
}

fn base64_encode(s: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(s)
}

/// ManageSieve of the test Dovecot (`RUSTSYNC_TEST_SIEVE`), if any.
fn sieve() -> Option<rustsync::sieve::ManageSieve> {
    let addr = std::env::var("RUSTSYNC_TEST_SIEVE").ok()?;
    let (host, port) = addr.rsplit_once(':').expect("host:port");
    Some(rustsync::sieve::ManageSieve::new(
        rustsync::sieve::SieveConfig {
            host: host.into(),
            port: Some(port.parse().unwrap()),
            security: ImapSecurity::None,
            script: "rustsync".into(),
        },
    ))
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn out_of_office_round_trip_through_managesieve() {
    use rustsync::sieve::{Script, ScriptStore};
    use rustsync_eas::codepage::settings as st;
    let Some(env) = env(8).await else { return };
    let Some(sieve) = sieve() else { return };
    // Another client's script, as Roundcube writes it.
    let roundcube = Script {
        name: "roundcube".into(),
        text: "require [\"fileinto\"];\n# rule:[Spam]\nif header :contains \"x-spam-flag\" \"yes\" {\n\tfileinto \"Trash\";\n}\n".into(),
    };
    sieve
        .put_active(&env.user, &env.password, &roundcube)
        .await
        .unwrap();

    let t = |tag, v: &str| Element::new(st::PAGE, tag).with(v);
    let e = |tag| Element::new(st::PAGE, tag);
    let run = |props: Vec<Element>| {
        let mut root = e(st::SETTINGS);
        root.children = props.into_iter().map(Into::into).collect();
        let ctx = env.ctx(Command::Settings);
        let sieve = &sieve;
        let env = &env;
        async move {
            let mut b = env.backends();
            b.sieve = Some(sieve);
            match handlers::dispatch(&ctx, b, Some(&root)).await.unwrap() {
                Reply::Wbxml(x) => x,
                other => panic!("{other:?}"),
            }
        }
    };
    let status = |doc: &Element| {
        doc.child(st::PAGE, st::OOF)
            .and_then(|o| o.child(st::PAGE, st::STATUS))
            .and_then(Element::text)
            .unwrap()
    };
    let message = |applies, text: &str| {
        e(st::OOF_MESSAGE)
            .with(e(applies))
            .with(t(st::ENABLED, "1"))
            .with(t(st::REPLY_MESSAGE, text))
            .with(t(st::BODY_TYPE, "Text"))
    };
    // Pigeonhole compiles the script on PUTSCRIPT, so a set that succeeds
    // is valid Sieve.
    let doc = run(vec![
        e(st::OOF).with(
            e(st::SET)
                .with(t(st::OOF_STATE, "2"))
                .with(t(st::START_TIME, "2026-12-20T00:00:00.000Z"))
                .with(t(st::END_TIME, "2027-01-04T00:00:00.000Z"))
                .with(message(
                    st::APPLIES_TO_INTERNAL,
                    "Back on \"4 January\".\nNuno",
                ))
                .with(message(
                    st::APPLIES_TO_EXTERNAL_KNOWN,
                    "Away until 4 January.",
                )),
        ),
    ])
    .await;
    assert_eq!(status(&doc), "1");
    let now = sieve
        .active(&env.user, &env.password)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(now.name, "roundcube");
    assert!(now.text.contains("vacation"), "{}", now.text);
    assert!(now.text.contains("fileinto \"Trash\""));

    let doc = run(vec![
        e(st::OOF).with(e(st::GET).with(t(st::BODY_TYPE, "Text"))),
    ])
    .await;
    assert_eq!(status(&doc), "1");
    let get = doc
        .child(st::PAGE, st::OOF)
        .and_then(|o| o.child(st::PAGE, st::GET))
        .unwrap();
    assert_eq!(
        get.child(st::PAGE, st::OOF_STATE)
            .and_then(Element::text)
            .as_deref(),
        Some("2")
    );
    let texts: Vec<String> = get
        .elements()
        .filter_map(|m| m.child(st::PAGE, st::REPLY_MESSAGE))
        .filter_map(Element::text)
        .collect();
    assert_eq!(
        texts,
        ["Back on \"4 January\".\nNuno", "Away until 4 January."]
    );

    let doc = run(vec![
        e(st::OOF).with(e(st::SET).with(t(st::OOF_STATE, "0"))),
    ])
    .await;
    assert_eq!(status(&doc), "1");
    let now = sieve
        .active(&env.user, &env.password)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(now.text.replace("\r\n", "\n"), roundcube.text);
}
