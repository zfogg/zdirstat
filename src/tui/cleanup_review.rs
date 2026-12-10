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

use std::path::PathBuf;

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::Line,
    widgets::{Clear, Paragraph, Widget, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    cleanup::{CleanupMode, CleanupPlan, CleanupResults, CleanupTarget, ConfirmedCleanup},
    map::{Glyphs, escape_label},
    query::bytes,
    util::format::display_path,
};

use super::{
    Direction,
    input::{Action, Context, Input, LineEditor},
};

pub enum ReviewEvent {
    Wait,
    Redraw,
    Close,
    Confirmed(ConfirmedCleanup),
}

pub struct CleanupReview {
    plan: Option<CleanupPlan>,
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
}

struct ReviewLines {
    width: u16,
    glyphs: Glyphs,
    title: String,
    rows: Vec<String>,
}

impl CleanupReview {
    pub fn new(plan: CleanupPlan) -> Self {
        let mode = plan.mode();
        Self {
            plan: Some(plan),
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
        }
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
                action => return self.scroll(action),
            }
            return ReviewEvent::Redraw;
        }
        self.scroll_review(input, event)
    }

    fn scroll_review(&mut self, input: &mut Input, event: &Event) -> ReviewEvent {
        let action = match event {
            Event::Resize(_, _) => return ReviewEvent::Redraw,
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

    pub fn draw(&mut self, area: Rect, buf: &mut Buffer, style: Style, glyphs: Glyphs) {
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        buf.set_style(area, style);
        let mut header_height = 1;
        if let Some(yes) = self.choice
            && area.height > 1
        {
            let selection = if yes { "[Yes]   No" } else { " Yes   [No]" };
            let row = Rect::new(area.x, area.y + 1, area.width, 1);
            Line::raw(format!("{selection}   Tab / y / n, Enter"))
                .style(style)
                .render(row, buf);
            header_height += 1;
        }
        let body = Rect::new(
            area.x,
            area.y + header_height,
            area.width,
            area.height - header_height,
        );
        let cached = self.display.take();
        if self.editor.is_some() {
            let (title, lines) = self.content(glyphs);
            render_title(&title, area, buf, style);
            Paragraph::new(lines.join("\n"))
                .style(style)
                .wrap(Wrap { trim: false })
                .render(body, buf);
            self.display = cached;
            return;
        }
        let display = cached
            .filter(|display| display.width == area.width && display.glyphs == glyphs)
            .unwrap_or_else(|| {
                let (title, rows) = self.content(glyphs);
                ReviewLines {
                    width: area.width,
                    glyphs,
                    title,
                    rows: wrap_rows(rows, usize::from(area.width)),
                }
            });
        render_title(&display.title, area, buf, style);
        self.page = usize::from(body.height).max(1);
        self.limit = display.rows.len().saturating_sub(self.page);
        self.scroll = self.scroll.min(self.limit);
        let visible = display
            .rows
            .iter()
            .skip(self.scroll)
            .take(self.page)
            .map(|line| Line::raw(line.as_str()))
            .collect::<Vec<_>>();
        render_rows(visible, body, buf, style);
        self.display = Some(display);
    }

    fn content(&self, glyphs: Glyphs) -> (String, Vec<String>) {
        let title = match self.mode {
            CleanupMode::Trash if self.choice.is_some() && cfg!(windows) => "Recycle Bin",
            CleanupMode::Trash => "Trash",
            CleanupMode::Permanent => "Permanent deletion",
        };
        let header;
        let mut lines = Vec::new();
        if let Some(editor) = &self.editor {
            header = format!("{title} | Confirm | Esc Back");
            lines.push(format!("Type {} then Enter", self.mode.confirmation()));
            let before = escape_label(editor.text()[..editor.caret()].as_ref(), glyphs);
            let after = escape_label(editor.text()[editor.caret()..].as_ref(), glyphs);
            lines.push(format!("{:?}  {before}|{after}", editor.mode()));
        } else if let Some(results) = &self.results {
            header = format!("{title} results | Esc Close");
            for item in &results.items {
                let outcome = escape_label(format!("{:?}", item.outcome).as_ref(), glyphs);
                lines.push(format!("{outcome}  {}", target(&item.target, glyphs)));
            }
            for refresh in &results.refresh {
                let path = display_path(&refresh.root, glyphs);
                if let Some(error) = &refresh.error {
                    lines.push(format!(
                        "Refresh failed {path}  {}",
                        escape_label(error.as_ref(), glyphs)
                    ));
                } else if let Some(pending) = &self.reconciliation {
                    if pending.contains(&refresh.root) {
                        lines.push(format!("Index reconciliation still running {path}"));
                    } else {
                        lines.push(format!("Refreshed {path} | index reconciled"));
                    }
                } else {
                    lines.push(format!("Refreshed {path}"));
                }
            }
        } else if let Some(plan) = self.plan() {
            header = format!("{title} | {} targets | Esc Cancel", plan.rows().len());
            if plan.is_read_only() {
                lines.push("Read-only preview; execution unavailable".into());
            }
            lines.push(format!(
                "Estimated reclaim {} B",
                bytes(plan.filesystem_estimate())
            ));
            if plan.rows().is_empty() {
                lines.push("No eligible marked or focused paths.".into());
            } else if self.choice.is_none() && !plan.is_read_only() {
                lines.push("Enter Confirm | p Permanent deletion | t Trash".into());
            }
            for row in plan.rows() {
                lines.push(target(&row.target, glyphs));
                if let Some(reason) = row.blocked {
                    lines.push(format!("  Blocked  {reason}"));
                }
                if let Some(coverage) = row.coverage {
                    lines.push(format!(
                        "  {} | allocated {} | reclaim {} | {} descendants",
                        coverage.as_str(),
                        crate::util::format::format_byte_measure(
                            row.allocated,
                            crate::util::format::ByteUnits::Iec
                        ),
                        crate::util::format::format_byte_measure(
                            row.estimate,
                            crate::util::format::ByteUnits::Iec
                        ),
                        row.members.len()
                    ));
                    if row.unselected_links {
                        lines.push("  Other hard links exist; this target alone cannot reclaim shared space.".into());
                    }
                }
                lines.extend(
                    row.members
                        .iter()
                        .map(|path| format!("  {}", display_path(path, glyphs))),
                );
            }
        } else {
            header = format!("{title} | Applying reviewed plan");
        }
        if let Some(message) = self.message {
            lines.insert(0, message.into());
        }
        (header, lines)
    }
}

fn render_title(title: &str, area: Rect, buf: &mut Buffer, style: Style) {
    Line::raw(title)
        .style(style)
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
}

fn render_rows(lines: Vec<Line<'_>>, area: Rect, buf: &mut Buffer, style: Style) {
    Paragraph::new(lines).style(style).render(area, buf);
}

fn wrap_rows(lines: Vec<String>, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in lines {
        let mut cells = 0;
        let mut start = 0;
        for (offset, grapheme) in line.grapheme_indices(true) {
            let next = grapheme.width();
            if cells + next > width && offset > start {
                rows.push(line[start..offset].to_owned());
                start = offset;
                cells = 0;
            }
            cells += next;
        }
        rows.push(line[start..].to_owned());
    }
    rows
}

fn target(target: &CleanupTarget, glyphs: Glyphs) -> String {
    match target {
        CleanupTarget::Filesystem(path) => display_path(path, glyphs),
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
        self::target(&target, Glyphs::Utf8),
        r"C:\Windows\System32\example.dll"
    );
}
