//! Temporary, throttled map frames for an interactive one-shot CLI read.
use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossterm::{
    cursor::{Hide, MoveTo, MoveToColumn, Show},
    execute,
    terminal::{Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use zdirstat::{
    appearance::Appearance,
    flow::{InputFlowThrottle, TimedGate},
    map::{
        AgeSource, CellRect, Glyphs, LayoutRequest, MapLayout, TerminalFrame, TerminalMetrics,
        TerminalText, TerminalViewport,
    },
    snapshot::{ByteMetric, Snapshot},
    tui::FrameError,
};

pub struct CliPreview {
    active: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    cooperative_active: Arc<AtomicBool>,
    metric: ByteMetric,
    age: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
    frame: usize,
    kind: zdirstat::loading::LoadingKind,
    gate: TimedGate,
}

impl CliPreview {
    pub fn new(
        metric: ByteMetric,
        age: AgeSource,
        glyphs: Glyphs,
        appearance: Appearance,
        kind: zdirstat::loading::LoadingKind,
        cooperative_cancel: bool,
    ) -> Option<Self> {
        let active = Arc::new(AtomicBool::new(false));
        let on_interrupt = Arc::clone(&active);
        let interrupted = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&interrupted);
        let cooperative_active = Arc::new(AtomicBool::new(cooperative_cancel));
        let cooperative = Arc::clone(&cooperative_active);
        // This one-shot CLI owns its process. Restore the user's screen even
        // when Ctrl+C terminates it while a network request is in flight.
        ctrlc::set_handler(move || {
            cancel.store(true, Ordering::Release);
            let _guard = zdirstat::loading::terminal_output_guard();
            if on_interrupt.swap(false, Ordering::AcqRel) {
                let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
            }
            if !cooperative.load(Ordering::Acquire) {
                std::process::exit(130);
            }
        })
        .ok()?;
        Some(Self {
            active,
            interrupted,
            cooperative_active,
            metric,
            age,
            glyphs,
            appearance,
            frame: 0,
            kind,
            gate: TimedGate::new(Duration::from_millis(500), Instant::now()),
        })
    }

    pub fn cancellation_token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupted)
    }

    pub fn interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    pub fn draw(&mut self, snapshot: &Snapshot) -> Result<(), FrameError> {
        if self.interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "preview interrupted").into());
        }
        // Source generations each have their own gate; keep a single limit
        // across retries so a revision change cannot cause a redraw burst.
        self.gate.changed();
        while let Some(delay) = self.gate.delay(Instant::now()) {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            if self.gate.take_ready(Instant::now()) {
                break;
            }
        }
        let _guard = zdirstat::loading::terminal_output_guard();
        if self.interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "preview interrupted").into());
        }
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if !self.active.load(Ordering::Acquire) {
            // The status line may already be visible on the normal screen.
            // Clear it before switching so the final output starts cleanly.
            if io::stderr().is_terminal() {
                execute!(io::stderr(), MoveToColumn(0), Clear(ClearType::CurrentLine))?;
            }
            self.active.store(true, Ordering::Release);
            execute!(out, EnterAlternateScreen)?;
            execute!(out, Hide)?;
        }
        let ((width, height), pixels) = crate::terminal_viewport();
        let limited = snapshot.issues().iter().any(|issue| {
            issue.message == zdirstat::index::preview::ROOT_PAGE_LIMIT_MESSAGE
                || issue.message == zdirstat::tui::PREVIEW_PAGE_LIMIT_MESSAGE
        });
        let incomplete = snapshot.issues().iter().any(|issue| {
            issue.message == zdirstat::scan::progressive::MEMORY_PREVIEW_PARTIAL_MESSAGE
        });
        let label = match (limited, incomplete) {
            (true, true) => "[partial,page] ",
            (true, false) => "[page] ",
            (false, true) => "[partial] ",
            (false, false) => "",
        };
        let warning_row = !label.is_empty() && height >= 3;
        let map_height = height.saturating_sub(1 + u16::from(warning_row));
        if width == 0 || map_height == 0 {
            return Ok(());
        }
        let metrics = TerminalMetrics::from_viewport(width, height, pixels);
        let clip = CellRect {
            left: 0,
            top: 0,
            right: width,
            bottom: map_height,
        };
        let layout = metrics.treemap().with_age_source(self.age).layout(
            snapshot,
            LayoutRequest {
                root: snapshot.root().id,
                metric: self.metric,
                bounds: metrics.bounds(width, map_height),
            },
        )?;
        let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
        let palette = self.appearance.palette(&stdout);
        let rows = TerminalText {
            glyphs: self.glyphs,
        }
        .render_map_rows_styled(
            snapshot,
            &layout,
            &frame,
            clip,
            (
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            ),
        );
        execute!(out, MoveTo(0, 0), Clear(ClearType::All))?;
        for (row, content) in rows.iter().enumerate() {
            execute!(out, MoveTo(0, row as u16))?;
            let mut stream = palette.stream(&mut out, self.appearance.color);
            stream.write_all(content.as_bytes())?;
            stream.flush()?;
        }
        // The shared loading animation updates this reserved line between frames.
        let progress = zdirstat::loading::LoadingProgress {
            kind: self.kind,
            completed: snapshot.root().descendants.files,
            total: None,
        };
        let prefix = &label[..usize::from(width.saturating_sub(1)).min(label.len())];
        if warning_row {
            execute!(out, MoveTo(0, map_height), Clear(ClearType::CurrentLine))?;
            out.write_all(prefix.as_bytes())?;
        }
        let inline_prefix = if warning_row { "" } else { prefix };
        let line = zdirstat::loading::progress_line_for_width(
            progress,
            self.frame,
            matches!(self.glyphs, Glyphs::Utf8),
            usize::from(width.saturating_sub(1)).saturating_sub(inline_prefix.len()),
        );
        self.frame = self.frame.wrapping_add(1);
        execute!(out, MoveTo(0, height - 1), Clear(ClearType::CurrentLine))?;
        out.write_all(inline_prefix.as_bytes())?;
        out.write_all(line.as_bytes())?;
        execute!(out, MoveTo(0, height - 1))?;
        out.flush()?;
        Ok(())
    }

    pub fn draw_paged(
        &mut self,
        projection: &zdirstat::map::PagedTreeLayout,
    ) -> Result<(), FrameError> {
        if self.interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "preview interrupted").into());
        }
        self.gate.changed();
        while let Some(delay) = self.gate.delay(Instant::now()) {
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            if self.gate.take_ready(Instant::now()) {
                break;
            }
        }
        let _guard = zdirstat::loading::terminal_output_guard();
        if self.interrupted() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "preview interrupted").into());
        }
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if !self.active.load(Ordering::Acquire) {
            if io::stderr().is_terminal() {
                execute!(io::stderr(), MoveToColumn(0), Clear(ClearType::CurrentLine))?;
            }
            self.active.store(true, Ordering::Release);
            execute!(out, EnterAlternateScreen, Hide)?;
        }
        let ((width, height), pixels) = crate::terminal_viewport();
        let map_height = height.saturating_sub(1);
        if width == 0 || map_height == 0 {
            return Ok(());
        }
        let metrics = TerminalMetrics::from_viewport(width, height, pixels);
        let clip = CellRect {
            left: 0,
            top: 0,
            right: width,
            bottom: map_height,
        };
        let frame =
            TerminalFrame::quantize(&projection.layout, metrics, TerminalViewport::new(clip));
        let palette = self.appearance.palette(&stdout);
        let rows = TerminalText {
            glyphs: self.glyphs,
        }
        .render_map_rows_styled(
            projection,
            &projection.layout,
            &frame,
            clip,
            (
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            ),
        );
        execute!(out, MoveTo(0, 0), Clear(ClearType::All))?;
        for (row, content) in rows.iter().enumerate() {
            execute!(out, MoveTo(0, row as u16))?;
            let mut stream = palette.stream(&mut out, self.appearance.color);
            stream.write_all(content.as_bytes())?;
            stream.flush()?;
        }
        let completed = projection
            .entries
            .get(&projection.layout.root)
            .map_or(0, |entry| entry.entry.descendants.files);
        let line = zdirstat::loading::progress_line_for_width(
            zdirstat::loading::LoadingProgress {
                kind: self.kind,
                completed,
                total: None,
            },
            self.frame,
            matches!(self.glyphs, Glyphs::Utf8),
            usize::from(width.saturating_sub(1)),
        );
        self.frame = self.frame.wrapping_add(1);
        execute!(out, MoveTo(0, height - 1), Clear(ClearType::CurrentLine))?;
        out.write_all(line.as_bytes())?;
        execute!(out, MoveTo(0, height - 1))?;
        out.flush()?;
        Ok(())
    }

    /// Discard a provisional frame when its pinned revision changes.
    pub fn clear(&mut self) -> Result<(), FrameError> {
        let _guard = zdirstat::loading::terminal_output_guard();
        if self.active.load(Ordering::Acquire) {
            let ((_, height), _) = crate::terminal_viewport();
            execute!(
                io::stdout(),
                MoveTo(0, 0),
                Clear(ClearType::All),
                MoveTo(0, height.saturating_sub(1))
            )?;
        }
        Ok(())
    }
}

impl Drop for CliPreview {
    fn drop(&mut self) {
        let _guard = zdirstat::loading::terminal_output_guard();
        if self.active.swap(false, Ordering::AcqRel) {
            let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
        }
        self.cooperative_active.store(false, Ordering::Release);
    }
}
