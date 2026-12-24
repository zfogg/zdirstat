//! Temporary, revision-fenced ordering of one indexed directory for a map.
//!
//! Only entry IDs and sort keys are staged. The committed index remains the
//! source of metadata. The stage owns one pinned read, binding every page
//! to the same database transaction. Its lifetime should be kept short because
//! a long-lived reader can delay WAL checkpointing.
use std::{
    io,
    path::{Path, PathBuf},
};

use super::{Error, IndexedEntry, Read, Revision};
use crate::snapshot::{ByteMetric, Bytes, EntryId, EntryKind};
use rusqlite::{Connection, OptionalExtension, params};

const BUILD_PAGE: u32 = 512;

/// A private temporary ordering. Dropping it closes and removes the stage.
pub struct TreemapStage {
    connection: Connection,
    _file: tempfile::TempPath,
    _registrations: Vec<crate::scan::internal_paths::InternalDirectory>,
    root: PathBuf,
    directory: EntryId,
    read: Read,
    context: TreemapContext,
    metric: ByteMetric,
    max_entries: u32,
    count: u32,
    total_weight: u128,
    unknown_children: u32,
    after: Option<EntryId>,
    complete: bool,
}

/// A bounded page in descending map-weight order, with ID tie-breaking.
pub struct TreemapPage {
    pub entries: Vec<IndexedEntry>,
    pub next: Option<EntryId>,
    pub total: u32,
}

/// Number of direct children staged; the total is known only at completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreemapProgress {
    pub processed: u32,
    pub total: Option<u32>,
}

/// Exact direct-child totals for the selected metric after staging completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreemapTotals {
    pub weight: u128,
    pub unknown_children: u32,
}

impl TreemapTotals {
    pub(crate) fn observe(&mut self, weight: Bytes) -> Result<(), Error> {
        let amount = match weight {
            Bytes::Known(n) | Bytes::Partial(n) => n,
            Bytes::Unknown => {
                self.unknown_children = self
                    .unknown_children
                    .checked_add(1)
                    .ok_or(Error::Invalid("treemap unknown count overflow"))?;
                0
            }
        };
        self.weight = self
            .weight
            .checked_add(u128::from(amount))
            .ok_or(Error::Invalid("treemap weight overflow"))?;
        Ok(())
    }
}

/// Directory rollup and age reference from the same read as every staged page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreemapContext {
    pub directory: IndexedEntry,
    pub reference_at: std::time::SystemTime,
    pub revision: Revision,
}

fn key(value: Bytes) -> [u8; 8] {
    let weight = match value {
        Bytes::Known(n) | Bytes::Partial(n) => n,
        Bytes::Unknown => 0,
    };
    (!weight).to_be_bytes()
}

fn cancelled(cancel: &dyn Fn() -> bool) -> Result<(), Error> {
    if cancel() {
        Err(io::Error::new(io::ErrorKind::Interrupted, "treemap ordering cancelled").into())
    } else {
        Ok(())
    }
}

impl TreemapStage {
    /// The metric used by the ordering and direct-child totals.
    pub fn metric(&self) -> ByteMetric {
        self.metric
    }

    /// Return totals only after every direct child has been staged.
    pub fn totals(&self) -> Option<TreemapTotals> {
        self.complete.then_some(TreemapTotals {
            weight: self.total_weight,
            unknown_children: self.unknown_children,
        })
    }

    /// Return progress without querying or changing the pinned index.
    pub fn progress(&self) -> TreemapProgress {
        TreemapProgress {
            processed: self.count,
            total: self.complete.then_some(self.count),
        }
    }

    /// The directory and age reference pinned with this ordering.
    pub fn context(&self) -> &TreemapContext {
        &self.context
    }

    /// Release the temporary ordering and return the same pinned read so a
    /// renderer can order another directory without changing snapshots.
    pub fn into_read(self) -> Read {
        self.read
    }

    /// Start a stage for an existing directory in a pinned index read.
    /// The caller must supply a private directory excluded by any concurrent
    /// scanner, including scanners in other processes.
    pub fn new(
        temp_dir: &Path,
        read: Read,
        root: PathBuf,
        directory: EntryId,
        metric: ByteMetric,
        max_entries: u32,
    ) -> Result<Self, Error> {
        if max_entries == 0 {
            return Err(Error::Invalid("treemap stage limit must be positive"));
        }
        let entry = read
            .entry(&root, directory)?
            .ok_or(Error::Invalid("treemap directory missing"))?;
        if entry.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("treemap target is not a directory"));
        }
        let reference_at = read
            .root_reference(&root)?
            .ok_or(Error::Invalid("treemap root has no reference time"))?;
        let context = TreemapContext {
            directory: entry,
            reference_at,
            revision: read.watermark(),
        };
        let file = tempfile::Builder::new()
            .prefix("zdirstat-map-order-")
            .suffix(".sqlite")
            .tempfile_in(temp_dir)?
            .into_temp_path();
        let mut registrations = Vec::new();
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut path = file.as_os_str().to_owned();
            path.push(suffix);
            registrations.push(
                crate::scan::internal_paths::InternalDirectory::register_file(Path::new(&path))?,
            );
        }
        let connection = Connection::open(&file)?;
        connection.execute_batch("CREATE TABLE ordering (id INTEGER PRIMARY KEY, rank BLOB NOT NULL); CREATE INDEX ordering_rank ON ordering(rank, id);")?;
        Ok(Self {
            connection,
            _file: file,
            _registrations: registrations,
            root,
            directory,
            read,
            context,
            metric,
            max_entries,
            count: 0,
            total_weight: 0,
            unknown_children: 0,
            after: None,
            complete: false,
        })
    }

    /// Stage at most 512 children atomically. Returns true at completion.
    pub fn build_step(&mut self, cancel: &dyn Fn() -> bool) -> Result<bool, Error> {
        cancelled(cancel)?;
        if self.complete {
            return Ok(true);
        }
        let rows = self
            .read
            .children_after(&self.root, self.directory, self.after, BUILD_PAGE)?;
        let count = self
            .count
            .checked_add(rows.len() as u32)
            .ok_or(Error::Invalid("treemap stage count overflow"))?;
        if count > self.max_entries {
            return Err(Error::LimitExceeded {
                operation: "treemap ordering",
                limit: self.max_entries,
                unit: "entries",
            });
        }
        let transaction = self.connection.transaction()?;
        let mut totals = TreemapTotals {
            weight: self.total_weight,
            unknown_children: self.unknown_children,
        };
        for row in &rows {
            cancelled(cancel)?;
            totals.observe(row.entry.subtree_bytes.get(self.metric))?;
            let id = i64::try_from(row.entry.id.0)
                .map_err(|_| Error::Invalid("invalid treemap entry ID"))?;
            transaction.execute(
                "INSERT INTO ordering(id, rank) VALUES (?1, ?2)",
                params![id, &key(row.entry.subtree_bytes.get(self.metric))[..]],
            )?;
        }
        cancelled(cancel)?;
        transaction.commit()?;
        self.count = count;
        self.total_weight = totals.weight;
        self.unknown_children = totals.unknown_children;
        self.after = rows.last().map(|row| row.entry.id).or(self.after);
        self.complete = rows.len() < BUILD_PAGE as usize;
        Ok(self.complete)
    }

    /// Read the next bounded page, verifying each row against the pinned read.
    pub fn page(
        &self,
        after: Option<EntryId>,
        limit: u32,
        cancel: &dyn Fn() -> bool,
    ) -> Result<TreemapPage, Error> {
        cancelled(cancel)?;
        if !self.complete || !(1..=BUILD_PAGE).contains(&limit) {
            return Err(Error::Invalid(
                "treemap stage is incomplete or page limit invalid",
            ));
        }
        let anchor = if let Some(id) = after {
            let id = i64::try_from(id.0).map_err(|_| Error::Invalid("invalid treemap cursor"))?;
            let rank: Vec<u8> = self
                .connection
                .query_row("SELECT rank FROM ordering WHERE id = ?1", [id], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or(Error::Invalid("unknown treemap cursor"))?;
            Some((rank, id))
        } else {
            None
        };
        let (rank, id) = anchor.unwrap_or_else(|| (Vec::new(), 0));
        let mut statement = self.connection.prepare(
            "SELECT id, rank FROM ordering WHERE (rank, id) > (?1, ?2) ORDER BY rank, id LIMIT ?3",
        )?;
        let mut rows = statement.query(params![rank, id, i64::from(limit) + 1])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            cancelled(cancel)?;
            let id: i64 = row.get(0)?;
            let stored: Vec<u8> = row.get(1)?;
            let id =
                EntryId(u64::try_from(id).map_err(|_| Error::Invalid("invalid staged entry ID"))?);
            let entry = self
                .read
                .entry(&self.root, id)?
                .ok_or(Error::Invalid("staged treemap entry missing"))?;
            if entry.entry.parent != Some(self.directory)
                || stored.as_slice() != key(entry.entry.subtree_bytes.get(self.metric))
            {
                return Err(Error::Invalid("staged treemap entry changed"));
            }
            entries.push(entry);
        }
        cancelled(cancel)?;
        let overflow = entries.len() > limit as usize;
        if overflow {
            entries.pop();
        }
        let next = overflow
            .then(|| entries.last().map(|row| row.entry.id))
            .flatten();
        Ok(TreemapPage {
            entries,
            next,
            total: self.count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Index;
    use std::{cell::Cell, fs, ops::ControlFlow};

    #[test]
    fn stage_totals_keep_unknown_distinct_from_partial_and_zero() {
        let mut totals = TreemapTotals {
            weight: 0,
            unknown_children: 0,
        };
        for value in [
            Bytes::Unknown,
            Bytes::Known(0),
            Bytes::Partial(2),
            Bytes::Known(u64::MAX),
        ] {
            totals.observe(value).unwrap();
        }
        assert_eq!(
            totals,
            TreemapTotals {
                weight: u128::from(u64::MAX) + 2,
                unknown_children: 1
            }
        );
    }

    #[test]
    fn stage_pages_match_treemap_order_and_keep_a_pinned_read() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for i in 0..23 {
            fs::write(root.join(format!("file-{i:02}")), vec![0; i % 5]).unwrap();
        }
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let read = index.read().unwrap();
        let directory = read.by_path(&root, &root).unwrap().unwrap().entry.id;
        let reference_at = read.root_reference(&root).unwrap().unwrap();
        let revision = read.watermark();
        let mut stage = TreemapStage::new(
            temp.path(),
            read,
            root.clone(),
            directory,
            ByteMetric::Apparent,
            100,
        )
        .unwrap();
        assert_eq!(stage.context().directory.entry.id, directory);
        assert_eq!(stage.context().reference_at, reference_at);
        assert_eq!(stage.context().revision, revision);
        assert_eq!(stage.totals(), None);
        assert!(
            matches!(stage.build_step(&|| true), Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        let checks = Cell::new(0);
        let cancel_mid_batch = || {
            checks.set(checks.get() + 1);
            checks.get() >= 5
        };
        assert!(
            matches!(stage.build_step(&cancel_mid_batch), Err(Error::Scan(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert!(stage.build_step(&|| false).unwrap());
        assert_eq!(
            stage.totals(),
            Some(TreemapTotals {
                weight: 43,
                unknown_children: 0
            })
        );
        let mut observed = Vec::new();
        let mut after = None;
        loop {
            let page = stage.page(after, 4, &|| false).unwrap();
            assert_eq!(page.total, 23);
            observed.extend(page.entries);
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        let mut expected = stage
            .read
            .children_after(&root, directory, None, 100)
            .unwrap();
        expected.sort_unstable_by_key(|row| {
            (
                std::cmp::Reverse(match row.entry.subtree_bytes.apparent {
                    Bytes::Known(n) | Bytes::Partial(n) => n,
                    Bytes::Unknown => 0,
                }),
                row.entry.id,
            )
        });
        assert_eq!(observed, expected);
        assert!(stage.page(Some(EntryId(u64::MAX)), 4, &|| false).is_err());
        let mut limited = TreemapStage::new(
            temp.path(),
            index.read().unwrap(),
            root.clone(),
            directory,
            ByteMetric::Apparent,
            5,
        )
        .unwrap();
        assert!(matches!(
            limited.build_step(&|| false),
            Err(Error::LimitExceeded { .. })
        ));
        drop(limited);
        fs::write(root.join("new"), b"new").unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let newer = index.read().unwrap();
        assert_ne!(stage.read.watermark(), newer.watermark());
        assert_eq!(stage.context().revision, revision);
        assert_eq!(stage.context().reference_at, reference_at);
        assert_eq!(stage.page(None, 4, &|| false).unwrap().total, 23);
        let stage_path = stage._file.to_path_buf();
        assert!(stage_path.exists());
        assert!(crate::scan::internal_paths::contains(&stage_path));
        let original_read = stage.into_read();
        assert!(!stage_path.exists());
        assert!(!crate::scan::internal_paths::contains(&stage_path));
        assert_ne!(original_read.watermark(), newer.watermark());
        let mut second = TreemapStage::new(
            temp.path(),
            original_read,
            root.clone(),
            directory,
            ByteMetric::Apparent,
            100,
        )
        .unwrap();
        assert!(second.build_step(&|| false).unwrap());
        assert_eq!(second.page(None, 4, &|| false).unwrap().total, 23);
    }

    #[test]
    fn stage_builds_across_multiple_bounded_batches() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for i in 0..513 {
            fs::write(root.join(format!("file-{i:04}")), b"x").unwrap();
        }
        let root = dunce::canonicalize(root).unwrap();
        let index = Index::open(temp.path().join("index.sqlite")).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let read = index.read().unwrap();
        let directory = read.by_path(&root, &root).unwrap().unwrap().entry.id;
        let mut stage = TreemapStage::new(
            temp.path(),
            read,
            root,
            directory,
            ByteMetric::Apparent,
            600,
        )
        .unwrap();
        assert_eq!(
            stage.progress(),
            TreemapProgress {
                processed: 0,
                total: None
            }
        );
        assert!(!stage.build_step(&|| false).unwrap());
        assert_eq!(stage.totals(), None);
        assert_eq!(
            stage.progress(),
            TreemapProgress {
                processed: 512,
                total: None
            }
        );
        assert!(stage.page(None, 100, &|| false).is_err());
        assert!(stage.build_step(&|| false).unwrap());
        assert_eq!(
            stage.totals(),
            Some(TreemapTotals {
                weight: 513,
                unknown_children: 0
            })
        );
        assert_eq!(
            stage.progress(),
            TreemapProgress {
                processed: 513,
                total: Some(513)
            }
        );
        let mut ids = Vec::new();
        let mut after = None;
        loop {
            let page = stage.page(after, 100, &|| false).unwrap();
            assert_eq!(page.total, 513);
            ids.extend(page.entries.into_iter().map(|row| row.entry.id));
            after = page.next;
            if after.is_none() {
                break;
            }
        }
        assert_eq!(ids.len(), 513);
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
    }
}
