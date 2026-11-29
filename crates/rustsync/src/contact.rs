//! Contacts: vCard to ActiveSync `Contacts` and back (MS-ASCNTC).
//!
//! The field mapping is ported from Z-Push 2.7.7
//! `backend/carddav/carddav.php` (`ParseFromVCard`, `ParseToVCard`):
//! FN to FileAs, N to the name parts, the first three EMAILs, TEL by type
//! (car, pager, cell, main, assistant, text, home/work with fax, then
//! home, home 2 and radio for untyped numbers), ADR home/work/other, ORG,
//! TITLE (or ROLE), URL, NICKNAME, BDAY, NOTE, CATEGORIES and PHOTO.
//! Added beyond Z-Push: the department (second ORG part), ANNIVERSARY,
//! IMPP, and the Apple/Evolution `X-` names for spouse, assistant and
//! manager.
//!
//! Unlike Z-Push, which writes a new vCard from the device's fields alone,
//! a change from the device is merged into the stored vCard: properties
//! that fed an ActiveSync field are replaced, everything else (UID, extra
//! phone numbers, labels, properties of other clients) is kept.

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, NaiveDate, Timelike as _};
use rustsync_eas::codepage::{air_sync_base as asb, contacts as c, contacts2 as c2};
use rustsync_wbxml::Element;

use crate::mail::{BodyPreference, body_type, text_body};
use crate::vobject::{Component, Property, escape};

/// Largest Picture sent (Z-Push `SYNC_CONTACTS_MAXPICTURESIZE`).
const MAX_PICTURE: usize = 49152;

/// A field: code page and tag of a plain text element.
type Field = (u8, u8);

/// A contact as ActiveSync sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Contact {
    /// Text fields in output order.
    pub fields: Vec<(Field, String)>,
    /// Categories.
    pub categories: Vec<String>,
    /// Notes (plain text).
    pub body: Option<String>,
    /// Picture, base64.
    pub picture: Option<String>,
}

impl Contact {
    fn set(&mut self, f: Field, v: impl Into<String>) {
        let v = v.into();
        if v.trim().is_empty() {
            return;
        }
        match self.fields.iter_mut().find(|(k, _)| *k == f) {
            Some((_, old)) => *old = v,
            None => self.fields.push((f, v)),
        }
    }

    /// The value of a field.
    #[must_use]
    pub fn get(&self, f: Field) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| *k == f)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, f: Field) -> bool {
        self.get(f).is_some()
    }
}

const fn f(tag: u8) -> Field {
    (c::PAGE, tag)
}

const fn f2(tag: u8) -> Field {
    (c2::PAGE, tag)
}

/// The address slots: (vCard TYPE, street, city, state, postal code, country).
const ADDRESSES: [(&str, [u8; 5]); 3] = [
    (
        "home",
        [
            c::HOME_STREET,
            c::HOME_CITY,
            c::HOME_STATE,
            c::HOME_POSTAL_CODE,
            c::HOME_COUNTRY,
        ],
    ),
    (
        "work",
        [
            c::BUSINESS_STREET,
            c::BUSINESS_CITY,
            c::BUSINESS_STATE,
            c::BUSINESS_POSTAL_CODE,
            c::BUSINESS_COUNTRY,
        ],
    ),
    (
        "",
        [
            c::OTHER_STREET,
            c::OTHER_CITY,
            c::OTHER_STATE,
            c::OTHER_POSTAL_CODE,
            c::OTHER_COUNTRY,
        ],
    ),
];

/// Phone fields and the vCard types written for them (Z-Push
/// `ParseToVCard`), in the order the device fields are written.
const PHONES: [(Field, &[&str]); 13] = [
    (f(c::BUSINESS_PHONE_NUMBER), &["WORK", "VOICE"]),
    (f(c::BUSINESS2_PHONE_NUMBER), &["WORK", "VOICE"]),
    (f(c::BUSINESS_FAX_NUMBER), &["WORK", "FAX"]),
    (f(c::HOME_PHONE_NUMBER), &["HOME", "VOICE"]),
    (f(c::HOME2_PHONE_NUMBER), &["HOME", "VOICE"]),
    (f(c::HOME_FAX_NUMBER), &["HOME", "FAX"]),
    (f(c::MOBILE_PHONE_NUMBER), &["CELL"]),
    (f(c::CAR_PHONE_NUMBER), &["CAR"]),
    (f(c::PAGER_NUMBER), &["PAGER"]),
    (f2(c2::COMPANY_MAIN_PHONE), &["WORK", "MAIN"]),
    (f2(c2::MMS), &["TEXT"]),
    (f(c::RADIO_PHONE_NUMBER), &["RADIO", "VOICE"]),
    (f(c::ASSISTANT_TELEPHONE_NUMBER), &["ASSISTANT", "VOICE"]),
];

/// `X-` properties for single text fields.
const X_FIELDS: [(&str, Field); 6] = [
    ("X-SPOUSE", f(c::SPOUSE)),
    ("X-EVOLUTION-SPOUSE", f(c::SPOUSE)),
    ("X-ASSISTANT", f(c::ASSISTANT_NAME)),
    ("X-EVOLUTION-ASSISTANT", f(c::ASSISTANT_NAME)),
    ("X-MANAGER", f2(c2::MANAGER_NAME)),
    ("X-EVOLUTION-MANAGER", f2(c2::MANAGER_NAME)),
];

/// The result of reading a vCard: the contact and the indices of the
/// properties it was built from.
#[derive(Debug, Clone, Default)]
pub struct Parsed {
    /// The contact.
    pub contact: Contact,
    /// Indices into the vCard's properties that fed a field.
    pub used: BTreeSet<usize>,
}

/// Reads a vCard.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn from_vcard(card: &Component) -> Parsed {
    let mut p = Parsed::default();
    let mut emails = 0;
    let mut ims = 0;
    let (mut had_title, mut had_role) = (false, false);
    for (i, prop) in card.props.iter().enumerate() {
        let ct = &mut p.contact;
        let used = match prop.name.as_str() {
            "FN" => {
                ct.set(f(c::FILE_AS), prop.decoded());
                true
            }
            "N" => {
                let parts = prop.parts();
                for (idx, tag) in [
                    c::LAST_NAME,
                    c::FIRST_NAME,
                    c::MIDDLE_NAME,
                    c::TITLE,
                    c::SUFFIX,
                ]
                .into_iter()
                .enumerate()
                {
                    if let Some(v) = parts.get(idx) {
                        ct.set(f(tag), v.clone());
                    }
                }
                true
            }
            "NICKNAME" => {
                ct.set(f2(c2::NICK_NAME), prop.decoded());
                true
            }
            "EMAIL" if emails < 3 => {
                let tag = [c::EMAIL1_ADDRESS, c::EMAIL2_ADDRESS, c::EMAIL3_ADDRESS][emails];
                let addr = prop.decoded();
                let addr = addr.trim().trim_start_matches("mailto:");
                if addr.is_empty() {
                    false
                } else {
                    emails += 1;
                    ct.set(f(tag), addr);
                    true
                }
            }
            "TEL" => phone(ct, prop),
            "ADR" => address(ct, prop),
            "ORG" => {
                let parts = prop.parts();
                if let Some(v) = parts.first() {
                    ct.set(f(c::COMPANY_NAME), v.clone());
                }
                if let Some(v) = parts.get(1) {
                    ct.set(f(c::DEPARTMENT), v.clone());
                }
                true
            }
            // TITLE wins over ROLE (Z-Push).
            "TITLE" if !had_title => {
                had_title = true;
                ct.set(f(c::JOB_TITLE), prop.decoded());
                true
            }
            "ROLE" if !had_role && !card.props.iter().any(|q| q.name == "TITLE") => {
                had_role = true;
                ct.set(f(c::JOB_TITLE), prop.decoded());
                true
            }
            "URL" if !ct.has(f(c::WEB_PAGE)) => {
                ct.set(f(c::WEB_PAGE), prop.decoded());
                true
            }
            "BDAY" => date_field(ct, f(c::BIRTHDAY), prop),
            "ANNIVERSARY" | "X-ANNIVERSARY" | "X-MS-ANNIVERSARY" if !ct.has(f(c::ANNIVERSARY)) => {
                date_field(ct, f(c::ANNIVERSARY), prop)
            }
            "NOTE" if ct.body.is_none() => {
                let note = prop.decoded();
                if note.is_empty() {
                    false
                } else {
                    ct.body = Some(note);
                    true
                }
            }
            "CATEGORIES" => {
                ct.categories.extend(prop.list());
                true
            }
            "PHOTO" if ct.picture.is_none() => {
                use base64::Engine as _;
                match prop.binary() {
                    Some(bytes) => {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
                        if b64.len() <= MAX_PICTURE {
                            ct.picture = Some(b64);
                        }
                        true
                    }
                    None => false,
                }
            }
            "IMPP" | "X-JABBER" | "X-AIM" | "X-ICQ" | "X-MSN" | "X-SKYPE" | "X-GOOGLE-TALK"
                if ims < 3 =>
            {
                let tag = [c2::IM_ADDRESS, c2::IM_ADDRESS2, c2::IM_ADDRESS3][ims];
                ims += 1;
                ct.set(f2(tag), prop.decoded());
                true
            }
            name => match X_FIELDS.iter().find(|(n, _)| *n == name) {
                Some((_, field)) if !ct.has(*field) => {
                    ct.set(*field, prop.decoded());
                    true
                }
                _ => false,
            },
        };
        if used {
            p.used.insert(i);
        }
    }
    p
}

/// Maps a TEL to a phone field (Z-Push order); false when all fitting
/// fields are taken.
fn phone(ct: &mut Contact, prop: &Property) -> bool {
    let number = prop.decoded();
    let number = number.trim().trim_start_matches("tel:").to_owned();
    if number.is_empty() {
        return false;
    }
    let t = |x| prop.has_type(x);
    let candidates: &[u8] = if t("car") {
        &[c::CAR_PHONE_NUMBER]
    } else if t("pager") {
        &[c::PAGER_NUMBER]
    } else if t("cell") {
        &[c::MOBILE_PHONE_NUMBER]
    } else if t("main") {
        return set_free(ct, &[f2(c2::COMPANY_MAIN_PHONE)], number);
    } else if t("assistant") || t("x-assistant") {
        &[c::ASSISTANT_TELEPHONE_NUMBER]
    } else if t("text") {
        return set_free(ct, &[f2(c2::MMS)], number);
    } else if t("home") {
        if t("fax") {
            &[c::HOME_FAX_NUMBER]
        } else {
            &[c::HOME_PHONE_NUMBER, c::HOME2_PHONE_NUMBER]
        }
    } else if t("work") {
        if t("fax") {
            &[c::BUSINESS_FAX_NUMBER]
        } else {
            &[c::BUSINESS_PHONE_NUMBER, c::BUSINESS2_PHONE_NUMBER]
        }
    } else if t("fax") {
        &[c::HOME_FAX_NUMBER]
    } else {
        &[
            c::HOME_PHONE_NUMBER,
            c::HOME2_PHONE_NUMBER,
            c::RADIO_PHONE_NUMBER,
        ]
    };
    let fields: Vec<Field> = candidates.iter().map(|t| f(*t)).collect();
    set_free(ct, &fields, number)
}

fn set_free(ct: &mut Contact, fields: &[Field], value: String) -> bool {
    match fields.iter().find(|x| !ct.has(**x)) {
        Some(x) => {
            ct.set(*x, value);
            true
        }
        None => false,
    }
}

fn address(ct: &mut Contact, prop: &Property) -> bool {
    let slot = if prop.has_type("home") {
        0
    } else if prop.has_type("work") {
        1
    } else {
        2
    };
    let tags = ADDRESSES[slot].1;
    if tags.iter().any(|t| ct.has(f(*t))) {
        return false;
    }
    let parts = prop.parts();
    // ;;street;city;state;postalcode;country
    for (i, tag) in tags.iter().enumerate() {
        if let Some(v) = parts.get(i + 2) {
            ct.set(f(*tag), v.clone());
        }
    }
    true
}

/// Parses a vCard date (`1980-05-01`, `19800501`, `1980-05-01T00:00:00Z`)
/// into the ActiveSync form, midnight UTC (Z-Push `DATE_DASHES`).
fn date_field(ct: &mut Contact, field: Field, prop: &Property) -> bool {
    let v = prop.decoded();
    let day = v
        .get(..10)
        .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok());
    let day = day.or_else(|| {
        v.get(..8)
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y%m%d").ok())
    });
    match day {
        Some(d) => {
            ct.set(field, format!("{}T00:00:00.000Z", d.format("%Y-%m-%d")));
            true
        }
        None => false,
    }
}

/// The `ApplicationData` of a contact.
#[must_use]
pub fn application_data(ct: &Contact, prefs: &[BodyPreference]) -> Element {
    let mut data = Element::new(
        rustsync_eas::codepage::air_sync::PAGE,
        rustsync_eas::codepage::air_sync::DATA,
    );
    for ((page, tag), v) in &ct.fields {
        data = data.with(Element::new(*page, *tag).with(v.replace('\0', "")));
    }
    if !ct.categories.is_empty() {
        let mut cats = Element::new(c::PAGE, c::CATEGORIES);
        for cat in &ct.categories {
            cats = cats.with(Element::new(c::PAGE, c::CATEGORY).with(cat.replace('\0', "")));
        }
        data = data.with(cats);
    }
    if let Some(p) = &ct.picture {
        data = data.with(Element::new(c::PAGE, c::PICTURE).with(p.as_str()));
    }
    if let Some(body) = &ct.body {
        let pref = prefs.iter().find(|p| p.kind == body_type::PLAIN);
        data = data.with(text_body(
            body_type::PLAIN,
            &body.replace('\0', ""),
            pref,
            None,
        ));
    }
    data
}

/// Reads a contact from the device's `ApplicationData`.
#[must_use]
pub fn from_application_data(data: &Element) -> Contact {
    let mut ct = Contact::default();
    for e in data.elements() {
        match (e.page, e.tag) {
            (c::PAGE, c::CATEGORIES) => {
                ct.categories = e
                    .elements()
                    .filter(|x| x.page == c::PAGE && x.tag == c::CATEGORY)
                    .filter_map(Element::text)
                    .collect();
            }
            (c::PAGE, c::PICTURE) => ct.picture = e.text().filter(|t| !t.is_empty()),
            (c::PAGE, c::BODY) => ct.body = e.text().filter(|t| !t.is_empty()),
            (asb::PAGE, asb::BODY) => {
                ct.body = e
                    .child(asb::PAGE, asb::DATA)
                    .and_then(Element::text)
                    .filter(|t| !t.is_empty());
            }
            (c::PAGE, c::CHILDREN | c::BODY_SIZE | c::BODY_TRUNCATED | c::RTF) => {}
            (c::PAGE | c2::PAGE, tag) => {
                if let Some(v) = e.text() {
                    ct.set((e.page, tag), v);
                }
            }
            _ => {}
        }
    }
    ct
}

/// Writes a contact as a vCard, merged into `old` when the device changed
/// an existing one. `uid` is used for a new card.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn to_vcard(ct: &Contact, old: Option<&Component>, uid: &str) -> Component {
    let version = old
        .and_then(|o| o.text_of("VERSION"))
        .filter(|v| v.trim() == "4.0")
        .map_or("3.0", |_| "4.0");
    let mut card = Component::new("VCARD");
    card.props.push(Property::raw("VERSION", version));
    card.props.push(Property::raw("PRODID", "-//rustsync//EN"));
    let old_uid = old.and_then(|o| o.prop("UID")).cloned();
    card.props
        .push(old_uid.unwrap_or_else(|| Property::text("UID", uid)));

    let get = |x: Field| ct.get(x).unwrap_or_default();
    let name = [
        get(f(c::FIRST_NAME)),
        get(f(c::MIDDLE_NAME)),
        get(f(c::LAST_NAME)),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect::<Vec<_>>()
    .join(" ");
    // FileAs is FN (Z-Push), except Outlook's "Last, First" sort form,
    // which would make a poor display name for other clients.
    let (first_name, last_name) = (get(f(c::FIRST_NAME)), get(f(c::LAST_NAME)));
    let fn_value = match ct.get(f(c::FILE_AS)) {
        Some(fa)
            if !first_name.is_empty()
                && !last_name.is_empty()
                && fa.starts_with(&format!("{last_name}, ")) =>
        {
            name.clone()
        }
        Some(fa) => fa.to_owned(),
        None => [
            name.as_str(),
            get(f(c::COMPANY_NAME)),
            get(f(c::EMAIL1_ADDRESS)),
        ]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_owned(),
    };
    card.props.push(Property::text("FN", &fn_value));
    let n = [
        c::LAST_NAME,
        c::FIRST_NAME,
        c::MIDDLE_NAME,
        c::TITLE,
        c::SUFFIX,
    ]
    .map(|t| escape(get(f(t))))
    .join(";");
    card.props.push(Property::raw("N", &n));
    if let Some(v) = ct.get(f2(c2::NICK_NAME)) {
        card.props.push(Property::text("NICKNAME", v));
    }
    for (i, tag) in [c::EMAIL1_ADDRESS, c::EMAIL2_ADDRESS, c::EMAIL3_ADDRESS]
        .into_iter()
        .enumerate()
    {
        if let Some(v) = ct.get(f(tag)) {
            let pref = (i + 1).to_string();
            let mut p = Property::text("EMAIL", bare_address(v)).with_param("TYPE", &["INTERNET"]);
            if version == "4.0" {
                p = Property::text("EMAIL", bare_address(v)).with_param("PREF", &[&pref]);
            }
            card.props.push(p);
        }
    }
    let mut done = BTreeSet::new();
    for (field, types) in PHONES {
        if done.insert(field)
            && let Some(v) = ct.get(field)
        {
            card.props
                .push(Property::text("TEL", v).with_param("TYPE", types));
        }
    }
    for (kind, tags) in ADDRESSES {
        if tags.iter().any(|t| ct.has(f(*t))) {
            let value = ["", ""]
                .into_iter()
                .map(str::to_owned)
                .chain(tags.iter().map(|t| escape(get(f(*t)))))
                .collect::<Vec<_>>()
                .join(";");
            let mut p = Property::raw("ADR", &value);
            if !kind.is_empty() {
                p = p.with_param("TYPE", &[&kind.to_ascii_uppercase()]);
            }
            card.props.push(p);
        }
    }
    if ct.has(f(c::COMPANY_NAME)) || ct.has(f(c::DEPARTMENT)) {
        let mut org = escape(get(f(c::COMPANY_NAME)));
        if let Some(d) = ct.get(f(c::DEPARTMENT)) {
            org.push(';');
            org.push_str(&escape(d));
        }
        card.props.push(Property::raw("ORG", &org));
    }
    for (name, field) in [("TITLE", f(c::JOB_TITLE)), ("URL", f(c::WEB_PAGE))] {
        if let Some(v) = ct.get(field) {
            card.props.push(Property::text(name, v));
        }
    }
    for (name, field) in [("BDAY", f(c::BIRTHDAY)), ("ANNIVERSARY", f(c::ANNIVERSARY))] {
        if let Some(d) = ct.get(field).and_then(device_date) {
            let name = if name == "ANNIVERSARY" && version != "4.0" {
                "X-ANNIVERSARY"
            } else {
                name
            };
            let value = if version == "4.0" {
                d.format("%Y%m%d").to_string()
            } else {
                d.format("%Y-%m-%d").to_string()
            };
            card.props.push(Property::raw(name, &value));
        }
    }
    for tag in [c2::IM_ADDRESS, c2::IM_ADDRESS2, c2::IM_ADDRESS3] {
        if let Some(v) = ct.get(f2(tag)) {
            card.props.push(Property::text("IMPP", v));
        }
    }
    for (name, field) in [
        ("X-SPOUSE", f(c::SPOUSE)),
        ("X-ASSISTANT", f(c::ASSISTANT_NAME)),
        ("X-MANAGER", f2(c2::MANAGER_NAME)),
    ] {
        if let Some(v) = ct.get(field) {
            card.props.push(Property::text(name, v));
        }
    }
    if !ct.categories.is_empty() {
        let list = ct
            .categories
            .iter()
            .map(|s| escape(s))
            .collect::<Vec<_>>()
            .join(",");
        card.props.push(Property::raw("CATEGORIES", &list));
    }
    if let Some(note) = &ct.body {
        card.props.push(Property::text("NOTE", note));
    }
    if let Some(pic) = &ct.picture {
        let pic: String = pic.chars().filter(|c| !c.is_whitespace()).collect();
        if version == "4.0" {
            card.props.push(Property::raw(
                "PHOTO",
                &format!("data:image/jpeg;base64,{pic}"),
            ));
        } else {
            card.props.push(
                Property::raw("PHOTO", &pic)
                    .with_param("ENCODING", &["b"])
                    .with_param("TYPE", &["JPEG"]),
            );
        }
    }

    // Keep what the device did not see.
    if let Some(old) = old {
        let used = from_vcard(old).used;
        let dropped_groups: BTreeSet<&str> = used
            .iter()
            .filter_map(|i| old.props.get(*i))
            .filter_map(|p| p.group.as_deref())
            .collect();
        for (i, p) in old.props.iter().enumerate() {
            let replaced = matches!(p.name.as_str(), "VERSION" | "PRODID" | "UID" | "REV");
            // Apple labels belong to the property of their group.
            let orphan_label = p.name == "X-ABLABEL"
                && p.group
                    .as_deref()
                    .is_some_and(|g| dropped_groups.contains(g));
            if !used.contains(&i) && !replaced && !orphan_label {
                card.props.push(p.clone());
            }
        }
    }
    card
}

/// `"Name" <a@b>` to `a@b` (Z-Push strips the display name too).
fn bare_address(v: &str) -> &str {
    match (v.find('<'), v.rfind('>')) {
        (Some(a), Some(b)) if a < b => v[a + 1..b].trim(),
        _ => v.trim(),
    }
}

/// The calendar day of a device date. iOS sends local midnight in UTC
/// (`1980-04-30T22:00:00.000Z` for 1 May in UTC+2), so a time after noon
/// counts as the next day.
fn device_date(v: &str) -> Option<NaiveDate> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(v) {
        let utc = dt.naive_utc();
        let after_noon =
            utc.hour() > 12 || (utc.hour() == 12 && (utc.minute() > 0 || utc.second() > 0));
        let day = utc.date();
        return Some(if after_noon {
            day + Duration::days(1)
        } else {
            day
        });
    }
    let d = v.get(..10)?;
    NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use rustsync_eas::codepage::{air_sync_base as asb, contacts as c, contacts2 as c2};
    use rustsync_wbxml::Element;

    use super::{application_data, f, f2, from_application_data, from_vcard, to_vcard};
    use crate::mail::BodyPreference;
    use crate::vobject::parse;

    const ROUNDCUBE: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nPRODID:-//Sabre//Sabre VObject 4.5//EN\r\n\
        UID:abc-123\r\nFN:Nuno Rodrigues\r\nN:Rodrigues;Nuno;;Dr.;\r\n\
        EMAIL;TYPE=INTERNET;TYPE=HOME:nuno@example.org\r\nEMAIL;TYPE=work:n@work.example\r\n\
        TEL;TYPE=CELL:+352 621 000\r\nTEL;TYPE=home:+352 1\r\nTEL;TYPE=home:+352 2\r\n\
        TEL;TYPE=home:+352 3\r\nTEL;TYPE=work,fax:+352 9\r\n\
        ADR;TYPE=work:;;1 Rue X;Luxembourg;;L-1234;Luxembourg\r\n\
        ORG:ACME;IT\r\nTITLE:Admin\r\nBDAY:1980-05-01\r\nNOTE:line 1\\nline 2\r\n\
        CATEGORIES:Friends,Work\r\nitem1.URL:https://example.org\r\nitem1.X-ABLabel:_$!<HomePage>!$_\r\n\
        X-ROUNDCUBE-SOMETHING:keep me\r\nEND:VCARD\r\n";

    #[test]
    fn reads_a_roundcube_card() {
        let ct = from_vcard(&parse(ROUNDCUBE).unwrap()).contact;
        let g = |x| ct.get(x).unwrap();
        assert_eq!(g(f(c::FILE_AS)), "Nuno Rodrigues");
        assert_eq!(
            (g(f(c::LAST_NAME)), g(f(c::FIRST_NAME)), g(f(c::TITLE))),
            ("Rodrigues", "Nuno", "Dr.")
        );
        assert_eq!(g(f(c::EMAIL1_ADDRESS)), "nuno@example.org");
        assert_eq!(g(f(c::EMAIL2_ADDRESS)), "n@work.example");
        assert_eq!(g(f(c::MOBILE_PHONE_NUMBER)), "+352 621 000");
        assert_eq!(g(f(c::HOME_PHONE_NUMBER)), "+352 1");
        assert_eq!(g(f(c::HOME2_PHONE_NUMBER)), "+352 2");
        assert_eq!(g(f(c::BUSINESS_FAX_NUMBER)), "+352 9");
        assert_eq!(g(f(c::BUSINESS_CITY)), "Luxembourg");
        assert_eq!(g(f(c::BUSINESS_POSTAL_CODE)), "L-1234");
        assert_eq!((g(f(c::COMPANY_NAME)), g(f(c::DEPARTMENT))), ("ACME", "IT"));
        assert_eq!(g(f(c::JOB_TITLE)), "Admin");
        assert_eq!(g(f(c::BIRTHDAY)), "1980-05-01T00:00:00.000Z");
        assert_eq!(g(f(c::WEB_PAGE)), "https://example.org");
        assert_eq!(ct.body.as_deref(), Some("line 1\nline 2"));
        assert_eq!(ct.categories, ["Friends", "Work"]);
        // The third home number has no slot left and stays in the vCard.
        assert!(ct.fields.iter().all(|(_, v)| v != "+352 3"));
    }

    #[test]
    fn device_change_merges_into_stored_card() {
        let old = parse(ROUNDCUBE).unwrap();
        let mut ct = from_vcard(&old).contact;
        ct.fields.retain(|(k, _)| *k != f(c::JOB_TITLE));
        ct.fields
            .push((f(c::MOBILE_PHONE_NUMBER), "+352 999".into()));
        ct.fields
            .retain(|(k, v)| *k != f(c::MOBILE_PHONE_NUMBER) || v == "+352 999");
        let card = to_vcard(&ct, Some(&old), "unused");
        let text = card.to_text();
        assert!(text.contains("UID:abc-123\r\n"), "{text}");
        assert!(text.contains("TEL;TYPE=CELL:+352 999\r\n"));
        assert!(!text.contains("621 000"));
        assert!(!text.contains("TITLE"), "removed on the device");
        assert!(
            text.contains("TEL;TYPE=home:+352 3\r\n"),
            "unmapped number kept"
        );
        assert!(text.contains("X-ROUNDCUBE-SOMETHING:keep me"));
        assert!(
            !text.contains("X-ABLabel"),
            "label of the replaced URL dropped"
        );
        assert!(!text.contains("Sabre"));
        // Reading it back gives the same contact.
        let again = from_vcard(&parse(&text).unwrap()).contact;
        assert_eq!(again.get(f(c::MOBILE_PHONE_NUMBER)), Some("+352 999"));
        assert_eq!(again.get(f(c::HOME_PHONE_NUMBER)), Some("+352 1"));
        assert_eq!(again.body, ct.body);
        assert_eq!(again.categories, ct.categories);
    }

    #[test]
    fn device_data_round_trip() {
        let data = Element::new(0, 0x1d)
            .with(Element::new(c::PAGE, c::FIRST_NAME).with("Ana"))
            .with(Element::new(c::PAGE, c::LAST_NAME).with("Silva"))
            .with(Element::new(c::PAGE, c::EMAIL1_ADDRESS).with("\"Ana Silva\" <ana@example.org>"))
            .with(Element::new(c::PAGE, c::BIRTHDAY).with("1990-02-28T23:00:00.000Z"))
            .with(Element::new(c::PAGE, c::HOME_STREET).with("Rua 1;2"))
            .with(Element::new(c2::PAGE, c2::NICK_NAME).with("Aninhas"))
            .with(
                Element::new(c::PAGE, c::CATEGORIES)
                    .with(Element::new(c::PAGE, c::CATEGORY).with("A,B")),
            )
            .with(
                Element::new(asb::PAGE, asb::BODY)
                    .with(Element::new(asb::PAGE, asb::TYPE).with("1"))
                    .with(Element::new(asb::PAGE, asb::DATA).with("hi")),
            );
        let ct = from_application_data(&data);
        let card = to_vcard(&ct, None, "new-uid");
        let text = card.to_text();
        assert!(text.starts_with("BEGIN:VCARD\r\nVERSION:3.0\r\n"));
        assert!(text.contains("UID:new-uid\r\n"));
        assert!(text.contains("FN:Ana Silva\r\n"));
        let mut sorted = ct.clone();
        sorted.fields.push((f(c::FILE_AS), "Silva, Ana".into()));
        assert!(
            to_vcard(&sorted, None, "u")
                .to_text()
                .contains("FN:Ana Silva\r\n")
        );
        assert!(text.contains("N:Silva;Ana;;;\r\n"));
        assert!(text.contains("EMAIL;TYPE=INTERNET:ana@example.org\r\n"));
        assert!(text.contains("BDAY:1990-03-01\r\n"), "{text}");
        assert!(text.contains("ADR;TYPE=HOME:;;Rua 1\\;2;;;;\r\n"));
        assert!(text.contains("CATEGORIES:A\\,B\r\n"));
        let back = from_vcard(&parse(&text).unwrap()).contact;
        assert_eq!(back.get(f(c::HOME_STREET)), Some("Rua 1;2"));
        assert_eq!(back.get(f2(c2::NICK_NAME)), Some("Aninhas"));
        assert_eq!(back.categories, ["A,B"]);
        assert_eq!(back.body.as_deref(), Some("hi"));

        let out = application_data(
            &back,
            &[BodyPreference {
                kind: 1,
                truncation: Some(1),
                ..Default::default()
            }],
        );
        let bytes = rustsync_wbxml::encode(&out).unwrap();
        assert_eq!(rustsync_wbxml::decode(&bytes).unwrap(), out);
        let body = out.child(asb::PAGE, asb::BODY).unwrap();
        assert_eq!(
            body.child(asb::PAGE, asb::TRUNCATED)
                .unwrap()
                .text()
                .as_deref(),
            Some("1")
        );
    }

    #[test]
    fn vcard4_and_photos() {
        let card = parse("BEGIN:VCARD\nVERSION:4.0\nFN:X\nPHOTO:data:image/png;base64,aGk=\nBDAY:19800501\nEND:VCARD").unwrap();
        let ct = from_vcard(&card).contact;
        assert_eq!(ct.picture.as_deref(), Some("aGk="));
        assert_eq!(ct.get(f(c::BIRTHDAY)), Some("1980-05-01T00:00:00.000Z"));
        let text = to_vcard(&ct, Some(&card), "u").to_text();
        assert!(text.contains("VERSION:4.0\r\n"));
        assert!(text.contains("PHOTO:data:image/jpeg;base64,aGk=\r\n"));
        assert!(text.contains("BDAY:19800501\r\n"));
    }
}
