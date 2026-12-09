//! A bounded, disk-backed copy of one revision's indexed review evidence.
//!
//! This store is review evidence only. It never authorizes filesystem mutation.
use crate::{
    api::{Client, SelectionInventoryRequest, SelectionPageRequest, SelectionSession},
    index::{
        Revision,
        selection::{
            InventoryEntry, InventoryPage, SelectionMember, SelectionPage, SelectionResult,
        },
    },
    snapshot::{Coverage, Entry, EntryId, EntryKind},
};
use rusqlite::{Connection, params};
use std::{io, path::Path};

const PAGE_LIMIT: usize = 512;

#[derive(Debug, thiserror::Error)]
pub enum IndexedEvidenceError {
    #[error(transparent)]
    Api(#[from] crate::api::Error),
    #[error(transparent)]
    Store(#[from] io::Error),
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
    connection: Connection,
    _file: tempfile::TempPath,
    watermark: Revision,
    summary: SelectionResult,
    marks: u64,
    expected_marks: u64,
    inventory_cursor: Option<EntryId>,
    root: Option<Entry>,
    marks_complete: bool,
    inventory_complete: bool,
}

impl IndexedEvidence {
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
             CREATE TABLE members (id BLOB PRIMARY KEY, owner BLOB NOT NULL, data BLOB NOT NULL);
             CREATE INDEX members_owner ON members(owner, id);",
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
                    "INSERT INTO members(id,owner,data) VALUES (?1,?2,?3)",
                    params![
                        key(item.indexed.entry.id).as_slice(),
                        key(item.owner).as_slice(),
                        encode(item)?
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

    /// Confirm that a revision is still current before using evidence for review.
    pub fn require_revision(&self, current: Revision) -> io::Result<()> {
        if !self.complete() || current != self.watermark {
            return Err(error("review evidence is incomplete or stale"));
        }
        Ok(())
    }
}
