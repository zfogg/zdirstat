//! Incremental, restartable first traversal for a managed service.
use super::{Pacer, Preview, Progress, Settings, Shared, check_directory, is_internal_path};
use crate::{
    index::{Change, Error, Index, IndexedEntry, Read, Revision, Update},
    scan::{Observation, ScanEvent, observe_file},
    snapshot::{Coverage, EntryKind, ObjectId},
    telemetry::{self, Outcome},
};
use std::{
    collections::{BTreeSet, VecDeque},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, SyncSender, TrySendError},
    },
    time::{Duration, Instant, SystemTime},
};

const BATCH: usize = 64;
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const MAX_ISSUE_EXAMPLES: usize = 3;
const MAX_ISSUE_PATH_CHARS: usize = 192;
const MAX_ISSUE_REASON_CHARS: usize = 192;
const MAX_CHANGED_DIRECTORY_RETRIES: usize = 64;

#[derive(Default)]
pub(super) struct IssueExamples(Vec<String>);

pub(super) fn bounded_reason(reason: impl std::fmt::Display) -> String {
    use std::fmt::Write;
    struct Limited {
        text: String,
        count: usize,
        truncated: bool,
    }
    impl Write for Limited {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            for ch in text.chars().flat_map(char::escape_debug) {
                if self.count == MAX_ISSUE_REASON_CHARS {
                    self.truncated = true;
                    return Err(std::fmt::Error);
                }
                self.text.push(ch);
                self.count += 1;
            }
            Ok(())
        }
    }
    let mut limited = Limited {
        text: String::new(),
        count: 0,
        truncated: false,
    };
    let _ = write!(&mut limited, "{reason}");
    if limited.truncated {
        limited.text.push('…');
    }
    limited.text
}

impl IssueExamples {
    fn add(&mut self, path: &Path, reason: impl std::fmt::Display) {
        if self.0.len() >= MAX_ISSUE_EXAMPLES {
            return;
        }
        // Debug formatting escapes control characters in native path names.
        let path = format!("{path:?}");
        let shortened = if path.chars().count() > MAX_ISSUE_PATH_CHARS {
            let half = MAX_ISSUE_PATH_CHARS / 2;
            let head: String = path.chars().take(half).collect();
            let tail: String = path
                .chars()
                .rev()
                .take(half)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            format!("{head}…{tail}")
        } else {
            path
        };
        let reason = bounded_reason(reason);
        let example = format!("{shortened}: {reason}");
        if !self.0.contains(&example) {
            self.0.push(example);
        }
    }

    fn failure(&self) -> io::Error {
        let mut message =
            "some initial scan directories remain incomplete; they will be retried".to_owned();
        if !self.0.is_empty() {
            message.push_str(". Examples: ");
            message.push_str(&self.0.join("; "));
        }
        io::Error::other(message)
    }

    fn progress_summary(&self) -> Option<String> {
        (!self.0.is_empty()).then(|| format!("Scan issues: {}", self.0.join("; ")))
    }

    pub(super) fn observe(
        &mut self,
        path: &Path,
        reason: impl std::fmt::Display,
        status: &mut Progress,
        report: &impl Fn(Progress),
    ) {
        let previous = self.0.len();
        self.add(path, reason);
        if self.0.len() != previous {
            status.issue_examples = self.progress_summary();
            report(status.clone());
        }
    }
}

// Keep an unchanged stale directory stale until enumeration succeeds; a
// failed retry should not publish a spurious fresh-then-stale transition.
fn same_directory(prior: &IndexedEntry, observed: &Observation) -> bool {
    prior.entry.kind == EntryKind::Directory
        && observed.kind == EntryKind::Directory
        && prior.entry.object.is_some()
        && prior.entry.object == observed.object
        && prior
            .entry
            .created_at
            .zip(observed.created_at)
            .is_none_or(|(old, new)| old == new)
}

fn already_pending_directory(prior: &IndexedEntry, observed: &Observation) -> bool {
    same_directory(prior, observed) && prior.direct_coverage == Coverage::Unobserved
}

// A retry may rediscover a directory that is already explicitly unobserved.
// Preserve its stale/coverage state when its stored metadata has not changed;
// publishing another Put would create a revision and clear staleness even
// though the directory has not been successfully enumerated.
fn unchanged_child(prior: &IndexedEntry, observed: &Observation) -> bool {
    let same_metadata = prior.entry.kind == observed.kind
        && prior.entry.object == observed.object
        && prior.entry.modified_at == observed.modified_at
        && prior.entry.created_at == observed.created_at
        && prior.entry.observed_bytes == observed.bytes
        && prior.links == observed.links;
    same_metadata
        && if observed.kind == EntryKind::Directory {
            already_pending_directory(prior, observed)
        } else {
            !prior.entry.stale && prior.entry.modified_at.is_some()
        }
}

fn should_record_child(
    prior: Option<&IndexedEntry>,
    observed: &Observation,
    incomplete: bool,
) -> bool {
    match prior {
        // Do not replace last-known metadata with an incomplete observation.
        // The failed parent is marked stale after its listing, including this
        // entry, until a later complete observation can replace it safely.
        Some(_) if incomplete => false,
        // Retain a known directory's last committed view until its listing
        // finishes. A changed identity still replaces it immediately.
        Some(prior) if same_directory(prior, observed) => false,
        Some(prior) => !unchanged_child(prior, observed),
        None => true,
    }
}

/// A managed traversal shows its uncommitted observations without treating
/// them as authoritative; resumed scans retain their committed baseline.
struct InitialPreview<'a> {
    builder: Option<crate::index::preview::PreviewIndex>,
    index: &'a Index,
    shared: &'a Shared,
    publish: &'a dyn Fn(Preview),
    preview_wanted: &'a dyn Fn() -> bool,
    preview_enabled: bool,
    root: &'a Path,
    generation: u64,
    next: Instant,
    published: bool,
    seeded: bool,
    root_observed: bool,
    failed: bool,
}

impl InitialPreview<'_> {
    fn open_builder(&mut self) {
        if !self.preview_enabled || self.failed || self.builder.is_some() {
            return;
        }
        let fresh = self
            .index
            .read()
            .ok()
            .and_then(|read| read.by_path(self.root, self.root).ok())
            .flatten()
            .is_none();
        let result = if fresh {
            crate::index::preview::PreviewIndex::new_in(
                self.root.to_path_buf(),
                self.index.staging_directory(),
            )
        } else {
            crate::index::preview::PreviewIndex::from_committed(
                self.root.to_path_buf(),
                self.index,
                || self.shared.stopping(),
            )
        };
        match result {
            Ok(builder) => {
                self.seeded = !fresh;
                self.root_observed |= !fresh;
                self.builder = Some(builder);
            }
            Err(error) => {
                eprintln!("zdirstat initial scan preview unavailable: {error}");
                self.failed = true;
                if !self.shared.stopping()
                    && let Ok(read) = self.index.read()
                {
                    (self.publish)(Preview::Failed {
                        generation: self.generation,
                        base: read.watermark(),
                        root: self.root.to_owned(),
                        message: format!("Live preview unavailable: {error}"),
                    });
                }
            }
        }
    }

    fn sync_demand(&mut self) {
        if !self.preview_enabled {
            return;
        }
        if (self.preview_wanted)() {
            if self.builder.is_none() {
                self.open_builder();
            }
        } else if self.builder.is_some() {
            // Drop the temporary preview database once no live client is
            // subscribed so unattended indexing does not duplicate index.sqlite3.
            self.clear();
            self.builder = None;
            self.failed = false;
            self.generation =
                super::PREVIEW_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn accept(&mut self, event: ScanEvent<'_>) {
        let Some(builder) = &mut self.builder else {
            return;
        };
        let observes_root =
            matches!(&event, ScanEvent::Observed(observation) if observation.path == self.root);
        let result = match event {
            ScanEvent::DirectoryFinished {
                path,
                coverage: Coverage::Unobserved,
            } if self.seeded => builder.mark_stale(path),
            _ => builder.accept(event),
        };
        if let Err(error) = result {
            self.fail(error);
        } else if observes_root {
            self.root_observed = true;
        }
    }

    fn accept_incomplete(&mut self, observation: &crate::scan::Observation) {
        let Some(builder) = &mut self.builder else {
            return;
        };
        if let Err(error) = builder.accept_incomplete(observation) {
            self.fail(error);
        }
    }

    fn remove(&mut self, path: &Path) {
        let Some(builder) = &mut self.builder else {
            return;
        };
        if let Err(error) = builder.remove(path) {
            self.fail(error);
        }
    }

    fn begin_recheck(&mut self) {
        if let Some(builder) = &mut self.builder
            && let Err(error) = builder.reset_progress()
        {
            self.fail(error);
        }
        self.next = Instant::now();
        self.publish_if_due();
    }

    fn publish_if_due(&mut self) {
        if Instant::now() < self.next {
            return;
        }
        self.sync_demand();
        if !self.root_observed {
            return;
        }
        let Some(builder) = &mut self.builder else {
            self.next = Instant::now() + FLUSH_INTERVAL;
            return;
        };
        let result = self
            .index
            .read()
            .map(|read| read.watermark())
            .map_err(io::Error::other)
            .and_then(|base| builder.publish(self.generation, base));
        match result {
            Ok(handle) => {
                (self.publish)(Preview::Paged(handle));
                self.published = true;
                self.next = Instant::now() + FLUSH_INTERVAL;
            }
            Err(error) => {
                self.fail(error);
            }
        }
    }

    fn fail(&mut self, error: io::Error) {
        eprintln!("zdirstat initial scan preview stopped: {error}");
        self.clear();
        self.builder = None;
        self.failed = true;
        if let Ok(read) = self.index.read() {
            (self.publish)(Preview::Failed {
                generation: self.generation,
                base: read.watermark(),
                root: self.root.to_owned(),
                message: format!("Live preview unavailable: {error}"),
            });
        }
    }

    fn clear(&mut self) {
        if self.published {
            (self.publish)(Preview::Clear {
                generation: self.generation,
            });
            self.published = false;
        }
    }
}

impl Drop for InitialPreview<'_> {
    fn drop(&mut self) {
        self.clear();
    }
}

enum FinishKind {
    Walk {
        object: ObjectId,
        finished_at: SystemTime,
    },
    External {
        object: ObjectId,
        started_at: SystemTime,
        finished_at: SystemTime,
        issues: Vec<crate::snapshot::ScanIssue>,
    },
}

pub(super) struct CommitRequest {
    pub root: PathBuf,
    pub changes: Vec<Change>,
    finish: Option<FinishKind>,
    pub reply: SyncSender<Result<(), String>>,
}

impl CommitRequest {
    pub(super) fn update(&mut self, revision: Revision) -> Update {
        match self.finish.take() {
            Some(FinishKind::Walk {
                object,
                finished_at,
            }) => Update::finish_initial(self.root.clone(), revision, object, finished_at),
            Some(FinishKind::External {
                object,
                started_at,
                finished_at,
                issues,
            }) => Update::finish_initial_external(
                self.root.clone(),
                revision,
                object,
                started_at,
                finished_at,
                issues,
            ),
            None => Update::changes(
                self.root.clone(),
                revision,
                std::mem::take(&mut self.changes),
            ),
        }
    }
}

fn commit(
    sender: &SyncSender<CommitRequest>,
    root: &Path,
    changes: &mut Vec<Change>,
    shared: &Shared,
) -> Result<(), Error> {
    if changes.is_empty() {
        return Ok(());
    }
    send_commit(sender, root, std::mem::take(changes), None, shared)
}

fn send_commit(
    sender: &SyncSender<CommitRequest>,
    root: &Path,
    changes: Vec<Change>,
    finish: Option<FinishKind>,
    shared: &Shared,
) -> Result<(), Error> {
    let (reply, receiver) = mpsc::sync_channel(1);
    let mut request = CommitRequest {
        root: root.to_owned(),
        changes,
        finish,
        reply,
    };
    loop {
        if shared.stopping() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
            );
        }
        match sender.try_send(request) {
            Ok(()) => break,
            Err(TrySendError::Full(value)) => {
                request = value;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TrySendError::Disconnected(_)) => {
                return Err(io::Error::other("initial scan writer stopped").into());
            }
        }
    }
    shared.wake();
    loop {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) => return Err(io::Error::other(error).into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("initial scan writer stopped").into());
            }
            Err(mpsc::RecvTimeoutError::Timeout) if shared.stopping() => {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn mark_stale(
    index: &Index,
    sender: &SyncSender<CommitRequest>,
    root: &Path,
    path: &Path,
    shared: &Shared,
) -> Result<(), Error> {
    if index.read()?.by_path(root, path)?.is_some() {
        commit(
            sender,
            root,
            &mut vec![Change::MarkStale {
                path: path.to_path_buf(),
                at: SystemTime::now(),
            }],
            shared,
        )?;
    }
    Ok(())
}

const MAX_FAST_ALIAS_CHECKS: u32 = 8;
type ObserveFn<'a> = dyn Fn(&Path) -> io::Result<(Observation, Vec<io::Error>)> + 'a;

fn known_aliases_still_match(
    read: &Read,
    root: &Path,
    current: &Observation,
    shared: &Shared,
    pacer: &Pacer,
    observe: &ObserveFn<'_>,
) -> Result<bool, Error> {
    let Some(object) = current.object else {
        return Ok(false);
    };
    let paths = match read.paths_for_object(root, object, MAX_FAST_ALIAS_CHECKS) {
        Ok(paths) => paths,
        Err(Error::LimitExceeded { .. }) => return Ok(false),
        Err(error) => return Err(error),
    };
    for path in paths {
        if path == current.path {
            continue;
        }
        let Some(alias) = read.by_path(root, &path)? else {
            return Ok(false);
        };
        if alias.entry.stale || alias.entry.object != Some(object) || alias.links != current.links {
            return Ok(false);
        }
        let ancestry = read.ancestry(root, alias.entry.id)?;
        let stable = || {
            ancestry
                .iter()
                .skip(1)
                .rev()
                .all(|item| !item.entry.stale && check_directory(&item.entry).is_ok())
        };
        if !stable() {
            return Ok(false);
        }
        if pacer.wait(shared).is_break() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
            );
        }
        let Ok((observed, issues)) = observe(&path) else {
            return Ok(false);
        };
        if !issues.is_empty()
            || observed.kind != EntryKind::File
            || observed.object != Some(object)
            || observed.links != current.links
            || alias
                .entry
                .created_at
                .zip(observed.created_at)
                .is_some_and(|(old, new)| old != new)
            || !stable()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

// Reobserve a bounded number of exact file hints while the root traversal is
// active. Keep every hint queued for normal follow-up reconciliation: a hint
// alone cannot establish completeness or account for ambiguous hard links.
fn refresh_pending_files(
    runtime: (&Index, &Path, &SyncSender<CommitRequest>, &Shared, &Pacer),
    cursor: &mut Option<PathBuf>,
    live: &mut InitialPreview<'_>,
    observe: &ObserveFn<'_>,
) -> Result<(), Error> {
    let (index, root, sender, shared, pacer) = runtime;
    let candidates = {
        let states = shared.roots.lock().unwrap();
        let Some(state) = states.get(root) else {
            return Ok(());
        };
        let mut paths: Vec<_> = state
            .initial_file_hints
            .iter()
            .filter(|(path, _)| cursor.as_ref().is_none_or(|last| *path > last))
            .take(8)
            .map(|(path, sequence)| (path.clone(), *sequence))
            .collect();
        if paths.is_empty() {
            *cursor = None;
            paths = state
                .initial_file_hints
                .iter()
                .take(8)
                .map(|(path, sequence)| (path.clone(), *sequence))
                .collect();
        }
        paths
    };
    for (path, sequence) in candidates {
        *cursor = Some(path.clone());
        let read = index.read()?;
        let previous = read.by_path(root, &path)?;
        let anchor = match &previous {
            Some(previous)
                if previous.entry.kind == EntryKind::File
                    && !previous.entry.stale
                    && previous.entry.object.is_some()
                    && previous.links.is_some_and(|links| links > 0) =>
            {
                previous.entry.id
            }
            None => {
                let Some(parent) = path
                    .parent()
                    .map(|path| read.by_path(root, path))
                    .transpose()?
                    .flatten()
                else {
                    continue;
                };
                if parent.entry.kind != EntryKind::Directory
                    || parent.entry.stale
                    || parent.entry.object.is_none()
                {
                    continue;
                }
                parent.entry.id
            }
            _ => {
                drop(read);
                if let Some(state) = shared.roots.lock().unwrap().get_mut(root) {
                    state.claim_initial_hint(&path, sequence);
                }
                continue;
            }
        };
        let ancestry = read.ancestry(root, anchor)?;
        let stable_ancestors = || {
            ancestry
                .iter()
                .skip(usize::from(previous.is_some()))
                .rev()
                .all(|ancestor| !ancestor.entry.stale && check_directory(&ancestor.entry).is_ok())
        };
        if !stable_ancestors() {
            continue;
        }
        drop(read);
        // Keep hints whose parent has not been indexed yet. Claim only the
        // observed notification once it can be checked; a later notification
        // remains queued even if it arrives during the check.
        if let Some(state) = shared.roots.lock().unwrap().get_mut(root) {
            state.claim_initial_hint(&path, sequence);
        }
        if pacer.wait(shared).is_break() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
            );
        }
        let (mut current, issues) = match observe(&path) {
            Ok(result) => result,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && previous
                        .as_ref()
                        .is_some_and(|entry| entry.links == Some(1))
                    && stable_ancestors() =>
            {
                live.remove(&path);
                live.publish_if_due();
                commit(
                    sender,
                    root,
                    &mut vec![Change::Remove {
                        path: path.clone(),
                        at: SystemTime::now(),
                    }],
                    shared,
                )?;
                continue;
            }
            Err(_) => continue,
        };
        if !issues.is_empty()
            || current.kind != EntryKind::File
            || current.object.is_none()
            || !stable_ancestors()
            || match &previous {
                Some(previous) if previous.links.is_some_and(|links| links > 1) => {
                    current.links != previous.links
                        || current.object != previous.entry.object
                        || previous
                            .entry
                            .created_at
                            .zip(current.created_at)
                            .is_some_and(|(old, new)| old != new)
                }
                _ => current.links != Some(1),
            }
            || previous
                .as_ref()
                .is_some_and(|previous| unchanged_child(previous, &current))
        {
            continue;
        }
        if current.links.is_some_and(|links| links > 1) {
            let read = index.read()?;
            if !known_aliases_still_match(&read, root, &current, shared, pacer, observe)? {
                continue;
            }
            drop(read);
            if pacer.wait(shared).is_break() {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
                );
            }
            let Ok((verified, errors)) = observe(&path) else {
                continue;
            };
            if !errors.is_empty()
                || verified.kind != EntryKind::File
                || verified.object != current.object
                || verified.links != current.links
                || current
                    .created_at
                    .zip(verified.created_at)
                    .is_some_and(|(old, new)| old != new)
                || !stable_ancestors()
            {
                continue;
            }
            current = verified;
        }
        live.accept(ScanEvent::Observed(&current));
        live.publish_if_due();
        commit(
            sender,
            root,
            &mut vec![Change::Put {
                observation: current,
                coverage: Coverage::Complete,
            }],
            shared,
        )?;
    }
    Ok(())
}

/// Finalization metadata returned when a [`ResumableInitialScan`] finishes all work.
pub(super) enum InitialCompletion {
    /// Standard walk finalization via `Update::finish_initial`, requiring
    /// `initial_scan_directories` and `initial_scan_seen` to be empty and
    /// `Coverage::Complete` at the root.
    Walk {
        root_object: ObjectId,
        finished_at: SystemTime,
    },
    /// External-checkpoint finalization (such as NTFS MFT) via
    /// `Update::finish_initial_external`, accepting `Partial` or `Complete`
    /// coverage and recording scan issues such as `UNFENCED_NTFS_ISSUE`.
    External {
        root_object: ObjectId,
        started_at: SystemTime,
        finished_at: SystemTime,
        issues: Vec<crate::snapshot::ScanIssue>,
    },
}

/// Outcome of one bounded, cancellable step of a [`ResumableInitialScan`].
pub(super) enum StepStatus {
    /// More work remains; the driver will call `step()` again unless cancelled.
    Continue,
    /// All scan work has finished; the driver will finalize the root in SQLite
    /// and ONLY AFTER finalization commits call `cleanup()`.
    Complete(InitialCompletion),
}

/// Shared driver context passed to each bounded [`ResumableInitialScan::step`] call.
pub(super) struct StepContext<'a> {
    index: &'a Index,
    root: &'a Path,
    shared: &'a Arc<Shared>,
    initial_pacer: &'a Pacer,
    regular_pacer: &'a Pacer,
    sender: &'a SyncSender<CommitRequest>,
    settings: &'a Settings,
    status: &'a mut Progress,
    report: &'a dyn Fn(Progress),
    live: InitialPreview<'a>,
    examples: IssueExamples,
    last_report: Instant,
}

impl<'a> StepContext<'a> {
    fn new(
        index: &'a Index,
        root: &'a Path,
        runtime: (
            &'a Arc<Shared>,
            &'a Pacer,
            &'a Pacer,
            &'a SyncSender<CommitRequest>,
            &'a Settings,
        ),
        status: &'a mut Progress,
        report: &'a dyn Fn(Progress),
        preview: (&'a dyn Fn(Preview), bool, &'a dyn Fn() -> bool),
    ) -> Result<Self, Error> {
        let (shared, initial_pacer, regular_pacer, sender, settings) = runtime;
        let (publish_preview, preview_enabled, preview_wanted) = preview;
        let generation = shared.active_preview_generation(root).unwrap_or_else(|| {
            super::PREVIEW_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        });
        let fresh = index.read()?.by_path(root, root)?.is_none();
        let mut live = InitialPreview {
            builder: None,
            index,
            shared,
            publish: publish_preview,
            preview_wanted,
            preview_enabled,
            root,
            generation,
            next: Instant::now(),
            published: false,
            seeded: !fresh,
            root_observed: !fresh,
            failed: false,
        };
        if preview_enabled && preview_wanted() {
            live.open_builder();
        }
        Ok(Self {
            index,
            root,
            shared,
            initial_pacer,
            regular_pacer,
            sender,
            settings,
            status,
            report,
            live,
            examples: IssueExamples::default(),
            last_report: Instant::now(),
        })
    }

    pub(super) fn is_cancelled(&self) -> bool {
        self.shared.stopping()
    }

    pub(super) fn commit(&mut self, mut changes: Vec<Change>) -> Result<(), Error> {
        commit(self.sender, self.root, &mut changes, self.shared)
    }

    pub(super) fn mark_stale(&mut self, path: &Path) -> Result<(), Error> {
        mark_stale(self.index, self.sender, self.root, path, self.shared)
    }

    pub(super) fn status_mut(&mut self) -> &mut Progress {
        self.status
    }

    pub(super) fn report_now(&mut self) {
        let mut update = self.status.clone();
        update.issue_examples = self.examples.progress_summary();
        (self.report)(update);
        self.last_report = Instant::now();
    }

    pub(super) fn report_if_due(&mut self) {
        if self.last_report.elapsed() >= Duration::from_millis(500) {
            self.report_now();
        }
    }

    pub(super) fn observe_issue(&mut self, path: &Path, reason: impl std::fmt::Display) {
        self.status.issues += 1;
        let report = self.report;
        self.examples
            .observe(path, reason, self.status, &|progress| report(progress));
    }

    pub(super) fn preview_accept(&mut self, event: ScanEvent<'_>) {
        self.live.accept(event);
    }

    pub(super) fn preview_accept_incomplete(&mut self, observation: &Observation) {
        self.live.accept_incomplete(observation);
    }

    pub(super) fn preview_remove(&mut self, path: &Path) {
        self.live.remove(path);
    }

    pub(super) fn preview_begin_recheck(&mut self) {
        self.live.begin_recheck();
    }

    pub(super) fn preview_publish_if_due(&mut self) {
        self.live.publish_if_due();
    }
}

/// Shared lifecycle for incremental, restartable initial root scans.
pub(super) trait ResumableInitialScan {
    /// Provider name reported in `Progress::provider`
    /// (for example `Some("walk")` or `Some("ntfs-mft")`).
    fn provider(&self) -> Option<&'static str> {
        None
    }

    /// Execute one bounded, cancellable unit of work.
    ///
    /// Implementations must check `ctx.is_cancelled()` and return
    /// `Error::Scan(Interrupted)` promptly, commit incremental `Change` batches
    /// via `ctx.commit(changes)?` BEFORE advancing any durable checkpoint
    /// cursor, and leave durable checkpoints intact on cancellation or error.
    fn step(&mut self, ctx: &mut StepContext<'_>) -> Result<StepStatus, Error>;

    /// Called by [`drive_resumable_scan`] ONLY AFTER finalization commits to
    /// `index.sqlite3`. Removes any external checkpoint files and sidecars.
    fn cleanup(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// Drive a [`ResumableInitialScan`] through bounded cancellable steps,
/// atomic root finalization, and post-commit cleanup.
pub(super) fn drive_resumable_scan<S: ResumableInitialScan>(
    scan: &mut S,
    ctx: &mut StepContext<'_>,
) -> Result<bool, Error> {
    if let Some(provider) = scan.provider() {
        ctx.status.provider = Some(provider);
        ctx.report_now();
    }
    loop {
        if ctx.is_cancelled() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
            );
        }
        match scan.step(ctx)? {
            StepStatus::Continue => {}
            StepStatus::Complete(completion) => {
                let finish = match completion {
                    InitialCompletion::Walk {
                        root_object,
                        finished_at,
                    } => FinishKind::Walk {
                        object: root_object,
                        finished_at,
                    },
                    InitialCompletion::External {
                        root_object,
                        started_at,
                        finished_at,
                        issues,
                    } => FinishKind::External {
                        object: root_object,
                        started_at,
                        finished_at: finished_at.max(started_at),
                        issues,
                    },
                };
                send_commit(ctx.sender, ctx.root, Vec::new(), Some(finish), ctx.shared)?;
                scan.cleanup()?;
                return Ok(true);
            }
        }
    }
}

fn mft_fallback_reason(error: &io::Error) -> &'static str {
    match error.kind() {
        io::ErrorKind::PermissionDenied => "raw volume access was denied",
        io::ErrorKind::Unsupported => "volume or capability is unsupported",
        _ => "MFT access or validation failed",
    }
}

/// Progress snapshot produced by a chunked, resumable NTFS MFT engine.
pub(super) struct MftSourceProgress {
    pub processed: u64,
    pub total: u64,
}

/// One parent-before-child observation emitted by a resumable NTFS MFT engine.
pub(super) struct MftSourceEntry {
    pub observation: Observation,
    pub coverage: Coverage,
}

/// Completion summary produced by a resumable NTFS MFT engine.
pub(super) struct MftSourceCompletion {
    pub root_object: ObjectId,
    pub started_at: SystemTime,
    pub finished_at: SystemTime,
    pub issues: Vec<crate::snapshot::ScanIssue>,
}

/// Outcome of one bounded step of a resumable NTFS MFT engine.
pub(super) enum MftSourceStep {
    Progress(MftSourceProgress),
    Batch {
        entries: Vec<MftSourceEntry>,
        cursor: i64,
        progress: MftSourceProgress,
    },
    Complete(MftSourceCompletion),
}

/// Adapter seam between [`MftInitialScan`] and the disk-backed NTFS MFT engine.
pub(super) trait MftSource: Sized {
    fn step(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftSourceStep>;
    fn ack_emitted(&mut self, cursor: i64) -> io::Result<()>;
    fn cleanup(self) -> io::Result<()>;
}

/// Resumable initial scan backed by a chunked, persistent NTFS MFT engine.
pub(super) struct MftInitialScan<S: MftSource> {
    source: Option<S>,
}

impl<S: MftSource> MftInitialScan<S> {
    pub(super) fn new(source: S) -> Self {
        Self {
            source: Some(source),
        }
    }

    fn source_mut(&mut self) -> Result<&mut S, Error> {
        self.source
            .as_mut()
            .ok_or(Error::Invalid("resumable MFT scan already cleaned up"))
    }
}

impl<S: MftSource> ResumableInitialScan for MftInitialScan<S> {
    fn provider(&self) -> Option<&'static str> {
        Some("ntfs-mft")
    }

    fn step(&mut self, ctx: &mut StepContext<'_>) -> Result<StepStatus, Error> {
        let shared = Arc::clone(ctx.shared);
        let cancel = move || shared.stopping();
        match self.source_mut()?.step(&cancel)? {
            MftSourceStep::Progress(progress) => {
                ctx.status_mut().loading = Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Mft,
                    completed: progress.processed,
                    total: Some(progress.total),
                });
                ctx.report_if_due();
                Ok(StepStatus::Continue)
            }
            MftSourceStep::Batch {
                entries,
                cursor,
                progress,
            } => {
                ctx.status_mut().loading = Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Mft,
                    completed: progress.processed,
                    total: Some(progress.total),
                });
                let mut changes = Vec::with_capacity(entries.len());
                for entry in entries {
                    if is_internal_path(
                        &entry.observation.path,
                        ctx.settings.state_directory.as_deref(),
                        ctx.settings.index_file.as_deref(),
                    ) {
                        continue;
                    }
                    ctx.status_mut().observed += 1;
                    if entry.observation.kind == EntryKind::Directory {
                        ctx.preview_accept(ScanEvent::Observed(&entry.observation));
                        ctx.preview_accept(ScanEvent::DirectoryFinished {
                            path: &entry.observation.path,
                            coverage: entry.coverage,
                        });
                    } else if entry.coverage == Coverage::Complete {
                        if entry.observation.kind == EntryKind::File {
                            ctx.preview_accept(ScanEvent::FileFound);
                        }
                        ctx.preview_accept(ScanEvent::Observed(&entry.observation));
                    } else {
                        ctx.preview_accept_incomplete(&entry.observation);
                    }
                    changes.push(Change::Put {
                        observation: entry.observation,
                        coverage: entry.coverage,
                    });
                }
                ctx.preview_publish_if_due();
                ctx.commit(changes)?;
                // Advance the durable MFT emit cursor ONLY after the batch commits.
                self.source_mut()?.ack_emitted(cursor)?;
                ctx.report_if_due();
                Ok(StepStatus::Continue)
            }
            MftSourceStep::Complete(completion) => {
                for issue in &completion.issues {
                    if !(issue.kind == io::ErrorKind::Unsupported
                        && issue.message == crate::scan::UNFENCED_NTFS_ISSUE)
                    {
                        ctx.observe_issue(
                            &issue.path,
                            format_args!("{:?}: {}", issue.kind, issue.message),
                        );
                    }
                }
                Ok(StepStatus::Complete(InitialCompletion::External {
                    root_object: completion.root_object,
                    started_at: completion.started_at,
                    finished_at: completion.finished_at,
                    issues: completion.issues,
                }))
            }
        }
    }

    fn cleanup(&mut self) -> Result<(), Error> {
        if let Some(source) = self.source.take() {
            source.cleanup()?;
        }
        Ok(())
    }
}

/// Resumable initial scan backed by the persistent SQLite directory queue.
struct WalkInitialScan<'a> {
    checkpoint: crate::index::initial_scan::InitialScan,
    root_object: ObjectId,
    observe: &'a ObserveFn<'a>,
    #[cfg(windows)]
    estimated_pacer: Option<(Pacer, super::PacerOverride<'a>)>,
    last_flush: Instant,
    last_pending_check: Instant,
    pending_cursor: Option<PathBuf>,
    found: u64,
    sized: u64,
    completed_changes: Vec<Change>,
    completed_paths: Vec<PathBuf>,
    changed_directories: BTreeSet<PathBuf>,
    retry_changed: VecDeque<PathBuf>,
}

impl<'a> WalkInitialScan<'a> {
    fn new(
        checkpoint: crate::index::initial_scan::InitialScan,
        root: &Path,
        root_object: ObjectId,
        initial_pacer: &'a Pacer,
        settings: &Settings,
        status: &mut Progress,
        observe: &'a ObserveFn<'a>,
    ) -> Self {
        #[cfg(not(windows))]
        let _ = (root, initial_pacer, settings);
        #[cfg(windows)]
        let estimated_pacer = if settings.estimate_initial_walk_rate {
            crate::scan::full_volume_record_capacity(root).ok().map(|slots| {
                let rate = super::initial_rate_for_slots(slots);
                eprintln!("zdirstat: initial walk pacing estimates {slots} MFT slots at {rate} observations/second for a 90-minute target; actual time depends on the filesystem and CPU limit");
                (Pacer::new(rate), initial_pacer.raise_limit(rate))
            })
        } else {
            None
        };
        status.loading = Some(crate::loading::LoadingProgress {
            kind: crate::loading::LoadingKind::Files,
            completed: 0,
            total: Some(0),
        });
        Self {
            checkpoint,
            root_object,
            observe,
            #[cfg(windows)]
            estimated_pacer,
            last_flush: Instant::now(),
            last_pending_check: Instant::now(),
            pending_cursor: None,
            found: 0,
            sized: 0,
            completed_changes: Vec::new(),
            completed_paths: Vec::new(),
            changed_directories: BTreeSet::new(),
            retry_changed: VecDeque::new(),
        }
    }

    fn wait_for_credit(&self, ctx: &StepContext<'_>) -> std::ops::ControlFlow<()> {
        if ctx.initial_pacer.wait(ctx.shared).is_break() {
            return std::ops::ControlFlow::Break(());
        }
        #[cfg(windows)]
        if let Some((pacer, _override)) = &self.estimated_pacer {
            return pacer.wait(ctx.shared);
        }
        std::ops::ControlFlow::Continue(())
    }
}

impl ResumableInitialScan for WalkInitialScan<'_> {
    fn provider(&self) -> Option<&'static str> {
        Some("walk")
    }

    fn step(&mut self, ctx: &mut StepContext<'_>) -> Result<StepStatus, Error> {
        if !self.completed_changes.is_empty() && self.last_flush.elapsed() >= FLUSH_INTERVAL {
            ctx.commit(std::mem::take(&mut self.completed_changes))?;
            self.checkpoint.finish_directories(&self.completed_paths)?;
            self.completed_paths.clear();
            self.last_flush = Instant::now();
        }
        if self.completed_changes.is_empty() && self.last_pending_check.elapsed() >= FLUSH_INTERVAL
        {
            refresh_pending_files(
                (
                    ctx.index,
                    ctx.root,
                    ctx.sender,
                    ctx.shared,
                    ctx.regular_pacer,
                ),
                &mut self.pending_cursor,
                &mut ctx.live,
                self.observe,
            )?;
            self.last_pending_check = Instant::now();
        }
        let Some(directory) = self
            .checkpoint
            .next_directory_excluding(&self.completed_paths)?
        else {
            if !self.completed_changes.is_empty() {
                ctx.commit(std::mem::take(&mut self.completed_changes))?;
                self.checkpoint.finish_directories(&self.completed_paths)?;
                self.completed_paths.clear();
                return Ok(StepStatus::Continue);
            }
            if let Some(directory) = self.retry_changed.pop_front() {
                self.checkpoint.retry_deferred_directory(&directory)?;
                return Ok(StepStatus::Continue);
            }
            if self.checkpoint.has_pending()? {
                return Err(ctx.examples.failure().into());
            }
            if self.checkpoint.begin_catch_up()? {
                // Catch-up revisits the same files. Report this pass on its
                // own rather than counting those files twice as new finds.
                ctx.preview_begin_recheck();
                self.found = 0;
                self.sized = 0;
                ctx.status.catch_up = true;
                ctx.status.loading = Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: 0,
                    total: Some(0),
                });
                ctx.report_now();
                return Ok(StepStatus::Continue);
            }
            let (current, errors) = match (self.observe)(ctx.root) {
                Ok(value) => value,
                Err(error) => {
                    ctx.mark_stale(ctx.root)?;
                    return Err(error.into());
                }
            };
            if !errors.is_empty() || current.object != Some(self.root_object) {
                ctx.mark_stale(ctx.root)?;
                return Err(io::Error::other("initial scan root changed before completion").into());
            }
            return Ok(StepStatus::Complete(InitialCompletion::Walk {
                root_object: self.root_object,
                finished_at: SystemTime::now(),
            }));
        };
        if self.wait_for_credit(ctx).is_break() {
            return Err(
                io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
            );
        }
        let (observation, mut errors) = match (self.observe)(&directory) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound && directory != ctx.root => {
                ctx.preview_remove(&directory);
                ctx.preview_publish_if_due();
                ctx.commit(vec![Change::Remove {
                    path: directory.clone(),
                    at: SystemTime::now(),
                }])?;
                self.checkpoint.finish_directory(&directory, &[])?;
                return Ok(StepStatus::Continue);
            }
            Err(error) => {
                ctx.observe_issue(&directory, format_args!("{:?}: {}", error.kind(), error));
                eprintln!("initial scan cannot inspect {directory:?}: {error}");
                ctx.preview_accept(ScanEvent::DirectoryFinished {
                    path: &directory,
                    coverage: Coverage::Unobserved,
                });
                ctx.preview_publish_if_due();
                ctx.mark_stale(&directory)?;
                self.checkpoint.defer_directory(&directory)?;
                return Ok(StepStatus::Continue);
            }
        };
        if observation.kind == EntryKind::Directory
            && observation.object.is_none()
            && ctx
                .index
                .read()?
                .by_path(ctx.root, &directory)?
                .is_some_and(|prior| {
                    prior.entry.kind == EntryKind::Directory && prior.entry.object.is_some()
                })
        {
            errors.push(io::Error::other("directory identity is unavailable"));
        }
        if observation.kind != EntryKind::Directory || !errors.is_empty() {
            if let Some(issue) = errors.first() {
                ctx.observe_issue(&directory, format_args!("{:?}: {}", issue.kind(), issue));
            } else {
                ctx.observe_issue(&directory, "not a directory");
            }
            ctx.preview_accept(ScanEvent::DirectoryFinished {
                path: &directory,
                coverage: Coverage::Unobserved,
            });
            ctx.preview_publish_if_due();
            ctx.mark_stale(&directory)?;
            self.checkpoint.defer_directory(&directory)?;
            return Ok(StepStatus::Continue);
        }
        ctx.preview_accept(ScanEvent::Observed(&observation));
        if directory == ctx.root && observation.object != Some(self.root_object) {
            return Err(io::Error::other("initial scan root identity changed").into());
        }
        let already_pending = ctx
            .index
            .read()?
            .by_path(ctx.root, &directory)?
            .is_some_and(|prior| same_directory(&prior, &observation));
        let mut changes = if already_pending {
            Vec::new()
        } else {
            vec![Change::Put {
                observation: observation.clone(),
                coverage: Coverage::Unobserved,
            }]
        };
        ctx.commit(std::mem::take(&mut changes))?;
        let parent = ctx
            .index
            .read()?
            .by_path(ctx.root, &directory)?
            .ok_or(Error::Invalid("initial scan parent disappeared"))?
            .entry
            .id;
        let had_children = self.checkpoint.has_indexed_children(parent)?;
        let mut children = Vec::new();
        let mut seen = Vec::new();
        let mut observed_child = false;
        let mut failed = false;
        let mut read = ctx.index.read()?;
        let entries = match crate::scan::directory_paths(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                ctx.observe_issue(&directory, format_args!("{:?}: {}", error.kind(), error));
                eprintln!("initial scan cannot read {directory:?}: {error}");
                ctx.preview_accept(ScanEvent::DirectoryFinished {
                    path: &directory,
                    coverage: Coverage::Unobserved,
                });
                ctx.preview_publish_if_due();
                drop(read);
                ctx.mark_stale(&directory)?;
                self.checkpoint.defer_directory(&directory)?;
                return Ok(StepStatus::Continue);
            }
        };
        if had_children {
            self.checkpoint.begin_directory(&directory)?;
        }
        for entry in entries {
            if self.wait_for_credit(ctx).is_break() {
                return Err(
                    io::Error::new(io::ErrorKind::Interrupted, "initial scan cancelled").into(),
                );
            }
            let path = match entry {
                Ok(path) => path,
                Err(error) => {
                    failed = true;
                    ctx.observe_issue(&directory, format_args!("{:?}: {}", error.kind(), error));
                    continue;
                }
            };
            if is_internal_path(
                &path,
                ctx.settings.state_directory.as_deref(),
                ctx.settings.index_file.as_deref(),
            ) {
                continue;
            }
            let (child, mut issues) = match (self.observe)(&path) {
                Ok(child) => child,
                Err(error) => {
                    failed = true;
                    ctx.observe_issue(&path, format_args!("{:?}: {}", error.kind(), error));
                    continue;
                }
            };
            let prior = read.by_path(ctx.root, &child.path)?;
            if child.kind == EntryKind::Directory
                && child.object.is_none()
                && prior.as_ref().is_some_and(|prior| {
                    prior.entry.kind == EntryKind::Directory && prior.entry.object.is_some()
                })
            {
                issues.push(io::Error::other("directory identity is unavailable"));
            }
            observed_child = true;
            ctx.status.observed += 1;
            if child.kind == EntryKind::File {
                if issues.is_empty() {
                    ctx.preview_accept(ScanEvent::FileFound);
                    if child.has_known_file_size() {
                        self.sized = self.sized.saturating_add(1);
                    }
                }
                self.found = self.found.saturating_add(1);
                ctx.status.loading = Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: self.sized,
                    total: Some(self.found),
                });
            }
            if !issues.is_empty() {
                failed = true;
                ctx.status.issues += issues.len() as u64;
                let report = ctx.report;
                ctx.examples.observe(
                    &path,
                    format_args!("{:?}: {}", issues[0].kind(), issues[0]),
                    ctx.status,
                    &|progress| report(progress),
                );
            }
            if issues.is_empty() {
                ctx.preview_accept(ScanEvent::Observed(&child));
            } else {
                ctx.preview_accept_incomplete(&child);
            }
            ctx.preview_publish_if_due();
            if had_children {
                seen.push(child.path.clone());
            }
            let directory_child = child.kind == EntryKind::Directory;
            let same_volume = child
                .object
                .is_none_or(|child| self.root_object.volume == child.volume);
            if directory_child && same_volume {
                children.push(path);
            }
            if !issues.is_empty()
                && let Some(prior) = prior.as_ref()
                && (prior.entry.kind == EntryKind::Directory
                    || !prior.entry.stale
                    || prior.direct_coverage != Coverage::Unobserved)
            {
                changes.push(Change::MarkStale {
                    path: child.path.clone(),
                    at: child.observed_at,
                });
            }
            if should_record_child(prior.as_ref(), &child, !issues.is_empty()) {
                changes.push(Change::Put {
                    observation: child,
                    coverage: if directory_child || !issues.is_empty() {
                        Coverage::Unobserved
                    } else {
                        Coverage::Complete
                    },
                });
            }
            if changes.len() >= BATCH
                || children.len() >= BATCH
                || seen.len() >= BATCH
                || (self.last_flush.elapsed() >= FLUSH_INTERVAL
                    && (!changes.is_empty() || !children.is_empty() || !seen.is_empty()))
            {
                drop(read);
                let (current, errors) = match (self.observe)(&directory) {
                    Ok(value) => value,
                    Err(error) => {
                        ctx.mark_stale(&directory)?;
                        return Err(error.into());
                    }
                };
                if !errors.is_empty()
                    || current.kind != EntryKind::Directory
                    || current.object != observation.object
                {
                    ctx.mark_stale(&directory)?;
                    return Err(io::Error::other(format!(
                        "directory {directory:?} changed during initial scan"
                    ))
                    .into());
                }
                ctx.commit(std::mem::take(&mut changes))?;
                self.checkpoint.enqueue_children(&directory, &children)?;
                self.checkpoint.record_seen(&directory, &seen)?;
                children.clear();
                seen.clear();
                if self.last_pending_check.elapsed() >= FLUSH_INTERVAL {
                    if !self.completed_changes.is_empty() {
                        ctx.commit(std::mem::take(&mut self.completed_changes))?;
                        self.checkpoint.finish_directories(&self.completed_paths)?;
                        self.completed_paths.clear();
                    }
                    refresh_pending_files(
                        (
                            ctx.index,
                            ctx.root,
                            ctx.sender,
                            ctx.shared,
                            ctx.regular_pacer,
                        ),
                        &mut self.pending_cursor,
                        &mut ctx.live,
                        self.observe,
                    )?;
                    self.last_pending_check = Instant::now();
                }
                self.last_flush = Instant::now();
                read = ctx.index.read()?;
            }
            ctx.report_if_due();
        }
        if directory == ctx.root && !observed_child {
            ctx.preview_publish_if_due();
        }
        drop(read);
        // Leaves have no uncommitted child directories that must be available
        // to the queue. Keep their file observations with the completion batch.
        let pending_puts = if children.is_empty() && !failed {
            std::mem::take(&mut changes)
        } else {
            ctx.commit(std::mem::take(&mut changes))?;
            Vec::new()
        };
        self.checkpoint.enqueue_children(&directory, &children)?;
        self.checkpoint.record_seen(&directory, &seen)?;
        children.clear();
        if failed {
            ctx.preview_accept(ScanEvent::DirectoryFinished {
                path: &directory,
                coverage: Coverage::Unobserved,
            });
            ctx.preview_publish_if_due();
            ctx.mark_stale(&directory)?;
            self.checkpoint.defer_directory(&directory)?;
            return Ok(StepStatus::Continue);
        }
        let (after, errors) = match (self.observe)(&directory) {
            Ok(value) => value,
            Err(error) => {
                ctx.mark_stale(&directory)?;
                return Err(error.into());
            }
        };
        if !errors.is_empty()
            || after.object != observation.object
            || after.modified_at != observation.modified_at
        {
            ctx.preview_accept(ScanEvent::DirectoryFinished {
                path: &directory,
                coverage: Coverage::Unobserved,
            });
            ctx.preview_publish_if_due();
            ctx.mark_stale(&directory)?;
            self.checkpoint.defer_directory(&directory)?;
            let retryable = errors.is_empty()
                && after.object.is_some()
                && after.object == observation.object
                && self.changed_directories.len() < MAX_CHANGED_DIRECTORY_RETRIES
                && self.changed_directories.insert(directory.clone());
            if retryable {
                self.retry_changed.push_back(directory);
            } else {
                ctx.observe_issue(&directory, "changed during scan");
            }
            return Ok(StepStatus::Continue);
        }
        ctx.preview_accept(ScanEvent::DirectoryFinished {
            path: &directory,
            coverage: Coverage::Complete,
        });
        let mut cursor = 0;
        loop {
            if !had_children {
                break;
            }
            let missing =
                self.checkpoint
                    .missing_children(&directory, parent, cursor, BATCH as u32)?;
            if missing.is_empty() {
                break;
            }
            cursor = missing.last().unwrap().0;
            for (_, path) in missing {
                ctx.preview_remove(&path);
                changes.push(Change::Remove {
                    path,
                    at: SystemTime::now(),
                });
            }
            ctx.preview_publish_if_due();
            ctx.commit(std::mem::take(&mut changes))?;
        }
        ctx.preview_publish_if_due();
        self.completed_changes.extend(pending_puts);
        self.completed_changes.push(Change::Put {
            observation: after,
            coverage: Coverage::Complete,
        });
        self.completed_paths.push(directory);
        if self.completed_changes.len() >= BATCH {
            ctx.commit(std::mem::take(&mut self.completed_changes))?;
            self.checkpoint.finish_directories(&self.completed_paths)?;
            self.completed_paths.clear();
            self.last_flush = Instant::now();
        }
        Ok(StepStatus::Continue)
    }
}

impl MftSource for crate::scan::ResumableMftScan {
    fn step(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftSourceStep> {
        match crate::scan::ResumableMftScan::step(self, cancel)? {
            crate::scan::MftStep::Progress(progress) => {
                Ok(MftSourceStep::Progress(MftSourceProgress {
                    processed: progress.processed,
                    total: progress.total,
                }))
            }
            crate::scan::MftStep::Batch {
                entries,
                cursor,
                progress,
            } => Ok(MftSourceStep::Batch {
                entries: entries
                    .into_iter()
                    .map(|entry| MftSourceEntry {
                        observation: entry.observation,
                        coverage: entry.coverage,
                    })
                    .collect(),
                cursor,
                progress: MftSourceProgress {
                    processed: progress.processed,
                    total: progress.total,
                },
            }),
            crate::scan::MftStep::Complete(completion) => {
                Ok(MftSourceStep::Complete(MftSourceCompletion {
                    root_object: completion.root_object,
                    started_at: completion.started_at,
                    finished_at: completion.finished_at,
                    issues: completion.issues,
                }))
            }
        }
    }

    fn ack_emitted(&mut self, cursor: i64) -> io::Result<()> {
        crate::scan::ResumableMftScan::ack_emitted(self, cursor)
    }

    fn cleanup(self) -> io::Result<()> {
        crate::scan::ResumableMftScan::cleanup(self)
    }
}

/// Returns false when the root already has a completed initial traversal.
pub(super) fn run(
    scan: (&Index, &Path, Option<ObjectId>),
    runtime: (
        &Arc<Shared>,
        &Pacer,
        &Pacer,
        &SyncSender<CommitRequest>,
        &Settings,
    ),
    status: &mut Progress,
    report: &impl Fn(Progress),
    preview: (&impl Fn(Preview), bool, &dyn Fn() -> bool),
) -> Result<bool, Error> {
    let try_mft = runtime.4.ntfs_mft && crate::scan::ntfs::is_ntfs_path(scan.1);
    run_with_providers(
        scan,
        runtime,
        status,
        report,
        preview,
        try_mft,
        &observe_file,
        &crate::scan::ResumableMftScan::open,
    )
}

#[cfg(test)]
fn run_with_observer(
    scan: (&Index, &Path, Option<ObjectId>),
    runtime: (
        &Arc<Shared>,
        &Pacer,
        &Pacer,
        &SyncSender<CommitRequest>,
        &Settings,
    ),
    status: &mut Progress,
    report: &impl Fn(Progress),
    preview: (&impl Fn(Preview), bool, &dyn Fn() -> bool),
    observe: &impl Fn(&Path) -> io::Result<(Observation, Vec<io::Error>)>,
) -> Result<bool, Error> {
    let try_mft = runtime.4.ntfs_mft && crate::scan::ntfs::is_ntfs_path(scan.1);
    run_with_providers(
        scan,
        runtime,
        status,
        report,
        preview,
        try_mft,
        observe,
        &crate::scan::ResumableMftScan::open,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Provider hooks and preview demand gate stay explicit for testing"
)]
fn run_with_providers<S: MftSource>(
    scan: (&Index, &Path, Option<ObjectId>),
    runtime: (
        &Arc<Shared>,
        &Pacer,
        &Pacer,
        &SyncSender<CommitRequest>,
        &Settings,
    ),
    status: &mut Progress,
    report: &impl Fn(Progress),
    preview: (&impl Fn(Preview), bool, &dyn Fn() -> bool),
    try_mft: bool,
    observe: &impl Fn(&Path) -> io::Result<(Observation, Vec<io::Error>)>,
    open_mft: &impl Fn(&Path, &Path) -> io::Result<S>,
) -> Result<bool, Error> {
    let (index, root, root_object) = scan;
    let checkpoint = index.initial_scan(root, root_object)?;
    let completed = checkpoint.is_complete()?;
    let Some(root_object) = root_object else {
        return Ok(false);
    };
    if completed {
        let checkpoint_dir = crate::index::initial_scan::lease_directory(index.database_path())?;
        crate::index::mft_staging::MftCheckpoint::cleanup_completed(
            &checkpoint_dir,
            root,
            root_object,
        )?;
        return Ok(false);
    }
    let operation = telemetry::operation("scan");
    let attached = operation.attach();
    let result = (|| {
        let (_, initial_pacer, _, _, settings) = runtime;
        let mut ctx = StepContext::new(
            index,
            root,
            runtime,
            status,
            report,
            (preview.0, preview.1, preview.2),
        )?;
        if try_mft {
            let checkpoint_dir =
                crate::index::initial_scan::lease_directory(index.database_path())?;
            match open_mft(root, &checkpoint_dir) {
                Ok(source) => {
                    let mut mft = MftInitialScan::new(source);
                    return drive_resumable_scan(&mut mft, &mut ctx);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Err(error.into());
                }
                Err(error) => {
                    eprintln!("zdirstat: NTFS MFT initial scan fallback: {error}");
                    ctx.status_mut().fallback_reason = Some(mft_fallback_reason(&error));
                    ctx.status_mut().provider = None;
                    ctx.report_now();
                }
            }
        }
        let mut walk = WalkInitialScan::new(
            checkpoint,
            root,
            root_object,
            initial_pacer,
            settings,
            ctx.status_mut(),
            observe,
        );
        drive_resumable_scan(&mut walk, &mut ctx)
    })();
    drop(attached);
    operation.finish(match &result {
        Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted => Outcome::Cancelled,
        Err(_) => Outcome::Error,
        Ok(_) => Outcome::Success,
    });
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn initial_rate_targets_ninety_minutes_without_zero_or_overflow() {
        use super::super::initial_rate_for_slots;
        assert_eq!(initial_rate_for_slots(0).get(), 1);
        assert_eq!(initial_rate_for_slots(5400).get(), 1);
        assert_eq!(initial_rate_for_slots(5401).get(), 2);
        assert_eq!(initial_rate_for_slots(540_000).get(), 100);
        assert_eq!(initial_rate_for_slots(u64::MAX).get(), u32::MAX);
    }

    use super::*;
    use crate::index::Update;
    use std::ops::ControlFlow;

    #[test]
    fn issue_examples_are_bounded_deduplicated_and_escape_controls() {
        let mut examples = IssueExamples::default();
        let hostile = PathBuf::from(format!("directory\n{}", "x".repeat(300)));
        examples.add(&hostile, "PermissionDenied");
        examples.add(&hostile, "PermissionDenied");
        for number in 0..10 {
            examples.add(&PathBuf::from(format!("other-{number}")), "NotFound");
        }
        assert_eq!(examples.0.len(), MAX_ISSUE_EXAMPLES);
        let message = examples.failure().to_string();
        assert!(message.contains("PermissionDenied"));
        assert!(message.contains("\\n"));
        assert!(!message.contains('\n'));
        assert!(message.len() < 1024);
        let progress = examples.progress_summary().unwrap();
        assert!(progress.starts_with("Scan issues: "));
        assert!(progress.contains("PermissionDenied"));
        assert!(progress.contains("\\n"));
        assert!(!progress.contains('\n'));
        assert!(progress.len() < 1024);

        let mut changed = IssueExamples::default();
        changed.add(Path::new("busy"), "changed during scan");
        let message = changed.failure().to_string();
        assert!(message.contains("remain incomplete"));
        assert!(message.contains("changed during scan"));
        assert!(!message.contains("unreadable"));

        let mut hostile_reason = IssueExamples::default();
        hostile_reason.add(
            Path::new("problem"),
            format!("bad\n\u{1b}[2J{}", "z".repeat(1000)),
        );
        let message = hostile_reason.failure().to_string();
        assert!(message.contains("bad\\n\\u{1b}"));
        assert!(!message.contains('\n'));
        assert!(!message.contains('\u{1b}'));
        assert!(message.len() < 512);
    }

    #[test]
    fn issue_examples_survive_a_later_unrelated_failure_in_api_status() {
        let root = PathBuf::from("root");
        let mut status = Progress {
            root: root.clone(),
            path: root.clone(),
            active: true,
            committing: false,
            observed: 1,
            issues: 1,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        };
        let mut examples = IssueExamples::default();
        examples.observe(
            &root.join("unreadable"),
            "PermissionDenied",
            &mut status,
            &|_| {},
        );
        status.active = false;
        status.error = Some("index writer stopped".into());
        let api: crate::api::Progress = status.clone().into();
        assert_eq!(api.phase, crate::api::RefreshPhase::Failed);
        let message = api.message.unwrap();
        assert!(message.contains("index writer stopped"));
        assert!(message.contains("unreadable") && message.contains("PermissionDenied"));
        status.error = Some(examples.failure().to_string());
        let message = crate::api::Progress::from(status).message.unwrap();
        assert_eq!(message.matches("PermissionDenied").count(), 1);
    }

    #[test]
    fn resumed_preview_publishes_removed_entry_before_commit() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("removed"), b"old").unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let generation =
            super::super::PREVIEW_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        {
            let mut roots = handle.0.roots.lock().unwrap();
            let state = roots.get_mut(&root).unwrap();
            state.active = true;
            state.active_generation = Some(generation);
        }
        let file = root.join("removed");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        std::fs::remove_file(&file).unwrap();
        let root_object = observe_file(&root).unwrap().0.object;
        let root_reads = std::cell::Cell::new(0);
        let observer = |path: &Path| {
            if path == root {
                root_reads.set(root_reads.get() + 1);
                if root_reads.get() == 2 {
                    std::thread::sleep(Duration::from_millis(550));
                }
            }
            observe_file(path)
        };
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        let saw_before_commit = std::cell::Cell::new(false);
        let saw_reserved_generation = std::cell::Cell::new(false);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = Progress {
                root: root.clone(),
                path: root.clone(),
                active: true,
                committing: false,
                observed: 0,
                issues: 0,
                last_completed: None,
                error: None,
                issue_examples: None,
                catch_up: false,
                loading: None,
                fallback_reason: None,
                provider: None,
            };
            let publish = |event: Preview| {
                if let Preview::Paged(page) = event {
                    saw_reserved_generation.set(page.generation == generation);
                    let page = page.directory(None, None, None, 10).unwrap().unwrap();
                    let absent_from_preview =
                        page.children.iter().all(|entry| entry.entry.path != file);
                    let present_in_index = index
                        .read()
                        .unwrap()
                        .by_path(&root, &file)
                        .unwrap()
                        .is_some();
                    if absent_from_preview && present_in_index {
                        saw_before_commit.set(true);
                    }
                }
            };
            run_with_observer(
                (&index, &root, root_object),
                (&handle.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&publish, true, &|| true),
                &observer,
            )
            .unwrap();
            drop(sender);
        });
        assert!(
            saw_before_commit.get(),
            "removal was not previewed before its commit"
        );
        assert!(
            saw_reserved_generation.get(),
            "initial preview ignored its scheduled generation"
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn preview_storage_failure_is_reported_without_stopping_index() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let (sender, receiver) = mpsc::channel();
        let publish = |preview| {
            sender.send(preview).unwrap();
        };
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let wanted = || true;
        let mut live = InitialPreview {
            builder: None,
            index: &index,
            shared: &handle.0,
            publish: &publish,
            preview_wanted: &wanted,
            preview_enabled: true,
            root: &root,
            generation: 42,
            next: Instant::now(),
            published: false,
            seeded: true,
            root_observed: true,
            failed: false,
        };
        live.fail(io::Error::new(
            io::ErrorKind::StorageFull,
            "insufficient preview space",
        ));
        assert!(
            matches!(receiver.recv().unwrap(), Preview::Failed { generation: 42, message, .. }
            if message.contains("insufficient preview space"))
        );
        assert_eq!(index.read().unwrap().watermark(), crate::index::Revision(0));
    }

    #[test]
    fn fresh_preview_waits_for_its_root_observation() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let builder = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let (sender, receiver) = mpsc::channel();
        let publish = |preview| {
            sender.send(preview).unwrap();
        };
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let wanted = || true;
        let mut live = InitialPreview {
            builder: Some(builder),
            index: &index,
            shared: &handle.0,
            publish: &publish,
            preview_wanted: &wanted,
            preview_enabled: true,
            root: &root,
            generation: 1,
            next: Instant::now(),
            published: false,
            seeded: false,
            root_observed: false,
            failed: false,
        };
        live.publish_if_due();
        assert!(receiver.try_recv().is_err());
        let (observation, _) = observe_file(&root).unwrap();
        live.accept(ScanEvent::Observed(&observation));
        live.publish_if_due();
        let Preview::Paged(page) = receiver.recv().unwrap() else {
            panic!("expected paged root")
        };
        assert!(page.directory(None, None, None, 10).unwrap().is_some());
    }

    #[test]
    fn incomplete_file_is_visible_but_not_counted_as_sized() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let good = root.join("good");
        let incomplete = root.join("incomplete");
        std::fs::write(&good, b"good").unwrap();
        std::fs::write(&incomplete, b"incomplete").unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let builder = crate::index::preview::PreviewIndex::new(root.clone()).unwrap();
        let (sender, receiver) = mpsc::channel();
        let publish = |preview| {
            sender.send(preview).unwrap();
        };
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let wanted = || true;
        let mut live = InitialPreview {
            builder: Some(builder),
            index: &index,
            shared: &handle.0,
            publish: &publish,
            preview_wanted: &wanted,
            preview_enabled: true,
            root: &root,
            generation: 1,
            next: Instant::now(),
            published: false,
            seeded: false,
            root_observed: false,
            failed: false,
        };
        let (root_observation, _) = observe_file(&root).unwrap();
        live.accept(ScanEvent::Observed(&root_observation));
        let (good_observation, _) = observe_file(&good).unwrap();
        live.accept(ScanEvent::FileFound);
        live.accept(ScanEvent::Observed(&good_observation));
        let (incomplete_observation, _) = observe_file(&incomplete).unwrap();
        live.accept_incomplete(&incomplete_observation);
        live.publish_if_due();
        let Preview::Paged(page) = receiver.recv().unwrap() else {
            panic!("expected paged preview")
        };
        assert_eq!((page.files_sized, page.files_found), (1, 2));
        let old_epoch = page.epoch;
        let page = page.directory(None, None, None, 10).unwrap().unwrap();
        let entry = page
            .children
            .iter()
            .find(|entry| entry.entry.path == incomplete)
            .unwrap();
        assert_eq!(entry.direct_coverage, Coverage::Partial);
        live.begin_recheck();
        let Preview::Paged(recheck) = receiver.recv().unwrap() else {
            panic!("expected recheck preview")
        };
        assert_ne!(recheck.epoch, old_epoch);
        assert_eq!((recheck.files_sized, recheck.files_found), (0, 0));
        let page = recheck.directory(None, None, None, 10).unwrap().unwrap();
        assert!(
            page.children
                .iter()
                .any(|entry| entry.entry.path == incomplete)
        );
    }

    #[test]
    fn failed_walk_branch_marks_retained_entries_stale() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let branch = root.join("branch");
        std::fs::create_dir_all(&branch).unwrap();
        std::fs::write(branch.join("retained.txt"), b"retained").unwrap();
        std::fs::write(root.join("unaffected.txt"), b"unaffected").unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let branch = root.join("branch");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index
            .scan_with_method(&root, false, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[update]).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(1);
        std::thread::scope(|scope| {
            let index = &index;
            scope.spawn(move || {
                let mut request = receiver.recv().unwrap();
                let revision = index.read().unwrap().root_revision(&request.root).unwrap();
                let result = index.commit_revision(&[request.update(revision)]);
                request
                    .reply
                    .send(result.map(|_| ()).map_err(|error| error.to_string()))
                    .unwrap();
            });
            mark_stale(index, &sender, &root, &branch, &handle.0).unwrap();
        });
        let read = index.read().unwrap();
        assert!(
            read.by_path(&root, &branch.join("retained.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        assert!(
            !read
                .by_path(&root, &root.join("unaffected.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
    }

    #[test]
    fn initial_scan_retries_preserve_incomplete_child_until_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file.txt"), b"last known data").unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let file = root.join("file.txt");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let previous = index
            .read()
            .unwrap()
            .by_path(&root, &file)
            .unwrap()
            .unwrap();
        let root_object = observe_file(&root).unwrap().0.object;
        let fail = std::cell::Cell::new(true);
        let observer = |path: &Path| {
            let (mut observation, mut issues) = observe_file(path)?;
            if path == file && fail.get() {
                observation.object = None;
                observation.links = None;
                observation.bytes = crate::snapshot::ByteSizes {
                    apparent: crate::snapshot::Bytes::Unknown,
                    allocated: crate::snapshot::Bytes::Unknown,
                };
                issues.push(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "device refused access\nretry",
                ));
            }
            Ok((observation, issues))
        };
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = Progress {
                root: root.clone(),
                path: root.clone(),
                active: true,
                committing: false,
                observed: 0,
                issues: 0,
                last_completed: None,
                error: None,
                issue_examples: None,
                catch_up: false,
                loading: None,
                fallback_reason: None,
                provider: None,
            };
            let run_once = |status: &mut Progress| {
                run_with_observer(
                    (&index, &root, root_object),
                    (&handle.0, &pacer, &pacer, &sender, &settings),
                    status,
                    &|_| {},
                    (&|_| {}, false, &|| false),
                    &observer,
                )
            };
            assert!(run_once(&mut status).is_err());
            let detail = status.issue_examples.as_deref().unwrap();
            assert!(
                detail.contains("PermissionDenied: device refused access\\nretry"),
                "{detail}"
            );
            assert!(!detail.contains('\n'));
            assert_eq!(
                status.loading,
                Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: 0,
                    total: Some(1),
                }),
                "an incomplete file is discovered but not successfully sized"
            );
            let watermark = index.read().unwrap().watermark();
            let retained = index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap();
            assert!(retained.entry.stale);
            assert_eq!(retained.entry.object, previous.entry.object);
            assert_eq!(retained.entry.observed_bytes, previous.entry.observed_bytes);
            assert!(run_once(&mut status).is_err());
            assert_eq!(index.read().unwrap().watermark(), watermark);
            fail.set(false);
            assert!(run_once(&mut status).unwrap());
            assert_eq!(
                status.loading,
                Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Files,
                    completed: 1,
                    total: Some(1),
                })
            );
            let fresh = index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap();
            assert!(!fresh.entry.stale);
            assert_eq!(fresh.entry.object, previous.entry.object);
            drop(sender);
        });
    }

    #[test]
    fn repeated_parent_listing_preserves_unchanged_pending_child_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let directory = root.join("child");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("retained.txt"), b"retained").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let directory = root.join("child");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::MarkStale {
                    path: directory.clone(),
                    at: SystemTime::now(),
                }],
            )])
            .unwrap();
        let before = index.read().unwrap().watermark();
        let prior = index
            .read()
            .unwrap()
            .by_path(&root, &directory)
            .unwrap()
            .unwrap();
        let (observed, issues) = observe_file(&directory).unwrap();
        assert!(issues.is_empty());
        assert!(prior.entry.stale);
        assert_eq!(prior.direct_coverage, Coverage::Unobserved);
        assert!(unchanged_child(&prior, &observed));
        assert!(!should_record_child(Some(&prior), &observed, false));
        // The initial scan skips the Put when the predicate is true.
        assert_eq!(index.read().unwrap().watermark(), before);
        let mut modified = observed.clone();
        modified.modified_at = Some(SystemTime::UNIX_EPOCH);
        assert!(!unchanged_child(&prior, &modified));
        assert!(!should_record_child(Some(&prior), &modified, false));
        let mut replaced = observed.clone();
        replaced.object = None;
        assert!(!unchanged_child(&prior, &replaced));
        assert!(!should_record_child(Some(&prior), &replaced, true));
        assert!(should_record_child(Some(&prior), &replaced, false));
        assert!(should_record_child(None, &replaced, true));
        let mut complete = prior.clone();
        complete.direct_coverage = Coverage::Complete;
        assert!(!unchanged_child(&complete, &observed));
        assert!(!should_record_child(Some(&complete), &observed, false));
    }

    #[test]
    fn missing_directory_identity_retains_stale_data_until_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir_all(root.join("branch")).unwrap();
        std::fs::write(root.join("branch/file"), b"retained").unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let branch = root.join("branch");
        let file = branch.join("file");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let previous = index
            .read()
            .unwrap()
            .by_path(&root, &branch)
            .unwrap()
            .unwrap();
        assert!(previous.entry.object.is_some());
        let root_object = observe_file(&root).unwrap().0.object;
        let fail = std::cell::Cell::new(true);
        let observer = |path: &Path| {
            let (mut observation, issues) = observe_file(path)?;
            if path == branch && fail.get() {
                observation.object = None;
            }
            Ok((observation, issues))
        };
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: false,
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = Progress {
                root: root.clone(),
                path: root.clone(),
                active: true,
                committing: false,
                observed: 0,
                issues: 0,
                last_completed: None,
                error: None,
                issue_examples: None,
                catch_up: false,
                loading: None,
                fallback_reason: None,
                provider: None,
            };
            let run_once = |status: &mut Progress| {
                run_with_observer(
                    (&index, &root, root_object),
                    (&handle.0, &pacer, &pacer, &sender, &settings),
                    status,
                    &|_| {},
                    (&|_| {}, false, &|| false),
                    &observer,
                )
            };
            assert!(run_once(&mut status).is_err());
            assert!(
                status
                    .issue_examples
                    .as_deref()
                    .unwrap()
                    .contains("directory identity is unavailable")
            );
            let read = index.read().unwrap();
            let retained = read.by_path(&root, &branch).unwrap().unwrap();
            assert!(retained.entry.stale);
            assert_eq!(retained.entry.object, previous.entry.object);
            assert!(read.by_path(&root, &file).unwrap().unwrap().entry.stale);
            drop(read);
            fail.set(false);
            assert!(run_once(&mut status).unwrap());
            let read = index.read().unwrap();
            assert!(!read.by_path(&root, &branch).unwrap().unwrap().entry.stale);
            assert!(!read.by_path(&root, &file).unwrap().unwrap().entry.stale);
            drop(read);
            drop(sender);
        });
    }

    #[test]
    fn repeated_failed_directory_does_not_republish_unchanged_stale_data() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let file = root.join("retained.txt");
        std::fs::write(&file, b"retained").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let file = root.join("retained.txt");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let apply = |changes| {
            let revision = index.read().unwrap().root_revision(&root).unwrap();
            index
                .commit_revision(&[Update::changes(root.clone(), revision, changes)])
                .unwrap()
        };
        let stale = || Change::MarkStale {
            path: root.clone(),
            at: SystemTime::now(),
        };
        assert!(apply(vec![stale()]).is_some());
        let before = index.read().unwrap().watermark();
        let prior = index
            .read()
            .unwrap()
            .by_path(&root, &root)
            .unwrap()
            .unwrap();
        let (observed, issues) = observe_file(&root).unwrap();
        assert!(issues.is_empty());
        assert!(prior.entry.stale);
        assert!(already_pending_directory(&prior, &observed));
        let mut replaced = observed.clone();
        let mut old = prior.clone();
        old.entry.created_at = Some(SystemTime::UNIX_EPOCH);
        replaced.created_at = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        assert!(!already_pending_directory(&old, &replaced));
        assert!(apply(vec![stale()]).is_none());
        assert_eq!(index.read().unwrap().watermark(), before);

        // A child can be observed while an earlier failed parent is pending.
        // Reapplying staleness must still invalidate that fresh child.
        let (child, issues) = observe_file(&file).unwrap();
        assert!(issues.is_empty());
        assert!(
            apply(vec![Change::Put {
                observation: child,
                coverage: Coverage::Complete
            }])
            .is_some()
        );
        assert!(apply(vec![stale()]).is_some());
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file)
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
    }

    #[cfg(unix)]
    #[test]
    fn empty_listable_but_unsearchable_directory_remains_incomplete() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid reads the effective process identity.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let blocked = root.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let blocked = root.join("blocked");
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _restore = Restore(blocked.clone());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(std::fs::read_dir(&blocked).unwrap().next().is_none());
        assert_eq!(
            crate::scan::directory_paths(&blocked).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let (sender, receiver) = mpsc::channel();
        let runtime = super::super::Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: true,
                observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
                ..Settings::default()
            },
            handle,
            |_| Ok(()),
            move |status| {
                if !status.active {
                    let _ = sender.send(status);
                }
            },
            |_| {},
        )
        .unwrap();
        let status = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("initial scan did not finish");
        assert!(status.error.is_some());
        assert!(status.issues > 0);
        let entry = index
            .read()
            .unwrap()
            .by_path(&root, &blocked)
            .unwrap()
            .unwrap();
        assert_ne!(entry.entry.coverage, Coverage::Complete);
        drop(runtime);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_retries_do_not_toggle_stale_state() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process identity.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let blocked = root.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("retained.txt"), b"retained").unwrap();
        let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
        let root = handle.roots()[0].clone();
        let blocked = root.join("blocked");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _restore = Restore(blocked.clone());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o0)).unwrap();
        // Avoid macOS FSEvents replaying the pre-start setup/chmod as an
        // unrelated Changed subtree scan while asserting initial-retry counts.
        handle
            .0
            .test_disable_watcher
            .store(true, std::sync::atomic::Ordering::Release);
        let (sender, receiver) = mpsc::channel();
        let watched_root = root.clone();
        let runtime = super::super::Runtime::start_revisions_with_preview(
            index.clone(),
            Settings {
                roots: vec![root.clone()],
                ntfs_mft: false,
                resumable_initial_walk: true,
                reconcile_interval: Duration::from_millis(200),
                observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
                ..Settings::default()
            },
            handle,
            |_| Ok(()),
            move |status| {
                if !status.active && status.path == watched_root {
                    let _ = sender.send(status.error);
                }
            },
            |_| {},
        )
        .unwrap();
        let first_error = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("first failed scan")
            .expect("scan should report the failure");
        assert!(
            first_error.contains("remain incomplete")
                && first_error.contains("blocked")
                && first_error.contains("PermissionDenied"),
            "{first_error}"
        );
        let first = index.read().unwrap().watermark();
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &blocked)
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        assert!(
            receiver
                .recv_timeout(Duration::from_secs(10))
                .expect("failed scan retry")
                .is_some()
        );
        assert_eq!(index.read().unwrap().watermark(), first);
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &blocked.join("retained.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o700)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("recovered scan")
            .is_some()
        {}
        let read = index.read().unwrap();
        assert!(!read.by_path(&root, &blocked).unwrap().unwrap().entry.stale);
        assert!(
            !read
                .by_path(&root, &blocked.join("retained.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
        drop(read);
        drop(runtime);
    }

    #[cfg(unix)]
    #[test]
    fn failed_subtree_refresh_preserves_stale_unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads the process identity.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let blocked = root.join("blocked");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("retained.txt"), b"retained").unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let blocked = root.join("blocked");
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[scan]).unwrap();
        let revision = index.read().unwrap().root_revision(&root).unwrap();
        index
            .commit_revision(&[Update::changes(
                root.clone(),
                revision,
                vec![Change::MarkStale {
                    path: blocked.clone(),
                    at: SystemTime::now(),
                }],
            )])
            .unwrap();
        let blocked_id = index
            .read()
            .unwrap()
            .by_path(&root, &blocked)
            .unwrap()
            .unwrap()
            .entry
            .id;
        struct Restore(PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
            }
        }
        let _restore = Restore(blocked.clone());
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o0)).unwrap();
        let refresh = index
            .prepare_scan(&root, Some(blocked_id), 1, |_| ControlFlow::Continue(()))
            .unwrap();
        index.commit_revision(&[refresh]).unwrap();
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &blocked).unwrap().unwrap().entry.stale);
        assert!(
            read.by_path(&root, &blocked.join("retained.txt"))
                .unwrap()
                .unwrap()
                .entry
                .stale
        );
    }

    fn test_progress(root: &Path) -> Progress {
        Progress {
            root: root.to_path_buf(),
            path: root.to_path_buf(),
            active: true,
            committing: false,
            observed: 0,
            issues: 0,
            last_completed: None,
            error: None,
            issue_examples: None,
            catch_up: false,
            loading: None,
            fallback_reason: None,
            provider: None,
        }
    }

    #[test]
    fn driver_resumes_mock_scan_after_interrupt_and_cleans_up_only_on_completion() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };

        struct MockState {
            cursor: usize,
            executed_steps: Vec<usize>,
            cleaned_up: bool,
        }
        struct MockScan {
            state: Arc<Mutex<MockState>>,
            batches: Vec<Vec<Change>>,
            root_object: ObjectId,
            started_at: SystemTime,
            stop_after_step: Option<(usize, Arc<AtomicBool>)>,
        }
        impl ResumableInitialScan for MockScan {
            fn provider(&self) -> Option<&'static str> {
                Some("mock-resumable")
            }

            fn step(&mut self, ctx: &mut StepContext<'_>) -> Result<StepStatus, Error> {
                let cursor = self.state.lock().unwrap().cursor;
                if cursor >= self.batches.len() {
                    return Ok(StepStatus::Complete(InitialCompletion::External {
                        root_object: self.root_object,
                        started_at: self.started_at,
                        finished_at: SystemTime::now(),
                        issues: Vec::new(),
                    }));
                }
                self.state.lock().unwrap().executed_steps.push(cursor);
                let changes = self.batches[cursor].clone();
                ctx.status_mut().observed += changes.len() as u64;
                ctx.commit(changes)?;
                self.state.lock().unwrap().cursor = cursor + 1;
                if let Some((target, stop)) = &self.stop_after_step
                    && cursor == *target
                {
                    stop.store(true, Ordering::Release);
                }
                Ok(StepStatus::Continue)
            }

            fn cleanup(&mut self) -> Result<(), Error> {
                self.state.lock().unwrap().cleaned_up = true;
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let file_a = root.join("a.txt");
        let file_b = root.join("b.txt");
        std::fs::write(&file_a, b"alpha").unwrap();
        std::fs::write(&file_b, b"beta").unwrap();

        let root = dunce::canonicalize(&root).unwrap();
        let file_a = root.join("a.txt");
        let file_b = root.join("b.txt");
        let (root_obs, _) = observe_file(&root).unwrap();
        let (a_obs, _) = observe_file(&file_a).unwrap();
        let (b_obs, _) = observe_file(&file_b).unwrap();
        let root_object = root_obs.object.unwrap();
        let started_at = SystemTime::now();

        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let batches = vec![
            vec![
                Change::Put {
                    observation: root_obs,
                    coverage: Coverage::Partial,
                },
                Change::Put {
                    observation: a_obs,
                    coverage: Coverage::Complete,
                },
            ],
            vec![Change::Put {
                observation: b_obs,
                coverage: Coverage::Complete,
            }],
        ];
        let state = Arc::new(Mutex::new(MockState {
            cursor: 0,
            executed_steps: Vec::new(),
            cleaned_up: false,
        }));
        let settings = Settings {
            roots: vec![root.clone()],
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);

        // First run: interrupt right after batch 0 commits.
        let handle1 = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let checkpoint1 = index.initial_scan(&root, Some(root_object)).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = test_progress(&root);
            let mut ctx = StepContext::new(
                &index,
                &root,
                (&handle1.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
            )
            .unwrap();
            let mut scan = MockScan {
                state: Arc::clone(&state),
                batches: batches.clone(),
                root_object,
                started_at,
                stop_after_step: Some((0, Arc::clone(&handle1.0.stop))),
            };
            let error = drive_resumable_scan(&mut scan, &mut ctx).unwrap_err();
            drop(ctx);
            assert!(
                matches!(error, Error::Scan(ref io_err) if io_err.kind() == io::ErrorKind::Interrupted),
                "{error:?}"
            );
            assert_eq!(status.provider, Some("mock-resumable"));
            drop(sender);
        });
        assert!(!state.lock().unwrap().cleaned_up);
        assert_eq!(state.lock().unwrap().cursor, 1);
        assert!(!checkpoint1.is_complete().unwrap());
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file_a)
                .unwrap()
                .is_some()
        );
        assert!(
            index
                .read()
                .unwrap()
                .by_path(&root, &file_b)
                .unwrap()
                .is_none()
        );
        assert!(
            index
                .read()
                .unwrap()
                .completed_scan(&root)
                .unwrap()
                .is_none()
        );
        drop(checkpoint1);

        // Second run: restart resumes at cursor 1 without re-running batch 0, commits batch 1, finalizes, and cleans up.
        let handle2 = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let checkpoint2 = index.initial_scan(&root, Some(root_object)).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = test_progress(&root);
            let mut ctx = StepContext::new(
                &index,
                &root,
                (&handle2.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
            )
            .unwrap();
            let mut scan = MockScan {
                state: Arc::clone(&state),
                batches,
                root_object,
                started_at,
                stop_after_step: None,
            };
            assert!(drive_resumable_scan(&mut scan, &mut ctx).unwrap());
            drop(ctx);
            drop(sender);
        });
        assert!(state.lock().unwrap().cleaned_up);
        assert_eq!(state.lock().unwrap().executed_steps, vec![0, 1]);
        assert!(checkpoint2.is_complete().unwrap());
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &file_a).unwrap().is_some());
        assert!(read.by_path(&root, &file_b).unwrap().is_some());
        assert!(read.completed_scan(&root).unwrap().is_some());
    }

    #[test]
    fn driver_retains_checkpoint_when_finalization_fails() {
        struct BadFinalizeScan {
            root_obs: Option<Observation>,
            wrong_object: ObjectId,
            cleaned_up: bool,
        }
        impl ResumableInitialScan for BadFinalizeScan {
            fn step(&mut self, ctx: &mut StepContext<'_>) -> Result<StepStatus, Error> {
                if let Some(root_obs) = self.root_obs.take() {
                    ctx.commit(vec![Change::Put {
                        observation: root_obs,
                        coverage: Coverage::Partial,
                    }])?;
                    return Ok(StepStatus::Continue);
                }
                let now = SystemTime::now();
                Ok(StepStatus::Complete(InitialCompletion::External {
                    root_object: self.wrong_object,
                    started_at: now,
                    finished_at: now,
                    issues: Vec::new(),
                }))
            }

            fn cleanup(&mut self) -> Result<(), Error> {
                self.cleaned_up = true;
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(&root).unwrap();
        let (root_obs, _) = observe_file(&root).unwrap();
        let root_object = root_obs.object.unwrap();
        let wrong_object = ObjectId {
            volume: root_object.volume,
            file: root_object.file ^ 1,
        };
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let checkpoint = index.initial_scan(&root, Some(root_object)).unwrap();
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let settings = Settings {
            roots: vec![root.clone()],
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        let mut scan = BadFinalizeScan {
            root_obs: Some(root_obs),
            wrong_object,
            cleaned_up: false,
        };
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = test_progress(&root);
            let mut ctx = StepContext::new(
                &index,
                &root,
                (&handle.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
            )
            .unwrap();
            assert!(drive_resumable_scan(&mut scan, &mut ctx).is_err());
            drop(ctx);
            drop(sender);
        });
        assert!(!scan.cleaned_up);
        assert!(!checkpoint.is_complete().unwrap());
    }

    #[test]
    fn mft_initial_scan_commits_before_ack_resumes_after_interrupt_and_cleans_up_on_completion() {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };

        struct FakeMftState {
            stage: usize,
            acked_cursors: Vec<i64>,
            cleaned_up: bool,
            acked_after_commit: bool,
        }
        struct FakeMftSource {
            state: Arc<Mutex<FakeMftState>>,
            index: Index,
            root: PathBuf,
            root_object: ObjectId,
            root_obs: Observation,
            file_a: Observation,
            file_b: Observation,
            started_at: SystemTime,
            stop_after_ack: Option<(i64, Arc<AtomicBool>)>,
        }
        impl MftSource for FakeMftSource {
            fn step(&mut self, cancel: &dyn Fn() -> bool) -> io::Result<MftSourceStep> {
                if cancel() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "NTFS scan cancelled",
                    ));
                }
                let stage = self.state.lock().unwrap().stage;
                match stage {
                    0 => {
                        self.state.lock().unwrap().stage = 1;
                        Ok(MftSourceStep::Progress(MftSourceProgress {
                            processed: 50,
                            total: 100,
                        }))
                    }
                    1 => Ok(MftSourceStep::Batch {
                        entries: vec![
                            MftSourceEntry {
                                observation: self.root_obs.clone(),
                                coverage: Coverage::Partial,
                            },
                            MftSourceEntry {
                                observation: self.file_a.clone(),
                                coverage: Coverage::Complete,
                            },
                        ],
                        cursor: 1,
                        progress: MftSourceProgress {
                            processed: 80,
                            total: 100,
                        },
                    }),
                    2 => Ok(MftSourceStep::Batch {
                        entries: vec![MftSourceEntry {
                            observation: self.file_b.clone(),
                            coverage: Coverage::Complete,
                        }],
                        cursor: 2,
                        progress: MftSourceProgress {
                            processed: 100,
                            total: 100,
                        },
                    }),
                    _ => Ok(MftSourceStep::Complete(MftSourceCompletion {
                        root_object: self.root_object,
                        started_at: self.started_at,
                        finished_at: SystemTime::now(),
                        issues: vec![
                            crate::snapshot::ScanIssue {
                                path: self.root.clone(),
                                kind: io::ErrorKind::Other,
                                message: "1 record changed during live scan".into(),
                            },
                            crate::snapshot::ScanIssue {
                                path: self.root.clone(),
                                kind: io::ErrorKind::Unsupported,
                                message: crate::scan::UNFENCED_NTFS_ISSUE.into(),
                            },
                        ],
                    })),
                }
            }

            fn ack_emitted(&mut self, cursor: i64) -> io::Result<()> {
                let target_path = if cursor == 1 {
                    &self.file_a.path
                } else {
                    &self.file_b.path
                };
                let committed = self
                    .index
                    .read()
                    .unwrap()
                    .by_path(&self.root, target_path)
                    .unwrap()
                    .is_some();
                let mut state = self.state.lock().unwrap();
                state.acked_after_commit &= committed;
                state.acked_cursors.push(cursor);
                state.stage += 1;
                if let Some((target, stop)) = &self.stop_after_ack
                    && cursor == *target
                {
                    stop.store(true, Ordering::Release);
                }
                Ok(())
            }

            fn cleanup(self) -> io::Result<()> {
                self.state.lock().unwrap().cleaned_up = true;
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), b"alpha").unwrap();
        std::fs::write(root.join("b.txt"), b"beta").unwrap();
        let root = dunce::canonicalize(&root).unwrap();
        let (root_obs, _) = observe_file(&root).unwrap();
        let (file_a, _) = observe_file(&root.join("a.txt")).unwrap();
        let (file_b, _) = observe_file(&root.join("b.txt")).unwrap();
        let root_object = root_obs.object.unwrap();
        let started_at = SystemTime::now();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let state = Arc::new(Mutex::new(FakeMftState {
            stage: 0,
            acked_cursors: Vec::new(),
            cleaned_up: false,
            acked_after_commit: true,
        }));
        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: true,
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);

        // Run 1: interrupt after batch 1 is committed & acked.
        let handle1 = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = test_progress(&root);
            let err = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle1.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| {
                    Ok(FakeMftSource {
                        state: Arc::clone(&state),
                        index: index.clone(),
                        root: root.clone(),
                        root_object,
                        root_obs: root_obs.clone(),
                        file_a: file_a.clone(),
                        file_b: file_b.clone(),
                        started_at,
                        stop_after_ack: Some((1, Arc::clone(&handle1.0.stop))),
                    })
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Scan(ref io_err) if io_err.kind() == io::ErrorKind::Interrupted)
            );
            assert_eq!(status.provider, Some("ntfs-mft"));
            assert_eq!(
                status.loading,
                Some(crate::loading::LoadingProgress {
                    kind: crate::loading::LoadingKind::Mft,
                    completed: 80,
                    total: Some(100),
                })
            );
            drop(sender);
        });
        assert!(!state.lock().unwrap().cleaned_up);
        assert_eq!(state.lock().unwrap().acked_cursors, vec![1]);

        // Run 2: resumes at stage 2 (batch 2), finalizes, and cleans up.
        let handle2 = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });
            let mut status = test_progress(&root);
            let completed = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle2.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| {
                    Ok(FakeMftSource {
                        state: Arc::clone(&state),
                        index: index.clone(),
                        root: root.clone(),
                        root_object,
                        root_obs: root_obs.clone(),
                        file_a: file_a.clone(),
                        file_b: file_b.clone(),
                        started_at,
                        stop_after_ack: None,
                    })
                },
            )
            .unwrap();
            assert!(completed);
            assert_eq!(status.provider, Some("ntfs-mft"));
            // UNFENCED_NTFS_ISSUE is recorded in roots.scan without inflating status.issues.
            assert_eq!(status.issues, 1);

            // Run 3: already completed initial scan returns Ok(false).
            let again = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle2.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| -> io::Result<crate::scan::ResumableMftScan> {
                    panic!("completed initial scan should not reopen MFT")
                },
            )
            .unwrap();
            assert!(!again);
            drop(sender);
        });
        assert!(state.lock().unwrap().cleaned_up);
        assert!(state.lock().unwrap().acked_after_commit);
        assert_eq!(state.lock().unwrap().acked_cursors, vec![1, 2]);
        let read = index.read().unwrap();
        assert!(read.by_path(&root, &file_a.path).unwrap().is_some());
        assert!(read.by_path(&root, &file_b.path).unwrap().is_some());
        let report = read.completed_scan(&root).unwrap().unwrap();
        assert_eq!(report.issues.len(), 2);
    }

    #[test]
    fn mft_open_fallback_falls_back_to_resumable_walk_with_reason() {
        for (kind, expected_reason) in [
            (
                io::ErrorKind::PermissionDenied,
                "raw volume access was denied",
            ),
            (
                io::ErrorKind::Unsupported,
                "volume or capability is unsupported",
            ),
            (io::ErrorKind::Other, "MFT access or validation failed"),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join("hello.txt"), b"world").unwrap();
            let handle = super::super::RefreshHandle::new(vec![root]).unwrap();
            let root = handle.roots()[0].clone();
            let root_object = observe_file(&root).unwrap().0.object;
            let index = Index::open(temp.path().join("index.sqlite")).unwrap();
            let settings = Settings {
                roots: vec![root.clone()],
                ntfs_mft: true,
                resumable_initial_walk: true,
                observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
                ..Settings::default()
            };
            let pacer = Pacer::new(settings.observations_per_second);
            let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
            std::thread::scope(|scope| {
                let writer_index = &index;
                scope.spawn(move || {
                    while let Ok(mut request) = receiver.recv() {
                        let result = writer_index
                            .read()
                            .and_then(|read| read.root_revision(&request.root))
                            .and_then(|revision| {
                                writer_index.commit_revision(&[request.update(revision)])
                            })
                            .map(|_| ())
                            .map_err(|error| error.to_string());
                        request.reply.send(result).unwrap();
                    }
                });
                let mut status = test_progress(&root);
                let completed = run_with_providers(
                    (&index, &root, root_object),
                    (&handle.0, &pacer, &pacer, &sender, &settings),
                    &mut status,
                    &|_| {},
                    (&|_| {}, false, &|| false),
                    true,
                    &observe_file,
                    &|_, _| -> io::Result<crate::scan::ResumableMftScan> {
                        Err(io::Error::new(kind, "mft unavailable"))
                    },
                )
                .unwrap();
                assert!(completed);
                assert_eq!(status.fallback_reason, Some(expected_reason));
                assert_eq!(status.provider, Some("walk"));
                drop(sender);
            });
            let read = index.read().unwrap();
            assert!(
                read.by_path(&root, &root.join("hello.txt"))
                    .unwrap()
                    .is_some()
            );
            assert!(read.completed_scan(&root).unwrap().is_some());
        }
    }

    #[test]
    fn crash_after_final_commit_cleans_up_completed_mft_checkpoint_on_restart() {
        use crate::index::mft_staging::{
            MftCheckpoint, MftCheckpointIdentity, RecordChunk, StagedBaseRecord,
        };

        struct CrashAfterCommitMftSource {
            root_obs: Observation,
            root_object: ObjectId,
            started_at: SystemTime,
            emitted_root: bool,
            checkpoint: Option<MftCheckpoint>,
        }

        impl MftSource for CrashAfterCommitMftSource {
            fn step(&mut self, _cancel: &dyn Fn() -> bool) -> io::Result<MftSourceStep> {
                if !self.emitted_root {
                    self.emitted_root = true;
                    return Ok(MftSourceStep::Batch {
                        entries: vec![MftSourceEntry {
                            observation: self.root_obs.clone(),
                            coverage: Coverage::Partial,
                        }],
                        cursor: 0,
                        progress: MftSourceProgress {
                            processed: 100,
                            total: 100,
                        },
                    });
                }
                Ok(MftSourceStep::Complete(MftSourceCompletion {
                    root_object: self.root_object,
                    started_at: self.started_at,
                    finished_at: SystemTime::now(),
                    issues: Vec::new(),
                }))
            }

            fn ack_emitted(&mut self, _cursor: i64) -> io::Result<()> {
                Ok(())
            }

            fn cleanup(mut self) -> io::Result<()> {
                // Simulate process death right after final commit, before checkpoint deletion.
                let _ = self.checkpoint.take();
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "simulated crash before checkpoint cleanup",
                ))
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let other_root = temp.path().join("other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other_root).unwrap();
        let root = dunce::canonicalize(&root).unwrap();
        let other_root = dunce::canonicalize(&other_root).unwrap();
        let (root_obs, _) = observe_file(&root).unwrap();
        let (other_obs, _) = observe_file(&other_root).unwrap();
        let root_object = root_obs.object.unwrap();
        let other_object = other_obs.object.unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let checkpoint_dir =
            crate::index::initial_scan::lease_directory(index.database_path()).unwrap();

        // Real MFT checkpoint in MftScanPhase::Complete for the finalizing root.
        let mut completed_cp = MftCheckpoint::open_or_create(
            &checkpoint_dir,
            MftCheckpointIdentity {
                root: root.clone(),
                root_object,
                volume_serial: root_object.volume,
                total_records: 32,
            },
        )
        .unwrap();
        completed_cp
            .commit_record_chunk(&RecordChunk {
                bases: vec![StagedBaseRecord {
                    number: 5,
                    reference: 5,
                    directory: true,
                    reparse: false,
                    has_unnamed_data: false,
                    names_complete: true,
                    observation: root_obs.clone(),
                    links: Vec::new(),
                }],
                extensions: Vec::new(),
                next_record: 32,
                unaccounted_delta: 0,
                unknown_bitmap_delta: 0,
                incomplete_flag: false,
            })
            .unwrap();
        completed_cp
            .stitch_extensions_chunk(8, 5, Some(5), &|| false)
            .unwrap();
        completed_cp.expand_paths_chunk(8, 5, &|| false).unwrap();
        while let Some((_, cursor)) = completed_cp.read_emit_batch(8, &root_obs).unwrap() {
            completed_cp.ack_emitted(cursor).unwrap();
        }
        completed_cp.mark_complete().unwrap();
        let completed_path = completed_cp.path().to_path_buf();

        // Unfinished MFT checkpoint for another root in the same checkpoint directory.
        let unfinished_cp = MftCheckpoint::open_or_create(
            &checkpoint_dir,
            MftCheckpointIdentity {
                root: other_root.clone(),
                root_object: other_object,
                volume_serial: other_object.volume,
                total_records: 32,
            },
        )
        .unwrap();
        let unfinished_path = unfinished_cp.path().to_path_buf();
        drop(unfinished_cp);

        let settings = Settings {
            roots: vec![root.clone()],
            ntfs_mft: true,
            resumable_initial_walk: true,
            observations_per_second: std::num::NonZeroU32::new(100_000).unwrap(),
            ..Settings::default()
        };
        let pacer = Pacer::new(settings.observations_per_second);
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        let (sender, receiver) = mpsc::sync_channel::<CommitRequest>(2);
        let completed_cp = std::sync::Mutex::new(Some(completed_cp));
        std::thread::scope(|scope| {
            let writer_index = &index;
            scope.spawn(move || {
                while let Ok(mut request) = receiver.recv() {
                    let result = writer_index
                        .read()
                        .and_then(|read| read.root_revision(&request.root))
                        .and_then(|revision| {
                            writer_index.commit_revision(&[request.update(revision)])
                        })
                        .map(|_| ())
                        .map_err(|error| error.to_string());
                    request.reply.send(result).unwrap();
                }
            });

            // Run 1: final commit succeeds, simulated crash leaves completed MFT checkpoint behind.
            let mut status = test_progress(&root);
            let err = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| {
                    Ok(CrashAfterCommitMftSource {
                        root_obs: root_obs.clone(),
                        root_object,
                        started_at: SystemTime::now(),
                        emitted_root: false,
                        checkpoint: completed_cp.lock().unwrap().take(),
                    })
                },
            )
            .unwrap_err();
            assert!(
                matches!(err, Error::Scan(ref io_err) if io_err.kind() == io::ErrorKind::Interrupted)
            );
            assert!(completed_path.exists());
            assert!(unfinished_path.exists());
            assert!(
                index
                    .initial_scan(&root, Some(root_object))
                    .unwrap()
                    .is_complete()
                    .unwrap()
            );

            // Run 2 (restart): sees is_complete(), cleans up completed checkpoint, preserves unfinished.
            let restarted = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| -> io::Result<crate::scan::ResumableMftScan> {
                    panic!("completed initial scan should not reopen MFT")
                },
            )
            .unwrap();
            assert!(!restarted);
            assert!(!completed_path.exists());
            assert!(unfinished_path.exists());

            // Run 3: idempotent when checkpoint is already gone.
            let again = run_with_providers(
                (&index, &root, Some(root_object)),
                (&handle.0, &pacer, &pacer, &sender, &settings),
                &mut status,
                &|_| {},
                (&|_| {}, false, &|| false),
                true,
                &observe_file,
                &|_, _| -> io::Result<crate::scan::ResumableMftScan> {
                    panic!("completed initial scan should not reopen MFT")
                },
            )
            .unwrap();
            assert!(!again);
            assert!(unfinished_path.exists());
            drop(sender);
        });
    }
}
