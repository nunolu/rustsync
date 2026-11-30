//! iCalendar events ↔ ActiveSync calendar items (MS-ASCAL).
//!
//! Ported from Z-Push 2.7.7 `backend/caldav/caldav.php`
//! (`_ParseVEventToAS`, `_ParseVEventToSyncObject`, `_ParseASEventToVEvent`,
//! `_ParseASToVCalendar`): Sensitivity from `CLASS`, BusyStatus from
//! `X-MICROSOFT-CDO-BUSYSTATUS`/`INTENDEDSTATUS`/`TRANSP`, MeetingStatus
//! from the attendees and `STATUS`, reminders from the first `VALARM`.
//!
//! ActiveSync 16.x, which Z-Push does not speak, differs (MS-ASCAL
//! v20250520): an all-day item has dates without a time zone (2.2.2.1),
//! the location is `airsyncbase:Location` (2.2.2.27), exceptions are named
//! by `airsyncbase:InstanceId` and changed one at a time through Sync
//! Change/Delete with an InstanceId (2.2.2.21, 2.2.2.22), the server makes
//! the UID (2.2.2.46), elements absent from a Change keep their value
//! (MS-ASCMD 2.2.3.24), and changing the series start, end or pattern
//! drops its exceptions (2.2.2.42).
//!
//! Writing merges into the stored object: properties this module does
//! not map (X- properties of other clients, `URL`, `ATTACH`, ...) stay.

// `Option<Option<T>>` is keep / clear / set throughout.
#![allow(clippy::option_option)]

use std::collections::BTreeSet;

use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Timestamp};
use rustsync_eas::codepage::{air_sync_base as asb, calendar as c};
use rustsync_wbxml::Element;

use crate::mail::{BodyPreference, body_type, text_body};
use crate::recur::{Recur, Tags};
use crate::tz::{
    self, IcalTime, Rule, Zone, compact, ical_date, ical_local, parse_device, parse_time,
};
use crate::vobject::{Component, Param, Property};

/// Most exceptions in one item (MS-ASCAL 2.2.2.21).
const MAX_EXCEPTIONS: usize = 256;

/// The recurrence tags of the Calendar code page.
pub const RECUR_TAGS: Tags = Tags {
    page: c::PAGE,
    recurrence: c::RECURRENCE,
    kind: c::TYPE,
    occurrences: c::OCCURRENCES,
    interval: c::INTERVAL,
    week_of_month: c::WEEK_OF_MONTH,
    day_of_week: c::DAY_OF_WEEK,
    month_of_year: c::MONTH_OF_YEAR,
    until: c::UNTIL,
    day_of_month: c::DAY_OF_MONTH,
    first_day_of_week: c::FIRST_DAY_OF_WEEK,
};

/// What a conversion needs to know about the session.
#[derive(Debug, Clone, Copy)]
pub struct Options<'a> {
    /// ActiveSync 16.0 or later.
    pub v16: bool,
    /// The user's address (the organizer of their own meetings).
    pub user: &'a str,
    /// The zone for floating times and, before 16.0, all-day items.
    pub zone: &'a Zone,
    /// Body preferences.
    pub prefs: &'a [BodyPreference],
}

fn el(tag: u8, v: impl Into<String>) -> Element {
    Element::new(c::PAGE, tag).with(v.into().replace('\0', ""))
}

/// The time zones of a calendar object.
fn vtimezones(cal: &Component) -> Vec<&Component> {
    cal.children_named("VTIMEZONE").collect()
}

/// The series (or single event) and its overrides.
pub(crate) fn split(cal: &Component) -> (Option<&Component>, Vec<&Component>) {
    let events: Vec<&Component> = cal.children_named("VEVENT").collect();
    let master = events
        .iter()
        .find(|e| e.prop("RECURRENCE-ID").is_none())
        .or_else(|| events.first())
        .copied();
    let overrides = events
        .into_iter()
        .filter(|e| e.prop("RECURRENCE-ID").is_some() && Some(*e) != master)
        .collect();
    (master, overrides)
}

/// A time property with its zone.
#[derive(Debug, Clone)]
struct When {
    time: IcalTime,
    zone: Zone,
}

impl When {
    fn read(p: &Property, vtz: &[&Component], default: &Zone) -> Option<Self> {
        let time = parse_time(p.value.split(',').next().unwrap_or_default())?;
        let zone = match (p.param_value("TZID"), time) {
            (Some(id), IcalTime::Local(_)) => tz::resolve(id, vtz, default),
            _ => default.clone(),
        };
        Some(Self { time, zone })
    }

    fn ts(&self) -> Timestamp {
        self.time.timestamp(&self.zone)
    }
}

/// Start, end and kind of an event.
#[derive(Debug, Clone)]
struct Times {
    all_day: bool,
    start: When,
    end: When,
}

pub(crate) fn parse_duration(s: &str) -> Option<SignedDuration> {
    let s = s.trim();
    let (neg, s) = match s.as_bytes().first()? {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, s),
    };
    let s = s.strip_prefix(['P', 'p'])?;
    let mut secs: i64 = 0;
    let mut num = String::new();
    let mut in_time = false;
    for ch in s.chars() {
        match ch.to_ascii_uppercase() {
            '0'..='9' => num.push(ch),
            'T' => in_time = true,
            u => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                secs = secs.checked_add(match (u, in_time) {
                    ('W', _) => n.checked_mul(7 * 86_400)?,
                    ('D', _) => n.checked_mul(86_400)?,
                    ('H', true) => n.checked_mul(3600)?,
                    ('M', true) => n.checked_mul(60)?,
                    ('S', true) => n,
                    _ => return None,
                })?;
            }
        }
    }
    if !num.is_empty() {
        return None;
    }
    Some(SignedDuration::from_secs(if neg { -secs } else { secs }))
}

fn times(ev: &Component, vtz: &[&Component], default: &Zone) -> Option<Times> {
    let start = When::read(ev.prop("DTSTART")?, vtz, default)?;
    let ms_all_day = ev
        .text_of("X-MICROSOFT-CDO-ALLDAYEVENT")
        .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    let all_day = match start.time {
        IcalTime::Date(_) => true,
        IcalTime::Local(dt) => ms_all_day && dt.time() == Time::midnight(),
        IcalTime::Utc(_) => false,
    };
    let end = ev
        .prop("DTEND")
        .and_then(|p| When::read(p, vtz, default))
        .or_else(|| {
            let d = parse_duration(&ev.prop("DURATION")?.value)?;
            let ts = start.ts().checked_add(d).ok()?;
            Some(When {
                time: match start.time {
                    IcalTime::Date(_) => IcalTime::Date(start.zone.to_datetime(ts).date()),
                    _ => IcalTime::Utc(ts),
                },
                zone: start.zone.clone(),
            })
        })
        .unwrap_or_else(|| match start.time {
            IcalTime::Date(d) => When {
                time: IcalTime::Date(d.tomorrow().unwrap_or(d)),
                zone: start.zone.clone(),
            },
            _ => start.clone(),
        });
    Some(Times {
        all_day,
        start,
        end,
    })
}

/// The instant the device sees for a time: all-day items are midnight
/// UTC in 16.x and midnight in the user's zone before.
fn device_ts(w: &When, all_day: bool, o: &Options<'_>) -> Timestamp {
    if all_day {
        let d = w.time.date(&w.zone);
        let zone = if o.v16 { &Zone::utc() } else { o.zone };
        zone.to_timestamp(d.to_datetime(Time::midnight()))
    } else {
        w.ts()
    }
}

/// The device form of a time.
fn device_time(w: &When, all_day: bool, o: &Options<'_>) -> String {
    compact(device_ts(w, all_day, o))
}

pub(crate) fn mailto(v: &str) -> String {
    let v = v.trim();
    v.get(..7)
        .filter(|p| p.eq_ignore_ascii_case("mailto:"))
        .map_or(v, |_| &v[7..])
        .trim()
        .to_owned()
}

/// ActiveSync attendee status from `PARTSTAT`.
fn attendee_status(partstat: Option<&str>) -> u8 {
    match partstat.map(str::to_ascii_uppercase).as_deref() {
        Some("TENTATIVE") => 2,
        Some("ACCEPTED") => 3,
        Some("DECLINED") => 4,
        Some("NEEDS-ACTION") => 5,
        _ => 0,
    }
}

fn partstat(status: u8) -> &'static str {
    match status {
        2 => "TENTATIVE",
        3 => "ACCEPTED",
        4 => "DECLINED",
        _ => "NEEDS-ACTION",
    }
}

fn busy_status(ev: &Component) -> u8 {
    let ms = ev
        .text_of("X-MICROSOFT-CDO-INTENDEDSTATUS")
        .or_else(|| ev.text_of("X-MICROSOFT-CDO-BUSYSTATUS"));
    match ms.map(|s| s.to_ascii_uppercase()).as_deref() {
        Some("FREE") => 0,
        Some("TENTATIVE") => 1,
        Some("BUSY") => 2,
        Some("OOF") => 3,
        Some("WORKINGELSEWHERE") => 4,
        _ => match ev
            .text_of("TRANSP")
            .map(|s| s.to_ascii_uppercase())
            .as_deref()
        {
            Some("TRANSPARENT") => 0,
            _ if ev
                .text_of("STATUS")
                .is_some_and(|s| s.eq_ignore_ascii_case("TENTATIVE")) =>
            {
                1
            }
            _ => 2,
        },
    }
}

pub(crate) fn sensitivity(ev: &Component) -> Option<u8> {
    match ev.text_of("CLASS")?.to_ascii_uppercase().as_str() {
        "PUBLIC" => Some(0),
        "PRIVATE" => Some(2),
        "CONFIDENTIAL" => Some(3),
        _ => None,
    }
}

/// Minutes before the start of the first alarm.
fn reminder(ev: &Component, start: Timestamp, end: Timestamp) -> Option<u32> {
    let alarm = ev.children_named("VALARM").next()?;
    let trigger = alarm.prop("TRIGGER")?;
    let at = if trigger
        .param_value("VALUE")
        .is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME"))
    {
        parse_time(&trigger.value)?.timestamp(&Zone::utc())
    } else {
        let d = parse_duration(&trigger.value)?;
        let base = if trigger
            .param_value("RELATED")
            .is_some_and(|r| r.eq_ignore_ascii_case("END"))
        {
            end
        } else {
            start
        };
        base.checked_add(d).ok()?
    };
    let before = start.duration_since(at).as_secs() / 60;
    u32::try_from(before.max(0)).ok()
}

/// The user's own attendee entry.
pub(crate) fn own_attendee<'a>(ev: &'a Component, user: &str) -> Option<&'a Property> {
    ev.props_named("ATTENDEE")
        .find(|a| mailto(&a.value).eq_ignore_ascii_case(user))
}

pub(crate) fn organizer(ev: &Component) -> Option<(String, Option<String>)> {
    let p = ev.prop("ORGANIZER")?;
    let email = mailto(&p.value);
    (!email.is_empty()).then(|| (email, p.param_value("CN").map(str::to_owned)))
}

fn is_organizer(ev: &Component, user: &str) -> bool {
    organizer(ev).is_none_or(|(e, _)| e.eq_ignore_ascii_case(user))
}

fn attendees_element(ev: &Component, user: &str) -> Option<Element> {
    let org = organizer(ev).map(|(e, _)| e);
    let mut out = Element::new(c::PAGE, c::ATTENDEES);
    let mut any = false;
    for a in ev.props_named("ATTENDEE") {
        let email = mailto(&a.value);
        if email.is_empty() || org.as_ref().is_some_and(|o| o.eq_ignore_ascii_case(&email)) {
            continue;
        }
        let kind = match a
            .param_value("CUTYPE")
            .map(str::to_ascii_uppercase)
            .as_deref()
        {
            Some("RESOURCE" | "ROOM") => 3,
            _ => match a
                .param_value("ROLE")
                .map(str::to_ascii_uppercase)
                .as_deref()
            {
                Some("OPT-PARTICIPANT") => 2,
                Some("NON-PARTICIPANT") => 3,
                _ => 1,
            },
        };
        let name = a.param_value("CN").unwrap_or(&email).to_owned();
        let _ = user;
        out = out.with(
            Element::new(c::PAGE, c::ATTENDEE)
                .with(el(c::EMAIL, email))
                .with(el(c::NAME, name))
                .with(el(
                    c::ATTENDEE_STATUS,
                    attendee_status(a.param_value("PARTSTAT")).to_string(),
                ))
                .with(el(c::ATTENDEE_TYPE, kind.to_string())),
        );
        any = true;
    }
    any.then_some(out)
}

pub(crate) fn has_attendees(ev: &Component) -> bool {
    let org = organizer(ev).map(|(e, _)| e);
    ev.props_named("ATTENDEE").any(|a| {
        let e = mailto(&a.value);
        !e.is_empty() && org.as_ref().is_none_or(|o| !o.eq_ignore_ascii_case(&e))
    })
}

fn meeting_status(ev: &Component, user: &str) -> u8 {
    if !has_attendees(ev) {
        return 0;
    }
    let mut s = if is_organizer(ev, user) { 1 } else { 3 };
    if ev
        .text_of("STATUS")
        .is_some_and(|v| v.eq_ignore_ascii_case("CANCELLED"))
    {
        s |= 4;
    }
    s
}

pub(crate) fn categories(ev: &Component) -> Vec<String> {
    ev.props_named("CATEGORIES")
        .flat_map(Property::list)
        .filter(|c| !c.is_empty())
        .collect()
}

fn categories_element(cats: &[String]) -> Element {
    let mut e = Element::new(c::PAGE, c::CATEGORIES);
    for cat in cats {
        e = e.with(el(c::CATEGORY, cat.clone()));
    }
    e
}

fn location_element(loc: &str, o: &Options<'_>) -> Element {
    if o.v16 {
        Element::new(asb::PAGE, asb::LOCATION)
            .with(Element::new(asb::PAGE, asb::DISPLAY_NAME).with(loc.replace('\0', "")))
    } else {
        el(c::LOCATION, loc)
    }
}

pub(crate) fn body_element(text: &str, o: &Options<'_>) -> Element {
    let pref = o.prefs.iter().find(|p| p.kind == body_type::PLAIN);
    text_body(body_type::PLAIN, &text.replace('\0', ""), pref, None)
}

/// The original start of an occurrence as the device names it.
fn instance_time(w: &When, all_day: bool, o: &Options<'_>) -> String {
    device_time(w, all_day, o)
}

/// When the event was stamped, now if it says nothing.
fn dtstamp(ev: &Component) -> Timestamp {
    ev.prop("DTSTAMP")
        .or_else(|| ev.prop("LAST-MODIFIED"))
        .and_then(|p| parse_time(&p.value))
        .map_or_else(Timestamp::now, |t| t.timestamp(&Zone::utc()))
}

/// The event's `RRULE` as an ActiveSync pattern.
fn recurrence(ev: &Component, t: &Times, o: &Options<'_>) -> Option<Recur> {
    let start_local = match t.start.time {
        IcalTime::Date(day) => day.to_datetime(Time::midnight()),
        IcalTime::Local(dt) => dt,
        IcalTime::Utc(ts) => t.start.zone.to_datetime(ts),
    };
    let r = ev.prop("RRULE")?;
    Recur::from_rrule(&r.value, start_local, |u| {
        parse_time(u).map(|x| match x {
            IcalTime::Date(day) => {
                if o.v16 && t.all_day {
                    tz::parse_device(&ical_date(day)).unwrap_or_default()
                } else {
                    o.zone.to_timestamp(day.to_datetime(Time::midnight()))
                }
            }
            other => other.timestamp(&t.start.zone),
        })
    })
}

/// An iCalendar object as `ApplicationData`; `None` without an event.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn application_data(cal: &Component, o: &Options<'_>) -> Option<Element> {
    let vtz = vtimezones(cal);
    let (Some(ev), overrides) = split(cal) else {
        return None;
    };
    let t = times(ev, &vtz, o.zone)?;
    let start_ts = t.start.ts();
    let end_ts = t.end.ts();
    let mut d = Element::new(
        rustsync_eas::codepage::air_sync::PAGE,
        rustsync_eas::codepage::air_sync::DATA,
    );
    if !(o.v16 && t.all_day) {
        let zone = if t.all_day { o.zone } else { &t.start.zone };
        let year = zone.to_datetime(start_ts).year();
        d = d.with(el(c::TIMEZONE, zone.rule(year).to_blob()));
    }
    d = d.with(el(c::ALL_DAY_EVENT, if t.all_day { "1" } else { "0" }));
    if let Some(desc) = ev.text_of("DESCRIPTION").filter(|s| !s.is_empty()) {
        d = d.with(body_element(&desc, o));
    }
    d = d.with(el(c::BUSY_STATUS, busy_status(ev).to_string()));
    let meeting = meeting_status(ev, o.user);
    if let Some((email, name)) = organizer(ev).filter(|_| meeting != 0) {
        d = d.with(el(c::ORGANIZER_NAME, name.unwrap_or_else(|| email.clone())));
        d = d.with(el(c::ORGANIZER_EMAIL, email));
    }
    d = d.with(el(c::DT_STAMP, compact(dtstamp(ev))));
    d = d.with(el(c::END_TIME, device_time(&t.end, t.all_day, o)));
    if let Some(loc) = ev.text_of("LOCATION").filter(|s| !s.is_empty()) {
        d = d.with(location_element(&loc, o));
    }
    if let Some(r) = reminder(ev, start_ts, end_ts) {
        d = d.with(el(c::REMINDER, r.to_string()));
    }
    if let Some(s) = sensitivity(ev) {
        d = d.with(el(c::SENSITIVITY, s.to_string()));
    }
    d = d.with(el(c::SUBJECT, ev.text_of("SUMMARY").unwrap_or_default()));
    d = d.with(el(c::START_TIME, device_time(&t.start, t.all_day, o)));
    if let Some(uid) = ev.text_of("UID") {
        d = d.with(el(c::UID, uid));
    }
    d = d.with(el(c::MEETING_STATUS, meeting.to_string()));
    if let Some(a) = attendees_element(ev, o.user).filter(|_| meeting != 0) {
        d = d.with(a);
    }
    let cats = categories(ev);
    if !cats.is_empty() {
        d = d.with(categories_element(&cats));
    }
    if let Some(r) = &recurrence(ev, &t, o) {
        let until = r.until.map(|u| {
            if t.all_day && o.v16 {
                format!("{}T000000Z", ical_date(Zone::utc().to_datetime(u).date()))
            } else {
                compact(u)
            }
        });
        d = d.with(r.element(&RECUR_TAGS, until, None));
        if let Some(ex) = exceptions_element(ev, &overrides, &vtz, &t, o) {
            d = d.with(ex);
        }
    }
    if meeting & 2 != 0 {
        let own = own_attendee(ev, o.user);
        if own
            .and_then(|a| a.param_value("RSVP"))
            .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"))
        {
            d = d.with(el(c::RESPONSE_REQUESTED, "1"));
        }
        let rt = match attendee_status(own.and_then(|a| a.param_value("PARTSTAT"))) {
            0 => 5,
            s => s,
        };
        d = d.with(el(c::RESPONSE_TYPE, rt.to_string()));
    } else if meeting != 0 {
        d = d.with(el(c::RESPONSE_TYPE, "1"));
    }
    if ev
        .text_of("X-MICROSOFT-DISALLOW-COUNTER")
        .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"))
    {
        d = d.with(el(c::DISALLOW_NEW_TIME_PROPOSAL, "1"));
    }
    Some(d)
}

/// The `GlobalObjId` of a UID: the "vCal-Uid" form of MS-ASEMAIL 2.2.2.37
/// (MS-OXOCAL 2.2.1.27), which clients turn back into the UID.
#[must_use]
pub fn global_obj_id(uid: &str) -> String {
    use base64::Engine as _;
    const CLASS_ID: [u8; 16] = [
        0x04, 0x00, 0x00, 0x00, 0x82, 0x00, 0xE0, 0x00, 0x74, 0xC5, 0xB7, 0x10, 0x1A, 0x82, 0xE0,
        0x08,
    ];
    let mut data = b"vCal-Uid\x01\x00\x00\x00".to_vec();
    data.extend_from_slice(uid.replace('\0', "").as_bytes());
    data.push(0);
    let mut out = CLASS_ID.to_vec();
    // Instance date, creation time, reserved: all zero.
    out.extend_from_slice(&[0; 4 + 8 + 8]);
    let len = u32::try_from(data.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&data);
    base64::engine::general_purpose::STANDARD.encode(out)
}

/// What kind of item an invitation is for (MS-ASEMAIL 2.2.2.39).
fn instance_type(ev: &Component) -> u8 {
    if ev.prop("RRULE").is_some() {
        1
    } else if ev.prop("RECURRENCE-ID").is_some() {
        2
    } else {
        0
    }
}

/// The `email:MeetingRequest` of an invitation (MS-ASEMAIL 2.2.2.48), in
/// schema order. `message_type` is `email2:MeetingMessageType`, which only
/// 14.1 and later know.
///
/// Ported from Z-Push 2.7.7 `backend/imap/mime_calendar.php`
/// (`parse_meeting_calendar`) and `lib/syncobjects/syncmeetingrequest.php`:
/// sensitivity 0 and busy 2 when the invitation says nothing, the smallest
/// reminder, `InstanceType` from `RRULE` and `RECURRENCE-ID`. Unlike
/// Z-Push, `GlobalObjId` is the encoded form the protocol defines rather
/// than the bare UID, and 16.x gets `calendar:UID` and
/// `airsyncbase:Location` instead of `GlobalObjId` and `email:Location`.
#[must_use]
#[allow(clippy::many_single_char_names, clippy::too_many_lines)]
pub fn meeting_request(
    cal: &Component,
    message_type: Option<u8>,
    o: &Options<'_>,
) -> Option<Element> {
    use rustsync_eas::codepage::{email as em, email2 as em2};
    let e = |tag: u8, v: String| Element::new(em::PAGE, tag).with(v.replace('\0', ""));
    let vtz = vtimezones(cal);
    let (Some(ev), _) = split(cal) else {
        return None;
    };
    let t = times(ev, &vtz, o.zone)?;
    let iso = crate::task::iso;
    let mut m = Element::new(em::PAGE, em::MEETING_REQUEST)
        .with(e(
            em::ALL_DAY_EVENT,
            if t.all_day { "1" } else { "0" }.into(),
        ))
        .with(e(em::START_TIME, iso(device_ts(&t.start, t.all_day, o))))
        .with(e(em::DT_STAMP, iso(dtstamp(ev))))
        .with(e(em::END_TIME, iso(device_ts(&t.end, t.all_day, o))))
        .with(e(em::INSTANCE_TYPE, instance_type(ev).to_string()));
    if let Some(loc) = ev.text_of("LOCATION").filter(|s| !s.is_empty()) {
        m = m.with(if o.v16 {
            location_element(&loc, o)
        } else {
            e(em::LOCATION, loc)
        });
    }
    if let Some((email, _)) = organizer(ev) {
        m = m.with(e(em::ORGANIZER, email));
    }
    if let Some(w) = ev
        .prop("RECURRENCE-ID")
        .and_then(|p| When::read(p, &vtz, &t.start.zone))
    {
        m = m.with(e(em::RECURRENCE_ID, iso(device_ts(&w, t.all_day, o))));
    }
    let reminder = ev
        .children_named("VALARM")
        .filter_map(|a| {
            let one = Component {
                children: vec![a.clone()],
                ..Component::new("VEVENT")
            };
            reminder(&one, t.start.ts(), t.end.ts())
        })
        .min();
    if let Some(r) = reminder {
        m = m.with(e(em::REMINDER, (u64::from(r) * 60).to_string()));
    }
    let rsvp = own_attendee(ev, o.user)
        .and_then(|a| a.param_value("RSVP"))
        .is_none_or(|v| !v.eq_ignore_ascii_case("FALSE"));
    m = m.with(e(
        em::RESPONSE_REQUESTED,
        if rsvp { "1" } else { "0" }.into(),
    ));
    if let Some(r) = recurrence(ev, &t, o) {
        // MS-ASEMAIL 2.2.2.62: a sequence, Interval required.
        let mut x = Element::new(em::PAGE, em::RECURRENCE)
            .with(e(em::TYPE, r.kind.to_string()))
            .with(e(em::INTERVAL, r.interval.unwrap_or(1).to_string()));
        if let Some(u) = r.until.filter(|_| r.occurrences.is_none()) {
            x = x.with(e(em::UNTIL, compact(u)));
        }
        let fields = [
            (em::OCCURRENCES, r.occurrences),
            (em::WEEK_OF_MONTH, r.week_of_month.map(u32::from)),
            (em::DAY_OF_MONTH, r.day_of_month.map(u32::from)),
            (em::DAY_OF_WEEK, r.day_of_week.map(u32::from)),
            (em::MONTH_OF_YEAR, r.month_of_year.map(u32::from)),
        ];
        for (tag, v) in fields {
            if let Some(v) = v {
                x = x.with(e(tag, v.to_string()));
            }
        }
        m = m.with(Element::new(em::PAGE, em::RECURRENCES).with(x));
    }
    m = m
        .with(e(em::SENSITIVITY, sensitivity(ev).unwrap_or(0).to_string()))
        .with(e(em::BUSY_STATUS, busy_status(ev).to_string()));
    let zone = if t.all_day { o.zone } else { &t.start.zone };
    let year = zone.to_datetime(t.start.ts()).year();
    m = m.with(e(em::TIME_ZONE, zone.rule(year).to_blob()));
    let uid = ev.text_of("UID").unwrap_or_default();
    if !o.v16 {
        m = m.with(e(em::GLOBAL_OBJ_ID, global_obj_id(&uid)));
    }
    let disallow = ev
        .text_of("X-MICROSOFT-DISALLOW-COUNTER")
        .is_some_and(|v| v.eq_ignore_ascii_case("TRUE"));
    m = m.with(e(
        em::DISALLOW_NEW_TIME_PROPOSAL,
        if disallow { "1" } else { "0" }.into(),
    ));
    if let Some(mt) = message_type {
        m = m.with(Element::new(em2::PAGE, em2::MEETING_MESSAGE_TYPE).with(mt.to_string()));
    }
    if o.v16 {
        m = m.with(el(c::UID, uid));
    }
    Some(m)
}

/// `Exceptions` of a series: `EXDATE`s and overrides.
fn exceptions_element(
    ev: &Component,
    overrides: &[&Component],
    vtz: &[&Component],
    t: &Times,
    o: &Options<'_>,
) -> Option<Element> {
    let mut out = Vec::new();
    let id_tag = |w: &When| {
        if o.v16 {
            Element::new(asb::PAGE, asb::INSTANCE_ID).with(instance_time(w, t.all_day, o))
        } else {
            el(c::EXCEPTION_START_TIME, instance_time(w, t.all_day, o))
        }
    };
    for p in ev.props_named("EXDATE") {
        for v in p.value.split(',') {
            let single = Property {
                value: v.to_owned(),
                ..p.clone()
            };
            if let Some(w) = When::read(&single, vtz, &t.start.zone) {
                out.push(
                    Element::new(c::PAGE, c::EXCEPTION)
                        .with(el(c::DELETED, "1"))
                        .with(id_tag(&w)),
                );
            }
        }
    }
    for x in overrides {
        let Some(rid) = x
            .prop("RECURRENCE-ID")
            .and_then(|p| When::read(p, vtz, &t.start.zone))
        else {
            continue;
        };
        let Some(xt) = times(x, vtz, &t.start.zone) else {
            continue;
        };
        let mut e = Element::new(c::PAGE, c::EXCEPTION).with(id_tag(&rid));
        if let Some(s) = x.text_of("SUMMARY") {
            e = e.with(el(c::SUBJECT, s));
        }
        e = e
            .with(el(c::START_TIME, device_time(&xt.start, t.all_day, o)))
            .with(el(c::END_TIME, device_time(&xt.end, t.all_day, o)));
        if let Some(desc) = x.text_of("DESCRIPTION").filter(|s| !s.is_empty()) {
            e = e.with(body_element(&desc, o));
        }
        if let Some(loc) = x.text_of("LOCATION") {
            e = e.with(location_element(&loc, o));
        }
        e = e
            .with(el(c::BUSY_STATUS, busy_status(x).to_string()))
            .with(el(c::ALL_DAY_EVENT, if t.all_day { "1" } else { "0" }));
        if let Some(r) = reminder(x, xt.start.ts(), xt.end.ts()) {
            e = e.with(el(c::REMINDER, r.to_string()));
        }
        e = e.with(el(c::MEETING_STATUS, meeting_status(x, o.user).to_string()));
        out.push(e);
    }
    if out.is_empty() {
        return None;
    }
    out.truncate(MAX_EXCEPTIONS);
    let mut ex = Element::new(c::PAGE, c::EXCEPTIONS);
    for e in out {
        ex = ex.with(e);
    }
    Some(ex)
}

/// A value from the device: absent, emptied, or set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Field<T> {
    /// Not in the request.
    #[default]
    Absent,
    /// Sent empty.
    Clear,
    /// Sent with a value.
    Set(T),
}

impl<T> Field<T> {
    /// What to do: `None` keeps, `Some(None)` clears, `Some(Some)` sets.
    /// Absent values are kept only when `ghost`.
    pub(crate) fn resolve(self, ghost: bool) -> Option<Option<T>> {
        match self {
            Self::Absent if ghost => None,
            Self::Absent | Self::Clear => Some(None),
            Self::Set(v) => Some(Some(v)),
        }
    }
}

/// An attendee from the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attendee {
    /// Address.
    pub email: String,
    /// Display name.
    pub name: Option<String>,
    /// AttendeeType (1 required, 2 optional, 3 resource).
    pub kind: u8,
    /// AttendeeStatus.
    pub status: Option<u8>,
}

/// One exception from the device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExceptionPatch {
    /// The original start of the occurrence.
    pub original: Option<Timestamp>,
    /// Deleted.
    pub deleted: bool,
    /// The changes to it.
    pub patch: Box<Patch>,
}

/// A calendar item as the device sent it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Patch {
    /// `TimeZone`.
    pub timezone: Option<Rule>,
    /// `AllDayEvent`.
    pub all_day: Option<bool>,
    /// `StartTime`.
    pub start: Option<Timestamp>,
    /// `EndTime`.
    pub end: Option<Timestamp>,
    /// `Subject`.
    pub subject: Field<String>,
    /// `Location`.
    pub location: Field<String>,
    /// Body text.
    pub body: Field<String>,
    /// `BusyStatus`.
    pub busy: Field<u8>,
    /// `Sensitivity`.
    pub sensitivity: Field<u8>,
    /// `Reminder` in minutes.
    pub reminder: Field<u32>,
    /// `Categories`.
    pub categories: Field<Vec<String>>,
    /// `Attendees`.
    pub attendees: Field<Vec<Attendee>>,
    /// `OrganizerEmail`, `OrganizerName` (before 16.0).
    pub organizer: Option<(String, Option<String>)>,
    /// `MeetingStatus`.
    pub meeting_status: Option<u8>,
    /// `Recurrence`.
    pub recurrence: Field<Recur>,
    /// `Exceptions`; `None` when absent.
    pub exceptions: Option<Vec<ExceptionPatch>>,
    /// `UID` (before 16.0) or `ClientUid`.
    pub uid: Option<String>,
    /// `DisallowNewTimeProposal`.
    pub disallow_counter: Option<bool>,
    /// `ResponseRequested`.
    pub response_requested: Option<bool>,
}

pub(crate) fn text_of(e: &Element) -> Option<String> {
    e.text().map(|t| t.replace('\0', ""))
}

pub(crate) fn num<T: std::str::FromStr>(e: &Element) -> Option<T> {
    e.text().and_then(|t| t.trim().parse().ok())
}

pub(crate) fn field_text(e: &Element) -> Field<String> {
    match text_of(e) {
        Some(t) if !t.is_empty() => Field::Set(t),
        _ => Field::Clear,
    }
}

pub(crate) fn field_num<T: std::str::FromStr>(e: &Element) -> Field<T> {
    num(e).map_or(Field::Clear, Field::Set)
}

/// Reads a calendar item from the device's `ApplicationData` (or an
/// `Exception`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn from_application_data(data: &Element) -> Patch {
    let mut p = Patch::default();
    for e in data.elements() {
        match (e.page, e.tag) {
            (c::PAGE, c::TIMEZONE) => {
                p.timezone = e.text().and_then(|b| Rule::from_blob(&b));
            }
            (c::PAGE, c::ALL_DAY_EVENT) => p.all_day = num::<u8>(e).map(|v| v == 1),
            (c::PAGE, c::START_TIME) => p.start = e.text().and_then(|t| parse_device(&t)),
            (c::PAGE, c::END_TIME) => p.end = e.text().and_then(|t| parse_device(&t)),
            (c::PAGE, c::SUBJECT) => p.subject = field_text(e),
            (c::PAGE, c::LOCATION) => p.location = field_text(e),
            (asb::PAGE, asb::LOCATION) => {
                p.location = e
                    .child(asb::PAGE, asb::DISPLAY_NAME)
                    .map_or(Field::Clear, field_text);
            }
            (c::PAGE, c::BODY) => p.body = field_text(e),
            (asb::PAGE, asb::BODY) => {
                p.body = e
                    .child(asb::PAGE, asb::DATA)
                    .map_or(Field::Clear, field_text);
            }
            (c::PAGE, c::BUSY_STATUS) => p.busy = field_num(e),
            (c::PAGE, c::SENSITIVITY) => p.sensitivity = field_num(e),
            (c::PAGE, c::REMINDER) => p.reminder = field_num(e),
            (c::PAGE, c::CATEGORIES) => {
                p.categories = Field::Set(
                    e.elements()
                        .filter(|x| x.page == c::PAGE && x.tag == c::CATEGORY)
                        .filter_map(text_of)
                        .filter(|t| !t.is_empty())
                        .collect(),
                );
            }
            (c::PAGE, c::ATTENDEES) => {
                p.attendees = Field::Set(
                    e.elements()
                        .filter(|x| x.page == c::PAGE && x.tag == c::ATTENDEE)
                        .filter_map(|a| {
                            let email = a.child(c::PAGE, c::EMAIL).and_then(text_of)?;
                            let email = email.trim().to_owned();
                            (!email.is_empty() && !email.contains(['\r', '\n', ':', ';'])).then(
                                || Attendee {
                                    email,
                                    name: a
                                        .child(c::PAGE, c::NAME)
                                        .and_then(text_of)
                                        .filter(|n| !n.is_empty()),
                                    kind: a
                                        .child(c::PAGE, c::ATTENDEE_TYPE)
                                        .and_then(num)
                                        .unwrap_or(1),
                                    status: a.child(c::PAGE, c::ATTENDEE_STATUS).and_then(num),
                                },
                            )
                        })
                        .collect(),
                );
            }
            (c::PAGE, c::ORGANIZER_EMAIL) => {
                if let Some(email) = text_of(e).filter(|t| !t.is_empty()) {
                    let name = p.organizer.take().and_then(|(_, n)| n);
                    p.organizer = Some((email, name));
                }
            }
            (c::PAGE, c::ORGANIZER_NAME) => {
                let name = text_of(e).filter(|t| !t.is_empty());
                match &mut p.organizer {
                    Some((_, n)) => *n = name,
                    None => p.organizer = Some((String::new(), name)),
                }
            }
            (c::PAGE, c::MEETING_STATUS) => p.meeting_status = num(e),
            (c::PAGE, c::RECURRENCE) => {
                p.recurrence = Recur::from_element(e, &RECUR_TAGS, parse_device)
                    .map_or(Field::Clear, Field::Set);
            }
            (c::PAGE, c::EXCEPTIONS) => {
                p.exceptions = Some(
                    e.elements()
                        .filter(|x| x.page == c::PAGE && x.tag == c::EXCEPTION)
                        .take(MAX_EXCEPTIONS)
                        .map(|x| ExceptionPatch {
                            original: x
                                .child(c::PAGE, c::EXCEPTION_START_TIME)
                                .or_else(|| x.child(asb::PAGE, asb::INSTANCE_ID))
                                .and_then(Element::text)
                                .and_then(|t| parse_device(&t)),
                            deleted: x.child(c::PAGE, c::DELETED).and_then(num::<u8>) == Some(1),
                            patch: Box::new(from_application_data(x)),
                        })
                        .collect(),
                );
            }
            (c::PAGE, c::UID | c::CLIENT_UID) => {
                p.uid = text_of(e)
                    .map(|u| u.trim().to_owned())
                    .filter(|u| !u.is_empty());
            }
            (c::PAGE, c::DISALLOW_NEW_TIME_PROPOSAL) => {
                p.disallow_counter = num::<u8>(e).map(|v| v == 1);
            }
            (c::PAGE, c::RESPONSE_REQUESTED) => {
                p.response_requested = num::<u8>(e).map(|v| v == 1);
            }
            _ => {}
        }
    }
    if p.organizer.as_ref().is_some_and(|(e, _)| e.is_empty()) {
        p.organizer = None;
    }
    p
}

pub(crate) fn remove(ev: &mut Component, names: &[&str]) {
    ev.props.retain(|p| !names.contains(&p.name.as_str()));
}

pub(crate) fn set_text(ev: &mut Component, name: &str, v: Option<Option<String>>) {
    if let Some(v) = v {
        remove(ev, &[name]);
        if let Some(v) = v {
            ev.props.push(Property::text(name, &v));
        }
    }
}

/// A time property: `DATE`, UTC or local to the zone.
fn time_prop(name: &str, ts: Timestamp, zone: &Zone, date: Option<Date>) -> Property {
    if let Some(d) = date {
        return Property::raw(name, &ical_date(d)).with_param("VALUE", &["DATE"]);
    }
    if zone.is_utc() {
        Property::raw(name, &compact(ts))
    } else {
        Property::raw(name, &ical_local(zone.to_datetime(ts))).with_param("TZID", &[&zone.tzid()])
    }
}

/// A property in the form of `like` (a `DTSTART`) for another instant.
fn like_prop(name: &str, like: &When, all_day: bool, ts: Timestamp) -> Property {
    if all_day {
        time_prop(name, ts, &like.zone, Some(like.zone.to_datetime(ts).date()))
    } else if matches!(like.time, IcalTime::Utc(_)) {
        Property::raw(name, &compact(ts))
    } else {
        time_prop(name, ts, &like.zone, None)
    }
}

/// The date the device means by an all-day time.
fn device_date(ts: Timestamp, zone: &Zone, v16: bool) -> Date {
    if v16 {
        return Zone::utc().to_datetime(ts).date();
    }
    let local = zone.to_datetime(ts);
    if local.hour() >= 12 {
        local.date().tomorrow().unwrap_or(local.date())
    } else {
        local.date()
    }
}

/// Now, rounded up to the half hour (MS-ASCAL 3.2.4.4).
fn rounded_now() -> Timestamp {
    let s = Timestamp::now().as_second();
    let r = (s + 1799) / 1800 * 1800;
    Timestamp::from_second(r).unwrap_or_default()
}

struct Writer<'a> {
    o: &'a Options<'a>,
    ghost: bool,
    /// TZIDs that need a `VTIMEZONE`.
    zones: Vec<(String, Zone, i16)>,
}

impl Writer<'_> {
    fn note_zone(&mut self, p: &Property, zone: &Zone, ts: Timestamp) {
        if p.param_value("TZID").is_some()
            && !self.zones.iter().any(|(id, _, _)| *id == zone.tzid())
        {
            let year = zone.to_datetime(ts).year();
            self.zones.push((zone.tzid(), zone.clone(), year));
        }
    }

    /// Applies the times; returns whether they changed.
    #[allow(clippy::too_many_lines)]
    fn apply_times(
        &mut self,
        ev: &mut Component,
        p: &Patch,
        old: Option<&Times>,
        inherit_zone: Option<&Zone>,
    ) -> bool {
        if p.start.is_none()
            && p.end.is_none()
            && p.all_day.is_none()
            && p.timezone.is_none()
            && old.is_some()
        {
            return false;
        }
        let all_day = p
            .all_day
            .unwrap_or_else(|| old.is_some_and(|t| t.all_day && (self.ghost || p.start.is_none())));
        let year = p
            .start
            .map_or_else(tz::this_year, |s| Zone::utc().to_datetime(s).year());
        let zone = match (&p.timezone, old, inherit_zone) {
            (Some(rule), _, _) => tz::from_device(rule, self.o.zone, year),
            (None, Some(t), _) if !matches!(t.start.time, IcalTime::Utc(_)) => t.start.zone.clone(),
            (None, _, Some(z)) => z.clone(),
            _ => self.o.zone.clone(),
        };
        let old_start = old.map(|t| t.start.ts());
        let old_len = old.map(|t| t.end.ts().duration_since(t.start.ts()));
        let start = p.start.or(old_start).unwrap_or_else(rounded_now);
        let end = p
            .end
            .or_else(|| old_len.and_then(|l| start.checked_add(l).ok()))
            .unwrap_or_else(|| {
                start
                    .checked_add(SignedDuration::from_mins(if all_day {
                        24 * 60
                    } else {
                        30
                    }))
                    .unwrap_or(start)
            });
        let (sp, ep) = if all_day {
            let sd = device_date(start, &zone, self.o.v16);
            let mut ed = device_date(end, &zone, self.o.v16);
            if ed <= sd {
                ed = sd.tomorrow().unwrap_or(sd);
            }
            (
                time_prop("DTSTART", start, &zone, Some(sd)),
                time_prop("DTEND", end, &zone, Some(ed)),
            )
        } else {
            let end = end.max(start);
            let sp = time_prop("DTSTART", start, &zone, None);
            let ep = time_prop("DTEND", end, &zone, None);
            self.note_zone(&sp, &zone, start);
            (sp, ep)
        };
        let changed = old.is_none_or(|t| {
            ev.prop("DTSTART").map(|x| &x.value) != Some(&sp.value)
                || ev.prop("DTEND").map(|x| &x.value) != Some(&ep.value)
                || t.all_day != all_day
        });
        remove(
            ev,
            &[
                "DTSTART",
                "DTEND",
                "DURATION",
                "X-MICROSOFT-CDO-ALLDAYEVENT",
            ],
        );
        ev.props.push(sp);
        ev.props.push(ep);
        ev.props.push(Property::raw(
            "X-MICROSOFT-CDO-ALLDAYEVENT",
            if all_day { "TRUE" } else { "FALSE" },
        ));
        changed
    }

    fn apply_busy(ev: &mut Component, busy: Option<Option<u8>>, meeting: bool) {
        let Some(b) = busy else { return };
        remove(
            ev,
            &[
                "TRANSP",
                "X-MICROSOFT-CDO-BUSYSTATUS",
                "X-MICROSOFT-CDO-INTENDEDSTATUS",
            ],
        );
        let b = b.unwrap_or(2);
        let (transp, ms) = match b {
            0 => ("TRANSPARENT", "FREE"),
            1 => ("OPAQUE", "TENTATIVE"),
            3 => ("OPAQUE", "OOF"),
            4 => ("TRANSPARENT", "WORKINGELSEWHERE"),
            _ => ("OPAQUE", "BUSY"),
        };
        ev.props.push(Property::raw("TRANSP", transp));
        ev.props.push(Property::raw(
            if meeting {
                "X-MICROSOFT-CDO-INTENDEDSTATUS"
            } else {
                "X-MICROSOFT-CDO-BUSYSTATUS"
            },
            ms,
        ));
    }

    fn apply_reminder(
        ev: &mut Component,
        r: Option<Option<u32>>,
        start: Timestamp,
        end: Timestamp,
    ) {
        let Some(r) = r else { return };
        if r.is_some() && r == reminder(ev, start, end) {
            return;
        }
        ev.children.retain(|c| c.name != "VALARM");
        if let Some(min) = r {
            let mut a = Component::new("VALARM");
            a.props.push(Property::raw("ACTION", "DISPLAY"));
            a.props.push(Property::text(
                "DESCRIPTION",
                &ev.text_of("SUMMARY")
                    .unwrap_or_else(|| "Reminder".to_owned()),
            ));
            a.props.push(
                Property::raw("TRIGGER", &format!("-PT{min}M")).with_param("RELATED", &["START"]),
            );
            ev.children.push(a);
        }
    }

    fn apply_attendees(&self, ev: &mut Component, list: Option<Option<Vec<Attendee>>>) {
        let Some(list) = list else { return };
        let old: Vec<Property> = ev.props_named("ATTENDEE").cloned().collect();
        remove(ev, &["ATTENDEE"]);
        for a in list.unwrap_or_default() {
            let prev = old
                .iter()
                .find(|p| mailto(&p.value).eq_ignore_ascii_case(&a.email));
            let mut p = prev.cloned().unwrap_or_else(|| {
                Property::raw("ATTENDEE", &format!("mailto:{}", a.email))
                    .with_param("PARTSTAT", &[partstat(a.status.unwrap_or(5))])
                    .with_param("RSVP", &["TRUE"])
            });
            p.params
                .retain(|x| x.name != "CN" && x.name != "ROLE" && x.name != "CUTYPE");
            if let Some(n) = &a.name {
                p.params.push(Param {
                    name: "CN".to_owned(),
                    values: vec![n.replace(['"', '\r', '\n'], "")],
                });
            }
            let (role, cutype) = match a.kind {
                2 => ("OPT-PARTICIPANT", "INDIVIDUAL"),
                3 => ("NON-PARTICIPANT", "RESOURCE"),
                _ => ("REQ-PARTICIPANT", "INDIVIDUAL"),
            };
            p.params.push(Param {
                name: "ROLE".to_owned(),
                values: vec![role.to_owned()],
            });
            p.params.push(Param {
                name: "CUTYPE".to_owned(),
                values: vec![cutype.to_owned()],
            });
            ev.props.push(p);
        }
        let _ = self;
    }

    /// Applies everything but times, recurrence and exceptions.
    fn apply_fields(&self, ev: &mut Component, p: &Patch, start: Timestamp, end: Timestamp) {
        let g = self.ghost;
        set_text(ev, "SUMMARY", p.subject.clone().resolve(g));
        set_text(ev, "LOCATION", p.location.clone().resolve(g));
        // A Change without a body keeps it (MS-ASCMD 2.2.3.24).
        set_text(ev, "DESCRIPTION", p.body.clone().resolve(true));
        if let Some(s) = p.sensitivity.clone().resolve(g) {
            remove(ev, &["CLASS"]);
            let class = match s {
                Some(2) => Some("PRIVATE"),
                Some(3) => Some("CONFIDENTIAL"),
                Some(0) => Some("PUBLIC"),
                _ => None,
            };
            if let Some(cl) = class {
                ev.props.push(Property::raw("CLASS", cl));
            }
        }
        if let Some(cats) = p.categories.clone().resolve(g) {
            remove(ev, &["CATEGORIES"]);
            let cats = cats.unwrap_or_default();
            if !cats.is_empty() {
                let v: Vec<String> = cats.iter().map(|c| crate::vobject::escape(c)).collect();
                ev.props.push(Property::raw("CATEGORIES", &v.join(",")));
            }
        }
        self.apply_attendees(ev, p.attendees.clone().resolve(g));
        let meeting = has_attendees(ev);
        if meeting && ev.prop("ORGANIZER").is_none() {
            // Before 16.0 the device may name the organizer; from 16.0 on it
            // is the user (MS-ASCAL 2.2.2.35).
            let (email, name) = match (&p.organizer, self.o.v16) {
                (Some((e, n)), false) => (e.clone(), n.clone()),
                _ => (self.o.user.to_owned(), None),
            };
            let mut org = Property::raw("ORGANIZER", &format!("mailto:{email}"));
            if let Some(n) = name {
                org = org.with_param("CN", &[&n.replace(['"', '\r', '\n'], "")]);
            }
            ev.props.push(org);
        }
        Self::apply_busy(ev, p.busy.clone().resolve(g), meeting);
        if let Some(ms) = p.meeting_status {
            let cancelled = ms & 4 != 0;
            let was = ev
                .text_of("STATUS")
                .is_some_and(|s| s.eq_ignore_ascii_case("CANCELLED"));
            if cancelled != was {
                remove(ev, &["STATUS"]);
                ev.props.push(Property::raw(
                    "STATUS",
                    if cancelled { "CANCELLED" } else { "CONFIRMED" },
                ));
            }
        }
        if let Some(d) = p.disallow_counter {
            remove(ev, &["X-MICROSOFT-DISALLOW-COUNTER"]);
            if d {
                ev.props
                    .push(Property::raw("X-MICROSOFT-DISALLOW-COUNTER", "TRUE"));
            }
        }
        Self::apply_reminder(ev, p.reminder.clone().resolve(g), start, end);
    }
}

pub(crate) fn stamp(ev: &mut Component) {
    let now = compact(Timestamp::now());
    remove(ev, &["DTSTAMP", "LAST-MODIFIED"]);
    ev.props.push(Property::raw("DTSTAMP", &now));
    ev.props.push(Property::raw("LAST-MODIFIED", &now));
}

fn bump_sequence(ev: &mut Component) {
    let next = ev
        .text_of("SEQUENCE")
        .and_then(|s| s.trim().parse::<u32>().ok())
        .map_or(0, |s| s.saturating_add(1));
    if next > 0 || has_attendees(ev) {
        remove(ev, &["SEQUENCE"]);
        ev.props.push(Property::raw("SEQUENCE", &next.to_string()));
    }
}

/// Properties an override copies from its series.
const INHERITED: &[&str] = &[
    "UID",
    "SUMMARY",
    "LOCATION",
    "DESCRIPTION",
    "CLASS",
    "TRANSP",
    "CATEGORIES",
    "ORGANIZER",
    "ATTENDEE",
    "STATUS",
    "X-MICROSOFT-CDO-BUSYSTATUS",
    "X-MICROSOFT-CDO-INTENDEDSTATUS",
];

/// Where an exception goes: the override for `original`, made from the
/// series when there is none.
fn override_for(cal: &Component, master: &Component, rid: &Property) -> (Option<usize>, Component) {
    let vtz = vtimezones(cal);
    let want = When::read(rid, &vtz, &Zone::utc()).map(|w| w.ts());
    let pos = cal.children.iter().position(|x| {
        x.name == "VEVENT"
            && x.prop("RECURRENCE-ID")
                .and_then(|p| When::read(p, &vtz, &Zone::utc()))
                .map(|w| w.ts())
                == want
    });
    if let Some(i) = pos {
        return (Some(i), cal.children[i].clone());
    }
    let mut x = Component::new("VEVENT");
    x.props = master
        .props
        .iter()
        .filter(|p| INHERITED.contains(&p.name.as_str()))
        .cloned()
        .collect();
    x.children = master
        .children
        .iter()
        .filter(|c| c.name == "VALARM")
        .cloned()
        .collect();
    x.props.push(rid.clone());
    (None, x)
}

/// The device's item written into a calendar object.
///
/// `old` is the stored object (or `None` for a new one), `uid` the UID for
/// a new one, and `instance` the occurrence a 16.x Change is for.
#[must_use]
#[allow(clippy::too_many_lines, clippy::many_single_char_names)]
pub fn to_vcalendar(
    p: &Patch,
    old: Option<&Component>,
    uid: &str,
    instance: Option<Timestamp>,
    o: &Options<'_>,
) -> Option<Component> {
    let mut cal = old.cloned().unwrap_or_else(|| {
        let mut c = Component::new("VCALENDAR");
        c.props.push(Property::raw("VERSION", "2.0"));
        c.props.push(Property::text("PRODID", "-//rustsync//EN"));
        c
    });
    let mi = cal
        .children
        .iter()
        .position(|x| x.name == "VEVENT" && x.prop("RECURRENCE-ID").is_none());
    // The series is taken out while its overrides change, and put back.
    let mut master = mi.map_or_else(
        || {
            let mut e = Component::new("VEVENT");
            let id = if o.v16 {
                uid.to_owned()
            } else {
                p.uid.clone().unwrap_or_else(|| uid.to_owned())
            };
            e.props.push(Property::text("UID", &id));
            e
        },
        |i| cal.children.remove(i),
    );
    let vtz_owned: Vec<Component> = vtimezones(&cal).into_iter().cloned().collect();
    let vtz: Vec<&Component> = vtz_owned.iter().collect();
    let old_times = mi.and_then(|_| times(&master, &vtz, o.zone));
    let mut w = Writer {
        o,
        ghost: o.v16,
        zones: Vec::new(),
    };

    if let Some(inst) = instance {
        // One occurrence (16.x).
        let t = old_times.as_ref()?;
        let rid = like_prop("RECURRENCE-ID", &t.start, t.all_day, inst);
        let (pos, mut x) = override_for(&cal, &master, &rid);
        let xt = times(&x, &vtz, o.zone).or_else(|| {
            let len = t.end.ts().duration_since(t.start.ts());
            let mut probe = x.clone();
            probe
                .props
                .push(like_prop("DTSTART", &t.start, t.all_day, inst));
            probe.props.push(like_prop(
                "DTEND",
                &t.end,
                t.all_day,
                inst.checked_add(len).unwrap_or(inst),
            ));
            let r = times(&probe, &vtz, o.zone);
            x = probe;
            r
        })?;
        let mut xw = Writer {
            o,
            ghost: true,
            zones: Vec::new(),
        };
        xw.apply_times(&mut x, p, Some(&xt), Some(&t.start.zone));
        let nt = times(&x, &vtz, o.zone)?;
        xw.apply_fields(&mut x, p, nt.start.ts(), nt.end.ts());
        stamp(&mut x);
        bump_sequence(&mut x);
        w.zones.extend(xw.zones);
        match pos {
            Some(i) => cal.children[i] = x,
            None => cal.children.push(x),
        }
    } else {
        let times_changed = w.apply_times(&mut master, p, old_times.as_ref(), None);
        let nt = times(&master, &vtz, o.zone).or_else(|| {
            // A zone not yet in the object: use the writer's.
            let mut probe_vtz: Vec<Component> = vtz_owned.clone();
            for (id, z, y) in &w.zones {
                if let Some(v) = z.vtimezone(*y) {
                    let _ = id;
                    probe_vtz.push(v);
                }
            }
            let refs: Vec<&Component> = probe_vtz.iter().collect();
            times(&master, &refs, o.zone)
        })?;
        w.apply_fields(&mut master, p, nt.start.ts(), nt.end.ts());

        let old_rrule = master.prop("RRULE").map(|r| r.value.clone());
        if let Some(r) = p.recurrence.clone().resolve(w.ghost) {
            remove(&mut master, &["RRULE"]);
            if let Some(r) = r {
                let all_day = nt.all_day;
                let zone = nt.start.zone.clone();
                let v16 = o.v16;
                let rule = r.to_rrule(|u| {
                    if all_day {
                        ical_date(device_date(u, &zone, v16))
                    } else {
                        compact(u)
                    }
                });
                master.props.push(Property::raw("RRULE", &rule));
            }
        }
        let new_rrule = master.prop("RRULE").map(|r| r.value.clone());
        let pattern_changed = old_times.is_some() && old_rrule != new_rrule;
        if o.v16 && (times_changed || pattern_changed) && old_times.is_some() {
            // MS-ASCAL 2.2.2.22: such a change drops the exceptions.
            remove(&mut master, &["EXDATE"]);
            cal.children
                .retain(|x| !(x.name == "VEVENT" && x.prop("RECURRENCE-ID").is_some()));
        }
        if new_rrule.is_none() {
            remove(&mut master, &["EXDATE", "RDATE"]);
            cal.children
                .retain(|x| !(x.name == "VEVENT" && x.prop("RECURRENCE-ID").is_some()));
        }
        if let (Some(list), Some(_)) = (&p.exceptions, &new_rrule) {
            for ex in list {
                let Some(orig) = ex.original else { continue };
                let rid = like_prop("RECURRENCE-ID", &nt.start, nt.all_day, orig);
                if ex.deleted {
                    let ex_prop = like_prop("EXDATE", &nt.start, nt.all_day, orig);
                    if !master
                        .props_named("EXDATE")
                        .any(|e| e.value == ex_prop.value)
                    {
                        master.props.push(ex_prop);
                    }
                    let vtz2 = vtimezones(&cal);
                    let want = When::read(&rid, &vtz2, &Zone::utc()).map(|x| x.ts());
                    let drop: BTreeSet<usize> = cal
                        .children
                        .iter()
                        .enumerate()
                        .filter(|(_, x)| {
                            x.name == "VEVENT"
                                && x.prop("RECURRENCE-ID")
                                    .and_then(|r| When::read(r, &vtz2, &Zone::utc()))
                                    .map(|w| w.ts())
                                    == want
                        })
                        .map(|(i, _)| i)
                        .collect();
                    let mut i = 0;
                    cal.children.retain(|_| {
                        i += 1;
                        !drop.contains(&(i - 1))
                    });
                    continue;
                }
                let (pos, mut x) = override_for(&cal, &master, &rid);
                let len = nt.end.ts().duration_since(nt.start.ts());
                let base = Times {
                    all_day: nt.all_day,
                    start: When {
                        time: IcalTime::Utc(orig),
                        zone: nt.start.zone.clone(),
                    },
                    end: When {
                        time: IcalTime::Utc(orig.checked_add(len).unwrap_or(orig)),
                        zone: nt.start.zone.clone(),
                    },
                };
                let xt = times(&x, &vtz, o.zone).unwrap_or(base);
                let mut xw = Writer {
                    o,
                    ghost: true,
                    zones: Vec::new(),
                };
                let mut xp = (*ex.patch).clone();
                xp.all_day = Some(nt.all_day);
                if xp.timezone.is_none() {
                    xp.timezone.clone_from(&p.timezone);
                }
                xw.apply_times(&mut x, &xp, Some(&xt), Some(&nt.start.zone));
                let Some(xnt) = times(&x, &vtz, o.zone) else {
                    continue;
                };
                xw.apply_fields(&mut x, &xp, xnt.start.ts(), xnt.end.ts());
                stamp(&mut x);
                w.zones.extend(xw.zones);
                match pos {
                    Some(i) => cal.children[i] = x,
                    None => cal.children.push(x),
                }
            }
        }
        stamp(&mut master);
        if mi.is_some() {
            bump_sequence(&mut master);
        } else if has_attendees(&master) {
            master.props.push(Property::raw("SEQUENCE", "0"));
        }
    }
    let at = mi.unwrap_or(cal.children.len()).min(cal.children.len());
    cal.children.insert(at, master);

    // Time zones the object refers to and does not define.
    for (id, z, y) in std::mem::take(&mut w.zones) {
        let defined = cal
            .children_named("VTIMEZONE")
            .any(|v| v.text_of("TZID").is_some_and(|t| t == id));
        if !defined && let Some(v) = z.vtimezone(y) {
            cal.children.insert(0, v);
        }
    }
    // VTIMEZONEs first, as most clients write them.
    cal.children.sort_by_key(|x| x.name != "VTIMEZONE");
    Some(cal)
}

/// Adds an `EXDATE` for one occurrence (16.x Delete with an InstanceId).
#[must_use]
pub fn delete_instance(cal: &Component, instance: Timestamp, o: &Options<'_>) -> Option<Component> {
    let mut cal = cal.clone();
    let vtz_owned: Vec<Component> = vtimezones(&cal).into_iter().cloned().collect();
    let vtz: Vec<&Component> = vtz_owned.iter().collect();
    let mi = cal
        .children
        .iter()
        .position(|x| x.name == "VEVENT" && x.prop("RECURRENCE-ID").is_none())?;
    let t = times(&cal.children[mi], &vtz, o.zone)?;
    let exdate = like_prop("EXDATE", &t.start, t.all_day, instance);
    let rid = like_prop("RECURRENCE-ID", &t.start, t.all_day, instance);
    let want = When::read(&rid, &vtz, &Zone::utc()).map(|w| w.ts());
    cal.children.retain(|x| {
        !(x.name == "VEVENT"
            && x.prop("RECURRENCE-ID")
                .and_then(|r| When::read(r, &vtz, &Zone::utc()))
                .is_some_and(|w| Some(w.ts()) == want))
    });
    let mi = cal
        .children
        .iter()
        .position(|x| x.name == "VEVENT" && x.prop("RECURRENCE-ID").is_none())?;
    let master = &mut cal.children[mi];
    if !master
        .props_named("EXDATE")
        .any(|e| e.value == exdate.value)
    {
        master.props.push(exdate);
    }
    stamp(master);
    bump_sequence(master);
    Some(cal)
}

/// The UID of a calendar object.
#[must_use]
pub fn uid(cal: &Component) -> Option<String> {
    split(cal).0.and_then(|e| e.text_of("UID"))
}

/// The local start of the first event, for tests and logs.
#[must_use]
pub fn start(cal: &Component, zone: &Zone) -> Option<DateTime> {
    let vtz = vtimezones(cal);
    let t = times(split(cal).0?, &vtz, zone)?;
    Some(t.start.zone.to_datetime(t.start.ts()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::too_many_lines)]

    use super::*;
    use crate::vobject;

    const USER: &str = "ana@example.org";

    fn opts(v16: bool, zone: &Zone) -> Options<'_> {
        Options {
            v16,
            user: USER,
            zone,
            prefs: &[],
        }
    }

    fn field(e: &Element, page: u8, tag: u8) -> Option<String> {
        e.child(page, tag).and_then(Element::text)
    }

    const ROUNDCUBE: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Roundcube//EN\r\n\
BEGIN:VTIMEZONE\r\nTZID:Europe/Luxembourg\r\nBEGIN:STANDARD\r\nDTSTART:19701025T030000\r\n\
RRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\n\
BEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\n\
TZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nUID:weekly-1\r\nDTSTAMP:20261101T100000Z\r\n\
DTSTART;TZID=Europe/Luxembourg:20261102T090000\r\nDTEND;TZID=Europe/Luxembourg:20261102T093000\r\n\
SUMMARY:Stand-up\r\nLOCATION:Room 1\r\nDESCRIPTION:Daily\\nnotes\r\nRRULE:FREQ=WEEKLY;BYDAY=MO,WE\r\n\
EXDATE;TZID=Europe/Luxembourg:20261104T090000\r\nX-RC-KEEP:yes\r\n\
ORGANIZER;CN=Rui:mailto:rui@example.org\r\n\
ATTENDEE;CN=Ana;PARTSTAT=TENTATIVE;RSVP=TRUE;ROLE=REQ-PARTICIPANT:mailto:ana@example.org\r\n\
ATTENDEE;CN=Rui;PARTSTAT=ACCEPTED:mailto:rui@example.org\r\n\
BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT10M\r\nEND:VALARM\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:weekly-1\r\nRECURRENCE-ID;TZID=Europe/Luxembourg:20261109T090000\r\n\
DTSTART;TZID=Europe/Luxembourg:20261109T100000\r\nDTEND;TZID=Europe/Luxembourg:20261109T103000\r\n\
SUMMARY:Stand-up (moved)\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    #[test]
    fn roundcube_series_reaches_the_device() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        let cal = vobject::parse(ROUNDCUBE).unwrap();
        for v16 in [false, true] {
            let d = application_data(&cal, &opts(v16, &zone)).unwrap();
            assert_eq!(field(&d, c::PAGE, c::SUBJECT).as_deref(), Some("Stand-up"));
            assert_eq!(
                field(&d, c::PAGE, c::START_TIME).as_deref(),
                Some("20261102T080000Z")
            );
            assert_eq!(
                field(&d, c::PAGE, c::END_TIME).as_deref(),
                Some("20261102T083000Z")
            );
            assert_eq!(field(&d, c::PAGE, c::ALL_DAY_EVENT).as_deref(), Some("0"));
            assert_eq!(field(&d, c::PAGE, c::UID).as_deref(), Some("weekly-1"));
            assert_eq!(field(&d, c::PAGE, c::REMINDER).as_deref(), Some("10"));
            assert_eq!(field(&d, c::PAGE, c::MEETING_STATUS).as_deref(), Some("3"));
            assert_eq!(field(&d, c::PAGE, c::RESPONSE_TYPE).as_deref(), Some("2"));
            assert_eq!(
                field(&d, c::PAGE, c::RESPONSE_REQUESTED).as_deref(),
                Some("1")
            );
            assert_eq!(
                field(&d, c::PAGE, c::ORGANIZER_EMAIL).as_deref(),
                Some("rui@example.org")
            );
            let tzb = Rule::from_blob(&field(&d, c::PAGE, c::TIMEZONE).unwrap()).unwrap();
            assert!(tzb.same_rules(&zone.rule(2026)));
            // The organizer is not an attendee.
            let att = d.child(c::PAGE, c::ATTENDEES).unwrap();
            assert_eq!(att.elements().count(), 1);
            let r = d.child(c::PAGE, c::RECURRENCE).unwrap();
            assert_eq!(field(r, c::PAGE, c::TYPE).as_deref(), Some("1"));
            assert_eq!(field(r, c::PAGE, c::DAY_OF_WEEK).as_deref(), Some("10"));
            let ex: Vec<&Element> = d
                .child(c::PAGE, c::EXCEPTIONS)
                .unwrap()
                .elements()
                .collect();
            assert_eq!(ex.len(), 2);
            let id = |e: &Element| {
                if v16 {
                    field(e, asb::PAGE, asb::INSTANCE_ID)
                } else {
                    field(e, c::PAGE, c::EXCEPTION_START_TIME)
                }
            };
            assert_eq!(field(ex[0], c::PAGE, c::DELETED).as_deref(), Some("1"));
            assert_eq!(id(ex[0]).as_deref(), Some("20261104T080000Z"));
            assert_eq!(id(ex[1]).as_deref(), Some("20261109T080000Z"));
            assert_eq!(
                field(ex[1], c::PAGE, c::START_TIME).as_deref(),
                Some("20261109T090000Z")
            );
            assert_eq!(
                field(ex[1], c::PAGE, c::SUBJECT).as_deref(),
                Some("Stand-up (moved)")
            );
            if v16 {
                let loc = d.child(asb::PAGE, asb::LOCATION).unwrap();
                assert_eq!(
                    field(loc, asb::PAGE, asb::DISPLAY_NAME).as_deref(),
                    Some("Room 1")
                );
                assert!(d.child(c::PAGE, c::LOCATION).is_none());
            } else {
                assert_eq!(field(&d, c::PAGE, c::LOCATION).as_deref(), Some("Room 1"));
            }
            let body = d.child(asb::PAGE, asb::BODY).unwrap();
            assert_eq!(
                field(body, asb::PAGE, asb::DATA).as_deref(),
                Some("Daily\nnotes")
            );
        }
    }

    #[test]
    fn all_day_events_follow_the_version() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:a\r\nDTSTART;VALUE=DATE:20261224\r\n\
            DTEND;VALUE=DATE:20261226\r\nSUMMARY:Holiday\r\nRRULE:FREQ=YEARLY;UNTIL=20301224\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let cal = vobject::parse(text).unwrap();
        let d14 = application_data(&cal, &opts(false, &zone)).unwrap();
        assert_eq!(field(&d14, c::PAGE, c::ALL_DAY_EVENT).as_deref(), Some("1"));
        assert_eq!(
            field(&d14, c::PAGE, c::START_TIME).as_deref(),
            Some("20261223T230000Z")
        );
        assert!(d14.child(c::PAGE, c::TIMEZONE).is_some());
        let d16 = application_data(&cal, &opts(true, &zone)).unwrap();
        assert_eq!(
            field(&d16, c::PAGE, c::START_TIME).as_deref(),
            Some("20261224T000000Z")
        );
        assert_eq!(
            field(&d16, c::PAGE, c::END_TIME).as_deref(),
            Some("20261226T000000Z")
        );
        assert!(d16.child(c::PAGE, c::TIMEZONE).is_none());
        let r = d16.child(c::PAGE, c::RECURRENCE).unwrap();
        assert_eq!(
            field(r, c::PAGE, c::UNTIL).as_deref(),
            Some("20301224T000000Z")
        );

        // And back: both forms give the same dates.
        for (v16, d) in [(false, &d14), (true, &d16)] {
            let p = from_application_data(d);
            let out = to_vcalendar(&p, None, "new", None, &opts(v16, &zone)).unwrap();
            let ev = out.children_named("VEVENT").next().unwrap();
            assert_eq!(ev.prop("DTSTART").unwrap().value, "20261224", "{v16}");
            assert_eq!(ev.prop("DTEND").unwrap().value, "20261226");
            assert_eq!(
                ev.prop("RRULE").unwrap().value,
                "FREQ=YEARLY;BYMONTH=12;BYMONTHDAY=24;UNTIL=20301224"
            );
        }
    }

    fn device_item(zone_blob: &str) -> Element {
        Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(c::TIMEZONE, zone_blob))
        .with(el(c::ALL_DAY_EVENT, "0"))
        .with(el(c::START_TIME, "20261201T130000Z"))
        .with(el(c::END_TIME, "20261201T140000Z"))
        .with(el(c::SUBJECT, "Lunch"))
        .with(el(c::LOCATION, "Café"))
        .with(el(c::REMINDER, "15"))
        .with(el(c::BUSY_STATUS, "2"))
        .with(el(c::SENSITIVITY, "2"))
        .with(el(c::UID, "dev-uid"))
        .with(
            Element::new(c::PAGE, c::ATTENDEES).with(
                Element::new(c::PAGE, c::ATTENDEE)
                    .with(el(c::EMAIL, "rui@example.org"))
                    .with(el(c::NAME, "Rui"))
                    .with(el(c::ATTENDEE_TYPE, "1")),
            ),
        )
    }

    #[test]
    fn device_events_become_icalendar() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        // iOS sends a rule without a name.
        let mut rule = Zone::named("Europe/Paris").unwrap().rule(2026);
        rule.standard_name.clear();
        rule.daylight_name.clear();
        let p = from_application_data(&device_item(&rule.to_blob()));
        let cal = to_vcalendar(&p, None, "srv-uid", None, &opts(false, &zone)).unwrap();
        let text = cal.to_text();
        assert!(
            text.contains("DTSTART;TZID=Europe/Luxembourg:20261201T140000"),
            "{text}"
        );
        assert!(text.contains("BEGIN:VTIMEZONE"), "{text}");
        assert!(text.contains("UID:dev-uid"), "14.x keeps the device UID");
        assert!(text.contains("TRIGGER;RELATED=START:-PT15M"));
        assert!(text.contains("CLASS:PRIVATE"));
        assert!(text.contains("ORGANIZER:mailto:ana@example.org"));
        let att = cal
            .children_named("VEVENT")
            .next()
            .unwrap()
            .prop("ATTENDEE")
            .unwrap()
            .clone();
        assert_eq!(att.value, "mailto:rui@example.org");
        assert_eq!(att.param_value("CN"), Some("Rui"));
        assert_eq!(att.param_value("PARTSTAT"), Some("NEEDS-ACTION"));
        assert!(text.contains("LOCATION:Café"));
        // It reads back the same.
        let again = vobject::parse(&text).unwrap();
        let d = application_data(&again, &opts(false, &zone)).unwrap();
        assert_eq!(
            field(&d, c::PAGE, c::START_TIME).as_deref(),
            Some("20261201T130000Z")
        );
        assert_eq!(field(&d, c::PAGE, c::MEETING_STATUS).as_deref(), Some("1"));
        assert_eq!(field(&d, c::PAGE, c::RESPONSE_TYPE).as_deref(), Some("1"));

        // 16.x: the server's UID, ghosted Change keeps what is not sent.
        let p16 = from_application_data(&device_item(&rule.to_blob()));
        let cal16 = to_vcalendar(&p16, None, "srv-uid", None, &opts(true, &zone)).unwrap();
        assert_eq!(uid(&cal16).as_deref(), Some("srv-uid"));
        let change = Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(c::SUBJECT, "Long lunch"));
        let changed = to_vcalendar(
            &from_application_data(&change),
            Some(&cal16),
            "x",
            None,
            &opts(true, &zone),
        )
        .unwrap();
        let t = changed.to_text();
        assert!(
            t.contains("SUMMARY:Long lunch") && t.contains("LOCATION:Café") && t.contains("-PT15M"),
            "{t}"
        );
        assert!(t.contains("SEQUENCE:1"), "{t}");
        // 14.x: absent means removed.
        let changed14 = to_vcalendar(
            &from_application_data(&change),
            Some(&cal16),
            "x",
            None,
            &opts(false, &zone),
        )
        .unwrap();
        let t = changed14.to_text();
        assert!(
            t.contains("SUMMARY:Long lunch") && !t.contains("LOCATION") && !t.contains("VALARM"),
            "{t}"
        );
        assert!(
            t.contains("DTSTART;TZID=Europe/Luxembourg:20261201T140000"),
            "times stay: {t}"
        );
    }

    #[test]
    fn exceptions_from_the_device() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        let cal = vobject::parse(ROUNDCUBE).unwrap();
        // 16.x: change one occurrence, then delete another.
        let change = Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(c::SUBJECT, "Special"))
        .with(el(c::START_TIME, "20261116T090000Z"))
        .with(el(c::END_TIME, "20261116T100000Z"));
        let inst = parse_device("20261116T080000Z").unwrap();
        let out = to_vcalendar(
            &from_application_data(&change),
            Some(&cal),
            "x",
            Some(inst),
            &opts(true, &zone),
        )
        .unwrap();
        let t = out.to_text();
        assert!(
            t.contains("RECURRENCE-ID;TZID=Europe/Luxembourg:20261116T090000"),
            "{t}"
        );
        assert!(
            t.contains("DTSTART;TZID=Europe/Luxembourg:20261116T100000"),
            "{t}"
        );
        assert!(t.contains("SUMMARY:Special"));
        assert!(t.contains("X-RC-KEEP:yes"), "unknown properties stay");
        let del = delete_instance(
            &out,
            parse_device("20261109T080000Z").unwrap(),
            &opts(true, &zone),
        )
        .unwrap();
        let t = del.to_text();
        assert!(!t.contains("Stand-up (moved)"), "the override is gone: {t}");
        assert!(
            t.contains("EXDATE;TZID=Europe/Luxembourg:20261109T090000"),
            "{t}"
        );
        let d = application_data(&del, &opts(true, &zone)).unwrap();
        assert_eq!(
            d.child(c::PAGE, c::EXCEPTIONS).unwrap().elements().count(),
            3
        );

        // 14.x: Exceptions in the item.
        let item = Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(c::SUBJECT, "Stand-up"))
        .with(el(c::START_TIME, "20261102T080000Z"))
        .with(el(c::END_TIME, "20261102T083000Z"))
        .with(el(c::TIMEZONE, zone.rule(2026).to_blob()))
        .with(
            Element::new(c::PAGE, c::RECURRENCE)
                .with(el(c::TYPE, "1"))
                .with(el(c::DAY_OF_WEEK, "10")),
        )
        .with(
            Element::new(c::PAGE, c::EXCEPTIONS)
                .with(
                    Element::new(c::PAGE, c::EXCEPTION)
                        .with(el(c::DELETED, "1"))
                        .with(el(c::EXCEPTION_START_TIME, "20261111T080000Z")),
                )
                .with(
                    Element::new(c::PAGE, c::EXCEPTION)
                        .with(el(c::EXCEPTION_START_TIME, "20261118T080000Z"))
                        .with(el(c::LOCATION, "Room 2")),
                ),
        );
        let out = to_vcalendar(
            &from_application_data(&item),
            Some(&cal),
            "x",
            None,
            &opts(false, &zone),
        )
        .unwrap();
        let t = out.to_text();
        assert!(
            t.contains("EXDATE;TZID=Europe/Luxembourg:20261111T090000"),
            "{t}"
        );
        assert!(
            t.contains("EXDATE;TZID=Europe/Luxembourg:20261104T090000"),
            "old EXDATE kept: {t}"
        );
        assert!(
            t.contains("RECURRENCE-ID;TZID=Europe/Luxembourg:20261118T090000"),
            "{t}"
        );
        assert!(t.contains("LOCATION:Room 2"));
        assert!(
            t.contains("Stand-up (moved)"),
            "the untouched exception stays"
        );

        // 16.x: moving the series drops the exceptions.
        let mv = Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(c::START_TIME, "20261102T090000Z"))
        .with(el(c::END_TIME, "20261102T093000Z"));
        let out = to_vcalendar(
            &from_application_data(&mv),
            Some(&cal),
            "x",
            None,
            &opts(true, &zone),
        )
        .unwrap();
        let t = out.to_text();
        assert!(!t.contains("EXDATE") && !t.contains("RECURRENCE-ID"), "{t}");
    }

    #[test]
    fn durations_and_odd_input() {
        assert_eq!(
            parse_duration("-PT15M"),
            Some(SignedDuration::from_mins(-15))
        );
        assert_eq!(
            parse_duration("P1DT2H"),
            Some(SignedDuration::from_secs(93_600))
        );
        assert_eq!(
            parse_duration("P1W"),
            Some(SignedDuration::from_secs(604_800))
        );
        assert_eq!(parse_duration("PT"), Some(SignedDuration::ZERO));
        assert!(parse_duration("P1H").is_none());
        assert!(parse_duration("15M").is_none());
        assert!(parse_duration("P99999999999999999999D").is_none());
        let zone = Zone::utc();
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:d\r\nDTSTART:20261201T100000Z\r\nDURATION:PT45M\r\n\
            BEGIN:VALARM\r\nTRIGGER;RELATED=END:-PT5M\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let d = application_data(&vobject::parse(text).unwrap(), &opts(true, &zone)).unwrap();
        assert_eq!(
            field(&d, c::PAGE, c::END_TIME).as_deref(),
            Some("20261201T104500Z")
        );
        assert_eq!(field(&d, c::PAGE, c::REMINDER).as_deref(), Some("0"));
        assert_eq!(field(&d, c::PAGE, c::MEETING_STATUS).as_deref(), Some("0"));
        assert!(
            application_data(
                &vobject::parse("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap(),
                &opts(true, &zone)
            )
            .is_none()
        );
    }
}
