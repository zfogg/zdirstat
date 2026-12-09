use std::time::Instant;

use crossterm::event::Event;

use crate::{
    index::Revision,
    operation_metrics::{Count, Distribution, Level},
    telemetry::{self, KeyValue},
};

static FRAMES: Count = Count::new("zdirstat.tui.frames", "{frame}");
static RENDER_TIME: Distribution = Distribution::seconds("zdirstat.tui.render.duration");
static INPUT: Count = Count::new("zdirstat.tui.input.events", "{event}");
static INPUT_TIME: Distribution = Distribution::seconds("zdirstat.tui.input.duration");
static COALESCED: Count = Count::new("zdirstat.tui.frames.coalesced", "{frame}");
static PANES: Count = Count::new("zdirstat.tui.panes", "{transition}");
static DIMENSIONS: Level = Level::new("zdirstat.tui.viewport", "{cell}");
static DISPLAYED: Level = Level::new("zdirstat.tui.live.revision.displayed", "{revision}");

pub(super) fn render<T, E>(
    pane: &'static str,
    draw: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if !telemetry::enabled() {
        return draw();
    }
    let started = Instant::now();
    let result = draw();
    let labels = [
        KeyValue::new("tui.pane", pane),
        KeyValue::new(
            "operation.outcome",
            if result.is_ok() { "success" } else { "error" },
        ),
    ];
    FRAMES.add(1, &labels);
    RENDER_TIME.record(started.elapsed().as_secs_f64(), &labels);
    result
}

pub(super) fn event_kind(event: &Event) -> &'static str {
    match event {
        Event::Key(_) => "key",
        Event::Mouse(_) => "mouse",
        Event::Resize(..) => "resize",
        Event::Paste(_) => "paste",
        Event::FocusGained | Event::FocusLost => "focus",
    }
}

pub(super) fn input<T>(pane: &'static str, kind: &'static str, handle: impl FnOnce() -> T) -> T {
    if !telemetry::enabled() {
        return handle();
    }
    let started = Instant::now();
    let result = handle();
    let labels = [
        KeyValue::new("tui.pane", pane),
        KeyValue::new("tui.event", kind),
    ];
    INPUT.add(1, &labels);
    INPUT_TIME.record(started.elapsed().as_secs_f64(), &labels);
    result
}

pub(super) fn enter(pane: &'static str) {
    PANES.add(1, &[KeyValue::new("tui.pane", pane)]);
}

pub(super) fn invalidate(dirty: &mut bool, pane: &'static str) {
    if *dirty {
        COALESCED.add(1, &[KeyValue::new("tui.pane", pane)]);
    }
    *dirty = true;
}

pub(super) fn viewport(width: u16, height: u16) {
    if telemetry::enabled() {
        DIMENSIONS.record(width.into(), &[KeyValue::new("tui.axis", "columns")]);
        DIMENSIONS.record(height.into(), &[KeyValue::new("tui.axis", "rows")]);
    }
}

pub(super) fn displayed(revision: Option<Revision>) {
    DISPLAYED.record(revision.map_or(0, |rev| rev.0), &[]);
}
