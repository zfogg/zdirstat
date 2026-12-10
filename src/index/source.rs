//! Direct, read-only snapshots from an existing index.
use crate::{
    loading::{LoadingReporter, SnapshotSource},
    snapshot::{EntryKind, Snapshot},
};
use std::{ops::ControlFlow, path::PathBuf};

pub struct LocalIndexSource {
    pub database: PathBuf,
    pub requested: PathBuf,
}
impl SnapshotSource for LocalIndexSource {
    fn load(
        &mut self,
        progress: &dyn LoadingReporter,
        _publish: &mut dyn FnMut(Snapshot) -> ControlFlow<()>,
    ) -> Result<Snapshot, Box<dyn std::error::Error + Send + Sync>> {
        let requested = std::path::absolute(&self.requested)?;
        let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
        let read = super::Index::read_existing(&self.database).map_err(|error| format!("cannot read local index {:?}: {error}. Start the indexer or use --server HOST --indexed to connect to the service.", self.database))?;
        let mut roots = read.roots()?;
        roots.sort_by_key(|root| std::cmp::Reverse(root.components().count()));
        for root in roots {
            let entry = match read.by_path(&root, &requested)? {
                Some(entry) => Some(entry),
                None if canonical != requested => read.by_path(&root, &canonical)?,
                None => None,
            };
            if let Some(entry) = entry {
                if entry.entry.kind != EntryKind::Directory {
                    return Err(
                        format!("indexed path {:?} is not a directory", entry.entry.path).into(),
                    );
                }
                let snapshot = read
                    .snapshot_with(&root, |entry| {
                        if entry.entry.kind == EntryKind::File {
                            progress.advance(1);
                        }
                        Ok(())
                    })?
                    .ok_or("the index has no committed snapshot yet")?;
                progress.finish();
                if entry.entry.id == snapshot.root().id {
                    return Ok(snapshot);
                }
                return snapshot
                    .subtree(entry.entry.id)
                    .ok_or_else(|| "indexed subtree disappeared from its snapshot".into());
            }
        }
        Err(format!(
            "path {requested:?} is not in local index {:?}, or its first scan is still pending",
            self.database
        )
        .into())
    }
}
