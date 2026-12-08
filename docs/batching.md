# Index write and live delivery batching

`zdirstat::utils::batcher` owns the scheduling policy shared by the index
writer and live publisher. Both stages use the same fixed minimum interval of
16,666,667 ns, the whole-nanosecond ceiling of 1/60 s. The monotonic time comes
from `Instant::now` in production and can be supplied by a controlled clock in
tests. The driver sleeps until the next deadline or an incoming observation.

Use `CommitPipeline<Input, Committed>` with nonzero input and publication
capacities. A single owner admits observations with
`try_push(observation, now)`, in the order they should reach the index.
`drive(&clock, commit, publish)` takes two synchronous callbacks:

- `commit: FnOnce(&[Input]) -> Result<Option<Committed>, WriteError>` applies
  the ordered slice atomically. Return the revision and its changes only
  after the transaction commits. `Ok(None)` means there is no revision to
  publish. An error aborts the entire transaction and retains the slice for
  retry. For a permanently invalid observation, isolate and reject that input
  inside the transaction so valid neighbors can still commit in order. Surface
  per-input rejections to the caller after the surrounding transaction succeeds.
- `publish: FnOnce(&[Committed]) -> Result<(), PublishError>` accepts the
  ordered slice into the live stream's bounded delivery or replay mechanism.
  Subscriber fan-out, acknowledgments, and disconnect/replay are transport
  responsibilities. Return an error only if the slice can safely be retried as
  a unit.

`drive` reports each attempted operation separately. A failed attempt keeps
the same batch at the front of its queue. Failed transactions never enter the
publication queue. A full publication queue pauses commits until it has room.
An input queue rejection returns ownership of the observation, so producers can
wait and retry. Queue capacities count observations and committed records,
respectively. Callers provide bounded upstream queues and bound payload sizes
where required.

`next_deadline()` reports the earliest instant at which the driver can make
progress. The observation window opens with the first accepted item in an
empty batch. The publication stage uses that collection time already spent by
the writer, so its first committed record can publish immediately. Each
stage separately spaces attempts by the minimum interval after the preceding
callback returned. This still caps the rate when callback latency varies and
prevents a tight retry loop. No periodic tick is needed when idle.

On shutdown, stop admission with `close()` and keep driving until
`is_finished()` is true. Final batches and retries obey the same deadlines.
Persistent errors remain visible and leave their batches pending, so the
owner can surface a failed shutdown. The queues hold in-memory work. The index
and stream owners handle durable recovery from an interrupted process and use
committed revisions to recover or resnapshot a subscriber after a gap.
