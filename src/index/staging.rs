use std::{io, path::Path};

use rusqlite::Connection;
use tempfile::TempPath;

use crate::scan::Node;

use super::{
    generated::{
        AppendScanNode, FindScanNodeByPath, NextScanDirectory, PageScanNodes, PageScanNodesByPath,
        ReadScanNode, RewindScanNodes, StoreScannedDirectory,
    },
    queries::{self, ReadQuery, WriteQuery},
};

const STAGE_BATCH: usize = 1024;

/// Provisional traversal data. SQLite owns both the observed nodes and the pending
/// directory queue. The file is private to one scan and removed after its connection closes.
pub(crate) struct DiskTree {
    connection: Connection,
    _file: TempPath,
    len: usize,
    internal_names: Vec<std::ffi::OsString>,
    canonical_directory: Option<std::path::PathBuf>,
}

pub(crate) fn staging_dir(parent: &Path) -> std::path::PathBuf {
    parent.join("staging")
}

pub(super) fn is_exact_dir(
    candidate: &Path,
    stage_dir: &Path,
    canonical_stage_dir: Option<&Path>,
) -> bool {
    dunce::simplified(candidate) == dunce::simplified(stage_dir)
        || canonical_stage_dir.is_some_and(|directory| {
            dunce::canonicalize(candidate).is_ok_and(|path| path == directory)
        })
}

impl DiskTree {
    pub(crate) fn new(directory: &Path) -> io::Result<Self> {
        let stage_dir = staging_dir(directory);
        std::fs::create_dir_all(&stage_dir)?;
        let file = tempfile::Builder::new()
            .prefix("zdirstat-scan-")
            .suffix(".sqlite")
            .tempfile_in(&stage_dir)?
            .into_temp_path();
        let connection = Connection::open(&file).map_err(io::Error::other)?;
        let stage_path: &Path = file.as_ref();
        let base = stage_path
            .file_name()
            .ok_or_else(|| io::Error::other("scan stage has no filename"))?;
        let mut internal_names = vec![base.to_os_string()];
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut name = base.to_os_string();
            name.push(suffix);
            internal_names.push(name);
        }
        let canonical_directory = dunce::canonicalize(&stage_dir).ok();
        queries::batch(
            &connection,
            "CreateScanStage",
            include_str!("../../sql/scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        queries::batch(
            &connection,
            "BeginScanStage",
            include_str!("../../sql/begin_scan_stage.sql"),
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            connection,
            _file: file,
            len: 0,
            internal_names,
            canonical_directory,
        })
    }

    pub(crate) fn owns_path(&self, path: &Path) -> bool {
        if crate::scan::internal_paths::contains(path) {
            return true;
        }
        let stage_path: &Path = self._file.as_ref();
        let Some(stage_dir) = stage_path.parent() else {
            return false;
        };
        if is_exact_dir(path, stage_dir, self.canonical_directory.as_deref()) {
            return true;
        }
        if !path
            .file_name()
            .is_some_and(|name| self.internal_names.iter().any(|internal| internal == name))
        {
            return false;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        is_exact_dir(parent, stage_dir, self.canonical_directory.as_deref())
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn append(&mut self, node: &Node, pending: bool) -> io::Result<()> {
        let bytes = bincode::serialize(node).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            AppendScanNode::builder()
                .position(self.len as i64)
                .pending(i64::from(pending))
                .path(&super::storage::NativePath::new(node.path()).0)
                .path_order(&path_order(node.path()))
                .node(&bytes)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.len += 1;
        if self.len.is_multiple_of(STAGE_BATCH) {
            queries::without_tracing(|| {
                queries::batch(
                    &self.connection,
                    "FlushScanStage",
                    include_str!("../../sql/flush_scan_stage.sql"),
                )
            })
            .map_err(io::Error::other)?;
        }
        Ok(())
    }

    pub(crate) fn get(&self, position: usize) -> io::Result<Node> {
        let row = queries::without_tracing(|| {
            ReadScanNode::builder()
                .position(position as i64)
                .build()
                .one(&self.connection)
        })
        .map_err(io::Error::other)?;
        bincode::deserialize(&row.node).map_err(io::Error::other)
    }

    pub(crate) fn find(&self, path: &Path) -> io::Result<Option<(usize, Node)>> {
        queries::without_tracing(|| {
            FindScanNodeByPath::builder()
                .path(&super::storage::NativePath::new(path).0)
                .build()
                .optional(&self.connection)
        })
        .map_err(io::Error::other)?
        .map(|row| {
            let position = usize::try_from(row.position).map_err(io::Error::other)?;
            let node = bincode::deserialize(&row.node).map_err(io::Error::other)?;
            Ok((position, node))
        })
        .transpose()
    }

    pub(crate) fn next_directory(&self) -> io::Result<Option<(usize, Node)>> {
        queries::without_tracing(|| NextScanDirectory.optional(&self.connection))
            .map_err(io::Error::other)?
            .map(|row| {
                let node = bincode::deserialize(&row.node).map_err(io::Error::other)?;
                Ok((row.position as usize, node))
            })
            .transpose()
    }

    pub(crate) fn finish_directory(&self, position: usize, node: &Node) -> io::Result<()> {
        let bytes = bincode::serialize(node).map_err(io::Error::other)?;
        queries::without_tracing(|| {
            StoreScannedDirectory::builder()
                .position(position as i64)
                .node(&bytes)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        Ok(())
    }

    pub(crate) fn rewind(&mut self, first: usize) -> io::Result<()> {
        queries::without_tracing(|| {
            RewindScanNodes::builder()
                .first(first as i64)
                .build()
                .execute(&self.connection)
        })
        .map_err(io::Error::other)?;
        self.len = first;
        Ok(())
    }

    /// Visit the staged observations in traversal order without loading the
    /// entire stage into memory. The visitor may stop on its first error.
    pub(crate) fn visit_nodes(&self, visit: impl FnMut(Node) -> io::Result<()>) -> io::Result<()> {
        self.try_visit_nodes(visit)
    }

    pub(crate) fn try_visit_nodes<E: From<io::Error>>(
        &self,
        mut visit: impl FnMut(Node) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut visited = 0;
        let mut after = -1;
        while visited < self.len {
            let page = queries::without_tracing(|| {
                PageScanNodes::builder()
                    .after(after)
                    .limit(STAGE_BATCH as i64)
                    .build()
                    .map(&self.connection, Ok::<_, rusqlite::Error>)
            })
            .map_err(io::Error::other)?;
            if page.is_empty() {
                return Err(io::Error::other("incomplete index scan staging data").into());
            }
            for row in page {
                after = row.position;
                visit(bincode::deserialize(&row.node).map_err(io::Error::other)?)?;
                visited += 1;
            }
        }
        Ok(())
    }

    pub(crate) fn visit_nodes_by_path<E: From<io::Error>>(
        &self,
        mut visit: impl FnMut(Node) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut visited = 0;
        let mut after = Vec::new();
        while visited < self.len {
            let page = queries::without_tracing(|| {
                PageScanNodesByPath::builder()
                    .after(&after)
                    .limit(STAGE_BATCH as i64)
                    .build()
                    .map(&self.connection, Ok::<_, rusqlite::Error>)
            })
            .map_err(io::Error::other)?;
            if page.is_empty() {
                return Err(io::Error::other("incomplete index scan path index").into());
            }
            for row in page {
                after = row.path_order;
                visit(bincode::deserialize(&row.node).map_err(io::Error::other)?)?;
                visited += 1;
            }
        }
        Ok(())
    }

    // Existing snapshot consumers still need the complete tree. Index writers
    // can instead consume `visit_nodes` directly in bounded pages.
    pub(crate) fn into_snapshot_nodes(self) -> io::Result<Vec<Node>> {
        let mut nodes = Vec::with_capacity(self.len);
        self.visit_nodes(|node| {
            nodes.push(node);
            Ok(())
        })?;
        Ok(nodes)
    }
}

// A component terminator sorts a directory and its descendants before a
// sibling whose name merely shares that directory's prefix. Filesystem path
// components cannot contain NUL, so the encoding remains unambiguous.
fn path_order(path: &Path) -> Vec<u8> {
    let mut key = Vec::new();
    for component in path.components() {
        key.extend_from_slice(component.as_os_str().as_encoded_bytes());
        key.push(0);
    }
    key
}

fn is_stale_staging_name(name: &str) -> bool {
    let Some(rest) = name
        .strip_prefix("zdirstat-scan-")
        .or_else(|| name.strip_prefix("zdirstat-mft-"))
    else {
        return false;
    };
    rest.ends_with(".sqlite")
        || rest.ends_with(".sqlite-journal")
        || rest.ends_with(".sqlite-wal")
        || rest.ends_with(".sqlite-shm")
}

fn is_protected_file(candidate: &Path, protected_db: Option<&Path>) -> bool {
    let Some(db) = protected_db else {
        return false;
    };
    let Some(db_parent) = db.parent() else {
        return false;
    };
    let Some(cand_parent) = candidate.parent() else {
        return false;
    };
    if dunce::simplified(cand_parent) != dunce::simplified(db_parent)
        && dunce::canonicalize(cand_parent).ok() != dunce::canonicalize(db_parent).ok()
    {
        return false;
    }
    let Some(db_name) = db.file_name() else {
        return false;
    };
    let Some(cand_name) = candidate.file_name() else {
        return false;
    };
    let eq = |a: &std::ffi::OsStr, b: &std::ffi::OsStr| {
        #[cfg(windows)]
        {
            a.to_string_lossy()
                .eq_ignore_ascii_case(&b.to_string_lossy())
        }
        #[cfg(not(windows))]
        {
            a == b
        }
    };
    if eq(cand_name, db_name) {
        return true;
    }
    ["-journal", "-wal", "-shm"].iter().any(|suffix| {
        let mut sidecar = db_name.to_os_string();
        sidecar.push(suffix);
        eq(cand_name, &sidecar)
    })
}

/// Remove unowned scan/MFT SQLite staging files left behind in the dedicated
/// `data_dir/staging` subdirectory by a crashed or aborted writer. Call only
/// while holding the exclusive writer lock for `data_dir`.
///
/// Never sweeps `data_dir` itself or any configured database parent directory.
pub(crate) fn sweep_stale_excluding(data_dir: &Path, protected_db: Option<&Path>) -> usize {
    let stage_dir = staging_dir(data_dir);
    let Ok(entries) = std::fs::read_dir(&stage_dir) else {
        return 0;
    };
    let mut removed = 0_usize;
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_stale_staging_name(name) {
            continue;
        }
        let path = entry.path();
        if is_protected_file(&path, protected_db) {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub(crate) fn sweep_stale(data_dir: &Path) -> usize {
    sweep_stale_excluding(data_dir, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_stale_removes_only_staging_subdir_files_and_protects_db() {
        let temp = tempfile::tempdir().unwrap();
        let stage = staging_dir(temp.path());
        std::fs::create_dir_all(&stage).unwrap();

        // Files directly in data_dir must never be touched even if they match staging names.
        let top_level_keep = [
            "zdirstat-scan-user.sqlite",
            "zdirstat-scan-user.sqlite-wal",
            "zdirstat-mft-user.sqlite",
            "index.sqlite3",
        ];
        for name in top_level_keep {
            std::fs::write(temp.path().join(name), b"keep").unwrap();
        }

        // Files inside staging/ matching staging names are swept unless protected.
        let remove = [
            "zdirstat-scan-abc123.sqlite",
            "zdirstat-scan-abc123.sqlite-journal",
            "zdirstat-scan-xyz.sqlite-wal",
            "zdirstat-mft-999.sqlite",
            "zdirstat-mft-999.sqlite-shm",
        ];
        let protected = stage.join("zdirstat-scan-protected.sqlite");
        let protected_wal = stage.join("zdirstat-scan-protected.sqlite-wal");
        let stage_keep = ["notes.txt", "zdirstat-scan-notes.txt"];
        for name in remove.iter().chain(stage_keep.iter()) {
            std::fs::write(stage.join(name), b"x").unwrap();
        }
        std::fs::write(&protected, b"db").unwrap();
        std::fs::write(&protected_wal, b"wal").unwrap();

        assert_eq!(
            sweep_stale_excluding(temp.path(), Some(&protected)),
            remove.len()
        );
        for name in remove {
            assert!(!stage.join(name).exists(), "{name} should be removed");
        }
        for name in stage_keep {
            assert!(stage.join(name).exists(), "{name} should be kept");
        }
        assert!(protected.exists(), "protected db should be kept");
        assert!(protected_wal.exists(), "protected db wal should be kept");
        for name in top_level_keep {
            assert!(
                temp.path().join(name).exists(),
                "top-level {name} should be kept"
            );
        }
    }
}
