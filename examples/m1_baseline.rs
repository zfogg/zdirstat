//! Opt-in release-build probe for the production scanner and terminal adapter (#18).

#![forbid(unsafe_code)]

use std::{
    cell::Cell,
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    time::{Duration, Instant},
};

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend, layout::Rect};
use zdirstat::{
    palette::{ColorDepth, TerminalPalette, Theme},
    scan::NativeSnapshotProvider,
    snapshot::{LocalSnapshotProvider, Snapshot},
    tui::{self, MapApp, Options, Outcome, TerminalMapSource},
};

#[allow(dead_code)]
#[path = "../tests/support/disposable_tree.rs"]
mod disposable_tree;
#[allow(dead_code)]
#[path = "../tests/support/scenarios.rs"]
mod scenarios;
#[allow(dead_code)]
#[path = "../tests/support/snapshot.rs"]
mod snapshot;

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn positive(value: &OsStr) -> io::Result<u16> {
    value
        .to_str()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|value| *value > 0)
        .ok_or_else(|| {
            invalid(format!(
                "expected an integer from 1 to 65535, got {value:?}"
            ))
        })
}

fn main() -> Result<(), tui::FrameError> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [mode, root] if mode == "prepare-disposable" => prepare_disposable(Path::new(root))?,
        [mode, root, groups, files] if mode == "prepare-controlled" => {
            prepare_controlled(Path::new(root), positive(groups)?, positive(files)?)?;
        }
        [mode, root] if mode == "scan" => {
            let started = Instant::now();
            let snapshot = NativeSnapshotProvider.open(Path::new(root))?;
            report_scan(&snapshot, started.elapsed());
        }
        [mode, root, columns, rows] if mode == "first-map" => {
            let area = Rect::new(0, 0, positive(columns)?, positive(rows)?);
            let started = Instant::now();
            let snapshot = NativeSnapshotProvider.open(Path::new(root))?;
            let scan = started.elapsed();
            let mut app = MapApp::new(&snapshot, Options::default(), renderer());
            let bytes = Cell::new(0);
            let mut terminal = counted_terminal(area, &bytes)?;
            let draw_started = Instant::now();
            terminal.try_draw(|frame| app.draw(frame, 2.0).map_err(io::Error::other))?;
            let draw = draw_started.elapsed();
            let total = started.elapsed();
            report_scan(&snapshot, scan);
            report_draw("first-map", area, draw, bytes.get());
            println!("scan_to_map_us={}", total.as_micros());
        }
        [mode, columns, rows, iterations] if mode == "fixture-draw" => {
            let area = Rect::new(0, 0, positive(columns)?, positive(rows)?);
            fixture_draw(area, positive(iterations)?)?;
        }
        [mode, root] if mode == "interactive" => {
            let snapshot = NativeSnapshotProvider.open(Path::new(root))?;
            tui::run(&snapshot, Options::default(), renderer())?;
        }
        [mode] if mode == "fixture-interactive" => {
            let snapshot = mixed_fixture();
            tui::run(&snapshot, Options::default(), renderer())?;
        }
        _ => {
            return Err(invalid(
                "usage: m1_baseline prepare-disposable NEW_ROOT | \
                 prepare-controlled NEW_ROOT GROUPS FILES_PER_LEAF | scan ROOT | \
                 first-map ROOT COLS ROWS | fixture-draw COLS ROWS ITERATIONS | \
                 interactive ROOT | fixture-interactive",
            )
            .into());
        }
    }
    Ok(())
}

fn prepare_disposable(root: &Path) -> io::Result<()> {
    fs::create_dir(root)?;
    let fixture = disposable_tree::DisposableTree::new_in(root)?;
    fs::rename(fixture.root(), root.join("tree"))?;
    println!("hard_link={} sparse={}", fixture.hard_link, fixture.sparse);
    Ok(())
}

fn prepare_controlled(root: &Path, groups: u16, files_per_leaf: u16) -> io::Result<()> {
    // Match the #2 common workload. Every file holds nonzero data and is a separate object.
    let files = u64::from(groups) * u64::from(files_per_leaf);
    if files > 4_000_000 {
        return Err(invalid("controlled tree is limited to 4,000,000 files"));
    }
    fs::create_dir(root)?;
    for group in 0..groups {
        let branch = root.join(format!("group-{group:05}"));
        let directory = branch.join("nested");
        fs::create_dir(&branch)?;
        fs::create_dir(&directory)?;
        for index in 0..files_per_leaf {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(directory.join(format!("entry-{index:05}")))?
                .write_all(&[0x5a; 8192])?;
        }
    }
    println!("files={files} directories={}", u64::from(groups) * 2);
    Ok(())
}

fn report_scan(snapshot: &Snapshot, duration: Duration) {
    let root = snapshot.root();
    println!(
        "scan_us={} files={} directories={} apparent={:?} allocated={:?} coverage={} issues={}",
        duration.as_micros(),
        root.descendants.files,
        root.descendants.directories,
        root.subtree_bytes.apparent,
        root.subtree_bytes.allocated,
        root.coverage.as_str(),
        snapshot.issues().len(),
    );
}

fn renderer() -> TerminalMapSource {
    TerminalMapSource::new(TerminalPalette {
        theme: Theme::Dark,
        depth: ColorDepth::TrueColor,
    })
}

fn mixed_fixture() -> Snapshot {
    scenarios::mixed_snapshot(
        Path::new("mixed-fixture"),
        scenarios::MixedRevision::Initial,
    )
}

struct CountBytes<'a>(&'a Cell<usize>);

impl Write for CountBytes<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.set(self.0.get() + bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn counted_terminal(
    area: Rect,
    bytes: &Cell<usize>,
) -> io::Result<Terminal<CrosstermBackend<CountBytes<'_>>>> {
    Terminal::with_options(
        CrosstermBackend::new(CountBytes(bytes)),
        TerminalOptions {
            viewport: Viewport::Fixed(area),
        },
    )
}

fn report_draw(phase: &str, area: Rect, duration: Duration, bytes: usize) {
    println!(
        "phase={phase} columns={} rows={} elapsed_us={} bytes={bytes}",
        area.width,
        area.height,
        duration.as_micros(),
    );
}

fn fixture_draw(area: Rect, iterations: u16) -> Result<(), tui::FrameError> {
    let snapshot = mixed_fixture();
    let mut app = MapApp::new(&snapshot, Options::default(), renderer());
    let bytes = Cell::new(0);
    let mut terminal = counted_terminal(area, &bytes)?;
    terminal.try_draw(|frame| app.draw(frame, 2.0).map_err(io::Error::other))?;
    for _ in 0..iterations {
        // Alternate zoom in/out and sample the incremental buffer diff for each action.
        for key in ['+', '-'] {
            bytes.set(0);
            let event = Event::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE));
            let input_started = Instant::now();
            if app.event(event, area, 2.0)? != Outcome::Redraw {
                return Err(io::Error::other("fixture zoom did not request a redraw").into());
            }
            let draw_started = Instant::now();
            terminal.try_draw(|frame| app.draw(frame, 2.0).map_err(io::Error::other))?;
            let draw = draw_started.elapsed();
            let input = input_started.elapsed();
            report_draw("draw", area, draw, bytes.get());
            report_draw("input-to-frame", area, input, bytes.get());
        }
    }
    Ok(())
}
