//! File types pane. The host owns focus, panel layout and cleanup execution.

use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsStr,
    path::PathBuf,
};

use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::Line,
};

use crate::{
    file_type::{
        FileTypeIndex, RankedTypeMarks, RemoteTypeError, RemoteTypeReview, TypeKey, TypeScope,
        TypeSort,
    },
    map::Glyphs,
    snapshot::{ByteMetric, Bytes, Coverage, Entry, EntryId, ObjectId},
    telemetry::{self, Outcome},
};

use super::{
    Direction,
    input::{Action, Context, LineEditor},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankedTypePage {
    First,
    Previous,
    Next,
    Last,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedTypeNavigation {
    pub page: RankedTypePage,
    pub preferred: Option<TypeKey>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TypeIntent {
    Unhandled,
    Redraw,
    HighlightType(Option<TypeKey>),
    RevealEntry(EntryId),
    /// The cohort's state changed. Read the current marks through `marked_keys`.
    ToggleMark(TypeKey),
    ReviewCleanup,
    ClearUnresolvedTypeMarks,
    RankedWindow(RankedTypeNavigation),
}

/// Frozen input for the shared review. Keep the resulting cleanup plan after
/// refresh and let its executor revalidate each original path at confirmation.
#[derive(Debug, PartialEq, Eq)]
pub struct TypeSelection {
    pub scope: TypeScope,
    pub entries: Vec<EntryId>,
}

#[derive(Clone, Copy)]
pub struct TypePaint {
    pub focused: bool,
    pub glyphs: Glyphs,
    pub nerd_font: bool,
    pub panel: Style,
    pub focus: Style,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct MarkScope {
    source: PathBuf,
    source_object: Option<ObjectId>,
    browse_path: PathBuf,
    browse_object: Option<ObjectId>,
}

/// A single quarantined cohort, including the original scope incarnation.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct UnresolvedTypeMark {
    scope: std::sync::Arc<MarkScope>,
    pub(super) key: TypeKey,
}

impl UnresolvedTypeMark {
    pub(super) fn source(&self) -> &std::path::Path {
        &self.scope.source
    }
    pub(super) fn browse(&self) -> &std::path::Path {
        &self.scope.browse_path
    }
    pub(super) fn identities(&self) -> (Option<ObjectId>, Option<ObjectId>) {
        (self.scope.source_object, self.scope.browse_object)
    }
}

/// Sparse marks captured before an irrecoverable history gap. They need
/// ordered continuity evidence; installing a new window cannot activate them.
#[derive(Default)]
pub(super) struct TypeRecovery {
    unresolved: HashMap<MarkScope, BTreeSet<TypeKey>>,
    unresolved_count: usize,
    drafts: HashMap<MarkScope, TypeDraft>,
}

struct TypeDraft {
    sort: TypeSort,
    search: String,
    editor: Option<LineEditor>,
}

impl TypeRecovery {
    fn extend_unresolved(&mut self, scope: MarkScope, keys: BTreeSet<TypeKey>) {
        if !keys.is_empty() {
            let current = self.unresolved.entry(scope).or_default();
            let before = current.len();
            current.extend(keys);
            self.unresolved_count += current.len() - before;
        }
    }

    #[cfg(test)]
    fn insert_unresolved(&mut self, scope: MarkScope, key: TypeKey) {
        if self.unresolved.entry(scope).or_default().insert(key) {
            self.unresolved_count += 1;
        }
    }

    #[cfg(test)]
    pub(super) fn insert_unresolved_for_test(
        &mut self,
        source: PathBuf,
        browse_path: PathBuf,
        key: TypeKey,
    ) {
        let scope = MarkScope {
            source,
            source_object: None,
            browse_path,
            browse_object: None,
        };
        self.insert_unresolved(scope, key);
    }
    pub(super) fn unresolved_rows(&self) -> Vec<UnresolvedTypeMark> {
        let mut scopes: Vec<_> = self.unresolved.iter().collect();
        scopes.sort_by(|(a, _), (b, _)| {
            let object = |value: Option<ObjectId>| value.map(|id| (id.volume, id.file));
            (
                &a.source,
                &a.browse_path,
                object(a.source_object),
                object(a.browse_object),
            )
                .cmp(&(
                    &b.source,
                    &b.browse_path,
                    object(b.source_object),
                    object(b.browse_object),
                ))
        });
        let mut rows = Vec::new();
        for (scope, keys) in scopes {
            let scope = std::sync::Arc::new(scope.clone());
            rows.extend(keys.iter().cloned().map(|key| UnresolvedTypeMark {
                scope: scope.clone(),
                key,
            }));
        }
        rows
    }

    pub(super) fn remove_unresolved(&mut self, row: &UnresolvedTypeMark) -> bool {
        let Some(keys) = self.unresolved.get_mut(row.scope.as_ref()) else {
            return false;
        };
        if !keys.remove(&row.key) {
            return false;
        }
        self.unresolved_count -= 1;
        if keys.is_empty() {
            self.unresolved.remove(row.scope.as_ref());
        }
        true
    }

    pub(super) fn contains_unresolved(&self, row: &UnresolvedTypeMark) -> bool {
        self.unresolved
            .get(row.scope.as_ref())
            .is_some_and(|keys| keys.contains(&row.key))
    }

    pub(super) fn suspend(&mut self, panel: TypePanel) {
        let key = panel.mark_scope();
        let TypePanel {
            marks,
            sort,
            search,
            editor,
            ..
        } = panel;
        for (scope, keys) in marks {
            self.extend_unresolved(scope, keys);
        }
        self.drafts.insert(
            key,
            TypeDraft {
                sort,
                search,
                editor,
            },
        );
    }

    pub(super) fn preferences(&self, source: &Entry, browse: &Entry) -> (TypeSort, String) {
        let key = MarkScope {
            source: source.path.clone(),
            source_object: source.object,
            browse_path: browse.path.clone(),
            browse_object: browse.object,
        };
        self.drafts.get(&key).map_or_else(
            || (TypeSort::default(), String::new()),
            |draft| (draft.sort, draft.search.clone()),
        )
    }

    pub(super) fn restore_draft(&mut self, panel: &mut TypePanel) {
        if let Some(draft) = self.drafts.remove(&panel.mark_scope()) {
            panel.sort = draft.sort;
            panel.search = draft.search;
            panel.editor = draft.editor;
            panel.rebuild_rows(None);
        }
        panel.unresolved_marks = self.unresolved_count();
    }

    #[allow(dead_code, reason = "Used when retained type replay is connected")]
    pub(super) fn marked_scopes(
        &self,
    ) -> impl Iterator<Item = (&std::path::Path, &std::path::Path, &TypeKey)> {
        self.unresolved.iter().flat_map(|(scope, keys)| {
            keys.iter()
                .map(move |key| (scope.source.as_path(), scope.browse_path.as_path(), key))
        })
    }

    pub(super) fn unresolved_count(&self) -> usize {
        self.unresolved_count
    }

    /// Return retained native scope keys so the host can discard their ledger entries.
    pub(super) fn unresolved_keys(&self) -> Vec<(PathBuf, PathBuf, TypeKey)> {
        self.marked_scopes()
            .map(|(source, browse, key)| (source.to_owned(), browse.to_owned(), key.clone()))
            .collect()
    }

    pub(super) fn clear_unresolved(&mut self, panel: Option<&mut TypePanel>) {
        self.unresolved.clear();
        self.unresolved_count = 0;
        if let Some(panel) = panel {
            panel.unresolved_marks = 0;
        }
    }
}

pub struct TypePanel {
    index: FileTypeIndex,
    metric: ByteMetric,
    cursor: Option<usize>,
    first_row: usize,
    rows: Vec<TypeKey>,
    sort: TypeSort,
    search: String,
    before_search: Option<TypeKey>,
    editor: Option<LineEditor>,
    marks: HashMap<MarkScope, BTreeSet<TypeKey>>,
    unresolved_marks: usize,
    mark_generation: u64,
}

impl TypePanel {
    pub fn new(index: FileTypeIndex, metric: ByteMetric) -> Self {
        let metric = display_metric(&index, metric);
        let mut panel = Self {
            index,
            metric,
            cursor: None,
            first_row: 0,
            rows: Vec::new(),
            sort: TypeSort::default(),
            search: String::new(),
            before_search: None,
            editor: None,
            marks: HashMap::new(),
            unresolved_marks: 0,
            mark_generation: 0,
        };
        panel.rebuild_rows(None);
        panel
    }

    pub fn replace_index(&mut self, index: FileTypeIndex, metric: ByteMetric) {
        let selected = self.selected().cloned();
        let scope = index.scope();
        let before = self.marks.values().map(BTreeSet::len).sum::<usize>();
        self.marks.retain(|old, _| old.matches_revision(scope));
        if before != self.marks.values().map(BTreeSet::len).sum::<usize>() {
            self.mark_generation = self.mark_generation.wrapping_add(1);
        }
        self.metric = display_metric(&index, metric);
        self.index = index;
        self.rebuild_rows(selected.as_ref());
    }

    /// Install the accepted server window and select its navigation target.
    pub fn replace_ranked_index(
        &mut self,
        index: FileTypeIndex,
        metric: ByteMetric,
        navigation: &RankedTypeNavigation,
    ) {
        debug_assert!(index.is_ranked());
        self.replace_index(index, metric);
        self.cursor = navigation
            .preferred
            .as_ref()
            .and_then(|key| self.rows.iter().position(|row| row == key))
            .or_else(|| match navigation.page {
                RankedTypePage::Previous | RankedTypePage::Last => self.rows.len().checked_sub(1),
                RankedTypePage::First | RankedTypePage::Next => {
                    (!self.rows.is_empty()).then_some(0)
                }
            });
    }

    pub fn index(&self) -> &FileTypeIndex {
        &self.index
    }

    pub(super) fn set_revision(&mut self, revision: Option<crate::index::Revision>) {
        self.index.set_revision(revision);
    }

    pub fn context(&self) -> Context {
        self.editor
            .as_ref()
            .map_or(Context::Types, |editor| Context::Editor(editor.mode()))
    }

    pub fn set_vim(&mut self, enabled: bool) {
        if let Some(editor) = &mut self.editor {
            editor.set_vim(enabled);
        }
    }

    pub fn selected(&self) -> Option<&TypeKey> {
        self.cursor.and_then(|cursor| self.rows.get(cursor))
    }

    pub(super) fn clamp_ranked_edge(&mut self, page: RankedTypePage) {
        match page {
            RankedTypePage::Previous => self.move_to(0),
            RankedTypePage::Next => self.move_to(self.rows.len().saturating_sub(1)),
            RankedTypePage::First | RankedTypePage::Last => {}
        }
    }

    pub fn highlighted(&self, entry: EntryId) -> bool {
        self.selected()
            .is_some_and(|key| self.index.contains(key, entry))
    }

    pub fn marked_keys(&self) -> impl Iterator<Item = &TypeKey> {
        self.marks.get(&self.mark_scope()).into_iter().flatten()
    }

    #[allow(dead_code, reason = "Used when retained type replay is connected")]
    pub(super) fn marked_scopes(
        &self,
    ) -> impl Iterator<Item = (&std::path::Path, &std::path::Path, &TypeKey)> {
        self.marks.iter().flat_map(|(scope, keys)| {
            keys.iter()
                .map(move |key| (scope.source.as_path(), scope.browse_path.as_path(), key))
        })
    }

    pub(super) fn has_noncurrent_mark(&self) -> bool {
        let current = self.mark_scope();
        self.unresolved_marks > 0
            || self
                .marks
                .iter()
                .any(|(scope, marks)| *scope != current && !marks.is_empty())
    }

    pub(super) fn mark_generation(&self) -> u64 {
        self.mark_generation
    }

    pub fn sort(&self) -> TypeSort {
        self.sort
    }

    pub fn search(&self) -> &str {
        &self.search
    }

    /// Capture native type keys independently of the visible ranked window.
    pub fn freeze_ranked_marks(&self) -> Result<Option<RankedTypeMarks>, RemoteTypeError> {
        self.index.freeze_ranked_marks(self.marked_keys())
    }

    /// Capture the marked remote cohorts before the host starts asynchronous review.
    pub fn freeze_remote_review(&self) -> Result<Option<RemoteTypeReview>, RemoteTypeError> {
        self.index.freeze_remote_review(self.marked_keys())
    }

    /// Resolve only the marked cohorts at the current revision. Keep stale
    /// members in the request so review can report them using snapshot evidence.
    /// The shared planner performs scope and ancestor checks on tree selections.
    pub fn review_selection(
        &self,
        tree_marks: impl IntoIterator<Item = EntryId>,
    ) -> Option<TypeSelection> {
        let dimensions = self.index.telemetry;
        let operation = dimensions.operation("file_types.review");
        let selection = self.resolve_selection(tree_marks);
        if let Some(operation) = operation {
            let outcome = if let Some(selection) = &selection {
                dimensions.review_targets(&operation, selection.entries.len());
                Outcome::Success
            } else {
                Outcome::Deferred
            };
            operation.finish(outcome);
        }
        selection
    }

    fn resolve_selection(
        &self,
        tree_marks: impl IntoIterator<Item = EntryId>,
    ) -> Option<TypeSelection> {
        let scope = self.index.scope();
        if scope.read_only || self.index.is_remote() {
            return None;
        }
        let entries = tree_marks
            .into_iter()
            .chain(
                self.marked_keys()
                    .flat_map(|key| self.index.members(key).iter().copied()),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        (!entries.is_empty()).then(|| TypeSelection {
            scope: scope.clone(),
            entries,
        })
    }

    pub fn action(&mut self, action: Action, vim: bool, area: Rect) -> TypeIntent {
        if let Some(editor) = &mut self.editor {
            if editor.apply(action) {
                return TypeIntent::Redraw;
            }
            let query = match action {
                Action::Activate => editor.text().to_owned(),
                Action::Escape => self.search.clone(),
                _ => return TypeIntent::Unhandled,
            };
            self.editor = None;
            return self.set_search(query).map_or_else(
                || TypeIntent::HighlightType(self.selected().cloned()),
                TypeIntent::RankedWindow,
            );
        }
        let max = self.rows.len().saturating_sub(1);
        let page = Self::page_size(area).max(1);
        let cursor = self.cursor.unwrap_or(0);
        let has_search = !self.search.is_empty();
        if self.index.is_ranked() {
            let ranked_page = match action {
                Action::First => Some(RankedTypePage::First),
                Action::Last => Some(RankedTypePage::Last),
                Action::Move(Direction::Up) if cursor == 0 => Some(RankedTypePage::Previous),
                Action::Move(Direction::Down) if cursor == max => Some(RankedTypePage::Next),
                Action::PageUp if cursor < page => Some(RankedTypePage::Previous),
                Action::PageDown if cursor.saturating_add(page) > max => Some(RankedTypePage::Next),
                Action::PreviousMatch if has_search && cursor == 0 => {
                    Some(RankedTypePage::Previous)
                }
                Action::NextMatch if has_search && cursor == max => Some(RankedTypePage::Next),
                _ => None,
            };
            if let Some(page) = ranked_page {
                return TypeIntent::RankedWindow(RankedTypeNavigation {
                    page,
                    preferred: None,
                });
            }
        }
        match action {
            Action::Filter => {
                self.editor = Some(LineEditor::new(self.search.clone(), vim));
                return TypeIntent::Redraw;
            }
            Action::Escape | Action::ClearQuery if has_search => {
                if let Some(navigation) = self.set_search(String::new()) {
                    return TypeIntent::RankedWindow(navigation);
                }
            }
            Action::ClearQuery => {}
            Action::SortPane => {
                self.sort = match self.sort {
                    TypeSort::Size => TypeSort::Type,
                    TypeSort::Type => TypeSort::Count,
                    TypeSort::Count => TypeSort::Size,
                };
                let selected = self.selected().cloned();
                if self.index.is_ranked() {
                    return TypeIntent::RankedWindow(RankedTypeNavigation {
                        page: RankedTypePage::First,
                        preferred: selected,
                    });
                }
                self.rebuild_rows(selected.as_ref());
            }
            Action::Move(Direction::Up) => self.move_to(cursor.saturating_sub(1)),
            Action::Move(Direction::Down) => self.move_to(cursor.saturating_add(1).min(max)),
            Action::First => self.move_to(0),
            Action::Last => self.move_to(max),
            Action::PageUp => self.move_to(cursor.saturating_sub(page)),
            Action::PageDown => self.move_to(cursor.saturating_add(page).min(max)),
            Action::NextMatch if has_search => {
                self.move_to(if cursor == max { 0 } else { cursor + 1 })
            }
            Action::PreviousMatch if has_search => {
                self.move_to(if cursor == 0 { max } else { cursor - 1 })
            }
            Action::Activate => {
                return self
                    .selected()
                    .and_then(|key| self.index.members(key).first())
                    .map_or(TypeIntent::Unhandled, |id| TypeIntent::RevealEntry(*id));
            }
            Action::ToggleMark => return self.toggle_mark(),
            Action::ClearUnresolvedTypeMarks if self.unresolved_marks > 0 => {
                return TypeIntent::ClearUnresolvedTypeMarks;
            }
            Action::ReviewCleanup if !self.index.scope().read_only => {
                return TypeIntent::ReviewCleanup;
            }
            _ => return TypeIntent::Unhandled,
        }
        self.follow_cursor(page);
        TypeIntent::HighlightType(self.selected().cloned())
    }

    /// Restore a mark set when the host cannot retain the required evidence.
    pub(super) fn restore_marked_keys(&mut self, keys: &BTreeSet<TypeKey>) {
        let scope = self.mark_scope();
        if keys.is_empty() {
            self.marks.remove(&scope);
        } else {
            self.marks.insert(scope, keys.clone());
        }
        self.mark_generation = self.mark_generation.wrapping_add(1);
        self.record_group_state();
    }

    fn toggle_mark(&mut self) -> TypeIntent {
        let operation = self.index.telemetry.operation("file_types.mark");
        let key = if self.index.scope().read_only {
            None
        } else {
            self.selected().cloned()
        };
        let Some(key) = key else {
            if let Some(operation) = operation {
                operation.finish(Outcome::Deferred);
            }
            return TypeIntent::Unhandled;
        };
        let marks = self.marks.entry(self.mark_scope()).or_default();
        if !marks.remove(&key) {
            marks.insert(key.clone());
        }
        self.mark_generation = self.mark_generation.wrapping_add(1);
        self.record_group_state();
        if let Some(operation) = operation {
            operation.finish(Outcome::Success);
        }
        TypeIntent::ToggleMark(key)
    }

    /// Search paste is always text. The host routes it only to the topmost view.
    pub fn paste(&mut self, text: &str) -> bool {
        if let Some(editor) = &mut self.editor {
            editor.paste(text);
            true
        } else {
            false
        }
    }

    fn mark_scope(&self) -> MarkScope {
        let scope = self.index.scope();
        MarkScope {
            source: scope.source.clone(),
            source_object: scope.source_object,
            browse_path: scope.browse_path.clone(),
            browse_object: scope.browse_object,
        }
    }

    fn move_to(&mut self, row: usize) {
        self.cursor = self.rows.get(row).map(|_| row);
    }

    fn set_search(&mut self, search: String) -> Option<RankedTypeNavigation> {
        if self.search == search {
            return None;
        }
        let operation = self.index.telemetry.operation("file_types.filter");
        let mut selected = self.selected().cloned();
        if self.search.is_empty() && !search.is_empty() {
            self.before_search = selected.clone();
        } else if search.is_empty() && !self.search.is_empty() {
            selected = self.before_search.take();
        }
        self.search = search;
        self.rebuild_rows(selected.as_ref());
        if let Some(operation) = operation {
            operation.finish(Outcome::Success);
        }
        self.index.is_ranked().then_some(RankedTypeNavigation {
            page: RankedTypePage::First,
            preferred: selected,
        })
    }

    fn rebuild_rows(&mut self, selected: Option<&TypeKey>) {
        let pattern = self.search.to_lowercase();
        self.rows = self
            .index
            .rows(self.metric, self.sort)
            .into_iter()
            .filter(|row| {
                pattern.is_empty()
                    || row
                        .key
                        .label(Glyphs::Utf8)
                        .to_lowercase()
                        .contains(&pattern)
                    || row.mime_hint.is_some_and(|hint| hint.contains(&pattern))
            })
            .map(|row| row.key.clone())
            .collect();
        self.cursor = selected
            .and_then(|key| self.rows.iter().position(|row| row == key))
            .or_else(|| (!self.rows.is_empty()).then_some(0));
        self.record_group_state();
    }

    fn record_group_state(&self) {
        if telemetry::enabled() {
            let marked = self.marks.get(&self.mark_scope()).map_or(0, BTreeSet::len);
            self.index.telemetry.panel_groups(self.rows.len(), marked);
        }
    }

    fn page_size(area: Rect) -> usize {
        usize::from(area.height.saturating_sub(2))
    }

    fn follow_cursor(&mut self, page: usize) {
        self.first_row = self.first_row.min(self.rows.len().saturating_sub(page));
        if let Some(cursor) = self.cursor {
            if cursor < self.first_row {
                self.first_row = cursor;
            } else if cursor >= self.first_row.saturating_add(page) {
                self.first_row = cursor.saturating_add(1).saturating_sub(page);
            }
        }
    }

    pub fn draw(&mut self, frame: &mut Frame<'_>, area: Rect, paint: TypePaint) {
        if area.is_empty() {
            return;
        }
        let page = Self::page_size(area);
        self.follow_cursor(page.max(1));
        let scope = self.index.scope();
        let metric = match (scope.read_only, self.metric) {
            (true, _) => "Uncompressed",
            (false, ByteMetric::Apparent) => "Apparent",
            (false, ByteMetric::Allocated) => "Allocated",
        };
        let heading = if paint.focused {
            "> File types"
        } else {
            "  File types"
        };
        let header_style = if paint.focused {
            paint.focus.add_modifier(Modifier::BOLD)
        } else {
            paint.panel
        };
        let coverage = match self.index.coverage() {
            Coverage::Complete => "",
            Coverage::Partial => " | partial",
            Coverage::Unobserved => " | unobserved",
        };
        let buf = frame.buffer_mut();
        buf.set_style(area, paint.panel);
        let unresolved = match self.unresolved_marks {
            0 => String::new(),
            1 => " | 1 unresolved mark".into(),
            count => format!(" | {count} unresolved marks"),
        };
        let header = format!("{heading} | {metric}{coverage}{unresolved}");
        buf.set_line(
            area.x,
            area.y,
            &Line::styled(header, header_style),
            area.width,
        );
        if area.height == 1 {
            return;
        }

        let wide = area.width >= 30;
        let label_width = if wide { area.width - 18 } else { area.width };
        let active_marks = self.marks.get(&self.mark_scope());
        for (offset, key) in self.rows.iter().skip(self.first_row).take(page).enumerate() {
            let row = self.index.row(key).expect("visible file type");
            let cursor = self.cursor == Some(self.first_row + offset);
            let is_marked = active_marks.is_some_and(|marks| marks.contains(key));
            let y = area.y + 1 + offset as u16;
            let marker = if is_marked { '*' } else { ' ' };
            let arrow = if cursor { '>' } else { ' ' };
            let icon = if paint.nerd_font && paint.glyphs == Glyphs::Utf8 {
                row.key
                    .extension()
                    .and_then(OsStr::to_str)
                    .and_then(crate::file_type::nerd_for_extension)
                    .map(|resolved| resolved.glyph)
                    .unwrap_or_else(|| row.icon.glyph(true))
            } else {
                row.icon.glyph(false)
            };
            let label = format!("{arrow}{marker} {icon} {}", key.label(paint.glyphs));
            let style = if cursor && paint.focused {
                header_style.add_modifier(Modifier::REVERSED)
            } else {
                paint.panel
            };
            buf.set_style(Rect::new(area.x, y, area.width, 1), style);
            buf.set_line(area.x, y, &Line::styled(label, style), label_width);
            if wide {
                let stats = format!(
                    "{} / {}",
                    row.files,
                    compact_size(row.sizes.get(self.metric))
                );
                let stats = format!("{stats:>18}");
                buf.set_stringn(area.x + label_width, y, stats, 18, style);
            }
        }
        let footer = if let Some(editor) = &self.editor {
            format!("/{}", editor.text())
        } else if self.rows.is_empty() {
            if self.search.is_empty() {
                "No regular files".into()
            } else {
                "No matching file types".into()
            }
        } else if let Some(row) = self.selected().and_then(|key| self.index.row(key)) {
            let mime = row
                .mime_hint
                .map_or_else(String::new, |hint| format!(" | {hint}"));
            let details = format!(
                "{metric} {} | {}",
                compact_size(row.sizes.get(self.metric)),
                row.files
            );
            let hidden_marks = active_marks.map_or(0, |marks| marks.len());
            let filter = if self.search.is_empty() {
                String::new()
            } else {
                format!(" | /{}", self.search)
            };
            let sort = match self.sort {
                TypeSort::Type => "Type",
                TypeSort::Count => "Count",
                TypeSort::Size => "Size",
            };
            format!("{details} files | {hidden_marks} marked | {sort}{mime}{filter}")
        } else {
            String::new()
        };
        let y = area.bottom() - 1;
        buf.set_line(area.x, y, &Line::styled(footer, paint.panel), area.width);
        if paint.focused
            && let Some(editor) = &self.editor
        {
            use unicode_width::UnicodeWidthStr;
            let prefix = editor.text().get(..editor.caret()).unwrap_or_default();
            let x = 1 + prefix
                .width()
                .min(usize::from(area.width.saturating_sub(1)));
            frame.set_cursor_position((area.x + (x as u16).min(area.width - 1), y));
        }
    }
}

impl MarkScope {
    fn matches_revision(&self, scope: &TypeScope) -> bool {
        // Newly made marks can be reviewed in their original observation.
        // Replacing that observation requires verified directory identities.
        if self.source_object.is_none() || self.browse_object.is_none() {
            return false;
        }
        if self.source != scope.source {
            return true;
        }
        self.source_object == scope.source_object
            && (self.browse_path != scope.browse_path || self.browse_object == scope.browse_object)
    }
}

fn compact_size(bytes: Bytes) -> String {
    match bytes {
        Bytes::Known(value) => format!("{value} B"),
        Bytes::Partial(value) => format!("{value} B+"),
        Bytes::Unknown => "unknown".into(),
    }
}

fn display_metric(index: &FileTypeIndex, metric: ByteMetric) -> ByteMetric {
    if index.scope().read_only {
        ByteMetric::Apparent
    } else {
        metric
    }
}

#[cfg(test)]
mod unresolved_tests {
    use super::*;

    #[test]
    fn removing_one_incarnation_keeps_an_identical_path_and_key_quarantined() {
        let scope = |file| MarkScope {
            source: "root".into(),
            source_object: Some(ObjectId { volume: 1, file }),
            browse_path: "root".into(),
            browse_object: Some(ObjectId { volume: 1, file }),
        };
        let key = TypeKey::Extension("txt".into());
        let mut recovery = TypeRecovery::default();
        recovery.insert_unresolved(scope(1), key.clone());
        recovery.insert_unresolved(scope(1), key.clone());
        assert_eq!(recovery.unresolved_count(), 1);
        recovery.insert_unresolved(scope(2), key);
        assert_eq!(recovery.unresolved_count(), 2);
        let rows = recovery.unresolved_rows();
        assert_eq!(rows.len(), 2);
        assert!(recovery.remove_unresolved(&rows[0]));
        assert!(!recovery.remove_unresolved(&rows[0]));
        assert_eq!(recovery.unresolved_count(), 1);
        assert!(recovery.remove_unresolved(&rows[1]));
        assert_eq!(recovery.unresolved_count(), 0);
    }

    #[test]
    fn overlapping_suspended_cohorts_count_each_key_once() {
        let scope = MarkScope {
            source: "root".into(),
            source_object: None,
            browse_path: "root".into(),
            browse_object: None,
        };
        let text = TypeKey::Extension("txt".into());
        let log = TypeKey::Extension("log".into());
        let mut recovery = TypeRecovery::default();
        recovery.extend_unresolved(scope.clone(), BTreeSet::from([text.clone()]));
        recovery.extend_unresolved(scope, BTreeSet::from([text, log]));
        assert_eq!(recovery.unresolved_count(), 2);
        for row in recovery.unresolved_rows() {
            assert!(recovery.remove_unresolved(&row));
        }
        assert_eq!(recovery.unresolved_count(), 0);
    }
}
