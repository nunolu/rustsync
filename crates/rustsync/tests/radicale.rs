//! Contacts against a real Radicale.
//!
//! Start one with `tools/test-radicale.sh` and set `RUSTSYNC_TEST_DAV` to
//! its URL (`http://127.0.0.1:5232/`). Without the variable the tests pass
//! without doing anything, so `cargo test` works anywhere.

#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

use rustsync::config::{DavConfig, ImapConfig, ImapSecurity, PushConfig};
use rustsync::dav::client::DavClient;
use rustsync::dav::{DavStore, Kind, Login};
use rustsync::handlers::{self, Backends, Context, Credentials, Reply};
use rustsync::hierarchy::dav_key;
use rustsync::imap::ImapConnector;
use rustsync::push::Push;
use rustsync::state::{DeviceKey, StateStore};
use rustsync_eas::codepage::{air_sync as s, contacts as c};
use rustsync_eas::{Command, ProtocolVersion};
use rustsync_wbxml::Element;

struct Env {
    dav: DavClient,
    /// Never used: DAV collections sync without IMAP.
    mail: ImapConnector,
    state: StateStore,
    push: Push,
    user: String,
}

/// A fresh user on the test server; `None` without one.
fn env(name: &str) -> Option<Env> {
    let url = std::env::var("RUSTSYNC_TEST_DAV").ok()?;
    let dav = DavClient::new(&DavConfig {
        url,
        ..DavConfig::default()
    })
    .unwrap();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    Some(Env {
        dav,
        mail: ImapConnector::new(ImapConfig {
            host: "127.0.0.1".into(),
            port: Some(1),
            security: ImapSecurity::None,
        }),
        state: StateStore::open(std::path::Path::new(":memory:")).unwrap(),
        push: Push::new(PushConfig::default()),
        user: format!("{name}-{nanos}@example.org"),
    })
}

impl Env {
    fn login(&self) -> Login<'_> {
        Login {
            user: &self.user,
            password: "secret",
        }
    }

    async fn run(&self, command: Command, body: &Element) -> Element {
        let ctx = Context {
            device: DeviceKey {
                user: self.user.clone(),
                device_id: "test".into(),
            },
            credentials: Credentials {
                user: self.user.clone(),
                password: "secret".into(),
            },
            device_type: "iPhone".into(),
            version: ProtocolVersion::V16_1,
            command,
        };
        let backends = Backends {
            state: &self.state,
            mail: &self.mail,
            smtp: &NoSmtp,
            push: &self.push,
            dav: Some(&self.dav),
        };
        match handlers::dispatch(&ctx, backends, Some(body))
            .await
            .unwrap()
        {
            Reply::Wbxml(e) | Reply::WbxmlWithProtocolHeaders(e) => e,
            other => panic!("unexpected {other:?}"),
        }
    }

    /// Runs one Sync of `id` and returns its Collection.
    async fn sync(&self, id: &str, key: &str, commands: Vec<Element>) -> Element {
        let mut coll = Element::new(s::PAGE, s::COLLECTION)
            .with(Element::new(s::PAGE, s::SYNC_KEY).with(key))
            .with(Element::new(s::PAGE, s::COLLECTION_ID).with(id));
        if !commands.is_empty() {
            let mut cmds = Element::new(s::PAGE, s::COMMANDS);
            for cmd in commands {
                cmds = cmds.with(cmd);
            }
            coll = coll.with(cmds);
        }
        let req =
            Element::new(s::PAGE, s::SYNC).with(Element::new(s::PAGE, s::COLLECTIONS).with(coll));
        let r = self.run(Command::Sync, &req).await;
        r.child(s::PAGE, s::COLLECTIONS)
            .and_then(|x| x.child(s::PAGE, s::COLLECTION))
            .unwrap()
            .clone()
    }
}

fn field(e: &Element, page: u8, tag: u8) -> Option<String> {
    e.child(page, tag).and_then(Element::text)
}

#[tokio::test]
async fn discovery_creates_one_address_book() {
    let Some(env) = env("discover") else {
        return;
    };
    let first = env.dav.collections(env.login()).await.unwrap();
    let books: Vec<_> = first.iter().filter(|c| c.kind == Kind::Contacts).collect();
    assert_eq!(books.len(), 1, "{first:?}");
    assert_eq!(books[0].name, "Contacts");
    assert_eq!(books[0].href, format!("/{}/contacts/", env.user));
    let again = env.dav.collections(env.login()).await.unwrap();
    assert_eq!(again, first, "not created twice");

    // Objects, ETags and the ctag.
    let href = format!("{}x.vcf", books[0].href);
    let before = env.dav.ctag(env.login(), &books[0].href).await.unwrap();
    let card = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:x\r\nFN:X\r\nN:X;;;;\r\nEND:VCARD\r\n";
    let etag = env
        .dav
        .put(env.login(), &href, Kind::Contacts, card, None)
        .await
        .unwrap();
    assert!(etag.is_some());
    assert!(
        env.dav
            .put(env.login(), &href, Kind::Contacts, card, None)
            .await
            .is_err(),
        "create fails when it exists"
    );
    let after = env.dav.ctag(env.login(), &books[0].href).await.unwrap();
    assert_ne!(before, after);
    let list = env
        .dav
        .list(env.login(), &books[0].href, None)
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(Some(&list[0].etag), etag.as_ref());
    let got = env
        .dav
        .fetch(env.login(), books[0], std::slice::from_ref(&href))
        .await
        .unwrap();
    assert!(got[0].data.contains("FN:X"));
    env.dav
        .delete(env.login(), &href, etag.as_deref())
        .await
        .unwrap();
    let left = env
        .dav
        .list(env.login(), &books[0].href, None)
        .await
        .unwrap();
    assert_eq!(left.len(), 0, "{left:?}");
}

#[tokio::test]
async fn contacts_sync_both_ways() {
    let Some(env) = env("sync") else {
        return;
    };
    let book = env
        .dav
        .collections(env.login())
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.kind == Kind::Contacts)
        .unwrap();
    let key = dav_key(book.kind, &book.href);
    let ids = env
        .state
        .folder_ids(&env.user, vec![key.clone()])
        .await
        .unwrap();
    let id = ids[&key].to_string();

    // A contact from another client (Roundcube).
    env.dav
        .put(
            env.login(),
            &format!("{}rc.vcf", book.href),
            Kind::Contacts,
            "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:rc\r\nFN:Rui Costa\r\nN:Costa;Rui;;;\r\n\
             TEL;TYPE=CELL:+352 1\r\nX-RC-EXTRA:kept\r\nEND:VCARD\r\n",
            None,
        )
        .await
        .unwrap();
    let r = env.sync(&id, "0", vec![]).await;
    assert_eq!(field(&r, s::PAGE, s::SYNC_KEY).as_deref(), Some("1"));
    let r = env.sync(&id, "1", vec![]).await;
    let add = r
        .child(s::PAGE, s::COMMANDS)
        .unwrap()
        .child(s::PAGE, s::ADD)
        .unwrap();
    let data = add.child(s::PAGE, s::DATA).unwrap();
    assert_eq!(
        field(data, c::PAGE, c::FILE_AS).as_deref(),
        Some("Rui Costa")
    );
    assert_eq!(
        field(data, c::PAGE, c::MOBILE_PHONE_NUMBER).as_deref(),
        Some("+352 1")
    );
    let rc_id = field(add, s::PAGE, s::SERVER_ID).unwrap();

    // Add and change from the device.
    let new = Element::new(s::PAGE, s::ADD)
        .with(Element::new(s::PAGE, s::CLIENT_ID).with("n1"))
        .with(
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(c::PAGE, c::FIRST_NAME).with("Ana"))
                .with(Element::new(c::PAGE, c::LAST_NAME).with("Silva"))
                .with(Element::new(c::PAGE, c::EMAIL1_ADDRESS).with("ana@example.org")),
        );
    let change = Element::new(s::PAGE, s::CHANGE)
        .with(Element::new(s::PAGE, s::SERVER_ID).with(rc_id.as_str()))
        .with(
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(c::PAGE, c::FILE_AS).with("Rui Costa"))
                .with(Element::new(c::PAGE, c::LAST_NAME).with("Costa"))
                .with(Element::new(c::PAGE, c::FIRST_NAME).with("Rui"))
                .with(Element::new(c::PAGE, c::MOBILE_PHONE_NUMBER).with("+352 2")),
        );
    let key = field(&r, s::PAGE, s::SYNC_KEY).unwrap();
    let r = env.sync(&id, &key, vec![new, change]).await;
    let resp = r.child(s::PAGE, s::RESPONSES).unwrap();
    let added = resp.child(s::PAGE, s::ADD).unwrap();
    assert_eq!(field(added, s::PAGE, s::STATUS).as_deref(), Some("1"));
    assert!(resp.child(s::PAGE, s::CHANGE).is_none(), "change succeeded");

    let list = env.dav.list(env.login(), &book.href, None).await.unwrap();
    assert_eq!(list.len(), 2);
    let hrefs: Vec<String> = list.iter().map(|r| r.href.clone()).collect();
    let objects = env.dav.fetch(env.login(), &book, &hrefs).await.unwrap();
    let rc = objects.iter().find(|o| o.href.ends_with("rc.vcf")).unwrap();
    assert!(
        rc.data.contains("+352 2") && rc.data.contains("X-RC-EXTRA:kept"),
        "{}",
        rc.data
    );
    assert!(rc.data.contains("UID:rc"));
    let ana = objects
        .iter()
        .find(|o| !o.href.ends_with("rc.vcf"))
        .unwrap();
    assert!(ana.data.contains("FN:Ana Silva"), "{}", ana.data);

    // Nothing comes back; then delete from the device.
    let key = field(&r, s::PAGE, s::SYNC_KEY).unwrap();
    let r = env.sync(&id, &key, vec![]).await;
    assert!(
        r.child(s::PAGE, s::COMMANDS).is_none(),
        "own changes are not echoed"
    );
    let del = Element::new(s::PAGE, s::DELETE)
        .with(Element::new(s::PAGE, s::SERVER_ID).with(rc_id.as_str()));
    let key = field(&r, s::PAGE, s::SYNC_KEY).unwrap();
    env.sync(&id, &key, vec![del]).await;
    let list = env.dav.list(env.login(), &book.href, None).await.unwrap();
    assert_eq!(list.len(), 1);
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
