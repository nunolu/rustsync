//! iCalendar to-dos ↔ ActiveSync tasks (MS-ASTASK).
//!
//! Ported from Z-Push 2.7.7 `backend/caldav/caldav.php`
//! (`_ParseVTodoToSyncObject`, `_ParseASTaskToVTodo`): Importance from
//! `PRIORITY` (1–4 high, 5 normal, 6–9 low), Complete from `STATUS` and
//! `COMPLETED`, the reminder from the first `VALARM`. Task dates come in
//! pairs, the local date (`DueDate`) and the instant (`UtcDueDate`), both
//! in the `dateTime` form of MS-ASDTYPE 2.3. A due date without a time is
//! written as an iCalendar `DATE`, as Roundcube and iOS Reminders expect.

// `Option<Option<T>>` is keep / clear / set, as in `event`.
#![allow(clippy::option_option)]

use jiff::Timestamp;
use jiff::civil::{DateTime, Time};
use rustsync_eas::codepage::{air_sync_base as asb, tasks as t};
use rustsync_wbxml::Element;

use crate::event::{
    Field, Options, body_element, categories, field_num, field_text, num, parse_duration, remove,
    sensitivity, set_text, stamp, text_of,
};
use crate::recur::{Recur, Tags};
use crate::tz::{IcalTime, Zone, compact, ical_date, parse_device, parse_time, resolve};
use crate::vobject::{Component, Property};

/// The recurrence tags of the Tasks code page.
pub const RECUR_TAGS: Tags = Tags {
    page: t::PAGE,
    recurrence: t::RECURRENCE,
    kind: t::TYPE,
    occurrences: t::OCCURRENCES,
    interval: t::INTERVAL,
    week_of_month: t::WEEK_OF_MONTH,
    day_of_week: t::DAY_OF_WEEK,
    month_of_year: t::MONTH_OF_YEAR,
    until: t::UNTIL,
    day_of_month: t::DAY_OF_MONTH,
    first_day_of_week: t::FIRST_DAY_OF_WEEK,
};

fn el(tag: u8, v: impl Into<String>) -> Element {
    Element::new(t::PAGE, tag).with(v.into().replace('\0', ""))
}

/// `2026-11-30T09:00:00.000Z` for an instant.
pub(crate) fn iso(ts: Timestamp) -> String {
    iso_local(Zone::utc().to_datetime(ts))
}

/// The same form for a local time (MS-ASTASK local dates).
fn iso_local(dt: DateTime) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// A to-do date: the local time and the instant.
fn task_time(p: &Property, vtz: &[&Component], zone: &Zone) -> Option<(DateTime, Timestamp)> {
    let time = parse_time(&p.value)?;
    Some(match time {
        IcalTime::Date(d) => {
            let local = d.to_datetime(Time::midnight());
            (local, zone.to_timestamp(local))
        }
        IcalTime::Local(dt) => {
            let z = p
                .param_value("TZID")
                .map_or_else(|| zone.clone(), |id| resolve(id, vtz, zone));
            (dt, z.to_timestamp(dt))
        }
        IcalTime::Utc(ts) => (zone.to_datetime(ts), ts),
    })
}

fn todo(cal: &Component) -> Option<&Component> {
    cal.children_named("VTODO").next()
}

fn importance(todo: &Component) -> u8 {
    match todo
        .text_of("PRIORITY")
        .and_then(|p| p.trim().parse::<u8>().ok())
    {
        Some(1..=4) => 2,
        Some(6..=9) => 0,
        _ => 1,
    }
}

fn is_complete(todo: &Component) -> bool {
    todo.text_of("STATUS")
        .is_some_and(|s| s.eq_ignore_ascii_case("COMPLETED"))
        || todo.prop("COMPLETED").is_some()
}

/// An iCalendar object as task `ApplicationData`; `None` without a to-do.
#[must_use]
pub fn application_data(cal: &Component, o: &Options<'_>) -> Option<Element> {
    let td = todo(cal)?;
    let vtz: Vec<&Component> = cal.children_named("VTIMEZONE").collect();
    let mut d = Element::new(
        rustsync_eas::codepage::air_sync::PAGE,
        rustsync_eas::codepage::air_sync::DATA,
    );
    if let Some(desc) = td.text_of("DESCRIPTION").filter(|s| !s.is_empty()) {
        d = d.with(body_element(&desc, o));
    }
    d = d.with(el(t::SUBJECT, td.text_of("SUMMARY").unwrap_or_default()));
    d = d.with(el(t::IMPORTANCE, importance(td).to_string()));
    let start = td.prop("DTSTART").and_then(|p| task_time(p, &vtz, o.zone));
    let due = td
        .prop("DUE")
        .and_then(|p| task_time(p, &vtz, o.zone))
        .or_else(|| {
            let (local, ts) = start?;
            let dur = parse_duration(&td.prop("DURATION")?.value)?;
            Some((local.checked_add(dur).ok()?, ts.checked_add(dur).ok()?))
        });
    if let Some((local, ts)) = start {
        d = d
            .with(el(t::UTC_START_DATE, iso(ts)))
            .with(el(t::START_DATE, iso_local(local)));
    }
    if let Some((local, ts)) = due {
        d = d
            .with(el(t::UTC_DUE_DATE, iso(ts)))
            .with(el(t::DUE_DATE, iso_local(local)));
    }
    let cats = categories(td);
    if !cats.is_empty() {
        let mut ce = Element::new(t::PAGE, t::CATEGORIES);
        for c in cats {
            ce = ce.with(el(t::CATEGORY, c));
        }
        d = d.with(ce);
    }
    if let (Some(rrule), Some((local, _))) = (td.prop("RRULE"), start.or(due)) {
        let zone = o.zone;
        if let Some(r) = Recur::from_rrule(&rrule.value, local, |u| {
            parse_time(u).map(|x| x.timestamp(zone))
        }) {
            let first = el(t::START, iso_local(local));
            d = d.with(r.element(&RECUR_TAGS, r.until.map(iso), Some(first)));
        }
    }
    let complete = is_complete(td);
    d = d.with(el(t::COMPLETE, if complete { "1" } else { "0" }));
    if complete {
        let at = td
            .prop("COMPLETED")
            .and_then(|p| parse_time(&p.value))
            .map_or_else(Timestamp::now, |x| x.timestamp(o.zone));
        d = d.with(el(t::DATE_COMPLETED, iso(at)));
    }
    if let Some(s) = sensitivity(td) {
        d = d.with(el(t::SENSITIVITY, s.to_string()));
    }
    let alarm = td.children_named("VALARM").next().and_then(|a| {
        let trig = a.prop("TRIGGER")?;
        if trig
            .param_value("VALUE")
            .is_some_and(|v| v.eq_ignore_ascii_case("DATE-TIME"))
        {
            return Some(parse_time(&trig.value)?.timestamp(&Zone::utc()));
        }
        let dur = parse_duration(&trig.value)?;
        let related_end = trig
            .param_value("RELATED")
            .is_some_and(|r| r.eq_ignore_ascii_case("END"));
        let base = if related_end {
            due.or(start)
        } else {
            start.or(due)
        }?;
        base.1.checked_add(dur).ok()
    });
    if let Some(at) = alarm {
        d = d.with(el(t::REMINDER_TIME, iso(at)));
    }
    d = d.with(el(t::REMINDER_SET, if alarm.is_some() { "1" } else { "0" }));
    Some(d)
}

/// A task as the device sent it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Patch {
    /// Subject.
    pub subject: Field<String>,
    /// Body text.
    pub body: Field<String>,
    /// Importance.
    pub importance: Field<u8>,
    /// Start: local and UTC.
    pub start: (Option<DateTime>, Option<Timestamp>),
    /// Due: local and UTC.
    pub due: (Option<DateTime>, Option<Timestamp>),
    /// Categories.
    pub categories: Field<Vec<String>>,
    /// Recurrence.
    pub recurrence: Field<Recur>,
    /// Complete.
    pub complete: Option<bool>,
    /// DateCompleted.
    pub completed: Option<Timestamp>,
    /// Sensitivity.
    pub sensitivity: Field<u8>,
    /// ReminderSet.
    pub reminder_set: Option<bool>,
    /// ReminderTime.
    pub reminder_time: Option<Timestamp>,
}

fn local_of(e: &Element) -> Option<DateTime> {
    let ts = parse_device(&e.text()?)?;
    Some(Zone::utc().to_datetime(ts))
}

/// Reads a task from the device's `ApplicationData`.
#[must_use]
pub fn from_application_data(data: &Element) -> Patch {
    let mut p = Patch::default();
    for e in data.elements() {
        match (e.page, e.tag) {
            (t::PAGE, t::SUBJECT) => p.subject = field_text(e),
            (t::PAGE, t::BODY) => p.body = field_text(e),
            (asb::PAGE, asb::BODY) => {
                p.body = e
                    .child(asb::PAGE, asb::DATA)
                    .map_or(Field::Clear, field_text);
            }
            (t::PAGE, t::IMPORTANCE) => p.importance = field_num(e),
            (t::PAGE, t::START_DATE) => p.start.0 = local_of(e),
            (t::PAGE, t::UTC_START_DATE) => p.start.1 = e.text().and_then(|x| parse_device(&x)),
            (t::PAGE, t::DUE_DATE) => p.due.0 = local_of(e),
            (t::PAGE, t::UTC_DUE_DATE) => p.due.1 = e.text().and_then(|x| parse_device(&x)),
            (t::PAGE, t::CATEGORIES) => {
                p.categories = Field::Set(
                    e.elements()
                        .filter(|x| x.page == t::PAGE && x.tag == t::CATEGORY)
                        .filter_map(text_of)
                        .filter(|x| !x.is_empty())
                        .collect(),
                );
            }
            (t::PAGE, t::RECURRENCE) => {
                p.recurrence = Recur::from_element(e, &RECUR_TAGS, parse_device)
                    .map_or(Field::Clear, Field::Set);
            }
            (t::PAGE, t::COMPLETE) => p.complete = num::<u8>(e).map(|v| v == 1),
            (t::PAGE, t::DATE_COMPLETED) => {
                p.completed = e.text().and_then(|x| parse_device(&x));
            }
            (t::PAGE, t::SENSITIVITY) => p.sensitivity = field_num(e),
            (t::PAGE, t::REMINDER_SET) => p.reminder_set = num::<u8>(e).map(|v| v == 1),
            (t::PAGE, t::REMINDER_TIME) => {
                p.reminder_time = e.text().and_then(|x| parse_device(&x));
            }
            _ => {}
        }
    }
    p
}

/// The device's task written into a calendar object (merged into `old`).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn to_vcalendar(p: &Patch, old: Option<&Component>, uid: &str, o: &Options<'_>) -> Component {
    let mut cal = old.cloned().unwrap_or_else(|| {
        let mut c = Component::new("VCALENDAR");
        c.props.push(Property::raw("VERSION", "2.0"));
        c.props.push(Property::text("PRODID", "-//rustsync//EN"));
        c
    });
    let ti = cal.children.iter().position(|x| x.name == "VTODO");
    let mut td = ti.map_or_else(
        || {
            let mut c = Component::new("VTODO");
            c.props.push(Property::text("UID", uid));
            c
        },
        |i| cal.children[i].clone(),
    );
    // Tasks are not ghosted: absent means removed (MS-ASCMD 2.2.3.24),
    // except the body.
    set_text(&mut td, "SUMMARY", p.subject.clone().resolve(false));
    set_text(&mut td, "DESCRIPTION", p.body.clone().resolve(true));
    if let Some(i) = p.importance.clone().resolve(false) {
        remove(&mut td, &["PRIORITY"]);
        let prio = match i {
            Some(2) => Some("1"),
            Some(0) => Some("9"),
            Some(1) => Some("5"),
            _ => None,
        };
        if let Some(v) = prio {
            td.props.push(Property::raw("PRIORITY", v));
        }
    }
    // Dates: a DATE when every local time given is midnight.
    let date_only = [p.start.0, p.due.0]
        .into_iter()
        .flatten()
        .all(|d| d.time() == Time::midnight());
    let write =
        |td: &mut Component, name: &str, (local, utc): (Option<DateTime>, Option<Timestamp>)| {
            remove(td, &[name]);
            let prop = match (local, utc) {
                (Some(l), _) if date_only => {
                    Some(Property::raw(name, &ical_date(l.date())).with_param("VALUE", &["DATE"]))
                }
                (_, Some(u)) => Some(Property::raw(name, &compact(u))),
                (Some(l), None) => Some(Property::raw(name, &compact(o.zone.to_timestamp(l)))),
                (None, None) => None,
            };
            if let Some(pr) = prop {
                td.props.push(pr);
            }
        };
    remove(&mut td, &["DURATION"]);
    write(&mut td, "DTSTART", p.start);
    write(&mut td, "DUE", p.due);
    if let Some(cats) = p.categories.clone().resolve(false) {
        remove(&mut td, &["CATEGORIES"]);
        let cats = cats.unwrap_or_default();
        if !cats.is_empty() {
            let v: Vec<String> = cats.iter().map(|c| crate::vobject::escape(c)).collect();
            td.props.push(Property::raw("CATEGORIES", &v.join(",")));
        }
    }
    if let Some(r) = p.recurrence.clone().resolve(false) {
        remove(&mut td, &["RRULE"]);
        if let Some(r) = r {
            let rule = r.to_rrule(|u| {
                if date_only {
                    ical_date(o.zone.to_datetime(u).date())
                } else {
                    compact(u)
                }
            });
            td.props.push(Property::raw("RRULE", &rule));
        }
    }
    if let Some(done) = p.complete {
        let was = is_complete(&td);
        if done != was || (done && p.completed.is_some()) {
            remove(&mut td, &["STATUS", "COMPLETED", "PERCENT-COMPLETE"]);
            if done {
                td.props.push(Property::raw("STATUS", "COMPLETED"));
                td.props.push(Property::raw(
                    "COMPLETED",
                    &compact(p.completed.unwrap_or_else(Timestamp::now)),
                ));
                td.props.push(Property::raw("PERCENT-COMPLETE", "100"));
            } else {
                td.props.push(Property::raw("STATUS", "NEEDS-ACTION"));
            }
        }
    }
    if let Some(s) = p.sensitivity.clone().resolve(false) {
        remove(&mut td, &["CLASS"]);
        let class = match s {
            Some(2) => Some("PRIVATE"),
            Some(3) => Some("CONFIDENTIAL"),
            Some(0) => Some("PUBLIC"),
            _ => None,
        };
        if let Some(c) = class {
            td.props.push(Property::raw("CLASS", c));
        }
    }
    match (p.reminder_set, p.reminder_time) {
        (Some(true), Some(at)) => {
            let same = td
                .children_named("VALARM")
                .next()
                .and_then(|a| a.prop("TRIGGER"))
                .is_some_and(|tr| tr.value == compact(at));
            if !same {
                td.children.retain(|c| c.name != "VALARM");
                let mut a = Component::new("VALARM");
                a.props.push(Property::raw("ACTION", "DISPLAY"));
                a.props.push(Property::text(
                    "DESCRIPTION",
                    &td.text_of("SUMMARY")
                        .unwrap_or_else(|| "Reminder".to_owned()),
                ));
                a.props.push(
                    Property::raw("TRIGGER", &compact(at)).with_param("VALUE", &["DATE-TIME"]),
                );
                td.children.push(a);
            }
        }
        (Some(false) | None, _) => td.children.retain(|c| c.name != "VALARM"),
        (Some(true), None) => {}
    }
    stamp(&mut td);
    match ti {
        Some(i) => cal.children[i] = td,
        None => cal.children.push(td),
    }
    cal
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::too_many_lines)]

    use super::*;
    use crate::vobject;

    fn opts(zone: &Zone) -> Options<'_> {
        Options {
            v16: true,
            user: "ana@example.org",
            zone,
            prefs: &[],
        }
    }

    fn field(e: &Element, tag: u8) -> Option<String> {
        e.child(t::PAGE, tag).and_then(Element::text)
    }

    #[test]
    fn todos_reach_the_device_and_come_back() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        let text = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:t1\r\nSUMMARY:Pay rent\r\n\
            DUE;VALUE=DATE:20261201\r\nPRIORITY:1\r\nCATEGORIES:Home\r\nX-RC-FLAG:keep\r\n\
            BEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER;VALUE=DATE-TIME:20261201T080000Z\r\nEND:VALARM\r\n\
            END:VTODO\r\nEND:VCALENDAR\r\n";
        let cal = vobject::parse(text).unwrap();
        let d = application_data(&cal, &opts(&zone)).unwrap();
        assert_eq!(field(&d, t::SUBJECT).as_deref(), Some("Pay rent"));
        assert_eq!(field(&d, t::IMPORTANCE).as_deref(), Some("2"));
        assert_eq!(
            field(&d, t::DUE_DATE).as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
        assert_eq!(
            field(&d, t::UTC_DUE_DATE).as_deref(),
            Some("2026-11-30T23:00:00.000Z")
        );
        assert_eq!(field(&d, t::COMPLETE).as_deref(), Some("0"));
        assert_eq!(field(&d, t::REMINDER_SET).as_deref(), Some("1"));
        assert_eq!(
            field(&d, t::REMINDER_TIME).as_deref(),
            Some("2026-12-01T08:00:00.000Z")
        );

        // The device completes it, with everything else as it was.
        let mut back = from_application_data(&d);
        back.complete = Some(true);
        back.completed = parse_device("2026-11-30T18:00:00.000Z");
        let out = to_vcalendar(&back, Some(&cal), "x", &opts(&zone)).to_text();
        assert!(out.contains("DUE;VALUE=DATE:20261201"), "{out}");
        assert!(
            out.contains("STATUS:COMPLETED") && out.contains("COMPLETED:20261130T180000Z"),
            "{out}"
        );
        assert!(
            out.contains("PRIORITY:1") && out.contains("CATEGORIES:Home"),
            "{out}"
        );
        assert!(out.contains("X-RC-FLAG:keep"));
        assert!(
            out.contains("TRIGGER;VALUE=DATE-TIME:20261201T080000Z"),
            "the alarm stays: {out}"
        );
        let again = application_data(&vobject::parse(&out).unwrap(), &opts(&zone)).unwrap();
        assert_eq!(field(&again, t::COMPLETE).as_deref(), Some("1"));
        assert_eq!(
            field(&again, t::DATE_COMPLETED).as_deref(),
            Some("2026-11-30T18:00:00.000Z")
        );
    }

    #[test]
    fn device_tasks_with_times_and_recurrence() {
        let zone = Zone::named("Europe/Luxembourg").unwrap();
        let data = Element::new(
            rustsync_eas::codepage::air_sync::PAGE,
            rustsync_eas::codepage::air_sync::DATA,
        )
        .with(el(t::SUBJECT, "Water plants"))
        .with(el(t::DUE_DATE, "2026-12-02T18:30:00.000Z"))
        .with(el(t::UTC_DUE_DATE, "2026-12-02T17:30:00.000Z"))
        .with(
            Element::new(t::PAGE, t::RECURRENCE)
                .with(el(t::START, "2026-12-02T18:30:00.000Z"))
                .with(el(t::TYPE, "1"))
                .with(el(t::DAY_OF_WEEK, "8")),
        )
        .with(el(t::COMPLETE, "0"))
        .with(el(t::REMINDER_SET, "0"));
        let out =
            to_vcalendar(&from_application_data(&data), None, "new-uid", &opts(&zone)).to_text();
        assert!(out.contains("UID:new-uid"));
        assert!(out.contains("DUE:20261202T173000Z"), "{out}");
        assert!(out.contains("RRULE:FREQ=WEEKLY;BYDAY=WE"), "{out}");
        assert!(!out.contains("VALARM"));
        let d = application_data(&vobject::parse(&out).unwrap(), &opts(&zone)).unwrap();
        assert_eq!(
            field(&d, t::DUE_DATE).as_deref(),
            Some("2026-12-02T18:30:00.000Z")
        );
        let r = d.child(t::PAGE, t::RECURRENCE).unwrap();
        assert_eq!(
            r.child(t::PAGE, t::START)
                .and_then(Element::text)
                .as_deref(),
            Some("2026-12-02T18:30:00.000Z")
        );
        assert!(
            application_data(
                &vobject::parse("BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n").unwrap(),
                &opts(&zone)
            )
            .is_none()
        );
    }
}
