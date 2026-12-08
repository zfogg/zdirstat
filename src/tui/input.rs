use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use super::{
    Direction, FrameError, FrameSource, MapApp,
    widgets::{EntryList, Overlay, cell_rect},
};
use crate::{map::TileId, snapshot::EntryId};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Wait,
    Redraw,
    Quit,
}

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
    Tile(TileId),
}

impl<R: FrameSource> MapApp<'_, R> {
    pub fn event(
        &mut self,
        event: Event,
        area: Rect,
        cell_aspect: f64,
    ) -> Result<Outcome, FrameError> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                self.key(key, area, cell_aspect)
            }
            Event::Resize(_, _) => {
                self.invalidate_pointer_targets();
                Ok(Outcome::Redraw)
            }
            Event::FocusLost => {
                self.drag = None;
                Ok(Outcome::Wait)
            }
            Event::Mouse(mouse) if self.options.mouse && self.painted.area == Some(area) => {
                Ok(self.mouse(mouse))
            }
            _ => Ok(Outcome::Wait),
        }
    }

    fn key(&mut self, key: KeyEvent, area: Rect, aspect: f64) -> Result<Outcome, FrameError> {
        if key.code == KeyCode::Char('q')
            || (matches!(key.code, KeyCode::Char('c' | 'C'))
                && key.modifiers.contains(KeyModifiers::CONTROL))
        {
            return Ok(Outcome::Quit);
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Ok(Outcome::Wait);
        }
        if let Some(overlay) = &mut self.overlay {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Backspace | KeyCode::Char('?' | 'd')
            ) {
                self.overlay = None;
                self.invalidate_pointer_targets();
                return Ok(Outcome::Redraw);
            }
            if let Overlay::Details { scroll } = overlay {
                match key.code {
                    KeyCode::Up => *scroll = scroll.saturating_sub(1),
                    KeyCode::Down => *scroll = scroll.saturating_add(1),
                    _ => return Ok(Outcome::Wait),
                }
                return Ok(Outcome::Redraw);
            }
            return Ok(Outcome::Wait);
        }
        match key.code {
            KeyCode::Char('?') => {
                self.overlay = Some(Overlay::Help);
                self.invalidate_pointer_targets();
            }
            KeyCode::Char('d') => self.inspect(),
            KeyCode::Tab => {
                if self.list.is_some() {
                    self.close_list()
                } else {
                    self.show_entries()
                }
            }
            _ if self.list.is_some() => return Ok(self.list_key(key.code)),
            KeyCode::Esc => return Ok(Outcome::Quit),
            KeyCode::Backspace => {
                if !self.state.back(self.snapshot) {
                    return Ok(Outcome::Wait);
                }
                self.invalidate_pointer_targets();
            }
            KeyCode::Enter => {
                return Ok(self
                    .state
                    .selection()
                    .map_or(Outcome::Wait, |id| self.open(id)));
            }
            KeyCode::Char('+' | '=' | '-') => {
                let selection = self.state.selection();
                let pane = cell_rect(super::widgets::map_pane(area));
                let anchor = self
                    .map(area, aspect)?
                    .and_then(|visible| visible.anchor(selection?, pane))
                    .unwrap_or((0.5, 0.5));
                self.state
                    .viewport_mut()
                    .zoom(key.code != KeyCode::Char('-'), anchor);
            }
            code => {
                let (direction, dx, dy) = match code {
                    KeyCode::Left => (Direction::Left, -0.15, 0.0),
                    KeyCode::Right => (Direction::Right, 0.15, 0.0),
                    KeyCode::Up => (Direction::Up, 0.0, -0.15),
                    KeyCode::Down => (Direction::Down, 0.0, 0.15),
                    _ => return Ok(Outcome::Wait),
                };
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.state.viewport_mut().pan_screen(dx, dy);
                } else {
                    let selection = self.state.selection();
                    if let Some(next) = self
                        .map(area, aspect)?
                        .and_then(|visible| visible.next(selection, direction))
                    {
                        self.select(next);
                    } else if super::widgets::map_pane(area).is_empty() {
                        self.show_entries();
                    } else {
                        return Ok(Outcome::Wait);
                    }
                }
            }
        }
        Ok(Outcome::Redraw)
    }

    fn list_key(&mut self, code: KeyCode) -> Outcome {
        let list = self.list.as_mut().unwrap();
        match code {
            KeyCode::Backspace | KeyCode::Esc => self.close_list(),
            KeyCode::Up => list.focus = list.focus.saturating_sub(1),
            KeyCode::Down => {
                list.focus = (list.focus + 1).min(list.entries.len().saturating_sub(1))
            }
            KeyCode::Home => list.focus = 0,
            KeyCode::End => list.focus = list.entries.len().saturating_sub(1),
            KeyCode::Enter => {
                if let Some(id) = list.entries.get(list.focus).copied() {
                    return self.activate_list_entry(id);
                }
                return Outcome::Wait;
            }
            _ => return Outcome::Wait,
        }
        Outcome::Redraw
    }

    fn close_list(&mut self) {
        self.list = None;
        self.invalidate_pointer_targets();
    }

    fn inspect(&mut self) {
        self.overlay = Some(Overlay::Details { scroll: 0 });
        self.invalidate_pointer_targets();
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
            TileId::Entry(id) if self.state.open_directory(self.snapshot, id) => self.list = None,
            TileId::Group(_) => {
                let Some(entries) = self.group_members(target) else {
                    return Outcome::Wait;
                };
                self.list = Some(EntryList {
                    title: "Other items",
                    entries,
                    focus: 0,
                });
            }
            _ => return Outcome::Wait,
        }
        self.invalidate_pointer_targets();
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
                        self.state.viewport_mut().pan_screen(
                            (f64::from(drag.last.x) - f64::from(position.x))
                                / f64::from(drag.pane.width),
                            (f64::from(drag.last.y) - f64::from(position.y))
                                / f64::from(drag.pane.height),
                        );
                        drag.last = position;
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
                self.state
                    .viewport_mut()
                    .zoom(event.kind == MouseEventKind::ScrollUp, anchor);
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
                if !self.state.go_to_ancestor(self.snapshot, id) {
                    return Outcome::Wait;
                }
                self.overlay = None;
                self.close_list();
            }
            Hit::Open(id) => return self.open(id),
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
            Hit::Tile(id) => self.pick(id),
        }
        Outcome::Redraw
    }
}

fn drag_distance(a: Position, b: Position) -> u16 {
    a.x.abs_diff(b.x).max(a.y.abs_diff(b.y))
}
