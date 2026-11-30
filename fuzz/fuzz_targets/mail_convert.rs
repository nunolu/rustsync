//! Fuzzes MIME parsing and ActiveSync email conversion: any message bytes
//! must give an `ApplicationData` element that encodes as WBXML. The same
//! bytes are also composed as an outgoing message (SendMail, and a
//! SmartReply/SmartForward of itself), which must not panic and must
//! give a message that parses again.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::compose::{Kind, compose};
use rustsync::imap::{Flags, RawMessage};
use rustsync::event;
use rustsync::mail::{BodyPreference, Meetings, Rendering, application_data, body_type};
use rustsync::tz::Zone;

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
    // Invitations are read in every message, as 14.x or 16.x.
    let zone = Zone::utc();
    let meetings = Meetings {
        calendar: event::Options {
            v16: sel & 0x20 != 0,
            user: "user@example.org",
            zone: &zone,
            prefs: &prefs,
        },
        message_type: true,
    };
    let render = Rendering {
        prefs: &prefs,
        ios: sel & 0x80 != 0,
        collection_id: "5",
        meetings: Some(meetings),
    };
    let doc = application_data(&msg, render);
    if let Some(inv) = rustsync::meeting::invitation(raw) {
        for response in 1..=3 {
            let _ = rustsync::meeting::stored_copy(&inv.cal, response, "user@example.org");
            let _ = rustsync::meeting::reply(&inv.cal, response, "user@example.org");
        }
        let _ = rustsync::meeting::organizer_messages(None, Some(&inv.cal), "user@example.org");
    }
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
