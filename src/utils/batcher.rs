//! Bounded, ordered scheduling for index transactions and live delivery.

use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

/// The smallest whole-nanosecond duration at least as long as 1/60 s.
pub const MIN_BATCH_INTERVAL: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(60));

/// Admission failed. The caller still owns the observation.
#[derive(Debug, Eq, PartialEq)]
pub enum PushError<T> {
    Full(T),
    Closed(T),
}

/// Results of the callbacks invoked by a single call to [`CommitPipeline::drive`].
#[derive(Debug)]
#[must_use]
pub struct DriveResult<WriteError, PublishError> {
    /// `None` means no transaction was attempted.
    pub commit: Option<Result<(), WriteError>>,
    /// `None` means no publication was attempted.
    pub publish: Option<Result<(), PublishError>>,
}

/// A single-owner scheduler with bounded observation and committed-record queues.
///
/// Callers establish submission order and drive the pipeline from one event
/// loop or worker. Capacity counts queued records, including a retained failed
/// batch. The owner handles upstream waits and bounds any per-record payload.
#[derive(Debug)]
pub struct CommitPipeline<Input, Committed> {
    observations: Batcher<Input>,
    committed: Batcher<Committed>,
    closed: bool,
}

impl<Input, Committed> CommitPipeline<Input, Committed> {
    pub fn new(input_capacity: NonZeroUsize, publication_capacity: NonZeroUsize) -> Self {
        Self {
            observations: Batcher::new(input_capacity, MIN_BATCH_INTERVAL),
            committed: Batcher::new(publication_capacity, Duration::ZERO),
            closed: false,
        }
    }

    /// Admit an observation with its queue-arrival time from the driver's clock.
    ///
    /// The first accepted observation starts its collection window. A rejected
    /// observation takes effect only if a later submission succeeds.
    pub fn try_push(&mut self, observation: Input, now: Instant) -> Result<(), PushError<Input>> {
        if self.closed {
            return Err(PushError::Closed(observation));
        }
        if self.observations.is_full() {
            return Err(PushError::Full(observation));
        }
        self.observations.push(observation, now);
        Ok(())
    }

    /// The earliest time to wake for pending work, or `None` while idle.
    ///
    /// The driver also wakes for newly admitted observations. When publications
    /// fill their queue, only a publication can unblock the next transaction.
    pub fn next_deadline(&self) -> Option<Instant> {
        let publish = self.committed.next_deadline();
        if self.committed.is_full() {
            return publish;
        }
        match (self.observations.next_deadline(), publish) {
            (Some(commit), Some(publish)) => Some(commit.min(publish)),
            (commit, publish) => commit.or(publish),
        }
    }

    /// Stop admitting observations and keep pending work eligible for delivery.
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Drop only observations whose transaction did not commit. Already
    /// committed records remain queued for ordered publication.
    pub(crate) fn discard_uncommitted(&mut self) {
        self.observations.clear();
    }

    /// Whether admission is closed and both queues are empty.
    pub fn is_finished(&self) -> bool {
        self.closed && self.observations.is_empty() && self.committed.is_empty()
    }

    /// Attempt at most one transaction and one publication.
    ///
    /// `commit` applies the ordered slice atomically and returns a record after
    /// successful commit. Use `Ok(None)` for a successful no-op. `publish`
    /// accepts a slice of committed records in order into the live stream.
    /// Both callbacks must allow safe retry of the same slice after an error.
    ///
    /// Use [`Instant::now`] as the clock in production. This method samples the
    /// clock again after synchronous callbacks, which may take time. Each stage
    /// spaces its attempts independently, including failures and final drains.
    pub fn drive<WriteError, PublishError>(
        &mut self,
        clock: impl Fn() -> Instant,
        commit: impl FnOnce(&[Input]) -> Result<Option<Committed>, WriteError>,
        publish: impl FnOnce(&[Committed]) -> Result<(), PublishError>,
    ) -> DriveResult<WriteError, PublishError> {
        // A full delivery queue must make room before the writer can commit.
        // Otherwise commit first so an eligible publication can include it.
        let mut publish = Some(publish);
        let mut publication = None;
        if self.committed.is_full()
            && let Some(sink) = publish.take()
        {
            publication = self.committed.run_ready(&clock, sink);
        }
        let mut transaction = None;
        if !self.committed.is_full() {
            transaction = self.observations.run_ready(&clock, commit).map(|result| {
                result.map(|record| {
                    if let Some(record) = record {
                        self.committed.push(record, clock());
                    }
                })
            });
        }
        if let Some(sink) = publish {
            publication = self.committed.run_ready(&clock, sink);
        }
        DriveResult {
            commit: transaction,
            publish: publication,
        }
    }
}

#[derive(Debug)]
struct Batcher<T> {
    queue: VecDeque<T>,
    capacity: NonZeroUsize,
    collection: Duration,
    collection_end: Option<Instant>,
    next_attempt: Option<Instant>,
    retry_len: usize,
}

impl<T> Batcher<T> {
    fn clear(&mut self) {
        self.queue.clear();
        self.collection_end = None;
        self.next_attempt = None;
        self.retry_len = 0;
    }
    fn new(capacity: NonZeroUsize, collection: Duration) -> Self {
        Self {
            queue: VecDeque::new(),
            capacity,
            collection,
            collection_end: None,
            next_attempt: None,
            retry_len: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    fn is_full(&self) -> bool {
        self.queue.len() == self.capacity.get()
    }

    fn push(&mut self, item: T, now: Instant) {
        debug_assert!(!self.is_full());
        self.collection_end.get_or_insert(now + self.collection);
        self.queue.push_back(item);
    }

    fn next_deadline(&self) -> Option<Instant> {
        if self.retry_len > 0 {
            return self.next_attempt;
        }
        self.collection_end
            .map(|end| self.next_attempt.map_or(end, |next| next.max(end)))
    }

    fn run_ready<R, E>(
        &mut self,
        clock: &impl Fn() -> Instant,
        sink: impl FnOnce(&[T]) -> Result<R, E>,
    ) -> Option<Result<R, E>> {
        let deadline = self.next_deadline()?;
        if clock() < deadline {
            return None;
        }
        if self.retry_len == 0 {
            self.retry_len = self.queue.len();
            self.collection_end = None;
        }
        let result = sink(&self.queue.make_contiguous()[..self.retry_len]);
        // Space the previous attempt's completion and the next attempt's start,
        // even when a sink performs its side effect late in the callback.
        self.next_attempt = Some(clock() + MIN_BATCH_INTERVAL);
        if result.is_ok() {
            self.queue.drain(..self.retry_len);
            self.retry_len = 0;
        }
        Some(result)
    }
}

#[cfg(test)]
mod cancellation_tests {
    use super::*;

    #[test]
    fn discard_keeps_committed_publications_and_drops_only_uncommitted_input() {
        let now = Instant::now();
        let mut pipeline = CommitPipeline::new(NonZeroUsize::MIN, NonZeroUsize::MIN);
        pipeline.try_push(1, now).unwrap();
        let first = pipeline.drive(
            || now + MIN_BATCH_INTERVAL,
            |_| Ok::<_, ()>(Some(7)),
            |_| Err::<(), _>("offline"),
        );
        assert!(first.commit.unwrap().is_ok());
        assert!(first.publish.unwrap().is_err());
        pipeline.try_push(2, now + MIN_BATCH_INTERVAL).unwrap();
        pipeline.discard_uncommitted();
        pipeline.close();
        let mut delivered = Vec::new();
        let result = pipeline.drive(
            || now + MIN_BATCH_INTERVAL * 3,
            |_| -> Result<Option<i32>, ()> { panic!("uncommitted input was retained") },
            |values| {
                delivered.extend_from_slice(values);
                Ok::<_, ()>(())
            },
        );
        assert!(result.commit.is_none());
        assert!(result.publish.unwrap().is_ok());
        assert_eq!(delivered, vec![7]);
        assert!(pipeline.is_finished());
    }
}
