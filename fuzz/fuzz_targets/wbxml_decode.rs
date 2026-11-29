#![no_main]

use libfuzzer_sys::fuzz_target;

// Decoding arbitrary bytes must never panic, and anything that decodes
// must re-encode and decode to the same tree.
fuzz_target!(|data: &[u8]| {
    if let Ok(doc) = rustsync_wbxml::decode(data) {
        let bytes = rustsync_wbxml::encode(&doc).expect("decoded tree must re-encode");
        let again = rustsync_wbxml::decode(&bytes).expect("re-encoded tree must decode");
        assert_eq!(doc, again);
    }
});
