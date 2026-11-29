//! Persistent per-device state in SQLite.
//!
//! Holds what Z-Push 2.7.7 keeps in its device manager and state machine:
//! known devices, their provisioning policy key and device information.
//! the folder hierarchy last sent to each device (FolderSync), and stable
//! folder ids, and the item state of each synced collection (Sync).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::hierarchy::{Folder, Target};

/// Current schema version, stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 5;

const SCHEMA_V1: &str = "
CREATE TABLE device (
    user         TEXT NOT NULL,
    device_id    TEXT NOT NULL,
    device_type  TEXT NOT NULL,
    policy_key   INTEGER,
    model        TEXT,
    friendly_name TEXT,
    os           TEXT,
    user_agent   TEXT,
    first_seen   INTEGER NOT NULL DEFAULT (unixepoch()),
    last_seen    INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (user, device_id)
) STRICT;
";

const SCHEMA_V2: &str = "
CREATE TABLE folder_id (
    id        INTEGER PRIMARY KEY,
    user      TEXT NOT NULL,
    imap_name TEXT NOT NULL,
    UNIQUE (user, imap_name)
) STRICT;
CREATE TABLE hierarchy (
    user      TEXT NOT NULL,
    device_id TEXT NOT NULL,
    sync_key  INTEGER NOT NULL,
    folders   TEXT NOT NULL,
    PRIMARY KEY (user, device_id, sync_key)
) STRICT;
";

const SCHEMA_V3: &str = "
CREATE TABLE collection (
    user          TEXT NOT NULL,
    device_id     TEXT NOT NULL,
    collection_id TEXT NOT NULL,
    sync_key      INTEGER NOT NULL,
    state         TEXT NOT NULL,
    PRIMARY KEY (user, device_id, collection_id, sync_key)
) STRICT;
";

const SCHEMA_V4: &str = "
CREATE TABLE sent_mail (
    user      TEXT NOT NULL,
    device_id TEXT NOT NULL,
    client_id TEXT NOT NULL,
    sent_at   INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (user, device_id, client_id)
) STRICT;
";

const SCHEMA_V5: &str = "
CREATE TABLE device_data (
    user      TEXT NOT NULL,
    device_id TEXT NOT NULL,
    kind      TEXT NOT NULL,
    data      TEXT NOT NULL,
    PRIMARY KEY (user, device_id, kind)
) STRICT;
";

/// How long a SendMail ClientId is remembered.
const SENT_MAIL_RETENTION_SECS: i64 = 30 * 24 * 3600;

/// Identifies one device of one user.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceKey {
    /// Authenticated user name (lower-cased).
    pub user: String,
    /// Device id (lower-cased).
    pub device_id: String,
}

/// Device information sent in Provision or Settings (MS-ASCMD 2.2.3.45).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Model, e.g. `iPhone17,1`.
    pub model: Option<String>,
    /// Friendly name, e.g. `Nuno's iPhone`.
    pub friendly_name: Option<String>,
    /// Operating system, e.g. `iOS 26.1`.
    pub os: Option<String>,
    /// Client user agent.
    pub user_agent: Option<String>,
}

/// Errors from the state store.
#[derive(Debug)]
pub enum StateError {
    /// SQLite reported an error.
    Sqlite(rusqlite::Error),
    /// A blocking task panicked or was cancelled.
    Task(tokio::task::JoinError),
    /// The database was written by a newer rustsync.
    TooNew(i64),
    /// A stored JSON snapshot could not be read.
    Corrupt(serde_json::Error),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "state database error: {e}"),
            Self::Task(e) => write!(f, "state task failed: {e}"),
            Self::TooNew(v) => write!(f, "state database schema {v} is newer than this rustsync"),
            Self::Corrupt(e) => write!(f, "corrupt state snapshot: {e}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<rusqlite::Error> for StateError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

/// Thread-safe handle to the state database.
#[derive(Clone)]
pub struct StateStore {
    conn: Arc<Mutex<Connection>>,
}

impl StateStore {
    /// Opens (and if needed creates and migrates) the database at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if the database cannot be opened or migrated.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        Self::init(Connection::open(path)?)
    }

    /// Opens a private in-memory database (for tests).
    #[cfg(test)]
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] if SQLite fails.
    pub fn in_memory() -> Result<Self, StateError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self, StateError> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StateError::TooNew(version));
        }
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
        }
        if version < 2 {
            conn.execute_batch(SCHEMA_V2)?;
        }
        if version < 3 {
            conn.execute_batch(SCHEMA_V3)?;
        }
        if version < 4 {
            conn.execute_batch(SCHEMA_V4)?;
        }
        if version < 5 {
            conn.execute_batch(SCHEMA_V5)?;
        }
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs `f` with the connection on a blocking thread.
    async fn with<T, F>(&self, f: F) -> Result<T, StateError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> Result<T, rusqlite::Error> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap_or_else(PoisonError::into_inner);
            f(&guard)
        })
        .await
        .map_err(StateError::Task)?
        .map_err(StateError::Sqlite)
    }

    /// Records that a device was seen, creating it if new.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn touch_device(&self, key: &DeviceKey, device_type: &str) -> Result<(), StateError> {
        let (user, id, ty) = (
            key.user.clone(),
            key.device_id.clone(),
            device_type.to_owned(),
        );
        self.with(move |c| {
            c.execute(
                "INSERT INTO device (user, device_id, device_type) VALUES (?1, ?2, ?3)
                 ON CONFLICT (user, device_id)
                 DO UPDATE SET device_type = excluded.device_type, last_seen = unixepoch()",
                params![user, id, ty],
            )
            .map(drop)
        })
        .await
    }

    /// Returns the device's provisioned policy key, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn policy_key(&self, key: &DeviceKey) -> Result<Option<u32>, StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            c.query_row(
                "SELECT policy_key FROM device WHERE user = ?1 AND device_id = ?2",
                params![user, id],
                |r| r.get::<_, Option<u32>>(0),
            )
            .optional()
            .map(Option::flatten)
        })
        .await
    }

    /// Stores the final policy key after a successful provisioning.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn set_policy_key(&self, key: &DeviceKey, policy_key: u32) -> Result<(), StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            c.execute(
                "UPDATE device SET policy_key = ?3 WHERE user = ?1 AND device_id = ?2",
                params![user, id, policy_key],
            )
            .map(drop)
        })
        .await
    }

    /// Stores device information.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn set_device_info(
        &self,
        key: &DeviceKey,
        info: DeviceInfo,
    ) -> Result<(), StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            c.execute(
                "UPDATE device SET model = ?3, friendly_name = ?4, os = ?5, user_agent = ?6
                 WHERE user = ?1 AND device_id = ?2",
                params![
                    user,
                    id,
                    info.model,
                    info.friendly_name,
                    info.os,
                    info.user_agent
                ],
            )
            .map(drop)
        })
        .await
    }

    /// Returns stable numeric ids for the user's mailboxes, allocating new
    /// ids for mailboxes not seen before. Ids are per user, so a renamed
    /// mailbox gets a new id (and devices see a delete plus an add).
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn folder_ids(
        &self,
        user: &str,
        mailboxes: Vec<String>,
    ) -> Result<HashMap<String, u64>, StateError> {
        let user = user.to_owned();
        self.with(move |c| {
            let tx = c.unchecked_transaction()?;
            let mut ids = HashMap::with_capacity(mailboxes.len());
            {
                let mut insert = tx.prepare_cached(
                    "INSERT INTO folder_id (user, imap_name) VALUES (?1, ?2)
                     ON CONFLICT (user, imap_name) DO NOTHING",
                )?;
                let mut select = tx.prepare_cached(
                    "SELECT id FROM folder_id WHERE user = ?1 AND imap_name = ?2",
                )?;
                for name in mailboxes {
                    insert.execute(params![user, name])?;
                    let id: i64 = select.query_row(params![user, name], |r| r.get(0))?;
                    ids.insert(name, id.cast_unsigned());
                }
            }
            tx.commit()?;
            Ok(ids)
        })
        .await
    }

    /// Whether a message with this ClientId was already sent from the device.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn was_sent(&self, key: &DeviceKey, client_id: &str) -> Result<bool, StateError> {
        let (user, id, client) = (
            key.user.clone(),
            key.device_id.clone(),
            client_id.to_owned(),
        );
        self.with(move |c| {
            c.query_row(
                "SELECT 1 FROM sent_mail
                 WHERE user = ?1 AND device_id = ?2 AND client_id = ?3",
                params![user, id, client],
                |_| Ok(()),
            )
            .optional()
            .map(|r| r.is_some())
        })
        .await
    }

    /// Remembers a sent ClientId and forgets those older than 30 days.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn mark_sent(&self, key: &DeviceKey, client_id: &str) -> Result<(), StateError> {
        let (user, id, client) = (
            key.user.clone(),
            key.device_id.clone(),
            client_id.to_owned(),
        );
        self.with(move |c| {
            c.execute(
                "DELETE FROM sent_mail WHERE sent_at < unixepoch() - ?1",
                params![SENT_MAIL_RETENTION_SECS],
            )?;
            c.execute(
                "INSERT OR IGNORE INTO sent_mail (user, device_id, client_id) VALUES (?1, ?2, ?3)",
                params![user, id, client],
            )?;
            Ok(())
        })
        .await
    }

    /// Returns the folders sent to the device under `sync_key`.
    ///
    /// The current and the previous key are kept, so a device that lost a
    /// response can repeat its request with the older key.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure or a corrupt snapshot.
    pub async fn hierarchy(
        &self,
        key: &DeviceKey,
        sync_key: u64,
    ) -> Result<Option<Vec<Folder>>, StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        let sync_key = sync_key.cast_signed();
        let json = self
            .with(move |c| {
                c.query_row(
                    "SELECT folders FROM hierarchy
                     WHERE user = ?1 AND device_id = ?2 AND sync_key = ?3",
                    params![user, id, sync_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            })
            .await?;
        json.map(|j| serde_json::from_str(&j).map_err(StateError::Corrupt))
            .transpose()
    }

    /// Stores the folders sent to the device under `sync_key` and forgets
    /// keys older than `sync_key - 1`. Key 1 starts a new chain.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn set_hierarchy(
        &self,
        key: &DeviceKey,
        sync_key: u64,
        folders: &[Folder],
    ) -> Result<(), StateError> {
        let json = serde_json::to_string(folders).map_err(StateError::Corrupt)?;
        let sync_key = sync_key.cast_signed();
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM hierarchy WHERE user = ?1 AND device_id = ?2
                 AND (sync_key + 1 < ?3 OR ?3 = 1)",
                params![user, id, sync_key],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO hierarchy (user, device_id, sync_key, folders)
                 VALUES (?1, ?2, ?3, ?4)",
                params![user, id, sync_key, json],
            )?;
            tx.commit()
        })
        .await
    }

    /// Returns a per-device JSON record of the given kind (for example the
    /// last Ping parameters).
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure or a corrupt record.
    pub async fn device_data<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &DeviceKey,
        kind: &'static str,
    ) -> Result<Option<T>, StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        let json = self
            .with(move |c| {
                c.query_row(
                    "SELECT data FROM device_data WHERE user = ?1 AND device_id = ?2 AND kind = ?3",
                    params![user, id, kind],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            })
            .await?;
        json.map(|j| serde_json::from_str(&j).map_err(StateError::Corrupt))
            .transpose()
    }

    /// Stores a per-device JSON record, replacing the previous one.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn set_device_data<T: Serialize>(
        &self,
        key: &DeviceKey,
        kind: &'static str,
        data: &T,
    ) -> Result<(), StateError> {
        let json = serde_json::to_string(data).map_err(StateError::Corrupt)?;
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            c.execute(
                "INSERT OR REPLACE INTO device_data (user, device_id, kind, data)
                 VALUES (?1, ?2, ?3, ?4)",
                params![user, id, kind, json],
            )
            .map(drop)
        })
        .await
    }

    /// Returns the IMAP mailbox name behind a folder id of the user;
    /// `None` for unknown ids and for DAV collections.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn mailbox_name(
        &self,
        user: &str,
        folder_id: &str,
    ) -> Result<Option<String>, StateError> {
        Ok(match self.folder_target(user, folder_id).await? {
            Some(Target::Mailbox(name)) => Some(name),
            _ => None,
        })
    }

    /// Returns what a folder id of the user stands for.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn folder_target(
        &self,
        user: &str,
        folder_id: &str,
    ) -> Result<Option<Target>, StateError> {
        let Ok(id) = folder_id.parse::<i64>() else {
            return Ok(None);
        };
        let user = user.to_owned();
        let key: Option<String> = self
            .with(move |c| {
                c.query_row(
                    "SELECT imap_name FROM folder_id WHERE user = ?1 AND id = ?2",
                    params![user, id],
                    |r| r.get(0),
                )
                .optional()
            })
            .await?;
        Ok(key.map(|k| crate::hierarchy::target(&k)))
    }

    /// Returns the newest sync key stored for a collection.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn latest_collection_key(
        &self,
        key: &DeviceKey,
        collection_id: &str,
    ) -> Result<Option<u64>, StateError> {
        let (user, id, coll) = (
            key.user.clone(),
            key.device_id.clone(),
            collection_id.to_owned(),
        );
        let k: Option<i64> = self
            .with(move |c| {
                c.query_row(
                    "SELECT MAX(sync_key) FROM collection WHERE user = ?1 AND device_id = ?2
                     AND collection_id = ?3",
                    params![user, id, coll],
                    |r| r.get(0),
                )
            })
            .await?;
        Ok(k.map(i64::cast_unsigned))
    }

    /// Returns a collection's state stored under `sync_key`. As with the
    /// hierarchy, the current and the previous key are kept.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure or a corrupt snapshot.
    pub async fn collection<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &DeviceKey,
        collection_id: &str,
        sync_key: u64,
    ) -> Result<Option<T>, StateError> {
        let (user, id, coll) = (
            key.user.clone(),
            key.device_id.clone(),
            collection_id.to_owned(),
        );
        let sync_key = sync_key.cast_signed();
        let json = self
            .with(move |c| {
                c.query_row(
                    "SELECT state FROM collection WHERE user = ?1 AND device_id = ?2
                     AND collection_id = ?3 AND sync_key = ?4",
                    params![user, id, coll, sync_key],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            })
            .await?;
        json.map(|j| serde_json::from_str(&j).map_err(StateError::Corrupt))
            .transpose()
    }

    /// Stores a collection's state under `sync_key`, dropping keys older
    /// than `sync_key - 1`. Key 1 starts a new chain.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn set_collection<T: Serialize>(
        &self,
        key: &DeviceKey,
        collection_id: &str,
        sync_key: u64,
        state: &T,
    ) -> Result<(), StateError> {
        let json = serde_json::to_string(state).map_err(StateError::Corrupt)?;
        let (user, id, coll) = (
            key.user.clone(),
            key.device_id.clone(),
            collection_id.to_owned(),
        );
        let sync_key = sync_key.cast_signed();
        self.with(move |c| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "DELETE FROM collection WHERE user = ?1 AND device_id = ?2 AND collection_id = ?3
                 AND (sync_key + 1 < ?4 OR ?4 = 1)",
                params![user, id, coll, sync_key],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO collection (user, device_id, collection_id, sync_key, state)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![user, id, coll, sync_key, json],
            )?;
            tx.commit()
        })
        .await
    }

    /// Returns the newest stored state of a collection and its key.
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure or a corrupt snapshot.
    pub async fn latest_collection<T: DeserializeOwned + Send + 'static>(
        &self,
        key: &DeviceKey,
        collection_id: &str,
    ) -> Result<Option<(u64, T)>, StateError> {
        let (user, id, coll) = (
            key.user.clone(),
            key.device_id.clone(),
            collection_id.to_owned(),
        );
        let row = self
            .with(move |c| {
                c.query_row(
                    "SELECT sync_key, state FROM collection WHERE user = ?1 AND device_id = ?2
                     AND collection_id = ?3 ORDER BY sync_key DESC LIMIT 1",
                    params![user, id, coll],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
            })
            .await?;
        row.map(|(k, j)| {
            serde_json::from_str(&j)
                .map(|t| (k.cast_unsigned(), t))
                .map_err(StateError::Corrupt)
        })
        .transpose()
    }

    /// Applies `f` to every stored state of a collection (current and
    /// previous key), for changes the device made outside Sync (MoveItems).
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure or a corrupt snapshot.
    pub async fn update_collection<T, F>(
        &self,
        key: &DeviceKey,
        collection_id: &str,
        f: F,
    ) -> Result<(), StateError>
    where
        T: DeserializeOwned + Serialize,
        F: Fn(&mut T) + Send + 'static,
    {
        let (user, id, coll) = (
            key.user.clone(),
            key.device_id.clone(),
            collection_id.to_owned(),
        );
        let result = self
            .with(move |c| {
                let tx = c.unchecked_transaction()?;
                let rows: Vec<(i64, String)> = tx
                    .prepare(
                        "SELECT sync_key, state FROM collection
                         WHERE user = ?1 AND device_id = ?2 AND collection_id = ?3",
                    )?
                    .query_map(params![user, id, coll], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?;
                for (k, json) in rows {
                    let Ok(mut state) = serde_json::from_str::<T>(&json) else {
                        return Ok(Err(k));
                    };
                    f(&mut state);
                    let Ok(json) = serde_json::to_string(&state) else {
                        return Ok(Err(k));
                    };
                    tx.execute(
                        "UPDATE collection SET state = ?5 WHERE user = ?1 AND device_id = ?2
                         AND collection_id = ?3 AND sync_key = ?4",
                        params![user, id, coll, k, json],
                    )?;
                }
                tx.commit()?;
                Ok(Ok(()))
            })
            .await?;
        result.map_err(|k| {
            StateError::Corrupt(serde::de::Error::custom(format!(
                "collection state under key {k}"
            )))
        })
    }

    /// Reads device information (for tests; admin tooling later).
    #[cfg(test)]
    ///
    /// # Errors
    ///
    /// Returns [`StateError`] on database failure.
    pub async fn device_info(&self, key: &DeviceKey) -> Result<Option<DeviceInfo>, StateError> {
        let (user, id) = (key.user.clone(), key.device_id.clone());
        self.with(move |c| {
            c.query_row(
                "SELECT model, friendly_name, os, user_agent FROM device
                 WHERE user = ?1 AND device_id = ?2",
                params![user, id],
                |r| {
                    Ok(DeviceInfo {
                        model: r.get(0)?,
                        friendly_name: r.get(1)?,
                        os: r.get(2)?,
                        user_agent: r.get(3)?,
                    })
                },
            )
            .optional()
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::{DeviceInfo, DeviceKey, StateStore};
    use crate::hierarchy::Folder;

    fn key() -> DeviceKey {
        DeviceKey {
            user: "nuno@example.org".into(),
            device_id: "abc123".into(),
        }
    }

    #[tokio::test]
    async fn stores_policy_key_and_info() {
        let s = StateStore::in_memory().unwrap();
        assert_eq!(s.policy_key(&key()).await.unwrap(), None);
        s.touch_device(&key(), "iPhone").await.unwrap();
        assert_eq!(s.policy_key(&key()).await.unwrap(), None);
        s.set_policy_key(&key(), 123_456_789).await.unwrap();
        assert_eq!(s.policy_key(&key()).await.unwrap(), Some(123_456_789));
        let info = DeviceInfo {
            model: Some("iPhone17,1".into()),
            ..DeviceInfo::default()
        };
        s.set_device_info(&key(), info.clone()).await.unwrap();
        assert_eq!(s.device_info(&key()).await.unwrap(), Some(info));
    }

    #[tokio::test]
    async fn folder_ids_are_stable_per_user() {
        let s = StateStore::in_memory().unwrap();
        let a = s
            .folder_ids("a@x", vec!["INBOX".into(), "Sent".into()])
            .await
            .unwrap();
        let again = s
            .folder_ids("a@x", vec!["Sent".into(), "Trash".into(), "INBOX".into()])
            .await
            .unwrap();
        assert_eq!(a["INBOX"], again["INBOX"]);
        assert_eq!(a["Sent"], again["Sent"]);
        assert!(!a.values().any(|v| *v == again["Trash"]));
        let b = s.folder_ids("b@x", vec!["INBOX".into()]).await.unwrap();
        assert_ne!(a["INBOX"], b["INBOX"]);
    }

    #[tokio::test]
    async fn stores_hierarchy_snapshot() {
        let s = StateStore::in_memory().unwrap();
        assert!(s.hierarchy(&key(), 1).await.unwrap().is_none());
        let folder = |n: &str| Folder {
            server_id: n.into(),
            parent_id: "0".into(),
            display_name: n.into(),
            kind: 12,
            imap_name: n.into(),
        };
        for k in 1..=3 {
            s.set_hierarchy(&key(), k, &[folder(&k.to_string())])
                .await
                .unwrap();
        }
        assert!(
            s.hierarchy(&key(), 1).await.unwrap().is_none(),
            "older keys are dropped"
        );
        assert_eq!(
            s.hierarchy(&key(), 2).await.unwrap(),
            Some(vec![folder("2")])
        );
        assert_eq!(
            s.hierarchy(&key(), 3).await.unwrap(),
            Some(vec![folder("3")])
        );
        // A reset (key 1) discards the old chain.
        s.set_hierarchy(&key(), 1, &[]).await.unwrap();
        assert!(s.hierarchy(&key(), 3).await.unwrap().is_none());
        assert_eq!(s.hierarchy(&key(), 1).await.unwrap(), Some(vec![]));
    }

    #[tokio::test]
    async fn stores_collection_state_and_resolves_mailboxes() {
        let s = StateStore::in_memory().unwrap();
        let ids = s
            .folder_ids("nuno@example.org", vec!["INBOX".into()])
            .await
            .unwrap();
        let inbox = ids["INBOX"].to_string();
        assert_eq!(
            s.mailbox_name("nuno@example.org", &inbox)
                .await
                .unwrap()
                .as_deref(),
            Some("INBOX")
        );
        assert_eq!(
            s.mailbox_name("other@example.org", &inbox).await.unwrap(),
            None
        );
        assert_eq!(s.mailbox_name("nuno@example.org", "x").await.unwrap(), None);

        for k in 1..=3u64 {
            s.set_collection(&key(), &inbox, k, &vec![k]).await.unwrap();
        }
        assert_eq!(
            s.collection::<Vec<u64>>(&key(), &inbox, 1).await.unwrap(),
            None
        );
        assert_eq!(
            s.collection(&key(), &inbox, 2).await.unwrap(),
            Some(vec![2u64])
        );
        assert_eq!(
            s.collection::<Vec<u64>>(&key(), "9", 3).await.unwrap(),
            None
        );
        s.set_collection(&key(), &inbox, 1, &Vec::<u64>::new())
            .await
            .unwrap();
        assert_eq!(
            s.collection::<Vec<u64>>(&key(), &inbox, 3).await.unwrap(),
            None
        );
    }

    #[test]
    fn reopening_keeps_schema() {
        let dir = std::env::temp_dir().join(format!("rustsync-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        drop(StateStore::open(&path).unwrap());
        drop(StateStore::open(&path).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn stores_device_data() {
        let s = StateStore::in_memory().unwrap();
        let k = key();
        assert_eq!(s.device_data::<Vec<u32>>(&k, "ping").await.unwrap(), None);
        s.set_device_data(&k, "ping", &vec![1u32, 2]).await.unwrap();
        s.set_device_data(&k, "ping", &vec![3u32]).await.unwrap();
        s.set_device_data(&k, "other", &vec![9u32]).await.unwrap();
        assert_eq!(
            s.device_data::<Vec<u32>>(&k, "ping").await.unwrap(),
            Some(vec![3])
        );
    }
}
