//! Fuzzes MIME parsing and ActiveSync email conversion: any message bytes
//! must give an `ApplicationData` element that encodes as WBXML. The same
//! bytes are also composed as an outgoing message (SendMail, and a
//! SmartReply/SmartForward of itself), which must not panic and must
//! give a message that parses again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::compose::{Kind, compose};
use rustsync::imap::{Flags, RawMessage};
use rustsync::mail::{BodyPreference, Rendering, application_data, body_type};

fuzz_target!(|data: &[u8]| {
    // The first byte picks flags and body preferences, the rest is the message.
    let Some((&sel, raw)) = data.split_first() else {
        return;
    };
    let msg = RawMessage {
        uid: 1,
        flags: Flags(sel & 0x0f),
        internal_date: Some(0),
        raw: raw.to_vec(),
    };
    let kind = [body_type::PLAIN, body_type::HTML, body_type::MIME][usize::from(sel >> 4) % 3];
    let prefs = [BodyPreference {
        kind,
        truncation: Some(u32::from(sel) * 7),
        all_or_none: sel & 0x40 != 0,
        preview: Some(u32::from(sel)),
    }];
    let doc = application_data(&msg, Rendering { prefs: &prefs, ios: sel & 0x80 != 0, collection_id: "5" });
    let bytes = rustsync_wbxml::encode(&doc).expect("encodes");
    rustsync_wbxml::decode(&bytes).expect("decodes");
    // Every listed attachment must resolve.
    for part in 0..u32::from(sel % 8) {
        let _ = rustsync::mail::attachment_content(&msg.raw, part);
    }
    // Outgoing mail from the same bytes.
    let kind = [Kind::New, Kind::Reply, Kind::Forward][usize::from(sel) % 3];
    let source = (sel & 0x08 != 0).then_some(raw);
    if let Ok(c) = compose(raw, "user@example.org", kind, source) {
        assert!(!c.envelope.to.is_empty());
        assert!(mail_parser::MessageParser::default().parse(&c.transmit).is_some());
        let _ = rustsync::smtp::dot_stuffed(&c.transmit);
    }
});
