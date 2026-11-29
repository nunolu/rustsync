//! Codec tests against hand-checked ActiveSync documents.

#![allow(clippy::unwrap_used)]

use rustsync_wbxml::{Element, Error, Limits, Node, decode, decode_with_limits, encode};

/// FolderSync code page (MS-ASWBXML code page 7).
const FOLDERHIERARCHY: u8 = 7;
const FOLDERSYNC: u8 = 0x16;
const SYNCKEY: u8 = 0x12;

/// `<FolderSync><SyncKey>0</SyncKey></FolderSync>`, as sent by a device
/// on its first FolderSync.
const INITIAL_FOLDERSYNC: &[u8] = &[
    0x03, 0x01, 0x6A, 0x00, // header: v1.3, public id 1, UTF-8, empty string table
    0x00, 0x07, // SWITCH_PAGE 7
    0x56, // FolderSync, with content
    0x52, // SyncKey, with content
    0x03, b'0', 0x00, // STR_I "0"
    0x01, // END SyncKey
    0x01, // END FolderSync
];

fn initial_foldersync() -> Element {
    Element::new(FOLDERHIERARCHY, FOLDERSYNC).with(Element::new(FOLDERHIERARCHY, SYNCKEY).with("0"))
}

#[test]
fn decodes_initial_foldersync() {
    let doc = decode(INITIAL_FOLDERSYNC).unwrap();
    assert_eq!(doc, initial_foldersync());
    let key = doc.child(FOLDERHIERARCHY, SYNCKEY).unwrap();
    assert_eq!(key.text().as_deref(), Some("0"));
}

#[test]
fn encodes_initial_foldersync_byte_for_byte() {
    assert_eq!(encode(&initial_foldersync()).unwrap(), INITIAL_FOLDERSYNC);
}

#[test]
fn round_trips_pages_opaque_and_empty_elements() {
    let doc = Element::new(0, 0x05)
        .with(Element::new(0, 0x06))
        .with(Element::new(17, 0x0A).with(vec![0u8, 1, 2, 255]))
        .with(Element::new(0, 0x07).with("grüße ✓"))
        .with(Element::new(17, 0x0B).with(vec![7u8; 300]));
    let bytes = encode(&doc).unwrap();
    assert_eq!(decode(&bytes).unwrap(), doc);
}

#[test]
fn rejects_wrong_version_and_charset() {
    assert_eq!(
        decode(&[0x02, 0x01, 0x6A, 0x00, 0x05]),
        Err(Error::UnsupportedVersion(2))
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x04, 0x00, 0x05]),
        Err(Error::UnsupportedCharset(4))
    );
}

#[test]
fn rejects_string_table_and_attributes() {
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x01, 0x41, 0x05]),
        Err(Error::StringTableNotSupported)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0xC5, 0x01]),
        Err(Error::UnsupportedToken(0xC5))
    );
}

#[test]
fn rejects_truncated_and_unbalanced_input() {
    assert_eq!(
        decode(&INITIAL_FOLDERSYNC[..INITIAL_FOLDERSYNC.len() - 1]),
        Err(Error::UnexpectedEof)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x01]),
        Err(Error::UnbalancedEnd)
    );
    assert_eq!(
        decode(&[0x03, 0x01, 0x6A, 0x00, 0x05, 0x06]),
        Err(Error::TrailingData)
    );
    assert_eq!(decode(&[0x03, 0x01, 0x6A, 0x00]), Err(Error::UnexpectedEof));
}

#[test]
fn enforces_limits() {
    let limits = Limits {
        max_depth: 2,
        max_blob: 4,
    };
    let deep = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x45, 0x45, 0x01, 0x01, 0x01];
    assert_eq!(decode_with_limits(&deep, limits), Err(Error::TooDeep));
    let big = [
        0x03, 0x01, 0x6A, 0x00, 0x45, 0xC3, 0x05, 1, 2, 3, 4, 5, 0x01,
    ];
    assert_eq!(decode_with_limits(&big, limits), Err(Error::TooLarge));
}

#[test]
fn rejects_invalid_text() {
    let bad_utf8 = [0x03, 0x01, 0x6A, 0x00, 0x45, 0x03, 0xFF, 0x00, 0x01];
    assert_eq!(decode(&bad_utf8), Err(Error::InvalidUtf8));
    let nul = Element::new(0, 0x05).with(Node::Text("a\0b".into()));
    assert_eq!(encode(&nul), Err(Error::NulInText));
    assert_eq!(encode(&Element::new(0, 0x04)), Err(Error::InvalidTag(0x04)));
}
