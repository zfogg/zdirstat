//! Dedicated semantic subscription for a frozen revision proof.
//!
//! A driver must continuously poll this stream on its own worker. The
//! synchronous callback closes the caller's mutation gate before replay or
//! failure handling. Reaching the initial target does not prove that there are
//! no newer queued events. Neither that status nor this stream alone
//! authorizes cleanup; the caller must separately stage and compare the new
//! session, and fence that handoff and every mutation.

use std::{io, sync::Arc};

use tokio::sync::watch;

use super::{FrozenRevisionReplay, IndexedEvidence};
use crate::{
    api::{Client, SemanticReplayRequest, StreamEvent, Subscription},
    index::Revision,
};

/// Journal progress only; this is not permission to execute cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrozenReplayStatus {
    Ready {
        revision: Revision,
        initial_target: Revision,
        reached_initial_target: bool,
    },
    Advanced {
        revision: Revision,
        initial_target: Revision,
        reached_initial_target: bool,
    },
    Activity,
}

/// Owns a single continuous subscription. It must not be left idle: run
/// `next` continuously on a dedicated worker, and retain the owner through
/// staging and mutation. Dropping it closes the caller's gate.
pub struct FrozenReplayStream {
    client: Client,
    stream: Subscription,
    proof: FrozenRevisionReplay,
    target: Option<Revision>,
    instance: String,
    close_gate: Arc<dyn Fn() + Send + Sync>,
    invalid: bool,
}

impl FrozenReplayStream {
    /// Check a restaged inventory against the evidence that created this
    /// stream. The gate stays closed: queued stream events and a separately
    /// fenced handoff must still be handled before any mutation can begin.
    pub fn compare_candidate(
        &mut self,
        original: &IndexedEvidence,
        candidate: &IndexedEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<bool> {
        (self.close_gate)();
        let result = self.compare_candidate_inner(original, candidate, cancelled);
        if result.is_err() {
            self.invalid = true;
            self.proof.invalidate();
        }
        result
    }

    fn compare_candidate_inner(
        &self,
        original: &IndexedEvidence,
        candidate: &IndexedEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<bool> {
        if self.invalid || cancelled() {
            return Err(io::Error::other("frozen replay comparison is unavailable"));
        }
        let revision = self
            .proof
            .revision()
            .ok_or_else(|| io::Error::other("frozen replay is not ready"))?;
        let target = self
            .target
            .ok_or_else(|| io::Error::other("frozen stream was not ready"))?;
        if revision.0 < target.0 || candidate.watermark() != revision {
            return Ok(false);
        }
        let (source_client, source_session) = self
            .proof
            .source_binding()
            .ok_or_else(|| io::Error::other("frozen replay source session is unavailable"))?;
        let Some((original_client, original_session)) = original.frozen_source() else {
            return Ok(false);
        };
        let Some((candidate_client, candidate_session)) = candidate.frozen_source() else {
            return Ok(false);
        };
        if !source_client.same_source(original_client)
            || !source_client.same_source(candidate_client)
            || source_session.session != original_session.session
            || source_session.instance.as_deref() != Some(self.instance.as_str())
            || original_session.instance.as_deref() != Some(self.instance.as_str())
            || candidate_session.instance.as_deref() != Some(self.instance.as_str())
        {
            return Ok(false);
        }
        original.has_matching_frozen_inventory_cancellable(candidate, cancelled)
    }

    /// Close the caller's gate before connecting. The proof must carry the
    /// client and session that produced its complete inventory. The callback
    /// must be synchronous, nonblocking, idempotent, and valid until drop.
    pub async fn connect(
        proof: FrozenRevisionReplay,
        close_gate: Arc<dyn Fn() + Send + Sync>,
        cancelled: &mut watch::Receiver<bool>,
    ) -> io::Result<Self> {
        close_gate();
        let revision = proof
            .revision()
            .ok_or_else(|| io::Error::other("frozen replay is not ready"))?;
        let (client, session) = proof
            .source_binding()
            .ok_or_else(|| io::Error::other("frozen replay source session is unavailable"))?;
        if session.session.len() != 32
            || !session.session.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(io::Error::other("invalid selection session"));
        }
        let instance = session
            .instance
            .as_deref()
            .ok_or_else(|| io::Error::other("selection service instance is unavailable"))?;
        let stream = tokio::select! {
            biased;
            _ = cancellation(cancelled) => return Err(interrupted()),
            stream = client.subscribe_semantic_bound(revision, instance) => stream.map_err(io::Error::other)?,
        };
        check_cancelled(cancelled)?;
        Ok(Self {
            client,
            stream,
            proof,
            target: None,
            instance: instance.to_owned(),
            close_gate,
            invalid: false,
        })
    }

    /// Receive the next stream event and apply its entire semantic revision
    /// before acknowledging it. Any gap, disconnect, replay error, or
    /// cancellation invalidates this owner permanently.
    pub async fn next(
        &mut self,
        cancelled: &mut watch::Receiver<bool>,
    ) -> io::Result<FrozenReplayStatus> {
        if self.invalid {
            return Err(io::Error::other("frozen replay stream is invalid"));
        }
        let result = self.next_inner(cancelled).await;
        if result.is_err() {
            self.invalid = true;
            self.proof.invalidate();
            (self.close_gate)();
        }
        result
    }

    async fn next_inner(
        &mut self,
        cancelled: &mut watch::Receiver<bool>,
    ) -> io::Result<FrozenReplayStatus> {
        check_cancelled(cancelled)?;
        let event = tokio::select! {
            biased;
            _ = cancellation(cancelled) => return Err(interrupted()),
            event = self.stream.recv_deferred() => event.map_err(io::Error::other)?,
        };
        check_cancelled(cancelled)?;
        match event {
            StreamEvent::Ready { watermark } if self.target.is_none() => {
                let revision = self
                    .proof
                    .revision()
                    .ok_or_else(|| io::Error::other("frozen replay is not ready"))?;
                if watermark.0 < revision.0 {
                    return Err(io::Error::other("frozen stream moved backwards"));
                }
                self.target = Some(watermark);
                Ok(FrozenReplayStatus::Ready {
                    revision,
                    initial_target: watermark,
                    reached_initial_target: revision == watermark,
                })
            }
            StreamEvent::Commit { commit } => self.replay(commit.revision, false, cancelled).await,
            StreamEvent::CommitPaged { revision } => self.replay(revision, true, cancelled).await,
            StreamEvent::Progress { .. } if self.target.is_some() => {
                Ok(FrozenReplayStatus::Activity)
            }
            _ => Err(io::Error::other("frozen stream requires a fresh proof")),
        }
    }

    async fn replay(
        &mut self,
        revision: Revision,
        paged: bool,
        cancelled: &mut watch::Receiver<bool>,
    ) -> io::Result<FrozenReplayStatus> {
        // This callback runs synchronously after receipt, before fetching or
        // applying any part of the revision.
        (self.close_gate)();
        let target = self
            .target
            .ok_or_else(|| io::Error::other("frozen stream was not ready"))?;
        let mut ordinal = 0u64;
        let mut cursor = None::<String>;
        loop {
            check_cancelled(cancelled)?;
            let request = SemanticReplayRequest {
                revision,
                ordinal,
                cursor: cursor.clone(),
            };
            let page = tokio::select! {
                biased;
                _ = cancellation(cancelled) => return Err(interrupted()),
                page = self.client.semantic_replay_v2(&request) => page.map_err(io::Error::other)?,
            };
            if page.instance.as_deref() != Some(self.instance.as_str()) {
                return Err(io::Error::other("semantic replay service instance changed"));
            }
            let next = page.next.clone();
            let complete = self
                .proof
                .apply_page(cursor.as_deref(), page, &|| is_cancelled(cancelled))?;
            match next {
                Some(next) if !complete => {
                    ordinal = ordinal
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("frozen replay ordinal overflow"))?;
                    if paged {
                        tokio::select! {
                            biased;
                            _ = cancellation(cancelled) => return Err(interrupted()),
                            result = self.stream.replay_progress(revision, ordinal) => result.map_err(io::Error::other)?,
                        }
                    }
                    cursor = Some(next);
                }
                None if complete => break,
                _ => return Err(io::Error::other("frozen replay completion changed")),
            }
        }
        check_cancelled(cancelled)?;
        tokio::select! {
            biased;
            _ = cancellation(cancelled) => return Err(interrupted()),
            result = self.stream.acknowledge(revision) => result.map_err(io::Error::other)?,
        }
        check_cancelled(cancelled)?;
        Ok(FrozenReplayStatus::Advanced {
            revision,
            initial_target: target,
            reached_initial_target: revision.0 >= target.0,
        })
    }
}

impl Drop for FrozenReplayStream {
    fn drop(&mut self) {
        self.proof.invalidate();
        (self.close_gate)();
    }
}

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "frozen replay cancelled")
}

fn is_cancelled(cancelled: &watch::Receiver<bool>) -> bool {
    let value = *cancelled.borrow();
    value || cancelled.has_changed().is_err()
}

fn check_cancelled(cancelled: &watch::Receiver<bool>) -> io::Result<()> {
    if is_cancelled(cancelled) {
        Err(interrupted())
    } else {
        Ok(())
    }
}

async fn cancellation(cancelled: &mut watch::Receiver<bool>) {
    if !is_cancelled(cancelled) {
        let _ = cancelled.changed().await;
    }
}
