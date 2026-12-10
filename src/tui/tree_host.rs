use std::{
    collections::{BTreeSet, HashMap},
    ops::ControlFlow,
    sync::Arc,
};

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    widgets::{Clear, Paragraph, Widget, Wrap},
};

use crate::{
    cleanup::{
        CleanupPlan, CleanupResults, CleanupSelection, CleanupTarget, ConfirmedCleanup,
        FilesystemMark,
    },
    docker::DockerEngine,
    map::{TileId, effective_metric, escape_label},
    operation_metrics::Count,
    scan::NativeSnapshotProvider,
    snapshot::{ByteMetric, EntryId, Snapshot},
    telemetry::KeyValue,
};

use super::{
    FrameSource, MapApp, Outcome,
    cleanup_job::CleanupJob,
    cleanup_review::{CleanupReview, ReviewEvent},
    input::{Action, Context, KeyboardShortcutTextColorized, LineEditor},
    panels::{CleanupMode, MarkTarget, Pane, PaneIntent},
    tree::{TreeAction, TreeQuery, TreeState, TreeWidget, from_action, record_mark_state},
    widgets::MapSnapshot,
};

static REVIEW_UI_EVENTS: Count = Count::new("zdirstat.tui.tree.review.events", "{transition}");

fn review_ui_event(transition: &'static str) {
    REVIEW_UI_EVENTS.add(1, &[KeyValue::new("tree.review.transition", transition)]);
}

#[derive(Default)]
pub(super) struct TreeHost {
    pub states: HashMap<EntryId, TreeState>,
    pub marked_ids: BTreeSet<EntryId>,
    marks: CleanupSelection,
    pub native: bool,
    pub editor: Option<LineEditor>,
    pub review: Option<CleanupReview>,
    pending: Option<PendingCleanup>,
    revealed: Option<(EntryId, TileId)>,
    message: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Plan,
    Execute,
}

struct PendingCleanup {
    activity: Activity,
    job: CleanupJob<CleanupUpdate>,
    cancelled: bool,
}

enum CleanupUpdate {
    Plan(CleanupPlan),
    Finished(CleanupResults, Option<Arc<Snapshot>>),
}

impl TreeHost {
    pub(super) fn selection(&self) -> &CleanupSelection {
        &self.marks
    }

    pub(super) fn take_selection(&mut self) -> CleanupSelection {
        if let Some(pending) = &mut self.pending
            && matches!(pending.activity, Activity::Plan)
        {
            pending.cancelled = true;
        }
        self.marked_ids.clear();
        std::mem::take(&mut self.marks)
    }

    pub(super) fn cleanup_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn track_cleanup(
        &mut self,
        activity: Activity,
        task: impl FnOnce() -> CleanupUpdate + Send + 'static,
    ) {
        match CleanupJob::start(task) {
            Ok(job) => {
                self.pending = Some(PendingCleanup {
                    activity,
                    job,
                    cancelled: false,
                })
            }
            Err(_) => {
                self.review = None;
                self.message = Some("Could not start cleanup worker");
            }
        }
    }

    fn prepare(
        &mut self,
        snapshot: &Snapshot,
        root: EntryId,
        requested_metric: ByteMetric,
        page: usize,
    ) -> &mut TreeState {
        let metric = effective_metric(snapshot.entry(root).unwrap(), requested_metric);
        let tree = self
            .states
            .entry(root)
            .or_insert_with(|| TreeState::new(snapshot, root, metric));
        tree.set_metric(snapshot, metric);
        tree.fit_viewport(page);
        tree
    }

    pub(super) fn reconcile(&mut self, previous: &Snapshot, next: &Snapshot) {
        let old_scan_root = previous.root().id;
        self.states = std::mem::take(&mut self.states)
            .into_iter()
            .filter_map(|(old_root, mut tree)| {
                tree.reconcile(previous, next);
                (old_root == old_scan_root || tree.root() != next.root().id)
                    .then_some((tree.root(), tree))
            })
            .collect();
        self.marked_ids = self
            .marks
            .filesystem()
            .iter()
            .filter_map(|mark| mark.resolve(next).map(|entry| entry.id))
            .collect();
        self.revealed = None;
        self.report_marks();
    }

    fn report_marks(&self) {
        let resolved = self.marked_ids.len();
        record_mark_state(
            resolved,
            self.marks.filesystem().len().saturating_sub(resolved),
        );
    }

    fn toggle_mark(&mut self, snapshot: &Snapshot, id: EntryId) {
        let Some(entry) = snapshot.entry(id) else {
            return;
        };
        if self
            .marks
            .filesystem()
            .iter()
            .any(|mark| mark.path() == entry.path)
        {
            self.marks
                .unflag(&CleanupTarget::Filesystem(entry.path.clone()));
            if !self.marked_ids.remove(&id) {
                self.message = Some("Cleared unresolved mark");
            }
        } else if let Some(mark) =
            FilesystemMark::from_snapshot(snapshot, id, vec!["Marked in filesystem tree".into()])
        {
            self.marks.flag_filesystem(mark);
            self.marked_ids.insert(id);
        } else {
            self.message = Some(if snapshot.archive().is_some() {
                "Archive members are read-only"
            } else {
                "The scan root cannot be removed"
            });
        }
        self.report_marks();
    }
}

impl<R: FrameSource> MapApp<'_, R> {
    pub(super) fn tree_cursor(&self) -> Option<EntryId> {
        if self.panels.focus() == Pane::Tree {
            if let Some(tree) = &self.remote_tree {
                return tree.trusted_focused_entry().map(|entry| entry.id);
            }
            if self.indexed_page {
                return None;
            }
        }
        (self.panels.focus() == Pane::Tree)
            .then(|| self.tree.states.get(&self.state.browse_root())?.cursor())
            .flatten()
    }

    pub(super) fn tree_context(&self) -> Option<Context> {
        if let Some(pending) = self
            .tree
            .pending
            .as_ref()
            .filter(|pending| !pending.cancelled)
        {
            Some(match pending.activity {
                Activity::Plan => Context::CleanupProgress,
                Activity::Execute => Context::CleanupApplying,
            })
        } else if let Some(review) = &self.tree.review {
            Some(review.context())
        } else if let Some(editor) = &self.tree.editor {
            Some(Context::Editor(editor.mode()))
        } else if self.panels.focus() == Pane::Tree {
            Some(Context::Tree)
        } else {
            None
        }
    }

    pub(super) fn prepare_tree(&mut self, page: usize) -> &mut TreeState {
        self.tree.prepare(
            &self.snapshot,
            self.state.browse_root(),
            self.options.metric,
            page,
        )
    }

    pub(super) fn reveal_map_selection(&mut self, page: usize) {
        let Some(selection) = self.state.selection() else {
            return;
        };
        if let Some(tree) = &mut self.remote_tree {
            if let TileId::Entry(id) = selection {
                tree.action(TreeAction::Reveal(id), page);
            }
            return;
        }
        if self.indexed_page {
            return;
        }
        let root = self.state.browse_root();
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
        self.tree
            .prepare(&self.snapshot, root, self.options.metric, page)
            .reveal_entries(&self.snapshot, members, page);
        self.tree.revealed = Some((root, selection));
    }

    pub(super) fn tree_action(&mut self, action: Action, area: Rect) -> Outcome {
        if self.indexed_page && self.remote_tree.is_none() {
            return Outcome::Wait;
        }
        let page = TreeWidget::row_capacity(self.tree_pane(area));
        self.tree.message = None;
        if action == Action::Filter {
            let query = if let Some(tree) = &self.remote_tree {
                tree.query().clone()
            } else {
                self.prepare_tree(page).query().clone()
            };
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
        let tree_action = if let Some(tree) = &self.remote_tree {
            super::tree::from_remote_action(action, tree)
        } else {
            from_action(action, self.prepare_tree(page))
        };
        let Some(action) = tree_action else {
            return Outcome::Wait;
        };
        self.apply_tree(action, page)
    }

    pub(super) fn apply_tree(&mut self, action: TreeAction, page: usize) -> Outcome {
        if self.indexed_page && self.remote_tree.is_none() {
            return Outcome::Wait;
        }
        self.tree.message = None;
        if let Some(tree) = &mut self.remote_tree {
            return match tree.action(action, page) {
                Some(PaneIntent::ToggleMark(MarkTarget::Entry(_))) => Outcome::Flag,
                Some(PaneIntent::ReviewCleanup(CleanupMode::Trash)) => Outcome::Review,
                Some(PaneIntent::ReviewCleanup(CleanupMode::Permanent)) => Outcome::ReviewPermanent,
                _ => Outcome::Redraw,
            };
        }
        let snapshot = &self.snapshot;
        let state = self.tree.prepare(
            snapshot,
            self.state.browse_root(),
            self.options.metric,
            page,
        );
        match state.action(snapshot, action, page) {
            Ok(Some(PaneIntent::ToggleMark(MarkTarget::Entry(_))))
                if self.input.workspace_available() =>
            {
                return Outcome::Flag;
            }
            Ok(Some(PaneIntent::ToggleMark(MarkTarget::Entry(id)))) => {
                self.tree.toggle_mark(snapshot, id);
            }
            Ok(Some(PaneIntent::ReviewCleanup(mode))) => {
                return self.review_marks(mode);
            }
            Err(_) => self.tree.message = Some("Invalid search. Check escapes and query length."),
            _ => {}
        }
        Outcome::Redraw
    }

    pub(super) fn mark_map_selection(&mut self) -> Outcome {
        self.tree.message = None;
        match self.state.selection() {
            Some(TileId::Entry(id)) => self.tree.toggle_mark(&self.snapshot, id),
            Some(TileId::Group(_)) => {
                self.tree.message = Some("Open the group to mark individual paths");
            }
            None => self.tree.message = Some("Select a map tile to mark"),
        }
        Outcome::Redraw
    }

    pub(super) fn review_marks(&mut self, mode: CleanupMode) -> Outcome {
        self.tree.message = None;
        if self.tree.cleanup_pending() {
            self.tree.message = Some("Previous cleanup preview is finishing");
            return Outcome::Redraw;
        }
        let local_snapshot = self.local_cleanup_snapshot();
        let mut marks = self.tree.marks.clone();
        if marks.filesystem().is_empty()
            && marks.docker().is_empty()
            && let Some(entry) = self.active_entry()
            && let Some(mark) =
                FilesystemMark::from_snapshot(&self.snapshot, entry.id, vec!["Focused path".into()])
        {
            marks.flag_filesystem(mark);
        }
        review_ui_event("open");
        self.tree.track_cleanup(Activity::Plan, move || {
            CleanupUpdate::Plan(marks.plan(local_snapshot.as_deref(), mode))
        });
        self.reset_input();
        Outcome::Redraw
    }

    pub(super) fn tree_modal_event(&mut self, event: &Event, area: Rect) -> Option<Outcome> {
        if let Some(pending) = self
            .tree
            .pending
            .as_mut()
            .filter(|pending| !pending.cancelled)
        {
            let outcome = match event {
                Event::Resize(_, _) => Outcome::Redraw,
                Event::Key(key)
                    if pending.activity == Activity::Plan
                        && self.input.resolve(*key, Context::CleanupProgress)
                            == Some(Action::Escape) =>
                {
                    review_ui_event("cancel_preview");
                    pending.cancelled = true;
                    self.reset_input();
                    Outcome::Redraw
                }
                _ => Outcome::Wait,
            };
            return Some(outcome);
        }
        if let Some(editor) = &mut self.tree.editor {
            let outcome = match event {
                Event::Key(key) => match self.input.resolve(*key, Context::Editor(editor.mode())) {
                    Some(Action::Activate) => {
                        let text = editor.text();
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
        Some(match review.event(&mut self.input, event) {
            ReviewEvent::Wait => Outcome::Wait,
            ReviewEvent::Redraw => Outcome::Redraw,
            ReviewEvent::Close => {
                if review.plan().is_some() {
                    review_ui_event("cancel_review");
                } else {
                    review_ui_event("close_results");
                }
                self.tree.review = None;
                self.reset_input();
                Outcome::Redraw
            }
            ReviewEvent::Confirmed(plan) => {
                self.start_tree_cleanup(plan);
                Outcome::Redraw
            }
        })
    }

    fn local_cleanup_snapshot(&self) -> Option<Arc<Snapshot>> {
        match &self.snapshot {
            MapSnapshot::Shared(snapshot) if self.tree.native => Some(Arc::clone(snapshot)),
            _ => None,
        }
    }

    fn start_tree_cleanup(&mut self, confirmed: ConfirmedCleanup) {
        let Some(previous) = self.local_cleanup_snapshot() else {
            return;
        };
        self.tree.track_cleanup(Activity::Execute, move || {
            let mut refreshed = None;
            let results = confirmed.execute(&DockerEngine::default(), |root| {
                let snapshot = NativeSnapshotProvider
                    .scan(root, Some(&previous), |_| ControlFlow::Continue(()))
                    .map_err(|error| error.to_string())?;
                refreshed = Some(Arc::new(snapshot));
                Ok(())
            });
            CleanupUpdate::Finished(results, refreshed)
        });
    }

    /// Apply a finished cleanup task. Returns true when the host should redraw.
    pub fn poll_tree_cleanup(&mut self) -> bool {
        let allocations_changed = self
            .tree
            .review
            .as_mut()
            .is_some_and(|review| review.poll_allocations());
        let Some(pending) = &self.tree.pending else {
            return allocations_changed;
        };
        let update = pending.job.poll();
        if pending.cancelled && !matches!(update, Ok(None)) {
            self.tree.pending = None;
            return false;
        }
        let update = match update {
            Ok(Some(update)) => update,
            Ok(None) => return false,
            Err(_) => {
                self.tree.pending = None;
                self.tree.review = None;
                self.tree.message = Some("Cleanup worker stopped before reporting an outcome");
                self.reset_input();
                return true;
            }
        };
        self.tree.pending = None;
        match update {
            CleanupUpdate::Plan(plan) => {
                review_ui_event("show_confirmation");
                self.tree.review = Some(CleanupReview::new(plan).with_default_no())
            }
            CleanupUpdate::Finished(results, refreshed) => {
                let removed: BTreeSet<_> = results
                    .items
                    .iter()
                    .flat_map(|item| &item.changed_paths)
                    .collect();
                for path in &removed {
                    self.tree
                        .marks
                        .unflag(&CleanupTarget::Filesystem((*path).clone()));
                }
                if let Some(snapshot) = refreshed {
                    self.replace_snapshot(snapshot);
                } else {
                    self.tree.marked_ids.retain(|id| {
                        self.snapshot
                            .entry(*id)
                            .is_some_and(|entry| !removed.contains(&entry.path))
                    });
                    self.tree.report_marks();
                }
                if let Some(review) = &mut self.tree.review {
                    review.finish(results);
                }
            }
        }
        self.reset_input();
        true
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
        if let Some(pending) = self
            .tree
            .pending
            .as_ref()
            .filter(|pending| !pending.cancelled)
        {
            let label = match pending.activity {
                Activity::Plan => "Building cleanup preview | Esc Cancel",
                Activity::Execute => "Applying reviewed cleanup and rescanning...",
            };
            Clear.render(area, buf);
            Paragraph::new(label.colorize_shortcuts(&self.input, Context::Tree, focus))
                .style(style)
                .wrap(Wrap { trim: false })
                .render(area, buf);
        } else if let Some(editor) = &self.tree.editor {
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
            Paragraph::new(
                lines
                    .into_iter()
                    .enumerate()
                    .map(|(index, line)| {
                        if index == 2 {
                            line.colorize_shortcuts(&self.input, Context::Tree, focus)
                        } else {
                            ratatui::text::Line::raw(line)
                        }
                    })
                    .collect::<Vec<_>>(),
            )
            .style(style)
            .wrap(Wrap { trim: false })
            .render(area, buf);
        } else if let Some(review) = &mut self.tree.review {
            review.draw(area, buf, style, self.options.glyphs);
        } else if let Some(message) = self.tree.message {
            let line = Rect::new(area.x, area.y, area.width, 1);
            Paragraph::new(message).style(focus).render(line, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use crate::{
        map::TileId,
        palette::{ColorDepth, TerminalPalette, Theme as PaletteTheme},
        snapshot::LocalSnapshotProvider,
        tui::{Options, TerminalMapSource, tree::Expansion},
    };

    use super::*;

    const AREA: Rect = Rect::new(0, 0, 80, 24);

    fn event(app: &mut MapApp<'_, TerminalMapSource>, code: KeyCode) {
        app.event(
            Event::Key(KeyEvent::new(code, KeyModifiers::NONE)),
            AREA,
            2.0,
        )
        .unwrap();
    }

    fn wait_for_update(app: &mut MapApp<'_, TerminalMapSource>) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !app.poll_tree_cleanup() {
            assert!(
                std::time::Instant::now() < deadline,
                "cleanup task did not report"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn find(snapshot: &Snapshot, relative: &str) -> EntryId {
        let path = snapshot.root().path.join(relative);
        snapshot
            .entries()
            .find(|entry| entry.path == path)
            .unwrap()
            .id
    }

    fn targets(review: &CleanupReview) -> BTreeSet<PathBuf> {
        review
            .plan()
            .unwrap()
            .rows()
            .iter()
            .map(|row| {
                let CleanupTarget::Filesystem(path) = &row.target else {
                    panic!("unexpected Docker target")
                };
                path.clone()
            })
            .collect()
    }

    #[test]
    fn indexed_projection_does_not_open_an_incomplete_tree() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("file"), b"data").unwrap();
        let snapshot = NativeSnapshotProvider.open(root.path()).unwrap();
        let mut app = MapApp::new(
            &snapshot,
            Options::default(),
            TerminalMapSource::new(TerminalPalette {
                theme: PaletteTheme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        );
        app.mark_indexed_page();
        event(&mut app, KeyCode::F(2));
        assert!(!app.panels.visible(Pane::Tree));
    }

    #[test]
    fn configured_root_switch_restores_each_tree_and_keeps_marks_scoped() {
        let fixture = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["first", "second"]
            .into_iter()
            .map(|name| {
                let root = fixture.path().join(name);
                fs::create_dir(&root).unwrap();
                fs::write(root.join("same.txt"), name).unwrap();
                Arc::new(NativeSnapshotProvider.open(&root).unwrap())
            })
            .collect();
        let mut app = MapApp::from_shared_roots(
            roots.clone(),
            Options::default(),
            TerminalMapSource::new(TerminalPalette {
                theme: PaletteTheme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        )
        .unwrap();
        app.tree.native = true;
        event(&mut app, KeyCode::F(2));
        let first_file = find(&roots[0], "same.txt");
        app.apply_tree(TreeAction::Reveal(first_file), 5);
        event(&mut app, KeyCode::Char(' '));
        assert!(app.tree.marked_ids.contains(&first_file));
        event(&mut app, KeyCode::BackTab);
        event(&mut app, KeyCode::Char(']'));
        assert_eq!(app.snapshot.root().path, roots[1].root().path);
        assert!(app.tree.marked_ids.is_empty());
        event(&mut app, KeyCode::BackTab);
        assert_eq!(app.prepare_tree(5).cursor(), Some(roots[1].root().id));
        event(&mut app, KeyCode::BackTab);
        event(&mut app, KeyCode::Char('['));
        assert_eq!(app.snapshot.root().path, roots[0].root().path);
        assert_eq!(app.prepare_tree(5).cursor(), Some(first_file));
        assert!(app.tree.marked_ids.contains(&first_file));
        assert!(app.local_cleanup_snapshot().is_some());
    }

    #[test]
    fn native_host_preserves_marks_across_browse_and_refresh_and_executes_only_confirmed_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("scan");
        fs::create_dir(&root).unwrap();
        let names = ["a", "c", "e", "g", "i"];
        for folder in ["a", "b", "c", "d", "e", "f", "g", "h", "i"] {
            fs::create_dir(root.join(folder)).unwrap();
            fs::write(root.join(folder).join("pick.txt"), folder).unwrap();
        }
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();
        // Use the scanner's native spelling, including the Windows verbatim prefix.
        let root = snapshot.root().path.clone();
        let snapshot = Arc::new(snapshot);
        let mut app = MapApp::shared(
            Arc::clone(&snapshot),
            Options::default(),
            TerminalMapSource::new(TerminalPalette {
                theme: PaletteTheme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        );
        app.tree.native = true;
        event(&mut app, KeyCode::F(2));
        for name in names {
            let id = find(&snapshot, &format!("{name}/pick.txt"));
            app.apply_tree(TreeAction::Reveal(id), 5);
            event(&mut app, KeyCode::Char(' '));
        }
        let group = find(&snapshot, "a");
        app.apply_tree(TreeAction::Reveal(group), 5);
        event(&mut app, KeyCode::Char(' '));
        app.apply_tree(TreeAction::SetExpanded(Expansion::CollapseRecursively), 5);
        assert_eq!(app.tree.marked_ids.len(), 6);

        event(&mut app, KeyCode::BackTab);
        app.state.select(TileId::Entry(group));
        event(&mut app, KeyCode::Char('?'));
        event(&mut app, KeyCode::Char(' '));
        event(&mut app, KeyCode::Esc);
        assert!(app.tree.marked_ids.contains(&group));
        event(&mut app, KeyCode::Char(' '));
        assert!(!app.tree.marked_ids.contains(&group));
        event(&mut app, KeyCode::Char(' '));
        assert!(app.tree.marked_ids.contains(&group));
        event(&mut app, KeyCode::Enter);
        assert_eq!(app.state.root(), group);
        event(&mut app, KeyCode::BackTab);
        assert_eq!(app.prepare_tree(5).cursor(), Some(group));
        event(&mut app, KeyCode::BackTab);
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::CONTROL)),
            AREA,
            2.0,
        )
        .unwrap();
        assert_eq!(app.state.root(), snapshot.root().id);
        event(&mut app, KeyCode::Enter);
        assert_eq!(app.state.root(), group);
        event(&mut app, KeyCode::Esc);
        assert_eq!(app.state.root(), snapshot.root().id);
        app.state.select(TileId::Group(crate::map::GroupId {
            parent: snapshot.root().id,
            anchor: group,
        }));
        event(&mut app, KeyCode::Char(' '));
        assert_eq!(app.tree.marked_ids.len(), 6);
        event(&mut app, KeyCode::BackTab);
        assert_eq!(app.prepare_tree(5).cursor(), Some(group));

        let replaced = root.join("i/pick.txt");
        let old_object = snapshot
            .entry(find(&snapshot, "i/pick.txt"))
            .unwrap()
            .object;
        fs::rename(&replaced, temp.path().join("old-file")).unwrap();
        fs::write(&replaced, "replacement").unwrap();
        let next = NativeSnapshotProvider.open(&root).unwrap();
        let replacement_id = find(&next, "i/pick.txt");
        assert_ne!(next.entry(replacement_id).unwrap().object, old_object);
        app.replace_snapshot(Arc::new(next));
        assert_eq!(app.tree.marked_ids.len(), 5);
        assert!(!app.tree.marked_ids.contains(&replacement_id));

        event(&mut app, KeyCode::Delete);
        wait_for_update(&mut app);
        let expected: BTreeSet<_> = [
            Path::new("a"),
            Path::new("c/pick.txt"),
            Path::new("e/pick.txt"),
            Path::new("g/pick.txt"),
            Path::new("i/pick.txt"),
        ]
        .map(|name| root.join(name))
        .into();
        let review = app.tree.review.as_ref().unwrap();
        assert_eq!(review.plan().unwrap().mode(), CleanupMode::Trash);
        assert_eq!(targets(review), expected);
        let rows = review.plan().unwrap().rows();
        assert!(rows.iter().any(
            |row| row.target == CleanupTarget::Filesystem(replaced.clone())
                && row.blocked.is_some()
        ));
        assert!(rows.iter().any(
            |row| row.target == CleanupTarget::Filesystem(root.join("a"))
                && row.members == [root.join("a/pick.txt")]
        ));

        event(&mut app, KeyCode::Enter);
        assert!(app.tree.review.is_none());
        assert!(!app.tree.cleanup_pending());
        assert!(root.join("a/pick.txt").is_file());
        assert!(root.join("c/pick.txt").is_file());

        app.event(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
            AREA,
            2.0,
        )
        .unwrap();
        wait_for_update(&mut app);
        assert_eq!(
            app.tree.review.as_ref().unwrap().plan().unwrap().mode(),
            CleanupMode::Permanent
        );
        assert_eq!(targets(app.tree.review.as_ref().unwrap()), expected);
        app.event(Event::Paste("yes".into()), AREA, 2.0).unwrap();
        event(&mut app, KeyCode::Enter);
        assert!(!app.tree.cleanup_pending());
        assert!(root.join("a/pick.txt").is_file());
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
            AREA,
            2.0,
        )
        .unwrap();
        wait_for_update(&mut app);
        event(&mut app, KeyCode::Char('y'));
        event(&mut app, KeyCode::Enter);
        wait_for_update(&mut app);
        assert!(!root.join("a").exists());
        assert!(!root.join("c/pick.txt").exists());
        assert!(!root.join("e/pick.txt").exists());
        assert!(!root.join("g/pick.txt").exists());
        assert_eq!(fs::read(&replaced).unwrap(), b"replacement");
        assert!(root.join("h/pick.txt").is_file());
        assert!(
            !app.snapshot
                .entries()
                .any(|entry| entry.path == root.join("a"))
        );
        assert_eq!(app.tree.marks.filesystem().len(), 1);
        assert_eq!(app.tree.marks.filesystem()[0].path(), replaced);
    }

    #[test]
    fn unmarked_focused_file_is_the_fallback_and_defaults_to_no_in_both_modes() {
        for vim in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("résumé example.txt");
            fs::write(&path, "temporary").unwrap();
            let snapshot = Arc::new(NativeSnapshotProvider.open(root.path()).unwrap());
            let target = find(&snapshot, "résumé example.txt");
            let expected = BTreeSet::from([snapshot.entry(target).unwrap().path.clone()]);
            let mut app = MapApp::shared(
                Arc::clone(&snapshot),
                Options::default(),
                TerminalMapSource::new(TerminalPalette {
                    theme: PaletteTheme::Dark,
                    depth: ColorDepth::Monochrome,
                }),
            );
            app.tree.native = true;
            app.set_vim(vim);
            app.apply_tree(TreeAction::Reveal(target), 5);
            event(&mut app, KeyCode::F(2));
            for mode in [CleanupMode::Trash, CleanupMode::Permanent] {
                let modifiers = if mode == CleanupMode::Trash {
                    KeyModifiers::NONE
                } else {
                    KeyModifiers::CONTROL
                };
                app.event(
                    Event::Key(KeyEvent::new(KeyCode::Delete, modifiers)),
                    AREA,
                    2.0,
                )
                .unwrap();
                wait_for_update(&mut app);
                let review = app.tree.review.as_ref().unwrap();
                assert_eq!(review.plan().unwrap().mode(), mode);
                assert_eq!(targets(review), expected);
                assert!(app.tree.marked_ids.is_empty());
                event(&mut app, KeyCode::Backspace);
                assert_eq!(app.active_entry().map(|entry| entry.id), Some(target));
                event(&mut app, KeyCode::Enter);
                assert!(app.tree.review.is_none());
                assert!(path.is_file());
            }
            app.event(
                Event::Key(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL)),
                AREA,
                2.0,
            )
            .unwrap();
            wait_for_update(&mut app);
            event(&mut app, KeyCode::Char('y'));
            event(&mut app, KeyCode::Enter);
            wait_for_update(&mut app);
            assert!(!path.exists());
            assert!(app.snapshot.entry(target).is_none());
        }
    }

    #[test]
    fn delayed_cleanup_keeps_resize_and_help_alive_and_captures_map_input() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("large");
        fs::create_dir(&nested).unwrap();
        for index in 0..1024 {
            fs::write(nested.join(format!("path-{index:04}")), "").unwrap();
        }
        let snapshot = Arc::new(NativeSnapshotProvider.open(root.path()).unwrap());
        let mut app = MapApp::shared(
            Arc::clone(&snapshot),
            Options::default(),
            TerminalMapSource::new(TerminalPalette {
                theme: PaletteTheme::Dark,
                depth: ColorDepth::Monochrome,
            }),
        );
        app.tree.native = true;
        let dir = find(&snapshot, "large");
        app.tree.toggle_mark(&snapshot, dir);
        let selection = app.tree.marks.clone();
        let (release, delay) = std::sync::mpsc::channel();
        app.tree.track_cleanup(Activity::Plan, move || {
            delay.recv().unwrap();
            CleanupUpdate::Plan(selection.plan(Some(&snapshot), CleanupMode::Trash))
        });
        assert!(!app.poll_tree_cleanup());
        let viewport = app.state().viewport();
        event(&mut app, KeyCode::Char('+'));
        assert_eq!(app.state().viewport(), viewport);
        let narrow = Rect::new(0, 0, 40, 12);
        let outcome = app
            .event(Event::Resize(narrow.width, narrow.height), narrow, 2.0)
            .unwrap();
        assert_eq!(outcome, Outcome::Redraw);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 12)).unwrap();
        terminal
            .draw(|frame| app.draw(frame, 2.0).unwrap())
            .unwrap();
        let symbols = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(symbols.contains("Building cleanup preview"));
        event(&mut app, KeyCode::Char('?'));
        assert!(app.help.is_open());
        event(&mut app, KeyCode::Esc);
        assert!(!app.help.is_open());
        assert!(app.tree.cleanup_pending());
        release.send(()).unwrap();
        wait_for_update(&mut app);
        let review = app.tree.review.as_ref().unwrap();
        assert_eq!(review.plan().unwrap().rows()[0].members.len(), 1024);
        assert_eq!(app.state().viewport(), viewport);
        event(&mut app, KeyCode::Esc);
        assert!(app.tree.review.is_none());
        assert_eq!(fs::read_dir(nested).unwrap().count(), 1024);
    }
}
