use super::{
    generated::*,
    queries::{self, ReadQuery, WriteQuery},
    storage::*,
    *,
};
use crate::operation_metrics::{Count, Level, Size, measured};
use crate::telemetry::{self, KeyValue};
use crate::{
    accounting::{incomplete, sum},
    snapshot::{ByteSizes, Bytes, EntryKind, ObjectId},
};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufReader, BufWriter, Write};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

fn check_cancelled(cancelled: Option<&AtomicBool>) -> Result<(), Error> {
    if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        Err(Error::Scan(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "index commit cancelled",
        )))
    } else {
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct ExternalFinish {
    pub(super) object: ObjectId,
    pub(super) started_at: std::time::SystemTime,
    pub(super) finished_at: std::time::SystemTime,
    pub(super) issues: Vec<crate::snapshot::ScanIssue>,
}

#[derive(Debug)]
pub(super) enum Changes {
    Incremental(Vec<Change>),
    Seed(Box<Seed>),
    Refresh(Box<Refresh>),
    FinishInitial {
        object: ObjectId,
        finished_at: std::time::SystemTime,
    },
    FinishInitialExternal(Box<ExternalFinish>),
}

/// A bounded-memory, parent-first copy of a committed requested subtree.
#[derive(Debug)]
pub(super) struct Seed {
    entries: tempfile::NamedTempFile,
    count: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SeedEntry {
    path: NativePath,
    metadata: Metadata,
}

impl Seed {
    pub(super) fn prepare(
        read: &Read,
        parent: &Path,
        source: &Path,
        staging_directory: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, Error> {
        let relative = match dunce::simplified(source).strip_prefix(dunce::simplified(parent)) {
            Ok(relative) if relative.components().next().is_some() => relative,
            _ => return Ok(None),
        };
        if read.completed_scan(parent)?.is_some() {
            return Ok(None);
        }
        let target = parent.join(relative);
        let Some(cached_root) = read.by_path(source, source)? else {
            return Ok(None);
        };
        if cached_root.entry.stale
            || cached_root.entry.coverage != Coverage::Complete
            || cached_root.entry.kind != EntryKind::Directory
            || cached_root.entry.object.is_none()
            || read
                .completed_scan(source)?
                .is_none_or(|scan| !scan.issues.is_empty())
        {
            return Ok(None);
        }
        if read
            .by_path(parent, &target)?
            .is_some_and(|entry| entry.direct_coverage == Coverage::Complete && !entry.entry.stale)
        {
            return Ok(None);
        }
        crate::scan::check_directory(&cached_root.entry)?;
        let mut ancestors = target
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .take_while(|path| path.starts_with(parent))
            .map(Path::to_path_buf)
            .collect::<Vec<_>>();
        ancestors.reverse();
        if ancestors.first().is_none_or(|path| path != parent) {
            return Ok(None);
        }
        let mut entries = tempfile::Builder::new()
            .prefix("zdirstat-seed-")
            .tempfile_in(staging_directory)?;
        let mut output = BufWriter::new(entries.as_file_mut());
        let mut count = 0;
        let mut checks = Vec::new();
        for path in ancestors {
            if cancelled() {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "index seed cancelled").into(),
                );
            }
            let (observation, issues) = crate::scan::observe_file(&path)?;
            if !issues.is_empty()
                || observation.kind != EntryKind::Directory
                || observation.object.is_none()
            {
                return Ok(None);
            }
            if let Some(existing) = read.by_path(parent, &path)? {
                if existing.entry.stale
                    || existing.entry.kind != EntryKind::Directory
                    || existing.entry.object != observation.object
                {
                    return Ok(None);
                }
            } else {
                let metadata = Metadata {
                    kind: observation.kind,
                    object: observation.object,
                    links: observation.links,
                    bytes: observation.bytes,
                    observed: Some(observation.observed_at.into()),
                    object_observed: Some(observation.observed_at.into()),
                    modified: observation.modified_at.map(Stamp::from),
                    created: observation.created_at.map(Stamp::from),
                    direct: Coverage::Unobserved,
                    stale: false,
                };
                bincode::serialize_into(
                    &mut output,
                    &SeedEntry {
                        path: NativePath::new(&path),
                        metadata,
                    },
                )?;
                count += 1;
            }
            checks.push((path, observation.object));
        }
        let mut valid = true;
        read.visit_query_entries::<Error>(source, Some(source), None, &mut |indexed| {
            if cancelled() {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "index seed cancelled").into(),
                );
            }
            let entry = indexed.entry;
            if entry.stale
                || indexed.direct_coverage != Coverage::Complete
                || entry.observed_at.is_none()
            {
                valid = false;
                return Ok(ControlFlow::Break(()));
            }
            let relative = dunce::simplified(&entry.path)
                .strip_prefix(dunce::simplified(source))
                .map_err(|_| Error::Invalid("cached seed path is outside its root"))?;
            let metadata = Metadata {
                kind: entry.kind,
                object: entry.object,
                links: indexed.links,
                bytes: entry.observed_bytes,
                observed: entry.observed_at.map(Stamp::from),
                object_observed: entry.observed_at.map(Stamp::from),
                modified: entry.modified_at.map(Stamp::from),
                created: entry.created_at.map(Stamp::from),
                direct: indexed.direct_coverage,
                stale: false,
            };
            bincode::serialize_into(
                &mut output,
                &SeedEntry {
                    path: NativePath::new(&target.join(relative)),
                    metadata,
                },
            )?;
            count += 1;
            Ok(ControlFlow::Continue(()))
        })?;
        if !valid {
            return Ok(None);
        }
        crate::scan::check_directory(&cached_root.entry)?;
        for (path, identity) in checks {
            let (current, issues) = crate::scan::observe_file(&path)?;
            if !issues.is_empty()
                || current.kind != EntryKind::Directory
                || current.object != identity
            {
                return Ok(None);
            }
        }
        output.flush()?;
        drop(output);
        Ok(Some(Self { entries, count }))
    }
}

#[derive(Debug)]
pub(super) struct Refresh {
    path: PathBuf,
    subtree: Option<EntryId>,
    parent: Option<EntryId>,
    scan: Scan,
    entries: tempfile::NamedTempFile,
    entry_count: usize,
    removed_count: usize,
    pub(super) missing_prior: bool,
    pub(super) allow_seed_rebase: bool,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct RefreshedEntry {
    parent: Option<NativePath>,
    path: NativePath,
    metadata: Metadata,
    previous: Option<Record>,
}

impl Refresh {
    #[allow(
        clippy::too_many_arguments,
        reason = "the scan target and cancellation guard are independent inputs"
    )]
    pub fn prepare_staged(
        staged: crate::scan::StagedScan,
        read: &Read,
        root: &Path,
        path: &Path,
        subtree: Option<EntryId>,
        parent: Option<EntryId>,
        staging_directory: &Path,
        cancelled: &impl Fn() -> bool,
    ) -> Result<Self, Error> {
        let check_cancelled = || {
            if cancelled() {
                Err(Error::Scan(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "index scan cancelled during reconciliation",
                )))
            } else {
                Ok(())
            }
        };
        check_cancelled()?;
        let crate::scan::StagedScan {
            stage,
            issues,
            failed_paths,
            root_error,
            times,
        } = staged;
        let root_key = NativePath::new(root);
        let scan_key = NativePath::new(path);
        // A fresh root has no prior observations to reconcile. Test once in
        // the pinned read transaction instead of looking up every new path.
        let mut has_prior = false;
        read.visit_query_entries::<Error>(root, None, None, &mut |_| {
            has_prior = true;
            Ok(std::ops::ControlFlow::Break(()))
        })?;
        let missing_root = stage.find(path)?.is_none();
        if missing_root && by_path(&read.connection, &root_key, &scan_key)?.is_none() {
            return Err(
                root_error.map_or_else(|| Error::Invalid("scan root is missing"), Error::Scan)
            );
        }
        let mut entries = tempfile::Builder::new()
            .prefix("zdirstat-refresh-")
            .tempfile_in(staging_directory)?;
        let mut output = BufWriter::new(entries.as_file_mut());
        let mut entry_count = 0;
        stage.visit_nodes_by_path::<Error>(|node| {
            check_cancelled()?;
            let entry = &node.entry;
            let key = NativePath::new(&entry.path);
            let previous = if has_prior {
                by_path(&read.connection, &root_key, &key)?
            } else {
                None
            };
            let parent_path = node
                .parent
                .map(|position| {
                    stage
                        .get(position)
                        .map(|parent| NativePath::new(&parent.entry.path))
                })
                .transpose()?;
            let preserve_stale = entry.kind == EntryKind::Directory
                && entry.coverage == Coverage::Unobserved
                && (node.retain_missing || failed_paths.contains(&entry.path))
                && previous.as_ref().is_some_and(|prior| {
                    prior.data.metadata.kind == EntryKind::Directory
                        && prior.data.metadata.stale
                        && prior.data.metadata.object == entry.object
                        && prior
                            .data
                            .metadata
                            .created
                            .zip(entry.created_at.map(Stamp::from))
                            .is_none_or(|(old, new)| old == new)
                });
            let metadata = Metadata {
                kind: entry.kind,
                object: entry.object,
                links: node.links,
                bytes: entry.observed_bytes,
                observed: entry.observed_at.map(Stamp::from),
                object_observed: entry.observed_at.map(Stamp::from),
                modified: entry.modified_at.map(Stamp::from),
                created: entry.created_at.map(Stamp::from),
                stale: preserve_stale,
                direct: entry.coverage,
            };
            bincode::serialize_into(
                &mut output,
                &RefreshedEntry {
                    parent: parent_path,
                    path: key,
                    metadata,
                    previous,
                },
            )?;
            entry_count += 1;
            Ok(())
        })?;

        let mut missing_prior = false;
        visit_prior_records(read, &root_key, path, &check_cancelled, |record| {
            let native_path = record.path.decode()?;
            if stage.find(&native_path)?.is_none() {
                missing_prior = true;
            }
            if stage.find(&native_path)?.is_none()
                && retain_staged_prior(
                    &stage,
                    read,
                    &root_key,
                    path,
                    &failed_paths,
                    missing_root,
                    &record,
                )?
            {
                let parent_path = if native_path == path {
                    None
                } else {
                    record
                        .parent
                        .map(|id| {
                            by_id(&read.connection, &root_key, id).and_then(|entry| {
                                entry
                                    .map(|entry| entry.path)
                                    .ok_or(Error::Invalid("retained entry parent is missing"))
                            })
                        })
                        .transpose()?
                };
                let mut metadata = record.data.metadata.clone();
                metadata.stale = true;
                metadata.direct = Coverage::Unobserved;
                bincode::serialize_into(
                    &mut output,
                    &RefreshedEntry {
                        parent: parent_path,
                        path: record.path.clone(),
                        metadata,
                        previous: Some(record),
                    },
                )?;
                entry_count += 1;
            }
            Ok(())
        })?;
        let mut removed_count = 0;
        visit_prior_records(read, &root_key, path, &check_cancelled, |record| {
            let native_path = record.path.decode()?;
            if stage.find(&native_path)?.is_none()
                && !retain_staged_prior(
                    &stage,
                    read,
                    &root_key,
                    path,
                    &failed_paths,
                    missing_root,
                    &record,
                )?
            {
                bincode::serialize_into(&mut output, &record)?;
                removed_count += 1;
            }
            Ok(())
        })?;
        output.flush()?;
        check_cancelled()?;
        drop(output);
        Ok(Self {
            path: path.to_path_buf(),
            subtree,
            parent,
            scan: Scan::new(times, &issues),
            entries,
            entry_count,
            removed_count,
            missing_prior,
            allow_seed_rebase: false,
        })
    }
}

fn visit_prior_records(
    read: &Read,
    root: &NativePath,
    scope: &Path,
    check_cancelled: &impl Fn() -> Result<(), Error>,
    mut visit: impl FnMut(Record) -> Result<(), Error>,
) -> Result<(), Error> {
    check_cancelled()?;
    let scope_key = NativePath::new(scope);
    let Some(scope_entry) = by_path(&read.connection, root, &scope_key)? else {
        return Ok(());
    };
    let Some(root_id) = super::storage::root_id_for(&read.connection, root)? else {
        return Ok(());
    };
    let mut stack = vec![(scope_entry.id.0 as i64, scope_entry.path.clone())];
    visit(scope_entry)?;
    let mut stmt = read.connection.prepare_cached(
        "SELECT id, name, parent, data FROM entries WHERE root_id = ?1 AND parent = ?2",
    )?;
    while let Some((dir_id, dir_path)) = stack.pop() {
        check_cancelled()?;
        let mut rows = stmt.query(rusqlite::params![root_id, dir_id])?;
        while let Some(row) = rows.next()? {
            check_cancelled()?;
            let id: i64 = row.get(0)?;
            let name: Vec<u8> = row.get(1)?;
            let parent: Option<i64> = row.get(2)?;
            let data: Vec<u8> = row.get(3)?;
            let full = super::storage::join_native(&dir_path, &NativePath(name));
            let rec = record(id, full.0, parent, &data)?;
            if rec.data.metadata.kind == EntryKind::Directory {
                stack.push((id, rec.path.clone()));
            }
            visit(rec)?;
        }
    }
    check_cancelled()
}

fn retain_staged_prior(
    stage: &super::staging::DiskTree,
    read: &Read,
    root: &NativePath,
    scope: &Path,
    failed_paths: &HashSet<PathBuf>,
    missing_root: bool,
    record: &Record,
) -> Result<bool, Error> {
    let mut current = record.clone();
    loop {
        let current_path = current.path.decode()?;
        if current_path == scope {
            return Ok(missing_root);
        }
        let Some(parent_id) = current.parent else {
            return Ok(false);
        };
        let Some(parent) = by_id(&read.connection, root, parent_id)? else {
            return Ok(false);
        };
        let parent_path = parent.path.decode()?;
        if current_path.parent() != Some(parent_path.as_path()) {
            return Err(Error::Invalid("invalid retained entry ancestry"));
        }
        if let Some((_, observed)) = stage.find(&parent_path)? {
            let compatible = parent
                .data
                .metadata
                .object
                .zip(observed.entry.object)
                .is_none_or(|(old, new)| old == new);
            return Ok(observed.entry.kind == EntryKind::Directory
                && compatible
                && (observed.retain_missing || failed_paths.contains(&current_path)));
        }
        if parent.data.metadata.kind != EntryKind::Directory {
            return Ok(false);
        }
        current = parent;
    }
}

static COMMITS: Count = Count::new("zdirstat.index.commits", "{commit}");
static BATCH_SIZE: Size = Size::new("zdirstat.index.batch.size", "{update}");
static REJECTED: Count = Count::new("zdirstat.index.rejected", "{update}");
static ROLLBACKS: Count = Count::new("zdirstat.index.rollbacks", "{transaction}");
static REVISION: Level = Level::new("zdirstat.index.revision", "{revision}");

type CommitResult = Result<(Option<Commit>, Vec<super::RejectedUpdate>), Error>;

struct Committed {
    revision: Revision,
    full: Option<Commit>,
}

type InternalCommitResult = Result<(Option<Committed>, Vec<super::RejectedUpdate>), Error>;

pub(super) fn commit_with_activity_limited<'a>(
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    isolate_rejections: bool,
    cancelled: Option<Arc<AtomicBool>>,
    activity: Option<Arc<AtomicU64>>,
    max_database_bytes: Option<u64>,
) -> CommitResult {
    let result = commit_inner(
        database,
        updates,
        isolate_rejections,
        true,
        cancelled.clone(),
        activity,
        max_database_bytes,
    );
    if result.is_err() {
        check_cancelled(cancelled.as_deref())?;
    }
    let (committed, rejected) = result?;
    let commit = committed
        .map(|value| {
            value
                .full
                .ok_or(Error::Invalid("full commit was not materialized"))
        })
        .transpose()?;
    Ok((commit, rejected))
}

pub(super) fn commit_revision_with_activity_limited<'a>(
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    isolate_rejections: bool,
    cancelled: Option<Arc<AtomicBool>>,
    activity: Option<Arc<AtomicU64>>,
    max_database_bytes: Option<u64>,
) -> Result<(Option<Revision>, Vec<super::RejectedUpdate>), Error> {
    let result = commit_inner(
        database,
        updates,
        isolate_rejections,
        false,
        cancelled.clone(),
        activity,
        max_database_bytes,
    );
    if result.is_err() {
        check_cancelled(cancelled.as_deref())?;
    }
    let (committed, rejected) = result?;
    Ok((committed.map(|value| value.revision), rejected))
}

pub(super) fn commit_revision_cancellable_limited<'a>(
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    cancelled: Arc<AtomicBool>,
    max_database_bytes: Option<u64>,
) -> Result<Option<Revision>, Error> {
    let result = commit_inner(
        database,
        updates,
        false,
        false,
        Some(Arc::clone(&cancelled)),
        None,
        max_database_bytes,
    );
    if result.is_err() && cancelled.load(Ordering::Acquire) {
        check_cancelled(Some(&cancelled))?;
    }
    Ok(result?.0.map(|value| value.revision))
}

fn commit_inner<'a>(
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    isolate_rejections: bool,
    materialize: bool,
    cancelled: Option<Arc<AtomicBool>>,
    activity: Option<Arc<AtomicU64>>,
    max_database_bytes: Option<u64>,
) -> InternalCommitResult {
    measured("sqlite.commit", || {
        queries::without_tracing(|| {
            check_cancelled(cancelled.as_deref())?;
            super::check_database_path_size_limit(database, max_database_bytes)?;
            let mut connection = connect(database, true, false)?;
            if let Some(flag) = &cancelled {
                // SQLite's ordinary busy timeout does not invoke its progress
                // handler. Check shutdown while waiting for a writer lock too.
                let busy_flag = Arc::clone(flag);
                let mut started = std::time::Instant::now();
                connection.busy_handler(Some(move |attempt| {
                    if attempt == 0 {
                        started = std::time::Instant::now();
                    }
                    if busy_flag.load(Ordering::Acquire)
                        || started.elapsed() >= std::time::Duration::from_secs(5)
                    {
                        return false;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    !busy_flag.load(Ordering::Acquire)
                }))?;
            }
            if cancelled.is_some() || activity.is_some() {
                let flag = cancelled.clone();
                connection.progress_handler(
                    1000,
                    Some(move || {
                        if let Some(activity) = &activity {
                            activity.fetch_add(1, Ordering::Relaxed);
                        }
                        flag.as_ref()
                            .is_some_and(|flag| flag.load(Ordering::Acquire))
                    }),
                )?;
            }
            queries::batch(
                &connection,
                "CommitTempStore",
                include_str!("../../sql/commit_temp_store.sql"),
            )?;
            let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if !telemetry::enabled() {
                let result = commit_transaction(
                    tx,
                    database,
                    updates,
                    isolate_rejections,
                    materialize,
                    cancelled.as_deref(),
                    max_database_bytes,
                );
                if result.is_ok() {
                    let _ = connection.execute_batch("PRAGMA incremental_vacuum(2048);");
                }
                return result;
            }
            let mut count = 0;
            let result = commit_transaction(
                tx,
                database,
                updates.into_iter().inspect(|_| count += 1),
                isolate_rejections,
                materialize,
                cancelled.as_deref(),
                max_database_bytes,
            );
            if result.is_ok() {
                let _ = connection.execute_batch("PRAGMA incremental_vacuum(2048);");
            }
            BATCH_SIZE.record(count, &[]);
            match &result {
                Ok((commit, rejected)) => {
                    for rejection in rejected {
                        record_rejection(&rejection.error);
                    }
                    if !rejected.is_empty() {
                        ROLLBACKS.add(
                            rejected.len() as u64,
                            &[KeyValue::new("rollback.scope", "savepoint")],
                        );
                    }
                    if let Some(commit) = commit {
                        COMMITS.add(1, &[]);
                        REVISION.record(commit.revision.0, &[]);
                    }
                }
                Err(error) => {
                    ROLLBACKS.add(1, &[KeyValue::new("rollback.scope", "transaction")]);
                    if error.is_rejected_update() {
                        record_rejection(error);
                    }
                }
            }
            result
        })
    })
}

fn record_rejection(error: &Error) {
    let reason = match error {
        Error::Conflict { .. } => "conflict",
        Error::Stale(_) => "stale",
        _ => "invalid",
    };
    REJECTED.add(1, &[KeyValue::new("index.reason", reason)]);
}

fn commit_transaction<'a>(
    tx: Transaction<'_>,
    database: &Path,
    updates: impl IntoIterator<Item = (u64, &'a Update)>,
    isolate_rejections: bool,
    materialize: bool,
    cancelled: Option<&AtomicBool>,
    max_database_bytes: Option<u64>,
) -> InternalCommitResult {
    check_cancelled(cancelled)?;
    queries::batch(
        &tx,
        "CreateCommitBefore",
        include_str!("../../sql/commit_before.sql"),
    )?;
    let mut writers = BTreeMap::new();
    let mut rejected = Vec::new();
    for (ticket, update) in updates {
        if isolate_rejections {
            queries::batch(
                &tx,
                "SavepointUpdate",
                include_str!("../../sql/savepoint_update.sql"),
            )?;
        }
        check_cancelled(cancelled)?;
        match prepare_update(&tx, update, &writers, cancelled) {
            Ok(writer) => {
                if isolate_rejections {
                    queries::batch(
                        &tx,
                        "ReleaseUpdate",
                        include_str!("../../sql/release_update.sql"),
                    )?;
                }
                match writers.entry(writer.root.clone()) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(writer);
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().absorb(writer)
                    }
                }
            }
            Err(error) if isolate_rejections && error.is_rejected_update() => {
                queries::batch(
                    &tx,
                    "RollbackUpdate",
                    include_str!("../../sql/rollback_update.sql"),
                )?;
                rejected.push(super::RejectedUpdate {
                    ticket,
                    root: update.root.clone(),
                    error,
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut journal = Vec::new();
    for (_, mut writer) in writers {
        check_cancelled(cancelled)?;
        writer.roll_up()?;
        if let Some(delta) = writer.finish()? {
            journal.push(delta);
        } else {
            DeleteUncommittedRoot::builder()
                .path(&writer.root.0)
                .build()
                .execute(&tx)?;
        }
    }
    if journal.is_empty() {
        check_cancelled(cancelled)?;
        tx.commit()?;
        return Ok((None, rejected));
    }
    let previous = watermark(&tx)?.0 as i64;
    let next = previous
        .checked_add(1)
        .ok_or(Error::Invalid("index revision exhausted"))?;
    let revision = Revision(next as u64);
    UpdateWatermark::builder()
        .revision(next)
        .previous(previous)
        .build()
        .execute(&tx)?;
    for root in &journal {
        UpdateRootRevision::builder()
            .revision(next)
            .reference(Some(&bincode::serialize(&root.reference)?))
            .path(&root.root.0)
            .build()
            .execute(&tx)?;
    }
    super::replay::write_staged(&tx, next, &journal)?;
    let _pruned = prune_commits(&tx, next)?;
    let full = if materialize {
        let journal = journal
            .into_iter()
            .map(|root| materialize_staged_root(&tx, root))
            .collect::<Result<Vec<_>, Error>>()?;
        Some(commit_record(revision, journal)?)
    } else {
        None
    };
    check_cancelled(cancelled)?;
    check_tx_database_size_limit(&tx, database, max_database_bytes)?;
    tx.commit()?;
    Ok((Some(Committed { revision, full }), rejected))
}

const MAX_RETAINED_COMMITS: i64 = 256;
const MAX_RETAINED_COMMIT_BYTES: i64 = 64 * 1024 * 1024;

fn prune_commits(tx: &Connection, latest: i64) -> Result<bool, Error> {
    prune_commits_with_limit(tx, latest, MAX_RETAINED_COMMITS, MAX_RETAINED_COMMIT_BYTES)
}

pub(super) fn prune_commits_with_limit(
    tx: &Connection,
    latest: i64,
    max_retained_commits: i64,
    max_retained_bytes: i64,
) -> Result<bool, Error> {
    let mut pruned = false;
    if latest > max_retained_commits {
        let cutoff = latest - max_retained_commits;
        if tx.execute("DELETE FROM commits WHERE revision <= ?1", [cutoff])? > 0 {
            pruned = true;
        }
    }
    let total_bytes: i64 = tx.query_row(
        "SELECT COALESCE(SUM(COALESCE(payload_size, length(data))), 0) FROM commits WHERE revision < ?1",
        [latest],
        |row| row.get(0),
    )?;
    if total_bytes > max_retained_bytes {
        let mut remaining = total_bytes;
        let mut cutoff = None;
        let mut stmt = tx.prepare(
            "SELECT revision, COALESCE(payload_size, length(data)) FROM commits WHERE revision < ?1 ORDER BY revision ASC",
        )?;
        let mut rows = stmt.query([latest])?;
        while remaining > max_retained_bytes {
            let Some(row) = rows.next()? else { break };
            let rev: i64 = row.get(0)?;
            let size: i64 = row.get(1)?;
            remaining -= size;
            cutoff = Some(rev);
        }
        drop(rows);
        drop(stmt);
        if let Some(rev) = cutoff
            && tx.execute("DELETE FROM commits WHERE revision <= ?1", [rev])? > 0
        {
            pruned = true;
        }
    }
    Ok(pruned)
}

fn check_tx_database_size_limit(
    tx: &Connection,
    database: &Path,
    max_bytes: Option<u64>,
) -> Result<(), Error> {
    let Some(limit_bytes) = max_bytes else {
        return Ok(());
    };
    let page_count: u64 = tx
        .pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0))?
        .max(0) as u64;
    let page_size: u64 = tx
        .pragma_query_value(None, "page_size", |row| row.get::<_, i64>(0))?
        .max(0) as u64;
    let sqlite_bytes = page_count.saturating_mul(page_size);
    let current_bytes = sqlite_bytes.max(super::database_on_disk_bytes(database));
    if current_bytes > limit_bytes {
        return Err(Error::DatabaseSizeLimitExceeded {
            current_bytes,
            limit_bytes,
        });
    }
    Ok(())
}

fn prepare_update<'a>(
    tx: &'a Connection,
    update: &Update,
    writers: &BTreeMap<NativePath, Writer<'a>>,
    cancelled: Option<&'a AtomicBool>,
) -> Result<Writer<'a>, Error> {
    let path = normalized(&update.root)?;
    let root = NativePath::new(&path);
    let actual = root_revision(tx, &root)?;
    if actual != update.expected {
        return Err(Error::Conflict {
            actual,
            expected: update.expected,
        });
    }
    EnsureRoot::builder().path(&root.0).build().execute(tx)?;
    let mut writer = Writer::new(tx, root, cancelled);
    if writers
        .get(&writer.root)
        .is_some_and(|prior| prior.initial_finished)
    {
        return Err(Error::Invalid(
            "initial scan finalization requires its own root revision",
        ));
    }
    match &update.changes {
        Changes::Incremental(changes) => {
            for change in changes {
                check_cancelled(cancelled)?;
                writer.apply(&path, change)?;
            }
            writer.incremental = !changes.is_empty();
        }
        Changes::Seed(seed) => {
            let mut input = BufReader::new(seed.entries.reopen()?);
            for _ in 0..seed.count {
                let entry: SeedEntry = bincode::deserialize_from(&mut input)?;
                let metadata = entry.metadata;
                let observation = Observation {
                    path: entry.path.decode()?,
                    kind: metadata.kind,
                    object: metadata.object,
                    links: metadata.links,
                    bytes: metadata.bytes,
                    observed_at: metadata
                        .observed
                        .ok_or(Error::Invalid("seed observation has no time"))?
                        .decode()?,
                    modified_at: metadata.modified.map(Stamp::decode).transpose()?,
                    created_at: metadata.created.map(Stamp::decode).transpose()?,
                };
                writer.apply(
                    &path,
                    &Change::Put {
                        observation,
                        coverage: metadata.direct,
                    },
                )?;
            }
            writer.incremental = seed.count != 0;
        }
        Changes::Refresh(refresh) => {
            if writers.get(&writer.root).is_some_and(|prior| {
                prior.incremental
                    || prior.refresh_paths.iter().any(|path| {
                        path.starts_with(&refresh.path) || refresh.path.starts_with(path)
                    })
            }) {
                return Err(Error::Invalid(
                    "overlapping refreshes and earlier incremental updates require a new root revision",
                ));
            }
            writer.refresh(refresh)?;
        }
        Changes::FinishInitial {
            object,
            finished_at,
        } => {
            if writers.contains_key(&writer.root) {
                return Err(Error::Invalid(
                    "initial scan finalization requires its own root revision",
                ));
            }
            writer.finish_initial(&path, *object, *finished_at)?;
            writer.initial_finished = true;
        }
        Changes::FinishInitialExternal(finish) => {
            if writers.contains_key(&writer.root) {
                return Err(Error::Invalid(
                    "initial scan finalization requires its own root revision",
                ));
            }
            writer.finish_initial_external(
                &path,
                finish.object,
                finish.started_at,
                finish.finished_at,
                &finish.issues,
            )?;
            writer.initial_finished = true;
        }
    }
    Ok(writer)
}

struct Writer<'a> {
    db: &'a Connection,
    cancelled: Option<&'a AtomicBool>,
    root: NativePath,
    scan: Option<Scan>,
    subtree_scans: Vec<StoredSubtreeScan>,
    refresh_paths: Vec<PathBuf>,
    incremental: bool,
    initial_finished: bool,
}

impl<'a> Writer<'a> {
    fn new(db: &'a Connection, root: NativePath, cancelled: Option<&'a AtomicBool>) -> Self {
        Self {
            db,
            cancelled,
            root,
            scan: None,
            subtree_scans: Vec::new(),
            refresh_paths: Vec::new(),
            incremental: false,
            initial_finished: false,
        }
    }

    fn absorb(&mut self, next: Self) {
        self.subtree_scans.extend(next.subtree_scans);
        self.refresh_paths.extend(next.refresh_paths);
        self.incremental |= next.incremental;
        self.initial_finished |= next.initial_finished;
        if next.scan.is_some() {
            self.scan = next.scan;
        }
    }

    fn check_path(root: &Path, path: &Path) -> Result<PathBuf, Error> {
        let path = normalized(path)?;
        if !path.starts_with(root) {
            return Err(Error::Invalid(
                "index update path is outside the selected root",
            ));
        }
        Ok(path)
    }

    fn get(&self, path: &Path) -> Result<Option<Record>, Error> {
        by_path(self.db, &self.root, &NativePath::new(path))
    }

    fn finish_initial(
        &mut self,
        root: &Path,
        object: ObjectId,
        finished_at: std::time::SystemTime,
    ) -> Result<(), Error> {
        let record = self
            .get(root)?
            .ok_or(Error::Invalid("initial scan root is unavailable"))?;
        if record.parent.is_some()
            || record.data.metadata.kind != EntryKind::Directory
            || record.data.metadata.object != Some(object)
            || record.data.metadata.stale
            || record.data.metadata.direct != Coverage::Complete
            || record.data.rollup.coverage != Coverage::Complete
        {
            return Err(Error::Invalid("initial scan root evidence is incomplete"));
        }
        let bytes: Vec<u8> = self
            .db
            .query_row(
                "SELECT started FROM initial_scan_passes WHERE root=?1",
                [&self.root.0],
                |row| row.get(0),
            )
            .map_err(|error| match error {
                rusqlite::Error::QueryReturnedNoRows => {
                    Error::Invalid("initial scan pass start is unavailable")
                }
                other => Error::Database(other),
            })?;
        let started: Stamp = bincode::deserialize(&bytes)?;
        let started_at = started.decode()?;
        if finished_at < started_at {
            return Err(Error::Invalid("initial scan clock moved backwards"));
        }
        let identity = bincode::serialize(&Some(object))?;
        let changed = self.db.execute(
            "UPDATE initial_scan_roots SET complete=1,reconcile_active=0 WHERE root=?1 AND object=?2 AND complete=0 AND verify_after_pending=0 AND reconcile_active=0 AND NOT EXISTS (SELECT 1 FROM initial_scan_directories WHERE root=?1 AND finished=0) AND NOT EXISTS (SELECT 1 FROM initial_scan_seen WHERE root=?1)",
            rusqlite::params![&self.root.0, identity],
        )?;
        if changed != 1 {
            return Err(Error::Invalid(
                "initial scan checkpoint is not ready to finalize",
            ));
        }
        let scan = Scan::new(
            crate::snapshot::SnapshotTimes {
                started_at,
                finished_at,
                reference_at: finished_at,
            },
            &[],
        );
        DeleteRootSubtreeScans::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?;
        UpdateRootScan::builder()
            .path(&self.root.0)
            .scan(Some(&encode_payload("scan report", &scan)?))
            .build()
            .execute(self.db)?;
        self.scan = Some(scan);
        Ok(())
    }

    fn finish_initial_external(
        &mut self,
        root: &Path,
        object: ObjectId,
        started_at: std::time::SystemTime,
        finished_at: std::time::SystemTime,
        issues: &[crate::snapshot::ScanIssue],
    ) -> Result<(), Error> {
        let record = self
            .get(root)?
            .ok_or(Error::Invalid("initial scan root is unavailable"))?;
        if record.parent.is_some()
            || record.data.metadata.kind != EntryKind::Directory
            || record.data.metadata.object != Some(object)
            || record.data.metadata.stale
            || record.data.metadata.direct == Coverage::Unobserved
            || record.data.rollup.coverage == Coverage::Unobserved
        {
            return Err(Error::Invalid("initial scan root evidence is incomplete"));
        }
        if finished_at < started_at {
            return Err(Error::Invalid("initial scan clock moved backwards"));
        }
        let identity = bincode::serialize(&Some(object))?;
        let changed = self.db.execute(
            "UPDATE initial_scan_roots SET complete=1,verify_after_pending=0,reconcile_active=0 WHERE root=?1 AND object=?2 AND complete=0",
            rusqlite::params![&self.root.0, identity],
        )?;
        if changed != 1 {
            return Err(Error::Invalid(
                "initial scan checkpoint is not ready to finalize",
            ));
        }
        self.db.execute(
            "DELETE FROM initial_scan_seen WHERE root=?1",
            [&self.root.0],
        )?;
        self.db.execute(
            "DELETE FROM initial_scan_directories WHERE root=?1",
            [&self.root.0],
        )?;
        let scan = Scan::new(
            crate::snapshot::SnapshotTimes {
                started_at,
                finished_at,
                reference_at: finished_at,
            },
            issues,
        );
        DeleteRootSubtreeScans::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?;
        UpdateRootScan::builder()
            .path(&self.root.0)
            .scan(Some(&encode_payload("scan report", &scan)?))
            .build()
            .execute(self.db)?;
        self.scan = Some(scan);
        Ok(())
    }

    fn parent(&self, path: &Path) -> Result<Option<EntryId>, Error> {
        if NativePath::new(path) == self.root {
            return Ok(None);
        }
        let parent = path
            .parent()
            .ok_or(Error::Invalid("missing index parent path"))?;
        self.get(parent)?
            .filter(|record| record.data.metadata.kind == EntryKind::Directory)
            .map(|record| Some(record.id))
            .ok_or(Error::Invalid(
                "index parent has not been observed as a directory",
            ))
    }

    fn clock(&self, path: &NativePath) -> Result<Option<Stamp>, Error> {
        let previous = ReadClock::builder()
            .root(&self.root.0)
            .path(&path.0)
            .build()
            .optional(self.db)?
            .map(|row| row.stamp);
        previous
            .map(|bytes| Ok(bincode::deserialize(&bytes)?))
            .transpose()
    }

    fn stamp(&self, path: &NativePath, at: Stamp) -> Result<(), Error> {
        if self.clock(path)?.is_some_and(|previous| previous > at) {
            return Err(Error::Stale(path.decode()?));
        }
        UpsertClock::builder()
            .root(&self.root.0)
            .path(&path.0)
            .stamp(&bincode::serialize(&at)?)
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn incarnation(&self, path: &NativePath) -> Result<Option<Stamp>, Error> {
        ReadIncarnation::builder()
            .root(&self.root.0)
            .path(&path.0)
            .build()
            .optional(self.db)?
            .and_then(|row| row.incarnation)
            .map(|bytes| Ok(bincode::deserialize(&bytes)?))
            .transpose()
    }

    fn record_incarnation(&self, path: &NativePath, at: Stamp) -> Result<(), Error> {
        // The caller already stamped the path in this transaction.
        UpdateIncarnation::builder()
            .root(&self.root.0)
            .path(&path.0)
            .incarnation(Some(&bincode::serialize(&at)?))
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn check_ancestry(&self, path: &Path, at: Stamp) -> Result<(), Error> {
        if NativePath::new(path) == self.root {
            return Ok(());
        }
        for ancestor in path.ancestors().skip(1) {
            let ancestor = NativePath::new(ancestor);
            if self
                .incarnation(&ancestor)?
                .is_some_and(|boundary| at < boundary)
            {
                return Err(Error::Stale(path.to_path_buf()));
            }
            if ancestor == self.root {
                break;
            }
        }
        Ok(())
    }

    fn invalidate_root_scan(&mut self, at: Stamp) -> Result<(), Error> {
        // Replace the previous object's report in the same revision, so
        // candidates and replay clients receive explicit incomplete evidence.
        let time = at.decode()?;
        let scan = Scan::new(
            crate::snapshot::SnapshotTimes {
                started_at: time,
                finished_at: time,
                reference_at: time,
            },
            &[crate::snapshot::ScanIssue {
                path: self.root.decode()?,
                kind: std::io::ErrorKind::Other,
                message: ROOT_IDENTITY_UNVERIFIED_ISSUE.into(),
            }],
        );
        DeleteRootSubtreeScans::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?;
        UpdateRootScan::builder()
            .path(&self.root.0)
            .scan(Some(&encode_payload("scan report", &scan)?))
            .build()
            .execute(self.db)?;
        self.scan = Some(scan);
        Ok(())
    }

    fn note_replacement(
        &mut self,
        path: &NativePath,
        previous: Option<&Record>,
        metadata: &Metadata,
        at: Stamp,
    ) -> Result<bool, Error> {
        let old = previous.map(|record| &record.data.metadata);
        let created_changed = old.is_some_and(|old| {
            old.created
                .zip(metadata.created)
                .is_some_and(|(old, new)| old != new)
        });
        let replacement = old.is_some_and(|old| {
            (old.kind == EntryKind::Directory || metadata.kind == EntryKind::Directory)
                && (old.kind != metadata.kind
                    || old
                        .object
                        .zip(metadata.object)
                        .is_some_and(|(old, new)| old != new)
                    || created_changed)
        });
        let recreated = old.is_none()
            && metadata.kind == EntryKind::Directory
            && self.incarnation(path)?.is_some();
        if *path == self.root
            && (recreated
                || replacement
                || old
                    .is_some_and(|old| old.kind != metadata.kind || old.object != metadata.object))
        {
            self.invalidate_root_scan(at)?;
        }
        if replacement || recreated {
            self.record_incarnation(path, at)?;
        }
        if replacement && let Some(previous) = previous {
            self.forget_subtree_scan(previous.id)?;
        }
        Ok(replacement && old.is_some_and(|old| old.kind == EntryKind::Directory))
    }

    fn apply(&mut self, root: &Path, change: &Change) -> Result<(), Error> {
        match change {
            Change::Put {
                observation,
                coverage,
            } => {
                let path = Self::check_path(root, &observation.path)?;
                let mut metadata = Metadata {
                    kind: observation.kind,
                    object: observation.object,
                    links: observation.links,
                    bytes: observation.bytes,
                    observed: Some(observation.observed_at.into()),
                    object_observed: Some(observation.observed_at.into()),
                    modified: observation.modified_at.map(Stamp::from),
                    created: observation.created_at.map(Stamp::from),
                    direct: *coverage,
                    stale: false,
                };
                let at = observation.observed_at.into();
                let key = NativePath::new(&path);
                self.check_ancestry(&path, at)?;
                self.stamp(&key, at)?;
                let previous = self.get(&path)?;
                if self.note_replacement(&key, previous.as_ref(), &metadata, at)?
                    && let Some(record) = &previous
                {
                    self.visit_subtree(record.id, |writer, descendant| {
                        if descendant.id != record.id {
                            writer.stamp(&descendant.path, at)?;
                            writer.delete(descendant)?;
                        }
                        Ok(())
                    })?;
                }
                self.sync_alias_metadata(&key, &mut metadata)?;
                self.put(key, self.parent(&path)?, metadata, previous)?;
            }
            Change::Remove { path, at } => {
                let path = Self::check_path(root, path)?;
                self.check_ancestry(&path, (*at).into())?;
                self.remove_tree(&path, (*at).into())?;
            }
            Change::Move { from, to, at } => {
                let from = Self::check_path(root, from)?;
                let to = Self::check_path(root, to)?;
                self.check_ancestry(&from, (*at).into())?;
                self.check_ancestry(&to, (*at).into())?;
                self.move_tree(&from, &to, (*at).into())?;
            }
            Change::MarkStale { path, at } => {
                let path = Self::check_path(root, path)?;
                let at = (*at).into();
                self.check_ancestry(&path, at)?;
                self.stamp(&NativePath::new(&path), at)?;
                if let Some(root) = self.get(&path)? {
                    self.visit_subtree(root.id, |writer, record| {
                        writer.stamp(&record.path, at)?;
                        let mut metadata = record.data.metadata.clone();
                        metadata.direct = Coverage::Unobserved;
                        metadata.stale = true;
                        writer.put(record.path.clone(), record.parent, metadata, Some(record))?;
                        Ok(())
                    })?;
                }
            }
        }
        Ok(())
    }

    fn remove_tree(&mut self, path: &Path, at: Stamp) -> Result<(), Error> {
        let key = NativePath::new(path);
        self.stamp(&key, at)?;
        self.record_incarnation(&key, at)?;
        if let Some(record) = self.get(path)? {
            if key == self.root {
                self.invalidate_root_scan(at)?;
            }
            self.visit_subtree(record.id, |writer, descendant| {
                writer.stamp(&descendant.path, at)?;
                writer.delete(descendant)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    fn sync_alias_metadata(
        &mut self,
        path: &NativePath,
        metadata: &mut Metadata,
    ) -> Result<(), Error> {
        let Some(object) = file_object(metadata) else {
            return Ok(());
        };
        let key = bincode::serialize(&object)?;
        let root = self.root.clone();
        let db = self.db;
        let mut latest: Option<Metadata> = None;
        visit_object_aliases(db, &root, &key, |alias| {
            let candidate = alias.data.metadata;
            if candidate.object_observed > metadata.object_observed
                && latest
                    .as_ref()
                    .is_none_or(|current| candidate.object_observed >= current.object_observed)
            {
                latest = Some(candidate);
            }
            Ok(())
        })?;
        if let Some(latest) = &latest {
            copy_object_metadata(latest, metadata);
        }
        visit_object_aliases(db, &root, &key, |alias| {
            if &alias.path != path {
                let mut current = alias.data.metadata.clone();
                copy_object_metadata(metadata, &mut current);
                self.put(alias.path.clone(), alias.parent, current, Some(alias))?;
            }
            Ok(())
        })?;
        Ok(())
    }

    fn move_tree(&mut self, from: &Path, to: &Path, at: Stamp) -> Result<(), Error> {
        if from == to {
            return Ok(());
        }
        if to.starts_with(from) || from.starts_with(to) {
            return Err(Error::Invalid(
                "cannot move an index subtree into or over its own ancestry",
            ));
        }
        let Some(source) = self.get(from)? else {
            if self.clock(&NativePath::new(from))? == Some(at)
                && self.clock(&NativePath::new(to))? == Some(at)
                && self.get(to)?.is_some()
            {
                return Ok(());
            }
            return Err(Error::Invalid("index move source does not exist"));
        };
        let parent = self.parent(to)?;
        self.remove_tree(to, at)?;
        self.stamp(&source.path, at)?;
        self.record_incarnation(&source.path, at)?;
        self.visit_subtree(source.id, |writer, mut record| {
            let old_path = record.path.decode()?;
            writer.stamp(&record.path, at)?;
            writer.remember(&record)?;
            if record.data.metadata.kind == EntryKind::Directory {
                writer.forget_subtree_scan(record.id)?;
            }
            let id = record.id;
            let new_path = if id == source.id {
                record.parent = parent;
                to.to_path_buf()
            } else {
                to.join(
                    old_path
                        .strip_prefix(from)
                        .map_err(|_| Error::Invalid("invalid subtree path"))?,
                )
            };
            record.path = NativePath::new(&new_path);
            writer.stamp(&record.path, at)?;
            writer.mark_dirty(id)?;
            writer.save(&record)?;
            Ok(())
        })?;
        Ok(())
    }

    fn visit_subtree(
        &mut self,
        entry: EntryId,
        mut visit: impl FnMut(&mut Self, Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        ClearCommitSubtree::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?;
        SeedCommitSubtree::builder()
            .root(&self.root.0)
            .entry(entry.0 as i64)
            .build()
            .execute(self.db)?;
        while ExpandCommitSubtree::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?
            != 0
        {}
        let mut after = 0_i64;
        let mut resolver = super::storage::PathResolver::default();
        loop {
            let page = PageCommitSubtree::builder()
                .root(&self.root.0)
                .after(after)
                .limit(256)
                .build()
                .map(self.db, Ok::<_, rusqlite::Error>)?;
            if page.is_empty() {
                return Ok(());
            }
            for item in page {
                after = item.entry;
                let id = EntryId(
                    u64::try_from(item.entry)
                        .map_err(|_| Error::Invalid("invalid subtree entry ID"))?,
                );
                let record = by_id_with(self.db, &self.root, id, &mut resolver)?
                    .ok_or(Error::Invalid("indexed subtree entry is missing"))?;
                visit(self, record)?;
            }
        }
    }

    fn forget_subtree_scan(&self, entry: EntryId) -> Result<(), Error> {
        DeleteSubtreeScan::builder()
            .root(&self.root.0)
            .entry(entry.0 as i64)
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn refresh(&mut self, refresh: &Refresh) -> Result<(), Error> {
        let mut input = BufReader::new(refresh.entries.reopen()?);
        let finished = refresh.scan.reference();
        for _ in 0..refresh.entry_count {
            check_cancelled(self.cancelled)?;
            let entry: RefreshedEntry = bincode::deserialize_from(&mut input)?;
            let parent = match &entry.parent {
                Some(path) => Some(
                    by_path(self.db, &self.root, path)?
                        .ok_or(Error::Invalid("refresh parent is missing"))?
                        .id,
                ),
                None => refresh.parent,
            };
            let mut metadata = entry.metadata.clone();
            if refresh.allow_seed_rebase
                && let Some(previous) = &entry.previous
                && metadata.object.is_some()
                && (metadata.kind != EntryKind::File
                    || (metadata.modified.is_some()
                        && matches!(metadata.bytes.apparent, Bytes::Known(_))))
            {
                let old = &previous.data.metadata;
                let mut comparable = metadata.clone();
                comparable.observed = old.observed;
                comparable.object_observed = old.object_observed;
                comparable.direct = old.direct;
                if comparable == *old && old.observed > metadata.observed {
                    // The seed observed this identical object after the broad
                    // traversal did. Retain the newer observation while applying
                    // the traversal's completed directory coverage.
                    metadata.observed = old.observed;
                    metadata.object_observed = old.object_observed;
                }
            }
            if !metadata.stale {
                let at = metadata.observed.unwrap_or(finished);
                self.stamp(&entry.path, at)?;
                self.note_replacement(&entry.path, entry.previous.as_ref(), &metadata, at)?;
                if refresh.subtree.is_some() {
                    self.stage_object(&metadata, false, true)?;
                }
            }
            if let Some(previous) = &entry.previous
                && metadata.object.is_some()
                && (metadata.kind != EntryKind::File
                    || (metadata.modified.is_some()
                        && matches!(metadata.bytes.apparent, Bytes::Known(_))))
            {
                // Checking metadata again advances the path clock and scan report,
                // but an unchanged observation need not rewrite the entry or its
                // ancestor rollups. Keep the original observation time so callers
                // can distinguish a new observation from reused cached metadata.
                let mut comparable = metadata.clone();
                comparable.observed = previous.data.metadata.observed;
                comparable.object_observed = previous.data.metadata.object_observed;
                if comparable == previous.data.metadata {
                    metadata = comparable;
                }
            }
            self.put(entry.path.clone(), parent, metadata, entry.previous.clone())?;
        }
        for _ in 0..refresh.removed_count {
            check_cancelled(self.cancelled)?;
            let record: Record = bincode::deserialize_from(&mut input)?;
            self.stamp(&record.path, finished)?;
            if record.data.metadata.kind == EntryKind::Directory {
                self.record_incarnation(&record.path, finished)?;
            }
            self.delete(record)?;
        }
        self.refresh_paths.push(refresh.path.clone());
        if let Some(entry) = refresh.subtree {
            let path = NativePath::new(&refresh.path);
            UpsertSubtreeScan::builder()
                .root(&self.root.0)
                .entry(entry.0 as i64)
                .path(&path.0)
                .scan(&encode_payload("scan report", &refresh.scan)?)
                .build()
                .execute(self.db)?;
            self.subtree_scans.push(StoredSubtreeScan {
                entry,
                path,
                scan: refresh.scan.clone(),
            });
        } else {
            DeleteRootSubtreeScans::builder()
                .root(&self.root.0)
                .build()
                .execute(self.db)?;
            UpdateRootScan::builder()
                .path(&self.root.0)
                .scan(Some(&encode_payload("scan report", &refresh.scan)?))
                .build()
                .execute(self.db)?;
            self.scan = Some(refresh.scan.clone());
        }
        Ok(())
    }

    fn put(
        &mut self,
        path: NativePath,
        parent: Option<EntryId>,
        metadata: Metadata,
        previous: Option<Record>,
    ) -> Result<EntryId, Error> {
        if let Some(mut record) = previous {
            if record.data.metadata != metadata || record.parent != parent {
                self.remember(&record)?;
                record.parent = parent;
                record.data.metadata = metadata;
                self.stage_object(&record.data.metadata, true, false)?;
                self.mark_dirty(record.id)?;
                self.save(&record)?;
            }
            return Ok(record.id);
        }
        self.stage_object(&metadata, true, false)?;
        let object = file_object(&metadata)
            .map(|object| bincode::serialize(&object))
            .transpose()?;
        let data = Data {
            metadata,
            rollup: Rollup::default(),
        };
        let entry_name = super::storage::entry_name(&self.root, &path)?;
        InsertEntry::builder()
            .root(&self.root.0)
            .path(&entry_name.0)
            .parent(parent.map(|id| id.0 as i64))
            .object(object.as_deref())
            .data(&super::storage::encode_data(&data)?)
            .extension(extension_for(&path, data.metadata.kind)?.as_deref())
            .build()
            .execute(self.db)?;
        let id = EntryId(self.db.last_insert_rowid() as u64);
        self.remember_before(id, None)?;
        self.mark_dirty(id)?;
        Ok(id)
    }

    fn stage_object(&self, metadata: &Metadata, dirty: bool, refresh: bool) -> Result<(), Error> {
        if let Some(object) = file_object(metadata) {
            AddCommitObject::builder()
                .root(&self.root.0)
                .object_key(&bincode::serialize(&object)?)
                .dirty(i64::from(dirty))
                .needs_refresh(i64::from(refresh))
                .build()
                .execute(self.db)?;
        }
        Ok(())
    }

    fn mark_dirty(&self, id: EntryId) -> Result<(), Error> {
        AddCommitDirty::builder()
            .root(&self.root.0)
            .entry(id.0 as i64)
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn remember_before(&self, id: EntryId, prior: Option<&Record>) -> Result<(), Error> {
        RememberCommitEntry::builder()
            .root(&self.root.0)
            .entry(id.0 as i64)
            .prior(&bincode::serialize(&prior)?)
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn remember(&mut self, record: &Record) -> Result<(), Error> {
        self.remember_before(record.id, Some(record))?;
        if let Some(parent) = record.parent {
            self.mark_dirty(parent)?;
        }
        self.stage_object(&record.data.metadata, true, false)?;
        Ok(())
    }

    fn delete(&mut self, record: Record) -> Result<(), Error> {
        self.remember(&record)?;
        DeleteEntry::builder()
            .id(record.id.0 as i64)
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn save(&self, record: &Record) -> Result<(), Error> {
        let object = file_object(&record.data.metadata)
            .map(|object| bincode::serialize(&object))
            .transpose()?;
        let entry_name = super::storage::entry_name(&self.root, &record.path)?;
        UpdateEntry::builder()
            .id(record.id.0 as i64)
            .path(&entry_name.0)
            .parent(record.parent.map(|id| id.0 as i64))
            .object(object.as_deref())
            .data(&super::storage::encode_data(&record.data)?)
            .extension(extension_for(&record.path, record.data.metadata.kind)?.as_deref())
            .build()
            .execute(self.db)?;
        Ok(())
    }

    fn roll_up(&mut self) -> Result<(), Error> {
        let mut cursor = Vec::new();
        loop {
            check_cancelled(self.cancelled)?;
            let objects = PageCommitObjects::builder()
                .root(&self.root.0)
                .after(&cursor)
                .limit(256)
                .build()
                .map(self.db, Ok::<_, rusqlite::Error>)?;
            if objects.is_empty() {
                break;
            }
            for object in objects {
                check_cancelled(self.cancelled)?;
                cursor = object.object_key;
                let mut owner = None;
                let mut latest: Option<Metadata> = None;
                self.visit_object_aliases(&cursor, |alias| {
                    self.mark_dirty(alias.id)?;
                    let key = (alias.data.metadata.stale, alias.path.decode()?, alias.id);
                    if owner.as_ref().is_none_or(|best| &key < best) {
                        owner = Some(key);
                    }
                    if object.needs_refresh != 0
                        && latest.as_ref().is_none_or(|current| {
                            alias.data.metadata.object_observed >= current.object_observed
                        })
                    {
                        latest = Some(alias.data.metadata);
                    }
                    Ok(())
                })?;
                SetCommitObjectOwner::builder()
                    .root(&self.root.0)
                    .object_key(&cursor)
                    .owner(owner.map(|(_, _, id)| id.0 as i64))
                    .build()
                    .execute(self.db)?;
                if let Some(latest) = latest {
                    self.visit_object_aliases(&cursor, |mut alias| {
                        self.refresh_alias(&mut alias, &latest)
                    })?;
                }
            }
        }
        SeedCommitAffected::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?;
        while ExpandCommitAffected::builder()
            .root(&self.root.0)
            .build()
            .execute(self.db)?
            != 0
        {}
        const LEAF_PAGE_SIZE: u32 = 128;
        let mut after = 0_i64;
        let mut resolver = super::storage::PathResolver::default();
        loop {
            check_cancelled(self.cancelled)?;
            let leaves = PageCommitAffectedLeaves::builder()
                .root(&self.root.0)
                .after(after)
                .limit(i64::from(LEAF_PAGE_SIZE))
                .build()
                .map_bounded(self.db, LEAF_PAGE_SIZE, |leaf| {
                    check_cancelled(self.cancelled)?;
                    u64::try_from(leaf.entry)
                        .map_err(|_| Error::Invalid("invalid affected entry ID"))?;
                    let name = leaf
                        .path
                        .ok_or(Error::Invalid("affected index entry is missing"))?;
                    let data = leaf
                        .data
                        .ok_or(Error::Invalid("affected index entry is missing"))?;
                    let record = resolver.record(self.db, leaf.entry, name, leaf.parent, &data)?;
                    let object = file_object(&record.data.metadata)
                        .map(|value| bincode::serialize(&value))
                        .transpose()?;
                    if object != leaf.object {
                        return Err(Error::Invalid("index object key does not match entry"));
                    }
                    Ok((record, leaf.owner))
                })?;
            if leaves.is_empty() {
                // Parents often have smaller IDs than their children. Once a
                // forward pass ends, revisit earlier IDs that became leaves.
                if after != 0 {
                    after = 0;
                    continue;
                }
                if HasCommitAffected::builder()
                    .root(&self.root.0)
                    .build()
                    .one(self.db)?
                    .present
                    != 0
                {
                    return Err(Error::Invalid("cycle in indexed parent relationships"));
                }
                break;
            }
            // Leaves in one page cannot be ancestors of each other, so folding
            // one cannot change another page record before it is processed.
            for (mut record, owner) in leaves {
                check_cancelled(self.cancelled)?;
                after = record.id.0 as i64;
                let rollup = fold(self.db, &self.root, &record, owner)?;
                if record.data.rollup != rollup {
                    self.remember_before(record.id, Some(&record))?;
                    record.data.rollup = rollup;
                    self.save(&record)?;
                }
                DeleteCommitAffected::builder()
                    .root(&self.root.0)
                    .entry(after)
                    .build()
                    .execute(self.db)?;
            }
        }
        Ok(())
    }

    fn visit_object_aliases(
        &self,
        object: &[u8],
        visit: impl FnMut(Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        visit_object_aliases(self.db, &self.root, object, visit)
    }

    fn refresh_alias(&self, alias: &mut Record, latest: &Metadata) -> Result<(), Error> {
        let mut metadata = alias.data.metadata.clone();
        copy_object_metadata(latest, &mut metadata);
        // Keep an otherwise unchanged alias out of the journal. The source
        // alias already records the newer observation of this object.
        if (
            metadata.bytes,
            metadata.modified,
            metadata.created,
            metadata.links,
        ) != (
            alias.data.metadata.bytes,
            alias.data.metadata.modified,
            alias.data.metadata.created,
            alias.data.metadata.links,
        ) {
            self.remember_before(alias.id, Some(alias))?;
            alias.data.metadata = metadata;
            self.save(alias)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<StagedJournalRoot>, Error> {
        let mut upsert_count = 0;
        let mut removed_count = 0;
        let mut cursor = 0_i64;
        loop {
            check_cancelled(self.cancelled)?;
            let page = PageCommitEntries::builder()
                .root(&self.root.0)
                .after(cursor)
                .limit(1024)
                .build()
                .map(self.db, Ok::<_, rusqlite::Error>)?;
            if page.is_empty() {
                break;
            }
            for item in page {
                check_cancelled(self.cancelled)?;
                cursor = item.entry;
                let id = EntryId(
                    u64::try_from(item.entry)
                        .map_err(|_| Error::Invalid("invalid commit entry ID"))?,
                );
                let before: Option<Record> = bincode::deserialize(&item.prior)?;
                let after = by_id(self.db, &self.root, id)?;
                if before != after {
                    let (kind, data) = match after {
                        Some(record) => {
                            upsert_count += 1;
                            (1_i64, bincode::serialize(&record)?)
                        }
                        None => {
                            removed_count += 1;
                            (0_i64, Vec::new())
                        }
                    };
                    InsertCommitDelta::builder()
                        .root(&self.root.0)
                        .kind(kind)
                        .entry(item.entry)
                        .data(&data)
                        .build()
                        .execute(self.db)?;
                }
            }
        }
        let mut subtree_scans = Vec::new();
        for scan in std::mem::take(&mut self.subtree_scans) {
            let current = HasSubtreeScan::builder()
                .root(&self.root.0)
                .entry(scan.entry.0 as i64)
                .path(&scan.path.0)
                .build()
                .one(self.db)?
                .present
                != 0;
            if current {
                subtree_scans.push(scan);
            }
        }
        if upsert_count == 0
            && removed_count == 0
            && self.scan.is_none()
            && subtree_scans.is_empty()
        {
            return Ok(None);
        }
        Ok(Some(StagedJournalRoot {
            root: self.root.clone(),
            upsert_count,
            removed_count,
            reference: self
                .scan
                .as_ref()
                .map(Scan::reference)
                .or_else(|| subtree_scans.iter().map(|scan| scan.scan.reference()).max())
                .unwrap_or_else(|| Stamp::from(SystemTime::now())),
            scan: self.scan.take(),
            subtree_scans,
        }))
    }
}

fn materialize_staged_root(
    connection: &Connection,
    staged: StagedJournalRoot,
) -> Result<JournalRoot, Error> {
    let mut upsert = Vec::with_capacity(staged.upsert_count);
    let mut removed = Vec::with_capacity(staged.removed_count);
    for kind in [0_i64, 1_i64] {
        let mut after = 0_i64;
        loop {
            let page = PageCommitDelta::builder()
                .root(&staged.root.0)
                .kind(kind)
                .after(after)
                .limit(512)
                .build()
                .map(connection, Ok::<_, rusqlite::Error>)?;
            if page.is_empty() {
                break;
            }
            for item in page {
                after = item.entry;
                if kind == 0 {
                    removed.push(EntryId(
                        u64::try_from(item.entry)
                            .map_err(|_| Error::Invalid("invalid removed entry ID"))?,
                    ));
                } else {
                    upsert.push(bincode::deserialize(&item.data)?);
                }
            }
        }
    }
    if upsert.len() != staged.upsert_count || removed.len() != staged.removed_count {
        return Err(Error::Invalid("incomplete staged commit delta"));
    }
    Ok(JournalRoot {
        root: staged.root,
        upsert,
        removed,
        reference: staged.reference,
        scan: staged.scan,
        subtree_scans: staged.subtree_scans,
    })
}

fn file_object(metadata: &Metadata) -> Option<ObjectId> {
    if metadata.kind == EntryKind::File {
        metadata.object
    } else {
        None
    }
}

fn copy_object_metadata(from: &Metadata, to: &mut Metadata) {
    to.object_observed = from.object_observed;
    to.bytes = from.bytes;
    to.modified = from.modified;
    to.created = from.created;
    to.links = from.links;
}

fn visit_object_aliases(
    connection: &Connection,
    root: &NativePath,
    object: &[u8],
    mut visit: impl FnMut(Record) -> Result<(), Error>,
) -> Result<(), Error> {
    const PAGE_SIZE: u32 = 256;
    let mut after = 0_i64;
    let mut resolver = PathResolver::default();
    loop {
        let page = PageCommitObjectAliases::builder()
            .root(&root.0)
            .object_key(Some(object))
            .after(after)
            .limit(i64::from(PAGE_SIZE))
            .build()
            .map_bounded(connection, PAGE_SIZE, |item| {
                u64::try_from(item.id).map_err(|_| Error::Invalid("invalid alias entry ID"))?;
                resolver.record(connection, item.id, item.path, item.parent, &item.data)
            })?;
        if page.is_empty() {
            return Ok(());
        }
        // Callers may update alias metadata, but do not insert aliases or
        // change their object IDs while visiting this transaction's page.
        let full_page = page.len() == PAGE_SIZE as usize;
        for alias in page {
            after = alias.id.0 as i64;
            visit(alias)?;
        }
        if !full_page {
            return Ok(());
        }
    }
}

fn fold(
    connection: &Connection,
    root: &NativePath,
    record: &Record,
    owner: Option<i64>,
) -> Result<Rollup, Error> {
    let metadata = &record.data.metadata;
    let mut rollup = Rollup {
        coverage: metadata.direct,
        ..Rollup::default()
    };
    if metadata.kind == EntryKind::File {
        rollup.newest = metadata.modified;
        rollup.earliest = metadata.created;
        rollup.contribution = match metadata.object {
            Some(_) => {
                if owner == Some(record.id.0 as i64) {
                    Some(metadata.bytes)
                } else {
                    None
                }
            }
            None => Some(incomplete(metadata.bytes)),
        };
    }
    VisitChildRollups::builder()
        .root(&root.0)
        .directory(Some(record.id.0 as i64))
        .build()
        .visit(connection, |row| -> Result<ControlFlow<()>, Error> {
            let child: Data = super::storage::decode_data(&row.data)?;
            let child_rollup = child.rollup;
            if child_rollup.coverage != Coverage::Complete && rollup.coverage == Coverage::Complete
            {
                rollup.coverage = Coverage::Partial;
            }
            rollup.counts.files +=
                child_rollup.counts.files + u64::from(child.metadata.kind == EntryKind::File);
            rollup.counts.directories += child_rollup.counts.directories
                + u64::from(child.metadata.kind == EntryKind::Directory);
            rollup.newest = rollup.newest.max(child_rollup.newest);
            if let Some(earliest) = child_rollup.earliest {
                rollup.earliest = Some(
                    rollup
                        .earliest
                        .map_or(earliest, |current| current.min(earliest)),
                );
            }
            if let Some(bytes) = child_rollup.contribution {
                rollup.contribution = Some(rollup.contribution.map_or(
                    bytes,
                    |prior: ByteSizes| ByteSizes {
                        apparent: sum(prior.apparent, bytes.apparent),
                        allocated: sum(prior.allocated, bytes.allocated),
                    },
                ));
            }
            Ok(ControlFlow::Continue(()))
        })?;
    if rollup.coverage != Coverage::Complete {
        rollup.contribution = rollup.contribution.map(incomplete);
    }
    Ok(rollup)
}

#[cfg(test)]
mod scoped_cancel_tests {
    use super::*;
    use std::ops::ControlFlow;

    #[test]
    fn cancellation_after_visiting_scope_stops_even_without_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[update]).unwrap();
        let read = index.read().unwrap();
        let cancelled = AtomicBool::new(false);
        let result = visit_prior_records(
            &read,
            &NativePath::new(&root),
            &root,
            &|| check_cancelled(Some(&cancelled)),
            |_| {
                cancelled.store(true, Ordering::Release);
                Ok(())
            },
        );
        assert!(
            matches!(result, Err(Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
    }
}
