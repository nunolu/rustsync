//! Folder hierarchy: IMAP mailboxes as ActiveSync folders, and hierarchy diffs.
//!
//! Folder roles follow Z-Push 2.7.7 `backend/imap/imap.php` (`GetFolder`):
//! Inbox, Drafts, Sent and Trash get their special ActiveSync types; Junk,
//! Archive and everything else is a user mail folder. Roles come from
//! RFC 6154 special-use flags where the server sends them (Dovecot does),
//! and from well-known names otherwise.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

use crate::dav::{Collection, Kind};
use crate::imap::{Mailbox, SpecialUse, decode_mutf7};

/// ActiveSync folder types (MS-ASCMD 2.2.3.186.3).
pub mod folder_type {
    /// Default Inbox.
    pub const INBOX: u8 = 2;
    /// Default Drafts.
    pub const DRAFTS: u8 = 3;
    /// Default Deleted Items.
    pub const TRASH: u8 = 4;
    /// Default Sent Items.
    pub const SENT: u8 = 5;
    /// User-created mail folder.
    pub const USER_MAIL: u8 = 12;
    /// Default Tasks.
    pub const TASKS: u8 = 7;
    /// Default Calendar.
    pub const CALENDAR: u8 = 8;
    /// Default Contacts.
    pub const CONTACTS: u8 = 9;
    /// User-created calendar.
    pub const USER_CALENDAR: u8 = 13;
    /// User-created contacts folder.
    pub const USER_CONTACTS: u8 = 14;
    /// User-created tasks folder.
    pub const USER_TASKS: u8 = 15;
}

/// Marks a folder key as a DAV collection. IMAP mailbox names never hold
/// control characters, so the keys cannot clash.
const DAV_PREFIX: &str = "\u{1}dav:";

/// What a folder id stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An IMAP mailbox (raw name).
    Mailbox(String),
    /// A DAV collection.
    Dav(Collection),
}

/// The folder key of a DAV collection, as stored with its folder id.
#[must_use]
pub fn dav_key(kind: Kind, href: &str) -> String {
    format!("{DAV_PREFIX}{}:{href}", kind.tag())
}

/// What a stored folder key stands for.
#[must_use]
pub fn target(key: &str) -> Target {
    let Some(rest) = key.strip_prefix(DAV_PREFIX) else {
        return Target::Mailbox(key.to_owned());
    };
    let (tag, href) = rest.split_once(':').unwrap_or((rest, ""));
    match Kind::from_tag(tag) {
        Some(kind) => Target::Dav(Collection {
            href: href.to_owned(),
            name: String::new(),
            kind,
        }),
        None => Target::Mailbox(key.to_owned()),
    }
}

/// Whether a folder key is a DAV collection.
#[must_use]
pub fn is_dav_key(key: &str) -> bool {
    key.starts_with(DAV_PREFIX)
}

/// Builds the device's folders for DAV collections. The first collection
/// of each kind (by path) is the default folder of that kind.
///
/// `ids` maps each [`dav_key`] to its stable server id.
#[must_use]
pub fn build_dav<S: std::hash::BuildHasher>(
    collections: &[Collection],
    ids: &HashMap<String, u64, S>,
) -> Vec<Folder> {
    let mut sorted: Vec<&Collection> = collections.iter().collect();
    sorted.sort_by(|a, b| (a.kind, &a.href).cmp(&(b.kind, &b.href)));
    let mut seen = Vec::new();
    sorted
        .into_iter()
        .filter_map(|c| {
            let key = dav_key(c.kind, &c.href);
            let id = ids.get(&key)?;
            let first = !seen.contains(&c.kind);
            seen.push(c.kind);
            let kind = match (c.kind, first) {
                (Kind::Contacts, true) => folder_type::CONTACTS,
                (Kind::Contacts, false) => folder_type::USER_CONTACTS,
                (Kind::Calendar, true) => folder_type::CALENDAR,
                (Kind::Calendar, false) => folder_type::USER_CALENDAR,
                (Kind::Tasks, true) => folder_type::TASKS,
                (Kind::Tasks, false) => folder_type::USER_TASKS,
            };
            Some(Folder {
                server_id: id.to_string(),
                parent_id: ROOT.to_owned(),
                display_name: c.name.clone(),
                kind,
                imap_name: key,
            })
        })
        .collect()
}

/// The parent id of top-level folders.
pub const ROOT: &str = "0";

/// A folder as the device sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// Stable server id.
    pub server_id: String,
    /// Parent's server id, or `"0"`.
    pub parent_id: String,
    /// Name shown on the device.
    pub display_name: String,
    /// ActiveSync folder type.
    pub kind: u8,
    /// IMAP mailbox name (modified UTF-7), or the [`dav_key`] of a DAV
    /// collection. Not sent to the device.
    pub imap_name: String,
}

/// Differences between two hierarchy snapshots.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Changes<'a> {
    /// New folders.
    pub added: Vec<&'a Folder>,
    /// Renamed, moved or retyped folders.
    pub updated: Vec<&'a Folder>,
    /// Server ids of removed folders.
    pub deleted: Vec<&'a str>,
}

impl Changes<'_> {
    /// Total number of changes.
    #[must_use]
    pub fn count(&self) -> usize {
        self.added.len() + self.updated.len() + self.deleted.len()
    }
}

fn role(mb: &Mailbox) -> Option<u8> {
    if mb.name.eq_ignore_ascii_case("INBOX") {
        return Some(folder_type::INBOX);
    }
    match mb.special {
        Some(SpecialUse::Drafts) => return Some(folder_type::DRAFTS),
        Some(SpecialUse::Sent) => return Some(folder_type::SENT),
        Some(SpecialUse::Trash) => return Some(folder_type::TRASH),
        Some(SpecialUse::Junk | SpecialUse::Archive) => return None,
        None => {}
    }
    // Name guesses only apply to top-level mailboxes, also under an
    // "INBOX." namespace prefix.
    let mut rel = mb.name.as_str();
    if let Some(d) = mb.delimiter {
        if let Some((first, rest)) = rel.split_once(d)
            && first.eq_ignore_ascii_case("INBOX")
        {
            rel = rest;
        }
        if rel.contains(d) {
            return None;
        }
    }
    let leaf = rel.to_ascii_lowercase();
    match leaf.as_str() {
        "drafts" => Some(folder_type::DRAFTS),
        "sent" | "sent messages" | "sent items" => Some(folder_type::SENT),
        "trash" | "deleted messages" | "deleted items" => Some(folder_type::TRASH),
        _ => None,
    }
}

/// Picks at most one mailbox per special folder type: the first by name
/// wins, preferring server special-use flags over name guesses.
fn special_folders<'a>(
    mailboxes: impl Iterator<Item = &'a Mailbox> + Clone,
) -> HashMap<u8, &'a str> {
    let mut taken = HashMap::new();
    let flagged = mailboxes.clone().filter(|m| m.special.is_some());
    let guessed = mailboxes.filter(|m| m.special.is_none());
    for mb in flagged.chain(guessed) {
        if let Some(kind) = role(mb) {
            taken.entry(kind).or_insert(mb.name.as_str());
        }
    }
    taken
}

/// The mailbox deleted messages go to, if there is one.
#[must_use]
pub fn trash(mailboxes: &[Mailbox]) -> Option<&str> {
    let mut sorted: Vec<&Mailbox> = mailboxes.iter().filter(|m| m.selectable).collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    special_folders(sorted.into_iter())
        .get(&folder_type::TRASH)
        .copied()
}

/// The mailbox sent messages are saved to, if there is one.
#[must_use]
pub fn sent(mailboxes: &[Mailbox]) -> Option<&str> {
    let mut sorted: Vec<&Mailbox> = mailboxes.iter().filter(|m| m.selectable).collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    special_folders(sorted.into_iter())
        .get(&folder_type::SENT)
        .copied()
}

/// Builds the device's folder list from IMAP mailboxes.
///
/// `ids` maps each mailbox name to its stable server id. Non-selectable
/// mailboxes are skipped; their children are attached to the root.
#[must_use]
pub fn build<S: std::hash::BuildHasher>(
    mailboxes: &[Mailbox],
    ids: &HashMap<String, u64, S>,
) -> Vec<Folder> {
    let selectable: BTreeMap<&str, &Mailbox> = mailboxes
        .iter()
        .filter(|m| m.selectable && ids.contains_key(&m.name))
        .map(|m| (m.name.as_str(), m))
        .collect();

    let taken = special_folders(selectable.values().copied());

    selectable
        .values()
        .map(|mb| {
            let kind = taken
                .iter()
                .find(|(_, name)| **name == mb.name)
                .map_or(folder_type::USER_MAIL, |(k, _)| *k);
            let (parent, leaf) = match mb.delimiter.and_then(|d| mb.name.rsplit_once(d)) {
                Some((parent, leaf)) => (Some(parent), leaf),
                None => (None, mb.name.as_str()),
            };
            let parent_id = parent
                .filter(|_| kind == folder_type::USER_MAIL)
                .and_then(|p| selectable.get(p))
                .and_then(|p| ids.get(&p.name))
                .map_or_else(|| ROOT.to_owned(), u64::to_string);
            let display_name = if kind == folder_type::INBOX {
                "Inbox".to_owned()
            } else {
                decode_mutf7(leaf)
            };
            Folder {
                server_id: ids.get(&mb.name).map(u64::to_string).unwrap_or_default(),
                parent_id,
                display_name,
                kind,
                imap_name: mb.name.clone(),
            }
        })
        .collect()
}

/// Computes what changed from `old` to `new`.
#[must_use]
pub fn diff<'a>(old: &'a [Folder], new: &'a [Folder]) -> Changes<'a> {
    let old_by_id: HashMap<&str, &Folder> = old.iter().map(|f| (f.server_id.as_str(), f)).collect();
    let new_by_id: HashMap<&str, &Folder> = new.iter().map(|f| (f.server_id.as_str(), f)).collect();
    let mut changes = Changes::default();
    for f in new {
        match old_by_id.get(f.server_id.as_str()) {
            None => changes.added.push(f),
            Some(o)
                if o.parent_id != f.parent_id
                    || o.display_name != f.display_name
                    || o.kind != f.kind =>
            {
                changes.updated.push(f);
            }
            Some(_) => {}
        }
    }
    for f in old {
        if !new_by_id.contains_key(f.server_id.as_str()) {
            changes.deleted.push(&f.server_id);
        }
    }
    // Parents must be added before their children.
    let depth = |f: &Folder| {
        let mut d = 0usize;
        let mut cur = f;
        while cur.parent_id != ROOT && d < new.len() {
            match new_by_id.get(cur.parent_id.as_str()) {
                Some(p) => cur = p,
                None => break,
            }
            d += 1;
        }
        d
    };
    changes.added.sort_by_key(|f| depth(f));
    changes
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::collections::HashMap;

    use super::{ROOT, build, diff, folder_type as t};
    use crate::imap::{Mailbox, SpecialUse};

    fn mb(name: &str, special: Option<SpecialUse>) -> Mailbox {
        Mailbox {
            name: name.into(),
            delimiter: Some('.'),
            special,
            selectable: true,
        }
    }

    fn ids(names: &[&str]) -> HashMap<String, u64> {
        names
            .iter()
            .zip(1..)
            .map(|(n, i)| ((*n).to_owned(), i))
            .collect()
    }

    /// The folders a fresh ISPConfig/Dovecot mailbox has, plus user folders.
    fn ispconfig() -> Vec<Mailbox> {
        vec![
            mb("INBOX", None),
            mb("Sent", Some(SpecialUse::Sent)),
            mb("Drafts", Some(SpecialUse::Drafts)),
            mb("Trash", Some(SpecialUse::Trash)),
            mb("Junk", Some(SpecialUse::Junk)),
            mb("Projects", None),
            mb("Projects.2026", None),
            mb("Entw&APw-rfe", None),
        ]
    }

    #[test]
    fn maps_ispconfig_mailboxes() {
        let names = [
            "INBOX",
            "Sent",
            "Drafts",
            "Trash",
            "Junk",
            "Projects",
            "Projects.2026",
            "Entw&APw-rfe",
        ];
        let folders = build(&ispconfig(), &ids(&names));
        let by = |n: &str| folders.iter().find(|f| f.imap_name == n).unwrap();
        assert_eq!(
            (by("INBOX").kind, by("INBOX").display_name.as_str()),
            (t::INBOX, "Inbox")
        );
        assert_eq!(by("Sent").kind, t::SENT);
        assert_eq!(by("Drafts").kind, t::DRAFTS);
        assert_eq!(by("Trash").kind, t::TRASH);
        assert_eq!(by("Junk").kind, t::USER_MAIL);
        assert_eq!(super::trash(&ispconfig()), Some("Trash"));
        assert_eq!(by("Projects.2026").parent_id, by("Projects").server_id);
        assert_eq!(by("Projects.2026").display_name, "2026");
        assert_eq!(by("Projects").parent_id, ROOT);
        assert_eq!(by("Entw&APw-rfe").display_name, "Entwürfe");
    }

    #[test]
    fn guesses_roles_without_special_use() {
        let boxes = vec![
            mb("INBOX", None),
            mb("Sent Messages", None),
            mb("Deleted Messages", None),
            mb("Work.Sent", None),
        ];
        let folders = build(
            &boxes,
            &ids(&["INBOX", "Sent Messages", "Deleted Messages", "Work.Sent"]),
        );
        let by = |n: &str| folders.iter().find(|f| f.imap_name == n).unwrap();
        assert_eq!(by("Sent Messages").kind, t::SENT);
        assert_eq!(by("Deleted Messages").kind, t::TRASH);
        assert_eq!(
            by("Work.Sent").kind,
            t::USER_MAIL,
            "nested folders keep their user type"
        );
    }

    #[test]
    fn skips_unselectable_and_reparents_children() {
        let mut parent = mb("Archive", None);
        parent.selectable = false;
        let boxes = vec![mb("INBOX", None), parent, mb("Archive.2025", None)];
        let folders = build(&boxes, &ids(&["INBOX", "Archive", "Archive.2025"]));
        assert_eq!(folders.len(), 2);
        assert_eq!(
            folders
                .iter()
                .find(|f| f.imap_name == "Archive.2025")
                .unwrap()
                .parent_id,
            ROOT
        );
    }

    #[test]
    fn dav_folders_and_keys() {
        use crate::dav::{Collection, Kind};
        let cols = [
            Collection {
                href: "/u/work/".into(),
                name: "Work".into(),
                kind: Kind::Contacts,
            },
            Collection {
                href: "/u/contacts/".into(),
                name: "Contacts".into(),
                kind: Kind::Contacts,
            },
        ];
        let keys: Vec<String> = cols
            .iter()
            .map(|c| super::dav_key(c.kind, &c.href))
            .collect();
        let ids: HashMap<String, u64> = keys.iter().cloned().zip([20, 21]).collect();
        let folders = super::build_dav(&cols, &ids);
        assert_eq!(folders.len(), 2);
        assert_eq!(
            (folders[0].display_name.as_str(), folders[0].kind),
            ("Contacts", t::CONTACTS)
        );
        assert_eq!(
            (folders[1].server_id.as_str(), folders[1].kind),
            ("20", t::USER_CONTACTS)
        );
        assert!(super::is_dav_key(&folders[0].imap_name));
        assert_eq!(
            super::target(&folders[0].imap_name),
            super::Target::Dav(Collection {
                href: "/u/contacts/".into(),
                name: String::new(),
                kind: Kind::Contacts
            })
        );
        assert_eq!(
            super::target("INBOX"),
            super::Target::Mailbox("INBOX".into())
        );
    }

    #[test]
    fn diffs_hierarchies() {
        let names = [
            "INBOX",
            "Sent",
            "Drafts",
            "Trash",
            "Junk",
            "Projects",
            "Projects.2026",
            "Entw&APw-rfe",
        ];
        let before = build(&ispconfig(), &ids(&names));
        let all = diff(&[], &before);
        assert_eq!(all.added.len(), 8);
        assert_eq!(
            all.added.last().unwrap().imap_name,
            "Projects.2026",
            "children after parents"
        );

        let mut boxes = ispconfig();
        boxes.retain(|m| m.name != "Junk");
        boxes.push(mb("Receipts", None));
        let mut id_map = ids(&names);
        id_map.insert("Receipts".into(), 99);
        let after = build(&boxes, &id_map);
        let ch = diff(&before, &after);
        assert_eq!(
            ch.added
                .iter()
                .map(|f| f.imap_name.as_str())
                .collect::<Vec<_>>(),
            ["Receipts"]
        );
        assert_eq!(
            ch.deleted,
            [before
                .iter()
                .find(|f| f.imap_name == "Junk")
                .unwrap()
                .server_id
                .as_str()]
        );
        assert_eq!(ch.updated, [] as [&super::Folder; 0]);
        assert_eq!(diff(&after, &after).count(), 0);
    }
}
