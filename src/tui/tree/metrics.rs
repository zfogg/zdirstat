//! Tree work and measurements with no path or query attributes.

use std::time::Instant;

use crate::{
    operation_metrics::{Count, Distribution, Level, Size},
    telemetry::{self, KeyValue, Outcome, Severity},
};

use super::{Expansion, TreeAction, TreeMotion};

static ACTIONS: Count = Count::new("zdirstat.tui.tree.actions", "{action}");
static REBUILD_DURATION: Distribution = Distribution::seconds("zdirstat.tui.tree.rebuild.duration");
static REBUILT_ROWS: Size = Size::new("zdirstat.tui.tree.rebuild.rows", "{row}");
static SEARCH_DURATION: Distribution = Distribution::seconds("zdirstat.tui.tree.search.duration");
static SEARCH_SCANNED: Size = Size::new("zdirstat.tui.tree.search.scanned", "{entry}");
static SEARCH_MATCHES: Size = Size::new("zdirstat.tui.tree.search.matches", "{entry}");
static VIEWPORT_DURATION: Distribution =
    Distribution::seconds("zdirstat.tui.tree.viewport.duration");
static VIEWPORT_ROWS: Size = Size::new("zdirstat.tui.tree.viewport.rows", "{row}");
static MARKS: Level = Level::new("zdirstat.tui.tree.marks", "{path}");

pub(super) fn start() -> Option<Instant> {
    telemetry::enabled().then(Instant::now)
}

pub(super) fn rebuilt(started: Option<Instant>, rows: usize) {
    if let Some(started) = started {
        REBUILD_DURATION.record(started.elapsed().as_secs_f64(), &[]);
        REBUILT_ROWS.record(rows as u64, &[]);
    }
}

pub(super) fn searched(started: Option<Instant>, scanned: usize, matches: usize) {
    if let Some(started) = started {
        SEARCH_DURATION.record(started.elapsed().as_secs_f64(), &[]);
        SEARCH_SCANNED.record(scanned as u64, &[]);
        SEARCH_MATCHES.record(matches as u64, &[]);
    }
}

pub(super) fn painted(started: Option<Instant>, rows: usize) {
    if let Some(started) = started {
        VIEWPORT_DURATION.record(started.elapsed().as_secs_f64(), &[]);
        VIEWPORT_ROWS.record(rows as u64, &[]);
    }
}

/// Record explicit cleanup marks for the active source; cohorts and fallback targets
/// are counted by their own providers.
pub fn record_mark_state(resolved: usize, unresolved: usize) {
    if telemetry::enabled() {
        MARKS.record(
            resolved as u64,
            &[KeyValue::new("tree.mark.state", "resolved")],
        );
        MARKS.record(
            unresolved as u64,
            &[KeyValue::new("tree.mark.state", "unresolved")],
        );
    }
}

pub(super) struct ActionObservation {
    kind: &'static str,
    operation: Option<telemetry::Operation>,
}

impl ActionObservation {
    pub(super) fn start(action: &TreeAction) -> Self {
        use TreeAction::*;
        let (kind, name) = match action {
            Move(TreeMotion::PageUp | TreeMotion::PageDown) => ("page", None),
            Move(TreeMotion::First | TreeMotion::Last) => ("boundary", None),
            Move(TreeMotion::NextMatch | TreeMotion::PreviousMatch) => ("match", None),
            Move(_) => ("move", None),
            Reveal(_) => ("reveal", Some("tui.tree.reveal")),
            SetExpanded(mode) => {
                let kind = match mode {
                    Expansion::Toggle => "toggle_expansion",
                    Expansion::Expand => "expand",
                    Expansion::Collapse => "collapse",
                    Expansion::ExpandRecursively => "expand_all",
                    Expansion::CollapseRecursively => "collapse_all",
                };
                (kind, Some("tui.tree.expansion"))
            }
            SetSort(_) => ("sort", Some("tui.tree.sort")),
            SetQuery(query) if query.text.is_empty() => ("clear_search", Some("tui.tree.query")),
            SetQuery(query) if query.pattern => ("search_pattern", Some("tui.tree.query")),
            SetQuery(_) => ("search_literal", Some("tui.tree.query")),
            ToggleMark => ("mark", None),
            ReviewCleanup(_) => ("review", None),
        };
        Self {
            kind,
            operation: name.map(|name| {
                telemetry::operation_with_attributes(name, &[KeyValue::new("tree.action", kind)])
            }),
        }
    }

    pub(super) fn finish(self, outcome: &'static str, valid: bool, matches: usize) {
        ACTIONS.add(
            1,
            &[
                KeyValue::new("tree.action", self.kind),
                KeyValue::new("tree.outcome", outcome),
            ],
        );
        if let Some(operation) = self.operation {
            operation.attribute("tree.outcome", outcome);
            if valid
                && matches!(
                    self.kind,
                    "search_literal" | "search_pattern" | "clear_search"
                )
            {
                operation.event(
                    Severity::Info,
                    "tui.tree.query.finished",
                    &[KeyValue::new("tree.match_count", matches as i64)],
                );
            }
            operation.finish(if valid {
                Outcome::Success
            } else {
                Outcome::Error
            });
        }
    }
}
