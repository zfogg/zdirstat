//! Generation tags for worker staging and terminal interest changes.
//!
//! An interest change invalidates every older staging token immediately, with
//! no filesystem lock on the terminal thread. Worker results must carry their
//! token to the single event loop. The event loop checks it before publishing
//! or acknowledging a revision and discards/replays stale results. An interest
//! selected from an older displayed revision must replay from that revision.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[derive(Clone, Default)]
pub struct InterestFence(Arc<AtomicU64>);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterestToken(u64);
impl InterestFence {
    pub fn token(&self) -> InterestToken {
        InterestToken(self.0.load(Ordering::SeqCst))
    }
    pub fn current(&self, token: InterestToken) -> bool {
        self.token() == token
    }
    /// Invalidate in-flight work. Exhaustion must block rather than wrap and
    /// accidentally make an old token current again.
    pub fn advance(&self) -> Option<InterestToken> {
        self.0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |value| {
                value.checked_add(1)
            })
            .ok()
            .map(|previous| InterestToken(previous + 1))
    }
}
