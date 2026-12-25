use super::{
    EXTENSION_SCHEMA_VERSION, MAX_ANCESTORS, MAX_ENTRIES, MAX_PAYLOAD_BYTES, MAX_ROOTS, NativePath,
    PathResolver, Record, by_id, by_path, charge_payload, check_page, children, descendants_range,
    extension_key, join_native, normalized, record, root_id_for, root_revision, schema_version,
    subtree,
};
use crate::index::{
    EntryId, Error, IndexedEntry, Read, Revision,
    generated::{
        ListRootTypeKeys, ListRoots, PageChildren, PageCommitObjectAliases, PageEntries,
        PageExtensionEntries, PagePreviousChildren,
    },
    queries::ReadQuery,
};
use crate::snapshot::{EntryKind, ObjectId, Snapshot};
use std::{
    ffi::OsStr,
    ops::ControlFlow,
    path::{Path, PathBuf},
    time::SystemTime,
};

impl Read {
    pub fn roots(&self) -> Result<Vec<PathBuf>, Error> {
        ListRoots::builder()
            .limit(i64::from(MAX_ROOTS) + 1)
            .build()
            .map_bounded(&self.connection, MAX_ROOTS, |row| {
                NativePath(row.path).decode()
            })
    }

    pub fn root_revision(&self, root: &Path) -> Result<Revision, Error> {
        root_revision(&self.connection, &NativePath::new(&normalized(root)?))
    }

    pub fn root_reference(&self, root: &Path) -> Result<Option<SystemTime>, Error> {
        self.reference_at(root)
    }

    pub fn by_path(&self, root: &Path, path: &Path) -> Result<Option<IndexedEntry>, Error> {
        by_path(
            &self.connection,
            &NativePath::new(&normalized(root)?),
            &NativePath::new(&normalized(path)?),
        )?
        .map(Record::indexed)
        .transpose()
    }

    pub fn entry(&self, root: &Path, id: EntryId) -> Result<Option<IndexedEntry>, Error> {
        by_id(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .map(Record::indexed)
            .transpose()
    }

    /// Return a bounded set of indexed paths for one filesystem object.
    /// Callers must establish coverage and the source volume before treating
    /// an empty result as evidence that the object is outside the root.
    pub(crate) fn paths_for_object(
        &self,
        root: &Path,
        object: ObjectId,
        limit: u32,
    ) -> Result<Vec<PathBuf>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let key = bincode::serialize(&object)?;
        PageCommitObjectAliases::builder()
            .root(&root.0)
            .object_key(Some(&key))
            .after(0)
            .limit(i64::from(limit) + 1)
            .build()
            .map_bounded(&self.connection, limit, |row| {
                let id = EntryId(
                    u64::try_from(row.id).map_err(|_| Error::Invalid("invalid alias entry ID"))?,
                );
                by_id(&self.connection, &root, id)?
                    .ok_or(Error::Invalid("index alias is missing"))?
                    .path
                    .decode()
            })
    }

    pub fn children(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        children(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .into_iter()
            .map(Record::indexed)
            .collect()
    }

    /// Includes the requested node and returns it and its descendants in entry-ID order.
    pub fn subtree(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        subtree(&self.connection, &NativePath::new(&normalized(root)?), id)?
            .into_iter()
            .map(Record::indexed)
            .collect()
    }

    /// Read a stable page of one root in ascending entry-ID order. Pass the last
    /// returned ID as the next cursor and keep the same Read for every page.
    pub fn entries_after(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        let mut resolver = PathResolver::default();
        PageEntries::builder()
            .root(&root.0)
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                resolver
                    .record(&self.connection, row.id, row.path, row.parent, &row.data)?
                    .indexed()
            })
    }

    /// Visit a bounded ID-ordered page without materializing all its entries.
    pub(crate) fn visit_entries_after<E: From<Error>>(
        &self,
        root: &Path,
        after: Option<EntryId>,
        limit: u32,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, E>,
    ) -> Result<(), E> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        let mut resolver = PathResolver::default();
        PageEntries::builder()
            .root(&root.0)
            .after(cursor)
            .limit(limit.into())
            .build()
            .visit(&self.connection, |row| {
                visit(
                    resolver
                        .record(&self.connection, row.id, row.path, row.parent, &row.data)?
                        .indexed()?,
                )
            })
    }

    /// Page a directory's direct children in entry-ID order within this pinned read.
    /// The parent entry provides the recursive rollup without reading its children.
    pub fn children_after(
        &self,
        root: &Path,
        directory: EntryId,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let directory =
            i64::try_from(directory.0).map_err(|_| Error::Invalid("invalid directory entry ID"))?;
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        let mut resolver = PathResolver::default();
        let parent_path = resolver.resolve_id(&self.connection, directory)?;
        PageChildren::builder()
            .root(&root.0)
            .directory(Some(directory))
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                let full = join_native(&parent_path, &NativePath(row.path));
                record(row.id, full.0, row.parent, &row.data)?.indexed()
            })
    }

    /// Read the nearest children preceding a cursor, in descending ID order.
    pub(crate) fn children_before(
        &self,
        root: &Path,
        directory: EntryId,
        before: EntryId,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let directory =
            i64::try_from(directory.0).map_err(|_| Error::Invalid("invalid directory entry ID"))?;
        let before = i64::try_from(before.0).unwrap_or(i64::MAX);
        let mut resolver = PathResolver::default();
        let parent_path = resolver.resolve_id(&self.connection, directory)?;
        PagePreviousChildren::builder()
            .root(&root.0)
            .directory(Some(directory))
            .before(before)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                let full = join_native(&parent_path, &NativePath(row.path));
                record(row.id, full.0, row.parent, &row.data)?.indexed()
            })
    }

    /// Visit entries in the native database path order, starting at an inclusive
    /// path key. A scope limits the indexed range to the exact path and its
    /// descendants. Returns false if that scope has no committed entry.
    pub(crate) fn visit_query_entries<E: From<Error>>(
        &self,
        root: &Path,
        scope: Option<&Path>,
        start: Option<&[u8]>,
        visit: &mut dyn FnMut(IndexedEntry) -> Result<ControlFlow<()>, E>,
    ) -> Result<bool, E> {
        use rusqlite::OptionalExtension;
        let root = NativePath::new(&normalized(root)?);
        let Some(root_id) = root_id_for(&self.connection, &root)? else {
            return Ok(scope.is_none());
        };
        let start = start.unwrap_or_default();
        let start_entry = if let Some(scope) = scope {
            let scope = normalized(scope)?;
            let key = NativePath::new(&scope);
            let Some(exact) = by_path(&self.connection, &root, &key)? else {
                return Ok(false);
            };
            exact
        } else {
            let Some((id, name, parent, data)) = self
                .connection
                .prepare_cached(
                    "SELECT id, name, parent, data FROM entries WHERE root_id = ?1 AND parent IS NULL",
                )
                .map_err(Error::from)?
                .query_row([root_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .optional()
                .map_err(Error::from)?
            else {
                return Ok(true);
            };
            record(id, name, parent, &data)?
        };

        let mut stack: Vec<(Option<Record>, NativePath, bool)> = Vec::new();
        let start_id = start_entry.id.0 as i64;
        let start_path = start_entry.path.clone();
        if start_entry.path.0.as_slice() >= start && visit(start_entry.indexed()?)?.is_break() {
            return Ok(true);
        }
        // Push root children onto stack
        let mut child_stmt = self
            .connection
            .prepare_cached(
                "SELECT id, name, parent, data FROM entries WHERE root_id = ?1 AND parent = ?2",
            )
            .map_err(Error::from)?;

        enum Frame {
            Entry(Box<Record>),
            ExpandDir(i64, NativePath),
        }
        let mut dfs: Vec<Frame> = vec![Frame::ExpandDir(start_id, start_path)];
        while let Some(frame) = dfs.pop() {
            match frame {
                Frame::Entry(rec) => {
                    let is_dir = rec.data.metadata.kind == EntryKind::Directory;
                    let rec_id = rec.id.0 as i64;
                    let rec_path = rec.path.clone();
                    if rec_path.0.as_slice() >= start && visit(rec.indexed()?)?.is_break() {
                        return Ok(true);
                    }
                    if is_dir {
                        dfs.push(Frame::ExpandDir(rec_id, rec_path));
                    }
                }
                Frame::ExpandDir(dir_id, dir_path) => {
                    let mut rows = child_stmt
                        .query(rusqlite::params![root_id, dir_id])
                        .map_err(Error::from)?;
                    let mut batch = Vec::new();
                    while let Some(row) = rows.next().map_err(Error::from)? {
                        let id: i64 = row.get(0).map_err(Error::from)?;
                        let name: Vec<u8> = row.get(1).map_err(Error::from)?;
                        let parent: Option<i64> = row.get(2).map_err(Error::from)?;
                        let data: Vec<u8> = row.get(3).map_err(Error::from)?;
                        let full = join_native(&dir_path, &NativePath(name));
                        batch.push(record(id, full.0, parent, &data)?);
                    }
                    batch.sort_by(|a, b| a.path.0.cmp(&b.path.0));
                    for rec in batch.into_iter().rev() {
                        if rec.path.0.as_slice() < start {
                            if rec.data.metadata.kind == EntryKind::Directory {
                                let (lower, upper) = descendants_range(&rec.path.decode()?);
                                if start < upper.as_slice()
                                    && (start >= lower.as_slice() || rec.path.0.as_slice() >= start)
                                {
                                    dfs.push(Frame::ExpandDir(rec.id.0 as i64, rec.path));
                                }
                            }
                            continue;
                        }
                        dfs.push(Frame::Entry(Box::new(rec)));
                    }
                }
            }
        }
        let _ = &mut stack;
        Ok(true)
    }

    /// Count entries whose subtree measurement is unknown in a pinned scope.
    /// The scan uses bounded memory and can be interrupted between records.
    pub fn count_unknown_in_scope(
        &self,
        root: &Path,
        scope: &Path,
        metric: crate::snapshot::ByteMetric,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<usize>, Error> {
        self.count_unknown_in_scope_with(root, scope, metric, cancelled, &mut |_| {})
    }

    pub(crate) fn count_unknown_in_scope_with(
        &self,
        root: &Path,
        scope: &Path,
        metric: crate::snapshot::ByteMetric,
        cancelled: &dyn Fn() -> bool,
        inspect: &mut dyn FnMut(&IndexedEntry),
    ) -> Result<Option<usize>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("map scope is outside its indexed root"));
        }
        let check = || -> Result<(), Error> {
            if cancelled() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "map size count cancelled",
                )
                .into())
            } else {
                Ok(())
            }
        };
        check()?;
        let mut count = 0_usize;
        let found =
            self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
                check()?;
                inspect(&indexed);
                if indexed.entry.subtree_bytes.get(metric) == crate::snapshot::Bytes::Unknown {
                    count = count
                        .checked_add(1)
                        .ok_or(Error::Invalid("map unknown count overflow"))?;
                }
                Ok(ControlFlow::Continue(()))
            })?;
        check()?;
        Ok(found.then_some(count))
    }

    /// Page regular files by their classified suffix, without the leading dot.
    /// Pass None for the No extension group. Continue with the last entry ID on
    /// the same pinned read to keep pagination consistent.
    pub fn entries_by_extension(
        &self,
        root: &Path,
        extension: Option<&OsStr>,
        after: Option<EntryId>,
        limit: u32,
    ) -> Result<Vec<IndexedEntry>, Error> {
        check_page(limit)?;
        let root = NativePath::new(&normalized(root)?);
        let cursor = after.map_or(0, |id| i64::try_from(id.0).unwrap_or(i64::MAX));
        let mut resolver = PathResolver::default();
        PageExtensionEntries::builder()
            .root(&root.0)
            .extension(Some(&extension_key(extension)))
            .after(cursor)
            .limit(limit.into())
            .build()
            .map_bounded(&self.connection, limit, |row| {
                resolver
                    .record(&self.connection, row.id, row.path, row.parent, &row.data)?
                    .indexed()
            })
    }

    /// Read the committed suffix keys and the attributed snapshot from the same
    /// transaction. `None` as the browse ID selects the indexed root. A nested
    /// browse limits the suffix query to its native descendant path range.
    pub fn snapshot_with_file_types(
        &self,
        root: &Path,
        browse: Option<EntryId>,
    ) -> Result<Option<(Snapshot, crate::file_type::FileTypeIndex)>, Error> {
        use crate::file_type::{FileTypeIndex, SuffixRules, TypeKey, metrics::Source};
        use std::collections::HashMap;

        let Some(snapshot) = self.snapshot(root)? else {
            return Ok(None);
        };
        let browse = browse.unwrap_or(snapshot.root().id);
        let Some(directory) = snapshot
            .entry(browse)
            .filter(|entry| entry.kind == EntryKind::Directory)
        else {
            return Ok(None);
        };
        let revision = self.root_revision(root)?;
        if schema_version(&self.connection)? < EXTENSION_SCHEMA_VERSION {
            let types = FileTypeIndex::build(
                &snapshot,
                browse,
                Some(revision),
                Source::LegacySqlite,
                |entry| Some(SuffixRules.classify(&entry.path)),
            );
            return Ok(types.map(|types| (snapshot, types)));
        }
        let root = NativePath::new(&normalized(root)?);
        let decode_key = |id: i64, extension: Option<Vec<u8>>| {
            let bytes = extension.ok_or(Error::Invalid("missing indexed suffix key"))?;
            let key = NativePath(bytes).decode()?.into_os_string();
            let key = if key.is_empty() {
                TypeKey::NoExtension
            } else {
                TypeKey::Extension(key)
            };
            Ok((EntryId(id as u64), key))
        };
        let limit = i64::from(MAX_ENTRIES) + 1;
        let keys = if browse == snapshot.root().id {
            ListRootTypeKeys::builder()
                .root(&root.0)
                .limit(limit)
                .build()
                .map_bounded(&self.connection, MAX_ENTRIES, |row| {
                    decode_key(row.id, row.extension)
                })
        } else {
            let Some(root_id) = root_id_for(&self.connection, &root)? else {
                return Ok(None);
            };
            let mut stmt = self.connection.prepare_cached(
                "WITH RECURSIVE tree(id) AS (
                    SELECT id FROM entries WHERE root_id = ?1 AND id = ?2
                    UNION ALL
                    SELECT e.id FROM tree t JOIN entries e ON e.root_id = ?1 AND e.parent = t.id
                 )
                 SELECT e.id, e.extension FROM entries e JOIN tree t ON t.id = e.id
                 WHERE e.extension IS NOT NULL LIMIT ?3",
            )?;
            let mut rows = stmt.query(rusqlite::params![root_id, browse.0 as i64, limit])?;
            let mut collected = Vec::new();
            while let Some(row) = rows.next()? {
                if collected.len() == MAX_ENTRIES as usize {
                    return Err(Error::limit("ListSubtreeTypeKeys", MAX_ENTRIES, "rows"));
                }
                collected.push(decode_key(row.get(0)?, row.get(1)?)?);
            }
            Ok(collected)
        }?;
        let _ = directory;
        let mut keys: HashMap<_, _> = keys.into_iter().collect();
        let types =
            FileTypeIndex::build(&snapshot, browse, Some(revision), Source::Sqlite, |entry| {
                keys.remove(&entry.id)
            })
            .ok_or(Error::Invalid(
                "missing committed suffix key for indexed file",
            ))?;
        Ok(Some((snapshot, types)))
    }

    /// The requested entry followed by its parents, nearest first.
    pub fn ancestry(&self, root: &Path, id: EntryId) -> Result<Vec<IndexedEntry>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let mut next = Some(id);
        let mut result = Vec::new();
        let mut bytes = 0_i64;
        while let Some(id) = next {
            let Some(entry) = by_id(&self.connection, &root, id)? else {
                break;
            };
            if result.len() == MAX_ANCESTORS as usize {
                return Err(Error::limit("index ancestry", MAX_ANCESTORS, "entries"));
            }
            let size = bincode::serialized_size(&entry.data)?
                .checked_add(entry.path.0.len() as u64)
                .and_then(|size| i64::try_from(size).ok())
                .ok_or_else(|| {
                    Error::limit("index ancestry", MAX_PAYLOAD_BYTES, "encoded bytes")
                })?;
            if size > i64::from(MAX_PAYLOAD_BYTES) {
                return Err(Error::limit(
                    "index ancestry",
                    MAX_PAYLOAD_BYTES,
                    "encoded bytes",
                ));
            }
            charge_payload("index ancestry", &mut bytes, size)?;
            next = entry.parent;
            result.push(entry.indexed()?);
        }
        Ok(result)
    }
}
