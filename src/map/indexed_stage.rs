//! Disk-backed preparation for a bounded indexed map.
//!
//! Entries arrive as pinned pages. A disk-backed leaf queue folds complete
//! subtree age evidence without retaining a full filesystem tree in memory.

use std::{io, path::Path, time::SystemTime};

use rusqlite::{Connection, OptionalExtension, params};

use super::{
    AgeSource, Layout, LayoutRequest, StyleRole, Tile, TileId, Treemap,
    age::AgeSummary,
    bounded::Candidate,
    treemap::{amount, effective_metric},
};
use crate::snapshot::{
    ByteAttribution, ByteMetric, Bytes, Entry, EntryId, EntryKind, ScanIssue, Snapshot,
    SnapshotTimes,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const BATCH: usize = 256;

/// Copy a single pinned source into temporary staging in bounded pages.
/// A changed root revision aborts the operation instead of mixing revisions.
pub(super) async fn load(
    client: &crate::api::Client,
    root: &Path,
    fence: (crate::index::Revision, crate::index::Revision),
    source: AgeSource,
    times: SnapshotTimes,
    fresh_scope: Option<&Path>,
    mut progress: impl FnMut(u64),
) -> Result<(IndexedMapStage, EntryId)> {
    let mut stage = IndexedMapStage::new(source, times.reference_at)?;
    stage.times = times;
    let mut cursor = None;
    let mut root_id = None;
    let mut files = 0_u64;
    let (revision, mut watermark) = fence;
    loop {
        let page = client
            .root_query(&crate::api::RootQueryRequest {
                root: root.to_owned(),
                revision,
                query: crate::api::Query::Page {
                    after: cursor,
                    limit: BATCH as u32,
                    filter: crate::api::PageFilter::All,
                },
            })
            .await?;
        if page.watermark < watermark || page.entries.len() > BATCH {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "indexed map page changed or exceeded its limit",
            )
            .into());
        }
        watermark = page.watermark;
        let mut last = cursor;
        let mut entries = Vec::with_capacity(page.entries.len());
        for indexed in page.entries {
            let entry = indexed.entry;
            if last.is_some_and(|previous| entry.id <= previous) || !entry.path.starts_with(root) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "indexed map page is out of order or scope",
                )
                .into());
            }
            last = Some(entry.id);
            if entry.parent.is_none() && (entry.path != root || root_id.replace(entry.id).is_some())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "indexed map has an inconsistent root",
                )
                .into());
            }
            if fresh_scope.is_some_and(|scope| entry.stale && entry.path.starts_with(scope)) {
                return Err(io::Error::other(
                    "refresh retained stale entries; a refreshed-only view is unavailable",
                )
                .into());
            }
            if entry.kind == EntryKind::File {
                files = files
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("indexed map file count overflow"))?;
            }
            entries.push(entry);
        }
        stage.insert(&entries)?;
        progress(files);
        match page.next {
            Some(next) if Some(next) == last && Some(next) != cursor => cursor = Some(next),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "indexed map page cursor is invalid",
                )
                .into());
            }
            None => break,
        }
    }
    let root_id = root_id
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "indexed map root is missing"))?;
    stage.finish(root_id)?;
    Ok((stage, root_id))
}

pub(super) struct IndexedMapStage {
    // Keep the connection ahead of its owner so Windows can remove the files.
    connection: Connection,
    _directory: crate::index::private_temp::PrivateTempDir,
    source: AgeSource,
    reference: SystemTime,
    times: SnapshotTimes,
    complete: bool,
}

pub struct IndexedLayout {
    pub snapshot: Snapshot,
    pub layout: Layout,
}

/// Build an output layout from one pinned index revision without loading the
/// complete index into a Snapshot. The caller supplies output geometry.
#[expect(
    clippy::too_many_arguments,
    reason = "Pinned source, output geometry, and progress are distinct inputs"
)]
pub async fn indexed_layout(
    client: &crate::api::Client,
    requested: &Path,
    canonical: &Path,
    map: Treemap,
    bounds: super::LayoutRect,
    metric: ByteMetric,
    require_fresh: bool,
    minimum_revision: Option<crate::index::Revision>,
    mut progress: impl FnMut(u64),
) -> std::result::Result<IndexedLayout, Box<dyn std::error::Error + Send + Sync>> {
    let status = client.status().await?;
    let revision = status.watermark;
    if minimum_revision.is_some_and(|minimum| revision < minimum) {
        return Err(io::Error::other("index is older than the completed refresh").into());
    }
    let mut roots = status.roots;
    roots.sort_by_key(|root| std::cmp::Reverse(root.root.components().count()));
    let mut selected = None;
    for root in roots {
        if root.revision == crate::index::Revision(0) {
            continue;
        }
        for path in [requested, canonical] {
            if crate::query::scope_in_root(path, &root.root).is_none() {
                continue;
            }
            let response = client
                .root_query(&crate::api::RootQueryRequest {
                    root: root.root.clone(),
                    revision: root.revision,
                    query: crate::api::Query::ByPath {
                        path: path.to_owned(),
                    },
                })
                .await?;
            if response.watermark < revision || response.entries.len() > 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "indexed map lookup is inconsistent",
                )
                .into());
            }
            if let Some(entry) = response.entries.into_iter().next() {
                if entry.entry.kind != EntryKind::Directory {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "indexed map path is not a directory",
                    )
                    .into());
                }
                selected = Some((
                    root.root.clone(),
                    root.revision,
                    response.watermark,
                    entry.entry,
                ));
                break;
            }
            if path == canonical {
                break;
            }
        }
        if selected.is_some() {
            break;
        }
    }
    let (root, root_revision, lookup_watermark, selected) = selected.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, "indexed map path is unavailable")
    })?;
    let report = client
        .index_report(&crate::api::IndexReportRequest {
            root: root.clone(),
            revision: root_revision,
        })
        .await?;
    if report.watermark < lookup_watermark {
        return Err(io::Error::other("index changed while reading its report").into());
    }
    let issues = report
        .issues
        .into_iter()
        .filter(|issue| issue.path.starts_with(&selected.path))
        .collect();
    let (stage, _) = load(
        client,
        &root,
        (root_revision, report.watermark),
        map.age_source(),
        report.times,
        require_fresh.then_some(selected.path.as_path()),
        &mut progress,
    )
    .await?;
    if stage
        .entry(selected.id)?
        .is_none_or(|entry| entry.entry != selected)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed map selection changed while staging",
        )
        .into());
    }
    stage.layout(
        map,
        LayoutRequest {
            root: selected.id,
            metric,
            bounds,
        },
        issues,
    )
}

fn number(id: EntryId) -> io::Result<i64> {
    if id.0 == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed entry ID is zero",
        ));
    }
    i64::try_from(id.0).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "indexed entry ID is out of range",
        )
    })
}

impl IndexedMapStage {
    pub fn new(source: AgeSource, reference: SystemTime) -> Result<Self> {
        let directory = crate::index::private_temp::PrivateTempDir::new("zdirstat-map-")?;
        let connection = Connection::open(directory.path().join("layout.sqlite"))?;
        connection.execute_batch("PRAGMA temp_store=FILE; PRAGMA journal_mode=DELETE;
            CREATE TABLE nodes(id INTEGER PRIMARY KEY, parent INTEGER, path BLOB NOT NULL UNIQUE, entry BLOB NOT NULL,
                age BLOB NOT NULL, pending INTEGER NOT NULL DEFAULT 0);
            CREATE INDEX nodes_parent ON nodes(parent, id);
            CREATE TABLE queue(id INTEGER PRIMARY KEY);")?;
        Ok(Self {
            connection,
            _directory: directory,
            source,
            reference,
            times: SnapshotTimes {
                started_at: reference,
                finished_at: reference,
                reference_at: reference,
            },
            complete: false,
        })
    }

    pub fn insert(&mut self, entries: &[Entry]) -> Result<()> {
        if self.complete {
            return Err(io::Error::other("indexed map stage is already complete").into());
        }
        let transaction = self.connection.transaction()?;
        {
            let mut statement = transaction.prepare_cached(
                "INSERT INTO nodes(id,parent,path,entry,age) VALUES(?1,?2,?3,?4,?5)",
            )?;
            for entry in entries {
                let age = AgeSummary::for_entry(entry, self.reference, self.source);
                statement.execute(params![
                    number(entry.id)?,
                    entry.parent.map(number).transpose()?,
                    crate::index::native_path_key(&entry.path),
                    serde_json::to_vec(entry)?,
                    bincode::serialize(&age)?
                ])?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    pub fn finish(&mut self, root: EntryId) -> Result<()> {
        if self.complete {
            return Err(io::Error::other("indexed map stage is already complete").into());
        }
        let root = number(root)?;
        let roots: i64 = self.connection.query_row(
            "SELECT count(*) FROM nodes WHERE parent IS NULL AND id=?1",
            [root],
            |row| row.get(0),
        )?;
        let invalid: i64 = self.connection.query_row("SELECT count(*) FROM nodes n LEFT JOIN nodes p ON p.id=n.parent WHERE (n.parent IS NULL AND n.id<>?1) OR (n.parent IS NOT NULL AND p.id IS NULL)", [root], |row| row.get(0))?;
        if roots != 1 || invalid != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "indexed map has an invalid root or parent",
            )
            .into());
        }
        self.connection.execute_batch("UPDATE nodes SET pending=(SELECT count(*) FROM nodes child WHERE child.parent=nodes.id);
            INSERT INTO queue SELECT id FROM nodes WHERE pending=0;")?;
        let total: i64 = self
            .connection
            .query_row("SELECT count(*) FROM nodes", [], |row| row.get(0))?;
        let mut processed = 0_i64;
        loop {
            let ids: Vec<i64> = {
                let mut statement = self
                    .connection
                    .prepare("SELECT id FROM queue ORDER BY id LIMIT ?1")?;
                let rows = statement.query_map([BATCH as i64], |row| row.get(0))?;
                rows.collect::<std::result::Result<_, _>>()?
            };
            if ids.is_empty() {
                break;
            }
            let transaction = self.connection.transaction()?;
            for id in ids {
                let (parent, entry, age): (Option<i64>, Vec<u8>, Vec<u8>) = transaction.query_row(
                    "SELECT parent,entry,age FROM nodes WHERE id=?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?;
                let entry: Entry = serde_json::from_slice(&entry)?;
                let age: AgeSummary = bincode::deserialize(&age)?;
                if let Some(parent) = parent {
                    let (parent_age, pending, parent_entry): (Vec<u8>, i64, Vec<u8>) = transaction
                        .query_row(
                            "SELECT age,pending,entry FROM nodes WHERE id=?1",
                            [parent],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )?;
                    let parent_entry: Entry = serde_json::from_slice(&parent_entry)?;
                    if parent_entry.kind != EntryKind::Directory
                        || entry.path.parent() != Some(parent_entry.path.as_path())
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "indexed map has inconsistent ancestry",
                        )
                        .into());
                    }
                    if pending <= 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid indexed map child count",
                        )
                        .into());
                    }
                    let mut parent_age: AgeSummary = bincode::deserialize(&parent_age)?;
                    if self.source == AgeSource::Birth
                        || matches!(entry.kind, EntryKind::File | EntryKind::Directory)
                    {
                        parent_age.include(age, self.source);
                    }
                    if self.source == AgeSource::Birth && entry.kind == EntryKind::Directory {
                        parent_age.observe(entry.created_at, self.reference, self.source);
                    }
                    transaction.execute(
                        "UPDATE nodes SET age=?1,pending=?2 WHERE id=?3",
                        params![bincode::serialize(&parent_age)?, pending - 1, parent],
                    )?;
                    if pending == 1 {
                        transaction.execute("INSERT INTO queue(id) VALUES(?1)", [parent])?;
                    }
                }
                transaction.execute("DELETE FROM queue WHERE id=?1", [id])?;
                processed = processed
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("indexed map count overflow"))?;
            }
            transaction.commit()?;
        }
        if processed != total {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "indexed map contains a cycle").into(),
            );
        }
        self.complete = true;
        Ok(())
    }

    pub fn entry(&self, id: EntryId) -> Result<Option<Candidate>> {
        if !self.complete {
            return Err(io::Error::other("indexed map stage is incomplete").into());
        }
        let row: Option<(Vec<u8>, Vec<u8>)> = self
            .connection
            .query_row(
                "SELECT entry,age FROM nodes WHERE id=?1",
                [number(id)?],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        row.map(|(entry, age)| {
            Ok(Candidate {
                entry: serde_json::from_slice(&entry)?,
                age: bincode::deserialize(&age)?,
            })
        })
        .transpose()
    }

    pub fn children(
        &self,
        id: EntryId,
        mut visit: impl FnMut(Candidate) -> Result<()>,
    ) -> Result<()> {
        if !self.complete {
            return Err(io::Error::other("indexed map stage is incomplete").into());
        }
        let mut after = 0_i64;
        loop {
            let mut statement = self.connection.prepare(
                "SELECT id,entry,age FROM nodes WHERE parent=?1 AND id>?2 ORDER BY id LIMIT ?3",
            )?;
            let mut rows = statement.query(params![number(id)?, after, BATCH as i64])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                after = row.get(0)?;
                let entry: Vec<u8> = row.get(1)?;
                let age: Vec<u8> = row.get(2)?;
                visit(Candidate {
                    entry: serde_json::from_slice(&entry)?,
                    age: bincode::deserialize(&age)?,
                })?;
                count += 1;
            }
            if count < BATCH {
                break;
            }
        }
        Ok(())
    }

    fn unknown_count(&self, root: &Path, metric: ByteMetric) -> Result<u64> {
        let mut after = 0_i64;
        let mut unknown = 0_u64;
        loop {
            let mut statement = self
                .connection
                .prepare("SELECT id,entry FROM nodes WHERE id>?1 ORDER BY id LIMIT ?2")?;
            let mut rows = statement.query(params![after, BATCH as i64])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                after = row.get(0)?;
                let encoded: Vec<u8> = row.get(1)?;
                let entry: Entry = serde_json::from_slice(&encoded)?;
                if entry.path.starts_with(root) && entry.subtree_bytes.get(metric) == Bytes::Unknown
                {
                    unknown = unknown
                        .checked_add(1)
                        .ok_or_else(|| io::Error::other("unknown entry count overflow"))?;
                }
                count += 1;
            }
            if count < BATCH {
                break;
            }
        }
        Ok(unknown)
    }

    /// Construct only entries represented by standalone tiles. Group members
    /// stay in the stage and are represented by their exact count.
    pub fn layout(
        &self,
        map: Treemap,
        request: LayoutRequest,
        issues: Vec<ScanIssue>,
    ) -> Result<IndexedLayout> {
        let bounds = request.bounds;
        if ![
            bounds.left,
            bounds.top,
            bounds.right,
            bounds.bottom,
            bounds.width(),
            bounds.height(),
            bounds.width() * bounds.height(),
        ]
        .into_iter()
        .all(f64::is_finite)
            || bounds.width() < 0.0
            || bounds.height() < 0.0
        {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "invalid indexed map bounds").into(),
            );
        }
        let root = self.entry(request.root)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "indexed map root is missing")
        })?;
        let metric = effective_metric(&root.entry, request.metric);
        let unknown_count = self.unknown_count(&root.entry.path, metric)?;
        let mut entries = std::collections::BTreeMap::new();
        let mut root_entry = root.entry.clone();
        root_entry.parent = None;
        entries.insert(root_entry.id, root_entry);
        let mut layout = Layout {
            root: request.root,
            metric,
            age_source: map.age_source(),
            bounds,
            tiles: Vec::new(),
            group_counts: Default::default(),
            unknown_count: Some(unknown_count),
        };
        let weight = root.entry.subtree_bytes.get(metric);
        let mut pending = Vec::new();
        if bounds.width() > 0.0 && bounds.height() > 0.0 && amount(weight) > 0 {
            pending.push(Tile {
                id: TileId::Entry(root.entry.id),
                rect: bounds,
                weight,
                age: root.age.evidence(self.reference, map.age_source()).age,
                style: StyleRole::SiblingGroup(root.entry.id),
                members: Vec::new(),
            });
        }
        while let Some(tile) = pending.pop() {
            if let TileId::Entry(id) = tile.id
                && (id == request.root || map.recursive())
                && (map.fits(tile.rect) || !map.recursive())
            {
                let parent = self.entry(id)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "indexed map parent disappeared")
                })?;
                let mut siblings = map.bounded_siblings(metric, tile.rect, self.reference)?;
                self.children(id, |child| {
                    siblings.push(child)?;
                    Ok(())
                })?;
                let parts = map.partition_collected(
                    &parent.entry,
                    siblings,
                    metric,
                    tile.rect,
                    amount(tile.weight),
                )?;
                let remainder_dominates = parts.iter().any(|part| {
                    matches!(part.id, Some(TileId::Group(_)))
                        && part.area_weight > u128::from(amount(tile.weight)) / 2
                });
                if id == request.root || (parts.len() > 1 && !remainder_dominates) {
                    for part in parts.into_iter().rev() {
                        let Some(part_id) = part.id else {
                            continue;
                        };
                        let style_id = match part_id {
                            TileId::Entry(child) => {
                                let child_entry = self.entry(child)?.ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "indexed map child disappeared",
                                    )
                                })?;
                                entries.insert(child, child_entry.entry);
                                child
                            }
                            TileId::Group(group) => {
                                layout.group_counts.insert(group, part.group_count);
                                group.anchor
                            }
                        };
                        let sibling_group = if id == request.root { style_id } else { id };
                        pending.push(Tile {
                            id: part_id,
                            rect: part.rect,
                            weight: part.weight,
                            age: part.age.evidence(self.reference, map.age_source()).age,
                            style: StyleRole::SiblingGroup(sibling_group),
                            members: Vec::new(),
                        });
                    }
                }
            }
            layout.tiles.push(tile);
        }
        let snapshot = Snapshot::new(
            request.root,
            entries.into_values(),
            self.times,
            ByteAttribution::OncePerObject,
            issues,
        )?;
        Ok(IndexedLayout { snapshot, layout })
    }

    pub fn path(&self) -> &Path {
        self._directory.path()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ByteSizes, Bytes, Counts, Coverage};
    use std::time::{Duration, UNIX_EPOCH};

    #[tokio::test]
    async fn loads_a_pinned_index_without_materializing_a_snapshot() {
        struct NoRefresh;
        impl crate::api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> crate::api::RefreshReply {
                crate::api::RefreshReply::Busy
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tree");
        std::fs::create_dir_all(root.join("branch")).unwrap();
        std::fs::write(root.join("branch/file"), b"data").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let index = crate::index::Index::open(fixture.path().join("index.sqlite")).unwrap();
        let update = index
            .scan(&root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let revision = index.commit_revision(&[update]).unwrap().unwrap();
        let read = index.read().unwrap();
        let reference = read.root_reference(&root).unwrap().unwrap();
        drop(read);
        let api = crate::api::Api::new(index.clone(), std::sync::Arc::new(NoRefresh)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let report = client
            .index_report(&crate::api::IndexReportRequest {
                root: root.clone(),
                revision,
            })
            .await
            .unwrap();
        assert_eq!(report.times.reference_at, reference);
        let mut observed = 0;
        let (stage, root_id) = load(
            &client,
            &root,
            (revision, report.watermark),
            AgeSource::Modification,
            report.times,
            None,
            |files| observed = files,
        )
        .await
        .unwrap();
        assert_eq!(observed, 1);
        assert_eq!(stage.entry(root_id).unwrap().unwrap().entry.path, root);
        let mut children = Vec::new();
        stage
            .children(root_id, |child| {
                children.push(child.entry.path);
                Ok(())
            })
            .unwrap();
        assert_eq!(children, vec![root.join("branch")]);
        let bounds = super::super::LayoutRect {
            left: 0.0,
            top: 0.0,
            right: 20.0,
            bottom: 10.0,
        };
        let map = Treemap::with_minimum_footprint(4, 3);
        let current = indexed_layout(
            &client,
            &root,
            &root,
            map,
            bounds,
            ByteMetric::Apparent,
            true,
            Some(revision),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(current.snapshot.root().path, root);
        let branch = root.join("branch");
        let selected = indexed_layout(
            &client,
            &branch,
            &branch,
            map,
            bounds,
            ByteMetric::Apparent,
            true,
            Some(revision),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(selected.snapshot.root().path, branch);
        assert!(
            selected
                .snapshot
                .entries()
                .any(|entry| entry.path == branch.join("file"))
        );
        let error = indexed_layout(
            &client,
            &root,
            &root,
            map,
            bounds,
            ByteMetric::Apparent,
            true,
            Some(crate::index::Revision(revision.0 + 1)),
            |_| {},
        )
        .await
        .err()
        .unwrap();
        assert!(
            error
                .to_string()
                .contains("older than the completed refresh")
        );
        let update = crate::index::Update::changes(
            root.clone(),
            revision,
            vec![crate::index::Change::MarkStale {
                path: branch.join("file"),
                at: SystemTime::now(),
            }],
        );
        let commit = index.commit(&[update]).unwrap().unwrap();
        api.publish(&[commit]).unwrap();
        let stale = indexed_layout(
            &client,
            &branch,
            &branch,
            map,
            bounds,
            ByteMetric::Apparent,
            true,
            None,
            |_| {},
        )
        .await
        .err()
        .unwrap();
        assert!(stale.to_string().contains("refresh retained stale entries"));
        assert!(
            indexed_layout(
                &client,
                &branch,
                &branch,
                map,
                bounds,
                ByteMetric::Apparent,
                false,
                None,
                |_| {}
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn paged_layout_survives_other_root_commit_and_rejects_own_root_change() {
        struct NoRefresh;
        impl crate::api::Refresh for NoRefresh {
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn request(&self, _: &Path) -> crate::api::RefreshReply {
                crate::api::RefreshReply::Busy
            }
        }
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("tree");
        let other = fixture.path().join("other");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&other).unwrap();
        for number in 0..260 {
            std::fs::write(root.join(format!("file-{number:03}")), b"x").unwrap();
        }
        std::fs::write(other.join("file"), b"other").unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let other = dunce::canonicalize(other).unwrap();
        let index = crate::index::Index::open(fixture.path().join("index.sqlite")).unwrap();
        let scan = |path: &Path| {
            index
                .scan(path, |_| std::ops::ControlFlow::Continue(()))
                .unwrap()
        };
        let initial = index.commit(&[scan(&root)]).unwrap().unwrap();
        let api = crate::api::Api::new(index.clone(), std::sync::Arc::new(NoRefresh)).unwrap();
        let client = crate::api::Client::in_process(api.clone());
        let bounds = super::super::LayoutRect {
            left: 0.0,
            top: 0.0,
            right: 20.0,
            bottom: 10.0,
        };
        let map = Treemap::with_minimum_footprint(4, 3);
        let mut committed_other = false;
        let layout = indexed_layout(
            &client,
            &root,
            &root,
            map,
            bounds,
            ByteMetric::Apparent,
            false,
            Some(initial.revision),
            |_| {
                if !committed_other {
                    let commit = index.commit(&[scan(&other)]).unwrap().unwrap();
                    api.publish(&[commit]).unwrap();
                    committed_other = true;
                }
            },
        )
        .await
        .unwrap();
        assert!(committed_other);
        assert_eq!(layout.snapshot.root().descendants.files, 260);
        let mut changed_root = false;
        let error = indexed_layout(
            &client,
            &root,
            &root,
            map,
            bounds,
            ByteMetric::Apparent,
            false,
            None,
            |_| {
                if !changed_root {
                    std::fs::write(root.join("file-000"), b"changed").unwrap();
                    let commit = index.commit(&[scan(&root)]).unwrap().unwrap();
                    api.publish(&[commit]).unwrap();
                    changed_root = true;
                }
            },
        )
        .await
        .err()
        .unwrap();
        assert!(changed_root);
        assert!(
            error
                .downcast_ref::<crate::api::Error>()
                .is_some_and(|error| error.watermark_changed()),
            "{error}"
        );
    }

    fn entry(
        id: u64,
        parent: Option<u64>,
        path: &str,
        kind: EntryKind,
        created: Option<SystemTime>,
        modified: Option<SystemTime>,
    ) -> Entry {
        Entry {
            id: EntryId(id),
            parent: parent.map(EntryId),
            path: path.into(),
            kind,
            object: None,
            observed_bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Known(1),
            },
            subtree_bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Known(1),
            },
            descendants: Counts::default(),
            observed_at: None,
            modified_at: modified,
            created_at: created,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    #[test]
    fn folds_exact_age_evidence_from_unordered_pages() {
        let reference = UNIX_EPOCH + Duration::from_secs(4_000_000);
        let old = UNIX_EPOCH - Duration::from_secs(1);
        let recent = reference - Duration::from_secs(10);
        let root = entry(1, None, "root", EntryKind::Directory, Some(old), None);
        let branch = entry(
            2,
            Some(1),
            "root/branch",
            EntryKind::Directory,
            Some(old),
            None,
        );
        let file = entry(
            3,
            Some(2),
            "root/branch/file",
            EntryKind::File,
            Some(recent),
            Some(recent),
        );
        let link = entry(4, Some(1), "root/link", EntryKind::Symlink, None, None);
        for source in [AgeSource::Modification, AgeSource::Birth] {
            let mut stage = IndexedMapStage::new(source, reference).unwrap();
            stage.insert(&[file.clone(), link.clone()]).unwrap();
            stage.insert(&[branch.clone(), root.clone()]).unwrap();
            stage.finish(root.id).unwrap();
            let mut expected_branch = AgeSummary::for_entry(&branch, reference, source);
            expected_branch.include(AgeSummary::for_entry(&file, reference, source), source);
            let mut expected_root = AgeSummary::for_entry(&root, reference, source);
            expected_root.include(expected_branch, source);
            if source == AgeSource::Birth {
                expected_root.observe(branch.created_at, reference, source);
                expected_root.include(AgeSummary::for_entry(&link, reference, source), source);
            }
            assert_eq!(
                stage
                    .entry(branch.id)
                    .unwrap()
                    .unwrap()
                    .age
                    .evidence(reference, source),
                expected_branch.evidence(reference, source)
            );
            assert_eq!(
                stage
                    .entry(root.id)
                    .unwrap()
                    .unwrap()
                    .age
                    .evidence(reference, source),
                expected_root.evidence(reference, source)
            );
            let mut children = Vec::new();
            stage
                .children(root.id, |child| {
                    children.push(child.entry.id);
                    Ok(())
                })
                .unwrap();
            assert_eq!(children, vec![branch.id, link.id]);
        }
    }

    #[test]
    fn staged_layout_matches_full_map_without_retaining_group_members() {
        use crate::map::{LayoutRect, MapLayout};
        let reference = UNIX_EPOCH + Duration::from_secs(10_000_000);
        let mut root = entry(1, None, "root", EntryKind::Directory, None, None);
        root.subtree_bytes = ByteSizes {
            apparent: Bytes::Known(40),
            allocated: Bytes::Known(40),
        };
        let mut entries = vec![root.clone()];
        for id in 2..42 {
            let timestamp = reference - Duration::from_secs(id * 10_000);
            entries.push(entry(
                id,
                Some(1),
                &format!("root/file-{id}"),
                EntryKind::File,
                Some(timestamp),
                Some(timestamp),
            ));
        }
        let times = SnapshotTimes {
            started_at: reference,
            finished_at: reference,
            reference_at: reference,
        };
        let full = Snapshot::new(
            root.id,
            entries.clone(),
            times,
            ByteAttribution::OncePerObject,
            Vec::new(),
        )
        .unwrap();
        for source in [AgeSource::Modification, AgeSource::Birth] {
            let mut stage = IndexedMapStage::new(source, reference).unwrap();
            stage.insert(&entries).unwrap();
            stage.finish(root.id).unwrap();
            let map = Treemap::with_minimum_footprint(4, 3).with_age_source(source);
            let request = LayoutRequest {
                root: root.id,
                metric: ByteMetric::Apparent,
                bounds: LayoutRect {
                    left: 0.0,
                    top: 0.0,
                    right: 20.0,
                    bottom: 10.0,
                },
            };
            let expected = map.layout(&full, request).unwrap();
            let actual = stage.layout(map, request, Vec::new()).unwrap();
            assert_eq!(actual.layout.tiles.len(), expected.tiles.len());
            for (actual_tile, expected_tile) in actual.layout.tiles.iter().zip(&expected.tiles) {
                assert_eq!(actual_tile.id, expected_tile.id);
                assert_eq!(actual_tile.rect, expected_tile.rect);
                assert_eq!(actual_tile.weight, expected_tile.weight);
                assert_eq!(actual_tile.age, expected_tile.age);
                assert_eq!(actual_tile.style, expected_tile.style);
                if let TileId::Group(group) = actual_tile.id {
                    assert!(actual_tile.members.is_empty());
                    assert_eq!(
                        actual.layout.group_counts[&group],
                        expected_tile.members.len() as u64
                    );
                }
            }
            assert!(actual.snapshot.entries().count() < full.entries().count());
            assert_eq!(actual.layout.unknown_count, Some(0));
            let metrics = crate::map::TerminalMetrics::from_cell_aspect(1.0);
            let clip = crate::map::CellRect {
                left: 0,
                top: 0,
                right: 20,
                bottom: 10,
            };
            let viewport = crate::map::TerminalViewport::new(clip);
            let expected_frame = crate::map::TerminalFrame::quantize(&expected, metrics, viewport);
            let actual_frame =
                crate::map::TerminalFrame::quantize(&actual.layout, metrics, viewport);
            let text = crate::map::TerminalText {
                glyphs: crate::map::Glyphs::Ascii,
            };
            assert_eq!(
                text.render(
                    &actual.snapshot,
                    &actual.layout,
                    &actual_frame,
                    clip,
                    ByteMetric::Apparent
                ),
                text.render(
                    &full,
                    &expected,
                    &expected_frame,
                    clip,
                    ByteMetric::Apparent
                )
            );
            let png_options = crate::png_export::PngOptions::new(480, 240).unwrap();
            let png_map = Treemap::with_minimum_footprint(48, 30).with_age_source(source);
            let png_request = LayoutRequest {
                root: root.id,
                metric: ByteMetric::Apparent,
                bounds: png_options.map_bounds(),
            };
            let expected_png_layout = png_map.layout(&full, png_request).unwrap();
            let actual_png = stage.layout(png_map, png_request, Vec::new()).unwrap();
            let colors = |_| crate::png_export::PngColors {
                ink: [220, 220, 220],
                fill: [40, 40, 40],
            };
            let mut expected_png = Vec::new();
            let mut actual_png_bytes = Vec::new();
            crate::png_export::encode_png(
                &mut expected_png,
                &full,
                &expected_png_layout,
                png_options,
                colors,
            )
            .unwrap();
            crate::png_export::encode_png(
                &mut actual_png_bytes,
                &actual_png.snapshot,
                &actual_png.layout,
                png_options,
                colors,
            )
            .unwrap();
            assert_eq!(actual_png_bytes, expected_png);
        }
    }

    #[test]
    fn rejects_missing_parents_cycles_and_invalid_paths() {
        let root = entry(1, None, "root", EntryKind::Directory, None, None);
        let mut stage = IndexedMapStage::new(AgeSource::Modification, UNIX_EPOCH).unwrap();
        stage
            .insert(&[
                root.clone(),
                entry(2, Some(9), "root/missing", EntryKind::File, None, None),
            ])
            .unwrap();
        assert!(stage.finish(root.id).is_err());
        let mut stage = IndexedMapStage::new(AgeSource::Modification, UNIX_EPOCH).unwrap();
        stage
            .insert(&[
                root.clone(),
                entry(2, Some(3), "root/a", EntryKind::Directory, None, None),
                entry(3, Some(2), "root/a/b", EntryKind::Directory, None, None),
            ])
            .unwrap();
        assert!(stage.finish(root.id).is_err());
        let mut stage = IndexedMapStage::new(AgeSource::Modification, UNIX_EPOCH).unwrap();
        stage
            .insert(&[
                root.clone(),
                entry(2, Some(1), "elsewhere/file", EntryKind::File, None, None),
            ])
            .unwrap();
        assert!(stage.finish(root.id).is_err());
    }
}
