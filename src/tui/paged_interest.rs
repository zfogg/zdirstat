//! Generation tags for worker staging and terminal interest changes.
//!
//! An interest change invalidates every older staging token immediately, with
//! no filesystem lock on the terminal thread. Worker results must carry their
//! token to the single event loop. The event loop checks it before publishing
//! or acknowledging a revision and discards/replays stale results. An interest
//! selected from an older displayed revision must replay from that revision.
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{index::Revision, snapshot::Entry};
use tokio::sync::{mpsc, oneshot, watch};

struct FenceState {
    generation: AtomicU64,
    changed: watch::Sender<()>,
}

#[derive(Clone)]
pub struct InterestFence(Arc<FenceState>);

impl Default for InterestFence {
    fn default() -> Self {
        let (changed, _) = watch::channel(());
        Self(Arc::new(FenceState {
            generation: AtomicU64::new(0),
            changed,
        }))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterestToken(u64);

/// Identities captured from the frame the terminal is actually displaying.
/// Missing marked-path evidence blocks approval until it is resolved or the
/// terminal explicitly enters the unresolved recovery flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterestSnapshot {
    pub source: PathBuf,
    pub displayed: Revision,
    /// The exact displayed page, including its exclusive cursor.
    pub page: crate::api::DirectoryRequest,
    pub token: InterestToken,
    pub entries: Vec<Entry>,
    pub unresolved_marks: usize,
    /// True only after the host has made those marks non-actionable and
    /// exposed their unresolved status to the user.
    pub unresolved_quarantined: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedRevision {
    pub source: PathBuf,
    pub displayed: Revision,
    pub revision: Revision,
    pub token: InterestToken,
}

impl StagedRevision {
    /// Evaluate on the terminal event loop immediately before approving a
    /// staged worker result. Approval does not itself acknowledge the stream.
    pub fn matches(&self, snapshot: &InterestSnapshot, fence: &InterestFence) -> bool {
        self.source == snapshot.source
            && self.displayed == snapshot.displayed
            && self.revision > self.displayed
            && self.token == snapshot.token
            && fence.current(self.token)
            && (snapshot.unresolved_marks == 0 || snapshot.unresolved_quarantined)
            && snapshot.entries.len() <= super::paged_projection::MAX_TRACKED
    }
}
impl InterestFence {
    pub(super) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn token(&self) -> InterestToken {
        InterestToken(self.0.generation.load(Ordering::SeqCst))
    }
    pub fn current(&self, token: InterestToken) -> bool {
        self.token() == token
    }
    /// Invalidate in-flight work. Exhaustion must block rather than wrap and
    /// accidentally make an old token current again.
    pub fn advance(&self) -> Option<InterestToken> {
        let previous = self
            .0
            .generation
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .ok()?;
        self.0.changed.send_modify(|_| {});
        Some(InterestToken(previous + 1))
    }
}

struct Offer {
    staged: StagedRevision,
    reply: oneshot::Sender<bool>,
}

/// Reliable one-at-a-time worker-to-terminal approval channel.
pub struct StageSender(mpsc::Sender<Offer>);
pub struct StageReceiver(mpsc::Receiver<Offer>);

pub fn stage_channel() -> (StageSender, StageReceiver) {
    let (sender, receiver) = mpsc::channel(1);
    (StageSender(sender), StageReceiver(receiver))
}

impl StageSender {
    /// The caller must keep the reducer transaction uncommitted while waiting.
    /// False means drop it and replay from the displayed revision; never ACK.
    pub async fn approve(&self, staged: StagedRevision, fence: &InterestFence) -> bool {
        let mut changed = fence.0.changed.subscribe();
        if !fence.current(staged.token) {
            return false;
        }
        let token = staged.token;
        let (reply, response) = oneshot::channel();
        let offer = Offer { staged, reply };
        tokio::select! {
            biased;
            _ = changed.changed() => return false,
            result = self.0.send(offer) => if result.is_err() { return false; },
        }
        tokio::select! {
            biased;
            _ = changed.changed() => false,
            accepted = response => accepted.unwrap_or(false) && fence.current(token),
        }
    }
}

impl StageReceiver {
    #[cfg(test)]
    pub(crate) fn pending(&self) -> bool {
        !self.0.is_empty()
    }
    /// Called only by the terminal event loop using its current visible state.
    pub fn resolve_next(&mut self, snapshot: &InterestSnapshot, fence: &InterestFence) -> bool {
        let Ok(offer) = self.0.try_recv() else {
            return false;
        };
        let accepted = offer.staged.matches(snapshot, fence);
        let _ = offer.reply.send(accepted);
        true
    }
}
