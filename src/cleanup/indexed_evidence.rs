//! A bounded, disk-backed copy of one revision's indexed review evidence.
//!
//! Execution requires explicit confirmation, local provenance, and revalidation.
use crate::{
    api::{Client, SelectionInventoryRequest, SelectionPageRequest, SelectionSession},
    index::{
        Revision,
        selection::{
            InventoryEntry, InventoryPage, SelectionMark, SelectionMember, SelectionPage,
            SelectionResult,
        },
    },
    snapshot::{ByteMetric, Bytes, Coverage, Entry, EntryId, EntryKind, ObjectId},
    util::sort::{SortOrder, SortableEntry},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::CleanupMode;

/// Root evidence captured by the host for a source it knows was scanned on
/// this machine. A loopback address alone does not establish local provenance.
#[derive(Clone)]
pub struct NativeCleanupRoot {
    path: PathBuf,
    resolved: PathBuf,
    object: ObjectId,
    created: Option<std::time::SystemTime>,
}

impl NativeCleanupRoot {
    /// Call only for a source whose native origin is tracked by the host.
    pub fn capture(path: &Path) -> io::Result<Self> {
        if !path.is_absolute() || super::filesystem::is_reparse(path)? {
            return Err(error("local cleanup root is not a native directory"));
        }
        let (observed, issues) = crate::scan::observe_file(path)?;
        if observed.kind != EntryKind::Directory || !issues.is_empty() {
            return Err(error("local cleanup root could not be verified"));
        }
        let object = observed
            .object
            .ok_or_else(|| error("local cleanup root identity is unavailable"))?;
        Ok(Self {
            path: path.to_owned(),
            resolved: fs::canonicalize(path)?,
            object,
            created: observed.created_at,
        })
    }

    /// Check that a frozen indexed source still describes this captured root.
    pub fn matches_indexed(&self, root: &Entry) -> bool {
        self.path == root.path
            && Some(self.object) == root.object
            && self.created == root.created_at
            && root.parent.is_none()
            && root.kind == EntryKind::Directory
            && !root.stale
    }
}

const PAGE_LIMIT: usize = 512;
const MAX_REASONS_PER_PATH: usize = 32;
pub(crate) const MAX_REASON_BYTES: usize = 1024;

/// One displayable filesystem name in the frozen indexed review.
#[derive(Debug, Clone)]
pub(crate) struct IndexedReviewEntry {
    pub item: InventoryEntry,
    pub selected: usize,
}

impl SortableEntry for IndexedReviewEntry {
    fn sort_path(&self) -> &Path {
        &self.item.indexed.entry.path
    }
    fn sort_size(&self, metric: ByteMetric) -> Bytes {
        self.item.indexed.entry.observed_bytes.get(metric)
    }
    fn sort_modified(&self) -> Option<std::time::SystemTime> {
        self.item.indexed.entry.modified_at
    }
    fn sort_created(&self) -> Option<std::time::SystemTime> {
        self.item.indexed.entry.created_at
    }
    fn sort_selected(&self) -> Option<usize> {
        Some(self.selected)
    }
}

fn review_displayable(item: &InventoryEntry) -> bool {
    let entry = &item.indexed.entry;
    entry.kind != EntryKind::Directory
        || (entry.descendants.files == 0 && entry.descendants.directories == 0)
}

/// One path and its original selection reasons for a bounded append.
#[derive(Debug, Clone)]
pub struct IndexedMarkWithReasons {
    pub mark: SelectionMark,
    pub reasons: Vec<String>,
}

/// Disk-backed union of marks from paged sources at one root and revision.
///
/// Distinct names of the same object stay distinct; a repeated name with
/// conflicting identity fails the whole batch.
pub struct IndexedMarks {
    connection: Connection,
    _file: tempfile::TempPath,
    count: u64,
    root: PathBuf,
    watermark: Revision,
}

impl IndexedMarks {
    pub fn new(directory: &Path, root: &Path, watermark: Revision) -> io::Result<Self> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(error("selection root must be absolute"));
        }
        let file = tempfile::Builder::new()
            .prefix("zdirstat-marks-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(database)?;
        connection.execute_batch(
            "CREATE TABLE marks (position INTEGER PRIMARY KEY, path BLOB UNIQUE NOT NULL, data BLOB NOT NULL, review_order INTEGER);
             CREATE TABLE type_entries (id BLOB PRIMARY KEY, path BLOB UNIQUE NOT NULL);
             CREATE TABLE mark_reasons (path BLOB NOT NULL, reason TEXT NOT NULL, PRIMARY KEY(path, reason));",
        ).map_err(database)?;
        Ok(Self {
            connection,
            _file: file,
            count: 0,
            root: root.to_owned(),
            watermark,
        })
    }

    pub fn len(&self) -> u64 {
        self.count
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn watermark(&self) -> Revision {
        self.watermark
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Add a page returned by the pinned type-members endpoint.
    pub fn append_type_members(
        &mut self,
        root: &Path,
        page: &crate::api::TypeMembers,
    ) -> io::Result<()> {
        if page.entries.len() > PAGE_LIMIT {
            return Err(error("mark page exceeds the limit"));
        }
        self.append_type_inner(root, page, None)
    }

    /// Preserve the reason shared by one bounded Types page.
    pub fn append_type_members_with_reason(
        &mut self,
        root: &Path,
        page: &crate::api::TypeMembers,
        reason: &str,
    ) -> io::Result<()> {
        if reason.is_empty() || reason.len() > MAX_REASON_BYTES || page.entries.len() > PAGE_LIMIT {
            return Err(error("invalid Types reason page"));
        }
        let reasons = vec![vec![reason.to_owned()]; page.entries.len()];
        self.append_type_members_with_reasons(root, page, &reasons)
    }

    /// Add per-member reasons while retaining Types ID/path validation.
    pub fn append_type_members_with_reasons(
        &mut self,
        root: &Path,
        page: &crate::api::TypeMembers,
        reasons: &[Vec<String>],
    ) -> io::Result<()> {
        if page.entries.len() > PAGE_LIMIT || reasons.len() != page.entries.len() {
            return Err(error("invalid Types reason page"));
        }
        if reasons.iter().any(|items| {
            items.len() > MAX_REASONS_PER_PATH
                || items
                    .iter()
                    .any(|reason| reason.is_empty() || reason.len() > MAX_REASON_BYTES)
        }) {
            return Err(error("invalid selection reasons"));
        }
        self.append_type_inner(root, page, Some(reasons))
    }

    fn append_type_inner(
        &mut self,
        root: &Path,
        page: &crate::api::TypeMembers,
        reasons: Option<&[Vec<String>]>,
    ) -> io::Result<()> {
        let marks: Vec<_> = page
            .entries
            .iter()
            .map(|member| {
                let entry = &member.indexed.entry;
                SelectionMark {
                    path: entry.path.clone(),
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }
            })
            .collect();
        let ids: Vec<_> = page
            .entries
            .iter()
            .map(|member| member.indexed.entry.id)
            .collect();
        self.append_inner(root, page.watermark, &marks, Some(&ids), reasons)
    }

    /// Add one bounded source page atomically.
    pub fn append(
        &mut self,
        root: &Path,
        watermark: Revision,
        marks: &[SelectionMark],
    ) -> io::Result<()> {
        self.append_inner(root, watermark, marks, None, None)
    }

    /// Add bounded marks and preserve all supplied reasons atomically. Each
    /// entry accepts at most 32 reasons, and each path at most 32 distinct
    /// reasons, each of at most 1024 bytes.
    pub fn append_with_reasons(
        &mut self,
        root: &Path,
        watermark: Revision,
        entries: &[IndexedMarkWithReasons],
    ) -> io::Result<()> {
        if entries.len() > PAGE_LIMIT {
            return Err(error("mark page exceeds the limit"));
        }
        if entries.iter().any(|entry| {
            entry.reasons.len() > MAX_REASONS_PER_PATH
                || entry
                    .reasons
                    .iter()
                    .any(|reason| reason.is_empty() || reason.len() > MAX_REASON_BYTES)
        }) {
            return Err(error("invalid selection reasons"));
        }
        let marks: Vec<_> = entries.iter().map(|entry| entry.mark.clone()).collect();
        let reasons: Vec<_> = entries.iter().map(|entry| entry.reasons.clone()).collect();
        self.append_inner(root, watermark, &marks, None, Some(&reasons))
    }

    /// Read all bounded, deduplicated reasons for one native path.
    pub fn reasons(&self, path: &Path) -> io::Result<Vec<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT reason FROM mark_reasons WHERE path = ?1 ORDER BY reason")
            .map_err(database)?;
        let rows = statement
            .query_map([crate::index::native_path_key(path)], |row| row.get(0))
            .map_err(database)?;
        rows.map(|row| row.map_err(database)).collect()
    }

    /// Preserve the original user selection order when marks cross source scopes.
    pub(crate) fn set_review_order(&mut self, path: &Path, order: usize) -> io::Result<()> {
        let order = i64::try_from(order).map_err(|_| error("selection order overflow"))?;
        let changed = self.connection.execute(
            "UPDATE marks SET review_order = CASE WHEN review_order IS NULL OR review_order > ?2 THEN ?2 ELSE review_order END WHERE path = ?1",
            params![crate::index::native_path_key(path), order],
        ).map_err(database)?;
        if changed != 1 {
            return Err(error("selection mark is unavailable"));
        }
        Ok(())
    }

    pub(crate) fn review_order(&self, path: &Path) -> io::Result<Option<usize>> {
        let order: Option<Option<i64>> = self
            .connection
            .query_row(
                "SELECT review_order FROM marks WHERE path = ?1",
                [crate::index::native_path_key(path)],
                |row| row.get(0),
            )
            .optional()
            .map_err(database)?;
        order
            .flatten()
            .map(|value| usize::try_from(value).map_err(|_| error("invalid selection order")))
            .transpose()
    }

    fn append_inner(
        &mut self,
        root: &Path,
        watermark: Revision,
        marks: &[SelectionMark],
        ids: Option<&[EntryId]>,
        reasons: Option<&[Vec<String>]>,
    ) -> io::Result<()> {
        if root != self.root || watermark != self.watermark {
            return Err(error("mark page has a different root or revision"));
        }
        if marks.len() > PAGE_LIMIT {
            return Err(error("mark page exceeds the limit"));
        }
        let transaction = self.connection.transaction().map_err(database)?;
        let mut count = self.count;
        for (index, mark) in marks.iter().enumerate() {
            if !mark.path.starts_with(root)
                || mark.path == root
                || mark
                    .path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(error("mark is outside the selection root"));
            }
            let path = crate::index::native_path_key(&mark.path);
            if let Some(ids) = ids {
                let id = key(ids[index]);
                let previous_path: Option<Vec<u8>> = transaction
                    .query_row(
                        "SELECT path FROM type_entries WHERE id = ?1",
                        [id.as_slice()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(database)?;
                let previous_id: Option<Vec<u8>> = transaction
                    .query_row(
                        "SELECT id FROM type_entries WHERE path = ?1",
                        [&path],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(database)?;
                if previous_path
                    .as_ref()
                    .is_some_and(|previous| *previous != path)
                    || previous_id
                        .as_deref()
                        .is_some_and(|previous| previous != id)
                {
                    return Err(error("type member ID and path are inconsistent"));
                }
                transaction
                    .execute(
                        "INSERT OR IGNORE INTO type_entries(id, path) VALUES (?1, ?2)",
                        params![id.as_slice(), &path],
                    )
                    .map_err(database)?;
            }
            let previous: Option<Vec<u8>> = transaction
                .query_row("SELECT data FROM marks WHERE path = ?1", [&path], |row| {
                    row.get(0)
                })
                .optional()
                .map_err(database)?;
            if let Some(previous) = previous {
                let previous: SelectionMark = decode(&previous)?;
                if previous.path != mark.path
                    || previous.object != mark.object
                    || previous.kind != mark.kind
                    || previous.created != mark.created
                {
                    return Err(error("duplicate path has conflicting identity"));
                }
            } else {
                if count >= i64::MAX as u64 {
                    return Err(error("too many selection marks"));
                }
                let position = count as i64;
                transaction
                    .execute(
                        "INSERT INTO marks(position, path, data) VALUES (?1, ?2, ?3)",
                        params![position, path, encode(mark)?],
                    )
                    .map_err(database)?;
                count = count
                    .checked_add(1)
                    .ok_or_else(|| error("too many selection marks"))?;
            }
            if let Some(reasons) = reasons
                && !reasons[index].is_empty()
            {
                for reason in &reasons[index] {
                    if reason.is_empty() || reason.len() > MAX_REASON_BYTES {
                        return Err(error("invalid selection reason"));
                    }
                    transaction
                        .execute(
                            "INSERT OR IGNORE INTO mark_reasons(path, reason) VALUES (?1, ?2)",
                            params![&path, reason],
                        )
                        .map_err(database)?;
                }
                let reason_count: i64 = transaction
                    .query_row(
                        "SELECT count(*) FROM mark_reasons WHERE path = ?1",
                        [&path],
                        |row| row.get(0),
                    )
                    .map_err(database)?;
                if reason_count as usize > MAX_REASONS_PER_PATH {
                    return Err(error("too many selection reasons"));
                }
            }
        }
        transaction.commit().map_err(database)?;
        self.count = count;
        Ok(())
    }

    /// Page the unique marks in insertion order for `selection_append`.
    pub fn page(&self, offset: u64, limit: u32) -> io::Result<Vec<SelectionMark>> {
        if offset > self.count
            || offset > i64::MAX as u64
            || limit == 0
            || limit as usize > PAGE_LIMIT
        {
            return Err(error("invalid mark page"));
        }
        let mut statement = self
            .connection
            .prepare("SELECT data FROM marks WHERE position >= ?1 ORDER BY position LIMIT ?2")
            .map_err(database)?;
        let rows = statement
            .query_map(params![offset as i64, limit], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .map_err(database)?;
        rows.map(|row| decode(&row.map_err(database)?)).collect()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IndexedEvidenceError {
    #[error(transparent)]
    Api(#[from] crate::api::Error),
    #[error(transparent)]
    Store(#[from] io::Error),
}

/// A frozen review. A host supplies root evidence only for a source whose
/// native provenance it tracks independently from the indexed connection.
pub struct IndexedReview {
    evidence: IndexedEvidence,
    mode: CleanupMode,
    local_root: Option<Entry>,
    resolved_root: Option<PathBuf>,
}

impl IndexedReview {
    pub fn new(
        evidence: IndexedEvidence,
        current: Revision,
        local: Option<&NativeCleanupRoot>,
    ) -> io::Result<Self> {
        evidence.require_revision(current)?;
        let local_root = local.and_then(|local| {
            let indexed = evidence.root.as_ref()?;
            local.matches_indexed(indexed).then(|| indexed.clone())
        });
        let resolved_root = local_root
            .as_ref()
            .and_then(|_| local.map(|root| root.resolved.clone()));
        Ok(Self {
            evidence,
            mode: CleanupMode::Trash,
            local_root,
            resolved_root,
        })
    }

    pub fn evidence(&self) -> &IndexedEvidence {
        &self.evidence
    }
    pub(crate) fn source_root(&self) -> Option<&Path> {
        self.evidence.root.as_ref().map(|root| root.path.as_path())
    }
    pub(super) fn resolved_root(&self) -> Option<&Path> {
        self.resolved_root.as_deref()
    }
    pub(super) fn same_source(&self, other: &Self) -> bool {
        match (&self.evidence.source, &other.evidence.source) {
            (Some((left, _)), Some((right, _))) => left.same_source(right),
            (None, None) => true,
            _ => false,
        }
    }
    pub(super) fn accept_validated(self) -> ConfirmedIndexedReview {
        ConfirmedIndexedReview(self)
    }
    pub fn into_evidence(self) -> IndexedEvidence {
        self.evidence
    }
    pub fn mode(&self) -> CleanupMode {
        self.mode
    }
    pub fn with_mode(mut self, mode: CleanupMode) -> Self {
        self.mode = mode;
        self
    }
    pub fn blocked_reason(&self) -> Option<&'static str> {
        if self.local_root.is_none() {
            Some("filesystem execution requires a locally scanned root")
        } else if self.evidence.source.is_none() {
            Some("filesystem execution requires an active indexed session")
        } else {
            None
        }
    }

    /// Estimate allocated bytes reclaimable by the complete selected union.
    ///
    /// This performs filesystem I/O and should run on the review worker. Hard
    /// links are counted once, and only when every observed link is selected.
    pub fn reclaim_estimate(&self) -> io::Result<Bytes> {
        self.reclaim_estimate_cancellable(&|| false)
    }

    pub fn reclaim_estimate_cancellable(&self, cancelled: &impl Fn() -> bool) -> io::Result<Bytes> {
        self.revalidate_cancellable(self.evidence.watermark(), cancelled)?;
        let root = self
            .local_root
            .as_ref()
            .ok_or_else(|| error("local root is unavailable"))?;
        let connection = &self.evidence.connection;
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS reclaim_objects (object BLOB PRIMARY KEY, evidence BLOB NOT NULL);\
             SAVEPOINT reclaim_estimate; DELETE FROM reclaim_objects;",
        ).map_err(database)?;
        let result = (|| {
            let mut after = None;
            loop {
                check_cancelled(cancelled)?;
                let page = self.evidence.inventory_page(after, PAGE_LIMIT as u32)?;
                if page.is_empty() {
                    break;
                }
                for member in &page {
                    check_cancelled(cancelled)?;
                    let entry = &member.indexed.entry;
                    let links = super::filesystem::verify_review_member(root, entry, true)
                        .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
                    let links = if entry.kind == EntryKind::Directory {
                        Some(1)
                    } else {
                        links
                    };
                    let object = encode(
                        &entry
                            .object
                            .ok_or_else(|| error("object identity is unavailable"))?,
                    )?;
                    let previous: Option<Vec<u8>> = connection
                        .query_row(
                            "SELECT evidence FROM reclaim_objects WHERE object = ?1",
                            [&object],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(database)?;
                    let mut record: ReclaimObject = previous
                        .as_deref()
                        .map(decode)
                        .transpose()?
                        .unwrap_or(ReclaimObject {
                            links,
                            allocated: entry.observed_bytes.allocated,
                            selected: 0,
                            inconsistent: false,
                        });
                    record.inconsistent |=
                        record.links != links || record.allocated != entry.observed_bytes.allocated;
                    record.selected = record
                        .selected
                        .checked_add(1)
                        .ok_or_else(|| error("too many selected links"))?;
                    connection.execute(
                        "INSERT OR REPLACE INTO reclaim_objects(object, evidence) VALUES (?1, ?2)",
                        params![object, encode(&record)?],
                    ).map_err(database)?;
                }
                after = page.last().map(|member| member.indexed.entry.id);
            }
            let mut statement = connection
                .prepare("SELECT evidence FROM reclaim_objects")
                .map_err(database)?;
            let mut rows = statement.query([]).map_err(database)?;
            let mut total = 0u64;
            let mut incomplete = false;
            while let Some(row) = rows.next().map_err(database)? {
                check_cancelled(cancelled)?;
                let value: Vec<u8> = row.get(0).map_err(database)?;
                let object: ReclaimObject = decode(&value)?;
                if object.inconsistent {
                    incomplete = true;
                    continue;
                }
                match (object.links, object.allocated) {
                    (Some(links), Bytes::Known(bytes)) if links == object.selected => {
                        incomplete |= total.checked_add(bytes).is_none();
                        total = total.saturating_add(bytes);
                    }
                    (Some(links), _) if links > object.selected => {}
                    _ => incomplete = true,
                }
            }
            Ok(if incomplete {
                Bytes::Partial(total)
            } else {
                Bytes::Known(total)
            })
        })();
        let finish = if result.is_ok() {
            "RELEASE reclaim_estimate"
        } else {
            "ROLLBACK TO reclaim_estimate; RELEASE reclaim_estimate"
        };
        connection.execute_batch(finish).map_err(database)?;
        result
    }

    /// Revalidate the frozen manifest without materializing the selected union.
    pub fn revalidate(&self, current: Revision) -> io::Result<()> {
        self.revalidate_cancellable(current, &|| false)
    }

    pub fn revalidate_cancellable(
        &self,
        current: Revision,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        check_cancelled(cancelled)?;
        self.evidence.require_revision(current)?;
        let root = self
            .local_root
            .as_ref()
            .ok_or_else(|| error("filesystem execution requires a locally scanned root"))?;
        let resolved = self
            .resolved_root
            .as_ref()
            .ok_or_else(|| error("local root was not resolved"))?;
        super::filesystem::verify_review_root(root, resolved)
            .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
        let mut offset = 0;
        loop {
            check_cancelled(cancelled)?;
            let marks = self.evidence.marks_page(offset, PAGE_LIMIT as u32)?;
            if marks.is_empty() {
                break;
            }
            for mark in &marks {
                for ancestor in mark.ancestry.iter().skip(1) {
                    check_cancelled(cancelled)?;
                    super::filesystem::verify_review_member(root, &ancestor.entry, false)
                        .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
                }
            }
            offset += marks.len() as u64;
        }
        let mut after = None;
        loop {
            check_cancelled(cancelled)?;
            let members = self.evidence.inventory_page(after, PAGE_LIMIT as u32)?;
            if members.is_empty() {
                break;
            }
            for member in &members {
                check_cancelled(cancelled)?;
                let entry = &member.indexed.entry;
                super::filesystem::verify_review_member(root, entry, true)
                    .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
                if entry.kind == EntryKind::Directory {
                    for child in fs::read_dir(&entry.path)? {
                        check_cancelled(cancelled)?;
                        let child = child?.path();
                        let exists: bool = self.evidence.connection.query_row(
                            "SELECT EXISTS(SELECT 1 FROM members WHERE path = ?1 AND owner = ?2)",
                            params![crate::index::native_path_key(&child), key(member.owner).as_slice()],
                            |row| row.get(0),
                        ).map_err(database)?;
                        if !exists {
                            return Err(error("directory contains an unreviewed member"));
                        }
                    }
                }
            }
            after = members.last().map(|member| member.indexed.entry.id);
        }
        check_cancelled(cancelled)?;
        super::filesystem::verify_review_root(root, resolved)
            .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
        Ok(())
    }

    /// A blank response preserves the review and leaves the default action as No.
    pub fn confirm(self, response: &str) -> Result<ConfirmedIndexedReview, Box<Self>> {
        self.confirm_cancellable(response, &|| false)
    }

    pub fn confirm_cancellable(
        self,
        response: &str,
        cancelled: &impl Fn() -> bool,
    ) -> Result<ConfirmedIndexedReview, Box<Self>> {
        let accepted = self.blocked_reason().is_none()
            && response == self.mode.confirmation()
            && self
                .revalidate_cancellable(self.evidence.watermark(), cancelled)
                .is_ok();
        super::instrumentation::confirmation(self.mode, accepted, response.is_empty());
        if accepted {
            Ok(ConfirmedIndexedReview(self))
        } else {
            Err(Box::new(self))
        }
    }
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "cleanup review cancelled",
        ))
    } else {
        Ok(())
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ReclaimObject {
    links: Option<u64>,
    allocated: Bytes,
    selected: u64,
    inconsistent: bool,
}

/// Confirmation is tied to the frozen plan and the selected cleanup mode.
pub struct ConfirmedIndexedReview(IndexedReview);

impl ConfirmedIndexedReview {
    pub fn mode(&self) -> CleanupMode {
        self.0.mode
    }
    pub fn evidence(&self) -> &IndexedEvidence {
        &self.0.evidence
    }
    pub fn revalidate(&self, current: Revision) -> io::Result<()> {
        self.0.revalidate(current)
    }
    pub(super) fn revalidate_cancellable(
        &self,
        current: Revision,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        self.0.revalidate_cancellable(current, cancelled)
    }
}

fn error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn database(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}
fn encode<T: serde::Serialize>(value: &T) -> io::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(io::Error::other)
}
fn decode<T: serde::de::DeserializeOwned>(value: &[u8]) -> io::Result<T> {
    serde_json::from_slice(value).map_err(io::Error::other)
}
fn key(id: EntryId) -> [u8; 8] {
    id.0.to_be_bytes()
}

/// Builds a private, disk-backed review inventory using sequential bounded pages.
pub struct IndexedEvidence {
    pub(super) connection: Connection,
    _file: tempfile::TempPath,
    watermark: Revision,
    summary: SelectionResult,
    marks: u64,
    expected_marks: u64,
    inventory_cursor: Option<EntryId>,
    pub(super) root: Option<Entry>,
    source: Option<(Client, SelectionSession)>,
    marks_complete: bool,
    inventory_complete: bool,
}

impl IndexedEvidence {
    /// Load a staged inventory while allowing cancellation of an in-flight
    /// request. On cancellation or load failure, this closes the session
    /// before returning; on success the caller retains session ownership.
    /// The owning worker must not abort this future before cleanup finishes.
    pub async fn from_session_cancellable(
        directory: &Path,
        client: &Client,
        session: &SelectionSession,
        summary: &SelectionResult,
        cancelled: impl std::future::Future<Output = ()>,
    ) -> Result<Option<Self>, IndexedEvidenceError> {
        tokio::pin!(cancelled);
        let loaded = tokio::select! {
            biased;
            _ = &mut cancelled => None,
            result = Self::from_session(directory, client, session, summary) => Some(result),
        };
        if matches!(loaded, Some(Ok(_))) {
            return loaded.expect("checked above").map(Some);
        }
        let closed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.selection_close(session),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "selection close timed out"))??;
        if !closed {
            return Err(io::Error::other("selection close was not confirmed").into());
        }
        match loaded {
            Some(Err(error)) => Err(error),
            None => Ok(None),
            Some(Ok(_)) => unreachable!(),
        }
    }

    /// Consume the staged session's complete inventory. The caller owns the
    /// session and must close it after this operation succeeds or fails.
    pub async fn from_session(
        directory: &Path,
        client: &Client,
        session: &SelectionSession,
        summary: &SelectionResult,
    ) -> Result<Self, IndexedEvidenceError> {
        let mut evidence = Self::new(directory, summary)?;
        let mut offset = 0;
        loop {
            let page = client
                .selection_page(&SelectionPageRequest {
                    session: session.session.clone(),
                    offset,
                    limit: PAGE_LIMIT as u32,
                })
                .await?;
            evidence.append_marks(offset, &page)?;
            match page.next {
                Some(next) => offset = next,
                None => break,
            }
        }
        let mut after = None;
        loop {
            let page = client
                .selection_inventory(&SelectionInventoryRequest {
                    session: session.session.clone(),
                    after,
                    limit: PAGE_LIMIT as u32,
                })
                .await?;
            evidence.append_inventory(after, &page)?;
            match page.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
        evidence.source = Some((client.clone(), session.clone()));
        Ok(evidence)
    }

    /// The summary must be the final result of the same staged selection.
    pub fn new(directory: &Path, result: &SelectionResult) -> io::Result<Self> {
        if !result.identities_resolved
            || result.unresolved != 0
            || result.marks == 0
            || result
                .files
                .checked_add(result.directories)
                .and_then(|n| n.checked_add(result.other))
                != Some(result.marks)
        {
            return Err(error("selection identities are unresolved"));
        }
        let file = tempfile::Builder::new()
            .prefix("zdirstat-review-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(database)?;
        connection.execute_batch(
            "CREATE TABLE marks (position INTEGER PRIMARY KEY, id BLOB UNIQUE NOT NULL, data BLOB NOT NULL);
             CREATE TABLE members (id BLOB PRIMARY KEY, owner BLOB NOT NULL, path BLOB UNIQUE NOT NULL, depth INTEGER NOT NULL, data BLOB NOT NULL, review_visible INTEGER NOT NULL);
             CREATE INDEX members_owner ON members(owner, id);
             CREATE INDEX members_depth ON members(owner, depth DESC, id);
             CREATE TABLE results (id BLOB PRIMARY KEY, data BLOB NOT NULL, outcome BLOB);
             CREATE TABLE result_names (owner BLOB NOT NULL, id BLOB NOT NULL, data BLOB NOT NULL, state INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(owner, id));",
        ).map_err(database)?;
        Ok(Self {
            connection,
            _file: file,
            watermark: result.watermark,
            summary: result.clone(),
            marks: 0,
            expected_marks: result.marks,
            inventory_cursor: None,
            root: None,
            source: None,
            marks_complete: false,
            inventory_complete: false,
        })
    }

    pub fn watermark(&self) -> Revision {
        self.watermark
    }

    /// Indexed byte totals describe observed usage, not guaranteed reclaim.
    pub fn summary(&self) -> &SelectionResult {
        &self.summary
    }

    /// Append the next selection page. Any rejected page leaves the store unchanged.
    pub fn append_marks(&mut self, offset: u64, page: &SelectionPage) -> io::Result<()> {
        if self.marks_complete
            || offset != self.marks
            || page.watermark != self.watermark
            || !page.identities_resolved
            || page.members.is_empty()
            || page.members.len() > PAGE_LIMIT
        {
            return Err(error("invalid or stale selection page"));
        }
        let end = offset
            .checked_add(page.members.len() as u64)
            .filter(|end| *end <= self.expected_marks && *end <= i64::MAX as u64)
            .ok_or_else(|| error("selection page exceeds expected count"))?;
        if page.next != (end < self.expected_marks).then_some(end) {
            return Err(error("inconsistent selection cursor"));
        }
        let transaction = self.connection.transaction().map_err(database)?;
        let mut root = self.root.clone();
        for (position, member) in page.members.iter().enumerate() {
            let indexed = member
                .indexed
                .as_ref()
                .ok_or_else(|| error("selection mark is unresolved"))?;
            let entry = &indexed.entry;
            if member.mark.path != entry.path
                || member.mark.object.is_none()
                || member.mark.object != entry.object
                || member.mark.kind != entry.kind
                || member.mark.created != entry.created_at
                || entry.stale
                || entry.coverage != Coverage::Complete
                || member
                    .ancestry
                    .first()
                    .is_none_or(|row| row.entry != *entry)
            {
                return Err(error("selection mark identity changed"));
            }
            let source_root = member
                .ancestry
                .last()
                .ok_or_else(|| error("selection ancestry is missing"))?
                .entry
                .clone();
            if source_root.parent.is_some()
                || source_root.kind != EntryKind::Directory
                || source_root.stale
                || source_root.object.is_none()
                || !source_root.path.is_absolute()
                || source_root.path == entry.path
                || root
                    .as_ref()
                    .is_some_and(|previous| previous != &source_root)
            {
                return Err(error("selection root identity is inconsistent"));
            }
            for pair in member.ancestry.windows(2) {
                if pair[0].entry.parent != Some(pair[1].entry.id)
                    || pair[0].entry.path.parent() != Some(pair[1].entry.path.as_path())
                    || pair[1].entry.kind != EntryKind::Directory
                    || pair[1].entry.stale
                    || pair[1].entry.object.map(|object| object.volume)
                        != source_root.object.map(|object| object.volume)
                {
                    return Err(error("selection ancestry is inconsistent"));
                }
            }
            root = Some(source_root);
            transaction
                .execute(
                    "INSERT INTO marks(position,id,data) VALUES (?1,?2,?3)",
                    params![
                        (offset + position as u64) as i64,
                        key(entry.id).as_slice(),
                        encode(member)?
                    ],
                )
                .map_err(database)?;
        }
        transaction.commit().map_err(database)?;
        self.root = root;
        self.marks = end;
        self.marks_complete = end == self.expected_marks;
        Ok(())
    }

    /// Append the next inventory page, including empty progress pages.
    pub fn append_inventory(
        &mut self,
        after: Option<EntryId>,
        page: &InventoryPage,
    ) -> io::Result<()> {
        if !self.marks_complete
            || self.inventory_complete
            || after != self.inventory_cursor
            || page.watermark != self.watermark
            || page.entries.len() > PAGE_LIMIT
            || page.complete != page.next.is_none()
            || page
                .next
                .is_some_and(|next| after.is_some_and(|old| next.0 <= old.0))
        {
            return Err(error("invalid or stale inventory page"));
        }
        let mut previous = after;
        for item in &page.entries {
            let id = item.indexed.entry.id;
            if previous.is_some_and(|old| id.0 <= old.0)
                || page.next.is_some_and(|next| id.0 > next.0)
            {
                return Err(error("inventory entries are out of order"));
            }
            previous = Some(id);
        }
        let transaction = self.connection.transaction().map_err(database)?;
        for item in &page.entries {
            let owner_bytes: Vec<u8> = transaction
                .query_row(
                    "SELECT data FROM marks WHERE id = ?1",
                    [key(item.owner).as_slice()],
                    |row| row.get(0),
                )
                .map_err(database)?;
            let owner: SelectionMember = decode(&owner_bytes)?;
            let owner = owner
                .indexed
                .ok_or_else(|| error("inventory owner is unresolved"))?;
            let entry = &item.indexed.entry;
            if entry.stale
                || entry.coverage != Coverage::Complete
                || entry.object.is_none()
                || !matches!(entry.kind, EntryKind::File | EntryKind::Directory)
                || !entry.path.starts_with(&owner.entry.path)
                || (entry.id != owner.entry.id && owner.entry.kind != EntryKind::Directory)
                || entry.object.map(|object| object.volume)
                    != owner.entry.object.map(|object| object.volume)
            {
                return Err(error("inventory member is outside its safe owner"));
            }
            transaction
                .execute(
                    "INSERT INTO members(id,owner,path,depth,data,review_visible) VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        key(item.indexed.entry.id).as_slice(),
                        key(item.owner).as_slice(),
                        crate::index::native_path_key(&entry.path),
                        entry.path.components().count() as i64,
                        encode(item)?,
                        review_displayable(item),
                    ],
                )
                .map_err(database)?;
        }
        if page.complete {
            let missing: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM marks LEFT JOIN members ON marks.id = members.id WHERE members.id IS NULL)",
                [], |row| row.get(0),
            ).map_err(database)?;
            if missing {
                return Err(error("inventory is missing a selected entry"));
            }
            let mut statement = transaction.prepare(
                "SELECT marks.data, members.data FROM marks JOIN members ON marks.id = members.id",
            ).map_err(database)?;
            let mut rows = statement.query([]).map_err(database)?;
            while let Some(row) = rows.next().map_err(database)? {
                let mark: SelectionMember = decode(&row.get::<_, Vec<u8>>(0).map_err(database)?)?;
                let member: InventoryEntry = decode(&row.get::<_, Vec<u8>>(1).map_err(database)?)?;
                if mark.indexed.as_ref() != Some(&member.indexed) {
                    return Err(error("inventory identity differs from selected evidence"));
                }
            }
            let mut statement = transaction
                .prepare("SELECT owner, count(*) FROM members GROUP BY owner")
                .map_err(database)?;
            let mut rows = statement.query([]).map_err(database)?;
            while let Some(row) = rows.next().map_err(database)? {
                let owner: Vec<u8> = row.get(0).map_err(database)?;
                let count: i64 = row.get(1).map_err(database)?;
                let bytes: Vec<u8> = transaction
                    .query_row(
                        "SELECT data FROM members WHERE id = ?1 AND owner = ?1",
                        [&owner],
                        |row| row.get(0),
                    )
                    .map_err(database)?;
                let member: InventoryEntry = decode(&bytes)?;
                let entry = member.indexed.entry;
                let expected = entry
                    .descendants
                    .files
                    .checked_add(entry.descendants.directories)
                    .and_then(|count| count.checked_add(1))
                    .ok_or_else(|| error("inventory descendant count overflow"))?;
                if u64::try_from(count).ok() != Some(expected) {
                    return Err(error("inventory is missing reviewed descendants"));
                }
            }
        }
        transaction.commit().map_err(database)?;
        self.inventory_cursor = page.next;
        self.inventory_complete = page.complete;
        Ok(())
    }

    pub fn complete(&self) -> bool {
        self.marks_complete && self.inventory_complete
    }

    /// Read a bounded page of frozen marks after all inventory evidence arrives.
    pub fn marks_page(&self, offset: u64, limit: u32) -> io::Result<Vec<SelectionMember>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT || offset > i64::MAX as u64
        {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self
            .connection
            .prepare("SELECT data FROM marks WHERE position >= ?1 ORDER BY position LIMIT ?2")
            .map_err(database)?;
        let rows = statement
            .query_map(params![offset as i64, limit], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .map_err(database)?;
        rows.map(|row| decode(&row.map_err(database)?)).collect()
    }

    /// Read bounded inventory pages in entry-ID order.
    pub fn inventory_page(
        &self,
        after: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<InventoryEntry>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self
            .connection
            .prepare("SELECT data FROM members WHERE (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2")
            .map_err(database)?;
        let after = after.map(key);
        let rows = statement
            .query_map(
                params![after.as_ref().map(|v| v.as_slice()), limit],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(database)?;
        rows.map(|row| decode(&row.map_err(database)?)).collect()
    }

    fn review_item(
        &self,
        item: InventoryEntry,
        marks: Option<&IndexedMarks>,
    ) -> io::Result<IndexedReviewEntry> {
        let selected = |entry: &Entry| -> io::Result<usize> {
            let mut first = None;
            let mut statement = self.connection.prepare(
                "SELECT marks.position FROM marks JOIN members ON marks.id = members.id WHERE members.path = ?1",
            ).map_err(database)?;
            for path in entry.path.ancestors() {
                let position: Option<i64> = statement
                    .query_row([crate::index::native_path_key(path)], |row| row.get(0))
                    .optional()
                    .map_err(database)?;
                if let Some(position) = position {
                    let position = usize::try_from(position)
                        .map_err(|_| error("invalid selection position"))?;
                    let position = marks
                        .map(|marks| marks.review_order(path))
                        .transpose()?
                        .flatten()
                        .unwrap_or(position);
                    first = Some(first.map_or(position, |first: usize| first.min(position)));
                }
            }
            first.ok_or_else(|| error("review member has no selected ancestor"))
        };
        Ok(IndexedReviewEntry {
            selected: selected(&item.indexed.entry)?,
            item,
        })
    }

    pub(crate) fn review_inventory_entry(
        &self,
        id: EntryId,
        marks: Option<&IndexedMarks>,
    ) -> io::Result<Option<IndexedReviewEntry>> {
        let data: Option<Vec<u8>> = self
            .connection
            .query_row(
                "SELECT data FROM members WHERE id = ?1",
                [key(id).as_slice()],
                |row| row.get(0),
            )
            .optional()
            .map_err(database)?;
        data.map(|data| {
            let item: InventoryEntry = decode(&data)?;
            if !review_displayable(&item) {
                return Err(error("review cursor is not a displayed name"));
            }
            self.review_item(item, marks)
        })
        .transpose()
    }

    pub(crate) fn review_inventory_count(&self) -> io::Result<u64> {
        if !self.complete() {
            return Err(error("review evidence is incomplete"));
        }
        let count: i64 = self
            .connection
            .query_row(
                "SELECT count(*) FROM members WHERE review_visible = 1",
                [],
                |row| row.get(0),
            )
            .map_err(database)?;
        u64::try_from(count).map_err(|_| error("invalid review count"))
    }

    /// Return a bounded page from the full frozen inventory, without page-local sorting.
    pub(crate) fn review_inventory_page(
        &self,
        order: SortOrder,
        marks: Option<&IndexedMarks>,
        anchor: Option<&IndexedReviewEntry>,
        reverse: bool,
        limit: u32,
    ) -> io::Result<(Vec<IndexedReviewEntry>, u64)> {
        if !self.complete() || limit == 0 || limit > 128 {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let compare = |a: &IndexedReviewEntry, b: &IndexedReviewEntry| {
            crate::util::sort::compare(a, b, order, ByteMetric::Apparent)
                .then_with(|| a.item.indexed.entry.id.cmp(&b.item.indexed.entry.id))
        };
        let mut retained = Vec::with_capacity(limit as usize + 1);
        let mut total = 0u64;
        let mut after = None;
        loop {
            let mut statement = self.connection.prepare(
                "SELECT data FROM members WHERE review_visible = 1 AND (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2",
            ).map_err(database)?;
            let key_after = after.map(key);
            let page = statement
                .query_map(
                    params![
                        key_after.as_ref().map(|value| value.as_slice()),
                        PAGE_LIMIT as u32
                    ],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .map_err(database)?
                .map(|row| decode(&row.map_err(database)?))
                .collect::<io::Result<Vec<InventoryEntry>>>()?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|item| item.indexed.entry.id);
            for item in page.into_iter().filter(review_displayable) {
                total = total
                    .checked_add(1)
                    .ok_or_else(|| error("too many review names"))?;
                let item = self.review_item(item, marks)?;
                if anchor.is_some_and(|anchor| {
                    let ordering = compare(&item, anchor);
                    if reverse {
                        !ordering.is_lt()
                    } else {
                        !ordering.is_gt()
                    }
                }) {
                    continue;
                }
                let position = retained
                    .binary_search_by(|existing| compare(existing, &item))
                    .unwrap_or_else(|index| index);
                retained.insert(position, item);
                if retained.len() > limit as usize {
                    if reverse {
                        retained.remove(0);
                    } else {
                        retained.pop();
                    }
                }
            }
        }
        Ok((retained, total))
    }

    /// Page the outermost selected targets after overlapping marks are collapsed.
    pub fn targets_page(
        &self,
        after: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<InventoryEntry>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self.connection.prepare(
            "SELECT data FROM members WHERE id = owner AND (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2",
        ).map_err(database)?;
        let after = after.map(key);
        let rows = statement
            .query_map(
                params![after.as_ref().map(|value| value.as_slice()), limit],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(database)?;
        rows.map(|row| decode(&row.map_err(database)?)).collect()
    }

    /// Read the page preceding `before`, or the last page when it is absent.
    pub fn targets_before(
        &self,
        before: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<InventoryEntry>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self.connection.prepare(
            "SELECT data FROM members WHERE id = owner AND (?1 IS NULL OR id < ?1) ORDER BY id DESC LIMIT ?2",
        ).map_err(database)?;
        let before = before.map(key);
        let rows = statement
            .query_map(
                params![before.as_ref().map(|value| value.as_slice()), limit],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(database)?;
        let mut result: Vec<InventoryEntry> = rows
            .map(|row| decode(&row.map_err(database)?))
            .collect::<io::Result<_>>()?;
        result.reverse();
        Ok(result)
    }

    /// Number of collapsed filesystem targets in the complete review.
    pub fn target_count(&self) -> io::Result<u64> {
        if !self.complete() {
            return Err(error("review evidence is incomplete"));
        }
        let count: i64 = self
            .connection
            .query_row("SELECT count(*) FROM members WHERE id = owner", [], |row| {
                row.get(0)
            })
            .map_err(database)?;
        u64::try_from(count).map_err(|_| error("invalid target count"))
    }

    /// Number of frozen names belonging to one target, including itself.
    pub fn target_member_count(&self, owner: EntryId) -> io::Result<u64> {
        if !self.complete() {
            return Err(error("review evidence is incomplete"));
        }
        let count: i64 = self
            .connection
            .query_row(
                "SELECT count(*) FROM members WHERE owner = ?1",
                [key(owner).as_slice()],
                |row| row.get(0),
            )
            .map_err(database)?;
        u64::try_from(count).map_err(|_| error("invalid member count"))
    }

    /// Page the exact frozen members of one outermost target, including itself.
    pub fn target_members_page(
        &self,
        owner: EntryId,
        after: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<InventoryEntry>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self.connection.prepare(
            "SELECT data FROM members WHERE owner = ?1 AND (?2 IS NULL OR id > ?2) ORDER BY id LIMIT ?3",
        ).map_err(database)?;
        let after = after.map(key);
        let rows = statement
            .query_map(
                params![
                    key(owner).as_slice(),
                    after.as_ref().map(|value| value.as_slice()),
                    limit
                ],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(database)?;
        rows.map(|row| decode(&row.map_err(database)?)).collect()
    }

    /// Read the members preceding `before`, or the last page when absent.
    pub fn target_members_before(
        &self,
        owner: EntryId,
        before: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<InventoryEntry>> {
        if !self.complete() || limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("review evidence is incomplete or page is invalid"));
        }
        let mut statement = self.connection.prepare(
            "SELECT data FROM members WHERE owner = ?1 AND (?2 IS NULL OR id < ?2) ORDER BY id DESC LIMIT ?3",
        ).map_err(database)?;
        let before = before.map(key);
        let rows = statement
            .query_map(
                params![
                    key(owner).as_slice(),
                    before.as_ref().map(|value| value.as_slice()),
                    limit
                ],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .map_err(database)?;
        let mut result: Vec<InventoryEntry> = rows
            .map(|row| decode(&row.map_err(database)?))
            .collect::<io::Result<_>>()?;
        result.reverse();
        Ok(result)
    }

    /// Confirm that a revision is still current before using evidence for review.
    pub fn require_revision(&self, current: Revision) -> io::Result<()> {
        if !self.complete() || current != self.watermark {
            return Err(error("review evidence is incomplete or stale"));
        }
        Ok(())
    }
}

/// One per-target outcome. A missing outcome means execution stopped before it.
pub struct IndexedCleanupItem {
    pub target: InventoryEntry,
    pub outcome: Option<super::CleanupOutcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedNameState {
    Untouched,
    Changed,
    Uncertain,
}

pub struct IndexedCleanupName {
    pub member: InventoryEntry,
    pub state: IndexedNameState,
}

/// Results remain in the private review database and are read in bounded pages.
pub struct IndexedCleanupResults {
    evidence: IndexedEvidence,
    refresh_root: Entry,
    refresh_resolved: PathBuf,
    pub refresh_error: Option<String>,
    pub execution_error: Option<String>,
    pub(super) mutation_attempted: bool,
}

pub(super) struct IndexedTelemetryTotals {
    pub counts: [u64; 6],
    pub pending: u64,
    pub changed: u64,
}

impl IndexedCleanupResults {
    pub(crate) fn source_root(&self) -> &Path {
        &self.refresh_root.path
    }
    pub(super) fn refresh_deferred(
        &mut self,
        mode: CleanupMode,
        refresh: &mut impl FnMut(&Path) -> Result<(), String>,
    ) {
        if !self.mutation_attempted {
            return;
        }
        let verified =
            super::filesystem::verify_review_root(&self.refresh_root, &self.refresh_resolved);
        self.refresh_error =
            super::instrumentation::refresh(mode, verified.is_ok(), || match verified {
                Ok(()) => refresh(&self.refresh_root.path).err(),
                Err(outcome) => Some(format!("{outcome:?}")),
            });
    }
    pub fn target_count(&self) -> io::Result<u64> {
        self.evidence.target_count()
    }

    pub fn target_member_count(&self, owner: EntryId) -> io::Result<u64> {
        self.evidence.target_member_count(owner)
    }

    pub(super) fn telemetry_totals(&self) -> io::Result<IndexedTelemetryTotals> {
        let mut totals = IndexedTelemetryTotals {
            counts: [0; 6],
            pending: 0,
            changed: 0,
        };
        let mut statement = self
            .evidence
            .connection
            .prepare("SELECT outcome FROM results")
            .map_err(database)?;
        let mut rows = statement.query([]).map_err(database)?;
        while let Some(row) = rows.next().map_err(database)? {
            let data: Option<Vec<u8>> = row.get(0).map_err(database)?;
            let Some(data) = data else {
                totals.pending += 1;
                continue;
            };
            let outcome: super::CleanupOutcome = decode(&data)?;
            let index = match outcome {
                super::CleanupOutcome::Trashed => 0,
                super::CleanupOutcome::Removed => 1,
                super::CleanupOutcome::Gone => 2,
                super::CleanupOutcome::Changed(_) => 3,
                super::CleanupOutcome::Blocked(_) => 4,
                super::CleanupOutcome::Failed(_) => 5,
            };
            totals.counts[index] += 1;
        }
        let changed: i64 = self
            .evidence
            .connection
            .query_row(
                "SELECT count(*) FROM result_names WHERE state = 1",
                [],
                |row| row.get(0),
            )
            .map_err(database)?;
        totals.changed = u64::try_from(changed).map_err(io::Error::other)?;
        Ok(totals)
    }
    pub fn items_page(
        &self,
        after: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<IndexedCleanupItem>> {
        if limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("invalid result page"));
        }
        let mut statement = self.evidence.connection.prepare(
            "SELECT data, outcome FROM results WHERE (?1 IS NULL OR id > ?1) ORDER BY id LIMIT ?2",
        ).map_err(database)?;
        let after = after.map(key);
        let rows = statement
            .query_map(
                params![after.as_ref().map(|value| value.as_slice()), limit],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
            )
            .map_err(database)?;
        rows.map(|row| {
            let (target, outcome) = row.map_err(database)?;
            Ok(IndexedCleanupItem {
                target: decode(&target)?,
                outcome: outcome.map(|value| decode(&value)).transpose()?,
            })
        })
        .collect()
    }

    /// Read the result targets preceding `before`, or the last page when absent.
    pub fn items_before(
        &self,
        before: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<IndexedCleanupItem>> {
        if limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("invalid result page"));
        }
        let mut statement = self.evidence.connection.prepare(
            "SELECT data, outcome FROM results WHERE (?1 IS NULL OR id < ?1) ORDER BY id DESC LIMIT ?2",
        ).map_err(database)?;
        let before = before.map(key);
        let rows = statement
            .query_map(
                params![before.as_ref().map(|value| value.as_slice()), limit],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?)),
            )
            .map_err(database)?;
        let mut result: Vec<IndexedCleanupItem> = rows
            .map(|row| {
                let (target, outcome) = row.map_err(database)?;
                Ok(IndexedCleanupItem {
                    target: decode(&target)?,
                    outcome: outcome.map(|value| decode(&value)).transpose()?,
                })
            })
            .collect::<io::Result<_>>()?;
        result.reverse();
        Ok(result)
    }

    pub fn names_page(
        &self,
        owner: EntryId,
        after: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<IndexedCleanupName>> {
        if limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("invalid result page"));
        }
        let mut statement = self.evidence.connection.prepare(
            "SELECT data, state FROM result_names WHERE owner = ?1 AND (?2 IS NULL OR id > ?2) ORDER BY id LIMIT ?3",
        ).map_err(database)?;
        let after = after.map(key);
        let rows = statement
            .query_map(
                params![
                    key(owner).as_slice(),
                    after.as_ref().map(|value| value.as_slice()),
                    limit
                ],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(database)?;
        rows.map(|row| {
            let (member, state) = row.map_err(database)?;
            let state = match state {
                0 => IndexedNameState::Untouched,
                1 => IndexedNameState::Changed,
                2 => IndexedNameState::Uncertain,
                _ => return Err(error("invalid result state")),
            };
            Ok(IndexedCleanupName {
                member: decode(&member)?,
                state,
            })
        })
        .collect()
    }

    /// Read result names preceding `before`, or the last page when absent.
    pub fn names_before(
        &self,
        owner: EntryId,
        before: Option<EntryId>,
        limit: u32,
    ) -> io::Result<Vec<IndexedCleanupName>> {
        if limit == 0 || limit as usize > PAGE_LIMIT {
            return Err(error("invalid result page"));
        }
        let mut statement = self.evidence.connection.prepare(
            "SELECT data, state FROM result_names WHERE owner = ?1 AND (?2 IS NULL OR id < ?2) ORDER BY id DESC LIMIT ?3",
        ).map_err(database)?;
        let before = before.map(key);
        let rows = statement
            .query_map(
                params![
                    key(owner).as_slice(),
                    before.as_ref().map(|value| value.as_slice()),
                    limit
                ],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
            )
            .map_err(database)?;
        let mut result: Vec<IndexedCleanupName> = rows
            .map(|row| {
                let (member, state) = row.map_err(database)?;
                let state = match state {
                    0 => IndexedNameState::Untouched,
                    1 => IndexedNameState::Changed,
                    2 => IndexedNameState::Uncertain,
                    _ => return Err(error("invalid result state")),
                };
                Ok(IndexedCleanupName {
                    member: decode(&member)?,
                    state,
                })
            })
            .collect::<io::Result<_>>()?;
        result.reverse();
        Ok(result)
    }
}

fn selected_ancestors(evidence: &IndexedEvidence, owner: EntryId) -> io::Result<Vec<Entry>> {
    let bytes: Vec<u8> = evidence
        .connection
        .query_row(
            "SELECT data FROM marks WHERE id = ?1",
            [key(owner).as_slice()],
            |row| row.get(0),
        )
        .map_err(database)?;
    let mark: SelectionMember = decode(&bytes)?;
    Ok(mark
        .ancestry
        .into_iter()
        .skip(1)
        .rev()
        .map(|row| row.entry)
        .collect())
}

fn verify_owner(
    evidence: &IndexedEvidence,
    root: &Entry,
    resolved: &Path,
    owner: EntryId,
    cancelled: &impl Fn() -> bool,
) -> io::Result<()> {
    check_cancelled(cancelled)?;
    super::filesystem::verify_review_root(root, resolved)
        .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
    for ancestor in selected_ancestors(evidence, owner)? {
        check_cancelled(cancelled)?;
        super::filesystem::verify_review_member(root, &ancestor, false)
            .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
    }
    let mut after = None;
    loop {
        check_cancelled(cancelled)?;
        let members = evidence.target_members_page(owner, after, PAGE_LIMIT as u32)?;
        if members.is_empty() {
            break;
        }
        for member in &members {
            check_cancelled(cancelled)?;
            let entry = &member.indexed.entry;
            super::filesystem::verify_review_member(root, entry, true)
                .map_err(|outcome| io::Error::other(format!("{outcome:?}")))?;
            if entry.kind == EntryKind::Directory {
                for child in fs::read_dir(&entry.path)? {
                    check_cancelled(cancelled)?;
                    let path = child?.path();
                    let exists: bool = evidence
                        .connection
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM members WHERE path = ?1 AND owner = ?2)",
                            params![crate::index::native_path_key(&path), key(owner).as_slice()],
                            |row| row.get(0),
                        )
                        .map_err(database)?;
                    if !exists {
                        return Err(error("directory contains an unreviewed member"));
                    }
                }
            }
        }
        after = members.last().map(|member| member.indexed.entry.id);
    }
    check_cancelled(cancelled)?;
    super::filesystem::verify_review_root(root, resolved)
        .map_err(|outcome| io::Error::other(format!("{outcome:?}")))
}

fn member_parents(
    evidence: &IndexedEvidence,
    owner: EntryId,
    target: &Entry,
    entry: &Entry,
    outside: &[Entry],
) -> io::Result<Vec<Entry>> {
    let mut parents = Vec::new();
    if entry.id != target.id {
        let mut path = entry
            .path
            .parent()
            .ok_or_else(|| error("reviewed member has no parent"))?;
        loop {
            let bytes: Vec<u8> = evidence
                .connection
                .query_row(
                    "SELECT data FROM members WHERE path = ?1 AND owner = ?2",
                    params![crate::index::native_path_key(path), key(owner).as_slice()],
                    |row| row.get(0),
                )
                .map_err(database)?;
            let parent: InventoryEntry = decode(&bytes)?;
            if parent.indexed.entry.kind != EntryKind::Directory {
                return Err(error("reviewed parent is not a directory"));
            }
            parents.push(parent.indexed.entry);
            if path == target.path {
                break;
            }
            path = path
                .parent()
                .ok_or_else(|| error("reviewed member is outside its target"))?;
        }
        parents.reverse();
    }
    let mut result = outside.to_vec();
    result.extend(parents);
    Ok(result)
}

impl ConfirmedIndexedReview {
    /// Recheck the original staged session before execution. The caller closes
    /// the session after execution or cancellation.
    pub async fn execute(
        self,
        refresh: impl FnMut(&Path) -> Result<(), String>,
    ) -> Result<IndexedCleanupResults, IndexedEvidenceError> {
        self.execute_cancellable(refresh, &|| false, std::future::pending())
            .await
    }

    pub(crate) async fn execute_cancellable(
        self,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        cancelled: &impl Fn() -> bool,
        signal: impl std::future::Future<Output = ()>,
    ) -> Result<IndexedCleanupResults, IndexedEvidenceError> {
        let current = self.preflight_cancellable(cancelled, signal).await?;
        self.execute_preflighted(current, refresh, cancelled)
            .map_err(Into::into)
    }

    /// Execute against a lease checked by the combined review immediately
    /// before its mutation phase. Native evidence is revalidated here too.
    pub(super) fn execute_preflighted(
        self,
        current: Revision,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<IndexedCleanupResults> {
        let mode = self.0.mode;
        super::instrumentation::indexed_execute(mode, || {
            self.execute_with_cancellable(current, refresh, |_| {}, |_| {}, cancelled)
        })
    }

    /// Validate the server-side lease without mutating either source. A
    /// combined review also validates every native manifest before mutation.
    pub(crate) async fn preflight_cancellable(
        &self,
        cancelled: &impl Fn() -> bool,
        signal: impl std::future::Future<Output = ()>,
    ) -> Result<Revision, IndexedEvidenceError> {
        check_cancelled(cancelled)?;
        let (client, session) = self
            .0
            .evidence
            .source
            .as_ref()
            .ok_or_else(|| error("indexed session is unavailable"))?;
        let request = SelectionPageRequest {
            session: session.session.clone(),
            offset: 0,
            limit: 1,
        };
        tokio::pin!(signal);
        let page = tokio::select! {
            biased;
            _ = &mut signal => return Err(io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into()),
            page = client.selection_page(&request) => page?,
        };
        check_cancelled(cancelled)?;
        let frozen = self.0.evidence.marks_page(0, 1)?;
        let current = page.members.first();
        if !page.identities_resolved
            || current.is_none()
            || frozen.len() != 1
            || current.is_some_and(|member| {
                member.indexed != frozen[0].indexed
                    || member.ancestry != frozen[0].ancestry
                    || member.mark.path != frozen[0].mark.path
                    || member.mark.object != frozen[0].mark.object
                    || member.mark.kind != frozen[0].mark.kind
                    || member.mark.created != frozen[0].mark.created
            })
        {
            return Err(error("indexed selection is unresolved").into());
        }
        let status = tokio::select! {
            biased;
            _ = &mut signal => return Err(io::Error::new(io::ErrorKind::Interrupted, "cleanup review cancelled").into()),
            status = client.status() => status?,
        };
        check_cancelled(cancelled)?;
        let root = self
            .0
            .evidence
            .root
            .as_ref()
            .ok_or_else(|| error("indexed root is unavailable"))?;
        if status.watermark != page.watermark
            || !status.roots.iter().any(|registered| {
                registered.configured == Some(true) && registered.root == root.path
            })
        {
            return Err(error("indexed root is not an exact configured refresh scope").into());
        }
        Ok(page.watermark)
    }

    #[cfg(test)]
    fn execute_with(
        self,
        current: Revision,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        before_target: impl FnMut(&Path),
        before_remove: impl FnMut(&Path),
    ) -> io::Result<IndexedCleanupResults> {
        self.execute_with_cancellable(current, refresh, before_target, before_remove, &|| false)
    }

    fn execute_with_cancellable(
        self,
        current: Revision,
        refresh: impl FnMut(&Path) -> Result<(), String>,
        before_target: impl FnMut(&Path),
        before_remove: impl FnMut(&Path),
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<IndexedCleanupResults> {
        self.prepare_execution(current, cancelled)?;
        Ok(self.execute_prepared(refresh, before_target, before_remove, cancelled, false))
    }

    pub(super) fn prepare_execution(
        &self,
        current: Revision,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        self.0.revalidate_cancellable(current, cancelled)?;
        check_cancelled(cancelled)?;
        self.0
            .local_root
            .as_ref()
            .ok_or_else(|| error("local root is unavailable"))?;
        self.0
            .resolved_root
            .as_ref()
            .ok_or_else(|| error("local root is unavailable"))?;
        self.0
            .evidence
            .connection
            .execute_batch(
                "BEGIN IMMEDIATE;
             INSERT INTO results(id,data) SELECT id,data FROM members WHERE id = owner;
             INSERT INTO result_names(owner,id,data) SELECT owner,id,data FROM members;
             COMMIT;",
            )
            .map_err(database)
    }

    pub(super) fn execute_prepared(
        self,
        mut refresh: impl FnMut(&Path) -> Result<(), String>,
        mut before_target: impl FnMut(&Path),
        mut before_remove: impl FnMut(&Path),
        cancelled: &impl Fn() -> bool,
        defer_refresh: bool,
    ) -> IndexedCleanupResults {
        let review = self.0;
        let root = review.local_root.as_ref().expect("prepared root").clone();
        let resolved = review
            .resolved_root
            .as_ref()
            .expect("prepared root")
            .clone();
        let evidence = review.evidence;
        let mut attempted = false;
        let execution = (|| -> io::Result<()> {
            let mut after = None;
            loop {
                let targets = evidence.targets_page(after, 64)?;
                if targets.is_empty() {
                    break;
                }
                for target in &targets {
                    let owner = target.owner;
                    let entry = &target.indexed.entry;
                    let outside = selected_ancestors(&evidence, owner)?;
                    before_target(&entry.path);
                    if let Err(error) = verify_owner(&evidence, &root, &resolved, owner, cancelled)
                    {
                        if error.kind() == io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                        let outcome = super::CleanupOutcome::Changed(error.to_string());
                        evidence
                            .connection
                            .execute(
                                "UPDATE results SET outcome = ?2 WHERE id = ?1",
                                params![key(owner).as_slice(), encode(&outcome)?],
                            )
                            .map_err(database)?;
                        continue;
                    }
                    let outcome = if review.mode == CleanupMode::Trash {
                        evidence
                            .connection
                            .execute(
                                "UPDATE result_names SET state = 2 WHERE owner = ?1",
                                [key(owner).as_slice()],
                            )
                            .map_err(database)?;
                        if let Err(error) = check_cancelled(cancelled) {
                            evidence
                                .connection
                                .execute(
                                    "UPDATE result_names SET state = 0 WHERE owner = ?1",
                                    [key(owner).as_slice()],
                                )
                                .map_err(database)?;
                            return Err(error);
                        }
                        attempted = true;
                        match super::filesystem::trash_review_target(
                            &root, &resolved, entry, &outside,
                        ) {
                            Ok(()) => {
                                evidence
                                    .connection
                                    .execute(
                                        "UPDATE result_names SET state = 1 WHERE owner = ?1",
                                        [key(owner).as_slice()],
                                    )
                                    .map_err(database)?;
                                super::CleanupOutcome::Trashed
                            }
                            Err(outcome) => outcome,
                        }
                    } else {
                        let mut cursor: Option<(i64, Vec<u8>)> = None;
                        let mut outcome = super::CleanupOutcome::Removed;
                        loop {
                            let row = evidence.connection.query_row(
                                "SELECT depth, id, data FROM members WHERE owner = ?1 AND (?2 IS NULL OR depth < ?2 OR (depth = ?2 AND id < ?3)) ORDER BY depth DESC, id DESC LIMIT 1",
                                params![key(owner).as_slice(), cursor.as_ref().map(|value| value.0), cursor.as_ref().map(|value| value.1.as_slice())],
                                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, Vec<u8>>(2)?)),
                            ).optional().map_err(database)?;
                            let Some((depth, id, data)) = row else {
                                break;
                            };
                            let member: InventoryEntry = decode(&data)?;
                            let parents = member_parents(
                                &evidence,
                                owner,
                                entry,
                                &member.indexed.entry,
                                &outside,
                            )?;
                            evidence.connection.execute(
                                "UPDATE result_names SET state = 2 WHERE owner = ?1 AND id = ?2",
                                params![key(owner).as_slice(), &id],
                            ).map_err(database)?;
                            before_remove(&member.indexed.entry.path);
                            if let Err(error) = check_cancelled(cancelled) {
                                evidence.connection.execute("UPDATE result_names SET state = 0 WHERE owner = ?1 AND id = ?2", params![key(owner).as_slice(), &id]).map_err(database)?;
                                return Err(error);
                            }
                            // Persist a conservative owner outcome before each external call.
                            // Any later I/O or bookkeeping failure must not make a partially
                            // changed owner look unreached; successful completion replaces it.
                            let partial = super::CleanupOutcome::Failed(
                                "Removal incomplete; inspect per-name results".into(),
                            );
                            evidence
                                .connection
                                .execute(
                                    "UPDATE results SET outcome = ?2 WHERE id = ?1",
                                    params![key(owner).as_slice(), encode(&partial)?],
                                )
                                .map_err(database)?;
                            attempted = true;
                            match super::filesystem::remove_review_member(
                                &root,
                                &resolved,
                                &member.indexed.entry,
                                &parents,
                            ) {
                                Ok(()) => {
                                    evidence.connection.execute(
                                        "UPDATE result_names SET state = 1 WHERE owner = ?1 AND id = ?2",
                                        params![key(owner).as_slice(), &id],
                                    ).map_err(database)?;
                                }
                                Err(failure) => {
                                    outcome = failure;
                                    break;
                                }
                            }
                            cursor = Some((depth, id));
                        }
                        outcome
                    };
                    evidence
                        .connection
                        .execute(
                            "UPDATE results SET outcome = ?2 WHERE id = ?1",
                            params![key(owner).as_slice(), encode(&outcome)?],
                        )
                        .map_err(database)?;
                }
                after = targets.last().map(|target| target.owner);
            }
            Ok(())
        })();
        let refresh_error = if attempted && !defer_refresh {
            let verified = super::filesystem::verify_review_root(&root, &resolved);
            super::instrumentation::refresh(review.mode, verified.is_ok(), || match verified {
                Ok(()) => refresh(&root.path).err(),
                Err(outcome) => Some(format!("{outcome:?}")),
            })
        } else {
            None
        };
        IndexedCleanupResults {
            evidence,
            refresh_root: root,
            refresh_resolved: resolved,
            refresh_error,
            execution_error: execution.err().map(|error| error.to_string()),
            mutation_attempted: attempted,
        }
    }
}

#[cfg(test)]
mod execution_tests {
    use super::*;
    use crate::index::{
        Index,
        selection::{SelectionMark, SelectionStage},
    };
    use std::{fs, ops::ControlFlow};

    #[test]
    fn indexed_review_orders_flat_names_across_page_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("src/empty")).unwrap();
        fs::write(root.join("src/a"), b"a").unwrap();
        fs::write(root.join("src/b"), b"bbbb").unwrap();
        fs::write(root.join("z"), b"zz").unwrap();
        let root = fs::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        let marks = ["z", "src"].map(|name| {
            let entry = read
                .by_path(&root, &root.join(name))
                .unwrap()
                .unwrap()
                .entry;
            SelectionMark {
                path: entry.path,
                object: entry.object,
                kind: entry.kind,
                created: entry.created_at,
            }
        });
        stage.append(0, &marks).unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let (first, total) = evidence
            .review_inventory_page(SortOrder::SelectedFirst, None, None, false, 2)
            .unwrap();
        assert_eq!(total, 4);
        assert_eq!(
            first
                .iter()
                .map(|item| item
                    .item
                    .indexed
                    .entry
                    .path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_path_buf())
                .collect::<Vec<_>>(),
            [PathBuf::from("z"), PathBuf::from("src/a")]
        );
        let (second, _) = evidence
            .review_inventory_page(SortOrder::SelectedFirst, None, Some(&first[1]), false, 2)
            .unwrap();
        assert_eq!(
            second
                .iter()
                .map(|item| item
                    .item
                    .indexed
                    .entry
                    .path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_path_buf())
                .collect::<Vec<_>>(),
            [PathBuf::from("src/b"), PathBuf::from("src/empty")]
        );
        let (previous, _) = evidence
            .review_inventory_page(SortOrder::SelectedFirst, None, Some(&second[0]), true, 2)
            .unwrap();
        assert_eq!(
            previous
                .iter()
                .map(|item| item.item.indexed.entry.id)
                .collect::<Vec<_>>(),
            first
                .iter()
                .map(|item| item.item.indexed.entry.id)
                .collect::<Vec<_>>()
        );
        let (largest, _) = evidence
            .review_inventory_page(SortOrder::SizeLargest, None, None, false, 2)
            .unwrap();
        assert!(largest[0].item.indexed.entry.path.ends_with("src/b"));
        assert!(largest[1].item.indexed.entry.path.ends_with("z"));
    }

    #[test]
    fn captured_root_authority_does_not_rebind_to_a_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let native = NativeCleanupRoot::capture(&root).unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let original = index
            .read()
            .unwrap()
            .by_path(&root, &root)
            .unwrap()
            .unwrap()
            .entry;
        assert!(native.matches_indexed(&original));
        fs::rename(&root, temp.path().join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let replacement = index
            .read()
            .unwrap()
            .by_path(&root, &root)
            .unwrap()
            .unwrap()
            .entry;
        assert!(!native.matches_indexed(&replacement));
    }

    #[test]
    fn cancellation_at_first_removal_keeps_name_untouched() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let path = root.join("file");
        fs::write(&path, b"fixture").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &path).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: entry.path.clone(),
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        let cancelled = AtomicBool::new(false);
        let mut refreshed = 0;
        let results = ConfirmedIndexedReview(review)
            .execute_with_cancellable(
                summary.watermark,
                |_| {
                    refreshed += 1;
                    Ok(())
                },
                |_| {},
                |_| {
                    cancelled.store(true, Ordering::SeqCst);
                },
                &|| cancelled.load(Ordering::SeqCst),
            )
            .unwrap();
        assert!(!results.mutation_attempted);
        assert!(results.execution_error.is_some());
        assert_eq!(refreshed, 0);
        assert!(path.exists());
        let names = results.names_page(entry.id, None, 1).unwrap();
        assert_eq!(names[0].state, IndexedNameState::Untouched);
    }

    #[test]
    fn bookkeeping_failure_after_removal_keeps_partial_owner_and_refreshes() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        let folder = root.join("folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a"), b"a").unwrap();
        fs::write(folder.join("b"), b"b").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &folder).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: entry.path.clone(),
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        evidence.connection.execute_batch("CREATE TRIGGER fail_removed_name BEFORE UPDATE OF state ON result_names WHEN NEW.state = 1 BEGIN SELECT RAISE(FAIL, 'injected result update failure'); END;").unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        let mut refreshed = 0;
        let results = ConfirmedIndexedReview(review)
            .execute_with_cancellable(
                summary.watermark,
                |_| {
                    refreshed += 1;
                    Ok(())
                },
                |_| {},
                |_| {},
                &|| false,
            )
            .unwrap();
        assert!(results.mutation_attempted);
        assert!(
            results
                .execution_error
                .as_deref()
                .unwrap()
                .contains("injected result update failure")
        );
        assert_eq!(refreshed, 1);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        let row = crate::tui::cleanup_review::IndexedReviewRow::result(
            results
                .items_page(None, 10)
                .unwrap()
                .into_iter()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert!(
            row.test_rendered_result()
                .contains("Removal incomplete; inspect per-name results")
        );
        let names = results.names_page(entry.id, None, 10).unwrap();
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Uncertain)
                .count(),
            1
        );
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Untouched)
                .count(),
            2
        );
    }

    #[test]
    fn cancellation_after_first_removal_keeps_results_and_refreshes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        let folder = root.join("folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a"), b"a").unwrap();
        fs::write(folder.join("b"), b"b").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let entry = read.by_path(&root, &folder).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: entry.path.clone(),
                    object: entry.object,
                    kind: entry.kind,
                    created: entry.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        let cancelled = AtomicBool::new(false);
        let mut calls = 0;
        let mut refreshed = 0;
        let mut results = ConfirmedIndexedReview(review)
            .execute_with_cancellable(
                summary.watermark,
                |_| {
                    refreshed += 1;
                    Ok(())
                },
                |_| {},
                |_| {
                    calls += 1;
                    if calls == 2 {
                        cancelled.store(true, Ordering::SeqCst);
                    }
                },
                &|| cancelled.load(Ordering::SeqCst),
            )
            .unwrap();
        assert!(results.mutation_attempted);
        assert!(results.execution_error.is_some());
        assert_eq!(refreshed, 1);
        assert!(folder.exists());
        let items = results.items_page(None, 10).unwrap();
        let row =
            crate::tui::cleanup_review::IndexedReviewRow::result(items.into_iter().next().unwrap())
                .unwrap();
        assert!(
            row.test_rendered_result()
                .contains("Removal incomplete; inspect per-name results")
        );
        let names = results.names_page(entry.id, None, 10).unwrap();
        assert_eq!(names.len(), 3);
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Changed)
                .count(),
            1
        );
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Untouched)
                .count(),
            2
        );
        fs::rename(&root, temp.path().join("old-root")).unwrap();
        fs::create_dir(&root).unwrap();
        let mut refresh_replacement = 0;
        results.refresh_deferred(CleanupMode::Permanent, &mut |_| {
            refresh_replacement += 1;
            Ok(())
        });
        assert_eq!(refresh_replacement, 0);
        assert!(results.refresh_error.is_some());
    }

    #[test]
    fn partial_removal_retains_results_and_refreshes_after_new_descendant() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        let folder = root.join("folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("first"), b"first").unwrap();
        fs::write(folder.join("second"), b"second").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let selected = read.by_path(&root, &folder).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: selected.path.clone(),
                    object: selected.object,
                    kind: selected.kind,
                    created: selected.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        let page = stage.inventory(&read, None, 512).unwrap();
        evidence.append_inventory(None, &page).unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local))
            .unwrap()
            .with_mode(CleanupMode::Permanent);
        review.revalidate(summary.watermark).unwrap();
        let confirmed = ConfirmedIndexedReview(review);
        let mut refreshed = 0;
        let results = confirmed
            .execute_with(
                summary.watermark,
                |_| {
                    refreshed += 1;
                    Ok(())
                },
                |_| {},
                |path| {
                    if path == folder {
                        fs::write(folder.join("new-child"), b"new").unwrap();
                    }
                },
            )
            .unwrap();
        assert_eq!(refreshed, 1);
        assert!(results.execution_error.is_none());
        let items = results.items_page(None, 10).unwrap();
        assert_eq!(items.len(), 1);
        assert!(matches!(
            items[0].outcome,
            Some(super::super::CleanupOutcome::Failed(_))
        ));
        let names = results.names_page(items[0].target.owner, None, 10).unwrap();
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Changed)
                .count(),
            2
        );
        assert_eq!(
            names
                .iter()
                .filter(|name| name.state == IndexedNameState::Uncertain)
                .count(),
            1
        );
        assert!(!folder.join("first").exists());
        assert!(!folder.join("second").exists());
        assert!(folder.join("new-child").exists());
    }

    #[test]
    fn replacement_after_confirmation_is_refused_before_trash() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        fs::create_dir(&root).unwrap();
        let file = root.join("file");
        fs::write(&file, b"original").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let selected = read.by_path(&root, &file).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: selected.path.clone(),
                    object: selected.object,
                    kind: selected.kind,
                    created: selected.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local)).unwrap();
        review.revalidate(summary.watermark).unwrap();
        let confirmed = ConfirmedIndexedReview(review);
        let mut refreshed = false;
        let results = confirmed
            .execute_with(
                summary.watermark,
                |_| {
                    refreshed = true;
                    Ok(())
                },
                |_| {
                    fs::rename(&file, root.join("old-file")).unwrap();
                    fs::write(&file, b"replacement").unwrap();
                },
                |_| {},
            )
            .unwrap();
        assert!(!refreshed);
        let items = results.items_page(None, 1).unwrap();
        assert!(matches!(
            items[0].outcome,
            Some(super::super::CleanupOutcome::Changed(_))
        ));
        assert_eq!(fs::read(&file).unwrap(), b"replacement");
        assert_eq!(fs::read(root.join("old-file")).unwrap(), b"original");
    }

    #[test]
    fn new_descendant_is_refused_before_trash() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap().join("root");
        let folder = root.join("folder");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("old"), b"original").unwrap();
        let index = Index::open(temp.path().join("index")).unwrap();
        index
            .commit(&[index.scan(&root, |_| ControlFlow::Continue(())).unwrap()])
            .unwrap();
        let read = index.read().unwrap();
        let root_entry = read.by_path(&root, &root).unwrap().unwrap().entry;
        let selected = read.by_path(&root, &folder).unwrap().unwrap().entry;
        let mut stage = SelectionStage::new(
            temp.path(),
            root.clone(),
            root_entry.object,
            read.watermark(),
        )
        .unwrap();
        stage
            .append(
                0,
                &[SelectionMark {
                    path: selected.path,
                    object: selected.object,
                    kind: selected.kind,
                    created: selected.created_at,
                }],
            )
            .unwrap();
        let summary = stage.resolve(&read).unwrap();
        let mut evidence = IndexedEvidence::new(temp.path(), &summary).unwrap();
        evidence
            .append_marks(0, &stage.page(&read, 0, 512).unwrap())
            .unwrap();
        evidence
            .append_inventory(None, &stage.inventory(&read, None, 512).unwrap())
            .unwrap();
        let local = NativeCleanupRoot::capture(&root).unwrap();
        let review = IndexedReview::new(evidence, summary.watermark, Some(&local)).unwrap();
        review.revalidate(summary.watermark).unwrap();
        let confirmed = ConfirmedIndexedReview(review);
        let results = confirmed
            .execute_with(
                summary.watermark,
                |_| Ok(()),
                |_| {
                    fs::write(folder.join("new"), b"unreviewed").unwrap();
                },
                |_| {},
            )
            .unwrap();
        let items = results.items_page(None, 1).unwrap();
        assert!(matches!(
            items[0].outcome,
            Some(super::super::CleanupOutcome::Changed(_))
        ));
        assert_eq!(fs::read(folder.join("old")).unwrap(), b"original");
        assert_eq!(fs::read(folder.join("new")).unwrap(), b"unreviewed");
    }
}

#[cfg(test)]
mod mark_reason_tests {
    use super::*;

    #[test]
    fn reasons_union_deduplicates_and_rejected_batches_roll_back() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let revision = Revision(7);
        let mut marks = IndexedMarks::new(temp.path(), &root, revision).unwrap();
        let mark = SelectionMark {
            path: root.join("a"),
            object: None,
            kind: EntryKind::File,
            created: None,
        };
        marks
            .append_with_reasons(
                &root,
                revision,
                &[IndexedMarkWithReasons {
                    mark: mark.clone(),
                    reasons: vec!["Old cache".into(), "Large file".into()],
                }],
            )
            .unwrap();
        marks
            .append_with_reasons(
                &root,
                revision,
                &[IndexedMarkWithReasons {
                    mark: mark.clone(),
                    reasons: vec!["Old cache".into(), "Selected type".into()],
                }],
            )
            .unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(
            marks.reasons(&mark.path).unwrap(),
            ["Large file", "Old cache", "Selected type"]
        );
        let other = SelectionMark {
            path: root.join("b"),
            ..mark.clone()
        };
        let mut conflict = mark.clone();
        conflict.kind = EntryKind::Directory;
        assert!(
            marks
                .append_with_reasons(
                    &root,
                    revision,
                    &[
                        IndexedMarkWithReasons {
                            mark: other.clone(),
                            reasons: vec!["Other".into()]
                        },
                        IndexedMarkWithReasons {
                            mark: conflict,
                            reasons: vec!["Conflict".into()]
                        },
                    ]
                )
                .is_err()
        );
        assert_eq!(marks.len(), 1);
        assert!(marks.reasons(&other.path).unwrap().is_empty());
        let oversized = vec!["x".repeat(MAX_REASON_BYTES + 1)];
        assert!(
            marks
                .append_with_reasons(
                    &root,
                    revision,
                    &[IndexedMarkWithReasons {
                        mark: other.clone(),
                        reasons: oversized
                    }]
                )
                .is_err()
        );
        let too_many = (0..=MAX_REASONS_PER_PATH)
            .map(|n| format!("reason-{n}"))
            .collect();
        assert!(
            marks
                .append_with_reasons(
                    &root,
                    revision,
                    &[IndexedMarkWithReasons {
                        mark: other.clone(),
                        reasons: too_many
                    }]
                )
                .is_err()
        );
        assert_eq!(marks.len(), 1);
        assert!(marks.reasons(&other.path).unwrap().is_empty());
    }
}
