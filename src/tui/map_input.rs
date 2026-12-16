use crossterm::event::{Event, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use super::{
    Direction, FrameError, FrameSource, MapApp, Outcome,
    input::{Action, Context},
    panels::{CleanupMode, Pane},
    tree::{TreeAction, TreeWidget},
    types::TypeIntent,
    widgets::{Overlay, cell_rect},
};
use crate::{map::TileId, snapshot::EntryId};

pub(super) struct Drag {
    start: Position,
    last: Position,
    pane: Rect,
    moved: bool,
    hit: Option<Hit>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Ancestor(EntryId),
    Open(TileId),
    Row(EntryId),
    TreeRow(EntryId),
    Tile(TileId),
}

impl<R: FrameSource> MapApp<'_, R> {
    /// Restrict pointer interaction in an untrusted epoch to the painted map.
    /// In particular, breadcrumbs, tree rows and the Open button must not
    /// trigger identity-dependent navigation through the ordinary click path.
    pub(super) fn read_only_mouse(&mut self, event: MouseEvent, area: Rect) -> Outcome {
        if !self.options.mouse
            || self.painted.area != Some(area)
            || self.painted.root != Some(self.state.root())
        {
            self.drag = None;
            return Outcome::Wait;
        }
        let position = Position::new(event.column, event.row);
        if event.kind == MouseEventKind::Down(MouseButton::Left)
            && !matches!(self.hit(position), Some(Hit::Tile(_)))
        {
            self.drag = None;
            return Outcome::Wait;
        }
        self.mouse(event)
    }

    pub(super) fn reconcile_pointer(&mut self, root_changed: bool) {
        if root_changed {
            self.drag = None;
        } else if let Some(drag) = &mut self.drag {
            // Keep an active pan. A click needs both hits from the same snapshot.
            drag.hit = None;
        }
    }

    pub fn set_vim(&mut self, enabled: bool) {
        self.input.set_vim(enabled);
        if let Some(types) = &mut self.types {
            types.set_vim(enabled);
        }
        if let Some(editor) = &mut self.tree.editor {
            editor.set_vim(enabled);
        }
        if let Some(review) = &mut self.tree.review {
            review.set_vim(enabled);
        }
    }

    pub fn set_config_available(&mut self, available: bool) {
        self.input.set_config_available(available);
    }

    pub fn reset_input(&mut self) {
        self.input.clear();
        self.invalidate_pointer_targets();
    }

    pub(super) fn context(&self) -> Context {
        if self.overlay.is_some() {
            Context::Details
        } else if self.list.is_some() {
            Context::Entries
        } else {
            self.tree_context().unwrap_or_else(|| {
                if self.panels.focus() == Pane::Types {
                    if self.remote_types && !self.remote_types_ready {
                        return Context::Types;
                    }
                    self.types
                        .as_ref()
                        .map_or(Context::Types, |panel| panel.context())
                } else {
                    Context::Map
                }
            })
        }
    }

    pub fn event(
        &mut self,
        event: Event,
        area: Rect,
        cell_aspect: f64,
    ) -> Result<Outcome, FrameError> {
        if matches!(event, Event::Mouse(_)) && !self.options.mouse {
            return Ok(Outcome::Wait);
        }
        if matches!(event, Event::Resize(_, _)) {
            self.reset_input();
        }
        if matches!(event, Event::FocusLost) {
            self.input.clear();
            self.drag = None;
        }
        if matches!(event, Event::Paste(_)) {
            self.input.clear();
        }
        let context = self.context();
        if let Some(outcome) = self.help.event(&mut self.input, &event, context) {
            self.drag = None;
            return Ok(outcome);
        }
        if let Some(outcome) = self.tree_modal_event(&event, area) {
            return Ok(outcome);
        }
        match event {
            Event::Key(key) => match self.input.resolve(key, context) {
                Some(action) => self.key_action(action, area, cell_aspect),
                None => Ok(Outcome::Wait),
            },
            Event::Resize(_, _) => Ok(Outcome::Redraw),
            Event::Paste(text) if self.panels.focus() == Pane::Types => {
                if self.remote_types && !self.remote_types_ready {
                    return Ok(Outcome::Wait);
                }
                if self.types.as_mut().is_some_and(|types| types.paste(&text)) {
                    Ok(Outcome::Redraw)
                } else {
                    Ok(Outcome::Wait)
                }
            }
            Event::Mouse(mouse) if self.options.mouse && self.painted.area == Some(area) => {
                // A separate provisional pane may be painted next to this map.
                // Do not begin a committed-map drag from outside its own area.
                if matches!(mouse.kind, MouseEventKind::Down(_))
                    && !area.contains(Position::new(mouse.column, mouse.row))
                {
                    return Ok(Outcome::Wait);
                }
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && self
                        .painted
                        .types
                        .contains(Position::new(mouse.column, mouse.row))
                {
                    self.panels.set_focus(Pane::Types);
                    self.reset_input();
                    return Ok(Outcome::Redraw);
                }
                Ok(self.mouse(mouse))
            }
            _ => Ok(Outcome::Wait),
        }
    }

    fn key_action(
        &mut self,
        action: Action,
        area: Rect,
        aspect: f64,
    ) -> Result<Outcome, FrameError> {
        let page = self.body_height(area).max(1);
        if let Some(Overlay::Details { scroll, limit }) = &mut self.overlay {
            match action {
                Action::Escape | Action::Details => {
                    self.overlay = None;
                    self.reset_input();
                }
                Action::Move(Direction::Up) => *scroll = scroll.saturating_sub(1),
                Action::Move(Direction::Down) => *scroll = scroll.saturating_add(1).min(*limit),
                Action::PageUp => *scroll = scroll.saturating_sub(page),
                Action::PageDown => *scroll = scroll.saturating_add(page).min(*limit),
                Action::First => *scroll = 0,
                Action::Last => *scroll = *limit,
                _ => return Ok(Outcome::Wait),
            }
            return Ok(Outcome::Redraw);
        }
        match action {
            Action::Quit => return Ok(Outcome::Quit),
            Action::Config => {
                self.reset_input();
                return Ok(Outcome::Config);
            }
            Action::OpenSearch => return Ok(Outcome::Search),
            Action::OpenCandidates => return Ok(Outcome::Candidates),
            Action::OpenVolumes => return Ok(Outcome::Volumes),
            Action::EditSelectedFile => return Ok(Outcome::EditSelectedFile),
            Action::OpenNative => return Ok(Outcome::OpenNative),
            Action::ToggleMark
                if self.input.workspace_available()
                    && matches!(
                        self.context(),
                        Context::Map | Context::Entries | Context::Tree
                    ) =>
            {
                return Ok(Outcome::Flag);
            }
            Action::ReviewCleanup | Action::PermanentlyDeleteSelection
                if self.input.workspace_available()
                    && matches!(
                        self.context(),
                        Context::Map | Context::Entries | Context::Tree | Context::Types
                    ) =>
            {
                return Ok(if action == Action::PermanentlyDeleteSelection {
                    Outcome::ReviewPermanent
                } else {
                    Outcome::Review
                });
            }
            Action::Details => self.inspect(),
            Action::PreviousRoot | Action::NextRoot => {
                self.switch_local_root(action == Action::NextRoot)
            }
            Action::ToggleAge => {
                use crate::map::AgeSource;
                self.options.age_source = match self.options.age_source {
                    AgeSource::Modification => AgeSource::Birth,
                    AgeSource::Birth => AgeSource::Modification,
                };
            }
            Action::ToggleEntries => {
                if self.list.is_some() {
                    self.close_list()
                } else {
                    self.show_entries()
                }
                self.input.clear();
            }
            _ if self.list.is_some() => return Ok(self.list_action(action, area)),
            Action::ToggleTree if self.indexed_page && self.remote_tree.is_none() => {
                return Ok(Outcome::Wait);
            }
            Action::ToggleTree => {
                self.panels.toggle(Pane::Tree);
                if self.panels.visible(Pane::Tree) {
                    self.reveal_map_selection(TreeWidget::row_capacity(self.tree_pane(area)));
                }
                self.reset_input();
            }
            Action::ToggleTypes => {
                self.panels.toggle(Pane::Types);
                if self.panels.visible(Pane::Types) {
                    self.prepare_types();
                }
                self.reset_input();
            }
            Action::FocusNext | Action::FocusPrevious
                if !matches!(self.context(), Context::Editor(_)) =>
            {
                self.panels.cycle(action == Action::FocusPrevious);
                self.reset_input();
            }
            Action::FocusPane(direction) => {
                self.panels.move_focus(direction);
                self.reset_input();
            }
            Action::PromoteRoot => {
                let Some(entry) = self.active_entry() else {
                    return Ok(Outcome::Wait);
                };
                let id = entry.id;
                if !self.state.promote(&self.snapshot, id) {
                    return Ok(Outcome::Wait);
                }
                self.reset_input();
            }
            Action::Escape if self.panels.focus() == Pane::Tree => {
                self.panels.set_focus(Pane::Map);
                self.reset_input();
            }
            _ if self.panels.focus() == Pane::Tree => return Ok(self.tree_action(action, area)),
            Action::Escape if self.context() == Context::Types => {
                self.panels.set_focus(Pane::Map);
                self.reset_input();
            }
            Action::ClearUnresolvedTypeMarks
                if self.panels.focus() == Pane::Types
                    && self.type_recovery.unresolved_count() > 0 =>
            {
                return Ok(Outcome::ClearUnresolvedTypeMarks);
            }
            _ if self.panels.focus() == Pane::Types => {
                if self.remote_types && !self.remote_types_ready {
                    return Ok(Outcome::Wait);
                }
                let pane = self.type_pane(area);
                let vim = self.input.vim();
                let intent = self.types.as_mut().map_or(TypeIntent::Unhandled, |types| {
                    types.action(action, vim, pane)
                });
                return Ok(match intent {
                    TypeIntent::Unhandled => Outcome::Wait,
                    TypeIntent::RevealEntry(id) => {
                        self.select(TileId::Entry(id));
                        if !self.panels.visible(Pane::Tree) {
                            self.panels.toggle(Pane::Tree);
                        }
                        self.panels.set_focus(Pane::Tree);
                        self.reveal_map_selection(TreeWidget::row_capacity(self.tree_pane(area)));
                        self.reset_input();
                        Outcome::Redraw
                    }
                    TypeIntent::ReviewCleanup => Outcome::Review,
                    TypeIntent::ClearUnresolvedTypeMarks => Outcome::ClearUnresolvedTypeMarks,
                    TypeIntent::RankedWindow(navigation) => {
                        self.ranked_navigation = Some(navigation);
                        Outcome::Redraw
                    }
                    _ => Outcome::Redraw,
                });
            }
            Action::ToggleMark => return Ok(self.mark_map_selection()),
            Action::ReviewCleanup => return Ok(self.review_marks(CleanupMode::Trash)),
            Action::PermanentlyDeleteSelection => {
                return Ok(self.review_marks(CleanupMode::Permanent));
            }
            Action::Parent | Action::Escape | Action::HistoryBack => {
                if !self.state.history_back() && !self.state.back(&self.snapshot) {
                    return Ok(if action == Action::Escape {
                        Outcome::Quit
                    } else {
                        Outcome::Wait
                    });
                }
                self.reset_input();
            }
            Action::HistoryForward => {
                if !self.state.history_forward() {
                    return Ok(Outcome::Wait);
                }
                self.reset_input();
            }
            Action::Activate => {
                return Ok(self
                    .state
                    .selection()
                    .map_or(Outcome::Wait, |id| self.open(id)));
            }
            Action::ZoomIn | Action::ZoomOut => {
                let selection = self.state.selection();
                let pane = cell_rect(self.map_pane(area));
                let anchor = self
                    .map(area, aspect)?
                    .and_then(|visible| visible.anchor(selection?, pane))
                    .unwrap_or((0.5, 0.5));
                self.zoom(action == Action::ZoomIn, anchor);
            }
            Action::Pan(direction) => {
                let (dx, dy) = match direction {
                    Direction::Left => (-0.15, 0.0),
                    Direction::Right => (0.15, 0.0),
                    Direction::Up => (0.0, -0.15),
                    Direction::Down => (0.0, 0.15),
                };
                self.pan(dx, dy);
            }
            Action::Move(direction) => {
                let selection = self.state.selection();
                if let Some(next) = self
                    .map(area, aspect)?
                    .and_then(|visible| visible.next(selection, direction))
                {
                    self.select(next);
                } else if self.map_pane(area).is_empty() {
                    self.show_entries();
                } else {
                    return Ok(Outcome::Wait);
                }
            }
            _ => return Ok(Outcome::Wait),
        }
        Ok(Outcome::Redraw)
    }

    fn list_action(&mut self, action: Action, area: Rect) -> Outcome {
        let page = usize::from(self.body_height(area).saturating_sub(1)).max(1);
        let metric = self.area_metric();
        let list = self.list.as_mut().unwrap();
        let last = list.entries.len().saturating_sub(1);
        match action {
            Action::Parent | Action::Escape => self.close_list(),
            Action::Move(Direction::Up) => list.focus = list.focus.saturating_sub(1),
            Action::Move(Direction::Down) => list.focus = (list.focus + 1).min(last),
            Action::PageUp => list.focus = list.focus.saturating_sub(page),
            Action::PageDown => list.focus = (list.focus + page).min(last),
            Action::First => list.focus = 0,
            Action::Last => list.focus = last,
            Action::SortPane => {
                let selected = list.entries.get(list.focus).copied();
                list.sort = list.sort.next();
                super::widgets::sort_entry_ids(
                    &self.snapshot,
                    &mut list.entries,
                    list.sort,
                    metric,
                );
                list.focus = list
                    .entries
                    .iter()
                    .position(|id| Some(*id) == selected)
                    .unwrap_or(0);
            }
            Action::Activate => {
                if let Some(id) = list.entries.get(list.focus).copied() {
                    return self.activate_list_entry(id);
                }
                return Outcome::Wait;
            }
            _ => return Outcome::Wait,
        }
        Outcome::Redraw
    }

    fn zoom(&mut self, inwards: bool, anchor: (f64, f64)) {
        self.state.viewport_mut().zoom(inwards, anchor);
    }

    fn pan(&mut self, dx: f64, dy: f64) {
        self.state.viewport_mut().pan_screen(dx, dy);
    }
    fn close_list(&mut self) {
        self.list = None;
        self.reset_input();
    }

    fn inspect(&mut self) {
        self.overlay = Some(Overlay::Details {
            scroll: 0,
            limit: 0,
        });
        self.reset_input();
    }

    fn activate_list_entry(&mut self, id: EntryId) -> Outcome {
        let target = TileId::Entry(id);
        if self.can_open(target) {
            return self.open(target);
        }
        self.select(target);
        self.inspect();
        Outcome::Redraw
    }

    fn open(&mut self, target: TileId) -> Outcome {
        match target {
            TileId::Entry(id) if self.state.open_directory(&self.snapshot, id) => self.list = None,
            TileId::Group(_) => {
                let Some(entries) = self.group_members(target) else {
                    return Outcome::Wait;
                };
                self.open_group_page(target, entries);
            }
            _ => return Outcome::Wait,
        }
        self.reset_input();
        Outcome::Redraw
    }

    pub(super) fn invalidate_pointer_targets(&mut self) {
        self.drag = None;
        self.painted = Default::default();
    }

    fn mouse(&mut self, event: MouseEvent) -> Outcome {
        let position = Position::new(event.column, event.row);
        let pane = self.painted.pane;
        if self.painted.root != Some(self.state.root()) {
            return Outcome::Wait;
        }
        let over_map =
            self.list.is_none() && self.painted.cells.is_some() && pane.contains(position);
        match event.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = Some(Drag {
                    start: position,
                    last: position,
                    pane: if over_map { pane } else { Rect::default() },
                    moved: false,
                    hit: self.hit(position),
                });
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(drag) = &mut self.drag
                    && (drag.moved || drag_distance(drag.start, position) >= 2)
                {
                    drag.moved = true;
                    if !drag.pane.is_empty() {
                        let delta = (
                            (f64::from(drag.last.x) - f64::from(position.x))
                                / f64::from(drag.pane.width),
                            (f64::from(drag.last.y) - f64::from(position.y))
                                / f64::from(drag.pane.height),
                        );
                        drag.last = position;
                        self.pan(delta.0, delta.1);
                        return Outcome::Redraw;
                    }
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(drag) = self.drag.take()
                    && !drag.moved
                    && drag_distance(drag.start, position) < 2
                    && let Some(hit) = drag.hit
                    && self.hit(position) == Some(hit)
                {
                    return self.click(hit);
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if over_map => {
                let anchor = (
                    (f64::from(position.x - pane.x) + 0.5) / f64::from(pane.width),
                    (f64::from(position.y - pane.y) + 0.5) / f64::from(pane.height),
                );
                self.zoom(event.kind == MouseEventKind::ScrollUp, anchor);
                return Outcome::Redraw;
            }
            _ => {}
        }
        Outcome::Wait
    }

    fn hit(&self, position: Position) -> Option<Hit> {
        if let Some((_, id)) = self
            .painted
            .ancestors
            .iter()
            .find(|(rect, _)| rect.contains(position))
        {
            Some(Hit::Ancestor(*id))
        } else if let Some((_, id)) = self
            .painted
            .open
            .filter(|(rect, _)| rect.contains(position))
        {
            Some(Hit::Open(id))
        } else if let Some((_, id)) = self
            .painted
            .tree_rows
            .iter()
            .find(|(rect, _)| rect.contains(position))
        {
            Some(Hit::TreeRow(*id))
        } else if let Some((_, id)) = self
            .painted
            .rows
            .iter()
            .find(|(rect, _)| rect.contains(position))
        {
            Some(Hit::Row(*id))
        } else if self.painted.pane.contains(position)
            && let Some(id) = self
                .painted
                .cells
                .as_ref()
                .and_then(|cells| cells.hit_test(position.x, position.y))
        {
            Some(Hit::Tile(id))
        } else {
            None
        }
    }

    fn click(&mut self, hit: Hit) -> Outcome {
        match hit {
            Hit::Ancestor(id) => {
                if !self.state.go_to_ancestor(&self.snapshot, id) {
                    return Outcome::Wait;
                }
                self.panels.set_focus(Pane::Map);
                self.overlay = None;
                self.close_list();
            }
            Hit::Open(id) => {
                self.panels.set_focus(Pane::Map);
                return self.open(id);
            }
            Hit::Row(id) => {
                let Some(list) = &mut self.list else {
                    return Outcome::Wait;
                };
                let Some(focus) = list.entries.iter().position(|entry| *entry == id) else {
                    return Outcome::Wait;
                };
                list.focus = focus;
                if !self.can_open(TileId::Entry(id)) {
                    return self.activate_list_entry(id);
                }
                self.select(TileId::Entry(id));
            }
            Hit::TreeRow(id) => {
                let page = self.painted.tree_rows.len();
                self.panels.set_focus(Pane::Tree);
                self.reset_input();
                return self.apply_tree(TreeAction::Reveal(id), page);
            }
            Hit::Tile(id) => {
                self.panels.set_focus(Pane::Map);
                self.pick(id);
                self.input.clear();
            }
        }
        Outcome::Redraw
    }
}

fn drag_distance(a: Position, b: Position) -> u16 {
    a.x.abs_diff(b.x).max(a.y.abs_diff(b.y))
}
