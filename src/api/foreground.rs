use std::{
    collections::BTreeSet,
    io,
    num::NonZeroUsize,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use super::{Api, Progress, ReconcileCompletion, Refresh, RefreshPhase, RefreshReply};
use crate::{
    daemon::QUEUE_WAIT,
    index::{self, Index, RevisionIndexWriter, Submission},
    operation_metrics::{Count, InFlight},
    scan::ScanEvent,
    telemetry::{self, Context, KeyValue, Outcome},
};

const WAIT: Duration = Duration::from_millis(100);
static ACTIVE: InFlight = InFlight::new("zdirstat.server.refresh.active", "{job}");
static OBSERVATIONS: Count = Count::new("zdirstat.server.refresh.observations", "{observation}");
static REFRESH_REQUESTS: Count = Count::new("zdirstat.server.refresh.requests", "{request}");

/// Foreground on-demand scans. The managed runtime implements the same refresh
/// boundary with watchers, reconciliation and service-owned scheduling.
pub struct Foreground {
    roots: BTreeSet<PathBuf>,
    pending: Mutex<BTreeSet<PathBuf>>,
    requests: mpsc::SyncSender<Request>,
    stop: Arc<AtomicBool>,
}

struct Request {
    root: PathBuf,
    queued_at: Instant,
    parent: Context,
    path: Option<PathBuf>,
    completion: Option<ReconcileCompletion>,
}

impl Foreground {
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> (Arc<Self>, ForegroundWorker) {
        let (requests, queue) = mpsc::sync_channel(32);
        let runtime = Arc::new(Self {
            roots: roots.into_iter().collect(),
            pending: Mutex::new(BTreeSet::new()),
            requests,
            stop: Arc::new(AtomicBool::new(false)),
        });
        (runtime.clone(), ForegroundWorker { runtime, queue })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Refresh for Foreground {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.iter().cloned().collect()
    }

    fn request(&self, root: &Path) -> RefreshReply {
        self.enqueue(root, None, None)
    }

    fn reconcile_path(&self, root: &Path, path: &Path, completion: ReconcileCompletion) -> bool {
        super::mutation_path_in_scope(root, path)
            && self.enqueue(root, Some(path.into()), Some(completion)) == RefreshReply::Queued
    }

    fn reconcile(&self, root: &Path, completion: ReconcileCompletion) -> bool {
        self.enqueue(root, None, Some(completion)) == RefreshReply::Queued
    }
}

impl Foreground {
    fn enqueue(
        &self,
        root: &Path,
        path: Option<PathBuf>,
        completion: Option<ReconcileCompletion>,
    ) -> RefreshReply {
        if self.stop.load(Ordering::Relaxed) || !self.roots.contains(root) {
            REFRESH_REQUESTS.add(1, &[KeyValue::new("refresh.disposition", "busy")]);
            return RefreshReply::Busy;
        }
        let mut pending = self.pending.lock().expect("refresh queue mutex");
        if pending.contains(root) {
            REFRESH_REQUESTS.add(1, &[KeyValue::new("refresh.disposition", "coalesced")]);
            return RefreshReply::AlreadyPending;
        }
        let request = Request {
            root: root.into(),
            queued_at: Instant::now(),
            parent: Context::current(),
            path,
            completion,
        };
        if self.requests.try_send(request).is_err() {
            REFRESH_REQUESTS.add(1, &[KeyValue::new("refresh.disposition", "busy")]);
            return RefreshReply::Busy;
        }
        pending.insert(root.into());
        REFRESH_REQUESTS.add(1, &[KeyValue::new("refresh.disposition", "queued")]);
        RefreshReply::Queued
    }
}

pub struct ForegroundWorker {
    runtime: Arc<Foreground>,
    queue: mpsc::Receiver<Request>,
}

impl ForegroundWorker {
    fn drive_writer(
        &self,
        writer: &mut RevisionIndexWriter,
        api: &Api,
        activity: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) -> crate::index::WriterResult<super::PublishError> {
        writer.drive_with_activity(
            Instant::now,
            |commits| api.publish_revisions(commits),
            Some(Arc::clone(&self.runtime.stop)),
            activity,
        )
    }

    pub fn run(self, index: Index, api: Api) {
        let one = NonZeroUsize::MIN;
        let mut writer = RevisionIndexWriter::new(index.clone(), one, one);
        while !self.runtime.stop.load(Ordering::Relaxed) {
            let Request {
                root,
                queued_at,
                parent,
                path,
                completion,
            } = match self.queue.recv_timeout(WAIT) {
                Ok(request) => request,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            QUEUE_WAIT.record(
                queued_at.elapsed().as_secs_f64(),
                &[
                    KeyValue::new("refresh.runtime", "foreground"),
                    KeyValue::new("refresh.class", "requested"),
                ],
            );
            let _active = ACTIVE.enter();
            let operation = telemetry::operation_with_parent("server.refresh", &parent);
            let attached = operation.attach();
            let result = self.refresh(&index, &mut writer, &api, &root, path.as_deref());
            drop(attached);
            operation.finish(match &result {
                Ok(()) => Outcome::Success,
                Err(index::Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted => {
                    Outcome::Cancelled
                }
                Err(_) => Outcome::Error,
            });
            self.runtime
                .pending
                .lock()
                .expect("refresh queue mutex")
                .remove(&root);
            if let Some(completion) = completion {
                let _ = completion.send(result.as_ref().map(|_| ()).map_err(ToString::to_string));
            }
            if let Err(error) = result {
                eprintln!("zdirstat refresh {root:?}: {error}");
            }
        }
    }

    fn refresh(
        &self,
        index: &Index,
        writer: &mut RevisionIndexWriter,
        api: &Api,
        root: &Path,
        path: Option<&Path>,
    ) -> Result<(), index::Error> {
        let mut progress = Progress {
            root: root.into(),
            phase: RefreshPhase::Scanning,
            observed: 0,
            issues: 0,
            message: None,
            loading: None,
        };
        let result = self.scan(index, writer, api, &mut progress, path);
        progress.phase = if result.is_ok() {
            RefreshPhase::Complete
        } else {
            RefreshPhase::Failed
        };
        if let Err(error) = &result {
            progress.message = Some(error.to_string());
        }
        OBSERVATIONS.add(
            progress.observed,
            &[KeyValue::new("observation.kind", "observed")],
        );
        OBSERVATIONS.add(
            progress.issues,
            &[KeyValue::new("observation.kind", "issue")],
        );
        api.progress(progress);
        result
    }

    fn scan(
        &self,
        index: &Index,
        writer: &mut RevisionIndexWriter,
        api: &Api,
        progress: &mut Progress,
        path: Option<&Path>,
    ) -> Result<(), index::Error> {
        api.progress(progress.clone());
        if std::fs::canonicalize(&progress.root)? != progress.root {
            return Err(index::Error::Invalid(
                "configured refresh root no longer resolves to its original path",
            ));
        }
        let mut last_report = Instant::now();
        let mut counts = crate::loading::ScanCounts::default();
        let mut fallback_reason = None;
        let root = progress.root.clone();
        let mut subtree = None;
        if let Some(path) = path {
            let read = index.read()?;
            for parent in path
                .ancestors()
                .skip(1)
                .take_while(|parent| *parent != root)
            {
                if let Some(entry) = read.by_path(&root, parent)?
                    && entry.entry.kind == crate::snapshot::EntryKind::Directory
                {
                    subtree = Some(entry.entry.id);
                    break;
                }
            }
        }
        let update = index.prepare_scan(&root, subtree, 1, |event| {
            if self.runtime.stop.load(Ordering::Relaxed) {
                return ControlFlow::Break(());
            }
            if let Some(loading) = counts.observe(&event) {
                progress.loading = Some(loading);
            }
            match event {
                ScanEvent::Observed(_) => progress.observed += 1,
                ScanEvent::Issue(_) => progress.issues += 1,
                ScanEvent::FallbackReason(reason) => {
                    fallback_reason = Some(reason);
                    progress.message = Some(format!("NTFS MFT fallback: {reason}"));
                    api.progress(progress.clone());
                }
                ScanEvent::ProviderStarting(provider) | ScanEvent::Provider(provider) => {
                    progress.message = Some(match fallback_reason {
                        Some(reason) => format!("Scanner: {provider}; NTFS MFT fallback: {reason}"),
                        None => format!("Scanner: {provider}"),
                    });
                    api.progress(progress.clone());
                }
                _ => {}
            }
            if last_report.elapsed() >= WAIT {
                api.progress(progress.clone());
                last_report = Instant::now();
            }
            ControlFlow::Continue(())
        })?;
        progress.phase = RefreshPhase::Committing;
        api.progress(progress.clone());
        writer
            .try_push(Submission { ticket: 0, update }, Instant::now())
            .map_err(|_| index::Error::Invalid("foreground writer already has a pending update"))?;

        // The shared scheduler opens the first collection window, then publishes
        // after the durable write without a second full collection window.
        while let Some(deadline) = writer.next_deadline() {
            thread::sleep(deadline.saturating_duration_since(Instant::now()));
            let activity = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let result = thread::scope(|scope| {
                let (stop, stopped) = mpsc::channel::<()>();
                let counter = activity.clone();
                let mut report = progress.clone();
                scope.spawn(move || {
                    let mut last = 0;
                    while matches!(
                        stopped.recv_timeout(Duration::from_millis(500)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ) {
                        let current = counter.load(Ordering::Relaxed);
                        if current != last {
                            last = current;
                            report.message = Some(format!("Database work: {current}"));
                            api.progress(report.clone());
                        }
                    }
                });
                let result = self.drive_writer(writer, api, Some(activity));
                let _ = stop.send(());
                result
            });
            if let Some(rejected) = result.rejected.into_iter().next() {
                return Err(rejected.error);
            }
            if let Some(Err(error)) = result.stages.commit {
                // The pipeline retains this failed batch. Drop just this writer
                // to abandon it and let the next refresh reconcile from the DB.
                *writer =
                    RevisionIndexWriter::new(index.clone(), NonZeroUsize::MIN, NonZeroUsize::MIN);
                return Err(error);
            }
            if let Some(Err(error)) = result.stages.publish {
                return Err(io::Error::other(error).into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopping_foreground_refresh_worker_cancels_uncommitted_revision() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("file"), b"fixture").unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let (foreground, worker) = Foreground::new([root.clone()]);
        let api = Api::new(index.clone(), foreground.clone()).unwrap();
        let mut writer =
            RevisionIndexWriter::new(index.clone(), NonZeroUsize::MIN, NonZeroUsize::MIN);
        let now = Instant::now();
        writer
            .try_push(Submission { ticket: 0, update }, now)
            .unwrap();
        foreground.stop();
        std::thread::sleep(crate::utils::batcher::MIN_BATCH_INTERVAL);
        let result = worker.drive_writer(&mut writer, &api, None);
        assert!(
            matches!(result.stages.commit, Some(Err(index::Error::Scan(error))) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(index.read().unwrap().watermark(), crate::index::Revision(0));
        assert!(index.read().unwrap().snapshot(&root).unwrap().is_none());
    }
}
