//! Bounded, conservative replay checks for a frozen cleanup inventory.
//!
//! This does not own a subscription or fence execution. A successful replay
//! cannot authorize cleanup without a live receipt fence, a newly staged
//! matching inventory, and the existing native checks.

use std::{
    io,
    path::{Component, Path, PathBuf},
};

use rusqlite::{Connection, OptionalExtension, params};

use super::indexed_evidence::{
    IndexedEvidence, database, decode, encode, error, key, same_frozen_ancestor,
};
use crate::{
    api::{Client, SelectionSession, SemanticReplayPage},
    index::{EntryDelta, IndexedEntry, Revision, SemanticEvent, native_path_key},
    snapshot::{Coverage, EntryKind},
};

const PAGE: u32 = 128;
const MAX_CURSOR_BYTES: usize = 8192;

/// Tracks whether ordered semantic revisions preserve a frozen selection.
///
/// This is a conservative prerequisite only. It must be fed every page from
/// an authenticated, continuous source; a match is not an execution permit.
pub struct FrozenRevisionReplay {
    connection: Connection,
    _file: tempfile::TempPath,
    root: PathBuf,
    source: Option<(Client, SelectionSession)>,
    revision: Revision,
    ordinal: u64,
    cursor: Option<String>,
    invalid: bool,
    in_root: bool,
    seen_root: bool,
    reference: bool,
    in_scan: bool,
    root_scan: bool,
    subtree_scan: bool,
}

impl FrozenRevisionReplay {
    /// Copy identities and selected descendants into private disk-backed
    /// tables, in bounded pages. No later revision is accepted by this step.
    pub fn new(
        directory: &Path,
        evidence: &IndexedEvidence,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<Self> {
        check_cancelled(cancelled)?;
        if !evidence.complete() {
            return Err(error("review evidence is incomplete"));
        }
        let root = evidence
            .frozen_root()
            .ok_or_else(|| error("review root is unavailable"))?;
        if root.object.is_none() || root.stale || root.kind != EntryKind::Directory {
            return Err(error("review root identity is unavailable"));
        }
        let file = tempfile::Builder::new()
            .prefix("zdirstat-replay-proof-")
            .suffix(".sqlite")
            .tempfile_in(directory)?
            .into_temp_path();
        let mut connection = Connection::open(&file).map_err(database)?;
        connection.execute_batch(
            "CREATE TABLE protected (id BLOB PRIMARY KEY, path BLOB UNIQUE NOT NULL, data BLOB NOT NULL, selected INTEGER NOT NULL);
             CREATE TABLE objects (object BLOB PRIMARY KEY);",
        ).map_err(database)?;
        let mut offset = 0u64;
        loop {
            check_cancelled(cancelled)?;
            let marks = evidence.marks_page(offset, PAGE)?;
            if marks.is_empty() {
                break;
            }
            let tx = connection.transaction().map_err(database)?;
            for mark in &marks {
                for ancestor in &mark.ancestry {
                    check_cancelled(cancelled)?;
                    insert(&tx, ancestor, false)?;
                }
            }
            tx.commit().map_err(database)?;
            offset = offset
                .checked_add(marks.len() as u64)
                .ok_or_else(|| error("review mark count overflow"))?;
        }
        if offset != evidence.frozen_mark_count() {
            return Err(error("review mark count changed"));
        }
        let mut after = None;
        loop {
            check_cancelled(cancelled)?;
            let entries = evidence.inventory_page(after, PAGE)?;
            if entries.is_empty() {
                break;
            }
            let tx = connection.transaction().map_err(database)?;
            for entry in &entries {
                check_cancelled(cancelled)?;
                insert(&tx, &entry.indexed, true)?;
            }
            tx.commit().map_err(database)?;
            after = entries.last().map(|item| item.indexed.entry.id);
        }
        check_cancelled(cancelled)?;
        Ok(Self {
            connection,
            _file: file,
            root: root.path.clone(),
            source: evidence.frozen_source().cloned(),
            revision: evidence.watermark(),
            ordinal: 0,
            cursor: None,
            invalid: false,
            in_root: false,
            seen_root: false,
            reference: false,
            in_scan: false,
            root_scan: false,
            subtree_scan: false,
        })
    }

    /// The last fully validated revision. None also covers a partial page or
    /// any failed/cancelled replay; a caller must keep its live gate closed.
    pub fn revision(&self) -> Option<Revision> {
        (!self.invalid && self.ordinal == 0 && self.cursor.is_none()).then_some(self.revision)
    }

    pub(super) fn source_binding(&self) -> Option<(Client, SelectionSession)> {
        self.source.clone()
    }

    /// Permanently discard the proof after a gap, disconnect, or other loss
    /// of continuity. Reconnecting cannot restore this proof.
    pub fn invalidate(&mut self) {
        self.invalid = true;
    }

    /// Consume one response to the specified continuation. A failure is
    /// permanent; never reconnect or skip a failed revision on this proof.
    pub fn apply_page(
        &mut self,
        requested_cursor: Option<&str>,
        page: SemanticReplayPage,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<bool> {
        if self.invalid {
            return Err(error("frozen replay is invalid"));
        }
        let result = self.apply_page_inner(requested_cursor, page, cancelled);
        if result.is_err() {
            self.invalid = true;
        }
        result
    }

    fn apply_page_inner(
        &mut self,
        requested_cursor: Option<&str>,
        page: SemanticReplayPage,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<bool> {
        check_cancelled(cancelled)?;
        if self.revision.0.checked_add(1) != Some(page.revision.0)
            || page.ordinal != self.ordinal
            || requested_cursor != self.cursor.as_deref()
        {
            return Err(error("frozen replay sequence changed"));
        }
        let mut ended = false;
        for event in page.events {
            check_cancelled(cancelled)?;
            if ended {
                return Err(error("events follow frozen replay end"));
            }
            match event {
                SemanticEvent::Root { path }
                    if !self.in_root && !self.seen_root && path == self.root =>
                {
                    self.in_root = true;
                    self.seen_root = true;
                    self.reference = false;
                }
                SemanticEvent::Entry(delta) if self.in_root && !self.reference => {
                    self.check_delta(&delta, cancelled)?
                }
                SemanticEvent::Reference { .. } if self.in_root && !self.reference => {
                    self.reference = true
                }
                SemanticEvent::ScanBegin { subtree, .. }
                    if self.in_root && self.reference && !self.in_scan =>
                {
                    if subtree.is_none() {
                        if self.root_scan || self.subtree_scan {
                            return Err(error("invalid frozen scan order"));
                        }
                        self.root_scan = true;
                    } else if subtree.as_ref().is_some_and(|subtree| {
                        subtree.path.starts_with(&self.root)
                            && !subtree
                                .path
                                .components()
                                .any(|part| matches!(part, Component::ParentDir))
                    }) {
                        self.subtree_scan = true;
                    } else {
                        return Err(error("frozen subtree is outside the source"));
                    }
                    self.in_scan = true;
                }
                SemanticEvent::ScanEnd if self.in_root && self.in_scan => self.in_scan = false,
                SemanticEvent::RootEnd if self.in_root && self.reference && !self.in_scan => {
                    self.in_root = false
                }
                SemanticEvent::End if !self.in_root && !self.in_scan && self.seen_root => {
                    ended = true
                }
                _ => {
                    return Err(error(
                        "frozen replay contains an unresolved or invalid event",
                    ));
                }
            }
        }
        check_cancelled(cancelled)?;
        if ended {
            if page.next.is_some() {
                return Err(error("frozen replay ended before its last page"));
            }
            self.revision = page.revision;
            self.ordinal = 0;
            self.cursor = None;
            self.seen_root = false;
            self.reference = false;
            self.root_scan = false;
            self.subtree_scan = false;
            return Ok(true);
        }
        let next = page
            .next
            .filter(|next| !next.is_empty() && next.len() <= MAX_CURSOR_BYTES)
            .ok_or_else(|| error("frozen replay continuation is missing"))?;
        if Some(next.as_str()) == requested_cursor {
            return Err(error("frozen replay cursor did not advance"));
        }
        self.ordinal = self
            .ordinal
            .checked_add(1)
            .ok_or_else(|| error("frozen replay ordinal overflow"))?;
        self.cursor = Some(next);
        Ok(false)
    }

    fn check_delta(&self, delta: &EntryDelta, cancelled: &impl Fn() -> bool) -> io::Result<()> {
        check_cancelled(cancelled)?;
        let EntryDelta::Upsert(new) = delta else {
            // An untracked removal can be an unobserved hard-link or ancestor.
            return Err(error("frozen replay contains a removal"));
        };
        let entry = &new.entry;
        if !entry.path.starts_with(&self.root)
            || entry
                .path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
            || entry.object.is_none()
            || entry.stale
            || entry.coverage != Coverage::Complete
            || new.direct_coverage != Coverage::Complete
            || !matches!(entry.kind, EntryKind::File | EntryKind::Directory)
        {
            return Err(error("frozen replay contains incomplete evidence"));
        }
        let prior: Option<(Vec<u8>, bool)> = self
            .connection
            .query_row(
                "SELECT data, selected FROM protected WHERE id = ?1",
                [key(entry.id).as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(database)?;
        if let Some((bytes, selected)) = prior {
            let prior: IndexedEntry = decode(&bytes)?;
            // Even matching metadata cannot prove that a selected file's
            // contents were not changed and restored between observations.
            if selected {
                return Err(error("frozen selected member was updated"));
            }
            let unchanged = prior.direct_coverage == new.direct_coverage
                && same_frozen_ancestor(&prior.entry, entry);
            return if unchanged {
                Ok(())
            } else {
                Err(error("frozen identity or selected member changed"))
            };
        }
        let parent = entry
            .parent
            .ok_or_else(|| error("untracked entry has no parent"))?;
        let protected_parent: Option<(Vec<u8>, bool)> = self
            .connection
            .query_row(
                "SELECT data, selected FROM protected WHERE id = ?1",
                [key(parent).as_slice()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(database)?;
        let (bytes, selected) =
            protected_parent.ok_or_else(|| error("untracked parent cannot be verified"))?;
        let parent: IndexedEntry = decode(&bytes)?;
        if parent.entry.kind != EntryKind::Directory
            || entry.path.parent() != Some(parent.entry.path.as_path())
            || selected
        {
            return Err(error("frozen parent or selected directory changed"));
        }
        for (depth, path) in entry.path.ancestors().enumerate() {
            check_cancelled(cancelled)?;
            let prior: Option<(Vec<u8>, bool)> = self
                .connection
                .query_row(
                    "SELECT data, selected FROM protected WHERE path = ?1",
                    [native_path_key(path)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(database)?;
            if let Some((bytes, selected)) = prior {
                let prior: IndexedEntry = decode(&bytes)?;
                if depth == 0 || (selected && prior.entry.kind == EntryKind::Directory) {
                    return Err(error("frozen path or selected directory changed"));
                }
            }
            if path == self.root {
                break;
            }
        }
        let object = encode(
            &entry
                .object
                .ok_or_else(|| error("frozen identity is unavailable"))?,
        )?;
        let overlaps: bool = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE object = ?1)",
                [object],
                |row| row.get(0),
            )
            .map_err(database)?;
        if overlaps {
            return Err(error("frozen object gained another path"));
        }
        Ok(())
    }
}

fn insert(
    tx: &rusqlite::Transaction<'_>,
    indexed: &IndexedEntry,
    selected: bool,
) -> io::Result<()> {
    let entry = &indexed.entry;
    let object = entry
        .object
        .ok_or_else(|| error("protected identity is unavailable"))?;
    let bytes = encode(indexed)?;
    let old: Option<Vec<u8>> = tx
        .query_row(
            "SELECT data FROM protected WHERE id = ?1",
            [key(entry.id).as_slice()],
            |row| row.get(0),
        )
        .optional()
        .map_err(database)?;
    if let Some(old) = old {
        if decode::<IndexedEntry>(&old)? != *indexed {
            return Err(error("protected identity is inconsistent"));
        }
        if selected {
            tx.execute(
                "UPDATE protected SET selected = 1 WHERE id = ?1",
                [key(entry.id).as_slice()],
            )
            .map_err(database)?;
        }
    } else {
        tx.execute(
            "INSERT INTO protected(id,path,data,selected) VALUES (?1,?2,?3,?4)",
            params![
                key(entry.id).as_slice(),
                native_path_key(&entry.path),
                bytes,
                selected
            ],
        )
        .map_err(database)?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO objects(object) VALUES (?1)",
        [encode(&object)?],
    )
    .map_err(database)?;
    Ok(())
}

fn check_cancelled(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "frozen replay cancelled",
        ))
    } else {
        Ok(())
    }
}
