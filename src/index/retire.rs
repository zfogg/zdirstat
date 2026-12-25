//! Atomic retirement of a per-file root when its owner switches backends.
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use super::{
    Error, Revision,
    storage::{NativePath, connect, normalized, watermark},
};

pub(super) fn root(
    database: &Path,
    root: &Path,
    expected: Revision,
    cancelled: Arc<AtomicBool>,
    guard: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> Result<Revision, Error> {
    check_guard(&cancelled, guard.as_deref());
    check_cancelled(&cancelled)?;
    let root = NativePath::new(&normalized(root)?);
    let mut connection = connect(database, true, false)?;
    let interrupt = Arc::clone(&cancelled);
    let progress_guard = guard.clone();
    connection.progress_handler(
        10_000,
        Some(move || {
            check_guard(&interrupt, progress_guard.as_deref());
            interrupt.load(Ordering::Acquire)
        }),
    )?;
    let result = retire_transaction(
        &mut connection,
        database,
        &root,
        expected,
        &cancelled,
        guard.as_deref(),
    );
    if result.is_err() && cancelled.load(Ordering::Acquire) {
        return Err(interrupted());
    }
    result
}

fn check_guard(cancelled: &AtomicBool, guard: Option<&(dyn Fn() -> bool + Send + Sync)>) {
    if guard.is_some_and(|guard| guard()) {
        cancelled.store(true, Ordering::Release);
    }
}

fn interrupted() -> Error {
    Error::Scan(std::io::Error::new(
        std::io::ErrorKind::Interrupted,
        "root retirement cancelled",
    ))
}

pub(super) fn check_cancelled(cancelled: &AtomicBool) -> Result<(), Error> {
    if cancelled.load(Ordering::Acquire) {
        Err(interrupted())
    } else {
        Ok(())
    }
}

fn retire_transaction(
    connection: &mut rusqlite::Connection,
    database: &Path,
    root: &NativePath,
    expected: Revision,
    cancelled: &AtomicBool,
    guard: Option<&(dyn Fn() -> bool + Send + Sync)>,
) -> Result<Revision, Error> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: Option<i64> = tx
        .query_row(
            "SELECT revision FROM roots WHERE path = ?1",
            [&root.0],
            |row| row.get(0),
        )
        .optional()?;
    let current = current.ok_or(Error::Invalid("indexed root is no longer present"))?;
    let current = u64::try_from(current)
        .map(Revision)
        .map_err(|_| Error::Invalid("invalid root revision"))?;
    if current != expected {
        return Err(Error::Conflict {
            expected,
            actual: current,
        });
    }
    let next = watermark(&tx)?
        .0
        .checked_add(1)
        .and_then(|value| i64::try_from(value).ok())
        .ok_or(Error::Invalid("index revision exhausted"))?;

    // Entries may reference parents within the same root; that foreign key is
    // deferred until commit. Subtree reports and journal chunks cascade.
    tx.execute(
        "DELETE FROM entries WHERE root_id = (SELECT id FROM roots WHERE path = ?1)",
        [&root.0],
    )?;
    tx.execute("DELETE FROM clocks WHERE root = ?1", [&root.0])?;
    tx.execute("DELETE FROM roots WHERE path = ?1", [&root.0])?;
    // Walk checkpoints can outlive an interrupted scan. They must not retain
    // per-path data when this root switches to the direct MFT backend.
    let has_checkpoints: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='initial_scan_roots')",
        [],
        |row| row.get(0),
    )?;
    if has_checkpoints {
        tx.execute("DELETE FROM initial_scan_seen WHERE root=?1", [&root.0])?;
        tx.execute(
            "DELETE FROM initial_scan_directories WHERE root=?1",
            [&root.0],
        )?;
        tx.execute("DELETE FROM initial_scan_roots WHERE root=?1", [&root.0])?;
    }
    // Preserve unrelated roots' history even when a commit mixed both roots.
    // Every rewritten revision remains in order; the new empty revision below
    // still forces existing clients to resnapshot after the transition.
    let staging = database
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut after = 0_i64;
    loop {
        check_cancelled(cancelled)?;
        let row: Option<(i64, i64, i64)> = tx.query_row(
            "SELECT revision, format, coalesce(payload_size, length(data)) FROM commits WHERE revision > ?1 ORDER BY revision LIMIT 1",
            [after], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((revision, format, size)) = row else {
            break;
        };
        if revision <= after || size < 0 {
            return Err(Error::Invalid("invalid retained journal metadata"));
        }
        after = revision;
        match format {
            3 => {
                let size = usize::try_from(size)
                    .map_err(|_| Error::Invalid("invalid retained journal size"))?;
                super::replay::remove_root(&tx, revision, size, root, staging, cancelled)?;
            }
            1 | 2 => {
                super::replay::remove_legacy_root(&tx, revision, format, root, staging, cancelled)?;
            }
            _ => return Err(Error::Invalid("unsupported retained journal format")),
        }
    }
    if tx.execute("UPDATE state SET revision = ?1", params![next])? != 1 {
        return Err(Error::Invalid("invalid index watermark"));
    }
    check_guard(cancelled, guard);
    check_cancelled(cancelled)?;
    tx.commit()?;
    Ok(Revision(next as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use std::ops::ControlFlow;

    fn fixture() -> (
        tempfile::TempDir,
        Index,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(first.join("retire-me"), b"a").unwrap();
        std::fs::write(second.join("keep-me"), b"bb").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let first_update = index.scan(&first, |_| ControlFlow::Continue(())).unwrap();
        let second_update = index.scan(&second, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[first_update, second_update]).unwrap();
        (temp, index, first, second)
    }

    #[test]
    fn cancellation_rolls_back_a_partially_started_retirement() {
        let (temp, index, first, second) = fixture();
        let read = index.read().unwrap();
        let revision = read.root_revision(&first).unwrap();
        let watermark = read.watermark();
        drop(read);
        let cancelled = Arc::new(AtomicBool::new(true));
        assert!(matches!(
            index.retire_root_cancellable(&first, revision, Arc::clone(&cancelled)),
            Err(Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted
        ));

        // Simulate cancellation after the write transaction has begun and
        // deleted rows; dropping the transaction must restore them.
        let mut connection = connect(&temp.path().join("index.sqlite"), true, false).unwrap();
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let native = NativePath::new(&normalized(&first).unwrap());
        tx.execute(
            "DELETE FROM entries WHERE root_id = (SELECT id FROM roots WHERE path = ?1)",
            [&native.0],
        )
        .unwrap();
        assert!(matches!(check_cancelled(&cancelled), Err(Error::Scan(_))));
        drop(tx);
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), watermark);
        assert!(
            read.by_path(&first, &first.join("retire-me"))
                .unwrap()
                .is_some()
        );
        assert!(
            read.by_path(&second, &second.join("keep-me"))
                .unwrap()
                .is_some()
        );
        assert_eq!(
            read.commits_after(Revision(0), 10).unwrap()[0].roots.len(),
            2
        );
    }

    #[test]
    fn source_guard_cancels_retirement_before_commit() {
        use std::sync::atomic::AtomicUsize;

        let (_temp, index, first, second) = fixture();
        let read = index.read().unwrap();
        let revision = read.root_revision(&first).unwrap();
        let watermark = read.watermark();
        drop(read);
        let checks = Arc::new(AtomicUsize::new(0));
        let guard_checks = checks.clone();
        let guard: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || guard_checks.fetch_add(1, Ordering::AcqRel) > 0);
        let cancelled = Arc::new(AtomicBool::new(false));
        assert!(
            index
                .retire_root_guarded(&first, revision, cancelled.clone(), Some(guard))
                .is_err()
        );
        assert!(checks.load(Ordering::Acquire) >= 2);
        assert!(cancelled.load(Ordering::Acquire));
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), watermark);
        assert!(
            read.by_path(&first, &first.join("retire-me"))
                .unwrap()
                .is_some()
        );
        assert!(
            read.by_path(&second, &second.join("keep-me"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn retirement_removes_only_selected_root_and_fences_old_journal() {
        let (_temp, index, first, second) = fixture();
        for root in [&first, &second] {
            let checkpoint = index.initial_scan(root, None).unwrap();
            checkpoint.record_seen(root, &[root.join("entry")]).unwrap();
        }
        let before = index.read().unwrap();
        let expected = before.root_revision(&first).unwrap();
        let old_watermark = before.watermark();
        let original = before
            .commits_after(Revision(0), 10)
            .unwrap()
            .remove(0)
            .roots
            .into_iter()
            .find(|item| item.root == second)
            .unwrap();
        let reset = index.retire_root(&first, expected).unwrap();
        assert_eq!(reset.0, old_watermark.0 + 1);
        // Readers that began before the transaction retain a consistent old view.
        assert!(
            before
                .by_path(&first, &first.join("retire-me"))
                .unwrap()
                .is_some()
        );
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), reset);
        assert!(
            read.by_path(&first, &first.join("retire-me"))
                .unwrap()
                .is_none()
        );
        assert!(
            read.by_path(&second, &second.join("keep-me"))
                .unwrap()
                .is_some()
        );
        assert!(read.commit_size(old_watermark).unwrap().is_some());
        assert!(read.commit_size(reset).unwrap().is_none());
        let journal = read.commits_after(Revision(0), 10).unwrap();
        assert_eq!(journal.len(), 1);
        assert_eq!(journal[0].roots.len(), 1);
        assert_eq!(journal[0].roots[0].root, second);
        assert_eq!(journal[0].roots[0], original);
        assert!(journal[0].roots[0].entries.iter().any(|entry| matches!(entry, crate::index::EntryDelta::Upsert(entry) if entry.entry.path == second.join("keep-me"))));
        let connection = connect(&index.database, false, false).unwrap();
        let key = NativePath::new(&first).0;
        for table in [
            "roots",
            "entries",
            "clocks",
            "subtree_scans",
            "initial_scan_roots",
            "initial_scan_directories",
            "initial_scan_seen",
        ] {
            let count: i64 = if table == "entries" {
                connection
                    .query_row(
                        "SELECT count(*) FROM entries WHERE root_id = (SELECT id FROM roots WHERE path = ?1)",
                        [&key],
                        |row| row.get(0),
                    )
                    .unwrap()
            } else {
                let column = if table == "roots" { "path" } else { "root" };
                connection
                    .query_row(
                        &format!("SELECT count(*) FROM {table} WHERE {column} = ?1"),
                        [&key],
                        |row| row.get(0),
                    )
                    .unwrap()
            };
            assert_eq!(count, 0, "{table}");
        }
        for table in [
            "initial_scan_roots",
            "initial_scan_directories",
            "initial_scan_seen",
        ] {
            let count: i64 = connection
                .query_row(
                    &format!("SELECT count(*) FROM {table} WHERE root = ?1"),
                    [&NativePath::new(&second).0],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(count > 0, "{table}");
        }
        let commits: i64 = connection
            .query_row("SELECT count(*) FROM commits", [], |row| row.get(0))
            .unwrap();
        let chunks: i64 = connection
            .query_row("SELECT count(*) FROM commit_chunks", [], |row| row.get(0))
            .unwrap();
        assert_eq!(commits, 1);
        assert!(chunks > 0);
    }

    #[test]
    fn conflict_and_storage_failure_leave_all_roots_and_journal_intact() {
        let (_temp, index, first, second) = fixture();
        let read = index.read().unwrap();
        let expected = read.root_revision(&first).unwrap();
        let watermark = read.watermark();
        drop(read);
        assert!(matches!(
            index.retire_root(&first, Revision(expected.0 + 1)),
            Err(Error::Conflict { .. })
        ));
        let connection = connect(&index.database, true, false).unwrap();
        connection.execute_batch("CREATE TRIGGER reject_retirement BEFORE DELETE ON roots BEGIN SELECT RAISE(ABORT, 'injected retirement failure'); END;").unwrap();
        drop(connection);
        assert!(index.retire_root(&first, expected).is_err());
        let read = index.read().unwrap();
        assert_eq!(read.watermark(), watermark);
        assert!(
            read.by_path(&first, &first.join("retire-me"))
                .unwrap()
                .is_some()
        );
        assert!(
            read.by_path(&second, &second.join("keep-me"))
                .unwrap()
                .is_some()
        );
        assert!(read.commit_size(watermark).unwrap().is_some());
    }

    #[test]
    fn retirement_preserves_other_roots_across_chunk_boundaries() {
        let (_temp, index, first, second) = fixture();
        let read = index.read().unwrap();
        let expected = read.root_revision(&first).unwrap();
        let revision = read.watermark();
        drop(read);
        let connection = connect(&index.database, true, false).unwrap();
        let size: i64 = connection
            .query_row(
                "SELECT payload_size FROM commits WHERE revision = ?1",
                [revision.0 as i64],
                |row| row.get(0),
            )
            .unwrap();
        let mut journal = super::super::replay::read(&connection, revision.0 as i64, size).unwrap();
        let retained = journal
            .iter_mut()
            .find(|item| item.root == NativePath::new(&second))
            .unwrap();
        let template = retained.upsert.last().unwrap().clone();
        for number in 0..1800_u64 {
            let mut record = template.clone();
            record.id = crate::snapshot::EntryId(10_000 + number);
            record.path =
                NativePath::new(&second.join(format!("large-{number:06}-{}", "x".repeat(80))));
            retained.upsert.push(record);
        }
        connection
            .execute(
                "DELETE FROM commits WHERE revision = ?1",
                [revision.0 as i64],
            )
            .unwrap();
        super::super::replay::write(&connection, revision.0 as i64, &journal).unwrap();
        let chunks: i64 = connection
            .query_row(
                "SELECT count(*) FROM commit_chunks WHERE revision = ?1",
                [revision.0 as i64],
                |row| row.get(0),
            )
            .unwrap();
        assert!(chunks > 1);
        drop(connection);
        let original = index
            .read()
            .unwrap()
            .commits_after(Revision(0), 10)
            .unwrap()
            .remove(0)
            .roots
            .into_iter()
            .find(|item| item.root == second)
            .unwrap();
        index.retire_root(&first, expected).unwrap();
        let rewritten = index
            .read()
            .unwrap()
            .commits_after(Revision(0), 10)
            .unwrap()
            .remove(0);
        assert_eq!(rewritten.roots, vec![original]);
    }

    #[test]
    fn retirement_preserves_other_roots_in_legacy_journals() {
        use crate::index::storage::{Record, Scan, Stamp};
        use crate::snapshot::EntryId;
        #[derive(serde::Serialize)]
        struct Legacy<'a> {
            root: &'a NativePath,
            upsert: &'a [Record],
            removed: &'a [EntryId],
            reference: Stamp,
            scan: &'a Option<Scan>,
        }
        for format in [1_i64, 2] {
            let (_temp, index, first, second) = fixture();
            let read = index.read().unwrap();
            let expected = read.root_revision(&first).unwrap();
            let revision = read.watermark();
            drop(read);
            let connection = connect(&index.database, true, false).unwrap();
            let size: i64 = connection
                .query_row(
                    "SELECT payload_size FROM commits WHERE revision = ?1",
                    [revision.0 as i64],
                    |row| row.get(0),
                )
                .unwrap();
            let journal = super::super::replay::read(&connection, revision.0 as i64, size).unwrap();
            let bytes = if format == 1 {
                bincode::serialize(
                    &journal
                        .iter()
                        .map(|item| Legacy {
                            root: &item.root,
                            upsert: &item.upsert,
                            removed: &item.removed,
                            reference: item.reference,
                            scan: &item.scan,
                        })
                        .collect::<Vec<_>>(),
                )
                .unwrap()
            } else {
                bincode::serialize(&journal).unwrap()
            };
            connection.execute("UPDATE commits SET data = ?1, format = ?2, payload_size = NULL WHERE revision = ?3", params![bytes, format, revision.0 as i64]).unwrap();
            connection
                .execute(
                    "DELETE FROM commit_chunks WHERE revision = ?1",
                    [revision.0 as i64],
                )
                .unwrap();
            drop(connection);
            let original = index
                .read()
                .unwrap()
                .commits_after(Revision(0), 10)
                .unwrap()
                .remove(0)
                .roots
                .into_iter()
                .find(|item| item.root == second)
                .unwrap();
            index.retire_root(&first, expected).unwrap();
            let rewritten = index
                .read()
                .unwrap()
                .commits_after(Revision(0), 10)
                .unwrap()
                .remove(0);
            assert_eq!(rewritten.roots, vec![original], "legacy format {format}");
        }
    }
}
