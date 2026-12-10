//! Bounded background accounting with live source and type proof leases.
use super::{
    Job,
    source_proofs::{ProofAdmission, ProofFence, ProofInputs, SourceProofLease},
    type_marks::TypeMarks,
    type_replay::TypeProofWorker,
};
use crate::{
    api::Client,
    cleanup::IndexedScopeMarks,
    index::{Revision, selection::SelectionResult},
};
use std::{io, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::watch;

fn sender_cancelled(sender: &watch::Sender<bool>) -> bool {
    *sender.borrow()
}
fn receiver_cancelled(receiver: &watch::Receiver<bool>) -> bool {
    *receiver.borrow()
}

struct SummaryOutput {
    result: SelectionResult,
    source: Option<SourceProofLease>,
    types: Option<TypeProofWorker>,
}

pub(super) struct SummaryProof {
    fence: ProofFence,
    source: Option<SourceProofLease>,
    types: Option<TypeProofWorker>,
    source_scopes: Option<Vec<IndexedScopeMarks>>,
    type_scopes: Option<Vec<IndexedScopeMarks>>,
    client: Client,
    directory: PathBuf,
    cancel: watch::Sender<bool>,
    job: Option<Job<io::Result<SummaryOutput>>>,
    complete: bool,
    #[cfg(test)]
    running: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    result_probe: Option<Arc<dyn Fn(Arc<super::TestSummaryJob>) + Send + Sync>>,
    #[cfg(test)]
    stage_probe: Option<super::TestHostStageProbe>,
}

impl SummaryProof {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        client: Client,
        inputs: Option<ProofInputs>,
        marks: Option<TypeMarks>,
        fence: ProofFence,
        source_admission: &ProofAdmission,
        type_admission: &ProofAdmission,
        directory: PathBuf,
        interval: Duration,
        timeout: Duration,
        #[cfg(test)] running: Arc<std::sync::atomic::AtomicUsize>,
        #[cfg(test)] result_probe: Option<Arc<dyn Fn(Arc<super::TestSummaryJob>) + Send + Sync>>,
        #[cfg(test)] stage_probe: Option<super::TestHostStageProbe>,
    ) -> io::Result<Self> {
        let source = inputs
            .map(|inputs| {
                SourceProofLease::start(
                    client.clone(),
                    inputs,
                    fence.clone(),
                    source_admission,
                    directory.clone(),
                    interval,
                    timeout,
                )
            })
            .transpose()?;
        let types = marks
            .map(|marks| {
                TypeProofWorker::start(
                    client.clone(),
                    marks,
                    fence.revision,
                    type_admission,
                    directory.clone(),
                    interval,
                    timeout,
                )
            })
            .transpose()?;
        if source.is_none() && types.is_none() {
            return Err(io::Error::other("no marked scopes"));
        }
        let source_scopes = source.is_none().then(Vec::new);
        let type_scopes = types.is_none().then(Vec::new);
        let (cancel, _) = watch::channel(false);
        Ok(Self {
            fence,
            source,
            types,
            source_scopes,
            type_scopes,
            client,
            directory,
            cancel,
            job: None,
            complete: false,
            #[cfg(test)]
            running,
            #[cfg(test)]
            result_probe,
            #[cfg(test)]
            stage_probe,
        })
    }

    #[cfg(test)]
    pub fn test_phase(&self) -> &'static str {
        if self.complete {
            "result computed"
        } else if self.job.is_some() {
            "summarizing or closing sessions"
        } else if self.source_scopes.is_none() {
            "source proof pending"
        } else if self.type_scopes.is_none() {
            "type proof pending"
        } else {
            "proof handoff"
        }
    }

    pub fn is_installed(&self) -> bool {
        self.complete
    }

    pub fn valid(&self) -> bool {
        let cancelled = sender_cancelled(&self.cancel);
        !cancelled
            && self.source.as_ref().is_none_or(SourceProofLease::valid)
            && self.types.as_ref().is_none_or(TypeProofWorker::valid)
    }

    /// Install while the active and every proof feed gate is held.
    pub fn install_if_valid(
        &self,
        active: Arc<crate::tui::paged_proof::PagedProofGate>,
        validate: impl FnOnce() -> bool,
        install: impl FnOnce(),
    ) -> bool {
        let mut proofs = Vec::new();
        if let Some(source) = &self.source {
            let Some(items) = source.display_gates() else {
                return false;
            };
            proofs.extend_from_slice(items);
        }
        if let Some(types) = &self.types {
            let Some(items) = types.display_gates() else {
                return false;
            };
            proofs.extend_from_slice(items);
        }
        let mut gates = proofs.clone();
        gates.push(active);
        gates.sort_unstable_by_key(|gate| Arc::as_ptr(gate) as usize);
        gates.dedup_by(|left, right| Arc::ptr_eq(left, right));
        let guards: Vec<_> = gates.iter().map(|gate| gate.display_guard()).collect();
        let cancelled = sender_cancelled(&self.cancel);
        if cancelled
            || gates.iter().zip(&guards).any(|(gate, guard)| {
                if proofs.iter().any(|proof| Arc::ptr_eq(proof, gate)) {
                    !guard.is_valid()
                } else {
                    !guard.is_quiescent()
                }
            })
            || self
                .source
                .as_ref()
                .is_some_and(|proof| !proof.display_running())
            || self
                .types
                .as_ref()
                .is_some_and(|proof| !proof.display_running())
            || !validate()
        {
            return false;
        }
        install();
        true
    }

    pub fn poll(
        &mut self,
        current: &ProofFence,
        applied: Revision,
        received: Revision,
    ) -> io::Result<Option<SelectionResult>> {
        if current != &self.fence
            || applied != self.fence.revision
            || received != self.fence.revision
        {
            self.cancel.send_replace(true);
            return Err(io::Error::other("selection or index changed"));
        }
        if self.complete {
            if !self.valid() {
                return Err(io::Error::other("index changed after selection summary"));
            }
            return Ok(None);
        }
        if let Some(job) = &self.job {
            if let Some(output) = job.poll()? {
                let output = output?;
                self.source = output.source;
                self.types = output.types;
                self.job = None;
                self.complete = true;
                if !self.valid() {
                    return Err(io::Error::other("index changed before summary display"));
                }
                return Ok(Some(output.result));
            }
            return Ok(None);
        }
        if self.source_scopes.is_none()
            && let Some(scopes) = self
                .source
                .as_mut()
                .expect("source proof")
                .poll(current, applied, received)?
        {
            self.source_scopes = Some(scopes);
        }
        if self.type_scopes.is_none()
            && let Some(scopes) = self.types.as_mut().expect("type proof").poll()?
        {
            self.type_scopes = Some(scopes);
        }
        if self.source_scopes.is_none() || self.type_scopes.is_none() {
            return Ok(None);
        }
        let cancel = self.cancel.clone();
        let invalidate: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            cancel.send_replace(true);
        });
        if self
            .source
            .as_ref()
            .is_some_and(|proof| !proof.attach_invalidator(invalidate.clone()))
            || self
                .types
                .as_ref()
                .is_some_and(|proof| !proof.attach_invalidator(invalidate))
        {
            self.cancel.send_replace(true);
            return Err(io::Error::other("index changed before summary"));
        }
        let mut scopes = self.source_scopes.take().expect("source scopes");
        scopes.extend(self.type_scopes.take().expect("type scopes"));
        let source = self.source.take();
        let types = self.types.take();
        let client = self.client.clone();
        let directory = self.directory.clone();
        let mut cancel = self.cancel.subscribe();
        #[cfg(test)]
        let running = {
            self.running
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            super::TestSelectionJob(self.running.clone())
        };
        #[cfg(test)]
        let probe = self.result_probe.take();
        #[cfg(test)]
        let job_rejected = Arc::new(super::TestSummaryJob::default());
        #[cfg(test)]
        let stage_probe = self.stage_probe.clone();
        self.job = Some(Job::start(move || {
            #[cfg(test)]
            let _running = running;
            #[cfg(test)]
            {
                let token = job_rejected.clone();
                crate::tui::selection_union::set_test_stage_probe(stage_probe.map(|probe| {
                    Arc::new(move |open: bool| {
                        if !open {
                            token
                                .closed
                                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                        }
                        probe(open, token.clone())
                    }) as crate::tui::selection_union::TestStageProbe
                }));
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(crate::tui::selection_union::summarize(
                &client,
                &directory,
                scopes,
                &mut cancel,
            ));
            #[cfg(test)]
            if result.is_ok()
                && let Some(probe) = probe
            {
                probe(job_rejected.clone());
            }
            let cancelled = receiver_cancelled(&cancel);
            #[cfg(test)]
            if cancelled {
                job_rejected
                    .rejected
                    .store(true, std::sync::atomic::Ordering::Release);
            }
            if cancelled
                || source.as_ref().is_some_and(|proof| !proof.valid())
                || types.as_ref().is_some_and(|proof| !proof.valid())
            {
                return Err(io::Error::other("index changed during selection summary"));
            }
            Ok(SummaryOutput {
                result: result?,
                source,
                types,
            })
        })?);
        Ok(None)
    }
}

impl Drop for SummaryProof {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{paged_live::PagedView, paged_proof::PagedProofGate};
    #[test]
    fn cancellation_snapshot_releases_watch_before_gate_invalidation() {
        let gate = Arc::new(PagedProofGate::default());
        let (_updates, view) = watch::channel(PagedView::default());
        assert!(gate.arm(&view, Arc::new(|_| true)));
        let (cancel, receiver) = watch::channel(false);
        let signal = cancel.clone();
        gate.attach(Arc::new(move || {
            signal.send_replace(true);
        }));
        assert!(!sender_cancelled(&cancel));
        assert!(!receiver_cancelled(&receiver));
        let worker_gate = gate.clone();
        let (done, completed) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            worker_gate.begin_transition();
            done.send(()).unwrap();
        });
        completed
            .recv_timeout(Duration::from_secs(2))
            .expect("invalidation blocked on cancellation read");
        assert!(!gate.valid());
        assert!(sender_cancelled(&cancel));
    }
}
