#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::search::{MailQuery, Range, free_text, parse_kql, parse_long_id, parse_time};

// Search and Find query text, ranges, LongIds and dates must never panic,
// and the IMAP criteria built from them must stay on one line.
fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    for terms in [free_text(s), parse_kql(s)] {
        let q = MailQuery {
            terms,
            since: parse_time(s),
            before: None,
        };
        let c = q.imap_criteria();
        assert!(!c.contains('\r') && !c.contains('\n'));
    }
    if let Some(r) = Range::parse(s) {
        assert!(r.first <= r.last);
        let _ = r.slice(&[0u8; 10]);
    }
    let _ = parse_long_id(s);
    let _ = rustsync::gal::query_words(s);
});
