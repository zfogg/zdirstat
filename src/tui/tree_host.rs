use std::collections::{BTreeSet, HashMap};

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph, Widget, Wrap},
};

use crate::{
    map::{TileId, effective_metric, escape_label},
    snapshot::{ByteMetric, EntryId, Snapshot},
};

use super::{
    FrameSource, MapApp, Outcome,
    input::{Action, Context, LineEditor},
    panels::{CleanupMode, MarkTarget, Pane, PaneIntent},
    tree::{TreeAction, TreeQuery, TreeState, TreeWidget, from_action},
};

#[derive(Default)]
pub(super) struct TreeHost {
    pub states: HashMap<EntryId, TreeState>,
    pub marks: BTreeSet<EntryId>,
    pub editor: Option<LineEditor>,
    review: Option<Review>,
    revealed: Option<(EntryId, TileId)>,
    message: Option<&'static str>,
}

struct Review {
    mode: CleanupMode,
    targets: Vec<EntryId>,
    scroll: u16,
}

impl TreeHost {
    fn prepare(
        &mut self,
        snapshot: &Snapshot,
        root: EntryId,
        metric: ByteMetric,
        page: usize,
    ) -> &mut TreeState {
        let tree = self
            .states
            .entry(root)
            .or_insert_with(|| TreeState::new(snapshot, root, metric));
        tree.set_metric(snapshot, metric);
        tree.fit_viewport(page);
        tree
    }

    pub(super) fn reconcile(&mut self, previous: &Snapshot, next: &Snapshot) {
        self.states = std::mem::take(&mut self.states)
            .into_values()
            .map(|mut state| {
                state.reconcile(previous, next);
                (state.root(), state)
            })
            .collect();
        self.revealed = None;
    }
}

impl<R: FrameSource> MapApp<'_, R> {
    pub(super) fn tree_cursor(&self) -> Option<EntryId> {
        (self.panels.focus() == Pane::Tree)
            .then(|| self.tree.states.get(&self.state.root())?.cursor())
            .flatten()
    }

    pub(super) fn tree_context(&self) -> Option<Context> {
        if self.tree.review.is_some() {
            Some(Context::CleanupReview)
        } else if let Some(editor) = &self.tree.editor {
            Some(Context::Editor(editor.mode()))
        } else if self.panels.focus() == Pane::Tree {
            Some(Context::Tree)
        } else {
            None
        }
    }

    pub(super) fn prepare_tree(&mut self, page: usize) -> &mut TreeState {
        let root = self.state.root();
        let metric = effective_metric(self.snapshot.entry(root).unwrap(), self.options.metric);
        self.tree.prepare(&self.snapshot, root, metric, page)
    }

    pub(super) fn reveal_map_selection(&mut self, page: usize) {
        let Some(selection) = self.state.selection() else {
            return;
        };
        let root = self.state.root();
        if self.tree.revealed == Some((root, selection)) {
            return;
        }
        let members = match selection {
            TileId::Entry(id) => vec![id],
            TileId::Group(_) => self.group_members(selection).unwrap_or_default(),
        };
        if members.is_empty() {
            return;
        }
        let snapshot = &self.snapshot;
        let metric = effective_metric(snapshot.entry(root).unwrap(), self.options.metric);
        self.tree
            .prepare(snapshot, root, metric, page)
            .reveal_entries(snapshot, members, page);
        self.tree.revealed = Some((root, selection));
    }

    pub(super) fn tree_action(&mut self, action: Action, area: Rect) -> Outcome {
        let page = TreeWidget::row_capacity(self.tree_pane(area));
        self.tree.message = None;
        if action == Action::Filter {
            let query = self.prepare_tree(page).query();
            let text = query.text.to_string_lossy();
            let draft = if query.pattern {
                format!("glob:{text}")
            } else {
                text.into_owned()
            };
            self.tree.editor = Some(LineEditor::new(draft, self.input.vim()));
            self.reset_input();
            return Outcome::Redraw;
        }
        let Some(action) = from_action(action, self.prepare_tree(page)) else {
            return Outcome::Wait;
        };
        self.apply_tree(action, page)
    }

    pub(super) fn apply_tree(&mut self, action: TreeAction, page: usize) -> Outcome {
        let snapshot = &self.snapshot;
        let root = self.state.root();
        let metric = effective_metric(snapshot.entry(root).unwrap(), self.options.metric);
        match self
            .tree
            .prepare(snapshot, root, metric, page)
            .action(snapshot, action, page)
        {
            Ok(Some(PaneIntent::ToggleMark(MarkTarget::Entry(_))))
                if self.input.workspace_available() =>
            {
                return Outcome::Flag;
            }
            Ok(Some(PaneIntent::ReviewCleanup(_))) if self.input.workspace_available() => {
                return Outcome::Review;
            }
            Ok(Some(PaneIntent::ToggleMark(MarkTarget::Entry(id)))) => {
                if !self.tree.marks.remove(&id) {
                    if snapshot.archive().is_some() {
                        self.tree.message = Some("Archive members are read-only");
                    } else if id == snapshot.root().id {
                        self.tree.message = Some("The scan root cannot be removed");
                    } else {
                        self.tree.marks.insert(id);
                    }
                }
            }
            Ok(Some(PaneIntent::ReviewCleanup(mode))) => {
                self.tree.review = Some(Review {
                    mode,
                    targets: self.tree.marks.iter().copied().collect(),
                    scroll: 0,
                });
                self.reset_input();
            }
            Err(_) => {
                self.tree.message = Some("Invalid search. Check escapes and query length.");
            }
            _ => {}
        }
        Outcome::Redraw
    }

    pub(super) fn tree_modal_event(&mut self, event: &Event, area: Rect) -> Option<Outcome> {
        if let Some(editor) = &mut self.tree.editor {
            let outcome = match event {
                Event::Key(key) => match self.input.resolve(*key, Context::Editor(editor.mode())) {
                    Some(Action::Activate) => {
                        let text = editor.text();
                        // Explicit glob syntax follows the shared query matcher.
                        let (pattern, text) = text
                            .strip_prefix("glob:")
                            .map_or((false, text), |text| (true, text));
                        let query = TreeQuery {
                            text: text.into(),
                            pattern,
                        };
                        let page = TreeWidget::row_capacity(self.tree_pane(area));
                        self.apply_tree(TreeAction::SetQuery(query), page);
                        if self.tree.message.is_none() {
                            self.tree.editor = None;
                        }
                        self.reset_input();
                        Outcome::Redraw
                    }
                    Some(action) if editor.apply(action) => Outcome::Redraw,
                    Some(Action::Escape) => {
                        self.tree.editor = None;
                        self.reset_input();
                        Outcome::Redraw
                    }
                    Some(Action::PasteClipboard) => {
                        if let Ok(text) = super::config::read_clipboard() {
                            editor.paste(&text);
                        }
                        Outcome::Redraw
                    }
                    _ => Outcome::Wait,
                },
                Event::Paste(text) => {
                    editor.paste(text);
                    Outcome::Redraw
                }
                Event::Resize(_, _) => Outcome::Redraw,
                _ => Outcome::Wait,
            };
            return Some(outcome);
        }
        let review = self.tree.review.as_mut()?;
        let outcome = match event {
            Event::Key(key) => {
                let page = super::widgets::body_height(area).saturating_sub(3).max(1);
                match self.input.resolve(*key, Context::CleanupReview) {
                    Some(Action::Escape) => {
                        self.tree.review = None;
                        self.reset_input();
                    }
                    Some(Action::Move(super::Direction::Up)) => {
                        review.scroll = review.scroll.saturating_sub(1)
                    }
                    Some(Action::Move(super::Direction::Down)) => {
                        review.scroll = review.scroll.saturating_add(1)
                    }
                    Some(Action::PageUp) => review.scroll = review.scroll.saturating_sub(page),
                    Some(Action::PageDown) => review.scroll = review.scroll.saturating_add(page),
                    Some(Action::First) => review.scroll = 0,
                    Some(Action::Last) => review.scroll = u16::MAX,
                    _ => return Some(Outcome::Wait),
                }
                Outcome::Redraw
            }
            Event::Resize(_, _) => Outcome::Redraw,
            _ => Outcome::Wait,
        };
        Some(outcome)
    }

    pub(super) fn draw_tree_modal(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        style: Style,
        focus: Style,
    ) {
        if area.is_empty() {
            return;
        }
        if let Some(editor) = &self.tree.editor {
            let before = escape_label(
                editor.text()[..editor.caret()].as_ref(),
                self.options.glyphs,
            );
            let after = escape_label(
                editor.text()[editor.caret()..].as_ref(),
                self.options.glyphs,
            );
            let lines = [
                format!("Tree search ({:?})", editor.mode()),
                format!("{before}|{after}"),
                String::from("Enter Search | Esc Back | glob: for patterns"),
                self.tree.message.unwrap_or_default().to_owned(),
            ];
            Clear.render(area, buf);
            Paragraph::new(lines.join("\n"))
                .style(style)
                .wrap(Wrap { trim: false })
                .render(area, buf);
        } else if let Some(review) = &mut self.tree.review {
            let label = match review.mode {
                CleanupMode::Trash => "Trash",
                CleanupMode::Permanent => "Permanent removal",
            };
            let mut lines = vec![format!(
                "{label} | {} marked paths | Esc Cancel",
                review.targets.len()
            )];
            lines.extend(
                review
                    .targets
                    .iter()
                    .filter_map(|id| self.snapshot.entry(*id))
                    .map(|entry| escape_label(entry.path.as_os_str(), self.options.glyphs)),
            );
            let paragraph = Paragraph::new(lines.join("\n"))
                .style(style)
                .wrap(Wrap { trim: false });
            review.scroll = review.scroll.min(
                u16::try_from(
                    paragraph
                        .line_count(area.width)
                        .saturating_sub(usize::from(area.height)),
                )
                .unwrap_or(u16::MAX),
            );
            Clear.render(area, buf);
            paragraph.scroll((review.scroll, 0)).render(area, buf);
        } else if let Some(message) = self.tree.message {
            let line = Rect::new(area.x, area.y, area.width, 1);
            Paragraph::new(message).style(focus).render(line, buf);
        }
    }
}
