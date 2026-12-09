//! Shared layout, focus, and intents for the map and its upper panels.

use std::convert::Infallible;

use ratatui::layout::Rect;

use super::Direction;
use crate::snapshot::EntryId;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pane {
    #[default]
    Map,
    Tree,
    Types,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkTarget<K = Infallible> {
    Entry(EntryId),
    FileType(K),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CleanupMode {
    #[default]
    Trash,
    Permanent,
}

/// Apply against the source, browse root and revision that produced the intent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneIntent<K = Infallible> {
    RevealEntry(EntryId),
    HighlightType(K),
    ToggleMark(MarkTarget<K>),
    ReviewCleanup(CleanupMode),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelLayout {
    pub tree: Rect,
    pub types: Rect,
    /// Full-width lower area. The host divides it into map, legend and details.
    pub map: Rect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Panels {
    tree: bool,
    types: bool,
    focus: Pane,
    last_upper: Option<Pane>,
}

impl Panels {
    pub fn focus(self) -> Pane {
        self.focus
    }

    pub fn visible(self, pane: Pane) -> bool {
        match pane {
            Pane::Map => true,
            Pane::Tree => self.tree,
            Pane::Types => self.types,
        }
    }

    pub fn toggle(&mut self, pane: Pane) {
        match pane {
            Pane::Map => return,
            Pane::Tree => self.tree = !self.tree,
            Pane::Types => self.types = !self.types,
        }
        if self.visible(pane) {
            self.set_focus(pane);
        } else if self.focus == pane {
            self.set_focus(Pane::Map);
        }
    }

    pub fn set_focus(&mut self, pane: Pane) {
        if self.visible(pane) {
            self.focus = pane;
            if pane != Pane::Map {
                self.last_upper = Some(pane);
            }
        }
    }

    pub fn cycle(&mut self, backwards: bool) {
        let panes = [Pane::Map, Pane::Tree, Pane::Types];
        let current = panes.iter().position(|pane| *pane == self.focus).unwrap();
        let step = if backwards { panes.len() - 1 } else { 1 };
        self.set_focus(
            (1..=panes.len())
                .map(|offset| panes[(current + offset * step) % panes.len()])
                .find(|pane| self.visible(*pane))
                .unwrap(),
        );
    }

    pub fn move_focus(&mut self, direction: Direction) {
        let next = match (self.focus, direction) {
            (Pane::Map, Direction::Up) => self.upper().unwrap_or(Pane::Map),
            (Pane::Types, Direction::Left) => Pane::Tree,
            (Pane::Tree, Direction::Right) => Pane::Types,
            (Pane::Tree | Pane::Types, Direction::Down) => Pane::Map,
            _ => return,
        };
        self.set_focus(next);
    }

    fn upper(self) -> Option<Pane> {
        self.last_upper
            .filter(|pane| self.visible(*pane))
            .or_else(|| {
                [Pane::Tree, Pane::Types]
                    .into_iter()
                    .find(|pane| self.visible(*pane))
            })
    }

    pub fn layout(self, body: Rect) -> PanelLayout {
        let mut layout = PanelLayout {
            map: body,
            ..PanelLayout::default()
        };
        let Some(upper) = self.upper().filter(|_| body.height >= 4 && body.width > 0) else {
            return layout;
        };
        let height = (body.height / 2).max(2);
        let top = Rect::new(body.x, body.y, body.width, height);
        layout.map.y += height;
        layout.map.height -= height;
        if self.tree && self.types && body.width >= 96 {
            let left = ((u32::from(body.width) * 2) / 3) as u16;
            layout.tree = Rect::new(top.x, top.y, left, height);
            layout.types = Rect::new(top.x + left + 1, top.y, top.width - left - 1, height);
        } else if upper == Pane::Tree {
            layout.tree = top;
        } else {
            layout.types = top;
        }
        layout
    }
}
