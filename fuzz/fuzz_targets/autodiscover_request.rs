#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::autodiscover::{mobilesync_response, parse_request};

// Autodiscover request bodies come from unauthenticated-until-checked
// clients: parsing must never panic, and whatever address it yields must
// come back out as well-formed, escaped XML.
fuzz_target!(|data: &[u8]| {
    if let Ok(r) = parse_request(data) {
        assert!(!r.email.chars().any(char::is_control));
        let xml = mobilesync_response(&r.email, "https://mail.example.org/Microsoft-Server-ActiveSync");
        let mut reader = quick_xml::Reader::from_str(&xml);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("response is not well-formed: {e}"),
            }
        }
    }
});
