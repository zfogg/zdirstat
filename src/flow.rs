//! Coalescing gates for input-driven presentation work.
use std::time::{Duration, Instant};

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
