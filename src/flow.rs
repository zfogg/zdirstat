//! Coalescing gates for input-driven presentation work.
use std::time::{Duration, Instant};

/// Bound input-driven snapshot and page materialization independently of the
/// terminal's redraw rate. Explicit navigation can still request an immediate page.
pub(crate) fn presentation_batch_interval(requested: Duration) -> Duration {
    requested.max(Duration::from_millis(500))
}

/// Coalesce any number of input changes into a bounded stream of work requests.
pub trait InputFlowThrottle {
    fn changed(&mut self);
    fn take_ready(&mut self, now: Instant) -> bool;
    fn delay(&self, now: Instant) -> Option<Duration>;
}

/// A pending change is never lost; a burst needs at most one pending slot.
pub struct TimedGate {
    interval: Duration,
    next: Instant,
    pending: bool,
}

impl TimedGate {
    pub fn new(interval: Duration, now: Instant) -> Self {
        Self {
            interval,
            next: now,
            pending: false,
        }
    }
}

impl InputFlowThrottle for TimedGate {
    fn changed(&mut self) {
        self.pending = true;
    }

    fn take_ready(&mut self, now: Instant) -> bool {
        if !self.pending || now < self.next {
            return false;
        }
        self.pending = false;
        self.next = now + self.interval;
        true
    }

    fn delay(&self, now: Instant) -> Option<Duration> {
        self.pending
            .then(|| self.next.saturating_duration_since(now))
    }
}

/// An ordered, bounded queue whose batches are released at a fixed maximum
/// rate. The caller supplies the encoded size so that the same limit used for
/// a transport frame also bounds retained payloads. A rejected item is
/// returned to the producer for retry after the next drain.
pub struct ThrottledBatch<T> {
    gate: TimedGate,
    items: Vec<T>,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
}

impl<T> ThrottledBatch<T> {
    pub fn new(interval: Duration, now: Instant, max_items: usize, max_bytes: usize) -> Self {
        assert!(max_items > 0 && max_bytes > 0);
        Self {
            gate: TimedGate::new(interval, now),
            items: Vec::new(),
            bytes: 0,
            max_items,
            max_bytes,
        }
    }

    pub fn push(&mut self, item: T, encoded_bytes: usize) -> Result<(), T> {
        if self.items.len() == self.max_items
            || encoded_bytes > self.max_bytes.saturating_sub(self.bytes)
        {
            return Err(item);
        }
        self.items.push(item);
        self.bytes += encoded_bytes;
        self.gate.changed();
        Ok(())
    }

    pub fn take_ready(&mut self, now: Instant) -> Option<Vec<T>> {
        if !self.gate.take_ready(now) {
            return None;
        }
        self.bytes = 0;
        Some(std::mem::take(&mut self.items))
    }

    pub fn delay(&self, now: Instant) -> Option<Duration> {
        self.gate.delay(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_batches_preserve_backpressured_items_and_limit_publication() {
        let start = Instant::now();
        let mut batch = ThrottledBatch::new(Duration::from_millis(500), start, 2, 4);
        assert!(batch.push(0, 2).is_ok());
        assert_eq!(batch.take_ready(start), Some(vec![0]));
        assert!(batch.push(1, 2).is_ok());
        assert!(batch.push(2, 2).is_ok());
        let retry = batch.push(3, 1).unwrap_err();
        assert_eq!(
            batch.delay(start + Duration::from_millis(499)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(batch.take_ready(start + Duration::from_millis(499)), None);
        assert_eq!(
            batch.take_ready(start + Duration::from_millis(500)),
            Some(vec![1, 2])
        );
        assert!(batch.push(retry, 1).is_ok());
        assert_eq!(
            batch.take_ready(start + Duration::from_secs(1)),
            Some(vec![3])
        );
    }

    #[test]
    fn bounded_batches_reject_oversized_items_without_losing_existing_items() {
        let start = Instant::now();
        let mut batch = ThrottledBatch::new(Duration::from_millis(500), start, 4, 3);
        assert!(batch.push(1, 2).is_ok());
        assert_eq!(batch.push(2, 4), Err(2));
        assert_eq!(batch.take_ready(start), Some(vec![1]));
        assert_eq!(batch.push(2, 4), Err(2));
    }

    #[test]
    fn burst_is_coalesced_and_last_change_is_not_lost() {
        let start = Instant::now();
        let mut gate = TimedGate::new(Duration::from_millis(50), start);
        gate.changed();
        assert!(gate.take_ready(start));
        for millis in 1..50 {
            gate.changed();
            assert!(!gate.take_ready(start + Duration::from_millis(millis)));
        }
        assert_eq!(
            gate.delay(start + Duration::from_millis(49)),
            Some(Duration::from_millis(1))
        );
        assert!(gate.take_ready(start + Duration::from_millis(50)));
        assert!(!gate.take_ready(start + Duration::from_secs(1)));
    }

    #[test]
    fn slow_or_idle_input_is_never_delayed_by_a_previous_idle_period() {
        let start = Instant::now();
        let mut gate = TimedGate::new(Duration::from_millis(500), start);
        assert_eq!(gate.delay(start), None);
        gate.changed();
        assert!(gate.take_ready(start));
        gate.changed();
        assert!(gate.take_ready(start + Duration::from_secs(2)));
    }

    #[test]
    fn fast_input_respects_independent_render_and_materialization_limits() {
        let start = Instant::now();
        let mut render = TimedGate::new(Duration::from_millis(50), start);
        let mut materialize =
            TimedGate::new(presentation_batch_interval(Duration::from_millis(8)), start);
        let (mut frames, mut batches) = (0, 0);
        for tick in 0..120 {
            let now = start + Duration::from_nanos(tick * 1_000_000_000 / 120);
            render.changed();
            materialize.changed();
            frames += usize::from(render.take_ready(now));
            batches += usize::from(materialize.take_ready(now));
        }
        assert!(frames <= 20, "rendered {frames} frames in one second");
        assert_eq!(batches, 2);
        assert!(render.take_ready(start + Duration::from_secs(1)));
        assert!(materialize.take_ready(start + Duration::from_secs(1)));
        assert_eq!(
            presentation_batch_interval(Duration::from_secs(1)),
            Duration::from_secs(1)
        );
    }
}
