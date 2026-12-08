//! Repeatable #22 experiment using the shipped map and named acceptance fixtures.
#![allow(dead_code)] // The shared fixture modules also serve the integration tests.

mod bench;
#[path = "../../tests/support/disposable_tree.rs"]
mod disposable_tree;
mod events;
mod model;
#[path = "../../tests/support/scenarios.rs"]
mod scenarios;
#[path = "../../tests/support/snapshot.rs"]
mod snapshot;

use std::{io, path::Path};

use zdirstat::{
    palette::{ColorDepth, TerminalPalette, Theme},
    snapshot::Snapshot,
    tui::{
        self, FrameError, FrameRequest, FrameSource, Glyphs, MapFrame, Options, TerminalMapSource,
    },
};

fn main() -> Result<(), FrameError> {
    let mut arguments = std::env::args().skip(1);
    let mode = arguments.next().unwrap_or_else(|| "map".to_owned());
    let mut options = Options::default();
    let mut theme = Theme::Dark;
    let mut depth = ColorDepth::TrueColor;
    let mut crowded = false;
    for argument in arguments {
        match argument.as_str() {
            "--crowded" => crowded = true,
            "--ascii" => options.glyphs = Glyphs::Ascii,
            "--light" => theme = Theme::Light,
            "--mono" => depth = ColorDepth::Monochrome,
            "--keyboard" => options.mouse = false,
            _ => return Err(io::Error::other(format!("unknown option {argument}")).into()),
        }
    }
    if mode == "osc" || mode == "input" {
        return events::inspect(mode == "osc");
    }
    let snapshot = if crowded {
        scenarios::crowded_snapshot(Path::new("crowded-fixture"))
    } else {
        scenarios::mixed_snapshot(
            Path::new("mixed-fixture"),
            scenarios::MixedRevision::Initial,
        )
    };
    let palette = TerminalPalette { theme, depth };
    let source = TerminalMapSource::new(palette);
    match mode.as_str() {
        "map" => tui::run(&snapshot, options, source),
        "fault" => tui::run(&snapshot, options, FaultAfterInitialFrame(source, false)),
        "bench" => bench::run(&snapshot, options, palette),
        _ => Err(io::Error::other("expected map, fault, bench, input or osc").into()),
    }
}

/// Let the first frame reach the screen. Zoom to cause a second layout request.
struct FaultAfterInitialFrame(TerminalMapSource, bool);

impl FrameSource for FaultAfterInitialFrame {
    fn frame(
        &mut self,
        snapshot: &Snapshot,
        request: FrameRequest,
    ) -> Result<MapFrame, FrameError> {
        if std::mem::replace(&mut self.1, true) {
            return Err(io::Error::other("injected map layout error").into());
        }
        self.0.frame(snapshot, request)
    }

    fn style(&self, role: zdirstat::map::StyleRole) -> Option<ratatui::style::Style> {
        self.0.style(role)
    }
}
