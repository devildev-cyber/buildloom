//! Persistent state in `.buildloom/state.db` (ARCHITECTURE.md §10).
//!
//! Only the coordinator writes. Every transaction that matters for
//! correctness commits durably (`journal_mode=WAL`, `synchronous=FULL`)
//! before the step that depends on it.
//!
//! SQLite opens its files by path. The database and its WAL and SHM files
//! are therefore checked for exclusive ownership (single link, owned by the
//! current user) both before and after the connection is opened, and the
//! database must still be the file that was checked.

use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params};

use crate::fingerprint::Fingerprint;
use crate::fsops::Root;
use crate::identity::{ActionKey, Definition};
use crate::manifest::{ActionId, STATE_DIR_NAME};
use crate::path::WorkspacePath;
use crate::statedir::{StateDir, StateDirError, StateFile};

/// Version stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i32 = 1;

const SCHEMA: &str = "
CREATE TABLE records(
    action_id   TEXT PRIMARY KEY,
    action_key  BLOB NOT NULL,
    definition  TEXT NOT NULL,
    finished_at INTEGER NOT NULL,
    duration_ms INTEGER NOT NULL
);
CREATE TABLE record_files(
    action_id  TEXT NOT NULL REFERENCES records ON DELETE CASCADE,
    role       TEXT NOT NULL CHECK (role IN ('explicit','implicit','tool','output')),
    path       TEXT NOT NULL,
    hash       BLOB NOT NULL,
    size       INTEGER NOT NULL,
    executable INTEGER NOT NULL,
    PRIMARY KEY (action_id, role, path)
);
CREATE TABLE owned_outputs(
    path      TEXT PRIMARY KEY,
    action_id TEXT NOT NULL
);
CREATE TABLE last_build(
    action_id   TEXT PRIMARY KEY,
    outcome     TEXT NOT NULL,
    reasons     TEXT NOT NULL,
    exit_status INTEGER,
    signal      INTEGER
);
";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    State(#[from] StateDirError),
    #[error("{STATE_DIR_NAME}/state.db: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error(
        "{STATE_DIR_NAME}/state.db has schema version {found}; this BuildLoom uses version {SCHEMA_VERSION}. Run `buildloom clean --state` to start over"
    )]
    SchemaVersion { found: i32 },
    #[error("{STATE_DIR_NAME}/state.db: replaced while it was being opened")]
    Replaced,
    #[error("{STATE_DIR_NAME}/state.db: corrupt record for {action}: {message}")]
    Corrupt { action: String, message: String },
}

/// A committed record of one successful execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub key: ActionKey,
    pub definition: Definition,
    /// Declared inputs by path, as observed before the execution.
    pub inputs: BTreeMap<String, Fingerprint>,
    /// The best-effort tool fingerprint: canonical path and contents.
    pub tool: Option<(String, Fingerprint)>,
    pub outputs: BTreeMap<String, Fingerprint>,
    pub finished_at: i64,
    pub duration_ms: i64,
}

/// The outcome of an action in the most recent build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastBuild {
    pub action: String,
    pub outcome: String,
    /// Reasons and notes, one sentence each.
    pub reasons: Vec<String>,
    pub exit_status: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Builds: the database is created if needed.
    ReadWrite,
    /// `explain` and `inspect`: never written.
    ReadOnly,
    /// `clean`: read-write, but a missing database is not created.
    Update,
}

pub struct Store {
    conn: Connection,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Store")
    }
}

fn identity(file: &std::fs::File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn is_missing(e: &StateDirError) -> bool {
    matches!(e, StateDirError::Io { source, .. } if source.kind() == io::ErrorKind::NotFound)
}

/// Checks the WAL and SHM files, if they exist.
fn check_companions(state: &StateDir) -> Result<(), StoreError> {
    for file in [StateFile::DatabaseWal, StateFile::DatabaseShm] {
        match state.open_file(file, false) {
            Ok(_) => {}
            Err(e) if is_missing(&e) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

impl Store {
    /// Opens the state database. With [`Access::ReadOnly`], a missing
    /// database gives `None`.
    pub fn open(root: &Root, state: &StateDir, access: Access) -> Result<Option<Self>, StoreError> {
        let create = access == Access::ReadWrite;
        let checked = match state.open_file(StateFile::Database, create) {
            Ok(file) => file,
            Err(e) if !create && is_missing(&e) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let before = identity(&checked).map_err(|e| StoreError::Sqlite(io_to_sqlite(e)))?;
        check_companions(state)?;

        let path = root
            .path()
            .join(STATE_DIR_NAME)
            .join(StateFile::Database.name());
        let flags = match access {
            Access::ReadWrite | Access::Update => OpenFlags::SQLITE_OPEN_READ_WRITE,
            Access::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
        } | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        if access != Access::ReadOnly {
            conn.pragma_update(None, "journal_mode", "WAL")?;
            conn.pragma_update(None, "synchronous", "FULL")?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;

        // After the open: the database is still the checked file, and the
        // files SQLite may have created are exclusively ours too.
        let after = state.open_file(StateFile::Database, false)?;
        if identity(&after).map_err(|e| StoreError::Sqlite(io_to_sqlite(e)))? != before {
            return Err(StoreError::Replaced);
        }
        check_companions(state)?;

        let mut store = Self { conn };
        let version: i32 = store
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        match (version, access) {
            (SCHEMA_VERSION, _) => {}
            (0, Access::ReadWrite) if store.is_empty()? => {
                let tx = store.conn.transaction()?;
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                tx.commit()?;
            }
            // An empty database that no build has initialized yet.
            (0, Access::ReadOnly | Access::Update) if store.is_empty()? => return Ok(None),
            (found, _) => return Err(StoreError::SchemaVersion { found }),
        }
        Ok(Some(store))
    }

    fn is_empty(&self) -> Result<bool, StoreError> {
        let tables: i64 = self
            .conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
        Ok(tables == 0)
    }

    /// The record of `action`, if any.
    pub fn record(&self, action: &ActionId) -> Result<Option<Record>, StoreError> {
        let id = action.as_str();
        let Some((key, definition, finished_at, duration_ms)) = self
            .conn
            .query_row(
                "SELECT action_key, definition, finished_at, duration_ms FROM records WHERE action_id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?
        else {
            return Ok(None);
        };
        let corrupt = |message: String| StoreError::Corrupt {
            action: id.to_owned(),
            message,
        };
        let key: [u8; 32] = key
            .try_into()
            .map_err(|_| corrupt("action key is not 32 bytes".to_owned()))?;
        let definition: Definition =
            serde_json::from_str(&definition).map_err(|e| corrupt(e.to_string()))?;
        let mut record = Record {
            key: ActionKey(key),
            definition,
            inputs: BTreeMap::new(),
            tool: None,
            outputs: BTreeMap::new(),
            finished_at,
            duration_ms,
        };
        let mut stmt = self.conn.prepare(
            "SELECT role, path, hash, size, executable FROM record_files WHERE action_id = ?1",
        )?;
        let rows = stmt.query_map([id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })?;
        for row in rows {
            let (role, path, hash, size, executable) = row?;
            let fingerprint = Fingerprint {
                hash: hash
                    .try_into()
                    .map_err(|_| corrupt(format!("{path}: hash is not 32 bytes")))?,
                size: size as u64,
                executable,
            };
            match role.as_str() {
                "explicit" | "implicit" => {
                    record.inputs.insert(path, fingerprint);
                }
                "output" => {
                    record.outputs.insert(path, fingerprint);
                }
                "tool" => record.tool = Some((path, fingerprint)),
                other => return Err(corrupt(format!("unknown role {other:?}"))),
            }
        }
        Ok(Some(record))
    }

    /// Starts a build: forgets the outcomes of the previous one.
    pub fn begin_build(&mut self) -> Result<(), StoreError> {
        self.conn.execute("DELETE FROM last_build", [])?;
        Ok(())
    }

    /// The invalidation transaction (§10.2 step 2), committed durably
    /// before the action is spawned: the record is deleted, its outputs
    /// become owned, and its outcome is `started`. An always-run action
    /// loses its record too: it may have one from an earlier, stamped
    /// definition.
    pub fn invalidate(
        &mut self,
        action: &ActionId,
        outputs: &[WorkspacePath],
        reasons: &[String],
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "DELETE FROM records WHERE action_id = ?1",
            [action.as_str()],
        )?;
        for output in outputs {
            tx.execute(
                "INSERT INTO owned_outputs(path, action_id) VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET action_id = excluded.action_id",
                params![output.as_str(), action.as_str()],
            )?;
        }
        set_outcome(&tx, action, "started", reasons, None, None)?;
        tx.commit()?;
        Ok(())
    }

    /// The record transaction (§10.2 step 10).
    pub fn commit_record(
        &mut self,
        action: &ActionId,
        record: &Record,
        reasons: &[String],
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let id = action.as_str();
        tx.execute("DELETE FROM records WHERE action_id = ?1", [id])?;
        let definition =
            serde_json::to_string(&record.definition).map_err(|e| StoreError::Corrupt {
                action: id.to_owned(),
                message: e.to_string(),
            })?;
        tx.execute(
            "INSERT INTO records(action_id, action_key, definition, finished_at, duration_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                id,
                &record.key.0[..],
                definition,
                record.finished_at,
                record.duration_ms
            ],
        )?;
        let roles: BTreeMap<&str, &str> = record
            .definition
            .inputs
            .iter()
            .map(|input| (input.path.as_str(), input.role.as_str()))
            .collect();
        let mut insert = tx.prepare(
            "INSERT INTO record_files(action_id, role, path, hash, size, executable)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut row = |role: &str, path: &str, f: &Fingerprint| {
            insert.execute(params![
                id,
                role,
                path,
                &f.hash[..],
                f.size as i64,
                f.executable
            ])
        };
        for (path, fingerprint) in &record.inputs {
            let role = roles.get(path.as_str()).copied().unwrap_or("explicit");
            row(role, path, fingerprint)?;
        }
        if let Some((path, fingerprint)) = &record.tool {
            row("tool", path, fingerprint)?;
        }
        for (path, fingerprint) in &record.outputs {
            row("output", path, fingerprint)?;
        }
        drop(insert);
        set_outcome(&tx, action, "succeeded", reasons, Some(0), None)?;
        tx.commit()?;
        Ok(())
    }

    /// Records the outcome of an action in this build.
    pub fn set_outcome(
        &mut self,
        action: &ActionId,
        outcome: &str,
        reasons: &[String],
        exit_status: Option<i32>,
        signal: Option<i32>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        set_outcome(&tx, action, outcome, reasons, exit_status, signal)?;
        tx.commit()?;
        Ok(())
    }

    /// The actions that have a record.
    pub fn record_ids(&self) -> Result<Vec<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT action_id FROM records ORDER BY action_id")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(ids)
    }

    /// Deletes the records and last-build outcomes of `actions`, in one
    /// transaction.
    pub fn delete_records(&mut self, actions: &[String]) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        for action in actions {
            tx.execute("DELETE FROM records WHERE action_id = ?1", [action])?;
            tx.execute("DELETE FROM last_build WHERE action_id = ?1", [action])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Deletes every record and every last-build outcome.
    pub fn delete_all_records(&mut self) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM records", [])?;
        tx.execute("DELETE FROM last_build", [])?;
        tx.commit()?;
        Ok(())
    }

    /// Every path in `owned_outputs`, with the action that claimed it.
    pub fn owned_outputs(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, action_id FROM owned_outputs ORDER BY path")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Removes `paths` from `owned_outputs`, in one transaction.
    pub fn forget_owned(&mut self, paths: &[String]) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        for path in paths {
            tx.execute("DELETE FROM owned_outputs WHERE path = ?1", [path])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The outcomes of the most recent build.
    pub fn last_build(&self) -> Result<BTreeMap<String, LastBuild>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT action_id, outcome, reasons, exit_status, signal FROM last_build")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i32>>(3)?,
                row.get::<_, Option<i32>>(4)?,
            ))
        })?;
        let mut result = BTreeMap::new();
        for row in rows {
            let (action, outcome, reasons, exit_status, signal) = row?;
            let reasons = serde_json::from_str(&reasons).map_err(|e| StoreError::Corrupt {
                action: action.clone(),
                message: e.to_string(),
            })?;
            result.insert(
                action.clone(),
                LastBuild {
                    action,
                    outcome,
                    reasons,
                    exit_status,
                    signal,
                },
            );
        }
        Ok(result)
    }
}

fn set_outcome(
    tx: &Transaction<'_>,
    action: &ActionId,
    outcome: &str,
    reasons: &[String],
    exit_status: Option<i32>,
    signal: Option<i32>,
) -> Result<(), StoreError> {
    let reasons = serde_json::to_string(reasons).expect("strings serialize");
    tx.execute(
        "INSERT INTO last_build(action_id, outcome, reasons, exit_status, signal)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(action_id) DO UPDATE SET outcome = excluded.outcome,
             reasons = excluded.reasons, exit_status = excluded.exit_status,
             signal = excluded.signal",
        params![action.as_str(), outcome, reasons, exit_status, signal],
    )?;
    Ok(())
}

fn io_to_sqlite(e: io::Error) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeclaredInput;

    fn setup() -> (tempfile::TempDir, Root, StateDir) {
        let tmp = tempfile::tempdir().unwrap();
        let root = Root::open(tmp.path()).unwrap();
        let state = StateDir::create(&root).unwrap();
        (tmp, root, state)
    }

    fn fp(byte: u8) -> Fingerprint {
        Fingerprint {
            hash: [byte; 32],
            size: byte as u64,
            executable: byte % 2 == 1,
        }
    }

    fn record() -> Record {
        let definition = Definition {
            argv: vec!["cc".into()],
            env: BTreeMap::new(),
            cwd: ".".into(),
            inputs: vec![
                DeclaredInput {
                    role: "explicit".into(),
                    path: "a.c".into(),
                },
                DeclaredInput {
                    role: "implicit".into(),
                    path: "build/gen.h".into(),
                },
            ],
            outputs: vec!["build/a.o".into()],
            stamp: false,
        };
        Record {
            key: definition.key(),
            inputs: [("a.c".to_owned(), fp(1)), ("build/gen.h".to_owned(), fp(2))]
                .into_iter()
                .collect(),
            tool: Some(("/usr/bin/cc".into(), fp(3))),
            outputs: [("build/a.o".to_owned(), fp(4))].into_iter().collect(),
            definition,
            finished_at: 1_700_000_000,
            duration_ms: 12,
        }
    }

    #[test]
    fn records_round_trip_and_invalidation_deletes_them() {
        let (_tmp, root, state) = setup();
        let mut store = Store::open(&root, &state, Access::ReadWrite)
            .unwrap()
            .unwrap();
        let id = ActionId::new("a");
        assert_eq!(store.record(&id).unwrap(), None);
        store
            .commit_record(&id, &record(), &["no record".into()])
            .unwrap();
        assert_eq!(store.record(&id).unwrap(), Some(record()));
        let out = [WorkspacePath::parse("build/a.o").unwrap()];
        store
            .invalidate(&id, &out, &["source changed".into()])
            .unwrap();
        assert_eq!(store.record(&id).unwrap(), None);
        let last = store.last_build().unwrap();
        assert_eq!(last["a"].outcome, "started");
        assert_eq!(last["a"].reasons, ["source changed"]);
        drop(store);

        // A read-only connection sees the same state.
        let reader = Store::open(&root, &state, Access::ReadOnly)
            .unwrap()
            .unwrap();
        assert_eq!(reader.last_build().unwrap()["a"].outcome, "started");
    }

    #[test]
    fn read_only_open_of_missing_database_is_none() {
        let (tmp, root, state) = setup();
        assert!(
            Store::open(&root, &state, Access::ReadOnly)
                .unwrap()
                .is_none()
        );
        assert!(!tmp.path().join(".buildloom/state.db").exists());
    }

    #[test]
    fn schema_version_mismatch_is_refused() {
        let (tmp, root, state) = setup();
        drop(Store::open(&root, &state, Access::ReadWrite).unwrap());
        let conn = Connection::open(tmp.path().join(".buildloom/state.db")).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        drop(conn);
        let err = Store::open(&root, &state, Access::ReadWrite).unwrap_err();
        assert!(
            matches!(err, StoreError::SchemaVersion { found: 99 }),
            "{err}"
        );
    }

    // FS23 for the database files that SQLite opens by path.
    #[test]
    fn fs23_hard_linked_database_files_are_refused_before_sqlite_opens_them() {
        let (tmp, root, state) = setup();
        let victim = tmp.path().join("victim");
        for name in ["state.db", "state.db-wal", "state.db-shm"] {
            std::fs::write(&victim, "precious").unwrap();
            let path = tmp.path().join(".buildloom").join(name);
            let _ = std::fs::remove_file(&path);
            std::fs::hard_link(&victim, &path).unwrap();
            let err = Store::open(&root, &state, Access::ReadWrite).unwrap_err();
            assert!(
                matches!(err, StoreError::State(StateDirError::HardLinked { .. })),
                "{name}: {err}"
            );
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
            std::fs::remove_file(&path).unwrap();
            let _ = std::fs::remove_file(tmp.path().join(".buildloom/state.db"));
        }
    }

    #[test]
    fn symlinked_database_is_refused() {
        let (tmp, root, state) = setup();
        std::fs::write(tmp.path().join("victim"), "precious").unwrap();
        std::os::unix::fs::symlink("../victim", tmp.path().join(".buildloom/state.db")).unwrap();
        let err = Store::open(&root, &state, Access::ReadWrite).unwrap_err();
        assert!(
            matches!(err, StoreError::State(StateDirError::Symlink { .. })),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("victim")).unwrap(),
            "precious"
        );
    }
}
