//! Recurrence rules: iCalendar `RRULE` and the ActiveSync `Recurrence`
//! element of calendar items and tasks.
//!
//! Ported from Z-Push 2.7.7 `backend/caldav/caldav.php` (`_ParseRecurrence`
//! and `_GenerateRecurrence`), with two fixes: week 5 means the last week
//! (`-1`, where Z-Push writes `5SU`), and a set of days with a week
//! (`BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1`, "the last weekday") is kept.
//! Rules ActiveSync cannot express (hourly, several weeks of the month,
//! `BYWEEKNO`, ...) are not sent: the device then sees the first
//! occurrence only.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use rustsync_wbxml::Element;

use crate::tz::{DAYS, rrule_part, split_byday};

/// ActiveSync recurrence types (MS-ASCAL 2.2.2.45).
pub mod kind {
    /// Daily.
    pub const DAILY: u8 = 0;
    /// Weekly.
    pub const WEEKLY: u8 = 1;
    /// Monthly on a day of the month.
    pub const MONTHLY: u8 = 2;
    /// Monthly on the nth weekday.
    pub const MONTHLY_NTH: u8 = 3;
    /// Yearly on a day of a month.
    pub const YEARLY: u8 = 5;
    /// Yearly on the nth weekday of a month.
    pub const YEARLY_NTH: u8 = 6;
}

/// All seven days in a `DayOfWeek` mask.
const ALL_DAYS: u8 = 127;

/// A recurrence as ActiveSync describes it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Recur {
    /// One of [`kind`].
    pub kind: u8,
    /// Every nth period (1 when absent).
    pub interval: Option<u16>,
    /// Number of occurrences.
    pub occurrences: Option<u32>,
    /// Start of the last occurrence.
    pub until: Option<Timestamp>,
    /// Days, bit 0 = Sunday.
    pub day_of_week: Option<u8>,
    /// Day of the month.
    pub day_of_month: Option<u8>,
    /// Week of the month, 1 to 5 (5 = last).
    pub week_of_month: Option<u8>,
    /// Month of the year.
    pub month_of_year: Option<u8>,
    /// First day of the week, 0 = Sunday.
    pub first_day_of_week: Option<u8>,
}

/// The tags of one code page's recurrence elements.
#[derive(Debug, Clone, Copy)]
pub struct Tags {
    /// Code page.
    pub page: u8,
    /// `Recurrence`.
    pub recurrence: u8,
    /// `Type`.
    pub kind: u8,
    /// `Occurrences`.
    pub occurrences: u8,
    /// `Interval`.
    pub interval: u8,
    /// `WeekOfMonth`.
    pub week_of_month: u8,
    /// `DayOfWeek`.
    pub day_of_week: u8,
    /// `MonthOfYear`.
    pub month_of_year: u8,
    /// `Until`.
    pub until: u8,
    /// `DayOfMonth`.
    pub day_of_month: u8,
    /// `FirstDayOfWeek`.
    pub first_day_of_week: u8,
}

fn mask_of(days: &str) -> Option<u8> {
    let mut mask = 0u8;
    for d in days.split(',') {
        let (n, day) = split_byday(d)?;
        if n.is_some() {
            return None;
        }
        mask |= 1 << day;
    }
    Some(mask)
}

fn days_of(mask: u8) -> String {
    DAYS.iter()
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, d)| *d)
        .collect::<Vec<_>>()
        .join(",")
}

fn week_of(n: i8) -> Option<u8> {
    match n {
        1..=4 => u8::try_from(n).ok(),
        // A 5th weekday is not expressible; the last is the closest.
        -1 | 5 => Some(5),
        _ => None,
    }
}

impl Recur {
    /// Reads an RRULE whose series starts at `start` (local time).
    /// `until` converts the rule's `UNTIL` value.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn from_rrule(
        rrule: &str,
        start: DateTime,
        until: impl Fn(&str) -> Option<Timestamp>,
    ) -> Option<Self> {
        let part = |n: &str| rrule_part(rrule, n);
        for unsupported in ["BYSECOND", "BYMINUTE", "BYHOUR", "BYWEEKNO", "BYYEARDAY"] {
            if part(unsupported).is_some() {
                return None;
            }
        }
        let interval = match part("INTERVAL") {
            Some(i) => Some(i.parse::<u16>().ok()?).filter(|i| *i > 1),
            None => None,
        };
        let mut r = Self {
            interval,
            occurrences: part("COUNT").and_then(|c| c.parse().ok()),
            until: part("UNTIL").and_then(|u| until(&u)),
            first_day_of_week: part("WKST")
                .and_then(|w| split_byday(&w))
                .and_then(|(_, d)| u8::try_from(d).ok()),
            ..Self::default()
        };
        let start_dow = 1u8 << start.weekday().to_sunday_zero_offset();
        let start_day = u8::try_from(start.day()).ok()?;
        let start_month = u8::try_from(start.month()).ok()?;
        let byday = part("BYDAY");
        let setpos = part("BYSETPOS");
        let monthday = part("BYMONTHDAY");
        // BYDAY with one ordinal day, or days with one BYSETPOS.
        let nth = |byday: &str| -> Option<(u8, u8)> {
            if let Some(pos) = &setpos {
                let week = week_of(pos.parse().ok()?)?;
                return Some((week, mask_of(byday)?));
            }
            let (n, day) = split_byday(byday)?;
            Some((week_of(n?)?, 1 << day))
        };
        match part("FREQ")?.to_ascii_uppercase().as_str() {
            "DAILY" => match byday {
                None => r.kind = kind::DAILY,
                Some(d) if r.interval.is_none() => {
                    r.kind = kind::WEEKLY;
                    r.day_of_week = Some(mask_of(&d)?);
                }
                Some(_) => return None,
            },
            "WEEKLY" => {
                r.kind = kind::WEEKLY;
                r.day_of_week = Some(match byday {
                    Some(d) => mask_of(&d)?,
                    None => start_dow,
                });
            }
            "MONTHLY" => match (byday, monthday) {
                (Some(d), None) => {
                    let (week, mask) = nth(&d)?;
                    r.kind = kind::MONTHLY_NTH;
                    r.week_of_month = Some(week);
                    r.day_of_week = Some(mask);
                }
                (None, Some(m)) if m.trim() == "-1" => {
                    r.kind = kind::MONTHLY_NTH;
                    r.week_of_month = Some(5);
                    r.day_of_week = Some(ALL_DAYS);
                }
                (None, Some(m)) => {
                    r.kind = kind::MONTHLY;
                    let d: u8 = m.trim().parse().ok()?;
                    r.day_of_month = Some(d).filter(|d| (1..=31).contains(d));
                    r.day_of_month?;
                }
                (None, None) => {
                    r.kind = kind::MONTHLY;
                    r.day_of_month = Some(start_day);
                }
                (Some(_), Some(_)) => return None,
            },
            "YEARLY" => {
                let month = match part("BYMONTH") {
                    Some(m) => m
                        .trim()
                        .parse::<u8>()
                        .ok()
                        .filter(|m| (1..=12).contains(m))?,
                    None => start_month,
                };
                r.month_of_year = Some(month);
                match (byday, monthday) {
                    (Some(d), None) => {
                        let (week, mask) = nth(&d)?;
                        r.kind = kind::YEARLY_NTH;
                        r.week_of_month = Some(week);
                        r.day_of_week = Some(mask);
                    }
                    (None, Some(m)) => {
                        r.kind = kind::YEARLY;
                        r.day_of_month = Some(
                            m.trim()
                                .parse::<u8>()
                                .ok()
                                .filter(|d| (1..=31).contains(d))?,
                        );
                    }
                    (None, None) => {
                        r.kind = kind::YEARLY;
                        r.day_of_month = Some(start_day);
                    }
                    (Some(_), Some(_)) => return None,
                }
            }
            _ => return None,
        }
        Some(r)
    }

    /// The RRULE; `until` writes the `UNTIL` value.
    #[must_use]
    pub fn to_rrule(&self, until: impl Fn(Timestamp) -> String) -> String {
        let mut parts: Vec<String> = Vec::new();
        let nth = |parts: &mut Vec<String>| {
            let week: i8 = match self.week_of_month.unwrap_or(1) {
                w @ 1..=4 => i8::try_from(w).unwrap_or(1),
                _ => -1,
            };
            let mask = self.day_of_week.unwrap_or(1);
            if mask == ALL_DAYS && week == -1 {
                parts.push("BYMONTHDAY=-1".to_owned());
            } else if mask.is_power_of_two() {
                parts.push(format!("BYDAY={week}{}", days_of(mask)));
            } else {
                parts.push(format!("BYDAY={}", days_of(mask)));
                parts.push(format!("BYSETPOS={week}"));
            }
        };
        match self.kind {
            kind::DAILY => {
                parts.push("FREQ=DAILY".to_owned());
                if let Some(m) = self.day_of_week.filter(|m| *m != 0 && *m != ALL_DAYS) {
                    parts.push(format!("BYDAY={}", days_of(m)));
                }
            }
            kind::WEEKLY => {
                parts.push("FREQ=WEEKLY".to_owned());
                if let Some(m) = self.day_of_week.filter(|m| *m != 0) {
                    parts.push(format!("BYDAY={}", days_of(m)));
                }
            }
            kind::MONTHLY => {
                parts.push("FREQ=MONTHLY".to_owned());
                if let Some(d) = self.day_of_month {
                    parts.push(format!("BYMONTHDAY={d}"));
                }
            }
            kind::MONTHLY_NTH => {
                parts.push("FREQ=MONTHLY".to_owned());
                nth(&mut parts);
            }
            kind::YEARLY | kind::YEARLY_NTH => {
                parts.push("FREQ=YEARLY".to_owned());
                if let Some(m) = self.month_of_year {
                    parts.push(format!("BYMONTH={m}"));
                }
                if self.kind == kind::YEARLY_NTH {
                    nth(&mut parts);
                } else if let Some(d) = self.day_of_month {
                    parts.push(format!("BYMONTHDAY={d}"));
                }
            }
            _ => parts.push("FREQ=DAILY".to_owned()),
        }
        if let Some(i) = self.interval.filter(|i| *i > 1) {
            parts.push(format!("INTERVAL={i}"));
        }
        if let Some(c) = self.occurrences {
            parts.push(format!("COUNT={c}"));
        } else if let Some(u) = self.until {
            parts.push(format!("UNTIL={}", until(u)));
        }
        if let Some(d) = self.first_day_of_week {
            parts.push(format!("WKST={}", DAYS[usize::from(d) % 7]));
        }
        parts.join(";")
    }

    /// The `Recurrence` element; `until` is the `Until` value.
    #[must_use]
    pub fn element(&self, t: &Tags, until: Option<String>, first: Option<Element>) -> Element {
        let el = |tag: u8, v: String| Element::new(t.page, tag).with(v);
        let mut e = Element::new(t.page, t.recurrence);
        if let Some(f) = first {
            e = e.with(f);
        }
        e = e.with(el(t.kind, self.kind.to_string()));
        if let Some(o) = self.occurrences {
            e = e.with(el(t.occurrences, o.to_string()));
        }
        if let Some(i) = self.interval {
            e = e.with(el(t.interval, i.to_string()));
        }
        if let Some(w) = self.week_of_month {
            e = e.with(el(t.week_of_month, w.to_string()));
        }
        if let Some(d) = self.day_of_week {
            e = e.with(el(t.day_of_week, d.to_string()));
        }
        if let Some(m) = self.month_of_year {
            e = e.with(el(t.month_of_year, m.to_string()));
        }
        if let Some(u) = until.filter(|_| self.occurrences.is_none()) {
            e = e.with(el(t.until, u));
        }
        if let Some(d) = self.day_of_month {
            e = e.with(el(t.day_of_month, d.to_string()));
        }
        e
    }

    /// Reads a `Recurrence` element; `until` converts the `Until` value.
    #[must_use]
    pub fn from_element(
        e: &Element,
        t: &Tags,
        until: impl Fn(&str) -> Option<Timestamp>,
    ) -> Option<Self> {
        let num = |tag: u8| {
            e.child(t.page, tag)
                .and_then(Element::text)
                .and_then(|v| v.trim().parse::<u32>().ok())
        };
        let small = |tag: u8| num(tag).and_then(|v| u8::try_from(v).ok());
        let r = Self {
            kind: small(t.kind).unwrap_or(kind::DAILY),
            interval: num(t.interval)
                .and_then(|v| u16::try_from(v).ok())
                .filter(|i| *i > 1),
            occurrences: num(t.occurrences).filter(|o| *o > 0),
            until: e
                .child(t.page, t.until)
                .and_then(Element::text)
                .and_then(|u| until(&u)),
            day_of_week: small(t.day_of_week).map(|d| d & ALL_DAYS),
            day_of_month: small(t.day_of_month).filter(|d| (1..=31).contains(d)),
            week_of_month: small(t.week_of_month).filter(|w| (1..=5).contains(w)),
            month_of_year: small(t.month_of_year).filter(|m| (1..=12).contains(m)),
            first_day_of_week: small(t.first_day_of_week).filter(|d| *d <= 6),
        };
        matches!(
            r.kind,
            kind::DAILY
                | kind::WEEKLY
                | kind::MONTHLY
                | kind::MONTHLY_NTH
                | kind::YEARLY
                | kind::YEARLY_NTH
        )
        .then_some(r)
    }
}

/// The date of a timestamp for `UNTIL` of all-day series.
#[must_use]
pub fn until_date(d: Date) -> String {
    crate::tz::ical_date(d)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::too_many_lines)]

    use super::*;
    use crate::tz::{compact, parse_device};

    fn start() -> DateTime {
        // A Monday.
        DateTime::new(2026, 11, 30, 10, 0, 0, 0).unwrap()
    }

    fn round_trip(rrule: &str) -> String {
        let r =
            Recur::from_rrule(rrule, start(), parse_device).unwrap_or_else(|| panic!("{rrule}"));
        r.to_rrule(compact)
    }

    #[test]
    fn rules_map_both_ways() {
        for (rule, same) in [
            ("FREQ=DAILY", "FREQ=DAILY"),
            (
                "FREQ=DAILY;INTERVAL=2;COUNT=5",
                "FREQ=DAILY;INTERVAL=2;COUNT=5",
            ),
            (
                "FREQ=DAILY;BYDAY=MO,TU,WE,TH,FR",
                "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR",
            ),
            ("FREQ=WEEKLY", "FREQ=WEEKLY;BYDAY=MO"),
            (
                "FREQ=WEEKLY;BYDAY=TU,TH;WKST=MO",
                "FREQ=WEEKLY;BYDAY=TU,TH;WKST=MO",
            ),
            ("FREQ=MONTHLY", "FREQ=MONTHLY;BYMONTHDAY=30"),
            ("FREQ=MONTHLY;BYDAY=-1FR", "FREQ=MONTHLY;BYDAY=-1FR"),
            ("FREQ=MONTHLY;BYDAY=2TU", "FREQ=MONTHLY;BYDAY=2TU"),
            ("FREQ=MONTHLY;BYMONTHDAY=-1", "FREQ=MONTHLY;BYMONTHDAY=-1"),
            (
                "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
                "FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1",
            ),
            ("FREQ=YEARLY", "FREQ=YEARLY;BYMONTH=11;BYMONTHDAY=30"),
            (
                "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
                "FREQ=YEARLY;BYMONTH=3;BYDAY=-1SU",
            ),
            (
                "FREQ=WEEKLY;UNTIL=20261231T090000Z",
                "FREQ=WEEKLY;BYDAY=MO;UNTIL=20261231T090000Z",
            ),
        ] {
            assert_eq!(round_trip(rule), same, "{rule}");
        }
        for rule in [
            "FREQ=HOURLY",
            "FREQ=DAILY;BYHOUR=9,17",
            "FREQ=MONTHLY;BYDAY=1MO,3MO",
            "FREQ=YEARLY;BYWEEKNO=20",
            "FREQ=DAILY;INTERVAL=2;BYDAY=MO",
            "INTERVAL=2",
            "FREQ=MONTHLY;BYMONTHDAY=40",
        ] {
            assert!(
                Recur::from_rrule(rule, start(), parse_device).is_none(),
                "{rule}"
            );
        }
    }

    #[test]
    fn elements_map_both_ways() {
        use rustsync_eas::codepage::calendar as c;
        let tags = Tags {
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
        let r = Recur::from_rrule(
            "FREQ=MONTHLY;BYDAY=-1FR;INTERVAL=2;UNTIL=20270101T000000Z",
            start(),
            parse_device,
        )
        .unwrap();
        let e = r.element(&tags, r.until.map(compact), None);
        assert_eq!(Recur::from_element(&e, &tags, parse_device), Some(r));
        let bad =
            Element::new(c::PAGE, c::RECURRENCE).with(Element::new(c::PAGE, c::TYPE).with("4"));
        assert!(Recur::from_element(&bad, &tags, parse_device).is_none());
    }
}
