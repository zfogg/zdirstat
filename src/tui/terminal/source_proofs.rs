//! Bounded, nonblocking replay of mark-specific evidence for cleanup capture.
//!
//! The host owns the selection/revision fence and must cancel this coordinator
//! if the user changes the frozen selection, scope, or displayed revision.

#![allow(dead_code, reason = "Awaiting terminal multi-source review wiring")]

use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

use crate::{
    api::Client,
    cleanup::{FilesystemMark, IndexedMarks, IndexedScopeMarks},
    index::Revision,
    snapshot::{Entry, EntryId, ObjectId},
    tui::{paged_live::PagedFeed, paged_projection::MAX_TRACKED},
};

use super::saved_sources::{ReturnError, SavedSource, VerifiedMarkScope};

const MAX_SOURCES: usize = 16;

pub(super) struct ProofInput {
    saved: SavedSource,
    marks: Vec<FilesystemMark>,
    evidence: HashMap<PathBuf, (Revision, Entry)>,
    quarantined: HashSet<PathBuf>,
}

impl ProofInput {
    fn new(
        saved: &SavedSource,
        marks: &[FilesystemMark],
        evidence: &HashMap<PathBuf, (Revision, Entry)>,
        quarantined: &HashSet<PathBuf>,
    ) -> io::Result<Self> {
        if marks.is_empty() || marks.len() > MAX_TRACKED {
            return Err(io::Error::other("invalid number of source marks"));
        }
        let evidence = marks
            .iter()
            .filter_map(|mark| {
                evidence
                    .get(mark.path())
                    .map(|value| (mark.path().to_path_buf(), value.clone()))
            })
            .collect();
        let quarantined = marks
            .iter()
            .filter(|mark| quarantined.contains(mark.path()))
            .map(|mark| mark.path().to_path_buf())
            .collect();
        Ok(Self {
            saved: saved.proof_copy(),
            marks: marks.to_vec(),
            evidence,
            quarantined,
        })
    }
}

/// Enforces the aggregate budget before any per-source proof copy is made.
#[derive(Default)]
pub(super) struct ProofInputs {
    values: Vec<ProofInput>,
    roots: HashSet<(PathBuf, u64)>,
    marks: usize,
}

impl ProofInputs {
    pub fn add(
        &mut self,
        saved: &SavedSource,
        marks: &[FilesystemMark],
        evidence: &HashMap<PathBuf, (Revision, Entry)>,
        quarantined: &HashSet<PathBuf>,
    ) -> io::Result<()> {
        let root = &saved.frame.snapshot.root().path;
        let baseline = (root.clone(), saved.frame.page.watermark.0);
        let count = self
            .marks
            .checked_add(marks.len())
            .filter(|count| *count <= MAX_TRACKED)
            .ok_or_else(|| io::Error::other("too many marked paths"))?;
        if self.values.len() >= MAX_SOURCES || self.roots.contains(&baseline) {
            return Err(io::Error::other("too many or duplicate source baselines"));
        }
        let input = ProofInput::new(saved, marks, evidence, quarantined)?;
        self.roots.insert(baseline);
        self.marks = count;
        self.values.push(input);
        Ok(())
    }
}

struct SourceProof {
    saved: SavedSource,
    feed: PagedFeed,
    marks: Vec<FilesystemMark>,
    evidence: HashMap<PathBuf, (Revision, Entry)>,
    quarantined: HashSet<PathBuf>,
    ready: Option<VerifiedMarkScope>,
}

struct SourceProofs {
    target: Revision,
    deadline: Instant,
    sources: Vec<SourceProof>,
}

impl SourceProofs {
    pub fn start(
        client: &Client,
        inputs: Vec<ProofInput>,
        target: Revision,
        interval: Duration,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        if inputs.is_empty()
            || inputs.len() > MAX_SOURCES
            || inputs.iter().map(|input| input.marks.len()).sum::<usize>() > MAX_TRACKED
        {
            return Err(io::Error::other("too many or no source marks"));
        }
        let mut roots = HashSet::new();
        if inputs.iter().any(|input| {
            input.marks.is_empty()
                || !roots.insert((
                    input.saved.frame.snapshot.root().path.clone(),
                    input.saved.frame.page.watermark.0,
                ))
                || input.saved.frame.page.watermark > target
        }) {
            return Err(io::Error::other("source baseline is invalid"));
        }
        let mut sources = Vec::with_capacity(inputs.len());
        for mut input in inputs {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "source proof cancelled",
                ));
            }
            let feed = PagedFeed::start_with_canonical(
                client.clone(),
                input.saved.frame.request.clone(),
                None,
                interval,
            )?;
            if input.saved.offer(&feed).is_err() {
                return Err(io::Error::other("source evidence is unavailable"));
            }
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "source proof cancelled",
                ));
            }
            sources.push(SourceProof {
                saved: input.saved,
                feed,
                marks: input.marks,
                evidence: input.evidence,
                quarantined: input.quarantined,
                ready: None,
            });
        }
        Ok(Self {
            target,
            deadline: Instant::now() + timeout,
            sources,
        })
    }

    /// Poll from the existing event loop. No worker result is accepted until
    /// every source has replayed to the same frozen revision.
    pub fn poll(&mut self) -> Result<Option<Vec<VerifiedMarkScope>>, ReturnError> {
        if Instant::now() >= self.deadline {
            return Err(ReturnError::Missing);
        }
        for source in &mut self.sources {
            source.feed.poll_stage();
            let view = source.feed.view.borrow_and_update().clone();
            if !view.identity_changes.is_empty() {
                return Err(ReturnError::UnresolvedMarks);
            }
            if let Some(revision) = view.transition_revision {
                source
                    .feed
                    .acknowledge_identities(revision, view.transition_epoch);
            }
            if view.observed.is_some_and(|revision| revision > self.target) {
                return Err(ReturnError::Missing);
            }
            if source.ready.is_some() {
                continue;
            }
            if view.observed != Some(self.target) || !source.feed.interest_ready(&view) {
                continue;
            }
            source.ready = Some(source.saved.verify_marks_at(
                &source.feed,
                &view,
                self.target,
                &source.marks,
                &source.evidence,
                &source.quarantined,
            )?);
        }
        if self.sources.iter().any(|source| source.ready.is_none()) {
            return Ok(None);
        }
        Ok(Some(
            self.sources
                .iter_mut()
                .map(|source| source.ready.take().expect("all sources ready"))
                .collect(),
        ))
    }
}

/// The host increments generation on every filesystem, Docker, or Types mark
/// change. Both stream and displayed watermarks must still equal `revision`.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ProofFence {
    pub generation: u64,
    pub types_generation: Option<u64>,
    pub revision: Revision,
    pub source: PathBuf,
    pub source_object: Option<ObjectId>,
    pub browse: EntryId,
    pub browse_object: Option<ObjectId>,
}

pub(super) struct ProofWorker {
    fence: ProofFence,
    cancel: Arc<AtomicBool>,
    reply: Receiver<Result<Vec<IndexedScopeMarks>, String>>,
}

/// Admission remains occupied until all child feeds have stopped, even after
/// a caller cancels or drops its nonblocking handle.
#[derive(Clone, Default)]
pub(super) struct ProofAdmission {
    busy: Arc<AtomicBool>,
    #[cfg(test)]
    gate: Option<Arc<TestTeardownGate>>,
}

#[cfg(test)]
struct TestTeardownGate {
    started: mpsc::SyncSender<()>,
    entered: mpsc::SyncSender<()>,
    release: std::sync::Mutex<Receiver<()>>,
}

impl ProofAdmission {
    pub(super) fn acquire(&self) -> io::Result<AdmissionLease> {
        self.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| AdmissionLease(self.busy.clone()))
            .map_err(|_| io::Error::other("a source proof is still stopping"))
    }

    #[cfg(test)]
    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn with_teardown_gate() -> (Self, Receiver<()>, Receiver<()>, mpsc::SyncSender<()>) {
        let (started, start_rx) = mpsc::sync_channel(1);
        let (entered, enter_rx) = mpsc::sync_channel(1);
        let (release, release_rx) = mpsc::sync_channel(1);
        (
            Self {
                busy: Arc::new(AtomicBool::new(false)),
                gate: Some(Arc::new(TestTeardownGate {
                    started,
                    entered,
                    release: std::sync::Mutex::new(release_rx),
                })),
            },
            start_rx,
            enter_rx,
            release,
        )
    }

    #[cfg(test)]
    pub fn without_teardown_gate(&self) -> Self {
        Self {
            busy: self.busy.clone(),
            gate: None,
        }
    }
}

pub(super) struct AdmissionLease(Arc<AtomicBool>);

impl Drop for AdmissionLease {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ProofWorker {
    /// Feed startup, replay, and all joins happen on this worker, never in the
    /// terminal loop. Inputs must contain `SavedSource::proof_copy()` values.
    pub fn start(
        client: Client,
        inputs: ProofInputs,
        fence: ProofFence,
        admission: &ProofAdmission,
        directory: PathBuf,
        interval: Duration,
        timeout: Duration,
    ) -> io::Result<Self> {
        let lease = admission.acquire()?;
        let (send, reply) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = cancel.clone();
        let target = fence.revision;
        #[cfg(test)]
        let gate = admission.gate.clone();
        thread::Builder::new()
            .name("zdirstat-source-proofs".into())
            .spawn(move || {
                let _lease = lease;
                let result = match SourceProofs::start(
                    &client,
                    inputs.values,
                    target,
                    interval,
                    timeout,
                    &stopped,
                ) {
                    Ok(mut proofs) => {
                        #[cfg(test)]
                        if let Some(gate) = &gate {
                            let _ = gate.started.send(());
                        }
                        loop {
                            if stopped.load(Ordering::Acquire) {
                                #[cfg(test)]
                                if let Some(gate) = &gate {
                                    let _ = gate.entered.send(());
                                    let _ = gate
                                        .release
                                        .lock()
                                        .unwrap()
                                        .recv_timeout(Duration::from_secs(10));
                                }
                                break Err("source proof cancelled".into());
                            }
                            match proofs.poll() {
                                Ok(Some(scopes)) => {
                                    break stage_scopes(scopes, &directory, &stopped);
                                }
                                Ok(None) => thread::sleep(Duration::from_millis(10)),
                                Err(error) => {
                                    break Err(format!("source proof unavailable: {error:?}"));
                                }
                            }
                        }
                    }
                    Err(error) => Err(error.to_string()),
                };
                if !stopped.load(Ordering::Acquire) {
                    let _ = send.send(result);
                }
            })?;
        Ok(Self {
            fence,
            cancel,
            reply,
        })
    }

    pub fn poll(
        &self,
        current: &ProofFence,
        applied: Revision,
        received: Revision,
    ) -> io::Result<Option<Result<Vec<IndexedScopeMarks>, String>>> {
        if current != &self.fence
            || applied != self.fence.revision
            || received != self.fence.revision
        {
            self.cancel.store(true, Ordering::Release);
            return Err(io::Error::other("cleanup selection or revision changed"));
        }
        match self.reply.try_recv() {
            Ok(reply) => Ok(Some(reply)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("source proof worker stopped")),
        }
    }
}

fn stage_scopes(
    scopes: Vec<VerifiedMarkScope>,
    directory: &std::path::Path,
    cancelled: &AtomicBool,
) -> Result<Vec<IndexedScopeMarks>, String> {
    let mut staged = Vec::with_capacity(scopes.len());
    for scope in scopes {
        if cancelled.load(Ordering::Acquire) {
            return Err("source proof cancelled".into());
        }
        let mut marks = IndexedMarks::new(directory, &scope.root.path, scope.revision)
            .map_err(|error| error.to_string())?;
        for page in scope.marks.chunks(128) {
            if cancelled.load(Ordering::Acquire) {
                return Err("source proof cancelled".into());
            }
            marks
                .append_with_reasons(&scope.root.path, scope.revision, page)
                .map_err(|error| error.to_string())?;
        }
        staged.push(IndexedScopeMarks {
            root: scope.root,
            marks,
        });
    }
    Ok(staged)
}

impl Drop for ProofWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fence() -> ProofFence {
        ProofFence {
            generation: 4,
            types_generation: None,
            revision: Revision(8),
            source: PathBuf::from("/source"),
            source_object: None,
            browse: EntryId(3),
            browse_object: None,
        }
    }

    #[test]
    fn ready_result_is_rejected_after_generation_or_stream_advances() {
        for case in 0..4 {
            let (send, reply) = mpsc::channel();
            send.send(Ok(Vec::new())).unwrap();
            let cancel = Arc::new(AtomicBool::new(false));
            let worker = ProofWorker {
                fence: fence(),
                cancel: cancel.clone(),
                reply,
            };
            let mut current = fence();
            if case == 0 {
                current.generation += 1;
            }
            if case == 3 {
                current.types_generation = Some(1);
            }
            let applied = if case == 1 { Revision(9) } else { Revision(8) };
            let received = if case == 2 { Revision(9) } else { Revision(8) };
            assert!(worker.poll(&current, applied, received).is_err());
            assert!(cancel.load(Ordering::Acquire));
        }
    }

    #[test]
    fn cancelled_worker_retains_admission_until_teardown_finishes() {
        let admission = ProofAdmission::default();
        let lease = admission.acquire().unwrap();
        let (release, wait) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let thread = thread::spawn(move || {
            let _lease = lease;
            entered.send(()).unwrap();
            wait.recv().unwrap(); // Controlled stand-in for child-feed teardown.
        });
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        for _ in 0..100 {
            assert!(admission.acquire().is_err());
        }
        release.send(()).unwrap();
        thread.join().unwrap();
        assert!(admission.acquire().is_ok());
    }
}
