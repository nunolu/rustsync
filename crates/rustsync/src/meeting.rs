//! Meeting invitations: `text/calendar` parts of mail, replies to them,
//! and the iTIP messages (RFC 5546) the server sends for the user.
//!
//! Ported from Z-Push 2.7.7 `backend/imap/mime_calendar.php`
//! (`is_calendar`, `parse_meeting_calendar`, `reply_meeting_calendar`) and
//! `backend/imap/imap.php` (`MeetingResponse`), with these differences:
//!
//! - Parsing an invitation for Sync has no side effects. Z-Push deletes the
//!   calendar item when a CANCEL arrives and applies REPLY attendee
//!   statuses while rendering the mail; here the message class says what
//!   it is and the calendar changes only through the user's own action.
//! - The copy stored in the calendar has no `METHOD` (RFC 4791 5.3.2
//!   forbids it in a calendar collection); Z-Push stores the REPLY text.
//! - The REPLY sent to the organizer carries only the user's own attendee
//!   (RFC 5546 3.2.3). ActiveSync 16.x asks the server to send it
//!   (`SendResponse`, MS-ASCMD 2.2.3.163); earlier versions send it
//!   themselves through SendMail.
//! - For 16.x the server also sends the organizer's REQUEST and CANCEL
//!   messages (MS-ASCAL 3.1.4.4), which Z-Push does not speak.

use std::fmt::Write as _;
use std::time::SystemTime;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use mail_parser::{MessageParser, MimeHeaders as _, PartType};

use crate::event::{has_attendees, mailto, organizer, own_attendee};
use crate::smtp::Envelope;
use crate::tz::compact;
use crate::vobject::{self, Component, Param, Property};

/// Largest calendar part read from a message.
pub const MAX_CALENDAR_PART: usize = 1024 * 1024;

/// An invitation found in a message.
#[derive(Debug, Clone)]
pub struct Invitation {
    /// The calendar object, `METHOD` included.
    pub cal: Component,
    /// The iTIP method, upper case (`REQUEST`, `CANCEL`, `REPLY`, ...);
    /// empty if neither the object nor the part names one.
    pub method: String,
}

fn is_calendar_type(ctype: &str, subtype: Option<&str>) -> bool {
    let sub = subtype.unwrap_or_default();
    (ctype.eq_ignore_ascii_case("text") && sub.eq_ignore_ascii_case("calendar"))
        || (ctype.eq_ignore_ascii_case("application") && sub.eq_ignore_ascii_case("ics"))
}

/// The first calendar part of a message with an event in it.
#[must_use]
pub fn invitation(raw: &[u8]) -> Option<Invitation> {
    let m = MessageParser::default().parse(raw)?;
    for part in &m.parts {
        let Some(ct) = part.content_type() else {
            continue;
        };
        if !is_calendar_type(ct.ctype(), ct.subtype()) {
            continue;
        }
        let text = match &part.body {
            PartType::Text(t) => t.to_string(),
            PartType::Binary(b) | PartType::InlineBinary(b) => {
                String::from_utf8_lossy(b).into_owned()
            }
            _ => continue,
        };
        if text.len() > MAX_CALENDAR_PART {
            continue;
        }
        let Ok(cal) = vobject::parse(&text) else {
            continue;
        };
        if cal.name != "VCALENDAR" || cal.children_named("VEVENT").next().is_none() {
            continue;
        }
        let method = cal
            .text_of("METHOD")
            .or_else(|| ct.attribute("method").map(str::to_owned))
            .unwrap_or_default()
            .trim()
            .to_ascii_uppercase();
        return Some(Invitation { cal, method });
    }
    None
}

/// The `MessageClass` of a message carrying `inv` (Z-Push
/// `parse_meeting_calendar`).
#[must_use]
pub fn message_class(inv: &Invitation) -> &'static str {
    match inv.method.as_str() {
        "REQUEST" => "IPM.Schedule.Meeting.Request",
        "CANCEL" => "IPM.Schedule.Meeting.Canceled",
        "COUNTER" | "DECLINECOUNTER" => "IPM.Schedule.Meeting.Resp.Tent",
        "REPLY" => {
            let status = inv
                .cal
                .children_named("VEVENT")
                .flat_map(|e| e.props_named("ATTENDEE"))
                .find_map(|a| a.param_value("PARTSTAT"))
                .map(str::to_ascii_uppercase);
            match status.as_deref() {
                Some("ACCEPTED") => "IPM.Schedule.Meeting.Resp.Pos",
                Some("DECLINED") => "IPM.Schedule.Meeting.Resp.Neg",
                Some("TENTATIVE" | "NEEDS-ACTION") => "IPM.Schedule.Meeting.Resp.Tent",
                _ => "IPM.Appointment",
            }
        }
        _ => "IPM.Appointment",
    }
}

/// Whether the device should be offered Accept/Decline for this message:
/// requests, and the cancellations it removes from the calendar.
#[must_use]
pub fn wants_meeting_request(inv: &Invitation) -> bool {
    matches!(inv.method.as_str(), "REQUEST" | "CANCEL")
}

/// `UserResponse` (MS-ASCMD 2.2.3.194) as a `PARTSTAT`.
#[must_use]
pub fn partstat(response: u8) -> Option<&'static str> {
    match response {
        1 => Some("ACCEPTED"),
        2 => Some("TENTATIVE"),
        3 => Some("DECLINED"),
        _ => None,
    }
}

fn set_param(p: &mut Property, name: &str, value: Option<&str>) {
    p.params.retain(|x| !x.name.eq_ignore_ascii_case(name));
    if let Some(v) = value {
        p.params.push(Param {
            name: name.to_owned(),
            values: vec![v.to_owned()],
        });
    }
}

fn set_now(ev: &mut Component, name: &str) {
    ev.props.retain(|p| p.name != name);
    ev.props
        .push(Property::raw(name, &compact(jiff::Timestamp::now())));
}

/// Sets the user's `PARTSTAT` in every event of `cal`, adding the user as
/// an attendee where the invitation reached them through an alias or a
/// list. Returns whether `cal` has an event.
fn answer(cal: &mut Component, status: &str, user: &str) -> bool {
    let mut any = false;
    for ev in cal.children.iter_mut().filter(|c| c.name == "VEVENT") {
        any = true;
        let mut found = false;
        for a in ev.props.iter_mut().filter(|p| p.name == "ATTENDEE") {
            if mailto(&a.value).eq_ignore_ascii_case(user) {
                set_param(a, "PARTSTAT", Some(status));
                set_param(a, "RSVP", None);
                found = true;
            }
        }
        if !found {
            ev.props.push(
                Property::raw("ATTENDEE", &format!("mailto:{user}"))
                    .with_param("PARTSTAT", &[status]),
            );
        }
    }
    any
}

/// The copy of an invitation the user keeps in their calendar after
/// answering it: no `METHOD`, the user's `PARTSTAT` set.
#[must_use]
pub fn stored_copy(cal: &Component, response: u8, user: &str) -> Option<Component> {
    let status = partstat(response)?;
    let mut cal = cal.clone();
    cal.props.retain(|p| p.name != "METHOD");
    answer(&mut cal, status, user).then_some(cal)
}

/// Sets the user's answer in a calendar item they already have.
#[must_use]
pub fn answer_stored(cal: &Component, response: u8, user: &str) -> Option<Component> {
    let status = partstat(response)?;
    let mut cal = cal.clone();
    if !answer(&mut cal, status, user) {
        return None;
    }
    for ev in cal.children.iter_mut().filter(|c| c.name == "VEVENT") {
        set_now(ev, "DTSTAMP");
        set_now(ev, "LAST-MODIFIED");
    }
    Some(cal)
}

/// Properties a REPLY keeps (RFC 5546 3.2.3).
const REPLY_PROPS: &[&str] = &[
    "UID",
    "SEQUENCE",
    "RECURRENCE-ID",
    "DTSTART",
    "DTEND",
    "DURATION",
    "RRULE",
    "SUMMARY",
    "LOCATION",
    "ORGANIZER",
];

/// The iTIP REPLY to an invitation: the user's attendee only.
#[must_use]
pub fn reply(cal: &Component, response: u8, user: &str) -> Option<Component> {
    let status = partstat(response)?;
    let mut out = Component::new("VCALENDAR");
    out.props = vec![
        Property::raw("VERSION", "2.0"),
        Property::raw("PRODID", "-//rustsync//EN"),
        Property::raw("METHOD", "REPLY"),
    ];
    for c in &cal.children {
        match c.name.as_str() {
            "VTIMEZONE" => out.children.push(c.clone()),
            "VEVENT" => {
                let mut ev = Component::new("VEVENT");
                ev.props = c
                    .props
                    .iter()
                    .filter(|p| REPLY_PROPS.contains(&p.name.as_str()))
                    .cloned()
                    .collect();
                let mut me = own_attendee(c, user)
                    .cloned()
                    .unwrap_or_else(|| Property::raw("ATTENDEE", &format!("mailto:{user}")));
                set_param(&mut me, "PARTSTAT", Some(status));
                set_param(&mut me, "RSVP", None);
                ev.props.push(me);
                set_now(&mut ev, "DTSTAMP");
                out.children.push(ev);
            }
            _ => {}
        }
    }
    out.children
        .iter()
        .any(|c| c.name == "VEVENT")
        .then_some(out)
}

/// The organizer's address of an invitation.
#[must_use]
pub fn organizer_of(cal: &Component) -> Option<String> {
    crate::event::split(cal)
        .0
        .and_then(organizer)
        .map(|(e, _)| e)
}

/// The summary of an invitation, for subjects.
#[must_use]
pub fn summary(cal: &Component) -> String {
    crate::event::split(cal)
        .0
        .and_then(|e| e.text_of("SUMMARY"))
        .unwrap_or_default()
}

/// An iTIP message to send for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    /// `REQUEST`, `CANCEL` or `REPLY`.
    pub method: &'static str,
    /// Recipients.
    pub to: Vec<String>,
    /// The calendar object, `METHOD` included.
    pub cal: Component,
}

/// What of an event makes attendees need a new invitation.
fn significant(cal: &Component) -> Vec<(String, String)> {
    const PROPS: &[&str] = &[
        "DTSTART",
        "DTEND",
        "DURATION",
        "RRULE",
        "RDATE",
        "EXDATE",
        "SUMMARY",
        "LOCATION",
        "DESCRIPTION",
        "STATUS",
    ];
    let mut out = Vec::new();
    for ev in cal.children_named("VEVENT") {
        let rid = ev.text_of("RECURRENCE-ID").unwrap_or_default();
        for p in &ev.props {
            if PROPS.contains(&p.name.as_str()) {
                out.push((
                    format!("{rid}/{}", p.name),
                    format!("{}:{}", p.param_value("TZID").unwrap_or_default(), p.value),
                ));
            } else if p.name == "ATTENDEE" {
                out.push((format!("{rid}/ATTENDEE"), mailto(&p.value).to_lowercase()));
            }
        }
    }
    out.sort();
    out
}

/// Attendees of an event other than the organizer and the user.
fn invitees(cal: &Component, user: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for ev in cal.children_named("VEVENT") {
        let org = organizer(ev).map(|(e, _)| e);
        for a in ev.props_named("ATTENDEE") {
            let e = mailto(&a.value);
            let skip = e.is_empty()
                || e.eq_ignore_ascii_case(user)
                || org.as_ref().is_some_and(|o| o.eq_ignore_ascii_case(&e))
                || out.iter().any(|x| x.eq_ignore_ascii_case(&e));
            if !skip {
                out.push(e);
            }
        }
    }
    out
}

fn organized_by(cal: &Component, user: &str) -> bool {
    crate::event::split(cal).0.is_some_and(|ev| {
        has_attendees(ev) && organizer(ev).is_none_or(|(e, _)| e.eq_ignore_ascii_case(user))
    })
}

fn with_method(cal: &Component, method: &str) -> Component {
    let mut cal = cal.clone();
    cal.props.retain(|p| p.name != "METHOD");
    let at = cal
        .props
        .iter()
        .position(|p| p.name == "PRODID" || p.name == "VERSION")
        .map_or(0, |i| i + 1);
    cal.props.insert(at, Property::raw("METHOD", method));
    cal
}

fn cancelled(cal: &Component) -> Component {
    let mut cal = with_method(cal, "CANCEL");
    for ev in cal.children.iter_mut().filter(|c| c.name == "VEVENT") {
        ev.props.retain(|p| p.name != "STATUS");
        ev.props.push(Property::raw("STATUS", "CANCELLED"));
        let seq = ev
            .text_of("SEQUENCE")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        ev.props.retain(|p| p.name != "SEQUENCE");
        ev.props.push(Property::raw(
            "SEQUENCE",
            &seq.saturating_add(1).to_string(),
        ));
        set_now(ev, "DTSTAMP");
    }
    cal
}

/// The messages the organizer's change from `old` to `new` calls for
/// (either `None` for an add or a delete): REQUEST to the attendees when
/// something they see changed, CANCEL to attendees removed, CANCEL to all
/// when the meeting is deleted or cancelled. Nothing for meetings
/// someone else organizes.
#[must_use]
pub fn organizer_messages(
    old: Option<&Component>,
    new: Option<&Component>,
    user: &str,
) -> Vec<Outgoing> {
    let mut out = Vec::new();
    let old = old.filter(|c| organized_by(c, user));
    let new = new.filter(|c| organized_by(c, user));
    let before = old.map(|c| invitees(c, user)).unwrap_or_default();
    match new {
        None => {
            if let Some(o) = old
                && !before.is_empty()
            {
                out.push(Outgoing {
                    method: "CANCEL",
                    to: before,
                    cal: cancelled(o),
                });
            }
        }
        Some(n) => {
            let now = invitees(n, user);
            let is_cancelled = crate::event::split(n).0.is_some_and(|e| {
                e.text_of("STATUS")
                    .is_some_and(|s| s.eq_ignore_ascii_case("CANCELLED"))
            });
            let removed: Vec<String> = before
                .iter()
                .filter(|b| !now.iter().any(|x| x.eq_ignore_ascii_case(b)))
                .cloned()
                .collect();
            if let Some(o) = old
                && !removed.is_empty()
            {
                out.push(Outgoing {
                    method: "CANCEL",
                    to: removed,
                    cal: cancelled(o),
                });
            }
            let changed = old.is_none_or(|o| significant(o) != significant(n));
            if changed && !now.is_empty() {
                out.push(if is_cancelled {
                    Outgoing {
                        method: "CANCEL",
                        to: now,
                        cal: with_method(n, "CANCEL"),
                    }
                } else {
                    Outgoing {
                        method: "REQUEST",
                        to: now,
                        cal: with_method(n, "REQUEST"),
                    }
                });
            }
        }
    }
    out
}

/// RFC 2047 encoding for a header value that is not plain ASCII.
fn header_text(s: &str) -> String {
    let s: String = s.chars().filter(|c| *c != '\r' && *c != '\n').collect();
    if s.is_ascii() {
        s
    } else {
        format!("=?UTF-8?B?{}?=", STANDARD.encode(s.as_bytes()))
    }
}

fn base64_lines(data: &[u8]) -> String {
    let enc = STANDARD.encode(data);
    let mut out = String::with_capacity(enc.len() + enc.len() / 76 * 2 + 2);
    for chunk in enc.as_bytes().chunks(76) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push_str("\r\n");
    }
    out
}

/// An address safe to put in a header and an SMTP command.
fn plain_address(a: &str) -> Option<&str> {
    let a = a.trim();
    let ok = !a.is_empty()
        && a.len() <= 254
        && a.contains('@')
        && a.bytes()
            .all(|b| b.is_ascii_graphic() && !b"<>,;\"()[]\\".contains(&b));
    ok.then_some(a)
}

/// The mail for one iTIP message: a text part and the `text/calendar`
/// part (RFC 6047). `None` without a usable recipient.
#[must_use]
pub fn message(
    msg: &Outgoing,
    from: &str,
    subject: &str,
    text: &str,
) -> Option<(Envelope, Vec<u8>)> {
    let from = plain_address(from)?;
    let to: Vec<String> = msg
        .to
        .iter()
        .filter_map(|a| plain_address(a))
        .map(str::to_owned)
        .collect();
    if to.is_empty() {
        return None;
    }
    let now: DateTime<Utc> = SystemTime::now().into();
    let domain = from.rsplit_once('@').map_or("localhost", |(_, d)| d);
    let boundary = format!("=_rustsync_{}", crate::compose::token());
    let mut m = String::new();
    let _ = write!(
        m,
        "From: {from}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: <{}@{domain}>\r\n\
         MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=\"{boundary}\"\r\n\r\n",
        to.join(", "),
        header_text(subject),
        now.to_rfc2822(),
        crate::compose::token(),
    );
    let _ = write!(
        m,
        "--{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}",
        base64_lines(text.as_bytes())
    );
    let _ = write!(
        m,
        "--{boundary}\r\nContent-Type: text/calendar; charset=utf-8; method={}\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}",
        msg.method,
        base64_lines(msg.cal.to_text().as_bytes())
    );
    let _ = write!(m, "--{boundary}--\r\n");
    Some((
        Envelope {
            from: from.to_owned(),
            to,
        },
        m.into_bytes(),
    ))
}

/// The subject of a message: Outlook's prefixes.
#[must_use]
pub fn subject(method: &str, response: Option<u8>, summary: &str) -> String {
    let prefix = match (method, response) {
        ("REPLY", Some(1)) => "Accepted: ",
        ("REPLY", Some(2)) => "Tentative: ",
        ("REPLY", Some(3)) => "Declined: ",
        ("CANCEL", _) => "Canceled: ",
        _ => "",
    };
    format!("{prefix}{summary}")
}

/// The file name for the user's copy of an invitation: the UID where it
/// is a safe name (as Roundcube and iOS name theirs), a hash of it
/// otherwise, so answering twice finds the same object.
#[must_use]
pub fn object_name(uid: &str) -> String {
    let safe = !uid.is_empty()
        && uid.len() <= 200
        && !uid.starts_with('.')
        && uid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'@'));
    if safe {
        return format!("{uid}.ics");
    }
    let d = ring::digest::digest(&ring::digest::SHA256, uid.as_bytes());
    let mut name = String::with_capacity(36);
    for b in &d.as_ref()[..16] {
        let _ = write!(name, "{b:02x}");
    }
    name.push_str(".ics");
    name
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const USER: &str = "ana@example.org";

    fn invite(method: &str) -> Vec<u8> {
        format!(
            "From: rui@example.org\r\nTo: ana@example.org\r\nSubject: Planning\r\n\
             MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n\
             --b\r\nContent-Type: text/plain\r\n\r\nCome along.\r\n\
             --b\r\nContent-Type: text/calendar; method={method}; charset=utf-8\r\n\r\n\
             BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nMETHOD:{method}\r\n\
             BEGIN:VEVENT\r\nUID:plan-1@example.org\r\nDTSTAMP:20261130T090000Z\r\n\
             DTSTART:20261202T100000Z\r\nDTEND:20261202T110000Z\r\nSUMMARY:Planning\r\n\
             ORGANIZER;CN=Rui:mailto:rui@example.org\r\n\
             ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE:mailto:ana@example.org\r\n\
             ATTENDEE;PARTSTAT=ACCEPTED:mailto:rui@example.org\r\n\
             END:VEVENT\r\nEND:VCALENDAR\r\n--b--\r\n"
        )
        .into_bytes()
    }

    #[test]
    fn invitations_are_found_and_classified() {
        let inv = invitation(&invite("REQUEST")).unwrap();
        assert_eq!(inv.method, "REQUEST");
        assert_eq!(message_class(&inv), "IPM.Schedule.Meeting.Request");
        let inv = invitation(&invite("CANCEL")).unwrap();
        assert_eq!(message_class(&inv), "IPM.Schedule.Meeting.Canceled");
        let r = String::from_utf8(invite("REPLY"))
            .unwrap()
            .replace("PARTSTAT=NEEDS-ACTION;RSVP=TRUE", "PARTSTAT=DECLINED");
        let inv = invitation(r.as_bytes()).unwrap();
        assert_eq!(message_class(&inv), "IPM.Schedule.Meeting.Resp.Neg");
        assert!(invitation(b"Subject: hi\r\n\r\nplain\r\n").is_none());
    }

    #[test]
    fn answers_set_the_users_status() {
        let inv = invitation(&invite("REQUEST")).unwrap();
        let stored = stored_copy(&inv.cal, 1, USER).unwrap();
        let t = stored.to_text();
        assert!(!t.contains("METHOD"), "{t}");
        assert!(
            t.contains("PARTSTAT=ACCEPTED:mailto:ana@example.org"),
            "{t}"
        );
        assert!(!t.contains("RSVP"), "{t}");

        let r = reply(&inv.cal, 2, USER).unwrap();
        let t = r.to_text();
        assert!(t.contains("METHOD:REPLY"), "{t}");
        assert!(
            t.contains("PARTSTAT=TENTATIVE:mailto:ana@example.org"),
            "{t}"
        );
        assert_eq!(t.matches("ATTENDEE").count(), 1, "{t}");
        assert_eq!(organizer_of(&r).as_deref(), Some("rui@example.org"));

        // Reached through an alias: the user is added.
        let stored = stored_copy(&inv.cal, 3, "nuno@example.org").unwrap();
        assert!(
            stored
                .to_text()
                .contains("ATTENDEE;PARTSTAT=DECLINED:mailto:nuno@example.org")
        );
        assert!(stored_copy(&inv.cal, 9, USER).is_none());
    }

    #[test]
    fn organizer_changes_become_messages() {
        let base = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//EN\r\nBEGIN:VEVENT\r\n\
                    UID:m-1\r\nDTSTART:20261202T100000Z\r\nDTEND:20261202T110000Z\r\n\
                    SUMMARY:Sync\r\nORGANIZER:mailto:ana@example.org\r\n\
                    ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:rui@example.org\r\n\
                    ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:eva@example.org\r\n\
                    END:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = vobject::parse(base).unwrap();
        let added = organizer_messages(None, Some(&cal), USER);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].method, "REQUEST");
        assert_eq!(added[0].to, ["rui@example.org", "eva@example.org"]);
        assert!(added[0].cal.to_text().contains("METHOD:REQUEST"));

        // A reminder-only change sends nothing.
        let alarm = vobject::parse(&base.replace(
            "END:VEVENT",
            "BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT5M\r\nEND:VALARM\r\nEND:VEVENT",
        ))
        .unwrap();
        assert_eq!(
            organizer_messages(Some(&cal), Some(&alarm), USER),
            Vec::new()
        );

        // Moving it, without Eva: REQUEST to Rui, CANCEL to Eva.
        let moved = vobject::parse(&base.replace("20261202T10", "20261203T10").replace(
            "ATTENDEE;PARTSTAT=NEEDS-ACTION:mailto:eva@example.org\r\n",
            "",
        ))
        .unwrap();
        let m = organizer_messages(Some(&cal), Some(&moved), USER);
        assert_eq!(m.len(), 2);
        assert_eq!(
            (m[0].method, m[0].to.as_slice()),
            ("CANCEL", &["eva@example.org".to_owned()][..])
        );
        assert_eq!(m[1].method, "REQUEST");
        assert_eq!(m[1].to, ["rui@example.org"]);

        let deleted = organizer_messages(Some(&cal), None, USER);
        assert_eq!(deleted[0].method, "CANCEL");
        let t = deleted[0].cal.to_text();
        assert!(
            t.contains("STATUS:CANCELLED") && t.contains("SEQUENCE:1"),
            "{t}"
        );

        // Someone else's meeting: nothing.
        let theirs =
            vobject::parse(&base.replace("ORGANIZER:mailto:ana", "ORGANIZER:mailto:rui")).unwrap();
        assert_eq!(organizer_messages(None, Some(&theirs), USER), Vec::new());
        assert_eq!(organizer_messages(Some(&theirs), None, USER), Vec::new());
    }

    #[test]
    fn object_names() {
        assert_eq!(object_name("plan-1@example.org"), "plan-1@example.org.ics");
        let odd = object_name("{A/B}");
        assert_eq!(odd.len(), 36);
        assert_eq!(odd, object_name("{A/B}"));
        assert_ne!(object_name("../x"), "../x.ics");
    }

    #[test]
    fn messages_are_mime() {
        let inv = invitation(&invite("REQUEST")).unwrap();
        let r = reply(&inv.cal, 1, USER).unwrap();
        let out = Outgoing {
            method: "REPLY",
            to: vec!["rui@example.org".into(), "bad address".into()],
            cal: r,
        };
        let (env, raw) = message(
            &out,
            USER,
            &subject("REPLY", Some(1), "Planung für Ü"),
            "ok",
        )
        .unwrap();
        assert_eq!(env.to, ["rui@example.org"]);
        let parsed = invitation(&raw).unwrap();
        assert_eq!(parsed.method, "REPLY");
        let m = MessageParser::default().parse(&raw).unwrap();
        assert_eq!(m.subject(), Some("Accepted: Planung für Ü"));
        assert!(message(&Outgoing { to: vec![], ..out }, USER, "", "").is_none());
    }
}
