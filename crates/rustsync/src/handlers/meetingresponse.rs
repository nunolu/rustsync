//! MeetingResponse: the user accepts, tentatively accepts or declines a
//! meeting, from the invitation mail or from the calendar item.
//!
//! Ported from Z-Push 2.7.7 `lib/request/meetingresponse.php` and
//! `backend/imap/imap.php` (`MeetingResponse`):
//!
//! - From mail: the message's `text/calendar` part, with the user's
//!   `PARTSTAT` set, is stored in the default calendar on accept or
//!   tentative (`create_calendar_dav`); on decline a copy stored by an
//!   earlier answer is removed. Unlike Z-Push, the invitation mail is
//!   kept: iOS and Outlook hide or delete it themselves, and Roundcube
//!   users would otherwise lose it without a trace.
//! - From the calendar: the user's `PARTSTAT` in the stored item is set;
//!   declining one occurrence (`InstanceId`) removes it from the user's
//!   copy.
//! - `CalendarId` is not returned, as in Z-Push: the item reaches the
//!   device through the next calendar Sync.
//! - ActiveSync 16.x sends the reply to the organizer through the server
//!   when the request has `SendResponse` (MS-ASCMD 2.2.3.163); before
//!   16.0 the device sends it itself with SendMail. Proposed new times are
//!   not passed on.

use rustsync_eas::ProtocolVersion;
use rustsync_eas::codepage::{air_sync_base as asb, meeting_response as mr, search as sr};
use rustsync_wbxml::Element;

use super::{Backends, Context, HandlerError, Reply};
use crate::dav::{Collection, DavError, DavStore, Kind};
use crate::event;
use crate::handlers::sync::DavState;
use crate::hierarchy::Target;
use crate::meeting;
use crate::tz::{Zone, parse_device};
use crate::vobject::{self, Component};

/// MeetingResponse status values (MS-ASCMD 2.2.3.177.9).
mod status {
    pub const SUCCESS: &str = "1";
    pub const INVALID_REQUEST: &str = "2";
    pub const MAILBOX_ERROR: &str = "3";
    pub const SERVER_ERROR: &str = "4";
}

/// Most requests in one command.
const MAX_REQUESTS: usize = 100;

/// One `Request`.
#[derive(Debug, Default)]
#[allow(clippy::struct_field_names)]
struct Request {
    response: u8,
    collection_id: String,
    request_id: String,
    instance_id: Option<String>,
    /// `SendResponse`, with the body text it carries.
    send: Option<String>,
    /// A LongId that names no message.
    long_id: bool,
}

fn text_of(e: &Element) -> String {
    e.text().unwrap_or_default().trim().to_owned()
}

fn parse(root: &Element) -> Vec<Request> {
    root.elements()
        .filter(|e| e.page == mr::PAGE && e.tag == mr::REQUEST)
        .take(MAX_REQUESTS)
        .map(|r| {
            let mut req = Request::default();
            for e in r.elements() {
                match (e.page, e.tag) {
                    (mr::PAGE, mr::USER_RESPONSE) => {
                        req.response = text_of(e).parse().unwrap_or(0);
                    }
                    (mr::PAGE, mr::COLLECTION_ID) => req.collection_id = text_of(e),
                    (mr::PAGE, mr::REQUEST_ID) => req.request_id = text_of(e),
                    (mr::PAGE, mr::INSTANCE_ID) => {
                        req.instance_id = Some(text_of(e)).filter(|s| !s.is_empty());
                    }
                    (mr::PAGE, mr::SEND_RESPONSE) => {
                        let body = e
                            .child(asb::PAGE, asb::BODY)
                            .and_then(|b| b.child(asb::PAGE, asb::DATA))
                            .map(text_of)
                            .unwrap_or_default();
                        req.send = Some(body);
                    }
                    // A search result: `search:LongId` stands for both ids.
                    (sr::PAGE, sr::LONG_ID) => match crate::search::parse_long_id(&text_of(e)) {
                        Some((folder, uid)) => {
                            folder.clone_into(&mut req.collection_id);
                            req.request_id = uid.to_string();
                        }
                        None => req.long_id = true,
                    },
                    _ => {}
                }
            }
            req
        })
        .collect()
}

/// Handles MeetingResponse.
///
/// # Errors
///
/// Returns [`HandlerError`] for a malformed request or a state failure.
pub async fn handle(
    ctx: &Context,
    backends: Backends<'_>,
    body: Option<&Element>,
) -> Result<Reply, HandlerError> {
    let Some(root) = body.filter(|r| r.page == mr::PAGE && r.tag == mr::MEETING_RESPONSE) else {
        return Err(HandlerError::BadRequest("MeetingResponse expected"));
    };
    let mut out = Element::new(mr::PAGE, mr::MEETING_RESPONSE);
    for req in parse(root) {
        let code = answer(ctx, backends, &req).await?;
        out = out.with(
            Element::new(mr::PAGE, mr::RESULT)
                .with(Element::new(mr::PAGE, mr::REQUEST_ID).with(req.request_id.as_str()))
                .with(Element::new(mr::PAGE, mr::STATUS).with(code)),
        );
    }
    Ok(Reply::Wbxml(out))
}

/// Why one answer failed.
enum Failed {
    /// Status 2: not something the user can answer.
    Invalid,
    /// Status 3: the mailbox could not be read.
    Mailbox,
    /// Status 4: the calendar or the mail server failed.
    Server,
}

impl From<DavError> for Failed {
    fn from(e: DavError) -> Self {
        tracing::error!("MeetingResponse calendar: {e}");
        Self::Server
    }
}

async fn answer(
    ctx: &Context,
    backends: Backends<'_>,
    req: &Request,
) -> Result<&'static str, HandlerError> {
    if meeting::partstat(req.response).is_none() || req.long_id || req.request_id.is_empty() {
        return Ok(status::INVALID_REQUEST);
    }
    let target = backends
        .state
        .folder_target(&ctx.device.user, &req.collection_id)
        .await?;
    let result = match target {
        Some(Target::Mailbox(mailbox)) if req.instance_id.is_none() => {
            from_mail(ctx, backends, req, &mailbox).await
        }
        Some(Target::Dav(coll)) if coll.kind == Kind::Calendar => match backends.dav {
            Some(dav) => from_calendar(ctx, backends, dav, req, &coll).await?,
            None => Err(Failed::Server),
        },
        _ => Err(Failed::Invalid),
    };
    Ok(match result {
        Ok(()) => status::SUCCESS,
        Err(Failed::Invalid) => status::INVALID_REQUEST,
        Err(Failed::Mailbox) => status::MAILBOX_ERROR,
        Err(Failed::Server) => status::SERVER_ERROR,
    })
}

fn options<'a>(ctx: &'a Context, zone: &'a Zone) -> event::Options<'a> {
    event::Options {
        v16: ctx.version >= ProtocolVersion::V16_0,
        user: &ctx.credentials.user,
        zone,
        prefs: &[],
    }
}

async fn from_mail(
    ctx: &Context,
    backends: Backends<'_>,
    req: &Request,
    mailbox: &str,
) -> Result<(), Failed> {
    let Ok(uid) = req.request_id.parse::<u32>() else {
        return Err(Failed::Invalid);
    };
    let c = &ctx.credentials;
    let raw = match backends.mail.open(&c.user, &c.password).await {
        Ok(mut session) => {
            let r = session.fetch(mailbox, &[uid]).await;
            let _ = session.logout().await;
            r
        }
        Err(e) => Err(e),
    };
    let msg = match raw {
        Ok(mut v) => v.pop().ok_or(Failed::Invalid)?,
        Err(e) => {
            tracing::error!(user = %ctx.device.user, "MeetingResponse fetch: {e}");
            return Err(Failed::Mailbox);
        }
    };
    let inv = meeting::invitation(&msg.raw).ok_or(Failed::Invalid)?;
    if inv.method != "REQUEST" {
        return Err(Failed::Invalid);
    }
    let user = &ctx.credentials.user;
    if let Some(dav) = backends.dav {
        let login = ctx.dav_login();
        let uid = event::uid(&inv.cal).ok_or(Failed::Invalid)?;
        let calendar = dav
            .collections(login)
            .await?
            .into_iter()
            .find(|c| c.kind == Kind::Calendar)
            .ok_or(Failed::Server)?;
        let href = format!("{}{}", calendar.href, meeting::object_name(&uid));
        if req.response == 3 {
            dav.delete(login, &href, None).await?;
        } else {
            let copy = meeting::stored_copy(&inv.cal, req.response, user).ok_or(Failed::Invalid)?;
            store(dav, ctx, &calendar, &href, &copy.to_text()).await?;
        }
    }
    send_reply(ctx, backends, req, &inv.cal).await
}

/// Creates or replaces the user's copy at `href`.
async fn store(
    dav: &dyn DavStore,
    ctx: &Context,
    calendar: &Collection,
    href: &str,
    text: &str,
) -> Result<(), DavError> {
    let login = ctx.dav_login();
    match dav.put(login, href, Kind::Calendar, text, None).await {
        Err(DavError::Conflict) => {
            let hrefs = [href.to_owned()];
            let etag = dav
                .fetch(login, calendar, &hrefs)
                .await?
                .pop()
                .map(|o| o.etag);
            dav.put(login, href, Kind::Calendar, text, etag.as_deref())
                .await
                .map(|_| ())
        }
        r => r.map(|_| ()),
    }
}

async fn from_calendar(
    ctx: &Context,
    backends: Backends<'_>,
    dav: &dyn DavStore,
    req: &Request,
    coll: &Collection,
) -> Result<Result<(), Failed>, HandlerError> {
    let st = backends
        .state
        .latest_collection::<DavState>(&ctx.device, &req.collection_id)
        .await?
        .map(|(_, st)| st);
    let item = req
        .request_id
        .parse::<u32>()
        .ok()
        .and_then(|id| st.as_ref()?.items.get(&id).cloned());
    let Some(item) = item else {
        return Ok(Err(Failed::Invalid));
    };
    Ok(answer_item(ctx, backends, dav, req, coll, &item.href).await)
}

async fn answer_item(
    ctx: &Context,
    backends: Backends<'_>,
    dav: &dyn DavStore,
    req: &Request,
    coll: &Collection,
    href: &str,
) -> Result<(), Failed> {
    let login = ctx.dav_login();
    let hrefs = [href.to_owned()];
    let obj = dav
        .fetch(login, coll, &hrefs)
        .await?
        .pop()
        .ok_or(Failed::Invalid)?;
    let cal = vobject::parse(&obj.data).map_err(|_| Failed::Invalid)?;
    let user = &ctx.credentials.user;
    // The organizer does not answer their own meeting (MS-ASCMD 2.2.3.177.9).
    let theirs = meeting::organizer_of(&cal).is_some_and(|o| !o.eq_ignore_ascii_case(user));
    if !theirs {
        return Err(Failed::Invalid);
    }
    let zone = dav.zone();
    let o = options(ctx, &zone);
    let instance = match &req.instance_id {
        Some(id) => Some(parse_device(id).ok_or(Failed::Invalid)?),
        None => None,
    };
    let updated: Component = match instance {
        Some(at) if req.response == 3 => event::delete_instance(&cal, at, &o),
        _ => meeting::answer_stored(&cal, req.response, user),
    }
    .ok_or(Failed::Invalid)?;
    dav.put(
        login,
        href,
        Kind::Calendar,
        &updated.to_text(),
        Some(&obj.etag),
    )
    .await?;
    send_reply(ctx, backends, req, &cal).await
}

/// Sends the 16.x reply to the organizer when the device asked for it.
async fn send_reply(
    ctx: &Context,
    backends: Backends<'_>,
    req: &Request,
    cal: &Component,
) -> Result<(), Failed> {
    let Some(text) = req
        .send
        .as_deref()
        .filter(|_| ctx.version >= ProtocolVersion::V16_0)
    else {
        return Ok(());
    };
    let user = &ctx.credentials.user;
    let (Some(organizer), Some(reply)) = (
        meeting::organizer_of(cal),
        meeting::reply(cal, req.response, user),
    ) else {
        return Ok(());
    };
    let out = meeting::Outgoing {
        method: "REPLY",
        to: vec![organizer],
        cal: reply,
    };
    let subject = meeting::subject("REPLY", Some(req.response), &meeting::summary(cal));
    let Some((envelope, raw)) = meeting::message(&out, user, &subject, text) else {
        return Ok(());
    };
    let c = &ctx.credentials;
    backends
        .smtp
        .submit(&c.user, &c.password, &envelope, &raw)
        .await
        .map_err(|e| {
            tracing::error!(user = %ctx.device.user, "meeting reply not sent: {e}");
            Failed::Server
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::Command;
    use rustsync_eas::codepage::air_sync_base as asb;
    use rustsync_wbxml::Element;

    use super::*;
    use crate::dav::fake::FakeDav;
    use crate::handlers::test_context;
    use crate::hierarchy::dav_key;
    use crate::imap::fake::FakeMail;
    use crate::smtp::fake::FakeSmtp;
    use crate::state::StateStore;

    const INVITE: &str = "From: rui@example.org\r\nTo: nuno@example.org\r\nSubject: Planning\r\n\
        MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n\
        --b\r\nContent-Type: text/plain\r\n\r\nCome along.\r\n\
        --b\r\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\r\n\
        BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nMETHOD:REQUEST\r\n\
        BEGIN:VEVENT\r\nUID:plan-1@example.org\r\nDTSTAMP:20261130T090000Z\r\n\
        DTSTART:20261202T100000Z\r\nDTEND:20261202T110000Z\r\nSUMMARY:Planning\r\n\
        ORGANIZER;CN=Rui:mailto:rui@example.org\r\n\
        ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:nuno@example.org\r\n\
        END:VEVENT\r\nEND:VCALENDAR\r\n--b--\r\n";

    struct Env {
        state: StateStore,
        mail: FakeMail,
        dav: FakeDav,
        smtp: FakeSmtp,
        push: crate::push::Push,
        inbox: String,
        calendar: String,
    }

    async fn env() -> Env {
        let state = StateStore::in_memory().unwrap();
        let cal = dav_key(Kind::Calendar, "/u/calendar/");
        let ids = state
            .folder_ids("nuno@example.org", vec!["INBOX".to_owned(), cal.clone()])
            .await
            .unwrap();
        Env {
            state,
            mail: FakeMail::with_mailboxes(&[("INBOX", None)]),
            dav: FakeDav::with_calendar(),
            smtp: FakeSmtp::default(),
            push: crate::push::Push::new(crate::config::PushConfig::default()),
            inbox: ids["INBOX"].to_string(),
            calendar: ids[&cal].to_string(),
        }
    }

    fn t(tag: u8, v: &str) -> Element {
        Element::new(mr::PAGE, tag).with(v)
    }

    async fn respond(env: &Env, version: ProtocolVersion, requests: Vec<Element>) -> Vec<String> {
        let mut ctx = test_context(Command::MeetingResponse);
        ctx.version = version;
        let backends = Backends {
            state: &env.state,
            mail: &env.mail,
            smtp: &env.smtp,
            push: &env.push,
            dav: Some(&env.dav),
            gal: &crate::gal::Cache::default(),
            sieve: None,
        };
        let mut root = Element::new(mr::PAGE, mr::MEETING_RESPONSE);
        for r in requests {
            root = root.with(r);
        }
        let Reply::Wbxml(doc) = handle(&ctx, backends, Some(&root)).await.unwrap() else {
            panic!("unexpected reply");
        };
        doc.elements()
            .map(|r| {
                r.child(mr::PAGE, mr::STATUS)
                    .and_then(Element::text)
                    .unwrap()
            })
            .collect()
    }

    fn request(response: &str, collection: &str, id: &str) -> Element {
        Element::new(mr::PAGE, mr::REQUEST)
            .with(t(mr::USER_RESPONSE, response))
            .with(t(mr::COLLECTION_ID, collection))
            .with(t(mr::REQUEST_ID, id))
    }

    #[tokio::test]
    async fn accepting_from_mail_stores_the_event_and_replies() {
        let env = env().await;
        let uid = env.mail.server().append("INBOX", 0, 0, INVITE);
        let send = Element::new(mr::PAGE, mr::SEND_RESPONSE).with(
            Element::new(asb::PAGE, asb::BODY)
                .with(Element::new(asb::PAGE, asb::TYPE).with("1"))
                .with(Element::new(asb::PAGE, asb::DATA).with("See you there")),
        );
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![request("1", &env.inbox, &uid.to_string()).with(send)],
        )
        .await;
        assert_eq!(codes, ["1"]);
        let stored = env.dav.server().objects["/u/calendar/plan-1@example.org.ics"]
            .1
            .clone();
        assert!(!stored.contains("METHOD"), "{stored}");
        assert!(
            stored.contains("PARTSTAT=ACCEPTED:mailto:nuno@example.org"),
            "{stored}"
        );
        // The invitation stays in the inbox.
        assert!(!env.mail.server().folders["INBOX"].messages.is_empty());

        let outbox = env.smtp.outbox().sent.clone();
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox[0].0.to, ["rui@example.org"]);
        let reply = meeting::invitation(&outbox[0].1).unwrap();
        assert_eq!(reply.method, "REPLY");
        let raw = String::from_utf8_lossy(&outbox[0].1).into_owned();
        assert!(raw.contains("Subject: Accepted: Planning"), "{raw}");

        // Tentative replaces the copy; decline removes it. 14.x sends nothing.
        let codes = respond(
            &env,
            ProtocolVersion::V14_1,
            vec![request("2", &env.inbox, &uid.to_string())],
        )
        .await;
        assert_eq!(codes, ["1"]);
        assert!(
            env.dav.server().objects["/u/calendar/plan-1@example.org.ics"]
                .1
                .contains("PARTSTAT=TENTATIVE")
        );
        let codes = respond(
            &env,
            ProtocolVersion::V14_1,
            vec![request("3", &env.inbox, &uid.to_string())],
        )
        .await;
        assert_eq!(codes, ["1"]);
        assert!(env.dav.server().objects.is_empty());
        assert_eq!(env.smtp.outbox().sent.len(), 1);
    }

    #[tokio::test]
    async fn bad_requests_fail_per_item() {
        let env = env().await;
        let plain = env
            .mail
            .server()
            .append("INBOX", 0, 0, "Subject: hi\r\n\r\nhello\r\n");
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![
                request("1", &env.inbox, &plain.to_string()),
                request("1", &env.inbox, "999"),
                request("7", &env.inbox, &plain.to_string()),
                request("1", "nope", "1"),
            ],
        )
        .await;
        assert_eq!(codes, ["2", "2", "2", "2"]);
        env.dav.server().down = true;
        let uid = env.mail.server().append("INBOX", 0, 0, INVITE);
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![request("1", &env.inbox, &uid.to_string())],
        )
        .await;
        assert_eq!(codes, ["4"]);
    }

    #[tokio::test]
    async fn answering_a_calendar_item() {
        let env = env().await;
        let event = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:weekly\r\n\
            DTSTART:20261102T080000Z\r\nDTEND:20261102T083000Z\r\nSUMMARY:Stand-up\r\n\
            RRULE:FREQ=WEEKLY\r\nORGANIZER:mailto:rui@example.org\r\n\
            ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:nuno@example.org\r\n\
            END:VEVENT\r\nEND:VCALENDAR\r\n";
        env.dav.server().store("/u/calendar/weekly.ics", event);
        let mut st = DavState::default();
        st.items.insert(
            4,
            crate::handlers::sync::DavItem {
                href: "/u/calendar/weekly.ics".into(),
                etag: String::new(),
            },
        );
        env.state
            .set_collection(&test_context(Command::Sync).device, &env.calendar, 2, &st)
            .await
            .unwrap();
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![request("1", &env.calendar, "4")],
        )
        .await;
        assert_eq!(codes, ["1"]);
        let text = env.dav.server().objects["/u/calendar/weekly.ics"].1.clone();
        assert!(
            text.contains("PARTSTAT=ACCEPTED:mailto:nuno@example.org"),
            "{text}"
        );
        assert_eq!(env.smtp.outbox().sent.len(), 0);

        // Declining one occurrence removes it from the user's copy.
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![
                request("3", &env.calendar, "4")
                    .with(t(mr::INSTANCE_ID, "2026-11-09T08:00:00.000Z")),
            ],
        )
        .await;
        assert_eq!(codes, ["1"]);
        let text = env.dav.server().objects["/u/calendar/weekly.ics"].1.clone();
        assert!(text.contains("EXDATE:20261109T080000Z"), "{text}");

        // An unknown id, and the user's own meeting, cannot be answered.
        env.dav.server().store(
            "/u/calendar/weekly.ics",
            &event.replace("ORGANIZER:mailto:rui", "ORGANIZER:mailto:nuno"),
        );
        let codes = respond(
            &env,
            ProtocolVersion::V16_1,
            vec![
                request("1", &env.calendar, "4"),
                request("1", &env.calendar, "5"),
            ],
        )
        .await;
        assert_eq!(codes, ["2", "2"]);
    }
}
