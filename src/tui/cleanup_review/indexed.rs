//! Bounded indexed-review presentation. Workers own all evidence and I/O.

use std::{
    ffi::OsString,
    io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use crossterm::event::Event;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::{Clear, Widget},
};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    cleanup::{
        CleanupMode, FrozenDockerMark, IndexedCleanupItem, IndexedCleanupName, IndexedNameState,
        IndexedReview, IndexedReviewEntry, IndexedReviewUnion, MixedDockerResult,
        MixedIndexedReview,
    },
    index::{Revision, selection::InventoryEntry},
    map::{Glyphs, escape_label},
    query::bytes,
    snapshot::{ByteMetric, Bytes, EntryId},
    util::sort::SortOrder,
};

use super::super::{
    Direction,
    input::{Action, Context, Input, KeyboardShortcutTextColorized, LineEditor},
};

/// A page requested from the worker that owns the frozen plan or results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedPageKind {
    Targets,
    DockerTargets,
    Members(EntryId),
    Results,
    DockerResults,
    Names(EntryId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedPageDirection {
    First,
    Last,
    Before(EntryId),
    After(EntryId),
    Sort(SortOrder),
}

/// One already-loaded display row. The worker supplies outcome and reason text.
pub struct IndexedReviewRow {
    id: EntryId,
    label: OsString,
    size: Bytes,
    detail: Option<String>,
    /// Required on target and result rows; includes the target name itself.
    member_count: Option<u64>,
    sort_entry: Option<IndexedReviewEntry>,
}

impl IndexedReviewRow {
    pub(super) fn with_allocation(mut self, allocation: Bytes) -> Self {
        self.size = allocation;
        self
    }

    /// A flattened path and its frozen selection position.
    pub fn reviewed_member(item: InventoryEntry, selected: usize) -> Self {
        let allocated = item.indexed.entry.observed_bytes.allocated;
        Self::review(
            IndexedReviewEntry {
                item,
                selected,
                allocated,
            },
            None,
        )
    }

    pub(super) fn review(entry: IndexedReviewEntry, detail: Option<String>) -> Self {
        Self {
            id: entry.item.indexed.entry.id,
            label: entry.item.indexed.entry.path.clone().into_os_string(),
            size: entry.item.indexed.entry.observed_bytes.allocated,
            detail,
            member_count: Some(1),
            sort_entry: Some(entry),
        }
    }
    #[cfg(test)]
    pub(super) fn label_for_test(&self) -> &std::ffi::OsStr {
        &self.label
    }
    pub(super) fn make_relative(
        &mut self,
        root: &std::path::Path,
        root_number: Option<usize>,
    ) -> bool {
        let path = std::path::Path::new(&self.label);
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let mut label = OsString::new();
        if let Some(number) = root_number {
            label.push(format!("[{number}:"));
            label.push(root.file_name().unwrap_or(root.as_os_str()));
            label.push("] ");
        }
        label.push(relative.as_os_str());
        self.label = label;
        true
    }
    #[cfg(test)]
    pub(crate) fn test_rendered_result(self) -> String {
        let mut review = IndexedCleanupReview::new(
            Revision(1),
            CleanupMode::Permanent,
            Bytes::Unknown,
            None,
            0,
            1,
        )
        .unwrap();
        review.busy = false;
        review.expected = IndexedPageKind::Results;
        review.page = Some(IndexedPage {
            review_id: review.review_id,
            request_id: 0,
            revision: Revision(1),
            kind: IndexedPageKind::Results,
            offset: 0,
            total: 1,
            rows: vec![self],
            has_previous: false,
            has_next: false,
        });
        let area = Rect::new(0, 0, 150, 16);
        let mut buffer = Buffer::empty(area);
        review.draw(area, &mut buffer, Style::default(), Glyphs::Ascii);
        buffer.content.iter().map(|cell| cell.symbol()).collect()
    }
    /// A Docker row uses its frozen store position as the page cursor.
    pub fn docker(mark: FrozenDockerMark) -> Self {
        let eligibility = if mark.candidate {
            format!(
                "{}; eligible in permanent mode; Trash unavailable",
                mark.reason
            )
        } else {
            format!("{}; eligibility not established", mark.reason)
        };
        let detail = format!(
            "Standalone estimate: {}; {eligibility}",
            crate::util::format::format_byte_measure(
                mark.estimate,
                crate::util::format::ByteUnits::Iec
            )
        );
        Self {
            id: EntryId(mark.position),
            label: format!(
                "{}: {:?} {}",
                mark.object.context().name(),
                mark.object.kind(),
                mark.object.id()
            )
            .into(),
            size: mark.estimate,
            detail: Some(detail),
            member_count: None,
            sort_entry: None,
        }
    }

    pub fn docker_result(item: MixedDockerResult) -> Self {
        let state = format!("{:?}", item.state);
        let mut row = Self::docker(item.mark);
        row.detail = Some(format!("{state}; {}", row.detail.unwrap_or_default()));
        row
    }
    /// A target row derived from the reviewed evidence, including its exact
    /// grouped-name count and any visible selection reason.
    pub fn target(member: InventoryEntry, reason: String) -> io::Result<Self> {
        let entry = member.indexed.entry;
        if reason.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "review target reason is missing",
            ));
        }
        if member.owner != entry.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "review row is not a target",
            ));
        }
        let count = entry
            .descendants
            .files
            .checked_add(entry.descendants.directories)
            .and_then(|count| count.checked_add(1))
            .ok_or_else(|| io::Error::other("review member count overflow"))?;
        Ok(Self {
            id: entry.id,
            size: if entry.kind == crate::snapshot::EntryKind::Directory {
                entry.subtree_bytes.allocated
            } else {
                entry.observed_bytes.allocated
            },
            label: entry.path.into_os_string(),
            detail: Some(reason),
            member_count: Some(count),
            sort_entry: None,
        })
    }

    /// A grouped path from the complete frozen manifest.
    pub fn member(member: InventoryEntry, reason: Option<String>) -> Self {
        let entry = member.indexed.entry;
        Self {
            id: entry.id,
            size: if entry.kind == crate::snapshot::EntryKind::Directory {
                entry.subtree_bytes.allocated
            } else {
                entry.observed_bytes.allocated
            },
            label: entry.path.into_os_string(),
            detail: reason,
            member_count: None,
            sort_entry: None,
        }
    }

    /// A target result, including an explicit outcome or an unreached marker.
    pub fn result(item: IndexedCleanupItem) -> io::Result<Self> {
        let detail = item.outcome.map_or_else(
            || "Not reached".to_owned(),
            |outcome| format!("{outcome:?}"),
        );
        Self::target(item.target, detail)
    }

    /// A per-name result always displays its recorded state.
    pub fn name(item: IndexedCleanupName) -> Self {
        let state = match item.state {
            IndexedNameState::Untouched => "Untouched",
            IndexedNameState::Changed => "Changed",
            IndexedNameState::Uncertain => "Uncertain",
        };
        Self::member(item.member, Some(state.into()))
    }

    pub fn id(&self) -> EntryId {
        self.id
    }
}

/// A bounded page at the review's pinned revision, in ascending ID order.
/// `offset` counts preceding rows; `total` is the complete frozen count. The
/// flags must describe those values exactly, including on reverse pages.
pub struct IndexedPage {
    pub review_id: u64,
    pub request_id: u64,
    pub revision: Revision,
    pub kind: IndexedPageKind,
    pub offset: u64,
    pub total: u64,
    pub rows: Vec<IndexedReviewRow>,
    pub has_previous: bool,
    pub has_next: bool,
}

/// Requests are executed by the host's worker, never by the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedReviewEvent {
    Wait,
    Redraw,
    Close,
    Page {
        review_id: u64,
        request_id: u64,
        kind: IndexedPageKind,
        direction: IndexedPageDirection,
    },
    Mode {
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
    },
    Confirm {
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
    },
}

static NEXT_REVIEW_ID: AtomicU64 = AtomicU64::new(1);

/// Presentation state for the same shared cleanup review, with bounded rows.
///
/// The host keeps the plan, results and selection session on a worker. It
/// supplies each page only after that worker finishes the corresponding request.
pub struct IndexedCleanupReview {
    review_id: u64,
    revision: Revision,
    mode: CleanupMode,
    estimate: Bytes,
    blocked: Option<String>,
    docker_marks: u64,
    mixed: bool,
    page: Option<IndexedPage>,
    expected: IndexedPageKind,
    target_count: u64,
    review_count: u64,
    sort: SortOrder,
    roots: Vec<PathBuf>,
    expected_total: u64,
    selected: usize,
    horizontal: usize,
    choice: Option<bool>,
    editor: Option<LineEditor>,
    busy: bool,
    message: Option<String>,
    result_messages: Vec<String>,
    pending_page: bool,
    pending_mode: Option<CleanupMode>,
    pending_confirmation: bool,
    request_id: u64,
}

impl IndexedCleanupReview {
    #[cfg(test)]
    pub(super) fn host_fixture() -> Self {
        Self::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 1, 1).unwrap()
    }

    #[cfg(test)]
    pub(super) fn host_fixture_page(&self) -> IndexedPage {
        IndexedPage {
            review_id: self.review_id,
            request_id: 0,
            revision: self.revision,
            kind: IndexedPageKind::Targets,
            offset: 0,
            total: 1,
            rows: vec![IndexedReviewRow {
                id: EntryId(1),
                label: "example".into(),
                size: Bytes::Unknown,
                detail: Some("fixture".into()),
                member_count: Some(1),
                sort_entry: None,
            }],
            has_previous: false,
            has_next: false,
        }
    }
    /// Mixed Docker marks are explicitly shown and block this filesystem-only
    /// plan until the host can present and confirm the complete mixed scope.
    pub fn from_plan(plan: &IndexedReview, estimate: Bytes, docker_marks: u64) -> io::Result<Self> {
        let mut review = Self::new(
            plan.evidence().watermark(),
            plan.mode(),
            estimate,
            plan.blocked_reason().map(str::to_owned),
            docker_marks,
            plan.evidence().target_count()?,
        )?;
        review.review_count = plan.evidence().review_inventory_count()?;
        review.expected_total = review.review_count;
        review.roots.extend(plan.source_root().map(PathBuf::from));
        Ok(review)
    }

    /// Construct from the actual frozen composite, never from a count alone.
    pub fn from_mixed_plan(plan: &MixedIndexedReview, estimate: Bytes) -> io::Result<Self> {
        let filesystem = plan.filesystem();
        let mut review = Self::new(
            filesystem.evidence().watermark(),
            filesystem.mode(),
            estimate,
            filesystem.blocked_reason().map(str::to_owned),
            plan.docker().len(),
            filesystem.evidence().target_count()?,
        )?;
        review.mixed = !plan.docker().is_empty();
        review.review_count = filesystem.evidence().review_inventory_count()?;
        review.expected_total = review.review_count;
        review
            .roots
            .extend(filesystem.source_root().map(PathBuf::from));
        Ok(review)
    }

    pub fn from_union(plan: &IndexedReviewUnion, estimate: Bytes) -> io::Result<Self> {
        let blocked = plan
            .scopes()
            .iter()
            .find_map(|scope| scope.blocked_reason())
            .map(str::to_owned);
        let mut review = Self::new(
            plan.revision(),
            plan.mode(),
            estimate,
            blocked,
            plan.docker().len(),
            plan.target_count()?,
        )?;
        review.mixed = !plan.docker().is_empty();
        review.review_count = plan.review_inventory_count()?;
        review.expected_total = review.review_count;
        review.roots.extend(
            plan.scopes()
                .iter()
                .filter_map(|scope| scope.source_root().map(PathBuf::from)),
        );
        review.roots.sort();
        review.roots.dedup();
        Ok(review)
    }

    fn new(
        revision: Revision,
        mode: CleanupMode,
        estimate: Bytes,
        blocked: Option<String>,
        docker_marks: u64,
        target_count: u64,
    ) -> io::Result<Self> {
        let mut review_id = NEXT_REVIEW_ID.load(Ordering::Relaxed);
        loop {
            let next = review_id
                .checked_add(1)
                .ok_or_else(|| io::Error::other("indexed review identifiers exhausted"))?;
            match NEXT_REVIEW_ID.compare_exchange_weak(
                review_id,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => review_id = actual,
            }
        }
        Ok(Self {
            review_id,
            revision,
            mode,
            estimate,
            blocked,
            docker_marks,
            mixed: false,
            page: None,
            expected: IndexedPageKind::Targets,
            target_count,
            review_count: target_count,
            sort: SortOrder::SelectedFirst,
            roots: Vec::new(),
            expected_total: target_count,
            selected: 0,
            horizontal: 0,
            choice: None,
            editor: None,
            busy: true,
            message: None,
            result_messages: Vec::new(),
            pending_page: true,
            pending_mode: None,
            pending_confirmation: false,
            request_id: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_state(&self) -> (bool, CleanupMode, bool, bool, bool) {
        (
            self.page.is_some() && !self.busy,
            self.mode,
            self.blocked.is_some(),
            self.choice.is_some(),
            self.editor.is_some(),
        )
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_target_count(&self) -> u64 {
        self.target_count
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_reasons(&self) -> Vec<String> {
        self.page.as_ref().map_or_else(Vec::new, |page| {
            page.rows
                .iter()
                .filter_map(|row| row.detail.clone())
                .collect()
        })
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_docker_marks(&self) -> u64 {
        self.docker_marks
    }

    #[cfg(test)]
    pub(crate) fn terminal_test_has_removed_result(&self) -> bool {
        self.result_messages.is_empty()
            && self.page.as_ref().is_some_and(|page| {
                matches!(page.kind, IndexedPageKind::Results)
                    && page
                        .rows
                        .iter()
                        .any(|row| row.detail.as_deref() == Some("Removed"))
            })
    }

    pub fn review_id(&self) -> u64 {
        self.review_id
    }

    pub fn context(&self) -> Context {
        if self.choice.is_some() {
            Context::CleanupConfirm
        } else if let Some(editor) = &self.editor {
            Context::Editor(editor.mode())
        } else if matches!(
            self.expected,
            IndexedPageKind::Results | IndexedPageKind::DockerResults | IndexedPageKind::Names(_)
        ) {
            Context::IndexedCleanupResults
        } else {
            Context::IndexedCleanupReview
        }
    }

    pub fn set_vim(&mut self, enabled: bool) {
        if let Some(editor) = &mut self.editor {
            editor.set_vim(enabled);
        }
    }

    pub fn block(&mut self, reason: String) {
        self.blocked = Some(reason);
        self.choice = None;
        self.editor = None;
    }

    /// Revisions invalidate the frozen review. The host should also clear its
    /// input state when this returns true and wait for any execution already in
    /// progress to finish and refresh.
    pub fn invalidate_revision(&mut self, current: Revision) -> bool {
        if current == self.revision {
            return false;
        }
        self.block("Indexed revision changed; reopen the review".into());
        true
    }

    /// Initial worker request. The host must keep only the matching response.
    pub fn initial_request(&self) -> IndexedReviewEvent {
        IndexedReviewEvent::Page {
            review_id: self.review_id,
            request_id: 0,
            kind: IndexedPageKind::Targets,
            direction: IndexedPageDirection::First,
        }
    }

    /// Request a mode change through the same worker acknowledgement as the
    /// interactive mode keys. No confirmation is possible while it is pending.
    pub fn request_mode(&mut self, mode: CleanupMode) -> Option<IndexedReviewEvent> {
        if self.busy || self.page.is_none() || self.mode == mode {
            return None;
        }
        self.busy = true;
        self.pending_mode = Some(mode);
        self.request_id = self.request_id.saturating_add(1);
        Some(IndexedReviewEvent::Mode {
            review_id: self.review_id,
            request_id: self.request_id,
            mode,
        })
    }

    /// Reject stale, unexpected, oversized or non-monotonic worker responses.
    pub fn set_page(&mut self, page: IndexedPage) -> io::Result<()> {
        let end = page.offset.checked_add(page.rows.len() as u64);
        if !self.busy
            || !self.pending_page
            || page.review_id != self.review_id
            || page.request_id != self.request_id
            || page.revision != self.revision
            || page.kind != self.expected
            || page.total != self.expected_total
            || end.is_none_or(|end| end > page.total)
            || page.has_previous != (page.offset > 0)
            || page.has_next != end.is_some_and(|end| end < page.total)
            || page.rows.len() > 128
            || (page.rows.is_empty() && (page.total != 0 || page.offset != 0))
            || (matches!(
                page.kind,
                IndexedPageKind::Targets | IndexedPageKind::Results
            ) && page
                .rows
                .iter()
                .any(|row| row.member_count.is_none_or(|count| count == 0)))
            || (matches!(
                page.kind,
                IndexedPageKind::Results
                    | IndexedPageKind::DockerTargets
                    | IndexedPageKind::DockerResults
                    | IndexedPageKind::Names(_)
            ) && page
                .rows
                .iter()
                .any(|row| row.detail.as_ref().is_none_or(String::is_empty)))
            || page
                .rows
                .windows(2)
                .any(|rows| match (&rows[0].sort_entry, &rows[1].sort_entry) {
                    (Some(left), Some(right)) if page.kind == IndexedPageKind::Targets => {
                        crate::util::sort::compare(left, right, self.sort, ByteMetric::Apparent)
                            .then_with(|| rows[0].id.cmp(&rows[1].id))
                            .is_ge()
                    }
                    (None, None) => rows[0].id.0 >= rows[1].id.0,
                    _ => true,
                })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid indexed review page",
            ));
        }
        self.page = Some(page);
        self.selected = 0;
        self.horizontal = 0;
        self.busy = false;
        self.pending_page = false;
        self.message = None;
        Ok(())
    }

    /// Finish a worker-side mode change without rebuilding the frozen evidence.
    pub fn set_mode(
        &mut self,
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
        estimate: Bytes,
    ) -> io::Result<()> {
        if review_id != self.review_id
            || request_id != self.request_id
            || !self.busy
            || self.pending_mode != Some(mode)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected indexed review mode",
            ));
        }
        self.mode = mode;
        self.estimate = estimate;
        self.busy = false;
        self.pending_mode = None;
        self.message = None;
        Ok(())
    }

    /// Switch to paged results after execution. The host must include any
    /// refresh and execution errors and still close the session.
    pub fn show_results(
        &mut self,
        review_id: u64,
        request_id: u64,
        execution_error: Option<String>,
        refresh_error: Option<String>,
    ) -> io::Result<IndexedReviewEvent> {
        if review_id != self.review_id
            || request_id != self.request_id
            || !self.busy
            || !self.pending_confirmation
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected indexed cleanup results",
            ));
        }
        self.expected = IndexedPageKind::Results;
        self.expected_total = self.target_count;
        self.page = None;
        self.selected = 0;
        self.horizontal = 0;
        self.choice = None;
        self.editor = None;
        self.busy = true;
        self.result_messages.clear();
        if let Some(error) = execution_error {
            self.result_messages
                .push(format!("Execution failed: {error}"));
        }
        if let Some(error) = refresh_error {
            self.result_messages
                .push(format!("Refresh failed: {error}"));
        }
        self.message = None;
        self.pending_confirmation = false;
        self.pending_page = true;
        self.request_id = self.request_id.saturating_add(1);
        Ok(IndexedReviewEvent::Page {
            review_id: self.review_id,
            request_id: self.request_id,
            kind: self.expected,
            direction: IndexedPageDirection::First,
        })
    }

    /// Report a worker failure without authorizing or discarding the plan.
    fn fail(&mut self, message: String) {
        self.busy = false;
        self.pending_page = false;
        self.pending_mode = None;
        self.pending_confirmation = false;
        if let Some(page) = &self.page {
            self.expected = page.kind;
            self.expected_total = page.total;
        }
        self.message = Some(message);
    }

    pub fn fail_page(
        &mut self,
        review_id: u64,
        request_id: u64,
        message: String,
    ) -> io::Result<()> {
        if review_id != self.review_id
            || !self.busy
            || !self.pending_page
            || request_id != self.request_id
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected indexed page failure",
            ));
        }
        self.fail(message);
        self.blocked = Some("Review failed; reopen it before retrying".into());
        Ok(())
    }

    pub fn fail_mode(
        &mut self,
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
        message: String,
    ) -> io::Result<()> {
        if review_id != self.review_id
            || request_id != self.request_id
            || !self.busy
            || self.pending_mode != Some(mode)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected indexed mode failure",
            ));
        }
        self.fail(message);
        self.blocked = Some("Review failed; reopen it before retrying".into());
        Ok(())
    }

    pub fn fail_confirmation(
        &mut self,
        review_id: u64,
        request_id: u64,
        mode: CleanupMode,
        message: String,
    ) -> io::Result<()> {
        if review_id != self.review_id
            || request_id != self.request_id
            || !self.busy
            || !self.pending_confirmation
            || mode != self.mode
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected indexed confirmation failure",
            ));
        }
        self.fail(message);
        self.blocked = Some("Review failed; reopen it before retrying".into());
        Ok(())
    }

    pub fn event(&mut self, input: &mut Input, event: &Event) -> IndexedReviewEvent {
        if matches!(event, Event::Resize(_, _)) {
            return IndexedReviewEvent::Redraw;
        }
        if self.busy {
            if self.pending_confirmation {
                return IndexedReviewEvent::Wait;
            }
            if let Event::Key(key) = event
                && input.resolve(*key, self.context()) == Some(Action::Escape)
            {
                input.clear();
                return IndexedReviewEvent::Close;
            }
            return IndexedReviewEvent::Wait;
        }
        if let Event::Mouse(mouse) = event
            && self.editor.is_none()
            && let Some(page) = &self.page
        {
            use crossterm::event::MouseEventKind;
            match mouse.kind {
                MouseEventKind::ScrollUp => self.selected = self.selected.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    self.selected = (self.selected + 1).min(page.rows.len().saturating_sub(1))
                }
                _ => return IndexedReviewEvent::Wait,
            }
            return IndexedReviewEvent::Redraw;
        }
        if let Some(yes) = &mut self.choice
            && let Event::Key(key) = event
        {
            match input.resolve(*key, Context::CleanupConfirm) {
                Some(Action::Escape) | Some(Action::Activate) if !*yes => {
                    self.choice = None;
                    input.clear();
                }
                Some(Action::Escape) => {
                    self.choice = None;
                    input.clear();
                }
                Some(Action::Activate) => {
                    self.choice = None;
                    self.editor = Some(LineEditor::new(String::new(), input.vim()));
                    input.clear();
                }
                Some(Action::ChooseYes) => *yes = true,
                Some(Action::ChooseNo) => *yes = false,
                Some(Action::ToggleConfirmation) => *yes = !*yes,
                Some(Action::SortPane)
                    if self
                        .page
                        .as_ref()
                        .is_some_and(|page| page.kind == IndexedPageKind::Targets) =>
                {
                    self.sort = self.sort.next_review();
                    return self.request(
                        IndexedPageKind::Targets,
                        IndexedPageDirection::Sort(self.sort),
                    );
                }
                Some(Action::Move(Direction::Up)) => {
                    self.selected = self.selected.saturating_sub(1)
                }
                Some(Action::Move(Direction::Down)) => {
                    if let Some(page) = &self.page {
                        self.selected = (self.selected + 1).min(page.rows.len().saturating_sub(1));
                    }
                }
                Some(Action::PageUp)
                    if self.page.as_ref().is_some_and(|page| page.has_previous) =>
                {
                    let page = self.page.as_ref().unwrap();
                    return self.request(page.kind, IndexedPageDirection::Before(page.rows[0].id));
                }
                Some(Action::PageDown) if self.page.as_ref().is_some_and(|page| page.has_next) => {
                    let page = self.page.as_ref().unwrap();
                    return self.request(
                        page.kind,
                        IndexedPageDirection::After(page.rows[page.rows.len() - 1].id),
                    );
                }
                _ => return IndexedReviewEvent::Wait,
            }
            return IndexedReviewEvent::Redraw;
        }
        if let Some(editor) = &mut self.editor {
            match event {
                Event::Paste(text) => {
                    editor.paste(text);
                    return IndexedReviewEvent::Redraw;
                }
                Event::Key(key) => match input.resolve(*key, Context::Editor(editor.mode())) {
                    Some(Action::Activate) if editor.text() == self.mode.confirmation() => {
                        self.editor = None;
                        self.busy = true;
                        self.pending_confirmation = true;
                        self.request_id = self.request_id.saturating_add(1);
                        self.message = None;
                        input.clear();
                        return IndexedReviewEvent::Confirm {
                            review_id: self.review_id,
                            request_id: self.request_id,
                            mode: self.mode,
                        };
                    }
                    Some(Action::Activate) => {
                        self.message = Some("Confirmation phrase does not match".into())
                    }
                    Some(Action::Escape) => {
                        self.editor = None;
                        self.choice = Some(false);
                        input.clear();
                    }
                    Some(action) if editor.apply(action) => self.message = None,
                    _ => return IndexedReviewEvent::Wait,
                },
                _ => return IndexedReviewEvent::Wait,
            }
            return IndexedReviewEvent::Redraw;
        }
        let Event::Key(key) = event else {
            return IndexedReviewEvent::Wait;
        };
        let action = input.resolve(*key, self.context());
        let Some(page) = &self.page else {
            if action == Some(Action::Escape) {
                input.clear();
                return IndexedReviewEvent::Close;
            }
            return IndexedReviewEvent::Wait;
        };
        let selected = page.rows.get(self.selected).map(|row| row.id);
        match action {
            Some(Action::FocusNext) if self.mixed => {
                let kind = match page.kind {
                    IndexedPageKind::Targets | IndexedPageKind::Members(_) => {
                        IndexedPageKind::DockerTargets
                    }
                    IndexedPageKind::DockerTargets => IndexedPageKind::Targets,
                    IndexedPageKind::Results | IndexedPageKind::Names(_) => {
                        IndexedPageKind::DockerResults
                    }
                    IndexedPageKind::DockerResults => IndexedPageKind::Results,
                };
                self.expected_total = if matches!(
                    kind,
                    IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults
                ) {
                    self.docker_marks
                } else if kind == IndexedPageKind::Targets {
                    self.review_count
                } else {
                    self.target_count
                };
                input.clear();
                return self.request(kind, IndexedPageDirection::First);
            }
            Some(Action::Escape) | Some(Action::Parent) => {
                let parent = match page.kind {
                    IndexedPageKind::Members(_) => Some(IndexedPageKind::Targets),
                    IndexedPageKind::Names(_) => Some(IndexedPageKind::Results),
                    _ => None,
                };
                input.clear();
                if parent.is_some() {
                    self.expected_total = if parent == Some(IndexedPageKind::Targets) {
                        self.review_count
                    } else {
                        self.target_count
                    };
                }
                return parent.map_or(IndexedReviewEvent::Close, |kind| {
                    self.request(kind, IndexedPageDirection::First)
                });
            }
            Some(Action::Move(Direction::Up)) => {
                self.selected = self.selected.saturating_sub(1);
                self.horizontal = 0;
            }
            Some(Action::Move(Direction::Down)) => {
                self.selected = (self.selected + 1).min(page.rows.len().saturating_sub(1));
                self.horizontal = 0;
            }
            Some(Action::Move(Direction::Left)) => {
                self.horizontal = self.horizontal.saturating_sub(1)
            }
            Some(Action::Move(Direction::Right)) => {
                if let Some(row) = page.rows.get(self.selected) {
                    let mut text = row_label(page.kind, row, &self.roots, Glyphs::Utf8);
                    if let Some(detail) = &row.detail {
                        text.push_str("  ");
                        text.push_str(&escape_label(detail.as_ref(), Glyphs::Utf8));
                    }
                    self.horizontal =
                        (self.horizontal + 1).min(text.graphemes(true).count().saturating_sub(1));
                }
            }
            Some(Action::PageUp) if page.has_previous => {
                return self.request(page.kind, IndexedPageDirection::Before(page.rows[0].id));
            }
            Some(Action::PageDown) if page.has_next => {
                return self.request(
                    page.kind,
                    IndexedPageDirection::After(page.rows[page.rows.len() - 1].id),
                );
            }
            Some(Action::First) => return self.request(page.kind, IndexedPageDirection::First),
            Some(Action::Last) => return self.request(page.kind, IndexedPageDirection::Last),
            Some(Action::SortPane) if page.kind == IndexedPageKind::Targets => {
                self.sort = self.sort.next_review();
                return self.request(
                    IndexedPageKind::Targets,
                    IndexedPageDirection::Sort(self.sort),
                );
            }
            Some(Action::Details) => {
                if let Some(id) = selected {
                    if page.rows[self.selected].sort_entry.is_some() {
                        return IndexedReviewEvent::Wait;
                    }
                    let member_count = page.rows[self.selected].member_count;
                    let kind = match page.kind {
                        IndexedPageKind::Targets => Some(IndexedPageKind::Members(id)),
                        IndexedPageKind::Results => Some(IndexedPageKind::Names(id)),
                        _ => None,
                    };
                    if let Some(kind) = kind {
                        let Some(member_count) = member_count else {
                            return IndexedReviewEvent::Wait;
                        };
                        self.expected_total = member_count;
                        return self.request(kind, IndexedPageDirection::First);
                    }
                }
            }
            Some(Action::ChoosePermanent | Action::ChooseTrash)
                if matches!(
                    page.kind,
                    IndexedPageKind::Targets
                        | IndexedPageKind::DockerTargets
                        | IndexedPageKind::Members(_)
                ) =>
            {
                let mode = if action == Some(Action::ChooseTrash) {
                    CleanupMode::Trash
                } else {
                    CleanupMode::Permanent
                };
                if let Some(request) = self.request_mode(mode) {
                    return request;
                }
            }
            Some(Action::Activate)
                if matches!(
                    page.kind,
                    IndexedPageKind::Targets
                        | IndexedPageKind::DockerTargets
                        | IndexedPageKind::Members(_)
                ) =>
            {
                if self.blocked.is_none()
                    && (self.docker_marks == 0 || self.mixed)
                    && !page.rows.is_empty()
                {
                    self.choice = Some(false);
                    input.clear();
                } else {
                    self.message = Some("The complete selection is not executable".into());
                }
            }
            _ => return IndexedReviewEvent::Wait,
        }
        IndexedReviewEvent::Redraw
    }

    fn request(
        &mut self,
        kind: IndexedPageKind,
        direction: IndexedPageDirection,
    ) -> IndexedReviewEvent {
        self.expected = kind;
        self.busy = true;
        self.pending_page = true;
        self.request_id = self.request_id.saturating_add(1);
        self.message = None;
        IndexedReviewEvent::Page {
            review_id: self.review_id,
            request_id: self.request_id,
            kind,
            direction,
        }
    }

    /// Uses the shared cleanup review title and styling; no worker I/O occurs here.
    pub fn draw(&self, area: Rect, buf: &mut Buffer, style: Style, glyphs: Glyphs) {
        let input = &Input::new(false);
        if area.is_empty() {
            return;
        }
        Clear.render(area, buf);
        buf.set_style(area, style);
        let title = match self.mode {
            CleanupMode::Trash if cfg!(windows) => "Recycle Bin",
            CleanupMode::Trash => "Trash",
            CleanupMode::Permanent => "Permanent deletion",
        };
        let accent = super::review_accent(style);
        let inner = super::review_frame(area, buf, style, accent, title, glyphs);
        if inner.is_empty() {
            return;
        }
        let footer_rows = if inner.height >= 4 { 2 } else { 1 };
        let footer_top = inner.bottom() - footer_rows;
        let mut summary = Vec::new();
        if self.roots.len() == 1 {
            summary.push(format!(
                "Root: {}",
                crate::util::format::display_path(&self.roots[0], glyphs)
            ));
        }
        summary.push(format!(
            "Estimated reclaim (last known) {}  |  {} targets",
            crate::util::format::format_byte_measure(
                self.estimate,
                crate::util::format::ByteUnits::Iec
            ),
            self.target_count
        ));
        if self.mode == CleanupMode::Trash && inner.height >= 8 {
            summary.push("Space is freed after Trash is emptied".into());
        }
        if self.docker_marks > 0 {
            summary.push(format!(
                "{} Docker marks: {}",
                self.docker_marks,
                if self.mixed {
                    "Tab switches source"
                } else {
                    "mixed review unavailable"
                }
            ));
        }
        if self.mixed {
            let source = if matches!(
                self.expected,
                IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults
            ) {
                "Docker"
            } else {
                "Filesystem"
            };
            summary.push(format!("Source: {source}"));
        }
        if let Some(blocked) = &self.blocked {
            summary.push(format!(
                "Blocked: {}",
                escape_label(blocked.as_ref(), glyphs)
            ));
        }
        summary.extend(
            self.result_messages
                .iter()
                .map(|message| escape_label(message.as_ref(), glyphs)),
        );
        if let Some(message) = &self.message {
            summary.push(escape_label(message.as_ref(), glyphs));
        }
        if self.page.is_some() {
            summary.push(super::table_header(true));
        }
        let mut y = inner.y;
        for line in &summary {
            if y >= footer_top.saturating_sub(1) {
                break;
            }
            let summary_line = if line.contains("Tab switches source") {
                line.colorize_shortcuts(input, Context::IndexedCleanupReview, accent)
                    .style(style)
            } else {
                Line::raw(line.as_str()).style(accent)
            };
            summary_line.render(Rect::new(inner.x, y, inner.width, 1), buf);
            if line.starts_with("Filesystem estimated reclaim ")
                && let Some(color) = crate::util::format::size_color(self.estimate)
                && let Some(ink) = super::size_style(style, color)
            {
                super::super::paint_size_number(
                    buf,
                    Rect::new(inner.x, y, inner.width, 1),
                    line,
                    &bytes(self.estimate),
                    ink,
                );
            }
            y += 1;
        }
        if y.saturating_add(1) < footer_top
            && !summary.is_empty()
            && !summary
                .iter()
                .any(|line| line == &super::table_header(true))
        {
            y += 1;
        }
        let body = Rect::new(inner.x, y, inner.width, footer_top.saturating_sub(y));
        if let Some(editor) = &self.editor {
            let prompt = format!(
                "Type {}: {}",
                self.mode.confirmation(),
                escape_label(editor.text().as_ref(), glyphs)
            );
            Line::raw(prompt).style(style).render(body, buf);
        } else if self.busy {
            Line::raw("Loading reviewed evidence…")
                .style(accent)
                .render(body, buf);
        } else if let Some(page) = &self.page {
            let space = usize::from(body.height);
            let start = self.selected.saturating_sub(space.saturating_sub(1));
            let lines = page
                .rows
                .iter()
                .enumerate()
                .skip(start)
                .take(space)
                .map(|(offset, row)| {
                    let marker = if offset == self.selected { "> " } else { "  " };
                    let mut text = row_label(page.kind, row, &self.roots, glyphs);
                    if let Some(detail) = &row.detail {
                        let detail = format!("  {}", escape_label(detail.as_ref(), glyphs));
                        if !matches!(
                            page.kind,
                            IndexedPageKind::Targets | IndexedPageKind::Members(_)
                        ) || unicode_width::UnicodeWidthStr::width(text.as_str())
                            + unicode_width::UnicodeWidthStr::width(detail.as_str())
                            <= usize::from(body.width.saturating_sub(2))
                        {
                            text.push_str(&detail);
                        }
                    }
                    let horizontal = if offset == self.selected {
                        self.horizontal
                    } else {
                        0
                    };
                    let size = if matches!(
                        page.kind,
                        IndexedPageKind::Targets | IndexedPageKind::Members(_)
                    ) {
                        Some(row.size)
                    } else {
                        None
                    };
                    let (mut number, mut suffix, mut color) = match size {
                        Some(Bytes::Known(value) | Bytes::Partial(value)) => {
                            let (number, suffix, color) = crate::util::format::format_colored_bytes(
                                value.into(),
                                crate::util::format::ByteUnits::Iec,
                            );
                            (
                                number,
                                format!(
                                    "{suffix}{}  ",
                                    if matches!(size, Some(Bytes::Partial(_))) {
                                        " partial"
                                    } else {
                                        ""
                                    }
                                ),
                                super::size_style(style, color),
                            )
                        }
                        Some(Bytes::Unknown) if body.width < 24 => {
                            ("?".to_owned(), "  ".to_owned(), None)
                        }
                        Some(Bytes::Unknown) => ("unavailable".to_owned(), "  ".to_owned(), None),
                        None => (String::new(), String::new(), None),
                    };
                    if unicode_width::UnicodeWidthStr::width(number.as_str())
                        + unicode_width::UnicodeWidthStr::width(suffix.as_str())
                        >= usize::from(body.width.saturating_sub(3))
                    {
                        number.clear();
                        suffix.clear();
                        color = None;
                    }
                    let prefix_width = unicode_width::UnicodeWidthStr::width(number.as_str())
                        + unicode_width::UnicodeWidthStr::width(suffix.as_str());
                    let text = if horizontal == 0 {
                        let (prefix, path) = text
                            .strip_prefix('[')
                            .and_then(|_| text.find("] "))
                            .map_or(("", text.as_str()), |end| {
                                (&text[..end + 2], &text[end + 2..])
                            });
                        format!(
                            "{prefix}{}",
                            crate::util::format::truncate_path_start(
                                path,
                                usize::from(body.width.saturating_sub(2))
                                    .saturating_sub(prefix_width)
                                    .saturating_sub(unicode_width::UnicodeWidthStr::width(prefix)),
                                glyphs
                            )
                        )
                    } else {
                        text.graphemes(true).skip(horizontal).collect::<String>()
                    };
                    Line::from(vec![
                        Span::raw(marker),
                        Span::styled(number, color.unwrap_or_default()),
                        Span::raw(suffix),
                        Span::raw(text),
                    ])
                })
                .collect::<Vec<_>>();
            let scrolling = page.has_previous || page.has_next || page.rows.len() > space;
            let list = Rect::new(
                body.x,
                body.y,
                body.width.saturating_sub(u16::from(scrolling)),
                body.height,
            );
            super::render_rows(lines, list, buf, style);
            if scrolling && body.width > 0 {
                let limit = page.total.saturating_sub(u64::from(body.height)).max(1) as usize;
                let position = page
                    .offset
                    .saturating_add(self.selected as u64)
                    .min(limit as u64) as usize;
                super::draw_scrollbar(body, buf, position, limit, accent, glyphs);
            }
        }
        let controls = if self.busy {
            "Esc  Cancel"
        } else if inner.width < 55 {
            if let Some(yes) = self.choice {
                if yes {
                    "[Yes] No  Tab  Enter  Esc"
                } else {
                    "Yes [No]  Tab  Enter  Esc"
                }
            } else if self.editor.is_some() {
                "Enter Confirm   Esc Back"
            } else if self.expected == IndexedPageKind::Targets {
                "Enter Confirm  s Sort  Esc"
            } else {
                "Enter Confirm  i Inspect  Esc"
            }
        } else if let Some(yes) = self.choice {
            if yes {
                "[Yes]    No     Tab / y / n  Choose    Enter  Select    Esc  Cancel"
            } else {
                " Yes    [No]    Tab / y / n  Choose    Enter  Select    Esc  Cancel"
            }
        } else if self.editor.is_some() {
            "Enter  Confirm    Esc  Back"
        } else if self.expected == IndexedPageKind::Targets {
            "Enter  Confirm    s  Sort    Esc  Close"
        } else {
            "Enter  Confirm    i  Inspect    Esc  Close"
        };
        let control_line = if let Some(yes) = self.choice {
            super::choice_line(yes, inner.width, accent, input).style(style)
        } else {
            controls
                .colorize_shortcuts(input, self.context(), accent)
                .style(style)
        };
        control_line.render(Rect::new(inner.x, footer_top, inner.width, 1), buf);
        if footer_rows > 1 {
            let text = if let Some(page) = &self.page {
                let end = page.offset.saturating_add(page.rows.len() as u64);
                let start = if end == 0 { 0 } else { page.offset + 1 };
                if inner.width >= 55 && page.kind == IndexedPageKind::Targets {
                    format!("s: {}   {start}–{end} of {}", self.sort.label(), page.total)
                } else if inner.width >= 55 {
                    format!(
                        "Up/Down Scroll   PgUp/PgDn Page   {start}–{end} of {}",
                        page.total
                    )
                } else {
                    format!("Up/Down  {start}–{end} of {}", page.total)
                }
            } else {
                "Review the selected paths before confirming".into()
            };
            text.colorize_shortcuts(input, self.context(), accent)
                .style(style)
                .render(Rect::new(inner.x, footer_top + 1, inner.width, 1), buf);
        }
    }
}

fn row_label(
    kind: IndexedPageKind,
    row: &IndexedReviewRow,
    roots: &[PathBuf],
    glyphs: Glyphs,
) -> String {
    match kind {
        IndexedPageKind::DockerTargets | IndexedPageKind::DockerResults => {
            escape_label(&row.label, glyphs)
        }
        _ => {
            let path = std::path::Path::new(&row.label);
            let root = super::root_for_path(path, roots);
            let relative = super::relative_path(path, root, glyphs);
            if roots.len() > 1
                && let Some(root) = root
            {
                format!(
                    "[{}] {relative}",
                    crate::util::format::display_path(root, glyphs)
                )
            } else {
                relative
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn indexed_review_paths_keep_their_source_identity_without_the_root_prefix() {
        let root = std::path::Path::new("/one/project");
        let mut row = IndexedReviewRow {
            id: EntryId(1),
            label: root.join("src/example.rs").into_os_string(),
            size: Bytes::Unknown,
            detail: None,
            member_count: Some(1),
            sort_entry: None,
        };
        assert!(row.make_relative(root, Some(2)));
        let rendered = row_label(IndexedPageKind::Targets, &row, &[], Glyphs::Utf8);
        assert!(rendered.starts_with("[2:project] "));
        assert!(rendered.ends_with("example.rs"));
        assert!(!rendered.contains("/one/project"));
    }

    fn key(code: KeyCode) -> Event {
        Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }
    fn page(
        review_id: u64,
        request_id: u64,
        revision: u64,
        kind: IndexedPageKind,
        ids: &[u64],
        previous: bool,
        next: bool,
    ) -> IndexedPage {
        IndexedPage {
            review_id,
            request_id,
            revision: Revision(revision),
            kind,
            offset: if previous { 2 } else { 0 },
            total: ids.len() as u64 + if previous { 2 } else { 0 } + if next { 2 } else { 0 },
            rows: ids
                .iter()
                .map(|id| IndexedReviewRow {
                    id: EntryId(*id),
                    label: format!("/disposable/{id}").into(),
                    size: Bytes::Unknown,
                    detail: Some("reviewed".into()),
                    member_count: Some(2),
                    sort_entry: None,
                })
                .collect(),
            has_previous: previous,
            has_next: next,
        }
    }
    fn screen(review: &IndexedCleanupReview) -> String {
        let area = Rect::new(0, 0, 80, 12);
        let mut buffer = Buffer::empty(area);
        review.draw(area, &mut buffer, Style::default(), Glyphs::Utf8);
        buffer.content.iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn indexed_paths_use_their_own_root_and_keep_ambiguous_names_distinct() {
        let roots = vec![PathBuf::from("/first"), PathBuf::from("/second")];
        let row = |path: &str| IndexedReviewRow {
            id: EntryId(1),
            label: path.into(),
            size: Bytes::Known(4096),
            detail: None,
            member_count: Some(1),
            sort_entry: None,
        };
        let first = row_label(
            IndexedPageKind::Targets,
            &row("/first/same.txt"),
            &roots,
            Glyphs::Utf8,
        );
        let second = row_label(
            IndexedPageKind::Targets,
            &row("/second/same.txt"),
            &roots,
            Glyphs::Utf8,
        );
        assert_ne!(first, second);
        assert!(first.contains("first") && second.contains("second"));
        assert!(first.ends_with("same.txt") && second.ends_with("same.txt"));
        assert_eq!(
            row_label(
                IndexedPageKind::Targets,
                &row("/first/same.txt"),
                &roots[..1],
                Glyphs::Utf8
            ),
            "same.txt"
        );
    }

    #[test]
    fn confirmation_keeps_indexed_list_scrollable_and_controls_pinned() {
        let mut review = IndexedCleanupReview::new(
            Revision(7),
            CleanupMode::Permanent,
            Bytes::Known(100),
            None,
            0,
            20,
        )
        .unwrap();
        let ids: Vec<u64> = (1..=20).collect();
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &ids,
                false,
                false,
            ))
            .unwrap();
        review.choice = Some(false);
        let area = Rect::new(0, 0, 80, 12);
        let style = Style::default()
            .fg(ratatui::style::Color::White)
            .bg(ratatui::style::Color::Black);
        let mut first = Buffer::empty(area);
        review.draw(area, &mut first, style, Glyphs::Utf8);
        let row = |buffer: &Buffer, y| {
            (0..area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        let footer = row(&first, area.height - 3);
        assert!(
            footer.contains("[No]") && footer.contains("Enter") && footer.contains("Esc"),
            "{footer}"
        );
        let mut input = Input::new(false);
        let wheel = Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollDown,
            column: 5,
            row: 4,
            modifiers: KeyModifiers::NONE,
        });
        assert!(matches!(
            review.event(&mut input, &wheel),
            IndexedReviewEvent::Redraw
        ));
        for _ in 0..14 {
            assert!(matches!(
                review.event(&mut input, &key(KeyCode::Down)),
                IndexedReviewEvent::Redraw
            ));
        }
        let mut last = Buffer::empty(area);
        review.draw(area, &mut last, style, Glyphs::Utf8);
        assert_eq!(row(&last, area.height - 3), footer);
        let selected_path =
            crate::util::format::display_path(std::path::Path::new("/disposable/16"), Glyphs::Utf8);
        assert!((0..area.height).any(|y| row(&last, y).contains(&selected_path)));
        assert!(review.choice == Some(false));
    }

    #[test]
    fn mixed_review_labels_filesystem_and_standalone_docker_estimates() {
        let mut review = IndexedCleanupReview::new(
            Revision(7),
            CleanupMode::Permanent,
            Bytes::Partial(100),
            None,
            1,
            1,
        )
        .unwrap();
        review.mixed = true;
        review.expected = IndexedPageKind::DockerTargets;
        let object = crate::docker::DockerObject::dangling_test_image("sha256:test");
        let row = IndexedReviewRow::docker(FrozenDockerMark {
            position: 0,
            object: object.object_ref,
            reason: "Unused image".into(),
            candidate: true,
            estimate: Bytes::Unknown,
        });
        review
            .set_page(IndexedPage {
                review_id: review.review_id(),
                request_id: 0,
                revision: Revision(7),
                kind: IndexedPageKind::DockerTargets,
                offset: 0,
                total: 1,
                rows: vec![row],
                has_previous: false,
                has_next: false,
            })
            .unwrap();
        let area = Rect::new(0, 0, 160, 16);
        let mut buffer = Buffer::empty(area);
        review.draw(area, &mut buffer, Style::default(), Glyphs::Utf8);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("Estimated reclaim (last known) 100 B partial"));
        assert!(text.contains("Standalone estimate: unavailable"));
    }

    #[test]
    fn mixed_review_switches_sources_and_keeps_default_no() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 1, 1)
                .unwrap();
        review.mixed = true;
        let id = review.review_id();
        let mut input = Input::new(false);
        review
            .set_page(page(
                id,
                0,
                7,
                IndexedPageKind::Targets,
                &[10],
                false,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Tab)),
            IndexedReviewEvent::Page {
                review_id: id,
                request_id: 1,
                kind: IndexedPageKind::DockerTargets,
                direction: IndexedPageDirection::First,
            }
        );
        review
            .set_page(page(
                id,
                1,
                7,
                IndexedPageKind::DockerTargets,
                &[0],
                false,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(screen(&review).contains("[No]"));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(!screen(&review).contains("[No]"));
    }

    #[test]
    fn confirmation_defaults_to_no_and_waits_for_worker_results() {
        let mut review = IndexedCleanupReview::new(
            Revision(7),
            CleanupMode::Trash,
            Bytes::Known(32),
            None,
            0,
            1,
        )
        .unwrap();
        let mut input = Input::new(false);
        assert_eq!(
            review.initial_request(),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 0,
                kind: IndexedPageKind::Targets,
                direction: IndexedPageDirection::First
            }
        );
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &[10],
                false,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(screen(&review).contains("[No]"));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(!screen(&review).contains("[No]"));
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &key(KeyCode::Char('y')));
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &Event::Paste("TRASH".into()));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Confirm {
                review_id: review.review_id(),
                request_id: 1,
                mode: CleanupMode::Trash
            }
        );
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Esc)),
            IndexedReviewEvent::Wait
        );
        assert!(
            review
                .show_results(review.review_id() ^ 1, 1, None, None)
                .is_err()
        );
        assert!(
            review
                .show_results(review.review_id(), 0, None, None)
                .is_err()
        );
        assert_eq!(
            review
                .show_results(review.review_id(), 1, None, Some("offline".into()))
                .unwrap(),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 2,
                kind: IndexedPageKind::Results,
                direction: IndexedPageDirection::First
            }
        );
        let mut missing_outcome = page(
            review.review_id(),
            2,
            7,
            IndexedPageKind::Results,
            &[10],
            false,
            false,
        );
        missing_outcome.rows[0].detail = None;
        assert!(review.set_page(missing_outcome).is_err());
        review
            .set_page(page(
                review.review_id(),
                2,
                7,
                IndexedPageKind::Results,
                &[10],
                false,
                false,
            ))
            .unwrap();
        assert!(screen(&review).contains("Refresh failed: offline"));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Char('i'))),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 3,
                kind: IndexedPageKind::Names(EntryId(10)),
                direction: IndexedPageDirection::First
            }
        );
    }

    #[test]
    fn pages_are_bounded_revision_pinned_and_reject_late_responses() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 0, 4)
                .unwrap();
        let mut input = Input::new(false);
        assert!(
            review
                .set_page(page(
                    review.review_id() ^ 1,
                    0,
                    7,
                    IndexedPageKind::Targets,
                    &[1],
                    false,
                    false
                ))
                .is_err()
        );
        assert!(
            review
                .set_page(page(
                    review.review_id(),
                    0,
                    8,
                    IndexedPageKind::Targets,
                    &[1],
                    false,
                    false
                ))
                .is_err()
        );
        let oversized: Vec<_> = (0..129).collect();
        assert!(
            review
                .set_page(page(
                    review.review_id(),
                    0,
                    7,
                    IndexedPageKind::Targets,
                    &oversized,
                    false,
                    false
                ))
                .is_err()
        );
        let mut hidden_targets = page(
            review.review_id(),
            0,
            7,
            IndexedPageKind::Targets,
            &[10, 20],
            false,
            true,
        );
        hidden_targets.has_next = false;
        assert!(review.set_page(hidden_targets).is_err());
        assert!(
            review
                .set_page(page(
                    review.review_id(),
                    0,
                    7,
                    IndexedPageKind::Targets,
                    &[],
                    false,
                    true
                ))
                .is_err()
        );
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &[10, 20],
                false,
                true,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::PageDown)),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 1,
                kind: IndexedPageKind::Targets,
                direction: IndexedPageDirection::After(EntryId(20))
            }
        );
        assert!(
            review
                .set_page(page(
                    review.review_id(),
                    0,
                    7,
                    IndexedPageKind::Targets,
                    &[30],
                    true,
                    false
                ))
                .is_err()
        );
        assert!(
            review
                .set_page(page(
                    review.review_id(),
                    1,
                    7,
                    IndexedPageKind::Targets,
                    &[40, 30],
                    true,
                    false
                ))
                .is_err()
        );
        review
            .set_page(page(
                review.review_id(),
                1,
                7,
                IndexedPageKind::Targets,
                &[30, 40],
                true,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::PageUp)),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 2,
                kind: IndexedPageKind::Targets,
                direction: IndexedPageDirection::Before(EntryId(30))
            }
        );
        assert!(
            review
                .fail_page(review.review_id(), 1, "late".into())
                .is_err()
        );
        review
            .set_page(page(
                review.review_id(),
                2,
                7,
                IndexedPageKind::Targets,
                &[10, 20],
                false,
                true,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Char('i'))),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 3,
                kind: IndexedPageKind::Members(EntryId(10)),
                direction: IndexedPageDirection::First
            }
        );
        review
            .set_page(page(
                review.review_id(),
                3,
                7,
                IndexedPageKind::Members(EntryId(10)),
                &[10, 11],
                false,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Backspace)),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 4,
                kind: IndexedPageKind::Targets,
                direction: IndexedPageDirection::First
            }
        );
        review
            .fail_page(review.review_id(), 4, "page unavailable".into())
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Esc)),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 5,
                kind: IndexedPageKind::Targets,
                direction: IndexedPageDirection::First
            }
        );
        review
            .set_page(page(
                review.review_id(),
                5,
                7,
                IndexedPageKind::Targets,
                &[10, 20],
                false,
                true,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(screen(&review).contains("Review failed; reopen"));
    }

    #[test]
    fn mixed_docker_or_unverified_root_cannot_confirm() {
        for (blocked, docker) in [(None, 2), (Some("source is remote".to_owned()), 0)] {
            let mut review = IndexedCleanupReview::new(
                Revision(7),
                CleanupMode::Trash,
                Bytes::Unknown,
                blocked,
                docker,
                1,
            )
            .unwrap();
            let mut input = Input::new(false);
            review
                .set_page(page(
                    review.review_id(),
                    0,
                    7,
                    IndexedPageKind::Targets,
                    &[10],
                    false,
                    false,
                ))
                .unwrap();
            assert_eq!(
                review.event(&mut input, &key(KeyCode::Enter)),
                IndexedReviewEvent::Redraw
            );
            assert!(screen(&review).contains("not executable"));
            assert_eq!(review.context(), Context::IndexedCleanupReview);
        }
    }

    #[test]
    fn mode_change_requires_matching_worker_acknowledgement() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Known(1), None, 0, 1)
                .unwrap();
        let mut input = Input::new(false);
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &[10],
                false,
                false,
            ))
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Char('p'))),
            IndexedReviewEvent::Mode {
                review_id: review.review_id(),
                request_id: 1,
                mode: CleanupMode::Permanent
            }
        );
        assert!(
            review
                .set_mode(review.review_id(), 1, CleanupMode::Trash, Bytes::Known(1))
                .is_err()
        );
        assert!(
            review
                .set_mode(
                    review.review_id(),
                    0,
                    CleanupMode::Permanent,
                    Bytes::Known(1)
                )
                .is_err()
        );
        review
            .set_mode(
                review.review_id(),
                1,
                CleanupMode::Permanent,
                Bytes::Known(1),
            )
            .unwrap();
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &key(KeyCode::Char('y')));
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &Event::Paste("DELETE PERMANENTLY".into()));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Confirm {
                review_id: review.review_id(),
                request_id: 2,
                mode: CleanupMode::Permanent
            }
        );
    }

    #[test]
    fn revision_change_closes_confirmation_and_blocks_execution() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Known(1), None, 0, 1)
                .unwrap();
        let mut input = Input::new(false);
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &[10],
                false,
                false,
            ))
            .unwrap();
        review.event(&mut input, &key(KeyCode::Enter));
        assert_eq!(review.context(), Context::CleanupConfirm);
        assert!(review.invalidate_revision(Revision(8)));
        input.clear();
        assert_eq!(review.context(), Context::IndexedCleanupReview);
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(screen(&review).contains("Indexed revision changed"));
        assert!(
            review
                .show_results(review.review_id(), 0, None, None)
                .is_err()
        );
    }

    #[test]
    fn wrong_phrase_and_initial_page_failure_do_not_confirm() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 0, 1)
                .unwrap();
        let mut input = Input::new(false);
        review
            .fail_page(review.review_id(), 0, "unavailable".into())
            .unwrap();
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Esc)),
            IndexedReviewEvent::Close
        );

        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 0, 1)
                .unwrap();
        review
            .set_page(page(
                review.review_id(),
                0,
                7,
                IndexedPageKind::Targets,
                &[10],
                false,
                false,
            ))
            .unwrap();
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &key(KeyCode::Char('y')));
        review.event(&mut input, &key(KeyCode::Enter));
        review.event(&mut input, &Event::Paste("not the phrase".into()));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Enter)),
            IndexedReviewEvent::Redraw
        );
        assert!(screen(&review).contains("does not match"));
        assert!(
            review
                .show_results(review.review_id(), 0, None, None)
                .is_err()
        );
    }

    #[test]
    fn long_selected_labels_can_be_scrolled_without_changing_the_target() {
        let mut review =
            IndexedCleanupReview::new(Revision(7), CleanupMode::Trash, Bytes::Unknown, None, 0, 1)
                .unwrap();
        let mut input = Input::new(false);
        let mut first = page(
            review.review_id(),
            0,
            7,
            IndexedPageKind::Targets,
            &[10],
            false,
            false,
        );
        first.rows[0].label = "long-filename-ending-XYZ".into();
        review.set_page(first).unwrap();
        let area = Rect::new(0, 0, 12, 8);
        for _ in 0..21 {
            review.event(&mut input, &key(KeyCode::Right));
        }
        let mut buffer = Buffer::empty(area);
        review.draw(area, &mut buffer, Style::default(), Glyphs::Utf8);
        let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("XYZ"));
        assert_eq!(
            review.event(&mut input, &key(KeyCode::Char('i'))),
            IndexedReviewEvent::Page {
                review_id: review.review_id(),
                request_id: 1,
                kind: IndexedPageKind::Members(EntryId(10)),
                direction: IndexedPageDirection::First,
            }
        );
    }
}
#[cfg(all(test, windows))]
#[test]
fn indexed_filesystem_paths_use_native_display_format() {
    let row = IndexedReviewRow {
        id: crate::snapshot::EntryId(1),
        label: r"\\?\UNC\server\share\folder\file.txt".into(),
        size: Bytes::Unknown,
        detail: None,
        member_count: None,
        sort_entry: None,
    };
    assert_eq!(
        row_label(IndexedPageKind::Targets, &row, &[], Glyphs::Utf8),
        r"\\server\share\folder\file.txt"
    );
}
