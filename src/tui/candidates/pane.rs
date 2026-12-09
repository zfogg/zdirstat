use ratatui::{Frame, layout::Rect, style::Modifier, text::Line};

use crate::{
    map::{Glyphs, StyleRole, escape_label},
    palette::TerminalPalette,
    util::format::{ByteUnits, format_pretty_bytes},
};

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateNavigation {
    Up,
    Down,
    Previous,
    Next,
    First,
    Last,
    OpenGroup,
    Back,
}

#[derive(Default)]
pub enum CandidatePaneState {
    #[default]
    Idle,
    Loading,
    Ready(Box<CandidateWindow>),
    Unavailable(CandidateError),
}

#[derive(Default)]
pub struct CandidatePane {
    pending: Option<u64>,
    scope: Option<CandidateScope>,
    state: CandidatePaneState,
    cursor: usize,
    first: usize,
    groups: Vec<CandidateGroup>,
    entering: Option<CandidateGroup>,
    remembered: Option<Entry>,
    window_limit: u32,
}

impl CandidatePane {
    pub fn begin(&mut self, generation: u64, scope: &CandidateScope) {
        if self
            .scope
            .as_ref()
            .is_none_or(|shown| !scope.matches(shown) && !scope.same_browse(shown))
        {
            self.groups.clear();
            self.entering = None;
            self.remembered = None;
            self.window_limit = 0;
        } else if matches!(self.state, CandidatePaneState::Ready(_)) {
            self.remembered = self.selected().map(|row| row.indexed.entry.clone());
        }
        self.pending = Some(generation);
        self.scope = Some(scope.clone());
        self.state = CandidatePaneState::Loading;
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Apply only a window for the request currently displayed by the host.
    /// Search, estimates and close notifications stay with the host.
    pub fn apply(&mut self, event: CandidateEvent) -> bool {
        if self.pending != Some(event.generation)
            || !event
                .scope
                .as_ref()
                .zip(self.scope.as_ref())
                .is_some_and(|(event, current)| event.matches(current))
        {
            return false;
        }
        let CandidateOutcome::Window(outcome) = event.outcome else {
            return false;
        };
        self.pending = None;
        let entering = self.entering.take();
        match outcome {
            Ok(mut window) => {
                self.window_limit = window.rank.limit;
                if let Some(groups) = window.restored_groups.take() {
                    self.groups = groups;
                } else if let Some(group) = window.group_entry.take() {
                    match self
                        .groups
                        .iter()
                        .position(|frame| same_entry(&frame.entry, &group))
                    {
                        Some(index) => self.groups.truncate(index + 1),
                        None => {
                            let origin = entering
                                .filter(|frame| same_entry(&frame.entry, &group))
                                .and_then(|frame| frame.origin);
                            self.groups.push(CandidateGroup {
                                entry: group,
                                origin,
                            });
                        }
                    }
                } else {
                    self.groups.clear();
                }
                self.cursor = if let Some(cursor) = window.selected_index {
                    cursor
                } else if window.rank.last || window.rank.before.is_some() {
                    window.page.candidates.len().saturating_sub(1)
                } else {
                    0
                };
                self.first = 0;
                self.state = CandidatePaneState::Ready(window);
                self.remembered = self.selected().map(|row| row.indexed.entry.clone());
            }
            Err(error) => self.state = CandidatePaneState::Unavailable(error),
        }
        true
    }

    pub fn state(&self) -> &CandidatePaneState {
        &self.state
    }

    pub fn in_group(&self) -> bool {
        !self.groups.is_empty()
    }

    /// Capture the current position before starting a same-scope refresh.
    /// Loading a newer watermark again can reuse the last accepted position.
    pub fn refresh_request(
        &self,
        scope: CandidateScope,
        rules: CandidateRules,
    ) -> Option<CandidateRefreshRequest> {
        let previous = self.scope.as_ref()?;
        if self.window_limit == 0
            || scope.watermark <= previous.watermark
            || !previous.same_browse(&scope)
        {
            return None;
        }
        let selected = self
            .selected()
            .map(|row| &row.indexed.entry)
            .or(self.remembered.as_ref());
        let selected = selected.filter(|entry| entry.object.is_some()).cloned();
        let rank = CandidateRankSpec {
            limit: self.window_limit,
            ..Self::first_window()
        };
        Some(CandidateRefreshRequest {
            window: CandidateWindowRequest { scope, rules, rank },
            focus: CandidateFocus {
                selected,
                groups: self.groups.clone(),
                original: None,
            },
        })
    }

    /// Select the group being left in its parent. At the same watermark the
    /// original rank request can reproduce the exact window it was opened from.
    pub fn group_back_request(
        &self,
        scope: CandidateScope,
        rules: CandidateRules,
    ) -> Option<CandidateRefreshRequest> {
        let shown = self.scope.as_ref()?;
        if scope.watermark < shown.watermark
            || (!shown.matches(&scope) && !shown.same_browse(&scope))
        {
            return None;
        }
        let (current, parents) = self.groups.split_last()?;
        let rank = CandidateRankSpec {
            limit: current
                .origin
                .as_ref()
                .map_or(self.window_limit, |origin| origin.rank.limit),
            ..Self::first_window()
        };
        Some(CandidateRefreshRequest {
            window: CandidateWindowRequest { scope, rules, rank },
            focus: CandidateFocus {
                selected: Some(current.entry.clone()).filter(|entry| entry.object.is_some()),
                groups: parents.to_vec(),
                original: current.origin.clone(),
            },
        })
    }

    pub fn selected(&self) -> Option<&CandidateEvidence> {
        let CandidatePaneState::Ready(window) = &self.state else {
            return None;
        };
        window.page.candidates.get(self.cursor)
    }

    /// Return the immutable evidence for a semantic toggle. The host updates
    /// its shared CleanupSelection and determines whether that removed a mark.
    pub fn toggle_mark(&self) -> Result<Option<CandidateMarkIntent>, CandidateError> {
        let Some((row, scope)) = self.selected().zip(self.scope.as_ref()) else {
            return Ok(None);
        };
        if !scope.markable(row) {
            return Err(CandidateError::InvalidMark);
        }
        FilesystemMark::from_indexed(
            &scope.source,
            &row.indexed.entry,
            row.reasons
                .iter()
                .map(|reason| reason.as_str().to_owned())
                .collect(),
        )
        .map(|mark| {
            Some(CandidateMarkIntent {
                scope: scope.clone(),
                entry: row.indexed.entry.id,
                mark,
            })
        })
        .ok_or(CandidateError::InvalidMark)
    }

    pub fn first_window() -> CandidateRankSpec {
        CandidateRankSpec {
            group: None,
            scope: None,
            after: None,
            before: None,
            last: false,
            limit: 256,
        }
    }

    /// Local row motion returns no request. Page and group motion returns
    /// an exclusive cursor spec for the host to submit.
    pub fn navigate(&mut self, action: CandidateNavigation) -> Option<CandidateRankSpec> {
        use CandidateNavigation::*;
        if action == Back {
            return self.in_group().then(|| CandidateRankSpec {
                group: self.groups.iter().rev().nth(1).map(|frame| frame.entry.id),
                limit: self.window_limit,
                ..Self::first_window()
            });
        }
        let CandidatePaneState::Ready(window) = &self.state else {
            return None;
        };
        let page = &window.page;
        let last_row = page.candidates.len().saturating_sub(1);
        let mut rank = CandidateRankSpec {
            group: window.rank.group,
            scope: None,
            after: None,
            before: None,
            last: false,
            limit: window.rank.limit,
        };
        match action {
            Up if self.cursor > 0 => {
                self.cursor -= 1;
                return None;
            }
            Down if self.cursor < last_row => {
                self.cursor += 1;
                return None;
            }
            Up | Previous => {
                if page.previous.is_none() {
                    self.cursor = 0;
                    return None;
                }
                rank.before = page.previous;
            }
            Down | Next => {
                if page.next.is_none() {
                    self.cursor = last_row;
                    return None;
                }
                rank.after = page.next;
            }
            First if page.previous.is_none() => {
                self.cursor = 0;
                return None;
            }
            Last if page.next.is_none() => {
                self.cursor = last_row;
                return None;
            }
            First => {}
            Last => rank.last = true,
            OpenGroup => {
                let row = self.selected().filter(|item| item.grouping.is_some())?;
                rank.group = Some(row.indexed.entry.id);
                self.entering = Some(CandidateGroup {
                    entry: row.indexed.entry.clone(),
                    origin: Some(CandidateOrigin {
                        watermark: window.summary.watermark,
                        rank: window.rank.clone(),
                    }),
                });
            }
            Back => unreachable!("handled before accessing the current window"),
        }
        Some(rank)
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        palette: TerminalPalette,
        glyphs: Glyphs,
        focused: bool,
        is_marked: impl Fn(&CandidateScope, &Entry) -> bool,
    ) {
        if area.is_empty() {
            return;
        }
        let heading = if focused {
            "> Candidates"
        } else {
            "  Candidates"
        };
        let panel = palette.ratatui(StyleRole::Panel);
        let focus = palette.ratatui(StyleRole::Focus);
        let body = frame.buffer_mut();
        body.set_style(area, panel);
        let (window, message) = match &self.state {
            CandidatePaneState::Idle => {
                (None, "Candidates are unavailable for this view.".to_owned())
            }
            CandidatePaneState::Loading => (None, "Building candidate window…".to_owned()),
            CandidatePaneState::Unavailable(error) => (None, format!("{error} Enter Retry")),
            CandidatePaneState::Ready(window) => (Some(window), String::new()),
        };
        let title = window.map_or_else(
            || heading.to_owned(),
            |window| {
                let group = if window.rank.group.is_some() {
                    " | Group members"
                } else {
                    ""
                };
                let coverage = match window.summary.coverage {
                    Coverage::Complete if !window.summary.has_scan_issues => "",
                    Coverage::Complete => " | Scan issues",
                    Coverage::Partial => " | Partial coverage",
                    Coverage::Unobserved => " | Unobserved",
                };
                format!("{heading} | {}{group}{coverage}", window.page.total)
            },
        );
        body.set_line(
            area.x,
            area.y,
            &Line::styled(title, if focused { focus } else { panel }),
            area.width,
        );
        if area.height < 2 {
            return;
        }
        let Some(window) = window else {
            body.set_line(
                area.x,
                area.y + 1,
                &Line::styled(message, panel),
                area.width,
            );
            return;
        };
        if window.page.candidates.is_empty() {
            body.set_line(
                area.x,
                area.y + 1,
                &Line::styled("No candidates in this scope.", panel),
                area.width,
            );
            return;
        }
        let Some(scope) = &self.scope else { return };
        let rows = usize::from(area.height.saturating_sub(2).max(1));
        self.first = self
            .first
            .clamp(self.cursor.saturating_sub(rows - 1), self.cursor);
        for (index, row) in window
            .page
            .candidates
            .iter()
            .enumerate()
            .skip(self.first)
            .take(rows)
        {
            let entry = &row.indexed.entry;
            let selected = self.cursor == index;
            let cursor = if selected { '>' } else { ' ' };
            let mark = if is_marked(scope, entry) { '*' } else { ' ' };
            let group = if row.grouping.is_some() { "+ " } else { "" };
            let path = entry
                .path
                .strip_prefix(&scope.browse.path)
                .ok()
                .filter(|path| !path.as_os_str().is_empty())
                .unwrap_or(&entry.path);
            let label = escape_label(path.as_os_str(), glyphs);
            let style = if selected && focused {
                focus.add_modifier(Modifier::REVERSED)
            } else {
                panel
            };
            let y = area.y + 1 + (index - self.first) as u16;
            body.set_line(
                area.x,
                y,
                &Line::styled(format!("{cursor}{mark} {group}{label}"), style),
                area.width,
            );
        }
        if area.height >= 3
            && let Some(row) = self.selected()
        {
            let allocated = match row.indexed.entry.subtree_bytes.allocated {
                Bytes::Known(bytes) => format_pretty_bytes(bytes.into(), ByteUnits::Iec),
                Bytes::Partial(bytes) => format!(
                    "{} (partial)",
                    format_pretty_bytes(bytes.into(), ByteUnits::Iec)
                ),
                Bytes::Unknown => "unavailable".to_owned(),
            };
            let reasons = row
                .reasons
                .iter()
                .map(|reason| reason.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let details = format!("Allocated (attributed) {allocated} | {reasons}");
            body.set_line(
                area.x,
                area.bottom() - 1,
                &Line::styled(details, panel),
                area.width,
            );
        }
    }
}
