use std::{collections::BTreeMap, time::Instant};

use crate::{
    operation_metrics::{Count, Distribution, InFlight, Size},
    snapshot::Bytes,
    telemetry::{self, KeyValue, Outcome, Severity},
};

use super::{CleanupMode, CleanupOutcome, CleanupPlan, CleanupResults, CleanupTarget};

static PLAN_COUNT: Count = Count::new("zdirstat.cleanup.plan.count", "{plan}");
static PLAN_DURATION: Distribution = Distribution::seconds("zdirstat.cleanup.plan.duration");
static PLAN_TARGETS: Size = Size::new("zdirstat.cleanup.plan.targets", "{target}");
static PLAN_MEMBERS: Size = Size::new("zdirstat.cleanup.plan.members", "{path}");
static PLAN_ALLOCATED: Size = Size::new("zdirstat.cleanup.plan.allocated", "By");
static CONFIRMATION_COUNT: Count = Count::new("zdirstat.cleanup.confirmation.count", "{decision}");
static EXECUTE_DURATION: Distribution = Distribution::seconds("zdirstat.cleanup.execute.duration");
static EXECUTE_ACTIVE: InFlight = InFlight::new("zdirstat.cleanup.execute.active", "{plan}");
static TARGET_COUNT: Count = Count::new("zdirstat.cleanup.target.count", "{target}");
static CHANGED_COUNT: Size = Size::new("zdirstat.cleanup.changed_paths", "{path}");
static REFRESH_COUNT: Count = Count::new("zdirstat.cleanup.refresh.count", "{root}");
static REFRESH_DURATION: Distribution = Distribution::seconds("zdirstat.cleanup.refresh.duration");

fn mode_label(mode: CleanupMode) -> KeyValue {
    KeyValue::new(
        "cleanup.mode",
        match mode {
            CleanupMode::Trash => "trash",
            CleanupMode::Permanent => "permanent",
        },
    )
}

pub(super) fn indexed_docker_target(mode: CleanupMode, outcome: &CleanupOutcome) {
    if !telemetry::enabled() {
        return;
    }
    let label = match outcome {
        CleanupOutcome::Trashed => "trashed",
        CleanupOutcome::Removed => "removed",
        CleanupOutcome::Gone => "gone",
        CleanupOutcome::Changed(_) => "changed",
        CleanupOutcome::Blocked(_) => "blocked",
        CleanupOutcome::Failed(_) => "failed",
    };
    TARGET_COUNT.add(
        1,
        &[
            mode_label(mode),
            KeyValue::new("cleanup.target.kind", "docker"),
            KeyValue::new("cleanup.outcome", label),
        ],
    );
}

pub(super) fn plan(mode: CleanupMode, run: impl FnOnce() -> CleanupPlan) -> CleanupPlan {
    if !telemetry::enabled() {
        return run();
    }
    let start = Instant::now();
    let attributes = [mode_label(mode)];
    let operation = telemetry::operation_with_attributes("cleanup.plan", &attributes);
    let attached = operation.attach();
    let plan = run();
    drop(attached);
    let blocked = plan
        .rows()
        .iter()
        .filter(|row| row.blocked.is_some())
        .count();
    let outcome = match (plan.rows().len(), blocked) {
        (0, _) => "empty",
        (count, blocked) if count == blocked => "blocked",
        (_, 0) => "reviewable",
        _ => "partial",
    };
    let labels = [mode_label(mode), KeyValue::new("cleanup.outcome", outcome)];
    PLAN_COUNT.add(1, &labels);
    PLAN_DURATION.record(start.elapsed().as_secs_f64(), &labels);
    PLAN_TARGETS.record(plan.rows().len() as u64, &labels);
    PLAN_MEMBERS.record(
        plan.rows().iter().map(|row| row.members.len() as u64).sum(),
        &labels,
    );
    match plan.filesystem_estimate() {
        Bytes::Known(bytes) | Bytes::Partial(bytes)
            if plan.rows().iter().any(|row| {
                matches!(row.target, CleanupTarget::Filesystem(_)) && row.blocked.is_none()
            }) =>
        {
            let coverage = if matches!(plan.filesystem_estimate(), Bytes::Partial(_)) {
                "partial"
            } else {
                "known"
            };
            PLAN_ALLOCATED.record(
                bytes,
                &[
                    mode_label(mode),
                    KeyValue::new("estimate.coverage", coverage),
                ],
            );
        }
        _ => {}
    }
    if blocked != 0 {
        operation.event(Severity::Warn, "cleanup.plan.blocked_targets", &labels);
    }
    operation.finish(Outcome::Success);
    plan
}

pub(super) fn confirmation(mode: CleanupMode, accepted: bool, blank: bool) {
    if !telemetry::enabled() {
        return;
    }
    let (label, outcome) = if accepted {
        ("accepted", Outcome::Success)
    } else if blank {
        ("cancelled", Outcome::Cancelled)
    } else {
        ("rejected", Outcome::Error)
    };
    let attributes = [mode_label(mode), KeyValue::new("cleanup.outcome", label)];
    let operation = telemetry::operation_with_attributes("cleanup.confirmation", &attributes);
    CONFIRMATION_COUNT.add(1, &attributes);
    operation.finish(outcome);
}

pub(super) fn execute(mode: CleanupMode, run: impl FnOnce() -> CleanupResults) -> CleanupResults {
    if !telemetry::enabled() {
        return run();
    }
    let start = Instant::now();
    let _active = EXECUTE_ACTIVE.enter();
    let operation = telemetry::operation_with_attributes("cleanup.execute", &[mode_label(mode)]);
    let attached = operation.attach();
    let results = run();
    drop(attached);

    let mut groups = BTreeMap::new();
    let mut successes = 0;
    let mut failed_targets = 0i64;
    let mut changed_paths = 0;
    for item in &results.items {
        let label = match item.outcome {
            CleanupOutcome::Trashed => "trashed",
            CleanupOutcome::Removed => "removed",
            CleanupOutcome::Gone => "gone",
            CleanupOutcome::Changed(_) => "changed",
            CleanupOutcome::Blocked(_) => "blocked",
            CleanupOutcome::Failed(_) => {
                failed_targets += 1;
                "failed"
            }
        };
        let target = match item.target {
            CleanupTarget::Filesystem(_) => "filesystem",
            CleanupTarget::Docker(_) => "docker",
        };
        successes += usize::from(matches!(
            item.outcome,
            CleanupOutcome::Trashed | CleanupOutcome::Removed
        ));
        changed_paths += item.changed_paths.len() as u64;
        *groups.entry((target, label)).or_insert(0u64) += 1;
    }
    for ((target, outcome), count) in groups {
        let attributes = [
            mode_label(mode),
            KeyValue::new("cleanup.target.kind", target),
            KeyValue::new("cleanup.outcome", outcome),
        ];
        TARGET_COUNT.add(count, &attributes);
        if matches!(outcome, "changed" | "blocked" | "failed") {
            operation.event(Severity::Warn, "cleanup.target.unresolved", &attributes);
        }
    }
    let failed =
        successes != results.items.len() || results.refresh.iter().any(|root| root.error.is_some());
    let label = if !failed {
        "success"
    } else if successes != 0 || changed_paths != 0 {
        "partial"
    } else {
        "failed"
    };
    let attributes = [mode_label(mode), KeyValue::new("cleanup.outcome", label)];
    operation.attribute("cleanup.outcome", label);
    operation.attribute("cleanup.failed_targets", failed_targets);
    EXECUTE_DURATION.record(start.elapsed().as_secs_f64(), &attributes);
    CHANGED_COUNT.record(changed_paths, &attributes);
    if failed {
        operation.event(Severity::Warn, "cleanup.execute.unresolved", &attributes);
    }
    operation.finish(if failed {
        Outcome::Error
    } else {
        Outcome::Success
    });
    results
}

pub(super) fn refresh(
    mode: CleanupMode,
    scope_valid: bool,
    run: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if !telemetry::enabled() {
        return run();
    }
    let start = Instant::now();
    let operation = telemetry::operation_with_attributes("cleanup.refresh", &[mode_label(mode)]);
    let attached = operation.attach();
    let error = run();
    drop(attached);
    let label = if !scope_valid {
        "scope_changed"
    } else if error.is_some() {
        "failed"
    } else {
        "callback_accepted"
    };
    let attributes = [mode_label(mode), KeyValue::new("cleanup.outcome", label)];
    operation.attribute("cleanup.outcome", label);
    REFRESH_COUNT.add(1, &attributes);
    REFRESH_DURATION.record(start.elapsed().as_secs_f64(), &attributes);
    operation.finish(if error.is_some() {
        Outcome::Error
    } else {
        Outcome::Success
    });
    error
}

pub(super) fn indexed_execute(
    mode: CleanupMode,
    run: impl FnOnce() -> std::io::Result<super::IndexedCleanupResults>,
) -> std::io::Result<super::IndexedCleanupResults> {
    if !telemetry::enabled() {
        return run();
    }
    let start = Instant::now();
    let _active = EXECUTE_ACTIVE.enter();
    let operation = telemetry::operation_with_attributes("cleanup.execute", &[mode_label(mode)]);
    let attached = operation.attach();
    let result = run();
    drop(attached);

    let mut failed_targets = 0;
    let mut changed = 0;
    let mut successes = 0;
    let mut unresolved = true;
    let mut execution_error = false;
    if let Ok(results) = &result {
        execution_error = results.execution_error.is_some();
        if let Ok(totals) = results.telemetry_totals() {
            for (outcome, count) in ["trashed", "removed", "gone", "changed", "blocked", "failed"]
                .into_iter()
                .zip(totals.counts)
            {
                if count != 0 {
                    TARGET_COUNT.add(
                        count,
                        &[
                            mode_label(mode),
                            KeyValue::new("cleanup.target.kind", "filesystem"),
                            KeyValue::new("cleanup.outcome", outcome),
                        ],
                    );
                }
            }
            successes = totals.counts[0] + totals.counts[1];
            failed_targets = totals.counts[5];
            changed = totals.changed;
            unresolved = totals.pending != 0
                || totals.counts[2..].iter().any(|count| *count != 0)
                || results.execution_error.is_some()
                || results.refresh_error.is_some();
        }
    }
    let label = if !unresolved {
        "success"
    } else if successes != 0 || changed != 0 {
        "partial"
    } else {
        "failed"
    };
    let attributes = [mode_label(mode), KeyValue::new("cleanup.outcome", label)];
    EXECUTE_DURATION.record(start.elapsed().as_secs_f64(), &attributes);
    CHANGED_COUNT.record(changed, &attributes);
    operation.attribute("cleanup.outcome", label);
    operation.attribute("cleanup.execution_error", execution_error);
    operation.attribute(
        "cleanup.failed_targets",
        i64::try_from(failed_targets).unwrap_or(i64::MAX),
    );
    if unresolved {
        operation.event(Severity::Warn, "cleanup.execute.unresolved", &attributes);
    }
    operation.finish(if unresolved {
        Outcome::Error
    } else {
        Outcome::Success
    });
    result
}
