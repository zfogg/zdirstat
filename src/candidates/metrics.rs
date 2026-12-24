//! Bounded, path-free telemetry for staged candidate work.
use crate::{
    index::{self, candidate_stage::CandidateSearchError},
    operation_metrics::{Active, Count, Distribution, InFlight, Size},
    telemetry::{self, KeyValue, Outcome, Severity},
};
use std::time::Instant;
static OPERATIONS: Count = Count::new("zdirstat.candidates.session.operations", "{operation}");
static DURATION: Distribution = Distribution::seconds("zdirstat.candidates.session.duration");
static ITEMS: Size = Size::new("zdirstat.candidates.session.items", "{item}");
static LIFECYCLE: Count = Count::new("zdirstat.candidates.session.lifecycle", "{event}");
static SESSIONS: InFlight = InFlight::new("zdirstat.candidates.sessions", "{session}");
pub(crate) fn session() -> Active<'static> {
    SESSIONS.enter()
}
pub(crate) fn session_event(event: &'static str, count: u64) {
    LIFECYCLE.add(count, &[KeyValue::new("candidate.session_state", event)]);
}
pub(crate) fn error(error: &index::Error) -> (&'static str, Outcome) {
    match error {
        index::Error::Conflict { .. } => ("changed", Outcome::Error),
        index::Error::Scan(error) if error.kind() == std::io::ErrorKind::Interrupted => {
            ("cancelled", Outcome::Cancelled)
        }
        index::Error::Invalid("candidate scan evidence unavailable")
        | index::Error::Invalid("candidate root identity requires a complete scan") => {
            ("unavailable", Outcome::Error)
        }
        index::Error::Invalid(_) => ("invalid", Outcome::Error),
        index::Error::LimitExceeded { .. } => ("limit", Outcome::Error),
        _ => ("error", Outcome::Error),
    }
}
pub(crate) fn search_error(error: &CandidateSearchError) -> (&'static str, Outcome) {
    match error {
        CandidateSearchError::Index(error) => self::error(error),
        CandidateSearchError::Query(crate::query::Error::Cancelled) => {
            ("cancelled", Outcome::Cancelled)
        }
        CandidateSearchError::Query(
            crate::query::Error::Changed { .. } | crate::query::Error::Restart,
        ) => ("changed", Outcome::Error),
        CandidateSearchError::Query(
            crate::query::Error::Invalid(_) | crate::query::Error::Unindexed(_),
        ) => ("invalid", Outcome::Error),
        _ => ("error", Outcome::Error),
    }
}
pub(crate) fn measure<T, E>(
    name: &'static str,
    kind: &'static str,
    phase: &'static str,
    run: impl FnOnce() -> Result<T, E>,
    classify: impl FnOnce(&Result<T, E>) -> (&'static str, Outcome),
) -> Result<T, E> {
    if !telemetry::enabled() {
        return run();
    }
    let operation = telemetry::operation_with_attributes(
        name,
        &[
            KeyValue::new("candidate.operation", kind),
            KeyValue::new("candidate.phase", phase),
        ],
    );
    let guard = operation.attach();
    let start = Instant::now();
    let result = run();
    let (label, outcome) = classify(&result);
    operation.attribute("candidate.result", label);
    let attributes = [
        KeyValue::new("candidate.operation", kind),
        KeyValue::new("candidate.phase", phase),
        KeyValue::new("candidate.result", label),
    ];
    OPERATIONS.add(1, &attributes);
    DURATION.record(start.elapsed().as_secs_f64(), &attributes);
    drop(guard);
    operation.finish(outcome);
    result
}
pub(crate) fn items(kind: &'static str, measure: &'static str, value: usize) {
    ITEMS.record(
        value as u64,
        &[
            KeyValue::new("candidate.operation", kind),
            KeyValue::new("candidate.size", measure),
        ],
    );
}
pub(crate) fn phase(name: &'static str) {
    telemetry::event(
        Severity::Info,
        "candidates.session.phase",
        &[KeyValue::new("candidate.phase", name)],
    );
}
