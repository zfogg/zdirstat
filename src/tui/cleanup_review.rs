//! Shared terminal preview and explicit confirmation for an already-resolved cleanup plan.

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph, Widget, Wrap},
};

use crate::{
    cleanup::{CleanupMode, CleanupPlan, CleanupResults, CleanupTarget, ConfirmedCleanup},
    map::{Glyphs, escape_label},
    query::bytes,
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
    // Both plans are captured from the same selection and snapshot when review
    // opens. Changing mode never adds targets from a more recent revision.
    trash: Option<CleanupPlan>,
    permanent: Option<CleanupPlan>,
    mode: CleanupMode,
    editor: Option<LineEditor>,
    results: Option<CleanupResults>,
    message: Option<&'static str>,
    scroll: usize,
    limit: usize,
    page: usize,
}

impl CleanupReview {
    pub fn new(trash: CleanupPlan, permanent: CleanupPlan, mode: CleanupMode) -> Self {
        Self {
            trash: Some(trash),
            permanent: Some(permanent),
            mode,
            editor: None,
            results: None,
            message: None,
            scroll: 0,
            limit: 0,
            page: 1,
        }
    }

    pub fn context(&self) -> Context {
        self.editor
            .as_ref()
            .map_or(Context::CleanupReview, |editor| {
                Context::Editor(editor.mode())
            })
    }

    pub fn set_vim(&mut self, enabled: bool) {
        if let Some(editor) = &mut self.editor {
            editor.set_vim(enabled);
        }
    }

    fn plan_slot(&mut self) -> &mut Option<CleanupPlan> {
        match self.mode {
            CleanupMode::Trash => &mut self.trash,
            CleanupMode::Permanent => &mut self.permanent,
        }
    }

    pub fn plan(&self) -> Option<&CleanupPlan> {
        match self.mode {
            CleanupMode::Trash => self.trash.as_ref(),
            CleanupMode::Permanent => self.permanent.as_ref(),
        }
    }

    pub fn finish(&mut self, results: CleanupResults) {
        self.trash = None;
        self.permanent = None;
        self.editor = None;
        self.results = Some(results);
        self.scroll = 0;
        self.limit = 0;
    }

    pub fn event(&mut self, input: &mut Input, event: &Event) -> ReviewEvent {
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
                    let slot = self.plan_slot();
                    let Some(plan) = slot.take() else {
                        return ReviewEvent::Wait;
                    };
                    match plan.confirm(&phrase) {
                        Ok(confirmed) => {
                            self.editor = None;
                            self.trash = None;
                            self.permanent = None;
                            self.message = None;
                            input.clear();
                            return ReviewEvent::Confirmed(confirmed);
                        }
                        Err(plan) => {
                            *slot = Some(plan);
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
                self.scroll = 0;
                self.message = None;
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
        let title = match self.mode {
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
                let path = escape_label(refresh.root.as_os_str(), glyphs);
                if let Some(error) = &refresh.error {
                    lines.push(format!(
                        "Refresh failed {path}  {}",
                        escape_label(error.as_ref(), glyphs)
                    ));
                } else {
                    lines.push(format!("Refreshed {path}"));
                }
            }
        } else if let Some(plan) = self.plan() {
            header = format!("{title} | {} targets | Esc Cancel", plan.rows().len());
            lines.push(format!(
                "Estimated reclaim {} B",
                bytes(plan.filesystem_estimate())
            ));
            if plan.rows().is_empty() {
                lines.push("Mark paths with Space to review them.".into());
            } else {
                lines.push("Enter Confirm | p Permanent deletion | t Trash".into());
            }
            for row in plan.rows() {
                lines.push(target(&row.target, glyphs));
                if let Some(reason) = row.blocked {
                    lines.push(format!("  Blocked  {reason}"));
                }
                if let Some(coverage) = row.coverage {
                    lines.push(format!(
                        "  {} | {} B | {} descendants",
                        coverage.as_str(),
                        bytes(row.estimate),
                        row.members.len()
                    ));
                }
                lines.extend(
                    row.members
                        .iter()
                        .map(|path| format!("  {}", escape_label(path.as_os_str(), glyphs))),
                );
            }
        } else {
            header = format!("{title} | Applying reviewed plan");
        }
        if let Some(message) = self.message {
            lines.insert(0, message.into());
        }
        Paragraph::new(header)
            .style(style)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        let body = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        self.page = usize::from(body.height).max(1);
        self.limit = lines.len().saturating_sub(1);
        self.scroll = self.scroll.min(self.limit);
        Paragraph::new(
            lines
                .iter()
                .skip(self.scroll)
                .take(self.page)
                .map(|line| line.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .style(style)
        .wrap(Wrap { trim: false })
        .render(body, buf);
    }
}

fn target(target: &CleanupTarget, glyphs: Glyphs) -> String {
    match target {
        CleanupTarget::Filesystem(path) => escape_label(path.as_os_str(), glyphs),
        CleanupTarget::Docker(object) => escape_label(
            format!("{:?} {}", object.kind(), object.id()).as_ref(),
            glyphs,
        ),
    }
}
