//! Atomic, bounded state for applying semantic index commits to a paged view.
//!
//! The caller streams a whole revision inside one transaction and publishes
//! only after `finish`. Untracked same-root changes invalidate the page: a
//! remove record has no old parent, so treating it as unrelated is unsafe.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, params};

use crate::{
    index::{EntryDelta, IndexedEntry, Revision},
    snapshot::{Entry, EntryId, EntryKind},
};

pub const MAX_PAGE: usize = 256;
pub const MAX_TRACKED: usize = 4353; // page, ancestry and focused entry

#[derive(Clone, Debug)]
struct Tracked {
    /// Retained after deletion so an ID reused in a later revision cannot
    /// silently become the selected object.
    identity: Entry,
    current: Option<IndexedEntry>,
    current_identity: Option<Entry>,
    disappeared: bool,
    replaced: bool,
    moved: bool,
    unresolved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityChange {
    pub id: EntryId,
    pub disappeared: bool,
    pub replaced: bool,
    pub moved: bool,
    pub unresolved: bool,
}

/// A page plus a bounded set of ancestor and focused identities.
///
/// Before replacing this projection after a page refresh or an interest
/// change, the host must consume its sticky identity changes. Run transactions
/// on a worker: duplicate checking uses a temporary on-disk SQLite database.
pub struct PagedProjection {
    root: PathBuf,
    revision: Revision,
    tracked: BTreeMap<EntryId, Tracked>,
    page_ids: BTreeSet<EntryId>,
    page_dirty: bool,
    metadata_dirty: bool,
    seen: Connection,
    _seen_file: tempfile::TempPath,
}

impl PagedProjection {
    pub fn new(
        directory: &Path,
        root: PathBuf,
        revision: Revision,
        page_directory: EntryId,
        page: Vec<IndexedEntry>,
        identities: Vec<IndexedEntry>,
    ) -> io::Result<Self> {
        if !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            || page.len() > MAX_PAGE
            || page.len().saturating_add(identities.len()) > MAX_TRACKED
        {
            return Err(invalid("invalid paged projection bounds"));
        }
        let mut tracked = BTreeMap::new();
        let mut page_ids = BTreeSet::from([page_directory]);
        for item in page {
            if item.entry.parent != Some(page_directory) {
                return Err(invalid("page entry is not a direct child"));
            }
            page_ids.insert(item.entry.id);
            insert_initial(&mut tracked, &root, item)?;
        }
        for item in identities {
            insert_initial(&mut tracked, &root, item)?;
        }
        if !tracked
            .get(&page_directory)
            .is_some_and(|value| value.identity.kind == EntryKind::Directory)
        {
            return Err(invalid("page directory is not tracked"));
        }
        let file = tempfile::Builder::new()
            .prefix("zdirstat-projection-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let seen = Connection::open(&file).map_err(database)?;
        seen.execute_batch("CREATE TABLE roots(path BLOB PRIMARY KEY); CREATE TABLE entries(root BLOB NOT NULL, id BLOB NOT NULL, PRIMARY KEY(root,id));").map_err(database)?;
        Ok(Self {
            root,
            revision,
            tracked,
            page_ids,
            page_dirty: false,
            metadata_dirty: false,
            seen,
            _seen_file: file,
        })
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }
    pub fn page_dirty(&self) -> bool {
        self.page_dirty
    }
    /// The host must refresh reference time, scan results, issues and coverage
    /// at the committed revision before presenting them as current.
    pub fn metadata_dirty(&self) -> bool {
        self.metadata_dirty
    }
    /// The host must abort and replay an in-flight revision before changing
    /// interests to an ID outside this set.
    pub fn tracks(&self, id: EntryId) -> bool {
        self.tracked.contains_key(&id)
    }
    /// Replace auxiliary focus/mark interests from evidence pinned to the
    /// currently applied revision. The caller must first replay from the
    /// displayed identity's revision if that is older. Sticky changes and
    /// visible page identities survive replacement until the host consumes them.
    pub fn replace_interests(
        &mut self,
        revision: Revision,
        interests: Vec<IndexedEntry>,
    ) -> io::Result<()> {
        if revision != self.revision || interests.len() > MAX_TRACKED {
            return Err(invalid("stale or oversized projection interests"));
        }
        let mut next = self.tracked.clone();
        let requested: BTreeSet<_> = interests.iter().map(|entry| entry.entry.id).collect();
        next.retain(|id, item| {
            self.page_ids.contains(id)
                || requested.contains(id)
                || item.disappeared
                || item.replaced
                || item.moved
                || item.unresolved
        });
        for item in interests {
            if let Some(old) = next.get_mut(&item.entry.id) {
                if old.current_identity.as_ref() != Some(&item.entry)
                    || old.current.as_ref().is_some_and(|current| current != &item)
                {
                    return Err(invalid("interest differs from applied evidence"));
                }
                old.current = Some(item);
            } else {
                insert_initial(&mut next, &self.root, item)?;
            }
        }
        if next.len() > MAX_TRACKED {
            return Err(invalid("too many projection interests"));
        }
        self.tracked = next;
        Ok(())
    }

    /// Track identities already observed at this exact revision without
    /// inventing indexed metadata for a partial tree projection.
    pub fn replace_identity_interests(
        &mut self,
        revision: Revision,
        interests: Vec<Entry>,
    ) -> io::Result<()> {
        if revision != self.revision || interests.len() > MAX_TRACKED {
            return Err(invalid("stale or oversized projection interests"));
        }
        let mut next = self.tracked.clone();
        let requested: BTreeSet<_> = interests.iter().map(|entry| entry.id).collect();
        next.retain(|id, item| {
            self.page_ids.contains(id)
                || requested.contains(id)
                || item.disappeared
                || item.replaced
                || item.moved
                || item.unresolved
        });
        for entry in interests {
            if !entry.path.starts_with(&self.root)
                || entry
                    .path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return Err(invalid("interest is outside projection root"));
            }
            if let Some(old) = next.get(&entry.id) {
                if old.current_identity.as_ref() != Some(&entry) {
                    return Err(invalid("interest differs from applied evidence"));
                }
            } else {
                next.insert(
                    entry.id,
                    Tracked {
                        identity: entry.clone(),
                        current: None,
                        current_identity: Some(entry),
                        disappeared: false,
                        replaced: false,
                        moved: false,
                        unresolved: false,
                    },
                );
            }
        }
        if next.len() > MAX_TRACKED {
            return Err(invalid("too many projection interests"));
        }
        self.tracked = next;
        Ok(())
    }
    pub fn entry(&self, id: EntryId) -> Option<&IndexedEntry> {
        self.tracked.get(&id)?.current.as_ref()
    }
    /// Identity-only interests retain the exact Entry without indexed data.
    pub fn identity_entry(&self, id: EntryId) -> Option<&Entry> {
        self.tracked.get(&id)?.current_identity.as_ref()
    }
    /// Only expose an identity for actions while it still matches the original.
    pub fn verified_entry(&self, id: EntryId) -> Option<&IndexedEntry> {
        let tracked = self.tracked.get(&id)?;
        let current = tracked.current.as_ref()?;
        (!tracked.disappeared
            && !tracked.replaced
            && !tracked.unresolved
            && same_object(&tracked.identity, &current.entry))
        .then_some(current)
    }

    /// Sticky transitions survive any number of committed frames until the
    /// host explicitly acknowledges them after reconciling its selection.
    pub fn identity_changes(&self) -> Vec<IdentityChange> {
        self.tracked
            .iter()
            .filter_map(|(&id, item)| {
                (item.disappeared || item.replaced || item.moved || item.unresolved).then_some(
                    IdentityChange {
                        id,
                        disappeared: item.disappeared,
                        replaced: item.replaced,
                        moved: item.moved,
                        unresolved: item.unresolved,
                    },
                )
            })
            .collect()
    }
    /// Clear only after the terminal has observed the latest committed epoch.
    /// A stale acknowledgement must not erase transitions from a later commit.
    pub fn acknowledge_identity_changes_at(&mut self, revision: Revision) -> bool {
        if revision != self.revision {
            return false;
        }
        for item in self.tracked.values_mut() {
            item.disappeared = false;
            item.replaced = false;
            item.moved = false;
            item.unresolved = false;
        }
        true
    }

    /// An irrecoverable history gap cannot prove that any tracked identity
    /// survived the missing revisions. Preserve the old frame as unresolved.
    pub fn invalidate_all(&mut self) {
        for item in self.tracked.values_mut() {
            item.unresolved = true;
        }
        self.page_dirty = true;
    }

    pub fn begin(&mut self, revision: Revision) -> io::Result<ProjectionTransaction<'_>> {
        if self.revision.0.checked_add(1) != Some(revision.0) {
            return Err(invalid("nonconsecutive revision"));
        }
        if let Err(error) = self
            .seen
            .execute_batch("BEGIN IMMEDIATE; DELETE FROM entries; DELETE FROM roots;")
        {
            // BEGIN may already have succeeded when a later statement fails.
            // Leave the connection reusable for a retry of this revision.
            let _ = self.seen.execute_batch("ROLLBACK");
            return Err(database(error));
        }
        let tracked = self.tracked.clone();
        let dirty = self.page_dirty;
        let metadata_dirty = self.metadata_dirty;
        Ok(ProjectionTransaction {
            owner: self,
            revision,
            tracked,
            dirty,
            metadata_dirty,
            root: None,
            poisoned: false,
            committed: false,
        })
    }
}

fn insert_initial(
    tracked: &mut BTreeMap<EntryId, Tracked>,
    root: &Path,
    item: IndexedEntry,
) -> io::Result<()> {
    if !item.entry.path.starts_with(root)
        || item
            .entry
            .path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(invalid("projection entry is outside root"));
    }
    if let Some(old) = tracked.get(&item.entry.id) {
        if old.current.as_ref() != Some(&item) {
            return Err(invalid("conflicting projection identity"));
        }
        return Ok(());
    }
    tracked.insert(
        item.entry.id,
        Tracked {
            identity: item.entry.clone(),
            current_identity: Some(item.entry.clone()),
            current: Some(item),
            disappeared: false,
            replaced: false,
            moved: false,
            unresolved: false,
        },
    );
    Ok(())
}

pub struct ProjectionTransaction<'a> {
    owner: &'a mut PagedProjection,
    revision: Revision,
    tracked: BTreeMap<EntryId, Tracked>,
    dirty: bool,
    metadata_dirty: bool,
    root: Option<PathBuf>,
    poisoned: bool,
    committed: bool,
}

impl ProjectionTransaction<'_> {
    /// Each root boundary carries a reference time and can carry completed
    /// root or subtree scan metadata. Even without entries, conservatively
    /// invalidate metadata (including issues and coverage) for this root.
    pub fn begin_root(&mut self, root: &Path) -> io::Result<()> {
        let result = self.begin_root_inner(root);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    fn begin_root_inner(&mut self, root: &Path) -> io::Result<()> {
        if self.poisoned
            || self.root.is_some()
            || !root.is_absolute()
            || root
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(invalid("invalid root boundary"));
        }
        let key = crate::index::native_path_key(root);
        self.owner
            .seen
            .execute("INSERT INTO roots(path) VALUES (?1)", [key])
            .map_err(database)?;
        if root == self.owner.root {
            self.metadata_dirty = true;
            self.dirty = true;
        }
        self.root = Some(root.to_path_buf());
        Ok(())
    }
    pub fn push(&mut self, delta: &EntryDelta) -> io::Result<()> {
        let result = self.push_inner(delta);
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    fn push_inner(&mut self, delta: &EntryDelta) -> io::Result<()> {
        let root = self
            .root
            .as_ref()
            .filter(|_| !self.poisoned)
            .ok_or_else(|| invalid("missing root boundary"))?;
        let id = match delta {
            EntryDelta::Upsert(entry) => entry.entry.id,
            EntryDelta::Remove(id) => *id,
        };
        self.owner
            .seen
            .execute(
                "INSERT INTO entries(root,id) VALUES (?1,?2)",
                params![
                    crate::index::native_path_key(root),
                    id.0.to_be_bytes().as_slice()
                ],
            )
            .map_err(database)?;
        if let EntryDelta::Upsert(entry) = delta
            && (!entry.entry.path.starts_with(root)
                || entry
                    .entry
                    .path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir)))
        {
            return Err(invalid("delta is outside root"));
        }
        if root != &self.owner.root {
            return Ok(());
        }
        let Some(tracked) = self.tracked.get_mut(&id) else {
            self.dirty = true;
            return Ok(());
        };
        match delta {
            EntryDelta::Remove(_) => {
                tracked.current = None;
                tracked.current_identity = None;
                tracked.disappeared = true;
                self.dirty = true;
            }
            EntryDelta::Upsert(entry) => {
                if !same_object(&tracked.identity, &entry.entry) {
                    tracked.replaced = true;
                } else if tracked.identity.path != entry.entry.path
                    || tracked.identity.parent != entry.entry.parent
                {
                    tracked.moved = true;
                }
                if tracked.current.as_ref() != Some(entry.as_ref()) {
                    self.dirty = true;
                }
                tracked.current = Some((**entry).clone());
                tracked.current_identity = Some(entry.entry.clone());
            }
        }
        Ok(())
    }
    pub fn end_root(&mut self) -> io::Result<()> {
        if self.poisoned || self.root.take().is_none() {
            self.poisoned = true;
            return Err(invalid("missing root boundary"));
        }
        Ok(())
    }
    pub fn finish(mut self) -> io::Result<()> {
        if self.poisoned || self.root.is_some() {
            return Err(invalid("incomplete projection transaction"));
        }
        self.owner.seen.execute_batch("COMMIT").map_err(database)?;
        self.owner.revision = self.revision;
        self.owner.tracked = std::mem::take(&mut self.tracked);
        self.owner.page_dirty = self.dirty;
        self.owner.metadata_dirty = self.metadata_dirty;
        self.committed = true;
        Ok(())
    }
}

impl Drop for ProjectionTransaction<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.owner.seen.execute_batch("ROLLBACK");
        }
    }
}

fn same_object(old: &Entry, new: &Entry) -> bool {
    old.id == new.id
        && old.kind == new.kind
        && old.object.is_some()
        && old.object == new.object
        && old.created_at == new.created_at
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn database(error: rusqlite::Error) -> io::Error {
    io::Error::other(error)
}
