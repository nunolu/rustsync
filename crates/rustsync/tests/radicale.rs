//! Contacts against a real Radicale.
//!
//! Start one with `tools/test-radicale.sh` and set `RUSTSYNC_TEST_DAV` to
//! its URL (`http://127.0.0.1:5232/`). Without the variable the tests pass
//! without doing anything, so `cargo test` works anywhere.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    missing_docs
)]

use rustsync::config::{DavConfig, ImapConfig, ImapSecurity, PushConfig};
use rustsync::dav::client::DavClient;
use rustsync::dav::{DavStore, Kind, Login};
use rustsync::handlers::{self, Backends, Context, Credentials, Reply};
use rustsync::hierarchy::dav_key;
use rustsync::imap::ImapConnector;
use rustsync::push::Push;
use rustsync::state::{DeviceKey, StateStore};
use rustsync_eas::codepage::{
    air_sync as s, air_sync_base as asb, calendar as cal, contacts as c, tasks as tk,
};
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
            gal: &rustsync::gal::Cache::default(),
            sieve: None,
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
    let list = env.dav.list(env.login(), books[0], None).await.unwrap();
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
    let left = env.dav.list(env.login(), books[0], None).await.unwrap();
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

    let list = env.dav.list(env.login(), &book, None).await.unwrap();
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
    let list = env.dav.list(env.login(), &book, None).await.unwrap();
    assert_eq!(list.len(), 1);
}

#[tokio::test]
async fn discovery_creates_a_calendar_for_events_and_tasks() {
    let Some(env) = env("caldisc") else {
        return;
    };
    let found = env.dav.collections(env.login()).await.unwrap();
    let href = format!("/{}/calendar/", env.user);
    for kind in [Kind::Calendar, Kind::Tasks] {
        let c: Vec<_> = found.iter().filter(|c| c.kind == kind).collect();
        assert_eq!(c.len(), 1, "{found:?}");
        assert_eq!(c[0].href, href);
        assert_eq!(c[0].name, "Calendar");
    }
    assert_eq!(env.dav.collections(env.login()).await.unwrap(), found);
}

#[tokio::test]
async fn calendar_and_tasks_sync_both_ways() {
    let Some(env) = env("calsync") else {
        return;
    };
    let colls = env.dav.collections(env.login()).await.unwrap();
    let calendar = colls
        .iter()
        .find(|c| c.kind == Kind::Calendar)
        .unwrap()
        .clone();
    let tasks = colls
        .iter()
        .find(|c| c.kind == Kind::Tasks)
        .unwrap()
        .clone();
    let keys = vec![
        dav_key(Kind::Calendar, &calendar.href),
        dav_key(Kind::Tasks, &tasks.href),
    ];
    let ids = env.state.folder_ids(&env.user, keys.clone()).await.unwrap();
    let (cal_id, task_id) = (ids[&keys[0]].to_string(), ids[&keys[1]].to_string());

    // Roundcube's weekly meeting and a to-do in the same calendar.
    let series = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Roundcube//EN\r\n\
BEGIN:VTIMEZONE\r\nTZID:Europe/Luxembourg\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\n\
BEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\n\
TZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:rc-series\r\nDTSTAMP:20261101T100000Z\r\n\
DTSTART;TZID=Europe/Luxembourg:20261102T090000\r\nDTEND;TZID=Europe/Luxembourg:20261102T093000\r\n\
SUMMARY:Stand-up\r\nRRULE:FREQ=WEEKLY;BYDAY=MO\r\nX-RC-EXTRA:kept\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    env.dav
        .put(
            env.login(),
            &format!("{}rc-series.ics", calendar.href),
            Kind::Calendar,
            series,
            None,
        )
        .await
        .unwrap();
    let todo = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:rc-todo\r\n\
DTSTAMP:20261101T100000Z\r\nSUMMARY:Buy milk\r\nDUE;VALUE=DATE:20261205\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
    env.dav
        .put(
            env.login(),
            &format!("{}rc-todo.ics", calendar.href),
            Kind::Tasks,
            todo,
            None,
        )
        .await
        .unwrap();

    let r = env.sync(&cal_id, "0", vec![]).await;
    let r = env
        .sync(&cal_id, &field(&r, s::PAGE, s::SYNC_KEY).unwrap(), vec![])
        .await;
    let adds: Vec<&Element> = r.child(s::PAGE, s::COMMANDS).unwrap().elements().collect();
    assert_eq!(adds.len(), 1, "only the event");
    let data = adds[0].child(s::PAGE, s::DATA).unwrap();
    assert_eq!(
        field(data, cal::PAGE, cal::SUBJECT).as_deref(),
        Some("Stand-up")
    );
    assert_eq!(
        field(data, cal::PAGE, cal::START_TIME).as_deref(),
        Some("20261102T080000Z")
    );
    let series_id = field(adds[0], s::PAGE, s::SERVER_ID).unwrap();

    let tr = env.sync(&task_id, "0", vec![]).await;
    let tr = env
        .sync(&task_id, &field(&tr, s::PAGE, s::SYNC_KEY).unwrap(), vec![])
        .await;
    let tadds: Vec<&Element> = tr.child(s::PAGE, s::COMMANDS).unwrap().elements().collect();
    assert_eq!(tadds.len(), 1, "only the to-do");
    let tdata = tadds[0].child(s::PAGE, s::DATA).unwrap();
    assert_eq!(
        field(tdata, tk::PAGE, tk::SUBJECT).as_deref(),
        Some("Buy milk")
    );
    assert_eq!(
        field(tdata, tk::PAGE, tk::DUE_DATE).as_deref(),
        Some("2026-12-05T00:00:00.000Z")
    );

    // From the device: a new event, one occurrence moved.
    let new = Element::new(s::PAGE, s::ADD)
        .with(Element::new(s::PAGE, s::CLIENT_ID).with("n1"))
        .with(
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(cal::PAGE, cal::SUBJECT).with("Dentist"))
                .with(Element::new(cal::PAGE, cal::START_TIME).with("20261203T090000Z"))
                .with(Element::new(cal::PAGE, cal::END_TIME).with("20261203T100000Z"))
                .with(Element::new(cal::PAGE, cal::REMINDER).with("30")),
        );
    let moved = Element::new(s::PAGE, s::CHANGE)
        .with(Element::new(s::PAGE, s::SERVER_ID).with(series_id.as_str()))
        .with(Element::new(asb::PAGE, asb::INSTANCE_ID).with("20261109T080000Z"))
        .with(
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(cal::PAGE, cal::START_TIME).with("20261109T090000Z"))
                .with(Element::new(cal::PAGE, cal::END_TIME).with("20261109T093000Z")),
        );
    let key = field(&r, s::PAGE, s::SYNC_KEY).unwrap();
    let r = env.sync(&cal_id, &key, vec![new, moved]).await;
    let resp = r.child(s::PAGE, s::RESPONSES).unwrap();
    let added = resp.child(s::PAGE, s::ADD).unwrap();
    assert_eq!(field(added, s::PAGE, s::STATUS).as_deref(), Some("1"));
    assert!(
        added
            .child(s::PAGE, s::DATA)
            .and_then(|d| d.child(cal::PAGE, cal::UID))
            .is_some()
    );
    assert!(resp.child(s::PAGE, s::CHANGE).is_none(), "change succeeded");

    let list = env.dav.list(env.login(), &calendar, None).await.unwrap();
    assert_eq!(list.len(), 2, "events only: {list:?}");
    let hrefs: Vec<String> = list.iter().map(|r| r.href.clone()).collect();
    let objects = env.dav.fetch(env.login(), &calendar, &hrefs).await.unwrap();
    let stored = objects
        .iter()
        .find(|o| o.href.ends_with("rc-series.ics"))
        .unwrap();
    assert!(stored.data.contains("X-RC-EXTRA:kept"), "{}", stored.data);
    assert!(
        stored
            .data
            .contains("RECURRENCE-ID;TZID=Europe/Luxembourg:20261109T090000"),
        "{}",
        stored.data
    );
    let dentist = objects
        .iter()
        .find(|o| !o.href.ends_with("rc-series.ics"))
        .unwrap();
    assert!(dentist.data.contains("SUMMARY:Dentist"), "{}", dentist.data);

    // A time range (FilterType) still sees the series.
    let range = rustsync::handlers::sync::dav_range(Kind::Calendar, 4);
    let ranged = env
        .dav
        .list(env.login(), &calendar, range.as_ref())
        .await
        .unwrap();
    assert!(
        ranged.iter().any(|r| r.href.ends_with("rc-series.ics")),
        "{ranged:?}"
    );

    // Nothing comes back to the device.
    let key = field(&r, s::PAGE, s::SYNC_KEY).unwrap();
    let r = env.sync(&cal_id, &key, vec![]).await;
    assert!(
        r.child(s::PAGE, s::COMMANDS).is_none(),
        "own changes are not echoed"
    );

    // Complete the to-do.
    let tkey = field(&tr, s::PAGE, s::SYNC_KEY).unwrap();
    let done = Element::new(s::PAGE, s::CHANGE)
        .with(
            Element::new(s::PAGE, s::SERVER_ID)
                .with(field(tadds[0], s::PAGE, s::SERVER_ID).unwrap().as_str()),
        )
        .with(
            Element::new(s::PAGE, s::DATA)
                .with(Element::new(tk::PAGE, tk::SUBJECT).with("Buy milk"))
                .with(Element::new(tk::PAGE, tk::DUE_DATE).with("2026-12-05T00:00:00.000Z"))
                .with(Element::new(tk::PAGE, tk::UTC_DUE_DATE).with("2026-12-04T23:00:00.000Z"))
                .with(Element::new(tk::PAGE, tk::COMPLETE).with("1"))
                .with(Element::new(tk::PAGE, tk::DATE_COMPLETED).with("2026-12-01T10:00:00.000Z")),
        );
    let tr = env.sync(&task_id, &tkey, vec![done]).await;
    assert!(tr.child(s::PAGE, s::RESPONSES).is_none());
    let got = env
        .dav
        .fetch(env.login(), &tasks, &[format!("{}rc-todo.ics", tasks.href)])
        .await
        .unwrap();
    assert!(got[0].data.contains("STATUS:COMPLETED"), "{}", got[0].data);
    assert!(
        got[0].data.contains("DUE;VALUE=DATE:20261205"),
        "{}",
        got[0].data
    );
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
