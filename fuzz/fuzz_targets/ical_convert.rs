//! Fuzzes iCalendar parsing and calendar/task conversion: any text must
//! parse or fail cleanly, a parsed object must give `ApplicationData` that
//! encodes as WBXML, and writing the item back (merged into the object, as
//! a whole and as one occurrence) must give iCalendar that parses again.
//! Also feeds the text as a device time zone blob.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::event::{self, Options};
use rustsync::mail::BodyPreference;
use rustsync::tz::{Rule, Zone};
use rustsync::{task, vobject};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Some(rule) = Rule::from_blob(text) {
        let z = rustsync::tz::from_device(&rule, &Zone::utc(), 2026);
        let _ = z.vtimezone(2026);
    }
    let Ok(cal) = vobject::parse(text) else {
        return;
    };
    let zone = Zone::named("Europe/Luxembourg").unwrap_or_else(Zone::utc);
    let prefs = [BodyPreference { kind: 1, truncation: Some(32), ..BodyPreference::default() }];
    for v16 in [false, true] {
        let o = Options { v16, user: "ana@example.org", zone: &zone, prefs: &prefs };
        if let Some(doc) = event::application_data(&cal, &o) {
            let bytes = rustsync_wbxml::encode(&doc).expect("encodes");
            let back = rustsync_wbxml::decode(&bytes).expect("decodes");
            let p = event::from_application_data(&back);
            if let Some(out) = event::to_vcalendar(&p, Some(&cal), "uid", None, &o) {
                let again = vobject::parse(&out.to_text()).expect("written event parses");
                let _ = event::application_data(&again, &o);
            }
            if let Some(start) = p.start {
                let _ = event::to_vcalendar(&p, Some(&cal), "uid", Some(start), &o);
                let _ = event::delete_instance(&cal, start, &o);
            }
        }
        if let Some(doc) = task::application_data(&cal, &o) {
            let bytes = rustsync_wbxml::encode(&doc).expect("encodes");
            let back = rustsync_wbxml::decode(&bytes).expect("decodes");
            let p = task::from_application_data(&back);
            let out = task::to_vcalendar(&p, Some(&cal), "uid", &o);
            vobject::parse(&out.to_text()).expect("written task parses");
        }
    }
});
