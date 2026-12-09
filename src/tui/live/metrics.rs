use std::time::Duration;

use crate::{
    index::Revision,
    operation_metrics::{Count, Distribution, Level, Size},
    telemetry::{self, KeyValue, Outcome, Severity},
};

static COMMITS: Count = Count::new("zdirstat.tui.live.commits", "{commit}");
static APPLY_TIME: Distribution = Distribution::seconds("zdirstat.tui.live.apply.duration");
static DELTA_ENTRIES: Size = Size::new("zdirstat.tui.live.delta.entries", "{entry}");
static MATERIALIZE_TIME: Distribution =
    Distribution::seconds("zdirstat.tui.live.materialize.duration");
static SNAPSHOT_ENTRIES: Size = Size::new("zdirstat.tui.live.snapshot.entries", "{entry}");
static FIRST_SNAPSHOT: Distribution =
    Distribution::seconds("zdirstat.tui.live.first_snapshot.duration");
static APPLIED: Level = Level::new("zdirstat.tui.live.revision.applied", "{revision}");
static PENDING: Level = Level::new("zdirstat.tui.live.materialize.pending", "{revision}");
static CONNECTION: Level = Level::new("zdirstat.tui.live.connected", "1");
static DISCONNECTED_TIME: Distribution =
    Distribution::seconds("zdirstat.tui.live.disconnected.duration");
static RECOVERIES: Count = Count::new("zdirstat.tui.live.recovery", "{transition}");

pub(super) fn applied(entries: Option<usize>, duration: Duration, successful: bool) {
    if telemetry::enabled() {
        let labels = [
            KeyValue::new(
                "live.delta.scope",
                if entries.is_some() { "root" } else { "other" },
            ),
            KeyValue::new("operation.outcome", outcome(successful)),
        ];
        COMMITS.add(1, &labels);
        APPLY_TIME.record(duration.as_secs_f64(), &labels);
        if let Some(entries) = entries {
            DELTA_ENTRIES.record(entries as u64, &[]);
        }
    }
}

pub(super) fn materialized(duration: Duration, successful: bool) {
    if telemetry::enabled() {
        MATERIALIZE_TIME.record(
            duration.as_secs_f64(),
            &[KeyValue::new("operation.outcome", outcome(successful))],
        );
    }
}

pub(super) fn snapshot(entries: usize, source: &'static str) {
    if telemetry::enabled() {
        SNAPSHOT_ENTRIES.record(
            entries as u64,
            &[KeyValue::new("live.snapshot.source", source)],
        );
    }
}

pub(super) fn first_snapshot(duration: Duration) {
    FIRST_SNAPSHOT.record(duration.as_secs_f64(), &[]);
}

pub(super) fn watermarks(applied: Revision, materialized: Option<Revision>) {
    APPLIED.record(applied.0, &[]);
    PENDING.record(
        applied
            .0
            .saturating_sub(materialized.map_or(applied.0, |rev| rev.0)),
        &[],
    );
}

pub(super) fn connected(active: bool) {
    CONNECTION.record(u64::from(active), &[]);
}

pub(super) fn reconnected(elapsed: Duration) {
    DISCONNECTED_TIME.record(elapsed.as_secs_f64(), &[]);
}

#[derive(Clone, Copy)]
pub(super) enum Recovery {
    SnapshotFailure,
    SubscribeFailure,
    RefreshFailure,
    MaterializeFailure,
    InvalidCommit,
    StreamGap,
    StreamClosed,
}

pub(super) fn recovery(reason: Recovery, transition: bool) {
    if telemetry::enabled() {
        let reason = match reason {
            Recovery::SnapshotFailure => "snapshot_failure",
            Recovery::SubscribeFailure => "subscribe_failure",
            Recovery::RefreshFailure => "refresh_failure",
            Recovery::MaterializeFailure => "materialize_failure",
            Recovery::InvalidCommit => "invalid_commit",
            Recovery::StreamGap => "stream_gap",
            Recovery::StreamClosed => "stream_closed",
        };
        let attrs = [KeyValue::new("live.recovery.reason", reason)];
        RECOVERIES.add(1, &attrs);
        connected(false);
        if transition {
            let operation = telemetry::operation_with_attributes("tui.live.recover", &attrs);
            operation.event(Severity::Warn, "tui.live.disconnected", &attrs);
            operation.finish(Outcome::Error);
        }
    }
}

fn outcome(successful: bool) -> &'static str {
    if successful { "success" } else { "error" }
}
