//! Bounded provisional snapshots for a scan that is still in progress.
use super::{Node, Observation, ScanEvent, account, assign_ids};
use crate::snapshot::{
    ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind, ScanIssue,
    Snapshot, SnapshotTimes,
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

/// A scan source accepts observations and exposes an explicitly partial snapshot.
pub trait IncrementalSnapshotSource {
    fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<()>;
    fn snapshot(&mut self) -> io::Result<Option<Snapshot>>;
}

/// Provisional data is bounded independently of the underlying scan.
pub struct ProgressiveSnapshot {
    nodes: Vec<Node>,
    paths: HashMap<PathBuf, usize>,
    issues: Vec<ScanIssue>,
    previous: Option<Snapshot>,
    started: SystemTime,
    limit: usize,
}
impl ProgressiveSnapshot {
    pub fn new(limit: usize) -> Self {
        Self {
            nodes: Vec::new(),
            paths: HashMap::new(),
            issues: Vec::new(),
            previous: None,
            started: SystemTime::now(),
            limit,
        }
    }
    /// Reuse stable IDs from the last committed map when previewing a refresh.
    pub fn with_previous(limit: usize, previous: Snapshot) -> Self {
        let mut preview = Self::new(limit);
        preview.previous = Some(previous);
        preview
    }
    fn add(&mut self, observation: &Observation) -> io::Result<()> {
        if self.paths.contains_key(&observation.path) {
            return Ok(());
        }
        if self.nodes.len() >= self.limit {
            return Err(io::Error::other(
                "live scan preview exceeded its entry limit",
            ));
        }
        let parent = if self.nodes.is_empty() {
            None
        } else {
            Some(
                *self
                    .paths
                    .get(observation.path.parent().unwrap_or(Path::new("")))
                    .ok_or_else(|| {
                        io::Error::other("scan observation arrived before its parent")
                    })?,
            )
        };
        let entry = Entry {
            id: EntryId(0),
            parent: None,
            path: observation.path.clone(),
            kind: observation.kind,
            object: observation.object,
            observed_bytes: observation.bytes,
            subtree_bytes: ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            descendants: Counts::default(),
            observed_at: Some(observation.observed_at),
            modified_at: observation.modified_at,
            created_at: observation.created_at,
            coverage: if observation.kind == EntryKind::Directory {
                Coverage::Unobserved
            } else {
                Coverage::Complete
            },
            stale: false,
        };
        self.paths.insert(entry.path.clone(), self.nodes.len());
        self.nodes.push(Node {
            entry,
            links: observation.links,
            parent,
            retain_missing: false,
        });
        Ok(())
    }
    fn invalidate_children(&mut self, path: &Path) {
        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut paths = HashMap::with_capacity(self.paths.len());
        for mut node in self.nodes.drain(..) {
            if node.entry.path != path && node.entry.path.starts_with(path) {
                continue;
            }
            node.parent = node
                .entry
                .path
                .parent()
                .and_then(|parent| paths.get(parent).copied());
            paths.insert(node.entry.path.clone(), nodes.len());
            nodes.push(node);
        }
        self.nodes = nodes;
        self.paths = paths;
    }
}
impl IncrementalSnapshotSource for ProgressiveSnapshot {
    fn accept(&mut self, event: ScanEvent<'_>) -> io::Result<()> {
        match event {
            ScanEvent::Started(_) => {}
            ScanEvent::MftProgress { .. }
            | ScanEvent::Discovering
            | ScanEvent::FileFound
            | ScanEvent::DiscoveryFinished
            | ScanEvent::TraversalFinished
            | ScanEvent::ProviderStarting(_)
            | ScanEvent::Provider(_)
            | ScanEvent::FallbackReason(_)
            | ScanEvent::Fallback => {}
            ScanEvent::Observed(observation) => self.add(observation)?,
            ScanEvent::Issue(issue) => {
                if self.issues.len() >= self.limit {
                    return Err(io::Error::other(
                        "live scan preview exceeded its issue limit",
                    ));
                }
                self.issues.push(issue.clone());
            }
            ScanEvent::DirectoryFinished { path, coverage } => {
                if coverage == Coverage::Unobserved {
                    self.invalidate_children(path);
                }
                if let Some(index) = self.paths.get(path) {
                    self.nodes[*index].entry.coverage = coverage;
                }
            }
        }
        Ok(())
    }
    fn snapshot(&mut self) -> io::Result<Option<Snapshot>> {
        if self.nodes.is_empty() {
            return Ok(None);
        }
        let mut nodes = self.nodes.clone();
        assign_ids(&mut nodes, self.previous.as_ref())?;
        account(&mut nodes);
        let now = SystemTime::now();
        let snapshot = Snapshot::new(
            nodes[0].entry.id,
            nodes.into_iter().map(|node| node.entry),
            SnapshotTimes {
                started_at: self.started,
                finished_at: now,
                reference_at: self.started,
            },
            ByteAttribution::OncePerObject,
            self.issues.clone(),
        )
        .map_err(io::Error::other)?;
        self.previous = Some(snapshot.clone());
        Ok(Some(snapshot))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(path: PathBuf, kind: EntryKind) -> Observation {
        Observation {
            path,
            kind,
            object: None,
            links: None,
            bytes: ByteSizes {
                apparent: Bytes::Known(7),
                allocated: Bytes::Known(8),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn snapshots_grow_with_stable_ids_and_partial_accounting() {
        let root = PathBuf::from(if cfg!(windows) {
            r"C:\fixture"
        } else {
            "/fixture"
        });
        let file = root.join("one");
        let mut source = ProgressiveSnapshot::new(10);
        source
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let first = source.snapshot().unwrap().unwrap();
        source
            .accept(ScanEvent::Observed(&observation(
                file.clone(),
                EntryKind::File,
            )))
            .unwrap();
        let second = source.snapshot().unwrap().unwrap();
        assert_eq!(first.root().id, second.root().id);
        assert_eq!(second.root().descendants.files, 1);
        assert!(matches!(
            second.root().subtree_bytes.apparent,
            Bytes::Partial(7)
        ));
        assert!(second.entries().any(|entry| entry.path == file));
        source
            .accept(ScanEvent::DirectoryFinished {
                path: &root,
                coverage: Coverage::Unobserved,
            })
            .unwrap();
        assert_eq!(source.snapshot().unwrap().unwrap().entries().len(), 1);
    }

    #[test]
    fn preview_limit_is_reported_without_growing_unbounded() {
        let root = PathBuf::from(if cfg!(windows) {
            r"C:\fixture"
        } else {
            "/fixture"
        });
        let mut source = ProgressiveSnapshot::new(1);
        source
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let error = source
            .accept(ScanEvent::Observed(&observation(
                root.join("overflow"),
                EntryKind::File,
            )))
            .unwrap_err();
        assert!(error.to_string().contains("limit"));
        assert_eq!(source.snapshot().unwrap().unwrap().entries().len(), 1);
    }

    #[test]
    fn seeded_preview_reuses_ids_but_never_copies_old_observations() {
        let root = PathBuf::from(if cfg!(windows) {
            r"C:\fixture"
        } else {
            "/fixture"
        });
        let mut old = ProgressiveSnapshot::new(10);
        old.accept(ScanEvent::Observed(&observation(
            root.clone(),
            EntryKind::Directory,
        )))
        .unwrap();
        old.accept(ScanEvent::Observed(&observation(
            root.join("removed"),
            EntryKind::File,
        )))
        .unwrap();
        old.accept(ScanEvent::Observed(&observation(
            root.join("changed"),
            EntryKind::File,
        )))
        .unwrap();
        let previous = old.snapshot().unwrap().unwrap();
        let prior_id = previous
            .entries()
            .find(|entry| entry.path.ends_with("changed"))
            .unwrap()
            .id;
        let mut fresh = ProgressiveSnapshot::with_previous(10, previous);
        fresh
            .accept(ScanEvent::Observed(&observation(
                root.clone(),
                EntryKind::Directory,
            )))
            .unwrap();
        let mut changed = observation(root.join("changed"), EntryKind::File);
        changed.bytes.apparent = Bytes::Known(123);
        fresh.accept(ScanEvent::Observed(&changed)).unwrap();
        let snapshot = fresh.snapshot().unwrap().unwrap();
        assert!(
            !snapshot
                .entries()
                .any(|entry| entry.path.ends_with("removed"))
        );
        let entry = snapshot
            .entries()
            .find(|entry| entry.path.ends_with("changed"))
            .unwrap();
        assert_eq!(entry.id, prior_id);
        assert_eq!(entry.observed_bytes.apparent, Bytes::Known(123));
        assert!(!entry.stale);
    }
}
