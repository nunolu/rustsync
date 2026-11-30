#![no_main]

use libfuzzer_sys::fuzz_target;
use rustsync::oof::{Settings, block, read, replace, strip};
use rustsync::sieve::tokenize;

// ManageSieve response lines and Sieve scripts from the server must never
// panic; rustsync's block must survive any surrounding script.
fuzz_target!(|data: &[u8]| {
    let _ = tokenize(data);
    let Ok(script) = std::str::from_utf8(data) else {
        return;
    };
    let _ = read(script);
    let without = strip(script);
    let ours = block(
        &Settings {
            state: 1,
            messages: vec![rustsync::oof::Message {
                audience: rustsync::oof::Audience::ExternalUnknown,
                enabled: true,
                text: format!("Away {}", script.chars().take(200).collect::<String>()),
                html: false,
            }],
            ..Settings::default()
        },
        "user@example.org",
    );
    let with = replace(script, &ours);
    assert!(read(&with).is_some());
    // A newline may be added after a last line that had none.
    assert_eq!(strip(&with).trim_end(), without.trim_end());
});
