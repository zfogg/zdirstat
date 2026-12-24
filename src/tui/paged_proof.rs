//! Synchronously fences a proof against feed publications.
//!
//! The publication and proof arming paths share one mutex, so a stale view
//! cannot slip between the last check and registering its invalidator.
use super::paged_live::PagedView;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

pub(super) type Predicate = Arc<dyn Fn(&PagedView) -> bool + Send + Sync>;
pub(super) type Callback = Arc<dyn Fn() + Send + Sync>;

enum Phase {
    Unarmed,
    Armed(Predicate),
    Invalid,
}
struct State {
    phase: Phase,
    invalidator: Option<Callback>,
    in_flight: bool,
}

pub(super) struct PagedProofGate {
    state: Mutex<State>,
    #[cfg(test)]
    publications: (Mutex<bool>, std::sync::Condvar),
    #[cfg(test)]
    phase: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    fetch_pause: Mutex<Option<TestFetchPause>>,
    #[cfg(test)]
    preview_pause: Mutex<Option<TestPreviewPause>>,
    #[cfg(test)]
    preview_revision: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
struct TestPreviewPause {
    entered: std::sync::mpsc::Sender<crate::index::Revision>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[cfg(test)]
struct TestFetchPause {
    directory: Option<crate::snapshot::EntryId>,
    entered: std::sync::mpsc::Sender<crate::index::Revision>,
    release: tokio::sync::oneshot::Receiver<()>,
}
impl Default for PagedProofGate {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                phase: Phase::Unarmed,
                invalidator: None,
                in_flight: false,
            }),
            #[cfg(test)]
            publications: (Mutex::new(false), std::sync::Condvar::new()),
            #[cfg(test)]
            phase: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            fetch_pause: Mutex::new(None),
            #[cfg(test)]
            preview_pause: Mutex::new(None),
            #[cfg(test)]
            preview_revision: std::sync::atomic::AtomicU64::new(0),
        }
    }
}
pub(super) struct DisplayGuard<'a>(std::sync::MutexGuard<'a, State>);
impl DisplayGuard<'_> {
    pub fn is_valid(&self) -> bool {
        matches!(self.0.phase, Phase::Armed(_)) && !self.0.in_flight
    }
    pub fn is_quiescent(&self) -> bool {
        !self.0.in_flight
    }
}

impl PagedProofGate {
    #[cfg(test)]
    pub(super) fn pause_preview_for_test(
        &self,
        entered: std::sync::mpsc::Sender<crate::index::Revision>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        *self.preview_pause.lock().unwrap() = Some(TestPreviewPause { entered, release });
    }

    #[cfg(test)]
    pub(super) async fn wait_preview_for_test(&self, revision: crate::index::Revision) {
        let pause = self.preview_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(revision);
            let _ = pause.release.await;
        }
    }

    #[cfg(test)]
    pub(super) fn set_preview_revision_for_test(&self, revision: crate::index::Revision) {
        self.preview_revision
            .store(revision.0, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(super) fn preview_revision_for_test(&self) -> u64 {
        self.preview_revision
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn display_guard(&self) -> DisplayGuard<'_> {
        DisplayGuard(self.state.lock().unwrap_or_else(|error| error.into_inner()))
    }

    #[cfg(test)]
    pub(super) fn pause_fetch_for_test(
        &self,
        directory: crate::snapshot::EntryId,
        entered: std::sync::mpsc::Sender<crate::index::Revision>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        *self.fetch_pause.lock().unwrap() = Some(TestFetchPause {
            directory: Some(directory),
            entered,
            release,
        });
    }

    #[cfg(test)]
    pub(super) fn pause_root_fetch_for_test(
        &self,
        entered: std::sync::mpsc::Sender<crate::index::Revision>,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        *self.fetch_pause.lock().unwrap() = Some(TestFetchPause {
            directory: None,
            entered,
            release,
        });
    }

    #[cfg(test)]
    pub(super) async fn wait_fetch_for_test(&self, frame: &super::paged_live::PagedSnapshot) {
        let pause = {
            let mut slot = self.fetch_pause.lock().unwrap();
            if slot
                .as_ref()
                .is_some_and(|pause| frame.request.directory == pause.directory)
            {
                slot.take()
            } else {
                None
            }
        };
        if let Some(pause) = pause {
            let _ = pause.entered.send(frame.page.watermark);
            let _ = pause.release.await;
        }
    }

    #[cfg(test)]
    pub(super) fn set_test_phase(&self, phase: usize) {
        self.phase
            .store(phase, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(super) fn test_phase(&self) -> &'static str {
        match self.phase.load(std::sync::atomic::Ordering::Relaxed) {
            1 => "reconnect loop",
            2 => "initial page fetch",
            3 => "waiting for interests",
            4 => "replaying interest",
            5 => "opening websocket",
            6 => "waiting for websocket event",
            7 => "applying commit",
            8 => "fetching replacement page",
            9 => "waiting for identity acknowledgement",
            10 => "stopping",
            _ => "not started",
        }
    }

    /// Must be used for every publication by the feed owner.
    pub fn publish(&self, updates: &watch::Sender<PagedView>, view: PagedView) {
        #[cfg(test)]
        let _publication = {
            let (lock, wake) = &self.publications;
            let mut paused = lock.lock().unwrap_or_else(|error| error.into_inner());
            while *paused {
                paused = wake.wait(paused).unwrap_or_else(|error| error.into_inner());
            }
            paused
        };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(&state.phase, Phase::Armed(predicate) if !predicate(&view)) {
            state.phase = Phase::Invalid;
            if let Some(invalidate) = &state.invalidator {
                invalidate();
            }
        }
        updates.send_replace(view);
        state.in_flight = false;
    }

    #[cfg(test)]
    pub fn pause_publications(self: &Arc<Self>) -> PublicationPause {
        let mut paused = self
            .publications
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *paused = true;
        PublicationPause(Arc::clone(self))
    }

    /// Register a proof against the exact latest published view.
    pub fn arm(&self, receiver: &watch::Receiver<PagedView>, predicate: Predicate) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(state.phase, Phase::Unarmed) || state.in_flight {
            return false;
        }
        if receiver.has_changed().is_err() || !predicate(&receiver.borrow()) {
            state.phase = Phase::Invalid;
            if let Some(invalidate) = &state.invalidator {
                invalidate();
            }
            return false;
        }
        state.phase = Phase::Armed(predicate);
        true
    }

    /// Registration after invalidation must invalidate the consumer immediately.
    pub fn attach(&self, invalidate: Callback) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(state.phase, Phase::Invalid) {
            invalidate();
        } else if state.invalidator.is_some() {
            state.phase = Phase::Invalid;
            if let Some(previous) = &state.invalidator {
                previous();
            }
            invalidate();
        } else {
            state.invalidator = Some(invalidate);
        }
    }

    /// A stream event is being applied. An unarmed gate cannot be armed from
    /// the previously published view until processing publishes its result.
    pub fn begin_transition(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.in_flight = true;
        if matches!(state.phase, Phase::Armed(_)) {
            state.phase = Phase::Invalid;
            if let Some(invalidate) = &state.invalidator {
                invalidate();
            }
        }
    }

    /// Startup request/interest setup precedes arming; subsequent changes
    /// invalidate the proof before they become visible to the feed worker.
    pub fn invalidate_if_armed(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(state.phase, Phase::Armed(_)) {
            state.phase = Phase::Invalid;
            if let Some(invalidate) = &state.invalidator {
                invalidate();
            }
        }
    }

    pub fn invalidate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(state.phase, Phase::Invalid) {
            state.phase = Phase::Invalid;
            if let Some(invalidate) = &state.invalidator {
                invalidate();
            }
        }
    }

    pub fn valid(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        matches!(state.phase, Phase::Armed(_))
    }
}

#[cfg(test)]
pub(super) struct PublicationPause(Arc<PagedProofGate>);
#[cfg(test)]
impl Drop for PublicationPause {
    fn drop(&mut self) {
        let (lock, wake) = &self.0.publications;
        *lock.lock().unwrap_or_else(|error| error.into_inner()) = false;
        wake.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[test]
    fn cannot_arm_old_view_while_event_is_in_flight() {
        let initial = PagedView {
            connected: true,
            ..PagedView::default()
        };
        let (updates, receiver) = watch::channel(initial.clone());
        let gate = PagedProofGate::default();
        gate.begin_transition();
        assert!(!gate.arm(&receiver, Arc::new(|view| view.connected)));
        gate.publish(&updates, initial);
        assert!(gate.arm(&receiver, Arc::new(|view| view.connected)));
    }

    #[test]
    fn coalesced_disconnect_irreversibly_invalidates_and_late_attachment_fires() {
        let initial = PagedView {
            connected: true,
            ..PagedView::default()
        };
        let (updates, receiver) = watch::channel(initial.clone());
        let gate = PagedProofGate::default();
        assert!(gate.arm(&receiver, Arc::new(|view| view.connected)));
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let prior = receiver.clone();
        gate.attach(Arc::new(move || {
            // The cleanup hook must run before the invalid view is published.
            assert!(prior.borrow().connected);
            count.fetch_add(1, Ordering::SeqCst);
        }));
        gate.publish(
            &updates,
            PagedView {
                connected: false,
                ..initial.clone()
            },
        );
        gate.publish(&updates, initial);
        assert!(receiver.borrow().connected);
        assert!(!gate.valid());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let late = Arc::new(AtomicUsize::new(0));
        let count = late.clone();
        gate.attach(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        assert_eq!(late.load(Ordering::SeqCst), 1);
    }
}
