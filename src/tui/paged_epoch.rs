//! Guards publication while an ordered paged subscription reconnects.
//!
//! The host owns the reducer, channel, and identity-invalidating work. This
//! state is only the publication/replay gate and never acknowledges I/O itself.
use crate::index::Revision;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EpochError {
    Gap,
    ResnapshotRequired,
    StaleBarrier,
}

#[derive(Clone, Debug)]
struct Barrier {
    generation: u64,
    target: PathBuf,
    acknowledged: bool,
}

pub struct PagedEpoch {
    source: PathBuf,
    applied: Revision,
    transitions: Option<Revision>,
    generation: u64,
    barrier: Option<Barrier>,
}
impl PagedEpoch {
    pub fn new(source: PathBuf, applied: Revision) -> Self {
        Self {
            source,
            applied,
            transitions: None,
            generation: 0,
            barrier: None,
        }
    }
    /// Subscribe from this watermark after either disconnect or transport ACK failure.
    pub fn replay_from(&self) -> Revision {
        self.applied
    }
    pub fn transitions(&self) -> Option<Revision> {
        self.transitions
    }
    /// Call only after the reducer atomically commits the entire next revision.
    pub fn applied(&mut self, revision: Revision, has_transitions: bool) -> Result<(), EpochError> {
        if self.barrier.is_some() {
            return Err(EpochError::ResnapshotRequired);
        }
        if self.applied.0.checked_add(1) != Some(revision.0) {
            return Err(EpochError::Gap);
        }
        self.applied = revision;
        if has_transitions || self.transitions.is_some() {
            self.transitions = Some(revision);
        }
        Ok(())
    }
    pub fn acknowledge_transitions(&mut self, revision: Revision) -> bool {
        if self.barrier.is_some() || self.transitions != Some(revision) || self.applied != revision
        {
            return false;
        }
        self.transitions = None;
        true
    }
    /// Same-source navigation cannot discard the reducer or advance its epoch.
    pub fn may_publish(&self, source: &Path, revision: Revision) -> bool {
        self.barrier.is_none()
            && self.transitions.is_none()
            && source == self.source
            && revision == self.applied
    }
    /// Start explicit identity invalidation after a replay gap or source switch.
    /// The host must retain the old blocked view and report this generation to
    /// its consumer, which invalidates all tracked identities before ACK.
    pub fn require_resnapshot(&mut self, target: PathBuf) -> Option<u64> {
        self.generation = self.generation.checked_add(1)?;
        self.barrier = Some(Barrier {
            generation: self.generation,
            target,
            acknowledged: false,
        });
        Some(self.generation)
    }
    pub fn acknowledge_invalidation(&mut self, generation: u64) -> bool {
        let Some(barrier) = self.barrier.as_mut() else {
            return false;
        };
        if barrier.generation != generation {
            return false;
        }
        barrier.acknowledged = true;
        true
    }
    /// Install only after invalidation was acknowledged at the exact generation.
    pub fn install_resnapshot(
        &mut self,
        generation: u64,
        source: PathBuf,
        revision: Revision,
    ) -> Result<(), EpochError> {
        let barrier = self.barrier.as_ref().ok_or(EpochError::StaleBarrier)?;
        if barrier.generation != generation || !barrier.acknowledged || barrier.target != source {
            return Err(EpochError::StaleBarrier);
        }
        self.source = source;
        self.applied = revision;
        self.transitions = None;
        self.barrier = None;
        Ok(())
    }
}
