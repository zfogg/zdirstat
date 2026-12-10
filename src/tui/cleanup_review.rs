//! Shared terminal preview and explicit confirmation for an already-resolved cleanup plan.

mod indexed;
mod indexed_host;
mod worker;
pub use indexed::{
    IndexedCleanupReview, IndexedPage, IndexedPageDirection, IndexedPageKind, IndexedReviewEvent,
    IndexedReviewRow,
};
pub use indexed_host::{IndexedReviewHost, IndexedReviewHostEvent};
pub use worker::{
    CleanupProofInvalidator, MixedDockerInput, MixedReviewWorker, MixedWorkerConfig,
    MixedWorkerReply, RefreshCallback, UnstagedMixedWorkerConfig, UnstagedUnionWorkerConfig,
    indexed_refresh_callback,
};

use std::path::{Path, PathBuf};

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    cleanup::{CleanupMode, CleanupPlan, CleanupResults, CleanupTarget, ConfirmedCleanup},
    map::{Glyphs, escape_label},
    snapshot::{ByteMetric, Bytes},
    util::format::{ByteUnits, SizeColor, display_path, format_colored_bytes},
    util::sort::SortOrder,
};

use super::{
    Direction,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, LineEditor},
};

pub enum ReviewEvent {
    Wait,
    Redraw,
    Close,
    Confirmed(ConfirmedCleanup),
}

pub struct CleanupReview {
    plan: Option<CleanupPlan>,
    roots: Vec<PathBuf>,
    mode: CleanupMode,
    choice: Option<bool>,
    editor: Option<LineEditor>,
    results: Option<CleanupResults>,
    reconciliation: Option<Vec<PathBuf>>,
    message: Option<&'static str>,
    scroll: usize,
    limit: usize,
    page: usize,
    display: Option<ReviewLines>,
    sort: SortOrder,
    allocation_scan: Option<std::sync::mpsc::Receiver<(PathBuf, Option<crate::scan::Observation>)>>,
    allocation_results: std::collections::BTreeMap<PathBuf, Option<crate::scan::Observation>>,
    allocation_pending: std::collections::BTreeSet<PathBuf>,
}

struct ReviewLines {
    width: u16,
    height: u16,
    glyphs: Glyphs,
    title: String,
    summary: Vec<ReviewLine>,
    rows: Vec<ReviewLine>,
}

#[derive(Clone, Default)]
struct ReviewLine {
    text: String,
    sizes: Vec<(std::ops::Range<usize>, SizeColor)>,
    units: Vec<std::ops::Range<usize>>,
    path_prefix_len: Option<usize>,
}

impl From<String> for ReviewLine {
    fn from(text: String) -> Self {
        Self {
            text,
            sizes: Vec::new(),
            units: Vec::new(),
            path_prefix_len: None,
        }
    }
}
impl From<&str> for ReviewLine {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl ReviewLine {
    fn path(prefix: &str, path: &str) -> Self {
        let mut line = Self::from(format!("{prefix}{path}"));
        line.path_prefix_len = Some(prefix.len());
        line
    }
    fn push_size(&mut self, value: Bytes) {
        let partial = matches!(value, Bytes::Partial(_));
        match value {
            Bytes::Known(value) | Bytes::Partial(value) => {
                let (number, suffix, color) = format_colored_bytes(value.into(), ByteUnits::Iec);
                let start = self.text.len();
                self.text.push_str(&number);
                self.sizes.push((start..self.text.len(), color));
                let unit_start = self.text.len();
                self.text.push_str(&suffix);
                self.units.push(unit_start..self.text.len());
                if partial {
                    self.text.push_str(" partial");
                }
            }
            Bytes::Unknown => self.text.push_str("unavailable"),
        }
    }

    fn render(&self, area: Rect, buf: &mut Buffer, style: Style, palette_style: Style) {
        Line::raw(self.text.as_str()).style(style).render(area, buf);
        for (range, color) in &self.sizes {
            let Some(number_style) = size_style(palette_style, *color) else {
                continue;
            };
            let before = self.text[..range.start].width();
            for offset in 0..range.len() {
                let x = usize::from(area.x) + before + offset;
                if x >= usize::from(area.right()) {
                    break;
                }
                buf[(x as u16, area.y)].set_style(number_style);
            }
        }
        if let Some(ink) = palette_style.fg {
            for range in &self.units {
                let before = self.text[..range.start].width();
                for offset in 0..range.len() {
                    let x = usize::from(area.x) + before + offset;
                    if x >= usize::from(area.right()) {
                        break;
                    }
                    buf[(x as u16, area.y)].set_fg(ink);
                }
            }
        }
    }
}

fn size_style(style: Style, color: SizeColor) -> Option<Style> {
    use crate::palette::{ColorDepth, TerminalPalette, Theme};
    let depth = match style.fg {
        None | Some(Color::Reset) => return None,
        Some(Color::Rgb(..)) => ColorDepth::TrueColor,
        Some(Color::Indexed(_)) => ColorDepth::Ansi256,
        _ => ColorDepth::Ansi16,
    };
    let theme = if review_is_light(style) {
        Theme::Light
    } else {
        Theme::Dark
    };
    Some(TerminalPalette { theme, depth }.size_ratatui(color))
}

impl CleanupReview {
    pub fn new(mut plan: CleanupPlan) -> Self {
        plan.reuse_allocation_evidence();
        let mode = plan.mode();
        let (allocation_scan, allocation_pending) = plan.retry_allocations().map_or_else(
            || (None, Default::default()),
            |(receiver, pending)| (Some(receiver), pending),
        );
        let mut roots: Vec<_> = plan
            .rows()
            .iter()
            .filter_map(|row| row.source_root.clone())
            .collect();
        roots.sort();
        roots.dedup();
        Self {
            plan: Some(plan),
            roots,
            mode,
            choice: None,
            editor: None,
            results: None,
            reconciliation: None,
            message: None,
            scroll: 0,
            limit: 0,
            page: 1,
            display: None,
            sort: SortOrder::SelectedFirst,
            allocation_scan,
            allocation_results: std::collections::BTreeMap::new(),
            allocation_pending,
        }
    }

    pub(super) fn poll_allocations(&mut self) -> bool {
        let Some(receiver) = &self.allocation_scan else {
            return false;
        };
        let mut changed = false;
        let mut finished = false;
        loop {
            match receiver.try_recv() {
                Ok((path, observation)) => {
                    self.allocation_pending.remove(&path);
                    self.allocation_results.insert(path, observation);
                    changed = true;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if changed && let Some(plan) = &mut self.plan {
            plan.apply_allocation_retries(&self.allocation_results);
        }
        if finished {
            self.allocation_scan = None;
            self.allocation_pending.clear();
        }
        if changed || finished {
            self.display = None;
        }
        changed || finished
    }

    pub(super) fn with_default_no(mut self) -> Self {
        self.choice = Some(false);
        self
    }

    pub fn context(&self) -> Context {
        if self.choice.is_some() {
            Context::CleanupConfirm
        } else if let Some(editor) = &self.editor {
            Context::Editor(editor.mode())
        } else if self.results.is_some() {
            Context::CleanupResults
        } else {
            Context::CleanupReview
        }
    }

    pub fn set_vim(&mut self, enabled: bool) {
        if let Some(editor) = &mut self.editor {
            editor.set_vim(enabled);
        }
    }

    pub fn plan(&self) -> Option<&CleanupPlan> {
        self.plan.as_ref()
    }

    /// Size the keyboard confirmation to its content while leaving large lists scrollable.
    pub(super) fn preferred_height(&self, maximum: u16) -> u16 {
        let lines = if self.editor.is_some() {
            2
        } else if let Some(plan) = &self.plan {
            plan.rows()
                .iter()
                .map(|row| {
                    row.review_items().len().max(1)
                        + usize::from(row.blocked.is_some())
                        + usize::from(row.unselected_links)
                })
                .sum::<usize>()
                + 1
                + usize::from(plan.is_read_only())
                + usize::from(self.choice.is_some())
                + usize::from(self.roots.len() == 1)
                + usize::from(!plan.rows().is_empty())
        } else if let Some(results) = &self.results {
            results.items.len() + results.refresh.len()
        } else {
            1
        };
        u16::try_from(lines.saturating_add(6))
            .unwrap_or(u16::MAX)
            .max(9)
            .min(maximum)
    }

    /// Keep the modal and its draft visible while permanently preventing a
    /// stale plan from authorizing an operation after a lost index history.
    pub(super) fn invalidate_scope(&mut self) {
        if let Some(plan) = self.plan.take() {
            self.plan = Some(plan.into_read_only_preview());
        }
        self.message = Some("Index changed; reopen this review to execute");
        self.display = None;
    }

    pub fn finish(&mut self, results: CleanupResults) {
        self.allocation_scan = None;
        self.allocation_pending.clear();
        self.plan = None;
        self.editor = None;
        self.choice = None;
        self.results = Some(results);
        self.scroll = 0;
        self.limit = 0;
        self.display = None;
    }

    pub(super) fn finish_with_reconciliation(
        &mut self,
        results: CleanupResults,
        pending: Vec<PathBuf>,
    ) {
        self.finish(results);
        self.reconciliation = Some(pending);
    }

    pub fn event(&mut self, input: &mut Input, event: &Event) -> ReviewEvent {
        if let Some(yes) = &mut self.choice
            && let Event::Key(key) = event
        {
            match input.resolve(*key, Context::CleanupConfirm) {
                Some(Action::Escape) => return ReviewEvent::Close,
                Some(Action::Activate) if !*yes => return ReviewEvent::Close,
                Some(Action::Activate) => {
                    if let Some(plan) = self.plan.take() {
                        let phrase = plan.mode().confirmation();
                        match plan.confirm(phrase) {
                            Ok(confirmed) => {
                                self.choice = None;
                                return ReviewEvent::Confirmed(confirmed);
                            }
                            Err(plan) => self.plan = Some(plan),
                        }
                    }
                    return ReviewEvent::Wait;
                }
                Some(Action::ChooseYes) => *yes = true,
                Some(Action::ChooseNo) => *yes = false,
                Some(Action::ToggleConfirmation) => *yes = !*yes,
                Some(Action::SortPane) => {
                    self.cycle_sort();
                    return ReviewEvent::Redraw;
                }
                action => return self.scroll(action),
            }
            return ReviewEvent::Redraw;
        }
        self.scroll_review(input, event)
    }

    fn scroll_review(&mut self, input: &mut Input, event: &Event) -> ReviewEvent {
        let action = match event {
            Event::Resize(_, _) => return ReviewEvent::Redraw,
            Event::Mouse(mouse) => {
                use crossterm::event::MouseEventKind;
                return match mouse.kind {
                    MouseEventKind::ScrollUp => self.scroll(Some(Action::Move(Direction::Up))),
                    MouseEventKind::ScrollDown => self.scroll(Some(Action::Move(Direction::Down))),
                    _ => ReviewEvent::Wait,
                };
            }
            Event::Paste(text) => {
                if let Some(editor) = &mut self.editor {
                    editor.paste(text);
                    return ReviewEvent::Redraw;
                }
                return ReviewEvent::Wait;
            }
            Event::Key(key) => input.resolve(*key, self.context()),
            _ => None,
        };
        if let Some(editor) = &mut self.editor {
            match action {
                Some(Action::Activate) => {
                    let phrase = editor.text().to_owned();
                    let Some(plan) = self.plan.take() else {
                        return ReviewEvent::Wait;
                    };
                    match plan.confirm(&phrase) {
                        Ok(confirmed) => {
                            self.editor = None;
                            self.message = None;
                            input.clear();
                            return ReviewEvent::Confirmed(confirmed);
                        }
                        Err(plan) => {
                            self.plan = Some(plan);
                            self.message = Some("Confirmation phrase does not match");
                        }
                    }
                }
                Some(Action::Escape) => {
                    self.editor = None;
                    self.message = None;
                    input.clear();
                }
                Some(action) if editor.apply(action) => self.message = None,
                _ => return ReviewEvent::Wait,
            }
            return ReviewEvent::Redraw;
        }
        match action {
            Some(Action::SortPane) if self.plan().is_some() => self.cycle_sort(),
            Some(Action::Escape) if self.results.is_some() || self.plan().is_some() => {
                input.clear();
                return ReviewEvent::Close;
            }
            Some(Action::ChoosePermanent | Action::ChooseTrash) if self.plan().is_some() => {
                self.mode = if action == Some(Action::ChooseTrash) {
                    CleanupMode::Trash
                } else {
                    CleanupMode::Permanent
                };
                self.plan = self.plan.take().map(|plan| plan.with_mode(self.mode));
                self.scroll = 0;
                self.message = None;
                self.display = None;
            }
            Some(Action::Activate)
                if self
                    .plan()
                    .is_some_and(|plan| plan.rows().iter().any(|row| row.blocked.is_none())) =>
            {
                self.editor = Some(LineEditor::new(String::new(), input.vim()));
                self.message = None;
                input.clear();
            }
            action => return self.scroll(action),
        }
        ReviewEvent::Redraw
    }

    fn scroll(&mut self, action: Option<Action>) -> ReviewEvent {
        match action {
            Some(Action::Move(Direction::Up)) => self.scroll = self.scroll.saturating_sub(1),
            Some(Action::Move(Direction::Down)) => self.scroll = (self.scroll + 1).min(self.limit),
            Some(Action::PageUp) => self.scroll = self.scroll.saturating_sub(self.page),
            Some(Action::PageDown) => self.scroll = (self.scroll + self.page).min(self.limit),
            Some(Action::First) => self.scroll = 0,
            Some(Action::Last) => self.scroll = self.limit,
            _ => return ReviewEvent::Wait,
        }
        ReviewEvent::Redraw
    }

    fn cycle_sort(&mut self) {
        self.sort = self.sort.next_review();
        self.scroll = 0;
        self.display = None;
    }

    pub fn draw(&mut self, area: Rect, buf: &mut Buffer, style: Style, glyphs: Glyphs) {
        let input = &Input::new(false);
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        buf.set_style(area, style);
        let cached = self.display.take();
        let display = cached
            .filter(|display| {
                self.editor.is_none()
                    && display.width == area.width
                    && display.height == area.height
                    && display.glyphs == glyphs
            })
            .unwrap_or_else(|| {
                let (title, summary, rows) = self.content(glyphs);
                let width = if area.width >= 12 && area.height >= 6 {
                    area.width.saturating_sub(5)
                } else {
                    area.width
                };
                ReviewLines {
                    width: area.width,
                    height: area.height,
                    glyphs,
                    title,
                    summary,
                    rows: wrap_rows(rows, usize::from(width), glyphs),
                }
            });
        let accent = review_accent(style);
        let inner = review_frame(area, buf, style, accent, &display.title, glyphs);
        if inner.is_empty() {
            self.display = Some(display);
            return;
        }
        let footer_rows = if inner.height >= 4 { 2 } else { 1 };
        let footer_top = inner.bottom() - footer_rows;
        let footer = Rect::new(inner.x, footer_top, inner.width, footer_rows);
        let mut y = inner.y;
        for line in &display.summary {
            if y >= footer_top.saturating_sub(1) {
                break;
            }
            let question = self.choice.is_some() && line.text.ends_with('?');
            let line_style = if question {
                question_style(style)
            } else {
                accent
            };
            if question {
                buf.set_style(Rect::new(inner.x, y, inner.width, 1), line_style);
            }
            line.render(
                Rect::new(inner.x, y, inner.width, 1),
                buf,
                line_style,
                style,
            );
            y += 1;
        }
        if y.saturating_add(1) < footer_top
            && !display.summary.is_empty()
            && !display
                .summary
                .iter()
                .any(|line| line.text == table_header(false))
        {
            y += 1;
        }
        let body = Rect::new(inner.x, y, inner.width, footer_top.saturating_sub(y));
        if self.editor.is_some() {
            Paragraph::new(
                display
                    .rows
                    .iter()
                    .map(|row| row.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .style(style)
            .wrap(Wrap { trim: false })
            .render(body, buf);
        } else {
            self.page = usize::from(body.height).max(1);
            self.limit = display.rows.len().saturating_sub(usize::from(body.height));
            self.scroll = self.scroll.min(self.limit);
            let visible = display
                .rows
                .iter()
                .skip(self.scroll)
                .take(usize::from(body.height))
                .collect::<Vec<_>>();
            for (offset, line) in visible.into_iter().enumerate() {
                line.render(
                    Rect::new(body.x, body.y + offset as u16, body.width, 1),
                    buf,
                    style,
                    style,
                );
            }
            if self.limit > 0 && body.width > 0 {
                draw_scrollbar(body, buf, self.scroll, self.limit, accent, glyphs);
            }
        }
        let controls = if inner.width < 55 {
            if let Some(yes) = self.choice {
                if yes {
                    "[Yes] No  Tab  Enter  Esc"
                } else {
                    "Yes [No]  Tab  Enter  Esc"
                }
            } else if self.editor.is_some() {
                "Enter Confirm   Esc Back"
            } else if self.results.is_some() || self.plan().is_some_and(CleanupPlan::is_read_only) {
                "Esc Close"
            } else {
                "Enter Confirm  p/t Mode  Esc"
            }
        } else if let Some(yes) = self.choice {
            if yes {
                "[Yes]    No     Tab / y / n  Choose    Enter  Select    Esc  Cancel"
            } else {
                " Yes    [No]    Tab / y / n  Choose    Enter  Select    Esc  Cancel"
            }
        } else if self.editor.is_some() {
            "Enter  Confirm    Esc  Back"
        } else if self.results.is_some() || self.plan().is_some_and(CleanupPlan::is_read_only) {
            "Esc  Close"
        } else {
            "Enter  Confirm    p  Permanent    t  Trash    Esc  Cancel"
        };
        let control_line = if let Some(yes) = self.choice {
            choice_line(yes, inner.width, accent, input).style(style)
        } else {
            controls
                .colorize_shortcuts(input, self.context(), accent.add_modifier(Modifier::BOLD))
                .style(style)
        };
        control_line.render(Rect::new(footer.x, footer.y, footer.width, 1), buf);
        if footer.height > 1 {
            let percent = self
                .scroll
                .saturating_mul(100)
                .checked_div(self.limit)
                .unwrap_or(0);
            let scroll = if self.editor.is_some() {
                "Type the confirmation phrase above".to_owned()
            } else if self.limit > 0 && inner.width < 55 {
                format!("Up/Down Scroll  {}%", percent)
            } else if self.limit > 0 {
                format!("Up / Down  Scroll    PgUp / PgDn  Page    {}%", percent)
            } else {
                "Review the selected paths before confirming".to_owned()
            };
            let scroll = if self.editor.is_none() && self.plan().is_some() {
                format!("s: {}  |  {scroll}", self.sort.label())
            } else {
                scroll
            };
            scroll
                .colorize_shortcuts(input, self.context(), accent.add_modifier(Modifier::BOLD))
                .style(style)
                .render(Rect::new(footer.x, footer.y + 1, footer.width, 1), buf);
        }
        self.display = Some(display);
    }

    fn content(&self, glyphs: Glyphs) -> (String, Vec<ReviewLine>, Vec<ReviewLine>) {
        let title = match self.mode {
            CleanupMode::Trash if self.choice.is_some() && cfg!(windows) => "Recycle Bin",
            CleanupMode::Trash => "Trash",
            CleanupMode::Permanent => "Permanent deletion",
        };
        let header;
        let mut lines = Vec::new();
        let mut summary = Vec::new();
        if let Some(editor) = &self.editor {
            header = format!("{title} | Confirm | Esc Back");
            summary.push(format!("Type {} then Enter", self.mode.confirmation()).into());
            let before = escape_label(editor.text()[..editor.caret()].as_ref(), glyphs);
            let after = escape_label(editor.text()[editor.caret()..].as_ref(), glyphs);
            lines.push(format!("{:?}  {before}|{after}", editor.mode()).into());
        } else if let Some(results) = &self.results {
            header = format!("{title} results | Esc Close");
            for item in &results.items {
                let outcome = escape_label(format!("{:?}", item.outcome).as_ref(), glyphs);
                lines.push(
                    format!("{outcome}  {}", target(&item.target, &self.roots, glyphs)).into(),
                );
            }
            for refresh in &results.refresh {
                let path = display_path(&refresh.root, glyphs);
                if let Some(error) = &refresh.error {
                    lines.push(
                        format!(
                            "Refresh failed {path}  {}",
                            escape_label(error.as_ref(), glyphs)
                        )
                        .into(),
                    );
                } else if let Some(pending) = &self.reconciliation {
                    if pending.contains(&refresh.root) {
                        lines.push(format!("Index reconciliation still running {path}").into());
                    } else {
                        lines.push(format!("Refreshed {path} | index reconciled").into());
                    }
                } else {
                    lines.push(format!("Refreshed {path}").into());
                }
            }
        } else if let Some(plan) = self.plan() {
            let count = plan.rows().len();
            let unit = if count == 1 { "target" } else { "targets" };
            header = format!("{title}  |  {count} {unit}");
            if plan.is_read_only() {
                summary.push("Read-only preview; execution unavailable".into());
            }
            let mut estimate = ReviewLine::from("Estimated reclaim  ".to_owned());
            if !self.allocation_pending.is_empty()
                && !matches!(plan.filesystem_estimate(), Bytes::Known(_))
            {
                estimate.text.push_str(&format!(
                    "Scanning{}",
                    crate::util::format::ellipsis(glyphs)
                ));
            } else {
                estimate.push_size(plan.filesystem_estimate());
            }
            summary.push(estimate);
            if self.choice.is_some() {
                summary.push(match self.mode {
                    CleanupMode::Permanent => "Permanently delete the selected paths?".into(),
                    CleanupMode::Trash if cfg!(windows) => {
                        "Move the selected paths to the Recycle Bin?".into()
                    }
                    CleanupMode::Trash => "Move the selected paths to Trash?".into(),
                });
            }
            if plan.rows().is_empty() {
                lines.push("No eligible marked or focused paths.".into());
            }
            let roots = plan
                .rows()
                .iter()
                .filter_map(|row| row.source_root.as_ref())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            if roots.len() > 1 {
                for (index, root) in roots.iter().enumerate() {
                    lines.push(ReviewLine::path(
                        &format!("[{}] Root: ", index + 1),
                        &display_path(root, glyphs),
                    ));
                }
            }
            let mut files = plan
                .rows()
                .iter()
                .flat_map(|row| row.review_items().into_iter().map(move |item| (row, item)))
                .collect::<Vec<_>>();
            files.sort_by(|left, right| {
                crate::util::sort::compare(&left.1, &right.1, self.sort, ByteMetric::Apparent)
            });
            for (row, item) in files {
                let prefix = row
                    .source_root
                    .as_ref()
                    .and_then(|root| roots.iter().position(|candidate| *candidate == root))
                    .filter(|_| roots.len() > 1)
                    .map_or_else(String::new, |index| format!("[{}] ", index + 1));
                let path = row
                    .source_root
                    .as_ref()
                    .and_then(|root| item.path.strip_prefix(root).ok())
                    .unwrap_or(item.path);
                let mut line = ReviewLine::default();
                let size = item.allocated();
                if !matches!(size, Bytes::Known(_)) && self.allocation_pending.contains(item.path) {
                    line.text.push_str(&format!(
                        "Scanning{}",
                        crate::util::format::ellipsis(glyphs)
                    ));
                } else {
                    line.push_size(size);
                }
                line.text.push_str("  ");
                line.text.push_str(&prefix);
                line.path_prefix_len = Some(line.text.len());
                line.text.push_str(&display_path(path, glyphs));
                lines.push(line);
            }
            for row in plan.rows() {
                if matches!(&row.target, CleanupTarget::Docker(_)) {
                    lines.push(ReviewLine::path(
                        "",
                        &target(&row.target, &self.roots, glyphs),
                    ));
                }
                if let Some(reason) = row.blocked {
                    let path = match &row.target {
                        CleanupTarget::Filesystem(path) => row
                            .source_root
                            .as_ref()
                            .and_then(|root| path.strip_prefix(root).ok())
                            .unwrap_or(path),
                        CleanupTarget::Docker(_) => std::path::Path::new(""),
                    };
                    let name = if path.as_os_str().is_empty() {
                        target(&row.target, &self.roots, glyphs)
                    } else {
                        display_path(path, glyphs)
                    };
                    let prefix = row
                        .source_root
                        .as_ref()
                        .and_then(|root| roots.iter().position(|candidate| *candidate == root))
                        .filter(|_| roots.len() > 1)
                        .map_or_else(String::new, |index| format!("[{}] ", index + 1));
                    lines.push(format!("{prefix}Blocked: {reason}  {name}").into());
                }
                if row.unselected_links {
                    lines.push(
                        "  Other hard links exist; this target alone cannot reclaim shared space."
                            .into(),
                    );
                }
            }
        } else {
            header = format!("{title} | Applying reviewed plan");
        }
        if let Some(message) = self.message {
            summary.insert(0, message.into());
        }
        (header, summary, lines)
    }
}

fn table_header(indexed: bool) -> String {
    format!(
        "{}{:>12}  Item",
        if indexed { "  " } else { "" },
        "Allocated"
    )
}

fn draw_scrollbar(
    area: Rect,
    buf: &mut Buffer,
    position: usize,
    limit: usize,
    style: Style,
    glyphs: Glyphs,
) {
    if area.is_empty() || limit == 0 {
        return;
    }
    let height = usize::from(area.height);
    let total = limit.saturating_add(height);
    let thumb = (height.saturating_mul(height) / total).max(1).min(height);
    let start = position
        .min(limit)
        .saturating_mul(height - thumb)
        .checked_div(limit)
        .unwrap_or(0);
    let (track, handle) = match glyphs {
        Glyphs::Utf8 => ("│", "█"),
        Glyphs::Ascii => ("|", "#"),
    };
    let x = area.right() - 1;
    for row in 0..height {
        let symbol = if (start..start + thumb).contains(&row) {
            handle
        } else {
            track
        };
        let cell = &mut buf[(x, area.y + row as u16)];
        cell.set_symbol(symbol);
        cell.set_style(style);
    }
}

fn question_style(style: Style) -> Style {
    if matches!(style.fg, None | Some(Color::Reset)) {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style.fg(Color::Black).bg(Color::Rgb(255, 191, 64))
    }
}

fn choice_line(yes: bool, width: u16, accent: Style, input: &Input) -> Line<'static> {
    let selected = if matches!(accent.fg, None | Some(Color::Reset)) {
        accent.add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else if review_is_light(accent) {
        let color = super::colors::light_review_choice(accent.bg.unwrap_or(Color::Reset));
        accent.fg(color).add_modifier(Modifier::BOLD)
    } else {
        accent
            .fg(if yes {
                Color::LightRed
            } else {
                Color::LightYellow
            })
            .add_modifier(Modifier::BOLD)
    };
    let prompt = if width < 55 {
        "  Tab  Enter  Esc"
    } else {
        "    Tab / y / n  Choose    Enter  Select    Esc  Cancel"
    };
    let mut spans = vec![
        Span::styled(
            if yes { "[Yes]" } else { " Yes " },
            if yes { selected } else { Style::default() },
        ),
        Span::raw("   "),
        Span::styled(
            if yes { " No " } else { "[No]" },
            if yes { Style::default() } else { selected },
        ),
    ];
    spans.extend(
        prompt
            .colorize_shortcuts(input, Context::CleanupConfirm, accent)
            .spans,
    );
    Line::from(spans)
}

fn review_is_light(style: Style) -> bool {
    match style.bg {
        Some(Color::Rgb(r, g, b)) => u16::from(r) + u16::from(g) + u16::from(b) > 510,
        Some(Color::White | Color::Gray) => true,
        Some(Color::Indexed(index)) => index >= 231,
        _ => false,
    }
}

fn review_accent(style: Style) -> Style {
    if matches!(style.fg, None | Some(Color::Reset)) {
        style.add_modifier(Modifier::BOLD)
    } else if review_is_light(style) {
        let color = super::colors::light_review_accent(style.bg.unwrap_or(Color::Reset));
        style.fg(color)
    } else {
        style.fg(Color::LightCyan)
    }
}

fn review_frame(
    area: Rect,
    buf: &mut Buffer,
    style: Style,
    accent: Style,
    title: &str,
    glyphs: Glyphs,
) -> Rect {
    if area.width < 12 || area.height < 6 {
        render_title(title, area, buf, accent);
        return Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(1),
        );
    }
    let border = match glyphs {
        Glyphs::Utf8 => BorderType::Rounded,
        Glyphs::Ascii => BorderType::Plain,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(border)
        .border_style(accent)
        .title(Line::from(format!(" {title} ")).style(accent.add_modifier(Modifier::BOLD)))
        .style(style);
    let inner = block.inner(area);
    block.render(area, buf);
    Rect::new(
        inner.x + 1,
        inner.y,
        inner.width.saturating_sub(2),
        inner.height,
    )
}

fn render_title(title: &str, area: Rect, buf: &mut Buffer, style: Style) {
    Line::raw(title)
        .style(style)
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
}

fn render_rows(lines: Vec<Line<'_>>, area: Rect, buf: &mut Buffer, style: Style) {
    Paragraph::new(lines).style(style).render(area, buf);
}

fn wrap_rows(lines: Vec<ReviewLine>, width: usize, glyphs: Glyphs) -> Vec<ReviewLine> {
    let mut rows = Vec::new();
    for line in lines {
        if let Some(prefix_len) = line.path_prefix_len {
            let prefix = &line.text[..prefix_len];
            let prefix_width = prefix.width();
            if prefix_width > width.saturating_sub(12) {
                let root_prefix = prefix.rfind('[').map_or("", |start| &prefix[start..]);
                let root_prefix = if root_prefix.width() >= width {
                    ""
                } else {
                    root_prefix
                };
                let clipped = crate::util::format::truncate_path_start(
                    &line.text[prefix_len..],
                    width.saturating_sub(root_prefix.width()),
                    glyphs,
                );
                rows.push(ReviewLine::from(format!("{root_prefix}{clipped}")));
                continue;
            }
            if prefix_width >= width {
                rows.push(ReviewLine::from(crate::util::format::truncate_path_start(
                    &line.text[prefix_len..],
                    width,
                    glyphs,
                )));
                continue;
            }
            let clipped = crate::util::format::truncate_path_start(
                &line.text[prefix_len..],
                width.saturating_sub(prefix_width),
                glyphs,
            );
            let mut result = line.clone();
            result.text = format!("{prefix}{clipped}");
            result.path_prefix_len = None;
            rows.push(result);
            continue;
        }
        let mut cells = 0;
        let mut start = 0;
        let slice = |start: usize, end: usize| ReviewLine {
            text: line.text[start..end].to_owned(),
            sizes: line
                .sizes
                .iter()
                .filter_map(|(range, color)| {
                    let left = range.start.max(start);
                    let right = range.end.min(end);
                    (left < right).then_some((left - start..right - start, *color))
                })
                .collect(),
            units: line
                .units
                .iter()
                .filter_map(|range| {
                    let left = range.start.max(start);
                    let right = range.end.min(end);
                    (left < right).then_some(left - start..right - start)
                })
                .collect(),
            path_prefix_len: None,
        };
        for (offset, grapheme) in line.text.grapheme_indices(true) {
            let next = grapheme.width();
            if cells + next > width && offset > start {
                rows.push(slice(start, offset));
                start = offset;
                cells = 0;
            }
            cells += next;
        }
        rows.push(slice(start, line.text.len()));
    }
    rows
}

fn relative_path(path: &Path, root: Option<&Path>, glyphs: Glyphs) -> String {
    let relative = root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    if relative.as_os_str().is_empty() {
        ".".into()
    } else {
        display_path(relative, glyphs)
    }
}

fn root_for_path<'a>(path: &Path, roots: &'a [PathBuf]) -> Option<&'a Path> {
    roots
        .iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
        .map(PathBuf::as_path)
}

fn target(target: &CleanupTarget, roots: &[PathBuf], glyphs: Glyphs) -> String {
    match target {
        CleanupTarget::Filesystem(path) => {
            let root = root_for_path(path, roots);
            let relative = relative_path(path, root, glyphs);
            if roots.len() > 1
                && let Some(root) = root
            {
                format!("[{}] {relative}", display_path(root, glyphs))
            } else {
                relative
            }
        }
        CleanupTarget::Docker(object) => escape_label(
            format!("{:?} {}", object.kind(), object.id()).as_ref(),
            glyphs,
        ),
    }
}

#[cfg(test)]
mod provider_preview_tests {
    use super::*;
    use crate::{
        cleanup::{CleanupMode, CleanupSelection, CleanupTarget},
        docker::DockerObject,
    };
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn tiny_review_paths_fit_even_with_a_root_prefix() {
        let line = ReviewLine::path("[1] ", "directory/file.rs");
        for width in 0..8 {
            let rows = wrap_rows(vec![line.clone()], width, Glyphs::Utf8);
            assert!(rows.iter().all(|row| row.text.width() <= width));
        }
    }

    #[test]
    fn directory_review_is_a_flat_list_of_root_relative_files() {
        use crate::{
            cleanup::FilesystemMark, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("src");
        std::fs::create_dir_all(dir.join("nested")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();
        std::fs::write(dir.join("first.rs"), "a").unwrap();
        std::fs::write(dir.join("nested/second.rs"), "b").unwrap();
        let snapshot = NativeSnapshotProvider.open(temp.path()).unwrap();
        let entry = snapshot
            .entries()
            .find(|entry| entry.path.ends_with("src"))
            .unwrap();
        let mut selection = CleanupSelection::default();
        selection
            .flag_filesystem(FilesystemMark::from_snapshot(&snapshot, entry.id, vec![]).unwrap());
        let review = CleanupReview::new(selection.plan(Some(&snapshot), CleanupMode::Permanent));
        let (_, _, rows) = review.content(Glyphs::Utf8);
        let names = rows
            .iter()
            .map(|row| row.text[row.path_prefix_len.unwrap_or(0)..].replace('\\', "/"))
            .collect::<Vec<_>>();
        assert_eq!(names, ["src/empty", "src/first.rs", "src/nested/second.rs"]);
        assert!(names.iter().all(|name| !name.starts_with(' ')));
    }

    #[test]
    fn review_preserves_selection_order_and_reverses_it_with_s() {
        use crate::{
            cleanup::FilesystemMark, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        let temp = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(temp.path().join(name), name).unwrap();
        }
        let snapshot = NativeSnapshotProvider.open(temp.path()).unwrap();
        let mut selection = CleanupSelection::default();
        for name in ["c", "a", "b"] {
            let entry = snapshot
                .entries()
                .find(|entry| entry.path.ends_with(name))
                .unwrap();
            selection.flag_filesystem(
                FilesystemMark::from_snapshot(&snapshot, entry.id, vec![]).unwrap(),
            );
        }
        let mut review =
            CleanupReview::new(selection.plan(Some(&snapshot), CleanupMode::Permanent));
        let names = |review: &CleanupReview| {
            review
                .content(Glyphs::Utf8)
                .2
                .into_iter()
                .map(|row| row.text[row.path_prefix_len.unwrap_or(0)..].to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&review), ["c", "a", "b"]);
        review.event(
            &mut Input::new(false),
            &Event::Key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE)),
        );
        assert_eq!(names(&review), ["b", "a", "c"]);
    }

    #[test]
    fn review_paths_are_root_relative_single_line_and_disambiguate_roots() {
        use crate::{
            cleanup::FilesystemMark, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        let temp = tempfile::tempdir().unwrap();
        let mut snapshots = Vec::new();
        for root in ["first", "second"] {
            let dir = temp.path().join(root);
            std::fs::create_dir_all(dir.join("src/long-directory")).unwrap();
            std::fs::write(dir.join("src/long-directory/file.rs"), b"fixture").unwrap();
            snapshots.push(NativeSnapshotProvider.open(&dir).unwrap());
        }
        let mut selection = CleanupSelection::default();
        let first_file = snapshots[0]
            .entries()
            .find(|entry| entry.path.ends_with("file.rs"))
            .unwrap();
        let mut single = CleanupSelection::default();
        single.flag_filesystem(
            FilesystemMark::from_snapshot(&snapshots[0], first_file.id, vec![]).unwrap(),
        );
        let single_review =
            CleanupReview::new(single.plan(Some(&snapshots[0]), CleanupMode::Permanent));
        let (_, _, single_rows) = single_review.content(Glyphs::Utf8);
        assert!(single_rows.iter().any(|row| {
            row.text[row.path_prefix_len.unwrap_or(0)..].starts_with("src")
                && row.text.ends_with("file.rs")
        }));
        assert!(
            single_rows
                .iter()
                .all(|row| !row.text.contains(temp.path().to_string_lossy().as_ref()))
        );
        for snapshot in &snapshots {
            let file = snapshot
                .entries()
                .find(|entry| entry.path.ends_with("file.rs"))
                .unwrap();
            selection
                .flag_filesystem(FilesystemMark::from_snapshot(snapshot, file.id, vec![]).unwrap());
        }
        let review =
            CleanupReview::new(selection.plan(Some(&snapshots[0]), CleanupMode::Permanent));
        let (_, _, lines) = review.content(Glyphs::Utf8);
        let rows = wrap_rows(lines, 24, Glyphs::Utf8);
        let text = rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>();
        assert!(text.iter().any(|line| line.starts_with("[1] Root: ")));
        assert!(text.iter().any(|line| line.starts_with("[2] Root: ")));
        assert!(
            text.iter()
                .any(|line| line.contains("[1] …") && line.ends_with("/file.rs")
                    || line.contains("[1] …") && line.ends_with("\\file.rs"))
        );
        assert!(
            text.iter()
                .any(|line| line.contains("[2] …") && line.ends_with("file.rs"))
        );
        assert!(!text.iter().any(|line| line.contains("complete |")));
        assert!(text.iter().all(|line| line.width() <= 24));
        let ascii = wrap_rows(
            vec![ReviewLine::path("", "very/long/example/file.rs")],
            16,
            Glyphs::Ascii,
        );
        assert!(ascii[0].text.starts_with("..."));
        assert!(ascii[0].text.ends_with("/file.rs"));
    }

    #[test]
    fn size_colors_survive_wrapping_without_coloring_units_or_paths() {
        use crate::palette::{ColorDepth, TerminalPalette, Theme};
        for theme in [Theme::Dark, Theme::Light] {
            let palette = TerminalPalette {
                theme,
                depth: ColorDepth::TrueColor,
            };
            let style = palette.ratatui(crate::map::StyleRole::Panel);
            let mut line = ReviewLine::from("path 4.0 MiB | reclaim ".to_owned());
            line.push_size(Bytes::Known((4 << 20) + 1));
            let lines = wrap_rows(vec![line], 26, Glyphs::Utf8);
            let area = Rect::new(0, 0, 26, lines.len() as u16);
            let mut buf = Buffer::empty(area);
            for (y, line) in lines.iter().enumerate() {
                line.render(
                    Rect::new(0, y as u16, area.width, 1),
                    &mut buf,
                    style.fg(Color::Cyan),
                    style,
                );
                for range in &line.units {
                    let x = line.text[..range.start].width();
                    for offset in 0..range.len() {
                        assert_eq!(buf[((x + offset) as u16, y as u16)].fg, style.fg.unwrap());
                    }
                }
            }
            let green = palette.size_ratatui(SizeColor::Green).fg.unwrap();
            let mut green_chars = String::new();
            for cell in &buf.content {
                if cell.fg == green {
                    green_chars.push_str(cell.symbol());
                    assert_eq!(cell.bg, palette.size_ratatui(SizeColor::Green).bg.unwrap());
                }
            }
            assert_eq!(green_chars, "4.0");
            assert_ne!(buf[(5, 0)].fg, green, "path text is not a size value");
        }
    }

    #[test]
    fn review_footer_colors_the_key_but_not_its_action() {
        use crate::{
            cleanup::FilesystemMark, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"fixture").unwrap();
        let snapshot = NativeSnapshotProvider.open(temp.path()).unwrap();
        let entry = snapshot
            .entries()
            .find(|entry| entry.id != snapshot.root().id)
            .unwrap();
        let mut selection = CleanupSelection::default();
        selection
            .flag_filesystem(FilesystemMark::from_snapshot(&snapshot, entry.id, vec![]).unwrap());
        let mut review =
            CleanupReview::new(selection.plan(Some(&snapshot), CleanupMode::Permanent));
        let area = Rect::new(0, 0, 100, 14);
        let base = Style::default().fg(Color::White).bg(Color::Black);
        let mut buf = Buffer::empty(area);
        review.draw(area, &mut buf, base, Glyphs::Ascii);
        let row = (0..area.height)
            .find(|&y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .contains("Esc  Cancel")
            })
            .unwrap();
        let text = (0..area.width)
            .map(|x| buf[(x, row)].symbol())
            .collect::<String>();
        let esc = text.find("Esc  Cancel").unwrap() as u16;
        assert_ne!(buf[(esc, row)].fg, Color::White);
        assert_eq!(buf[(esc + 5, row)].fg, Color::White);
    }

    #[test]
    fn long_confirmation_list_scrolls_without_moving_the_footer_or_coloring_paths() {
        use crate::{
            cleanup::FilesystemMark, scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider,
        };
        let temp = tempfile::tempdir().unwrap();
        for index in 0..18 {
            std::fs::write(
                temp.path().join(format!("review-file-{index:02}.txt")),
                b"fixture",
            )
            .unwrap();
        }
        let snapshot = NativeSnapshotProvider.open(temp.path()).unwrap();
        let mut selection = CleanupSelection::default();
        for entry in snapshot
            .entries()
            .filter(|entry| entry.id != snapshot.root().id)
        {
            selection.flag_filesystem(
                FilesystemMark::from_snapshot(&snapshot, entry.id, vec![]).unwrap(),
            );
        }
        let mut review = CleanupReview::new(selection.plan(Some(&snapshot), CleanupMode::Trash))
            .with_default_no();
        let mut input = Input::new(false);
        for area in [Rect::new(0, 0, 80, 12), Rect::new(0, 0, 40, 8)] {
            let style = Style::default().fg(Color::White).bg(Color::Black);
            let mut first = Buffer::empty(area);
            review.scroll = 0;
            review.draw(area, &mut first, style, Glyphs::Utf8);
            let row = |buffer: &Buffer, y| {
                (0..area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            };
            let footer_before = row(&first, area.height - 3);
            assert!(
                footer_before.contains("[No]")
                    && footer_before.contains("Enter")
                    && footer_before.contains("Esc"),
                "{footer_before}"
            );
            let path_cell = (3..area.height - 3)
                .flat_map(|y| (2..area.width - 2).map(move |x| (x, y)))
                .find(|&(x, y)| first[(x, y)].fg == Color::White && first[(x, y)].symbol() != " ")
                .expect("a neutral-colored path is visible");
            assert_eq!(first[path_cell].fg, Color::White);
            let wheel = Event::Mouse(crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::ScrollDown,
                column: 5,
                row: 4,
                modifiers: KeyModifiers::NONE,
            });
            assert!(matches!(
                review.event(&mut input, &wheel),
                ReviewEvent::Redraw
            ));
            assert_eq!(review.scroll, 1);
            assert!(matches!(
                review.event(
                    &mut input,
                    &Event::Key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
                ),
                ReviewEvent::Redraw
            ));
            let mut last = Buffer::empty(area);
            review.draw(area, &mut last, style, Glyphs::Utf8);
            assert_eq!(row(&last, area.height - 3), footer_before);
            assert!(review.scroll > 0);
            if area.width >= 80 {
                assert!((0..area.height).any(|y| row(&last, y).contains("review-file-17")));
            }
            assert!(!matches!(
                review.event(
                    &mut input,
                    &Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
                ),
                ReviewEvent::Confirmed(_)
            ));
        }
    }

    #[test]
    fn docker_only_preview_preserves_marks_and_cannot_confirm_after_mode_changes() {
        let object = DockerObject::dangling_test_image("provider-fixture");
        let expected = object.object_ref.clone();
        let mut selection = CleanupSelection::default();
        selection.flag_docker(object);
        let plan = selection
            .plan(None, CleanupMode::Permanent)
            .into_read_only_preview();
        assert_eq!(plan.rows().len(), 1);
        assert!(
            matches!(&plan.rows()[0].target, CleanupTarget::Docker(target) if **target == expected)
        );
        let plan = plan
            .with_mode(CleanupMode::Trash)
            .with_mode(CleanupMode::Permanent);
        assert!(plan.rows()[0].blocked.is_some());
        let plan = match plan.confirm(CleanupMode::Permanent.confirmation()) {
            Ok(_) => panic!("read-only preview authorized cleanup"),
            Err(plan) => plan,
        };
        let mut widget = CleanupReview::new(plan);
        let area = Rect::new(0, 0, 180, 20);
        let mut buffer = Buffer::empty(area);
        widget.draw(area, &mut buffer, Style::default(), Glyphs::Utf8);
        let rendered: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(rendered.contains("provider-fixture"));
        assert!(rendered.contains("read-only preview"));
        let mut input = Input::new(false);
        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!matches!(
            widget.event(&mut input, &enter),
            ReviewEvent::Confirmed(_)
        ));
    }
}
#[cfg(windows)]
#[test]
fn cleanup_review_displays_windows_paths_without_verbatim_prefix_or_escaped_separators() {
    let target = CleanupTarget::Filesystem(r"\\?\C:\Windows\System32\example.dll".into());
    assert_eq!(
        self::target(&target, &[], Glyphs::Utf8),
        r"C:\Windows\System32\example.dll"
    );
}
