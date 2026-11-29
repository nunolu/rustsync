//! Spot checks of generated code pages against MS-ASWBXML.

use rustsync_eas::codepage::{
    air_sync, air_sync_base, folder_hierarchy, page_name, ping, tag_name,
};

#[test]
fn known_tokens_match_spec() {
    assert_eq!((air_sync::PAGE, air_sync::SYNC), (0x00, 0x05));
    assert_eq!(air_sync::SYNC_KEY, 0x0b);
    assert_eq!(
        (folder_hierarchy::PAGE, folder_hierarchy::FOLDER_SYNC),
        (0x07, 0x16)
    );
    assert_eq!(folder_hierarchy::SYNC_KEY, 0x12);
    assert_eq!((ping::PAGE, ping::HEARTBEAT_INTERVAL), (0x0d, 0x08));
    assert_eq!(air_sync_base::PAGE, 0x11);
}

#[test]
fn names_resolve() {
    assert_eq!(page_name(0x07), Some("FolderHierarchy"));
    assert_eq!(tag_name(0x00, 0x05), Some("Sync"));
    assert_eq!(tag_name(0x00, 0x16), Some("Commands"));
    assert_eq!(tag_name(0x07, 0x16), Some("FolderSync"));
    assert_eq!(tag_name(0x30, 0x05), None);
    for page in 0..=0x18 {
        assert!(page_name(page).is_some(), "page {page:#x}");
    }
}
