//! Persistent per-device state in SQLite.
//!
//! Holds what Z-Push 2.7.7 keeps in its device manager and state machine:
//! known devices, their provisioning policy key and device information.
//! Sync state (folder and item sync keys) is added with FolderSync and Sync.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};

/// Current schema version, stored in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 1;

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

/// Identifies one device of one user.
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "state database error: {e}"),
            Self::Task(e) => write!(f, "state task failed: {e}"),
            Self::TooNew(v) => write!(f, "state database schema {v} is newer than this rustsync"),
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

    #[test]
    fn reopening_keeps_schema() {
        let dir = std::env::temp_dir().join(format!("rustsync-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.db");
        drop(StateStore::open(&path).unwrap());
        drop(StateStore::open(&path).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
