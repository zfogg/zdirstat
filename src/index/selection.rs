//! Disk-backed staging and exact revision-pinned accounting for marked paths.
use super::{
    Error, IndexedEntry, NativePath, Read, Revision,
    generated::{AppendSelectionMark, FindSelectionMark, ReadSelectionMark},
    queries::{self, ReadQuery, WriteQuery},
};
use crate::{
    accounting::{incomplete, sum},
    snapshot::{ByteSizes, Bytes, Coverage, Entry, EntryId, EntryKind, ObjectId},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::SystemTime,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionMark {
    #[serde(with = "crate::api::codec::path")]
    pub path: PathBuf,
    pub object: Option<ObjectId>,
    pub kind: EntryKind,
    #[serde(with = "crate::api::codec::optional_time")]
    pub created: Option<SystemTime>,
}
impl SelectionMark {
    fn matches(&self, entry: &Entry) -> bool {
        self.path == entry.path
            && self.object.is_some()
            && self.object == entry.object
            && self.kind == entry.kind
            && self.created == entry.created_at
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionResult {
    pub watermark: Revision,
    pub marks: u64,
    pub files: u64,
    pub directories: u64,
    pub other: u64,
    pub unresolved: u64,
    pub sizes: ByteSizes,
    /// This confirms indexed identities only; cleanup still requires its own review and revalidation.
    pub identities_resolved: bool,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectionMember {
    pub mark: SelectionMark,
    pub indexed: Option<IndexedEntry>,
    pub ancestry: Vec<IndexedEntry>,
}
#[derive(Debug, Serialize, Deserialize)]
pub struct SelectionPage {
    pub watermark: Revision,
    pub identities_resolved: bool,
    pub members: Vec<SelectionMember>,
    pub next: Option<u64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryEntry {
    /// The outermost selected entry containing this member.
    pub owner: EntryId,
    pub indexed: IndexedEntry,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryPage {
    pub watermark: Revision,
    pub entries: Vec<InventoryEntry>,
    pub next: Option<EntryId>,
    /// Only the final page certifies the stream was fully traversed.
    pub complete: bool,
}
#[derive(Debug)]
pub enum InventoryError {
    Index(Error),
    Incomplete(&'static str),
    Cancelled,
}
impl From<Error> for InventoryError {
    fn from(error: Error) -> Self {
        Self::Index(error)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelectionFinishPage {
    pub watermark: Revision,
    pub next: Option<u64>,
    /// Totals appear only once all marks have been processed.
    pub result: Option<SelectionResult>,
}
#[derive(Clone, Copy, Default)]
struct FinishTotals {
    files: u64,
    directories: u64,
    other: u64,
    unresolved: u64,
    sizes: Option<ByteSizes>,
}
#[derive(Default)]
struct FinishState {
    expected: u64,
    started: bool,
    totals: FinishTotals,
    last_request: Option<(u64, u32)>,
    last_page: Option<SelectionFinishPage>,
}
struct InventoryState {
    summary: Option<bool>,
    expected: Option<EntryId>,
    last_request: Option<(Option<EntryId>, u32)>,
    last_page: Option<InventoryPage>,
    finished: bool,
}
/// The backing file is private, deleted on drop, and grows with the marks rather than RAM.
pub struct SelectionStage {
    connection: rusqlite::Connection,
    _file: tempfile::TempPath,
    root: PathBuf,
    root_identity: Option<ObjectId>,
    watermark: Revision,
    count: u64,
    identities_resolved: Option<bool>,
    inventory: InventoryState,
    finish: FinishState,
}
impl SelectionStage {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub fn new(
        directory: &Path,
        root: PathBuf,
        root_identity: Option<ObjectId>,
        watermark: Revision,
    ) -> Result<Self, Error> {
        let file = tempfile::Builder::new()
            .prefix("zdirstat-selection-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let connection = rusqlite::Connection::open(&file)?;
        queries::batch(
            &connection,
            "CreateSelectionStage",
            include_str!("../../sql/selection_stage.sql"),
        )?;
        Ok(Self {
            connection,
            _file: file,
            root,
            root_identity,
            watermark,
            count: 0,
            identities_resolved: None,
            finish: FinishState::default(),
            inventory: InventoryState {
                summary: None,
                expected: None,
                last_request: None,
                last_page: None,
                finished: false,
            },
        })
    }
    pub fn check_revision(&self, read: &Read) -> Result<(), Error> {
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        Ok(())
    }
    pub fn count(&self) -> u64 {
        self.count
    }
    pub fn append(&mut self, offset: u64, marks: &[SelectionMark]) -> Result<(), Error> {
        if self.finish.started || self.identities_resolved.is_some() {
            return Err(Error::Invalid("selection is already finalized"));
        }
        if offset != self.count {
            return Err(Error::Invalid("selection batch offset mismatch"));
        }
        let end = self
            .count
            .checked_add(marks.len() as u64)
            .filter(|n| *n <= i64::MAX as u64)
            .ok_or(Error::Invalid("too many selection marks"))?;
        queries::batch(&self.connection, "BeginSelectionBatch", "BEGIN IMMEDIATE")?;
        let result = (|| {
            for (offset, mark) in marks.iter().enumerate() {
                let key = NativePath::new(&mark.path);
                let bytes = serde_json::to_vec(mark)
                    .map_err(|_| Error::Invalid("cannot encode selection mark"))?;
                let result = AppendSelectionMark::builder()
                    .position((self.count + offset as u64) as i64)
                    .path(&key.0)
                    .mark(&bytes)
                    .build()
                    .execute(&self.connection);
                match result {
                    Err(rusqlite::Error::SqliteFailure(code, _))
                        if code.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        return Err(Error::Invalid("duplicate selection path"));
                    }
                    Err(error) => return Err(error.into()),
                    Ok(_) => {}
                }
            }
            Ok::<_, Error>(())
        })();
        match result {
            Ok(()) => {
                if let Err(error) =
                    queries::batch(&self.connection, "CommitSelectionBatch", "COMMIT")
                {
                    let _ = queries::batch(&self.connection, "RollbackSelectionBatch", "ROLLBACK");
                    return Err(error.into());
                }
                self.count = end;
                Ok(())
            }
            Err(error) => {
                let _ = queries::batch(&self.connection, "RollbackSelectionBatch", "ROLLBACK");
                Err(error)
            }
        }
    }
    fn mark(&self, position: u64) -> Result<SelectionMark, Error> {
        let row = ReadSelectionMark::builder()
            .position(position as i64)
            .build()
            .one(&self.connection)?;
        serde_json::from_slice(&row.mark)
            .map_err(|_| Error::Invalid("invalid staged selection mark"))
    }
    fn marked(&self, path: &Path) -> Result<Option<SelectionMark>, Error> {
        let key = NativePath::new(path);
        let row = FindSelectionMark::builder()
            .path(&key.0)
            .build()
            .optional(&self.connection)?;
        row.map(|row| {
            serde_json::from_slice(&row.mark)
                .map_err(|_| Error::Invalid("invalid staged selection mark"))
        })
        .transpose()
    }
    fn entry(
        &self,
        read: &Read,
        mark: &SelectionMark,
        root_valid: bool,
    ) -> Result<Option<Entry>, Error> {
        if !root_valid
            || mark.path == self.root
            || !mark.path.starts_with(&self.root)
            || mark
                .path
                .components()
                .any(|component| component == std::path::Component::ParentDir)
        {
            return Ok(None);
        }
        let entry = read
            .by_path(&self.root, &mark.path)?
            .map(|row| row.entry)
            .filter(|entry| mark.matches(entry));
        let Some(entry) = entry else {
            return Ok(None);
        };
        let ancestry = read.ancestry(&self.root, entry.id)?;
        if ancestry
            .last()
            .is_none_or(|ancestor| ancestor.entry.path != self.root)
        {
            return Ok(None);
        }
        Ok(Some(entry))
    }
    pub fn page(&self, read: &Read, offset: u64, limit: u32) -> Result<SelectionPage, Error> {
        if self.identities_resolved.is_none() || offset > self.count || limit == 0 || limit > 512 {
            return Err(Error::Invalid("invalid selection page"));
        }
        if read.watermark() != self.watermark {
            return Err(Error::Conflict {
                expected: self.watermark,
                actual: read.watermark(),
            });
        }
        let root_valid = self.root_identity.is_some()
            && read.by_path(&self.root, &self.root)?.is_some_and(|row| {
                row.entry.object == self.root_identity && row.entry.kind == EntryKind::Directory
            });
        let end = self.count.min(offset.saturating_add(u64::from(limit)));
        let mut members = Vec::with_capacity((end - offset) as usize);
        for position in offset..end {
            let mark = self.mark(position)?;
            let indexed = match self.entry(read, &mark, root_valid)? {
                Some(entry) => read.entry(&self.root, entry.id)?,
                None => None,
            };
            let ancestry = match &indexed {
                Some(row) => read.ancestry(&self.root, row.entry.id)?,
                None => Vec::new(),
            };
            members.push(SelectionMember {
                mark,
                indexed,
                ancestry,
            });
        }
        Ok(SelectionPage {
            watermark: self.watermark,
            identities_resolved: self.identities_resolved.unwrap_or(false),
            members,
            next: (end < self.count).then_some(end),
        })
    }
    /// Stream the selected union once, in stable entry-ID order. Retrying the
    /// most recent request returns the same bounded page.
    pub fn inventory(
        &mut self,
        read: &Read,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<InventoryPage, InventoryError> {
        self.inventory_with(read, after, limit, &|| false)
    }

    pub fn inventory_with(
        &mut self,
        read: &Read,
        after: Option<EntryId>,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<InventoryPage, InventoryError> {
        self.inventory_impl(read, after, limit, cancelled, false)
    }

    /// Bounded selection accounting traversal; unlike cleanup inventory this
    /// retains partial/stale observations and non-file entries.
    pub fn summary_inventory_with(
        &mut self,
        read: &Read,
        after: Option<EntryId>,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<InventoryPage, InventoryError> {
        self.inventory_impl(read, after, limit, cancelled, true)
    }

    fn inventory_impl(
        &mut self,
        read: &Read,
        after: Option<EntryId>,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
        summary: bool,
    ) -> Result<InventoryPage, InventoryError> {
        if cancelled() {
            return Err(InventoryError::Cancelled);
        }
        self.check_revision(read)?;
        if self.identities_resolved != Some(true) {
            return Err(InventoryError::Incomplete(
                "selection identities are unresolved",
            ));
        }
        if limit == 0 || limit > 512 {
            return Err(Error::Invalid("invalid inventory page size").into());
        }
        if self.inventory.summary.is_some_and(|mode| mode != summary) {
            return Err(Error::Invalid("selection inventory mode changed").into());
        }
        self.inventory.summary = Some(summary);
        if self.inventory.last_request == Some((after, limit)) {
            return Ok(self
                .inventory
                .last_page
                .as_ref()
                .expect("cached inventory page")
                .clone());
        }
        if self.inventory.finished || after != self.inventory.expected {
            return Err(Error::Invalid("invalid inventory cursor").into());
        }
        let root = read
            .by_path(&self.root, &self.root)?
            .ok_or(InventoryError::Incomplete("indexed root is missing"))?;
        let root_object = root
            .entry
            .object
            .filter(|object| Some(*object) == self.root_identity)
            .ok_or(InventoryError::Incomplete("indexed root identity changed"))?;
        let mut scan_after = after;
        let mut entries = Vec::with_capacity(limit as usize);
        // Bound work even when the selection is sparse in a huge root. Empty
        // progress pages advance the scanned cursor without inventing evidence.
        let batch = read.entries_after(&self.root, scan_after, 512)?;
        let batch_len = batch.len();
        let mut scanned = 0;
        for indexed in batch {
            if cancelled() {
                return Err(InventoryError::Cancelled);
            }
            scanned += 1;
            scan_after = Some(indexed.entry.id);
            let mut selected = None;
            for path in
                indexed.entry.path.ancestors().take_while(|path| {
                    (summary || *path != self.root) && path.starts_with(&self.root)
                })
            {
                if cancelled() {
                    return Err(InventoryError::Cancelled);
                }
                if self.marked(path)?.is_some() {
                    selected = Some(path.to_path_buf());
                }
            }
            let Some(owner_path) = selected else {
                continue;
            };
            let owner = read
                .by_path(&self.root, &owner_path)?
                .ok_or(InventoryError::Incomplete("selected entry is missing"))?;
            let entry = &indexed.entry;
            if !summary
                && (entry.stale
                    || entry.coverage != Coverage::Complete
                    || !matches!(entry.kind, EntryKind::File | EntryKind::Directory)
                    || entry
                        .object
                        .is_none_or(|object| object.volume != root_object.volume))
            {
                return Err(InventoryError::Incomplete(
                    "selected subtree has incomplete or unsafe evidence",
                ));
            }
            if summary {
                entries.push(InventoryEntry {
                    owner: owner.entry.id,
                    indexed,
                });
                if entries.len() == limit as usize {
                    break;
                }
                continue;
            }
            let ancestry = read.ancestry(&self.root, entry.id)?;
            if ancestry
                .last()
                .is_none_or(|row| row.entry.path != self.root)
            {
                return Err(InventoryError::Incomplete(
                    "selected ancestry is incomplete",
                ));
            }
            for pair in ancestry.windows(2) {
                if pair[0].entry.path.parent() != Some(pair[1].entry.path.as_path()) {
                    return Err(InventoryError::Incomplete(
                        "selected ancestry is inconsistent",
                    ));
                }
            }
            for row in ancestry.iter().skip(1) {
                let parent = &row.entry;
                if parent.stale
                    || parent.kind != EntryKind::Directory
                    || parent
                        .object
                        .is_none_or(|object| object.volume != root_object.volume)
                {
                    return Err(InventoryError::Incomplete(
                        "selected ancestry lacks safe identity",
                    ));
                }
            }
            entries.push(InventoryEntry {
                owner: owner.entry.id,
                indexed,
            });
            if entries.len() == limit as usize {
                break;
            }
        }
        let more = scanned < batch_len || batch_len == 512;
        let next = if more { scan_after } else { None };
        let page = InventoryPage {
            watermark: self.watermark,
            entries,
            next,
            complete: !more,
        };
        self.inventory.last_request = Some((after, limit));
        self.inventory.expected = next;
        self.inventory.finished = !more;
        self.inventory.last_page = Some(page.clone());
        Ok(page)
    }
    /// Finalize at most `limit` marks. No totals are returned until the last page.
    pub fn resolve_page(
        &mut self,
        read: &Read,
        offset: u64,
        limit: u32,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<SelectionFinishPage, Error> {
        self.check_revision(read)?;
        if cancelled() {
            return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
        }
        if limit == 0 || limit > 512 {
            return Err(Error::Invalid("invalid selection finish page size"));
        }
        if self.finish.last_request == Some((offset, limit)) {
            return Ok(self
                .finish
                .last_page
                .as_ref()
                .expect("cached finish page")
                .clone());
        }
        if self.identities_resolved.is_some() || offset != self.finish.expected {
            return Err(Error::Invalid("invalid selection finish cursor"));
        }
        let root_valid = self.root_identity.is_some()
            && read.by_path(&self.root, &self.root)?.is_some_and(|row| {
                row.entry.object == self.root_identity && row.entry.kind == EntryKind::Directory
            });
        let end = self.count.min(offset.saturating_add(u64::from(limit)));
        let mut totals = self.finish.totals;
        for i in offset..end {
            if cancelled() {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
            }
            let mark = self.mark(i)?;
            match mark.kind {
                EntryKind::File => totals.files += 1,
                EntryKind::Directory => totals.directories += 1,
                _ => totals.other += 1,
            }
            let Some(entry) = self.entry(read, &mark, root_valid)? else {
                totals.unresolved += 1;
                continue;
            };
            let mut ancestor = entry.path.parent();
            let mut nested = false;
            while let Some(path) =
                ancestor.filter(|path| *path != self.root && path.starts_with(&self.root))
            {
                if cancelled() {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                if let Some(parent_mark) = self.marked(path)?
                    && self
                        .entry(read, &parent_mark, root_valid)?
                        .is_some_and(|parent| parent.kind == EntryKind::Directory)
                {
                    nested = true;
                    break;
                }
                ancestor = path.parent();
            }
            if nested {
                continue;
            }
            let value = if entry.stale || entry.coverage != Coverage::Complete {
                incomplete(entry.subtree_bytes)
            } else {
                entry.subtree_bytes
            };
            totals.sizes = Some(match totals.sizes {
                Some(old) => ByteSizes {
                    apparent: sum(old.apparent, value.apparent),
                    allocated: sum(old.allocated, value.allocated),
                },
                None => value,
            });
        }
        let result = if end == self.count {
            let mut sizes = totals.sizes.unwrap_or(ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            });
            if totals.unresolved > 0 {
                sizes = incomplete(sizes);
            }
            let identities_resolved = self.count > 0 && totals.unresolved == 0;
            self.identities_resolved = Some(identities_resolved);
            Some(SelectionResult {
                watermark: self.watermark,
                marks: self.count,
                files: totals.files,
                directories: totals.directories,
                other: totals.other,
                unresolved: totals.unresolved,
                sizes,
                identities_resolved,
            })
        } else {
            None
        };
        let page = SelectionFinishPage {
            watermark: self.watermark,
            next: (end < self.count).then_some(end),
            result,
        };
        self.finish.started = true;
        self.finish.totals = totals;
        self.finish.expected = end;
        self.finish.last_request = Some((offset, limit));
        self.finish.last_page = Some(page.clone());
        Ok(page)
    }

    /// Compatibility helper for local callers; remote clients should use bounded pages.
    pub fn resolve(&mut self, read: &Read) -> Result<SelectionResult, Error> {
        self.check_revision(read)?;
        if let Some(result) = self
            .finish
            .last_page
            .as_ref()
            .and_then(|page| page.result.clone())
        {
            return Ok(result);
        }
        loop {
            let page = self.resolve_page(read, self.finish.expected, 512, &|| false)?;
            if let Some(result) = page.result {
                return Ok(result);
            }
        }
    }
}
