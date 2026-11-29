//! Fuzzes the WebDAV multistatus parser: any body must parse or fail
//! cleanly, without panics or unbounded work.

#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::dav::xml::{DAV, parse_multistatus};

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(responses) = parse_multistatus(text) {
        for r in &responses {
            let _ = r.text(DAV, "getetag");
            let _ = r.is(DAV, "collection");
            let _ = rustsync::dav::normalize_href(&r.href);
        }
    }
});
