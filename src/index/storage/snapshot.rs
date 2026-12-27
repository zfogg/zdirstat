use super::{
    MAX_ENTRIES, MAX_MATERIALIZED_BYTES, MAX_PAYLOAD_BYTES, MAX_REPORTS, NativePath, PathResolver,
    Scan, StoredSubtreeScan, by_path, charge_payload, decode_reference, describe_unreported_gaps,
    normalized,
};
use crate::index::{
    CompletedScan, CompletedSubtreeScan, EntryId, Error, IndexedEntry, Read, ScanIssue,
    generated::{
        ListRootEntries, ListSubtreeScans, ReadRootReference, ReadRootScan, ReadSubtreeScan,
    },
    queries::ReadQuery,
};
use crate::operation_metrics::measured_as;
use crate::snapshot::{ByteAttribution, EntryKind, Snapshot, SnapshotTimes};
use std::{ops::ControlFlow, path::Path, time::SystemTime};

impl Read {
    /// Materialize one indexed directory without loading unrelated branches.
    pub(crate) fn snapshot_subtree(
        &self,
        root: &Path,
        id: EntryId,
    ) -> Result<Option<Snapshot>, Error> {
        let Some(directory) = self
            .entry(root, id)?
            .filter(|entry| entry.entry.kind == EntryKind::Directory)
        else {
            return Ok(None);
        };
        let reference_at = self
            .root_reference(root)?
            .ok_or(Error::Invalid("indexed root has no reference time"))?;
        let scan = self.completed_scan(root)?;
        let times = scan.as_ref().map_or(
            SnapshotTimes {
                started_at: reference_at,
                finished_at: reference_at,
                reference_at,
            },
            |scan| SnapshotTimes {
                reference_at,
                ..scan.times
            },
        );
        let mut issues = scan.map_or_else(Vec::new, |scan| scan.issues);
        for scan in self.completed_subtree_scans(root)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&directory.entry.path));
        let entries: Vec<_> = self
            .subtree(root, id)?
            .into_iter()
            .map(|indexed| {
                let mut entry = indexed.entry;
                if entry.id == id {
                    entry.parent = None;
                }
                entry
            })
            .collect();
        Snapshot::new(id, entries, times, ByteAttribution::OncePerObject, issues)
            .map(Some)
            .map_err(Error::Snapshot)
    }

    pub fn completed_scan(&self, root: &Path) -> Result<Option<CompletedScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let row = ReadRootScan::builder()
            .path(&root.0)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .optional(&self.connection)?;
        row.filter(|row| row.size >= 0)
            .map(|row| {
                charge_payload("root scan report", &mut 0, row.size)?;
                bincode::deserialize::<Scan>(&row.scan)?.decode()
            })
            .transpose()
    }

    /// Return the latest recorded scan issues affecting an indexed scope.
    pub fn scoped_scan_issues(
        &self,
        root: &Path,
        scope: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<ScanIssue>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("snapshot scope is outside its indexed root"));
        }
        let scan = self.completed_scan(&root)?;
        let missing_report = scan.is_none();
        let mut issues = scan.map_or_else(Vec::new, |scan| scan.issues);
        for scan in self.completed_subtree_scans_with(&root, cancelled)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&scope));
        if missing_report {
            self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
                if cancelled() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "map issue loading cancelled",
                    )
                    .into());
                }
                describe_unreported_gaps(std::iter::once(&indexed.entry), &mut issues);
                Ok(ControlFlow::Continue(()))
            })?;
        }
        Ok(issues)
    }

    /// Last committed scan of this directory while it occupied its indexed path.
    pub fn completed_subtree_scan(
        &self,
        root: &Path,
        entry: EntryId,
    ) -> Result<Option<CompletedSubtreeScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        ReadSubtreeScan::builder()
            .root(&root.0)
            .entry(entry.0 as i64)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .optional(&self.connection)?
            .map(|row| {
                charge_payload("subtree scan report", &mut 0, row.size)?;
                StoredSubtreeScan {
                    entry,
                    path: NativePath(row.path),
                    scan: bincode::deserialize(&row.scan)?,
                }
                .decode()
            })
            .transpose()
    }

    pub fn reference_at(&self, root: &Path) -> Result<Option<SystemTime>, Error> {
        let root = NativePath::new(&normalized(root)?);
        ReadRootReference::builder()
            .path(&root.0)
            .build()
            .optional(&self.connection)?
            .map(decode_reference)
            .transpose()
    }

    pub fn snapshot(&self, root: &Path) -> Result<Option<Snapshot>, Error> {
        self.snapshot_with(root, |_| Ok(()))
    }

    /// Materialize only a scoped subtree, keeping the source root's scan evidence.
    pub fn snapshot_scope(&self, root: &Path, scope: &Path) -> Result<Option<Snapshot>, Error> {
        self.snapshot_scope_with(root, scope, |_| Ok(()))
    }

    pub(crate) fn snapshot_scope_with(
        &self,
        root: &Path,
        scope: &Path,
        mut inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        let root = normalized(root)?;
        let scope = normalized(scope)?;
        if !scope.starts_with(&root) {
            return Err(Error::Invalid("snapshot scope is outside its indexed root"));
        }
        let Some(indexed) = self.by_path(&root, &scope)? else {
            return Ok(None);
        };
        if indexed.entry.kind != EntryKind::Directory {
            return Err(Error::Invalid("snapshot scope is not a directory"));
        }
        let indexed_root_id = indexed.entry.id;
        let scan = self.completed_scan(&root)?;
        let initial_without_report = scan.is_none();
        let root_key = NativePath::new(&root);
        let reference_at = decode_reference(
            ReadRootReference::builder()
                .path(&root_key.0)
                .build()
                .one(&self.connection)?,
        )?;
        let (times, mut issues) = scan.map_or_else(
            || {
                (
                    SnapshotTimes {
                        started_at: reference_at,
                        finished_at: reference_at,
                        reference_at,
                    },
                    Vec::new(),
                )
            },
            |scan| {
                (
                    SnapshotTimes {
                        reference_at,
                        ..scan.times
                    },
                    scan.issues,
                )
            },
        );
        for scan in self.completed_subtree_scans(&root)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        issues.retain(|issue| issue.path.starts_with(&scope));
        let mut entries = Vec::new();
        let mut bytes = 0_u64;
        self.visit_query_entries::<Error>(&root, Some(&scope), None, &mut |indexed| {
            if entries.len() >= MAX_ENTRIES as usize {
                return Err(Error::limit("scoped snapshot", MAX_ENTRIES, "entries"));
            }
            bytes = bytes.saturating_add(bincode::serialized_size(&indexed)?);
            if bytes > u64::from(MAX_MATERIALIZED_BYTES) {
                return Err(Error::limit(
                    "scoped snapshot",
                    MAX_MATERIALIZED_BYTES,
                    "bytes",
                ));
            }
            inspect(&indexed)?;
            let mut entry = indexed.entry;
            if entry.id == indexed_root_id {
                entry.parent = None;
            }
            entries.push(entry);
            Ok(ControlFlow::Continue(()))
        })?;
        if initial_without_report {
            describe_unreported_gaps(entries.iter(), &mut issues);
        }
        Snapshot::new(
            indexed_root_id,
            entries,
            times,
            ByteAttribution::OncePerObject,
            issues,
        )
        .map(Some)
        .map_err(Error::Snapshot)
    }

    /// Inspect link evidence while building the same pinned snapshot used by the map.
    pub(crate) fn snapshot_with(
        &self,
        root: &Path,
        inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        use crate::telemetry::Outcome;

        measured_as(
            "sqlite.snapshot",
            || self.snapshot_impl(root, inspect),
            |result| match result {
                Ok(_) => Outcome::Success,
                Err(Error::Scan(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
                    Outcome::Cancelled
                }
                Err(_) => Outcome::Error,
            },
        )
    }

    /// Read scan times and overlaid issues independently of the entry count.
    pub fn snapshot_report(
        &self,
        root: &Path,
    ) -> Result<Option<(SnapshotTimes, Vec<ScanIssue>)>, Error> {
        let decoded = normalized(root)?;
        let root = NativePath::new(&decoded);
        if by_path(&self.connection, &root, &root)?.is_none() {
            return Ok(None);
        }
        let (times, issues, _) = self.snapshot_report_for(&root, &decoded)?;
        Ok(Some((times, issues)))
    }

    fn snapshot_report_for(
        &self,
        root: &NativePath,
        decoded: &Path,
    ) -> Result<(SnapshotTimes, Vec<ScanIssue>, bool), Error> {
        let scan = self.completed_scan(decoded)?;
        let initial_without_report = scan.is_none();
        let reference_at = decode_reference(
            ReadRootReference::builder()
                .path(&root.0)
                .build()
                .one(&self.connection)?,
        )?;
        let (times, mut issues) = scan.map_or_else(
            || {
                (
                    SnapshotTimes {
                        started_at: reference_at,
                        finished_at: reference_at,
                        reference_at,
                    },
                    Vec::new(),
                )
            },
            |scan| {
                (
                    SnapshotTimes {
                        reference_at,
                        ..scan.times
                    },
                    scan.issues,
                )
            },
        );
        for scan in self.completed_subtree_scans(decoded)? {
            issues.retain(|issue| !issue.path.starts_with(&scan.path));
            issues.extend(scan.scan.issues);
        }
        Ok((times, issues, initial_without_report))
    }

    fn snapshot_impl(
        &self,
        root: &Path,
        mut inspect: impl FnMut(&IndexedEntry) -> Result<(), Error>,
    ) -> Result<Option<Snapshot>, Error> {
        let decoded = normalized(root)?;
        let root = NativePath::new(&decoded);
        let Some(entry) = by_path(&self.connection, &root, &root)? else {
            return Ok(None);
        };
        let (times, mut issues, initial_without_report) =
            self.snapshot_report_for(&root, &decoded)?;
        let mut resolver = PathResolver::default();
        let entries = ListRootEntries::builder()
            .root(&root.0)
            .limit(i64::from(MAX_ENTRIES) + 1)
            .build()
            .map_bounded(&self.connection, MAX_ENTRIES, |row| -> Result<_, Error> {
                let indexed = resolver
                    .record(&self.connection, row.id, row.path, row.parent, &row.data)?
                    .indexed()?;
                inspect(&indexed)?;
                Ok(indexed.entry)
            })?;
        if initial_without_report {
            describe_unreported_gaps(entries.iter(), &mut issues);
        }
        Snapshot::new(
            entry.id,
            entries,
            times,
            ByteAttribution::OncePerObject,
            issues,
        )
        .map(Some)
        .map_err(Error::Snapshot)
    }

    /// Current branch reports in overlay order, from earliest to latest scan.
    pub fn completed_subtree_scans(&self, root: &Path) -> Result<Vec<CompletedSubtreeScan>, Error> {
        self.completed_subtree_scans_with(root, &|| false)
    }

    pub(crate) fn completed_subtree_scans_with(
        &self,
        root: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<CompletedSubtreeScan>, Error> {
        let root = NativePath::new(&normalized(root)?);
        let mut total = 0;
        let mut scans = ListSubtreeScans::builder()
            .root(&root.0)
            .limit(i64::from(MAX_REPORTS) + 1)
            .max_bytes(MAX_PAYLOAD_BYTES.into())
            .build()
            .map_bounded(&self.connection, MAX_REPORTS, |row| {
                if cancelled() {
                    return Err(std::io::Error::from(std::io::ErrorKind::Interrupted).into());
                }
                charge_payload("subtree scan reports", &mut total, row.size)?;
                StoredSubtreeScan {
                    entry: EntryId(row.entry as u64),
                    path: NativePath(row.path),
                    scan: bincode::deserialize(&row.scan)?,
                }
                .decode()
            })?;
        scans.sort_by_key(|scan| scan.scan.times.finished_at);
        Ok(scans)
    }
}
