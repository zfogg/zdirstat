use std::{
    io,
    ops::ControlFlow,
    path::{Component, Path},
};

use crate::{
    scan::{NativeSnapshotProvider, check_directory, observe_file},
    snapshot::{Coverage, Entry, EntryId, EntryKind, Snapshot},
};

/// A real file or directory selected from a snapshot with native provenance.
pub(super) struct FileTarget {
    entry: Entry,
    ancestors: Vec<Entry>,
}

impl FileTarget {
    pub(super) fn from_snapshot(snapshot: &Snapshot, id: EntryId) -> Option<Self> {
        let entry = snapshot.entry(id)?;
        let root = snapshot.root();
        if snapshot.archive().is_some() {
            return None;
        }
        Self::from_indexed(root, entry, |id| snapshot.entry(id))
    }

    /// Build from one pinned index generation; native identity checks still
    /// run before any editor or desktop handoff.
    pub(super) fn from_indexed<'a>(
        root: &'a Entry,
        entry: &'a Entry,
        lookup: impl Fn(EntryId) -> Option<&'a Entry>,
    ) -> Option<Self> {
        if !matches!(entry.kind, EntryKind::File | EntryKind::Directory)
            || entry.stale
            || !entry.path.is_absolute()
        {
            return None;
        }
        if entry.id == root.id && entry.kind == EntryKind::Directory {
            return Some(Self {
                entry: entry.clone(),
                ancestors: Vec::new(),
            });
        }
        let relative = entry.path.strip_prefix(&root.path).ok()?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        let mut ancestors = Vec::new();
        let mut parent = entry.parent;
        for path in entry.path.ancestors().skip(1) {
            let directory = lookup(parent?)?;
            if directory.path != path || directory.kind != EntryKind::Directory || directory.stale {
                return None;
            }
            ancestors.push(directory.clone());
            if directory.id == root.id {
                ancestors.reverse();
                return Some(Self {
                    entry: entry.clone(),
                    ancestors,
                });
            }
            parent = directory.parent;
        }
        None
    }

    pub(super) fn path(&self) -> &Path {
        &self.entry.path
    }

    pub(super) fn root(&self) -> &Path {
        self.ancestors
            .first()
            .map_or(self.path(), |root| root.path.as_path())
    }

    pub(super) fn check_for_edit(&self) -> io::Result<()> {
        if self.entry.kind != EntryKind::File || self.entry.coverage != Coverage::Complete {
            return Err(io::Error::other("select an observed regular file to edit"));
        }
        self.revalidate()
    }

    pub(super) fn revalidate(&self) -> io::Result<()> {
        for directory in &self.ancestors {
            check_directory(directory)?;
        }
        let (current, issues) = observe_file(self.path())?;
        if let Some(error) = issues.into_iter().next() {
            return Err(error);
        }
        if current.kind != self.entry.kind
            || self.entry.object.is_none()
            || self.entry.object != current.object
            || self.entry.created_at != current.created_at
        {
            return Err(io::Error::other("the selected path has changed on disk"));
        }
        Ok(())
    }

    pub(super) fn rescan(&self, previous: &Snapshot) -> io::Result<Snapshot> {
        let root = self.ancestors.first().unwrap_or(&self.entry);
        check_directory(root)?;
        let snapshot = NativeSnapshotProvider
            .scan(self.root(), Some(previous), |_| ControlFlow::Continue(()))?;
        check_directory(root)?;
        Ok(snapshot)
    }
}

/// Find the same selected name after an editor's atomic save changes its ID.
#[cfg(test)]
fn entry_for_path(snapshot: &Snapshot, path: &Path) -> Option<EntryId> {
    snapshot
        .entries()
        .find(|entry| entry.path == path)
        .map(|entry| entry.id)
}

#[cfg(test)]
mod tests {
    use std::{fs, io::Write};

    use crate::snapshot::{ByteMetric, Bytes, LocalSnapshotProvider};

    use super::*;

    #[test]
    fn rescan_handles_replacement_and_disappearance_with_updated_totals() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let path = root.join("-selected file.txt");
        fs::write(&path, "a").unwrap();
        let before = NativeSnapshotProvider.open(&root).unwrap();
        let id = entry_for_path(&before, &path).unwrap();
        let target = FileTarget::from_snapshot(&before, id).unwrap();
        target.check_for_edit().unwrap();
        let indexed = FileTarget::from_indexed(before.root(), before.entry(id).unwrap(), |id| {
            before.entry(id)
        })
        .unwrap();
        indexed.check_for_edit().unwrap();
        assert!(
            FileTarget::from_indexed(before.root(), before.entry(id).unwrap(), |_| None).is_none()
        );

        let mut replacement = tempfile::NamedTempFile::new_in(&root).unwrap();
        replacement.write_all(b"updated").unwrap();
        replacement.persist(&path).unwrap();
        assert!(target.check_for_edit().is_err());
        assert!(indexed.check_for_edit().is_err());
        let after = target.rescan(&before).unwrap();
        let selected = after.entry(entry_for_path(&after, &path).unwrap()).unwrap();
        assert_eq!(selected.observed_bytes.apparent, Bytes::Known(7));
        assert_eq!(
            after.root().subtree_bytes.get(ByteMetric::Apparent),
            Bytes::Known(7)
        );

        fs::remove_file(&path).unwrap();
        let after = target.rescan(&after).unwrap();
        assert!(entry_for_path(&after, &path).is_none());
        assert_eq!(after.root().subtree_bytes.apparent, Bytes::Known(0));
    }
}
