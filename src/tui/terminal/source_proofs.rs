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
    ready_epochs: Option<(u64, u64)>,
}

struct SourceProofs {
    target: Revision,
    deadline: Instant,
    sources: Vec<SourceProof>,
}

fn ready_view_continues(
    epochs: Option<(u64, u64)>,
    view: &crate::tui::paged_live::PagedView,
) -> bool {
    epochs == Some((view.connection_epoch, view.transition_epoch))
        && view.connection_epoch != u64::MAX
        && view.connected
        && !view.refreshing
        && view.problem.is_none()
        && view.transition_revision.is_none()
        && view.identity_changes.is_empty()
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
                ready_epochs: None,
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
                if !ready_view_continues(source.ready_epochs, &view)
                    || !source.feed.interest_ready(&view)
                {
                    return Err(ReturnError::UnresolvedMarks);
                }
                continue;
            }
            if view.observed != Some(self.target)
                || !view.connected
                || view.refreshing
                || view.problem.is_some()
                || view.connection_epoch == u64::MAX
                || !source.feed.interest_ready(&view)
            {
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
            source.ready_epochs = Some((view.connection_epoch, view.transition_epoch));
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
    #[cfg(test)]
    phase: Arc<std::sync::atomic::AtomicUsize>,
}

type SourceGates = Vec<Arc<crate::tui::paged_proof::PagedProofGate>>;
type SourceLeaseReply = Result<(Vec<IndexedScopeMarks>, SourceGates), String>;
/// Retains all source feeds after staging. The host must keep this lease until
/// the summary worker has stopped and all opened sessions have been closed.
pub(super) struct SourceProofLease {
    fence: ProofFence,
    cancel: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    reply: Receiver<SourceLeaseReply>,
    gates: Option<SourceGates>,
    invalidator: Arc<std::sync::Mutex<Option<crate::tui::paged_proof::Callback>>>,
}

impl SourceProofLease {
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
        let alive = Arc::new(AtomicBool::new(false));
        let invalidator: Arc<std::sync::Mutex<Option<crate::tui::paged_proof::Callback>>> =
            Arc::default();
        let stopped = cancel.clone();
        let running = alive.clone();
        let callback = invalidator.clone();
        let target = fence.revision;
        thread::Builder::new()
            .name("zdirstat-source-lease".into())
            .spawn(move || {
                let _lease = lease;
                let run = || -> Result<(), String> {
                    let mut proofs = SourceProofs::start(
                        &client,
                        inputs.values,
                        target,
                        interval,
                        timeout,
                        &stopped,
                    )
                    .map_err(|e| e.to_string())?;
                    let scopes = loop {
                        if stopped.load(Ordering::Acquire) {
                            return Err("source proof cancelled".into());
                        }
                        let views: Vec<_> = proofs
                            .sources
                            .iter()
                            .map(|source| source.feed.view.borrow().clone())
                            .collect();
                        match proofs
                            .poll()
                            .map_err(|e| format!("source proof unavailable: {e:?}"))?
                        {
                            Some(scopes) => {
                                let mut gates: Vec<Arc<crate::tui::paged_proof::PagedProofGate>> =
                                    Vec::new();
                                for (source, before) in proofs.sources.iter().zip(&views) {
                                    let (interest, token_fence) = source
                                        .feed
                                        .proof_interest()
                                        .ok_or("source interest unavailable")?;
                                    let epoch = before.connection_epoch;
                                    let transition = before.transition_epoch;
                                    let root = source.saved.frame.snapshot.root().clone();
                                    let expected = interest.clone();
                                    let gate = Arc::clone(&source.feed.proof_gate);
                                    let predicate = Arc::new(
                                        move |view: &crate::tui::paged_live::PagedView| {
                                            view.connected
                                                && !view.refreshing
                                                && view.problem.is_none()
                                                && view.connection_epoch == epoch
                                                && epoch != u64::MAX
                                                && view.transition_epoch == transition
                                                && view.transition_revision.is_none()
                                                && view.identity_changes.is_empty()
                                                && view.observed == Some(target)
                                                && view.interest_ready == Some(expected.token)
                                                && token_fence.current(expected.token)
                                                && view.frame.as_ref().is_some_and(|frame| {
                                                    frame.page.watermark == target
                                                        && frame.request == expected.page
                                                        && frame.snapshot.root().path == root.path
                                                        && frame.snapshot.root().object
                                                            == root.object
                                                        && frame.snapshot.root().created_at
                                                            == root.created_at
                                                })
                                                && (target == expected.displayed
                                                    || view.interest_evidence.as_ref().is_some_and(
                                                        |(revision, _)| *revision == target,
                                                    ))
                                        },
                                    );
                                    if !gate.arm(&source.feed.view, predicate) {
                                        for gate in &gates {
                                            gate.invalidate();
                                        }
                                        return Err("source proof changed while arming".into());
                                    }
                                    let stop = stopped.clone();
                                    let notify = callback.clone();
                                    gate.attach(Arc::new(move || {
                                        if !stop.swap(true, Ordering::AcqRel) {
                                            let notify = notify
                                                .lock()
                                                .unwrap_or_else(|error| error.into_inner())
                                                .clone();
                                            if let Some(notify) = notify {
                                                notify();
                                            }
                                        }
                                    }));
                                    gates.push(gate);
                                }
                                break (scopes, gates);
                            }
                            None => thread::sleep(Duration::from_millis(10)),
                        }
                    };
                    let (verified, gates) = scopes;
                    let staged = stage_scopes(verified, &directory, &stopped)?;
                    if stopped.load(Ordering::Acquire) || !gates.iter().all(|gate| gate.valid()) {
                        return Err("source proof changed before staging".into());
                    }
                    running.store(true, Ordering::Release);
                    send.send(Ok((staged, gates.clone())))
                        .map_err(|_| "source proof consumer closed".to_string())?;
                    while !stopped.load(Ordering::Acquire) {
                        for source in &mut proofs.sources {
                            source.feed.poll_stage();
                        }
                        if !gates.iter().all(|gate| gate.valid()) {
                            return Err("source proof changed after staging".into());
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    running.store(false, Ordering::Release);
                    let _ = send.send(Err(error));
                }
                running.store(false, Ordering::Release);
            })?;
        Ok(Self {
            fence,
            cancel,
            alive,
            reply,
            gates: None,
            invalidator,
        })
    }

    pub fn poll(
        &mut self,
        current: &ProofFence,
        applied: Revision,
        received: Revision,
    ) -> io::Result<Option<Vec<IndexedScopeMarks>>> {
        if current != &self.fence
            || applied != self.fence.revision
            || received != self.fence.revision
        {
            self.cancel();
            return Err(io::Error::other("cleanup selection or revision changed"));
        }
        match self.reply.try_recv() {
            Ok(Ok((scopes, gates))) => {
                self.gates = Some(gates);
                if !self.valid() {
                    return Err(io::Error::other("source proof changed before handoff"));
                }
                Ok(Some(scopes))
            }
            Ok(Err(error)) => Err(io::Error::other(error)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::other("source proof stopped")),
        }
    }

    pub fn attach_invalidator(&self, callback: crate::tui::paged_proof::Callback) -> bool {
        {
            let mut slot = self
                .invalidator
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if slot.is_some() {
                drop(slot);
                self.cancel();
                callback();
                return false;
            }
            *slot = Some(callback.clone());
        }
        let valid = self.valid();
        if !valid {
            callback();
        }
        valid
    }

    pub fn display_gates(&self) -> Option<&[Arc<crate::tui::paged_proof::PagedProofGate>]> {
        self.gates.as_deref()
    }

    pub fn display_running(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.cancel.load(Ordering::Acquire)
    }

    pub fn valid(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && !self.cancel.load(Ordering::Acquire)
            && self
                .gates
                .as_ref()
                .is_some_and(|gates| gates.iter().all(|gate| gate.valid()))
    }

    pub fn cancel(&self) {
        if !self.cancel.swap(true, Ordering::AcqRel) {
            let callback = self
                .invalidator
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone();
            if let Some(callback) = callback {
                callback();
            }
        }
    }
}

impl Drop for SourceProofLease {
    fn drop(&mut self) {
        self.cancel();
    }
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
        let phase = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        #[cfg(test)]
        let worker_phase = phase.clone();
        #[cfg(test)]
        let gate = admission.gate.clone();
        thread::Builder::new()
            .name("zdirstat-source-proofs".into())
            .spawn(move || {
                let _lease = lease;
                #[cfg(test)]
                worker_phase.store(1, Ordering::Relaxed);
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
                        #[cfg(test)]
                        worker_phase.store(2, Ordering::Relaxed);
                        let result = loop {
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
                                    #[cfg(test)]
                                    worker_phase.store(3, Ordering::Relaxed);
                                    break stage_scopes(scopes, &directory, &stopped);
                                }
                                Ok(None) => thread::sleep(Duration::from_millis(10)),
                                Err(error) => {
                                    break Err(format!("source proof unavailable: {error:?}"));
                                }
                            }
                        };
                        #[cfg(test)]
                        worker_phase.store(4, Ordering::Relaxed);
                        drop(proofs);
                        result
                    }
                    Err(error) => Err(error.to_string()),
                };
                #[cfg(test)]
                worker_phase.store(5, Ordering::Relaxed);
                if !stopped.load(Ordering::Acquire) {
                    let _ = send.send(result);
                }
            })?;
        Ok(Self {
            fence,
            cancel,
            reply,
            #[cfg(test)]
            phase,
        })
    }

    #[cfg(test)]
    pub fn test_phase(&self) -> &'static str {
        match self.phase.load(Ordering::Relaxed) {
            1 => "starting source feeds",
            2 => "replaying source feeds",
            3 => "staging proven marks",
            4 => "joining source feeds",
            5 => "sending proof result",
            _ => "starting worker",
        }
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
        for (mark, order) in scope.marks.iter().zip(scope.orders) {
            if let Some(order) = order {
                marks
                    .set_review_order(&mark.mark.path, order)
                    .map_err(|error| error.to_string())?;
            }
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

    #[test]
    fn a_ready_source_cannot_survive_a_coalesced_reconnect() {
        let mut view = crate::tui::paged_live::PagedView {
            connected: true,
            connection_epoch: 3,
            transition_epoch: 7,
            ..Default::default()
        };
        assert!(ready_view_continues(Some((3, 7)), &view));
        view.connection_epoch = 4;
        assert!(!ready_view_continues(Some((3, 7)), &view));
        view.connection_epoch = u64::MAX;
        assert!(!ready_view_continues(Some((u64::MAX, 7)), &view));
        view.connection_epoch = 3;
        view.transition_epoch = 8;
        assert!(!ready_view_continues(Some((3, 7)), &view));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn source_lease_retains_two_feeds_and_invalidates_on_commit() {
        use crate::{
            api::{Api, DirectoryRequest, ListenerConfig, Refresh, RefreshReply},
            index::Index,
            tui::{MapState, PagedHistory, paged_live},
        };
        use std::{fs, ops::ControlFlow, path::Path, sync::atomic::AtomicUsize};
        struct Fresh(Vec<PathBuf>);
        impl Refresh for Fresh {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Fresh
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let mut roots = Vec::new();
        for name in ["a", "b"] {
            let root = temp.path().join(name);
            fs::create_dir(&root).unwrap();
            fs::write(root.join("item"), b"fixture").unwrap();
            roots.push(fs::canonicalize(root).unwrap());
        }
        let index = Index::open(temp.path().join("index")).unwrap();
        let scans: Vec<_> = roots
            .iter()
            .map(|root| index.scan(root, |_| ControlFlow::Continue(())).unwrap())
            .collect();
        let mut revision = index.commit(&scans).unwrap().unwrap().revision;
        let api = Api::new(index.clone(), Arc::new(Fresh(roots.clone()))).unwrap();
        let bound = ListenerConfig {
            port: 0,
            ..Default::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let client = Client::new(&format!("http://{}", bound.addresses()[0]), None, None).unwrap();
        let server = tokio::spawn(bound.serve(std::future::pending()));
        let mut inputs = ProofInputs::default();
        let mut first_root = None;
        for (position, root) in roots.iter().enumerate() {
            let request = DirectoryRequest {
                root: root.clone(),
                directory: None,
                after: None,
                before: None,
                limit: 256,
                watermark: Some(revision),
            };
            let frame = Arc::new(paged_live::fetch(&client, request).await.unwrap());
            let entry = frame
                .snapshot
                .entries()
                .find(|entry| entry.path == root.join("item"))
                .unwrap()
                .clone();
            let mark =
                FilesystemMark::from_indexed(frame.snapshot.root(), &entry, vec!["fixture".into()])
                    .unwrap();
            let mut state = MapState::new(&frame.snapshot);
            state.select(crate::map::TileId::Entry(entry.id));
            let saved = SavedSource::capture(
                frame.clone(),
                state,
                PagedHistory::default(),
                revision,
                vec![entry.clone()],
                0,
                false,
            );
            inputs
                .add(
                    &saved,
                    &[mark],
                    &HashMap::from([(entry.path.clone(), (revision, entry))]),
                    &HashSet::new(),
                )
                .unwrap();
            if first_root.is_none() {
                first_root = Some(frame.snapshot.root().clone());
            }
            if position == 0 {
                fs::write(root.join("unrelated"), b"newer baseline").unwrap();
                let scan = index.scan(root, |_| ControlFlow::Continue(())).unwrap();
                let commit = index.commit(&[scan]).unwrap().unwrap();
                revision = commit.revision;
                api.publish(&[commit]).unwrap();
            }
        }
        let root = first_root.unwrap();
        let fence = ProofFence {
            generation: 1,
            types_generation: None,
            revision,
            source: root.path.clone(),
            source_object: root.object,
            browse: root.id,
            browse_object: root.object,
        };
        let admission = ProofAdmission::default();
        let mut lease = SourceProofLease::start(
            client,
            inputs,
            fence.clone(),
            &admission,
            temp.path().to_owned(),
            Duration::from_millis(16),
            Duration::from_secs(20),
        )
        .unwrap();
        let scopes = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(scopes) = lease.poll(&fence, revision, revision).unwrap() {
                    break scopes;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(scopes.len(), 2);
        assert!(admission.is_busy());
        let fired = Arc::new(AtomicUsize::new(0));
        let signal = fired.clone();
        assert!(lease.attach_invalidator(Arc::new(move || {
            signal.fetch_add(1, Ordering::SeqCst);
        })));
        fs::write(roots[1].join("new"), b"changed").unwrap();
        let scan = index
            .scan(&roots[1], |_| ControlFlow::Continue(()))
            .unwrap();
        let commit = index.commit(&[scan]).unwrap().unwrap();
        api.publish(&[commit]).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while fired.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(!lease.valid());
        drop(lease);
        tokio::time::timeout(Duration::from_secs(10), async {
            while admission.is_busy() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        server.abort();
    }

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
                phase: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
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
