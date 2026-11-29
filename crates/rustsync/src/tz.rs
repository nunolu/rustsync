//! Time zones and times for calendar items.
//!
//! ActiveSync describes a time zone as one yearly rule, the Windows
//! `TIME_ZONE_INFORMATION` structure (MS-ASDTYPE 2.7.6), sent base64
//! encoded. iCalendar names it with a `TZID`, usually an IANA name, and
//! may carry the rules in a `VTIMEZONE`.
//!
//! As in Z-Push 2.7.7 `backend/caldav/caldav.php` (`_GetTimezoneString`,
//! `tzidFromMSTZ`), a `TZID` becomes the rule of the event's year, and a
//! rule from the device becomes a zone name: the IANA zone whose rule it
//! is. Z-Push matches against a fixed table of Windows zones; here every
//! zone of the time zone database is a candidate, with the name the
//! device sent (which is the IANA name when the rule came from us) and
//! the server's own zone tried first.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::{Offset, TimeZone};

use crate::vobject::{Component, Property};

/// Size of the binary structure.
const BLOB_LEN: usize = 172;

/// A yearly transition: the `week`th `weekday` of `month` at the given
/// local time (as the clock reads before the change). Week 5 is the last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Transition {
    /// 1 to 12.
    pub month: i8,
    /// 1 to 5 (5 = last).
    pub week: i8,
    /// 0 = Sunday.
    pub weekday: i8,
    /// Hour.
    pub hour: i8,
    /// Minute.
    pub minute: i8,
}

impl Transition {
    /// The local time of the transition in `year`.
    fn in_year(self, year: i16) -> Option<DateTime> {
        let first = Date::new(year, self.month, 1).ok()?;
        let wd = Weekday::from_sunday_zero_offset(self.weekday).ok()?;
        let nth = if self.week >= 5 { -1 } else { self.week.max(1) };
        let day = first.nth_weekday_of_month(nth, wd).ok()?;
        DateTime::new(year, self.month, day.day(), self.hour, self.minute, 0, 0).ok()
    }

    fn of(dt: DateTime) -> Self {
        let week = if dt.day() + 7 > dt.days_in_month() {
            5
        } else {
            (dt.day() - 1) / 7 + 1
        };
        Self {
            month: dt.month(),
            week,
            weekday: dt.weekday().to_sunday_zero_offset(),
            hour: dt.hour(),
            minute: dt.minute(),
        }
    }

    /// As an RRULE `BYDAY` value, e.g. `-1SU`.
    fn byday(self) -> String {
        let n = if self.week >= 5 { -1 } else { self.week };
        format!(
            "{n}{}",
            DAYS[usize::try_from(self.weekday).unwrap_or(0) % 7]
        )
    }
}

/// RRULE day names by Sunday-zero offset.
pub const DAYS: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];

/// One yearly time zone rule (`TIME_ZONE_INFORMATION`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Hash)]
pub struct Rule {
    /// Minutes west of UTC: UTC = local + bias.
    pub bias: i32,
    /// Name of standard time (at most 31 characters).
    pub standard_name: String,
    /// Start of standard time; `None` without daylight saving.
    pub standard: Option<Transition>,
    /// Added to `bias` in standard time (normally 0).
    pub standard_bias: i32,
    /// Name of daylight time.
    pub daylight_name: String,
    /// Start of daylight time.
    pub daylight: Option<Transition>,
    /// Added to `bias` in daylight time (normally -60).
    pub daylight_bias: i32,
}

impl Rule {
    /// A fixed offset, in minutes east of UTC.
    #[must_use]
    pub fn fixed(east: i32) -> Self {
        Self {
            bias: -east,
            ..Self::default()
        }
    }

    /// Whether the rules (not the names) are the same.
    #[must_use]
    pub fn same_rules(&self, other: &Self) -> bool {
        let dst = |r: &Self| match (r.standard, r.daylight) {
            (Some(s), Some(d)) if r.daylight_bias != r.standard_bias => {
                Some((s, d, r.standard_bias, r.daylight_bias))
            }
            _ => None,
        };
        let base = |r: &Self| r.bias + if dst(r).is_none() { r.standard_bias } else { 0 };
        base(self) == base(other) && dst(self) == dst(other)
    }

    fn has_dst(&self) -> bool {
        self.standard.is_some()
            && self.daylight.is_some()
            && self.daylight_bias != self.standard_bias
    }

    /// Whether `local` falls in daylight time.
    fn is_dst(&self, local: DateTime) -> bool {
        let (Some(s), Some(d)) = (self.standard, self.daylight) else {
            return false;
        };
        if !self.has_dst() {
            return false;
        }
        let (Some(s), Some(d)) = (s.in_year(local.year()), d.in_year(local.year())) else {
            return false;
        };
        if d < s {
            local >= d && local < s
        } else {
            !(local >= s && local < d)
        }
    }

    fn offset_east(&self, dst: bool) -> i32 {
        -(self.bias
            + if dst {
                self.daylight_bias
            } else {
                self.standard_bias
            })
    }

    /// The instant of a local time.
    #[must_use]
    pub fn to_timestamp(&self, local: DateTime) -> Timestamp {
        let east = self.offset_east(self.is_dst(local));
        offset(east).to_timestamp(local).unwrap_or_default()
    }

    /// The local time of an instant.
    #[must_use]
    pub fn to_datetime(&self, ts: Timestamp) -> DateTime {
        let std = offset(self.offset_east(false)).to_datetime(ts);
        let dst = offset(self.offset_east(true)).to_datetime(ts);
        let (Some(s), Some(d)) = (self.standard, self.daylight) else {
            return std;
        };
        if !self.has_dst() {
            return std;
        }
        let (Some(s), Some(d)) = (s.in_year(std.year()), d.in_year(std.year())) else {
            return std;
        };
        // The daylight start is on the standard clock, the standard start
        // on the daylight clock.
        let in_dst = if d < s {
            std >= d && dst < s
        } else {
            std >= d || dst < s
        };
        if in_dst { dst } else { std }
    }

    /// The base64 `TimeZone` value.
    #[must_use]
    pub fn to_blob(&self) -> String {
        let mut b = Vec::with_capacity(BLOB_LEN);
        b.extend_from_slice(&self.bias.to_le_bytes());
        put_name(&mut b, &self.standard_name);
        put_systemtime(&mut b, self.standard.filter(|_| self.has_dst()));
        b.extend_from_slice(&self.standard_bias.to_le_bytes());
        put_name(&mut b, &self.daylight_name);
        put_systemtime(&mut b, self.daylight.filter(|_| self.has_dst()));
        b.extend_from_slice(&self.daylight_bias.to_le_bytes());
        B64.encode(b)
    }

    /// Reads a base64 `TimeZone` value.
    #[must_use]
    pub fn from_blob(s: &str) -> Option<Self> {
        let b = B64.decode(s.trim()).ok()?;
        if b.len() < BLOB_LEN {
            return None;
        }
        let long = |at: usize| i32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let r = Self {
            bias: long(0),
            standard_name: get_name(&b[4..68]),
            standard: get_systemtime(&b[68..84]),
            standard_bias: long(84),
            daylight_name: get_name(&b[88..152]),
            daylight: get_systemtime(&b[152..168]),
            daylight_bias: long(168),
        };
        // Offsets beyond a day are garbage.
        (r.bias.abs() <= 24 * 60
            && r.daylight_bias.abs() <= 24 * 60
            && r.standard_bias.abs() <= 24 * 60)
            .then_some(r)
    }

    /// A `VTIMEZONE` for this rule.
    #[must_use]
    pub fn to_vtimezone(&self, tzid: &str) -> Component {
        let mut vtz = Component::new("VTIMEZONE");
        vtz.props.push(Property::text("TZID", tzid));
        let std_east = self.offset_east(false);
        let dst_east = self.offset_east(true);
        let part = |name: &str, from: i32, to: i32, t: Option<Transition>| {
            let mut c = Component::new(name);
            let (start, rrule) = match t {
                Some(t) => {
                    let start = t
                        .in_year(1970)
                        .map_or_else(|| "19700101T000000".to_owned(), ical_local);
                    (
                        start,
                        Some(format!(
                            "FREQ=YEARLY;BYMONTH={};BYDAY={}",
                            t.month,
                            t.byday()
                        )),
                    )
                }
                None => ("19700101T000000".to_owned(), None),
            };
            c.props.push(Property::raw("DTSTART", &start));
            if let Some(r) = rrule {
                c.props.push(Property::raw("RRULE", &r));
            }
            c.props
                .push(Property::raw("TZOFFSETFROM", &utc_offset(from)));
            c.props.push(Property::raw("TZOFFSETTO", &utc_offset(to)));
            c
        };
        if self.has_dst() {
            vtz.children
                .push(part("STANDARD", dst_east, std_east, self.standard));
            vtz.children
                .push(part("DAYLIGHT", std_east, dst_east, self.daylight));
        } else {
            vtz.children
                .push(part("STANDARD", std_east, std_east, None));
        }
        vtz
    }

    /// Reads a `VTIMEZONE`: its current standard and daylight parts.
    #[must_use]
    pub fn from_vtimezone(vtz: &Component) -> Option<Self> {
        let std = current_part(vtz, "STANDARD");
        let dst = current_part(vtz, "DAYLIGHT");
        let to = |c: &Component| {
            c.prop("TZOFFSETTO")
                .and_then(|p| parse_utc_offset(&p.value))
        };
        let std_east = std.and_then(to).or_else(|| {
            dst.and_then(|d| {
                d.prop("TZOFFSETFROM")
                    .and_then(|p| parse_utc_offset(&p.value))
            })
        })?;
        let mut r = Self::fixed(std_east);
        if let (Some(s), Some(d)) = (std, dst)
            && let (Some(st), Some(dt), Some(dst_east)) = (transition(s), transition(d), to(d))
        {
            r.standard = Some(st);
            r.daylight = Some(dt);
            r.daylight_bias = std_east - dst_east;
        }
        Some(r)
    }
}

/// The part of a kind that started last (and has not ended).
fn current_part<'a>(vtz: &'a Component, kind: &'a str) -> Option<&'a Component> {
    let now = Timestamp::now();
    vtz.children_named(kind)
        .filter(|c| {
            c.prop("RRULE")
                .and_then(|r| rrule_part(&r.value, "UNTIL"))
                .and_then(|u| parse_time(&u))
                .is_none_or(|u| u.timestamp(&Zone::utc()) > now)
        })
        .max_by_key(|c| c.prop("DTSTART").map(|p| p.value.clone()))
}

/// The yearly transition of a `VTIMEZONE` part.
fn transition(c: &Component) -> Option<Transition> {
    let start = c
        .prop("DTSTART")
        .and_then(|p| match parse_time(&p.value)? {
            IcalTime::Local(dt) => Some(dt),
            _ => None,
        })?;
    let rrule = c.prop("RRULE")?.value.clone();
    if !rrule_part(&rrule, "FREQ").is_some_and(|f| f.eq_ignore_ascii_case("YEARLY")) {
        return None;
    }
    let month = rrule_part(&rrule, "BYMONTH")
        .and_then(|m| m.parse::<i8>().ok())
        .unwrap_or(start.month());
    let byday = rrule_part(&rrule, "BYDAY")?;
    let (n, day) = split_byday(&byday)?;
    let week = match n {
        Some(n) if n < 0 => 5,
        Some(n) => n.clamp(1, 5),
        None => {
            // BYDAY=SU;BYMONTHDAY=8,9,10,11,12,13,14 (the second Sunday).
            let days: Vec<i8> = rrule_part(&rrule, "BYMONTHDAY")?
                .split(',')
                .filter_map(|x| x.trim().parse::<i8>().ok())
                .collect();
            let first = *days.iter().min()?;
            let last = *days.iter().max()?;
            if first < 0 || (first >= 22 && last >= 28) {
                5
            } else {
                (first - 1) / 7 + 1
            }
        }
    };
    Some(Transition {
        month,
        week,
        weekday: day,
        hour: start.hour(),
        minute: start.minute(),
    })
}

/// `-1SU` as (-1, 0); `SU` as (None, 0).
#[must_use]
pub fn split_byday(s: &str) -> Option<(Option<i8>, i8)> {
    let s = s.trim();
    if s.len() < 2 || !s.is_char_boundary(s.len() - 2) {
        return None;
    }
    let (n, d) = s.split_at(s.len() - 2);
    let day = DAYS.iter().position(|x| x.eq_ignore_ascii_case(d))?;
    let n = if n.is_empty() {
        None
    } else {
        Some(n.trim_start_matches('+').parse::<i8>().ok()?)
    };
    Some((n, i8::try_from(day).ok()?))
}

/// One `NAME=value` part of an RRULE.
#[must_use]
pub fn rrule_part(rrule: &str, name: &str) -> Option<String> {
    rrule.split(';').find_map(|p| {
        let (k, v) = p.split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().to_owned())
    })
}

fn put_name(b: &mut Vec<u8>, name: &str) {
    let mut units: Vec<u16> = name.encode_utf16().take(31).collect();
    units.resize(32, 0);
    for u in units {
        b.extend_from_slice(&u.to_le_bytes());
    }
}

fn get_name(b: &[u8]) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn put_systemtime(b: &mut Vec<u8>, t: Option<Transition>) {
    let t = t.map_or([0u16; 8], |t| {
        let w = |v: i8| u16::try_from(v).unwrap_or(0);
        [
            0,
            w(t.month),
            w(t.weekday),
            w(t.week),
            w(t.hour),
            w(t.minute),
            0,
            0,
        ]
    });
    for v in t {
        b.extend_from_slice(&v.to_le_bytes());
    }
}

fn get_systemtime(b: &[u8]) -> Option<Transition> {
    let w = |i: usize| i8::try_from(u16::from_le_bytes([b[i * 2], b[i * 2 + 1]])).ok();
    let t = Transition {
        month: w(1)?,
        weekday: w(2)?,
        week: w(3)?,
        hour: w(4)?,
        minute: w(5)?,
    };
    ((1..=12).contains(&t.month)
        && (0..=6).contains(&t.weekday)
        && (1..=5).contains(&t.week)
        && (0..=23).contains(&t.hour)
        && (0..=59).contains(&t.minute))
    .then_some(t)
}

fn offset(east_minutes: i32) -> Offset {
    Offset::from_seconds(east_minutes.clamp(-25 * 60, 25 * 60) * 60).unwrap_or(Offset::UTC)
}

fn utc_offset(east: i32) -> String {
    let sign = if east < 0 { '-' } else { '+' };
    let a = east.abs();
    format!("{sign}{:02}{:02}", a / 60, a % 60)
}

fn parse_utc_offset(s: &str) -> Option<i32> {
    let s = s.trim();
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    if rest.len() < 4 || !rest.is_ascii() {
        return None;
    }
    let h: i32 = rest[0..2].parse().ok()?;
    let m: i32 = rest[2..4].parse().ok()?;
    Some(sign * (h * 60 + m))
}

/// A time zone: a database zone or a bare rule.
#[derive(Debug, Clone)]
pub enum Zone {
    /// A zone of the time zone database (or UTC).
    Db(TimeZone),
    /// A rule without a database zone, under its `TZID`.
    Rule {
        /// The name it is written under.
        tzid: String,
        /// The rule.
        rule: Rule,
    },
}

impl Zone {
    /// UTC.
    #[must_use]
    pub fn utc() -> Self {
        Self::Db(TimeZone::UTC)
    }

    /// A database zone by IANA name.
    #[must_use]
    pub fn named(name: &str) -> Option<Self> {
        TimeZone::get(name).ok().map(Self::Db)
    }

    /// The zone the server runs in, or UTC.
    #[must_use]
    pub fn system() -> Self {
        TimeZone::try_system().map_or_else(|_| Self::utc(), Self::Db)
    }

    /// Whether this is UTC.
    #[must_use]
    pub fn is_utc(&self) -> bool {
        match self {
            Self::Db(tz) => {
                tz.iana_name().is_none_or(|n| n == "UTC" || n == "Etc/UTC")
                    && tz.to_offset(Timestamp::UNIX_EPOCH) == Offset::UTC
                    && tz.following(Timestamp::UNIX_EPOCH).next().is_none()
            }
            Self::Rule { rule, .. } => !rule.has_dst() && rule.bias + rule.standard_bias == 0,
        }
    }

    /// The `TZID` to write.
    #[must_use]
    pub fn tzid(&self) -> String {
        match self {
            Self::Db(tz) => tz.iana_name().unwrap_or("UTC").to_owned(),
            Self::Rule { tzid, .. } => tzid.clone(),
        }
    }

    /// The instant of a local time.
    #[must_use]
    pub fn to_timestamp(&self, local: DateTime) -> Timestamp {
        match self {
            Self::Db(tz) => tz
                .to_ambiguous_timestamp(local)
                .compatible()
                .unwrap_or_default(),
            Self::Rule { rule, .. } => rule.to_timestamp(local),
        }
    }

    /// The local time of an instant.
    #[must_use]
    pub fn to_datetime(&self, ts: Timestamp) -> DateTime {
        match self {
            Self::Db(tz) => tz.to_datetime(ts),
            Self::Rule { rule, .. } => rule.to_datetime(ts),
        }
    }

    /// The rule in force in `year`.
    #[must_use]
    pub fn rule(&self, year: i16) -> Rule {
        match self {
            Self::Db(tz) => db_rule(tz, year),
            Self::Rule { rule, .. } => rule.clone(),
        }
    }

    /// A `VTIMEZONE` describing the zone around `year`; `None` for UTC.
    #[must_use]
    pub fn vtimezone(&self, year: i16) -> Option<Component> {
        (!self.is_utc()).then(|| self.rule(year).to_vtimezone(&self.tzid()))
    }
}

/// The rule of a database zone in `year`, from its transitions.
fn db_rule(tz: &TimeZone, year: i16) -> Rule {
    let start = Offset::UTC
        .to_timestamp(DateTime::new(year, 1, 1, 0, 0, 0, 0).unwrap_or_default())
        .unwrap_or_default();
    let end = Offset::UTC
        .to_timestamp(DateTime::new(year.saturating_add(1), 1, 1, 0, 0, 0, 0).unwrap_or_default())
        .unwrap_or_default();
    let mut std_t = None;
    let mut dst_t = None;
    let mut std_off = None;
    let mut dst_off = None;
    for t in tz
        .following(start)
        .take_while(|t| t.timestamp() < end)
        .take(8)
    {
        let before = tz.to_offset(
            t.timestamp()
                .checked_sub(jiff::SignedDuration::from_secs(1))
                .unwrap_or(start),
        );
        let local = before.to_datetime(t.timestamp());
        if t.dst().is_dst() {
            dst_t = Some(Transition::of(local));
            dst_off = Some(t.offset().seconds() / 60);
        } else {
            std_t = Some(Transition::of(local));
            std_off = Some(t.offset().seconds() / 60);
        }
    }
    let name: String = tz
        .iana_name()
        .unwrap_or_default()
        .chars()
        .take(31)
        .collect();
    match (std_t, dst_t, std_off, dst_off) {
        (Some(s), Some(d), Some(so), Some(dof)) if so != dof => Rule {
            bias: -so,
            standard_name: name.clone(),
            standard: Some(s),
            standard_bias: 0,
            daylight_name: name,
            daylight: Some(d),
            daylight_bias: so - dof,
        },
        _ => {
            // No daylight saving this year: the offset in the middle of it.
            let mid = Offset::UTC
                .to_timestamp(DateTime::new(year, 7, 1, 0, 0, 0, 0).unwrap_or_default())
                .unwrap_or_default();
            let info = tz.to_offset_info(mid);
            let mut r = if info.dst().is_dst() {
                // Permanent "daylight" (rare): report it as standard.
                Rule::fixed(info.offset().seconds() / 60)
            } else {
                Rule::fixed(tz.to_offset(mid).seconds() / 60)
            };
            r.standard_name = name;
            r
        }
    }
}

/// Windows zone names (CLDR windowsZones, territory 001) for the zones
/// Outlook and Exchange write as `TZID`.
const WINDOWS: &[(&str, &str)] = &[
    ("Dateline Standard Time", "Etc/GMT+12"),
    ("Hawaiian Standard Time", "Pacific/Honolulu"),
    ("Alaskan Standard Time", "America/Anchorage"),
    ("Pacific Standard Time", "America/Los_Angeles"),
    ("Mountain Standard Time", "America/Denver"),
    ("US Mountain Standard Time", "America/Phoenix"),
    ("Central Standard Time", "America/Chicago"),
    ("Eastern Standard Time", "America/New_York"),
    ("Atlantic Standard Time", "America/Halifax"),
    ("Newfoundland Standard Time", "America/St_Johns"),
    ("E. South America Standard Time", "America/Sao_Paulo"),
    ("Argentina Standard Time", "America/Buenos_Aires"),
    ("UTC", "Etc/UTC"),
    ("GMT Standard Time", "Europe/London"),
    ("Greenwich Standard Time", "Atlantic/Reykjavik"),
    ("W. Europe Standard Time", "Europe/Berlin"),
    ("Central Europe Standard Time", "Europe/Budapest"),
    ("Romance Standard Time", "Europe/Paris"),
    ("Central European Standard Time", "Europe/Warsaw"),
    ("W. Central Africa Standard Time", "Africa/Lagos"),
    ("GTB Standard Time", "Europe/Bucharest"),
    ("E. Europe Standard Time", "Europe/Chisinau"),
    ("FLE Standard Time", "Europe/Kiev"),
    ("South Africa Standard Time", "Africa/Johannesburg"),
    ("Israel Standard Time", "Asia/Jerusalem"),
    ("Turkey Standard Time", "Europe/Istanbul"),
    ("Russian Standard Time", "Europe/Moscow"),
    ("Arabian Standard Time", "Asia/Dubai"),
    ("India Standard Time", "Asia/Calcutta"),
    ("China Standard Time", "Asia/Shanghai"),
    ("Singapore Standard Time", "Asia/Singapore"),
    ("Tokyo Standard Time", "Asia/Tokyo"),
    ("Korea Standard Time", "Asia/Seoul"),
    ("AUS Eastern Standard Time", "Australia/Sydney"),
    ("E. Australia Standard Time", "Australia/Brisbane"),
    ("Cen. Australia Standard Time", "Australia/Adelaide"),
    ("W. Australia Standard Time", "Australia/Perth"),
    ("New Zealand Standard Time", "Pacific/Auckland"),
    ("Azores Standard Time", "Atlantic/Azores"),
    ("Morocco Standard Time", "Africa/Casablanca"),
];

/// A database zone for a `TZID` as clients write it: an IANA name, an
/// IANA name behind a prefix (`/mozilla.org/20050126_1/Europe/Berlin`) or
/// a Windows name.
#[must_use]
pub fn lookup(tzid: &str) -> Option<Zone> {
    let tzid = tzid.trim().trim_matches('"');
    if tzid.is_empty() {
        return None;
    }
    if let Some(z) = Zone::named(tzid) {
        return Some(z);
    }
    let parts: Vec<&str> = tzid.split('/').filter(|p| !p.is_empty()).collect();
    for n in (1..=parts.len().min(3)).rev() {
        if let Some(z) = Zone::named(&parts[parts.len() - n..].join("/")) {
            return Some(z);
        }
    }
    WINDOWS
        .iter()
        .find(|(w, _)| w.eq_ignore_ascii_case(tzid))
        .and_then(|(_, i)| Zone::named(i))
}

/// The zone of a `TZID` in a calendar object: the database zone of that
/// name, else the object's own `VTIMEZONE`, else `default`.
#[must_use]
pub fn resolve(tzid: &str, vtimezones: &[&Component], default: &Zone) -> Zone {
    if let Some(z) = lookup(tzid) {
        return z;
    }
    let own = vtimezones
        .iter()
        .find(|v| v.text_of("TZID").is_some_and(|t| t == tzid))
        .and_then(|v| Rule::from_vtimezone(v));
    match own {
        Some(rule) => match match_rule(&rule, default, this_year()) {
            Some(z) => z,
            None => Zone::Rule {
                tzid: tzid.to_owned(),
                rule,
            },
        },
        None => default.clone(),
    }
}

/// The current year (UTC).
#[must_use]
pub fn this_year() -> i16 {
    Offset::UTC.to_datetime(Timestamp::now()).year()
}

/// The zone for a rule from the device.
#[must_use]
pub fn from_device(rule: &Rule, default: &Zone, year: i16) -> Zone {
    match_rule(rule, default, year).unwrap_or_else(|| {
        let east = -(rule.bias + rule.standard_bias);
        let name = if rule.standard_name.trim().is_empty() {
            format!("UTC{}", utc_offset(east))
        } else {
            rule.standard_name.trim().to_owned()
        };
        Zone::Rule {
            tzid: name,
            rule: rule.clone(),
        }
    })
}

/// Database zones by rule, filled as rules are looked up.
type RuleCache = Mutex<HashMap<(Rule, i16), Option<String>>>;

fn rule_cache() -> &'static RuleCache {
    static CACHE: OnceLock<RuleCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The database zone with this rule: the named one, the default, then
/// any other.
fn match_rule(rule: &Rule, default: &Zone, year: i16) -> Option<Zone> {
    let named = [rule.standard_name.as_str(), rule.daylight_name.as_str()]
        .into_iter()
        .filter_map(lookup);
    for z in named.chain(std::iter::once(default.clone())) {
        if z.rule(year).same_rules(rule) {
            return Some(z);
        }
    }
    let key = (
        Rule {
            standard_name: String::new(),
            daylight_name: String::new(),
            ..rule.clone()
        },
        year,
    );
    if let Ok(cache) = rule_cache().lock()
        && let Some(hit) = cache.get(&key)
    {
        return hit.as_deref().and_then(Zone::named);
    }
    let found = jiff::tz::db()
        .available()
        .map(|n| n.as_str().to_owned())
        .filter(|n| n.contains('/') && !n.starts_with("posix/") && !n.starts_with("right/"))
        .find(|n| Zone::named(n).is_some_and(|z| z.rule(year).same_rules(rule)));
    if let Ok(mut cache) = rule_cache().lock() {
        if cache.len() > 1024 {
            cache.clear();
        }
        cache.insert(key, found.clone());
    }
    found.as_deref().and_then(Zone::named)
}

/// An iCalendar `DATE` or `DATE-TIME` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcalTime {
    /// `20261130`.
    Date(Date),
    /// `20261130T100000`: floating, or local to a `TZID`.
    Local(DateTime),
    /// `20261130T100000Z`.
    Utc(Timestamp),
}

impl IcalTime {
    /// The instant, with local times in `zone` and dates at its midnight.
    #[must_use]
    pub fn timestamp(self, zone: &Zone) -> Timestamp {
        match self {
            Self::Date(d) => zone.to_timestamp(d.to_datetime(jiff::civil::Time::midnight())),
            Self::Local(dt) => zone.to_timestamp(dt),
            Self::Utc(t) => t,
        }
    }

    /// The date (in `zone` for instants).
    #[must_use]
    pub fn date(self, zone: &Zone) -> Date {
        match self {
            Self::Date(d) => d,
            Self::Local(dt) => dt.date(),
            Self::Utc(t) => zone.to_datetime(t).date(),
        }
    }
}

/// Parses an iCalendar date or date-time.
#[must_use]
pub fn parse_time(s: &str) -> Option<IcalTime> {
    let s = s.trim();
    if !s.is_ascii() {
        return None;
    }
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i16>().ok());
    let n8 = |a: usize, b: usize| num(a, b).and_then(|x| i8::try_from(x).ok());
    let date = Date::new(num(0, 4)?, n8(4, 6)?, n8(6, 8)?).ok()?;
    if s.len() == 8 {
        return Some(IcalTime::Date(date));
    }
    if s.as_bytes().get(8) != Some(&b'T') || s.len() < 15 {
        return None;
    }
    let dt = DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        n8(9, 11)?,
        n8(11, 13)?,
        n8(13, 15)?.min(59),
        0,
    )
    .ok()?;
    match &s[15..] {
        "" => Some(IcalTime::Local(dt)),
        "Z" | "z" => Offset::UTC.to_timestamp(dt).ok().map(IcalTime::Utc),
        _ => None,
    }
}

/// `YYYYMMDDTHHMMSS` for a local time.
#[must_use]
pub fn ical_local(dt: DateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

/// `YYYYMMDD`.
#[must_use]
pub fn ical_date(d: Date) -> String {
    format!("{:04}{:02}{:02}", d.year(), d.month(), d.day())
}

/// Compact DateTime (MS-ASDTYPE 2.7.2), also the iCalendar UTC form.
#[must_use]
pub fn compact(ts: Timestamp) -> String {
    format!("{}Z", ical_local(Offset::UTC.to_datetime(ts)))
}

/// Reads a device time: Compact DateTime or ISO 8601
/// (`2026-11-30T10:00:00.000Z`), always UTC.
#[must_use]
pub fn parse_device(s: &str) -> Option<Timestamp> {
    let s = s.trim();
    if s.contains('-') {
        if let Ok(t) = s.parse::<Timestamp>() {
            return Some(t);
        }
        let digits: String = s.chars().filter(char::is_ascii_digit).take(14).collect();
        if digits.len() < 8 {
            return None;
        }
        let compactish = if digits.len() >= 14 {
            format!("{}T{}Z", &digits[..8], &digits[8..14])
        } else {
            format!("{}T000000Z", &digits[..8])
        };
        return parse_device(&compactish);
    }
    match parse_time(s)? {
        IcalTime::Utc(t) => Some(t),
        IcalTime::Local(dt) => Offset::UTC.to_timestamp(dt).ok(),
        IcalTime::Date(d) => Offset::UTC
            .to_timestamp(d.to_datetime(jiff::civil::Time::midnight()))
            .ok(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::too_many_lines)]

    use super::*;

    fn dt(s: &str) -> DateTime {
        match parse_time(s).unwrap() {
            IcalTime::Local(d) => d,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn database_rules_round_trip_through_the_blob() {
        let berlin = Zone::named("Europe/Berlin").unwrap();
        let r = berlin.rule(2026);
        assert_eq!(r.bias, -60);
        assert_eq!(r.daylight_bias, -60);
        assert_eq!(
            r.daylight,
            Some(Transition {
                month: 3,
                week: 5,
                weekday: 0,
                hour: 2,
                minute: 0
            })
        );
        assert_eq!(
            r.standard,
            Some(Transition {
                month: 10,
                week: 5,
                weekday: 0,
                hour: 3,
                minute: 0
            })
        );
        let blob = r.to_blob();
        assert_eq!(B64.decode(&blob).unwrap().len(), BLOB_LEN);
        let back = Rule::from_blob(&blob).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.standard_name, "Europe/Berlin");
        // Back to the same zone, by name and by rule.
        let z = from_device(&back, &Zone::utc(), 2026);
        assert_eq!(z.tzid(), "Europe/Berlin");
        let anon = Rule {
            standard_name: String::new(),
            daylight_name: String::new(),
            ..back
        };
        let z = from_device(&anon, &Zone::named("Europe/Luxembourg").unwrap(), 2026);
        assert_eq!(z.tzid(), "Europe/Luxembourg", "the default zone wins");
        assert!(
            from_device(&anon, &Zone::utc(), 2026)
                .rule(2026)
                .same_rules(&anon)
        );

        // Southern hemisphere and no-DST zones.
        let syd = Zone::named("Australia/Sydney").unwrap().rule(2026);
        assert_eq!(syd.bias, -600);
        assert_eq!(syd.daylight.unwrap().month, 10);
        assert_eq!(syd.standard.unwrap().month, 4);
        let tokyo = Zone::named("Asia/Tokyo").unwrap().rule(2026);
        assert_eq!(
            (tokyo.bias, tokyo.standard, tokyo.daylight),
            (-540, None, None)
        );
    }

    #[test]
    fn rules_convert_like_the_database() {
        for name in [
            "Europe/Berlin",
            "America/New_York",
            "Australia/Sydney",
            "Asia/Kolkata",
        ] {
            let z = Zone::named(name).unwrap();
            let r = z.rule(2026);
            for s in [
                "20260115T120000",
                "20260329T013000",
                "20260329T033000",
                "20260701T090000",
                "20261025T040000",
                "20261231T235900",
            ] {
                let local = dt(s);
                assert_eq!(r.to_timestamp(local), z.to_timestamp(local), "{name} {s}");
                let ts = z.to_timestamp(local);
                assert_eq!(r.to_datetime(ts), z.to_datetime(ts), "{name} {s}");
            }
        }
    }

    #[test]
    fn vtimezones_are_read_and_written() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VTIMEZONE\r\nTZID:Custom\r\n\
            BEGIN:STANDARD\r\nDTSTART:19701025T030000\r\nRRULE:FREQ=YEARLY;BYMONTH=10;BYDAY=-1SU\r\n\
            TZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nEND:STANDARD\r\n\
            BEGIN:DAYLIGHT\r\nDTSTART:19700329T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU\r\n\
            TZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\nEND:VCALENDAR\r\n";
        let cal = crate::vobject::parse(text).unwrap();
        let vtz = &cal.children[0];
        let r = Rule::from_vtimezone(vtz).unwrap();
        let berlin = Zone::named("Europe/Berlin").unwrap();
        assert!(r.same_rules(&berlin.rule(2026)));
        // An unknown TZID with a known rule becomes that database zone.
        let z = resolve("Custom", &[vtz], &Zone::named("Europe/Paris").unwrap());
        assert_eq!(z.tzid(), "Europe/Paris");
        assert_eq!(
            resolve("W. Europe Standard Time", &[], &Zone::utc()).tzid(),
            "Europe/Berlin"
        );
        assert_eq!(
            resolve(
                "/mozilla.org/20050126_1/America/New_York",
                &[],
                &Zone::utc()
            )
            .tzid(),
            "America/New_York"
        );
        // Written and read again.
        let out = r.to_vtimezone("X");
        let again = Rule::from_vtimezone(&out).unwrap();
        assert!(again.same_rules(&r));
        // Older style: BYDAY=SU with BYMONTHDAY.
        let old = text.replace("BYDAY=-1SU", "BYDAY=SU;BYMONTHDAY=25,26,27,28,29,30,31");
        let cal = crate::vobject::parse(&old).unwrap();
        assert!(
            Rule::from_vtimezone(&cal.children[0])
                .unwrap()
                .same_rules(&r)
        );
    }

    #[test]
    fn times_parse() {
        assert_eq!(
            compact(parse_device("2026-11-30T10:00:00.000Z").unwrap()),
            "20261130T100000Z"
        );
        assert_eq!(
            compact(parse_device("20261130T100000Z").unwrap()),
            "20261130T100000Z"
        );
        assert_eq!(
            compact(parse_device("20261130").unwrap()),
            "20261130T000000Z"
        );
        assert!(parse_time("2026113").is_none());
        assert!(parse_time("20261332").is_none());
        assert!(parse_time("20261130T1000").is_none());
        assert!(Rule::from_blob("AAAA").is_none());
        assert_eq!(split_byday("-1SU"), Some((Some(-1), 0)));
        assert_eq!(split_byday("+2mo"), Some((Some(2), 1)));
        assert_eq!(split_byday("XX"), None);
        assert_eq!(split_byday("é"), None);
    }
}
