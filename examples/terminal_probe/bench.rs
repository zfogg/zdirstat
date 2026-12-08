use std::{
    cell::Cell,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use crossterm::{
    cursor::Show,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{Terminal, backend::CrosstermBackend, layout::Rect, style::Style};
use zdirstat::{
    map::TerminalMetrics,
    snapshot::Snapshot,
    tui::{FrameError, MapApp, Options, Outcome, TerminalMapSource},
};

use super::events::RawMode;

const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const REVISION_INTERVAL: Duration = Duration::from_millis(2);
const REVISIONS: u32 = 240;
const ACTIVE: Duration = Duration::from_millis(850);
const IDLE: Duration = Duration::from_millis(200);

#[derive(Default)]
struct Revisions {
    applied: Vec<u32>,
    presented: u32,
}

impl Revisions {
    fn apply(&mut self, revision: u32) -> io::Result<()> {
        if revision != self.latest() + 1 {
            return Err(io::Error::other("out-of-order revision"));
        }
        self.applied.push(revision);
        Ok(())
    }

    fn latest(&self) -> u32 {
        self.applied.last().copied().unwrap_or_default()
    }

    fn present(&mut self) -> u32 {
        let current = self.latest();
        let coalesced = current - self.presented;
        self.presented = current;
        coalesced
    }
}

struct ByteCounter<'a> {
    stdout: io::Stdout,
    count: &'a Cell<usize>,
}

impl Write for ByteCounter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let accepted = self.stdout.write(buf)?;
        self.count.set(self.count.get() + accepted);
        Ok(accepted)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdout.flush()
    }
}

pub fn run(
    snapshot: &Snapshot,
    options: Options,
    source: TerminalMapSource,
) -> Result<(), FrameError> {
    let mut stdout = io::stdout();
    if !io::stdin().is_terminal() || !stdout.is_terminal() {
        return Err(io::Error::other("the benchmark requires a terminal").into());
    }
    let raw = RawMode::enter()?;
    let result = (|| {
        execute!(stdout, EnterAlternateScreen)?;
        measure(MapApp::new(snapshot, options, source))
    })();
    let screen = execute!(stdout, LeaveAlternateScreen, Show);
    let mode = raw.restore();
    screen?;
    mode?;
    let samples = result?;
    for sample in samples {
        println!("{sample}");
    }
    Ok(())
}

fn measure(mut app: MapApp<'_, TerminalMapSource>) -> Result<Vec<String>, FrameError> {
    wait_for_start()?;
    let count = Cell::new(0);
    let mut terminal = Terminal::new(CrosstermBackend::new(ByteCounter {
        stdout: io::stdout(),
        count: &count,
    }))?;
    let size = terminal.size()?;
    let area = Rect::new(0, 0, size.width, size.height);
    let window = terminal::window_size();
    let pixels = window.as_ref().ok().and_then(|size| {
        (size.columns == area.width && size.rows == area.height)
            .then_some((size.width, size.height))
    });
    let aspect = TerminalMetrics::from_viewport(area.width, area.height, pixels)
        .bounds(1, 1)
        .bottom;
    let mut report = vec![format!(
        "os={} arch={} size={}x{} window={window:?} aspect={aspect:.2}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        area.width,
        area.height,
    )];
    let mut revisions = Revisions::default();
    let mut largest_batch = 0;
    let mut revision_draws = 0;
    let mut input_during_burst = 0;
    let mut inputs: Vec<Instant> = Vec::new();
    let mut draws = Vec::new();
    let mut latencies = Vec::new();
    let mut bytes = Vec::new();
    let mut dirty = true;
    let mut idle_draws = 0;
    let mut first = None;
    let start = Instant::now();
    let mut next_draw = start;
    while start.elapsed() < ACTIVE + IDLE {
        let now = Instant::now();
        while revisions.latest() < REVISIONS
            && start + REVISION_INTERVAL * (revisions.latest() + 1) <= now
        {
            revisions.apply(revisions.latest() + 1)?;
            dirty = true;
        }
        if dirty && now >= next_draw {
            let before = count.get();
            terminal.try_draw(|frame| -> io::Result<()> {
                app.draw(frame, aspect).map_err(io::Error::other)?;
                let mark = format!("rev {}", revisions.latest());
                let row = frame.area().bottom().saturating_sub(1);
                frame
                    .buffer_mut()
                    .set_string(0, row, mark, Style::default());
                Ok(())
            })?;
            let done = Instant::now();
            let written = count.get() - before;
            if first.is_none() {
                first = Some((done - now, written));
            } else {
                draws.push((done - now).as_micros());
                bytes.push(written as u128);
            }
            latencies.extend(inputs.drain(..).map(|input| (done - input).as_micros()));
            let batch = revisions.present();
            largest_batch = largest_batch.max(batch);
            revision_draws += usize::from(batch > 0);
            idle_draws += usize::from(now >= start + ACTIVE);
            dirty = false;
            next_draw = now + FRAME_INTERVAL;
        }
        let mut wake = start + ACTIVE + IDLE;
        if revisions.latest() < REVISIONS {
            wake = wake.min(start + REVISION_INTERVAL * (revisions.latest() + 1));
        }
        if dirty {
            wake = wake.min(next_draw);
        }
        if event::poll(wake.saturating_duration_since(Instant::now()))? {
            let event = event::read()?;
            let received = Instant::now();
            if let Event::Resize(width, height) = event {
                if (width, height) != (area.width, area.height) {
                    return Err(
                        io::Error::other("terminal resized during fixed-size sample").into(),
                    );
                }
                continue;
            }
            if received < start + ACTIVE {
                let scale = app.state().viewport().scale();
                match app.event(event, area, aspect)? {
                    Outcome::Redraw => {
                        if app.state().viewport().scale() != scale {
                            input_during_burst += usize::from(revisions.latest() < REVISIONS);
                            inputs.push(received);
                        }
                        dirty = true;
                    }
                    Outcome::Wait => {}
                    Outcome::Quit => return Err(io::Error::other("benchmark interrupted").into()),
                }
            }
        }
    }
    if revisions.applied.iter().copied().ne(1..=REVISIONS)
        || revisions.presented != REVISIONS
        || largest_batch <= 1
        || idle_draws != 0
    {
        return Err(io::Error::other("revision ordering, coalescing or idle check failed").into());
    }
    if input_during_burst == 0 || latencies.is_empty() || !inputs.is_empty() {
        return Err(
            io::Error::other("send zoom keys during the burst to measure responsiveness").into(),
        );
    }
    let (first_time, first_bytes) = first.expect("startup frame");
    report.push(format!(
        "revisions={REVISIONS} revision_frames={revision_draws} max_batch={largest_batch} idle_frames={idle_draws} input_during_burst={input_during_burst} first_us={} first_bytes={first_bytes}",
        first_time.as_micros()
    ));
    for (name, mut samples) in [
        ("draw_us", draws),
        ("bytes", bytes),
        ("input_us", latencies),
    ] {
        if samples.is_empty() {
            report.push(format!("{name} n=0"));
            continue;
        }
        samples.sort_unstable();
        let quantile = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
        report.push(format!(
            "{name} n={} p50={} p95={} max={}",
            samples.len(),
            quantile(50),
            quantile(95),
            samples.last().unwrap()
        ));
    }
    Ok(report)
}

fn wait_for_start() -> io::Result<()> {
    let mut output = io::stdout();
    output.write_all(b"bench ready: press Enter, then alternate + and -\r\n")?;
    output.flush()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while event::poll(deadline.saturating_duration_since(Instant::now()))? {
        if let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            if key.code == KeyCode::Enter {
                return Ok(());
            }
            if matches!(key.code, KeyCode::Char('c' | 'C'))
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                return Err(io::Error::other("benchmark interrupted"));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    Err(io::Error::other("benchmark start timed out"))
}

#[cfg(test)]
mod tests {
    use super::Revisions;

    #[test]
    fn revisions_reject_gaps_and_duplicates_and_present_in_batches() {
        let mut model = Revisions::default();
        assert!(model.apply(2).is_err());
        model.apply(1).unwrap();
        assert!(model.apply(1).is_err());
        model.apply(2).unwrap();
        assert_eq!(model.present(), 2);
        assert_eq!(model.present(), 0);
        model.apply(3).unwrap();
        assert_eq!(model.present(), 1);
        assert_eq!(model.applied, [1, 2, 3]);
    }
}
