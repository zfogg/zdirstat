//! Durable progress for a root's first complete service traversal.
//!
//! A directory can be retired only after its observations have committed to
//! the index. If the process exits between those two operations, it is visited
//! again; the checkpoint never skips an uncommitted directory.
use super::{
    Error, Index,
    storage::{self, NativePath},
};
use crate::snapshot::ObjectId;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions, TryLockError},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::{Duration, SystemTime},
};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS initial_scan_roots (
  root BLOB PRIMARY KEY, object BLOB NOT NULL, complete INTEGER NOT NULL DEFAULT 0,
  verify_after_pending INTEGER NOT NULL DEFAULT 0, reconcile_active INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS initial_scan_directories (
  root BLOB NOT NULL, path BLOB NOT NULL, finished INTEGER NOT NULL DEFAULT 0,
  deferred INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(root, path), FOREIGN KEY(root) REFERENCES initial_scan_roots(root) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS initial_scan_pending ON initial_scan_directories(root, finished, path);
CREATE TABLE IF NOT EXISTS initial_scan_seen (
  root BLOB NOT NULL, parent BLOB NOT NULL, path BLOB NOT NULL,
  PRIMARY KEY(root, parent, path)
);
CREATE TABLE IF NOT EXISTS initial_scan_passes (
  root BLOB PRIMARY KEY, started BLOB NOT NULL,
  FOREIGN KEY(root) REFERENCES initial_scan_roots(root) ON DELETE CASCADE
);
";

#[cfg(test)]
thread_local! {
    static AFTER_CHECKPOINT_LOOKUP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// A persistent queue for one root, stored beside its committed index.
pub struct InitialScan {
    connection: Mutex<Connection>,
    root: PathBuf,
    _lease: File,
}

/// Persistent lock files for this database live together so scanner and
/// watcher exclusions can name the exact service-owned directory.
pub(crate) fn lease_directory(database: &Path) -> Result<PathBuf, Error> {
    let database = dunce::canonicalize(database)?;
    let parent = database
        .parent()
        .ok_or(Error::Invalid("index needs a parent directory"))?;
    let digest = Sha256::digest(NativePath::new(&database).0);
    Ok(parent.join(format!(".zdirstat-checkpoints-{}", hex::encode(digest))))
}

impl Index {
    /// Open or resume an initial scan. A changed or unavailable root identity
    /// starts a new traversal instead of trusting a previous volume's queue.
    pub fn initial_scan(
        &self,
        root: &Path,
        object: Option<ObjectId>,
    ) -> Result<InitialScan, Error> {
        if self.pinned.is_some() {
            return Err(Error::Invalid(
                "cannot create scan checkpoints through a read-only index",
            ));
        }
        let root = storage::normalized(root)?;
        let key = NativePath::new(&root);
        // Hold a per-root lease until this handle is dropped. A second scanner
        // cannot replace the root identity while the first is still committing.
        // The persistent lock file is never removed, so contenders lock the
        // same file rather than racing a recreated inode.
        let directory = lease_directory(&self.database)?;
        std::fs::create_dir_all(&directory)?;
        let mut digest = Sha256::new();
        digest.update(&key.0);
        let lease_path = directory.join(format!("{}.lock", hex::encode(digest.finalize())));
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lease_path)?;
        match lease.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another scan owns this root checkpoint",
                )
                .into());
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let identity = bincode::serialize(&object)?;
        let mut connection = storage::connect(&self.database, true, false)?;
        connection.execute_batch(SCHEMA)?;
        // Reserve the writer before reading the checkpoint. A deferred
        // read-to-write upgrade can fail immediately with BUSY_SNAPSHOT when
        // another root commits between the lookup and the update.
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let previous: Option<Vec<u8>> = tx
            .query_row(
                "SELECT object FROM initial_scan_roots WHERE root=?1",
                [&key.0],
                |row| row.get(0),
            )
            .optional()?;
        #[cfg(test)]
        AFTER_CHECKPOINT_LOOKUP.with(|hook| {
            if let Some(hook) = hook.borrow_mut().take() {
                hook();
            }
        });
        if previous
            .as_ref()
            .is_some_and(|prior| *prior != identity || object.is_none())
        {
            tx.execute("DELETE FROM initial_scan_passes WHERE root=?1", [&key.0])?;
            tx.execute("DELETE FROM initial_scan_seen WHERE root=?1", [&key.0])?;
            tx.execute(
                "DELETE FROM initial_scan_directories WHERE root=?1",
                [&key.0],
            )?;
            tx.execute("DELETE FROM initial_scan_roots WHERE root=?1", [&key.0])?;
        }
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO initial_scan_roots(root,object,complete) VALUES(?1,?2,0)",
            params![&key.0, identity],
        )?;
        if inserted != 0 {
            let started = bincode::serialize(&storage::Stamp::from(SystemTime::now()))?;
            tx.execute(
                "INSERT INTO initial_scan_passes(root,started) VALUES(?1,?2)",
                params![&key.0, started],
            )?;
            tx.execute(
                "INSERT INTO initial_scan_directories(root,path,finished) VALUES(?1,?1,0)",
                [&key.0],
            )?;
        } else {
            // Work completed before a restart can have changed while no watcher
            // was active. Finish the saved queue first, then revisit it.
            tx.execute("UPDATE initial_scan_roots SET verify_after_pending=1 WHERE root=?1 AND (complete=0 OR reconcile_active=1)", [&key.0])?;
            tx.execute(
                "UPDATE initial_scan_directories SET deferred=0 WHERE root=?1 AND finished=0",
                [&key.0],
            )?;
        }
        tx.commit()?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(InitialScan {
            connection: Mutex::new(connection),
            root,
            _lease: lease,
        })
    }
}

impl InitialScan {
    /// Retire a committed group together; a crash before this transaction
    /// leaves the group pending for a safe retry.
    pub fn finish_directories(&self, directories: &[PathBuf]) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        for directory in directories {
            let directory = storage::normalized(directory)?;
            if !directory.starts_with(&self.root) {
                return Err(Error::Invalid("initial scan directory is outside the root"));
            }
            let directory = NativePath::new(&directory);
            let updated = tx.execute("UPDATE initial_scan_directories SET finished=1,deferred=0 WHERE root=?1 AND path=?2 AND finished=0", params![&root.0, &directory.0])?;
            if updated != 1 {
                return Err(Error::Invalid("initial scan directory is not pending"));
            }
            tx.execute(
                "DELETE FROM initial_scan_seen WHERE root=?1 AND parent=?2",
                params![&root.0, &directory.0],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
    fn connection(&self) -> Result<MutexGuard<'_, Connection>, Error> {
        self.connection
            .lock()
            .map_err(|_| Error::Invalid("initial scan connection lock poisoned"))
    }

    /// Whether a full, successful traversal has been recorded for this root.
    pub fn is_complete(&self) -> Result<bool, Error> {
        let key = NativePath::new(&self.root);
        let complete: i64 = self.connection()?.query_row(
            "SELECT complete FROM initial_scan_roots WHERE root=?1",
            [&key.0],
            |row| row.get(0),
        )?;
        Ok(complete == 1)
    }

    /// Start or resume an unthrottled reconciliation after the first complete scan.
    pub fn begin_reconciliation(&self) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active: Option<i64> = tx
            .query_row(
                "SELECT reconcile_active FROM initial_scan_roots WHERE root=?1 AND complete=1",
                [&root.0],
                |row| row.get(0),
            )
            .optional()?;
        match active {
            Some(0) => {
                let started = bincode::serialize(&storage::Stamp::from(SystemTime::now()))?;
                tx.execute("INSERT INTO initial_scan_passes(root,started) VALUES(?1,?2) ON CONFLICT(root) DO UPDATE SET started=excluded.started", params![&root.0, started])?;
                tx.execute(
                    "UPDATE initial_scan_directories SET finished=0,deferred=0 WHERE root=?1",
                    [&root.0],
                )?;
                tx.execute(
                    "UPDATE initial_scan_roots SET reconcile_active=1 WHERE root=?1",
                    [&root.0],
                )?;
            }
            Some(_) => {
                tx.execute(
                    "UPDATE initial_scan_directories SET deferred=0 WHERE root=?1 AND finished=0",
                    [&root.0],
                )?;
            }
            None => return Err(Error::Invalid("initial scan is not complete")),
        }
        tx.commit()?;
        Ok(())
    }

    /// Return a pending directory without marking it complete. An interrupted
    /// directory remains pending and will be rechecked after restart.
    pub fn next_directory(&self) -> Result<Option<PathBuf>, Error> {
        let root = NativePath::new(&self.root);
        let value: Option<Vec<u8>> = self.connection()?.query_row(
            "SELECT path FROM initial_scan_directories WHERE root=?1 AND finished=0 AND deferred=0 ORDER BY path LIMIT 1",
            [&root.0], |row| row.get(0),
        ).optional()?;
        value.map(|bytes| NativePath(bytes).decode()).transpose()
    }

    /// Find pending work other than the bounded group awaiting a commit.
    pub fn next_directory_excluding(&self, excluded: &[PathBuf]) -> Result<Option<PathBuf>, Error> {
        let root = NativePath::new(&self.root);
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached("SELECT path FROM initial_scan_directories WHERE root=?1 AND finished=0 AND deferred=0 ORDER BY path LIMIT ?2")?;
        let rows = statement.query_map(params![&root.0, excluded.len() as i64 + 1], |row| {
            row.get::<_, Vec<u8>>(0)
        })?;
        for row in rows {
            let path = NativePath(row?).decode()?;
            if !excluded.contains(&path) {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// Defer an unreadable directory until the next retry so it cannot starve
    /// other branches of a large initial traversal.
    pub fn defer_directory(&self, directory: &Path) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let directory = NativePath::new(&storage::normalized(directory)?);
        let changed = self.connection()?.execute(
            "UPDATE initial_scan_directories SET deferred=1 WHERE root=?1 AND path=?2 AND finished=0",
            params![&root.0, &directory.0],
        )?;
        if changed != 1 {
            return Err(Error::Invalid("initial scan directory is not pending"));
        }
        Ok(())
    }

    /// Retry a transiently changed directory after other pending work has run.
    pub fn retry_deferred_directory(&self, directory: &Path) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let directory = NativePath::new(&storage::normalized(directory)?);
        let changed = self.connection()?.execute(
            "UPDATE initial_scan_directories SET deferred=0 WHERE root=?1 AND path=?2 AND finished=0 AND deferred=1",
            params![&root.0, &directory.0],
        )?;
        if changed != 1 {
            return Err(Error::Invalid("initial scan directory is not deferred"));
        }
        Ok(())
    }

    pub fn has_pending(&self) -> Result<bool, Error> {
        let root = NativePath::new(&self.root);
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM initial_scan_directories WHERE root=?1 AND finished=0)",
            [&root.0],
            |row| row.get(0),
        )?)
    }

    /// A previously empty indexed directory cannot have missing children.
    pub fn has_indexed_children(&self, parent: super::EntryId) -> Result<bool, Error> {
        let root = NativePath::new(&self.root);
        Ok(self.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE root_id=(SELECT id FROM roots WHERE path=?1) AND parent=?2)",
            params![&root.0, parent.0 as i64],
            |row| row.get(0),
        )?)
    }

    /// Retire a successfully committed directory and enqueue its discovered
    /// children atomically. Failed or interrupted directories must not call this.
    pub fn finish_directory(&self, directory: &Path, children: &[PathBuf]) -> Result<(), Error> {
        let directory = storage::normalized(directory)?;
        if !directory.starts_with(&self.root)
            || children
                .iter()
                .any(|path| path.parent() != Some(directory.as_path()))
        {
            return Err(Error::Invalid(
                "initial scan directory is outside the root or has invalid children",
            ));
        }
        let root = NativePath::new(&self.root);
        let directory = NativePath::new(&directory);
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        let updated = tx.execute("UPDATE initial_scan_directories SET finished=1,deferred=0 WHERE root=?1 AND path=?2 AND finished=0", params![&root.0, &directory.0])?;
        if updated != 1 {
            return Err(Error::Invalid("initial scan directory is not pending"));
        }
        for child in children {
            let child = NativePath::new(child);
            tx.execute("INSERT OR IGNORE INTO initial_scan_directories(root,path,finished) VALUES(?1,?2,0)", params![&root.0, &child.0])?;
        }
        tx.execute(
            "DELETE FROM initial_scan_seen WHERE root=?1 AND parent=?2",
            params![&root.0, &directory.0],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn begin_directory(&self, directory: &Path) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let parent = NativePath::new(&storage::normalized(directory)?);
        self.connection()?.execute(
            "DELETE FROM initial_scan_seen WHERE root=?1 AND parent=?2",
            params![&root.0, &parent.0],
        )?;
        Ok(())
    }

    pub fn record_seen(&self, directory: &Path, paths: &[PathBuf]) -> Result<(), Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let root = NativePath::new(&self.root);
        let parent = NativePath::new(&storage::normalized(directory)?);
        let mut connection = self.connection()?;
        let tx = connection.transaction()?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO initial_scan_seen(root,parent,path) VALUES(?1,?2,?3)",
            )?;
            for path in paths {
                if path.parent() != Some(directory) {
                    return Err(Error::Invalid("initial scan child has invalid parent"));
                }
                let path = NativePath::new(path);
                insert.execute(params![&root.0, &parent.0, &path.0])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Page indexed children not present in the current successful listing.
    pub fn missing_children(
        &self,
        directory: &Path,
        parent: super::EntryId,
        after: u64,
        limit: u32,
    ) -> Result<Vec<(u64, PathBuf)>, Error> {
        let root = NativePath::new(&self.root);
        let norm_dir = storage::normalized(directory)?;
        let dir_native = NativePath::new(&norm_dir);
        let connection = self.connection()?;
        let mut statement = connection.prepare_cached("SELECT e.id,e.name FROM entries e WHERE e.root_id=(SELECT id FROM roots WHERE path=?1) AND e.parent=?2 AND e.id>?3 ORDER BY e.id")?;
        let rows = statement.query_map(params![&root.0, parent.0 as i64, after as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        let mut seen_stmt = connection.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM initial_scan_seen WHERE root=?1 AND parent=?2 AND path=?3)",
        )?;
        let mut result = Vec::new();
        for row in rows {
            let (id, name) = row?;
            let full = storage::join_native(&dir_native, &NativePath(name));
            let seen: bool =
                seen_stmt.query_row(params![&root.0, &dir_native.0, &full.0], |r| r.get(0))?;
            if !seen {
                result.push((id as u64, full.decode()?));
                if result.len() >= limit as usize {
                    break;
                }
            }
        }
        Ok(result)
    }

    /// Enqueue already-committed child directories while the parent remains
    /// pending, bounding memory for directories with very many children.
    pub fn enqueue_children(&self, directory: &Path, children: &[PathBuf]) -> Result<(), Error> {
        if children.is_empty() {
            return Ok(());
        }
        let directory = storage::normalized(directory)?;
        if !directory.starts_with(&self.root)
            || children
                .iter()
                .any(|path| path.parent() != Some(directory.as_path()))
        {
            return Err(Error::Invalid(
                "initial scan directory is outside the root or has invalid children",
            ));
        }
        let root = NativePath::new(&self.root);
        let directory = NativePath::new(&directory);
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let pending: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM initial_scan_directories WHERE root=?1 AND path=?2 AND finished=0)", params![&root.0, &directory.0], |row| row.get(0))?;
        if !pending {
            return Err(Error::Invalid("initial scan directory is not pending"));
        }
        {
            let mut insert = tx.prepare_cached("INSERT OR IGNORE INTO initial_scan_directories(root,path,finished) VALUES(?1,?2,0)")?;
            for child in children {
                let child = NativePath::new(child);
                insert.execute(params![&root.0, &child.0])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// After resuming an interrupted traversal, schedule one catch-up pass
    /// over the already visited directories before declaring completion.
    pub fn begin_catch_up(&self) -> Result<bool, Error> {
        let root = NativePath::new(&self.root);
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let needs_pass: bool = tx.query_row(
            "SELECT verify_after_pending=1 AND NOT EXISTS (SELECT 1 FROM initial_scan_directories WHERE root=?1 AND finished=0) FROM initial_scan_roots WHERE root=?1",
            [&root.0], |row| row.get(0),
        )?;
        if needs_pass {
            let started = bincode::serialize(&storage::Stamp::from(SystemTime::now()))?;
            tx.execute("INSERT INTO initial_scan_passes(root,started) VALUES(?1,?2) ON CONFLICT(root) DO UPDATE SET started=excluded.started", params![&root.0, started])?;
            tx.execute(
                "UPDATE initial_scan_directories SET finished=0,deferred=0 WHERE root=?1",
                [&root.0],
            )?;
            tx.execute(
                "UPDATE initial_scan_roots SET verify_after_pending=0 WHERE root=?1",
                [&root.0],
            )?;
        }
        tx.commit()?;
        Ok(needs_pass)
    }

    /// Mark the first traversal complete only after its pending queue is empty.
    pub fn finish_root(&self) -> Result<(), Error> {
        let root = NativePath::new(&self.root);
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE initial_scan_roots SET complete=1,reconcile_active=0 WHERE root=?1 AND verify_after_pending=0 AND NOT EXISTS (SELECT 1 FROM initial_scan_directories WHERE root=?1 AND finished=0)",
            [&root.0],
        )?;
        if changed != 1 {
            return Err(Error::Invalid("initial scan still has pending directories"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_lookup_reserves_writer_against_a_competing_root() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = Index::open(&database).unwrap();
        let connection = Connection::open(&database).unwrap();
        connection.execute_batch("CREATE TABLE checkpoint_race_probe(value INTEGER); INSERT INTO checkpoint_race_probe VALUES(0);").unwrap();
        drop(connection);
        let observed = Arc::new(AtomicBool::new(false));
        let ran = observed.clone();
        let competing_database = database.clone();
        AFTER_CHECKPOINT_LOOKUP.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let connection = Connection::open(competing_database).unwrap();
                connection.busy_timeout(Duration::ZERO).unwrap();
                let error = connection.execute("UPDATE checkpoint_race_probe SET value=1", []).unwrap_err();
                assert!(matches!(error, rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::DatabaseBusy));
                ran.store(true, Ordering::Release);
            }));
        });
        let first_object = crate::scan::observe_file(&first).unwrap().0.object;
        let first_scan = index.initial_scan(&first, first_object).unwrap();
        assert!(
            observed.load(Ordering::Acquire),
            "checkpoint hook was not reached"
        );
        let connection = Connection::open(&database).unwrap();
        assert_eq!(
            connection
                .query_row("SELECT value FROM checkpoint_race_probe", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        connection
            .execute("UPDATE checkpoint_race_probe SET value=2", [])
            .unwrap();
        let second_object = crate::scan::observe_file(&second).unwrap().0.object;
        let second_scan = index.initial_scan(&second, second_object).unwrap();
        assert!(!first_scan.is_complete().unwrap());
        assert!(!second_scan.is_complete().unwrap());
    }

    #[test]
    fn finalization_commits_report_and_checkpoint_together() {
        use crate::index::Update;
        use std::ops::ControlFlow;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let object = crate::scan::observe_file(&root).unwrap().0.object.unwrap();
        let checkpoint = index.initial_scan(&root, Some(object)).unwrap();
        checkpoint
            .connection()
            .unwrap()
            .execute(
                "UPDATE roots SET scan=NULL WHERE path=?1",
                [&NativePath::new(&root).0],
            )
            .unwrap();
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_none()
        );
        let before = index.read().unwrap().root_revision(&root).unwrap();
        let finish = || Update::finish_initial(root.clone(), before, object, SystemTime::now());
        assert!(index.commit_revision(&[finish()]).is_err());
        assert!(!checkpoint.is_complete().unwrap());
        assert_eq!(index.read().unwrap().root_revision(&root).unwrap(), before);
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_none()
        );
        checkpoint.finish_directory(&root, &[]).unwrap();
        let wrong_object = ObjectId {
            volume: object.volume,
            file: object.file ^ 1,
        };
        let wrong = Update::finish_initial(root.clone(), before, wrong_object, SystemTime::now());
        assert!(index.commit_revision(&[wrong]).is_err());
        assert!(!checkpoint.is_complete().unwrap());
        assert_eq!(index.read().unwrap().root_revision(&root).unwrap(), before);
        checkpoint
            .connection()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_initial_report BEFORE UPDATE OF scan ON roots BEGIN SELECT RAISE(ABORT, 'injected report failure'); END;",
            )
            .unwrap();
        assert!(index.commit_revision(&[finish()]).is_err());
        assert!(!checkpoint.is_complete().unwrap());
        assert_eq!(index.read().unwrap().root_revision(&root).unwrap(), before);
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_none()
        );
        checkpoint
            .connection()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_initial_report")
            .unwrap();
        index.commit_revision(&[finish()]).unwrap();
        assert!(checkpoint.is_complete().unwrap());
        let read = index.read().unwrap();
        assert!(read.completed_scan(&root).unwrap().is_some());
        assert!(read.root_revision(&root).unwrap() > before);
    }

    fn object(file: u128) -> Option<ObjectId> {
        Some(ObjectId { volume: 7, file })
    }

    fn pass_started(scan: &InitialScan) -> Option<storage::Stamp> {
        let root = NativePath::new(&scan.root);
        let bytes: Option<Vec<u8>> = scan
            .connection()
            .unwrap()
            .query_row(
                "SELECT started FROM initial_scan_passes WHERE root=?1",
                [&root.0],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        bytes.map(|bytes| bincode::deserialize(&bytes).unwrap())
    }

    #[test]
    fn resumed_or_legacy_pass_gets_a_new_start_only_when_catch_up_begins() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        assert!(pass_started(&scan).is_some());
        // Simulate an older checkpoint that predates pass timestamps.
        scan.connection()
            .unwrap()
            .execute("DELETE FROM initial_scan_passes", [])
            .unwrap();
        drop(scan);
        let resumed = index.initial_scan(&root, object(1)).unwrap();
        assert!(pass_started(&resumed).is_none());
        resumed.finish_directory(&root, &[]).unwrap();
        assert!(resumed.begin_catch_up().unwrap());
        assert!(pass_started(&resumed).is_some());
        let marker = storage::Stamp(i128::MIN);
        resumed
            .connection()
            .unwrap()
            .execute(
                "UPDATE initial_scan_passes SET started=?1",
                [bincode::serialize(&marker).unwrap()],
            )
            .unwrap();
        drop(resumed);
        let interrupted_catch_up = index.initial_scan(&root, object(1)).unwrap();
        assert_eq!(pass_started(&interrupted_catch_up), Some(marker));
        interrupted_catch_up.finish_directory(&root, &[]).unwrap();
        assert!(interrupted_catch_up.begin_catch_up().unwrap());
        assert_ne!(pass_started(&interrupted_catch_up), Some(marker));
    }

    #[test]
    fn read_only_index_cannot_create_checkpoint_tables() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let database = temp.path().join("index.sqlite3");
        drop(Index::open(&database).unwrap());
        let pinned = Index::open_existing_pinned(&database).unwrap();
        assert!(pinned.initial_scan(&root, object(1)).is_err());
        let connection = Connection::open(&database).unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name LIKE 'initial_scan_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn retrying_a_deferred_directory_requires_a_pending_deferred_entry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        assert!(scan.retry_deferred_directory(&root).is_err());
        scan.defer_directory(&root).unwrap();
        assert_eq!(scan.next_directory().unwrap(), None);
        scan.retry_deferred_directory(&root).unwrap();
        assert_eq!(scan.next_directory().unwrap(), Some(root.clone()));
        assert!(scan.retry_deferred_directory(&root).is_err());
    }

    #[test]
    fn seen_batch_rolls_back_on_invalid_child_and_reuses_statement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        let first = root.join("first");
        let invalid = temp.path().join("outside");
        assert!(scan.record_seen(&root, &[first.clone(), invalid]).is_err());
        let count: i64 = scan
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM initial_scan_seen", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 0);
        scan.record_seen(&root, std::slice::from_ref(&first))
            .unwrap();
        scan.record_seen(&root, &[root.join("second")]).unwrap();
        let count: i64 = scan
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM initial_scan_seen", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn completed_deferred_directories_are_available_for_restart_catch_up() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        scan.defer_directory(&root).unwrap();
        scan.finish_directories(std::slice::from_ref(&root))
            .unwrap();
        drop(scan);
        let resumed = index.initial_scan(&root, object(1)).unwrap();
        assert!(resumed.begin_catch_up().unwrap());
        assert_eq!(resumed.next_directory().unwrap(), Some(root));
    }

    #[test]
    fn committed_directory_queue_survives_reopen_and_requires_full_completion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let database = temp.path().join("index.sqlite3");
        let index = Index::open(&database).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        assert_eq!(scan.next_directory().unwrap(), Some(root.clone()));
        assert!(scan.finish_root().is_err());
        let child = root.join("child");
        scan.finish_directory(&root, std::slice::from_ref(&child))
            .unwrap();
        drop(scan);
        drop(index);

        let index = Index::open(&database).unwrap();
        let resumed = index.initial_scan(&root, object(1)).unwrap();
        assert!(!resumed.is_complete().unwrap());
        assert_eq!(resumed.next_directory().unwrap(), Some(child.clone()));
        assert!(resumed.finish_root().is_err());
        resumed.finish_directory(&child, &[]).unwrap();
        assert!(resumed.begin_catch_up().unwrap());
        assert_eq!(resumed.next_directory().unwrap(), Some(root.clone()));
        resumed.finish_directory(&root, &[]).unwrap();
        assert_eq!(resumed.next_directory().unwrap(), Some(child.clone()));
        resumed.finish_directory(&child, &[]).unwrap();
        assert!(!resumed.begin_catch_up().unwrap());
        resumed.finish_root().unwrap();
        drop(resumed);
        let reopened = index.initial_scan(&root, object(1)).unwrap();
        assert!(reopened.is_complete().unwrap());
        assert!(reopened.next_directory().unwrap().is_none());
    }

    #[test]
    fn replacing_root_identity_discards_old_completion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let scan = index.initial_scan(&root, object(1)).unwrap();
        let marker = storage::Stamp(i128::MIN);
        scan.connection()
            .unwrap()
            .execute(
                "UPDATE initial_scan_passes SET started=?1",
                [bincode::serialize(&marker).unwrap()],
            )
            .unwrap();
        scan.finish_directory(&root, &[]).unwrap();
        scan.finish_root().unwrap();
        assert!(index.initial_scan(&root, object(2)).is_err());
        drop(scan);
        let replaced = index.initial_scan(&root, object(2)).unwrap();
        assert_ne!(pass_started(&replaced), Some(marker));
        assert!(!replaced.is_complete().unwrap());
        assert_eq!(replaced.next_directory().unwrap(), Some(root));
    }

    #[test]
    fn checkpoint_leases_are_independent_per_root() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let first_scan = index.initial_scan(&first, object(1)).unwrap();
        let second_scan = index.initial_scan(&second, object(2)).unwrap();
        assert!(index.initial_scan(&first, object(1)).is_err());
        drop(first_scan);
        assert!(index.initial_scan(&first, object(1)).is_ok());
        assert!(index.initial_scan(&second, object(2)).is_err());
        drop(second_scan);
    }

    #[test]
    fn external_finalization_accepts_partial_coverage_and_records_issues() {
        use crate::index::{Change, Update};
        use crate::snapshot::{Coverage, ScanIssue};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite3")).unwrap();
        let (root_obs, _) = crate::scan::observe_file(&root).unwrap();
        let root_object = root_obs.object.unwrap();
        let checkpoint = index.initial_scan(&root, Some(root_object)).unwrap();
        let started_at = SystemTime::now();

        // Root is still unobserved in index -> external finalization fails.
        let before = index.read().unwrap().root_revision(&root).unwrap();
        assert!(
            index
                .commit_revision(&[Update::finish_initial_external(
                    root.clone(),
                    before,
                    root_object,
                    started_at,
                    started_at,
                    Vec::new(),
                )])
                .is_err()
        );
        assert!(!checkpoint.is_complete().unwrap());

        // Commit root with Partial coverage (as MFT does for directories).
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                before,
                vec![Change::Put {
                    observation: root_obs,
                    coverage: Coverage::Partial,
                }],
            )])
            .unwrap();
        let rev = index.read().unwrap().root_revision(&root).unwrap();
        let issue = ScanIssue {
            path: root.clone(),
            kind: io::ErrorKind::Unsupported,
            message: crate::scan::UNFENCED_NTFS_ISSUE.into(),
        };
        let finished_at = SystemTime::now().max(started_at);
        index
            .commit_revision(&[Update::finish_initial_external(
                root.clone(),
                rev,
                root_object,
                started_at,
                finished_at,
                vec![issue.clone()],
            )])
            .unwrap();
        assert!(checkpoint.is_complete().unwrap());
        assert!(!checkpoint.has_pending().unwrap());
        let read = index.read().unwrap();
        let report = read.completed_scan(&root).unwrap().unwrap();
        assert_eq!(report.issues, vec![issue]);
        assert!(read.root_revision(&root).unwrap() > rev);
    }
}
