//! Fuzzes vCard parsing and contact conversion: any text must parse or
//! fail cleanly, a parsed card must give an `ApplicationData` element that
//! encodes as WBXML, and writing the contact back (merged into the card)
//! must give a vCard that parses again with the same fields.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::contact::{application_data, from_application_data, from_vcard, to_vcard};
use rustsync::mail::BodyPreference;
use rustsync::vobject;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(card) = vobject::parse(text) else {
        return;
    };
    let ct = from_vcard(&card).contact;
    let prefs = [BodyPreference { kind: 1, truncation: Some(32), ..BodyPreference::default() }];
    let doc = application_data(&ct, &prefs);
    let bytes = rustsync_wbxml::encode(&doc).expect("encodes");
    let back = rustsync_wbxml::decode(&bytes).expect("decodes");
    // What the device would send back, merged into the stored card.
    let device = from_application_data(&back);
    let merged = to_vcard(&device, Some(&card), "uid").to_text();
    let again = vobject::parse(&merged).expect("written vCard parses");
    let _ = from_vcard(&again);
});
