#![no_main]

use libfuzzer_sys::fuzz_target;

// Parsing arbitrary query strings must never panic.
fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = rustsync_eas::RequestParams::parse(s);
    }
});
