use std::{fs, io, path::Path, time::SystemTime};

use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};

use super::Observation;

pub(crate) fn observe(path: &Path) -> io::Result<(Observation, Vec<io::Error>)> {
    observe_with_metadata(path, None)
}

pub(super) fn observe_with_metadata(
    path: &Path,
    cached: Option<fs::Metadata>,
) -> io::Result<(Observation, Vec<io::Error>)> {
    #[cfg(windows)]
    let metadata = match cached {
        Some(metadata) => metadata,
        None => platform::metadata(path)?,
    };
    #[cfg(not(windows))]
    let metadata = match cached {
        Some(metadata) => metadata,
        None => fs::symlink_metadata(path)?,
    };
    let native = platform::details(path, &metadata)?;
    let metadata = native.metadata.unwrap_or(metadata);
    let file_type = metadata.file_type();
    let kind = if file_type.is_symlink() || (native.reparse && file_type.is_dir()) {
        EntryKind::Symlink
    } else if file_type.is_dir() {
        EntryKind::Directory
    } else if file_type.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    Ok((
        Observation {
            path: path.to_owned(),
            kind,
            object: native.object,
            links: native.links,
            bytes: ByteSizes {
                apparent: Bytes::Known(metadata.len()),
                allocated: native.allocated,
            },
            observed_at: SystemTime::now(),
            modified_at: metadata.modified().ok(),
            created_at: metadata.created().ok(),
        },
        native.errors,
    ))
}

struct Details {
    metadata: Option<fs::Metadata>,
    object: Option<ObjectId>,
    links: Option<u64>,
    allocated: Bytes,
    reparse: bool,
    errors: Vec<io::Error>,
}

#[cfg(unix)]
mod platform {
    use std::os::unix::fs::MetadataExt;

    use super::*;

    pub(super) fn details(_: &Path, metadata: &fs::Metadata) -> io::Result<Details> {
        Ok(Details {
            metadata: None,
            object: Some(ObjectId {
                volume: metadata.dev(),
                file: metadata.ino().into(),
            }),
            links: Some(metadata.nlink()),
            allocated: metadata
                .blocks()
                .checked_mul(512)
                .map_or(Bytes::Unknown, Bytes::Known),
            reparse: false,
            errors: Vec::new(),
        })
    }
}

#[cfg(all(test, windows))]
mod cached_metadata_tests {
    use super::*;

    #[test]
    fn reopened_file_metadata_supersedes_a_stale_directory_entry() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        fs::write(&path, b"old").unwrap();
        let cached = fs::read_dir(temp.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"new contents").unwrap();
        let (observation, issues) = observe_with_metadata(&path, Some(cached)).unwrap();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(observation.bytes.apparent, Bytes::Known(12));
    }
}

#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

#[cfg(windows)]
pub(crate) use platform::file_identity;

#[cfg(windows)]
pub(super) use platform::{apply_worker_token, worker_token};

#[cfg(not(windows))]
#[derive(Clone)]
pub(super) struct WorkerToken;

#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)] // Match the fallible Windows token capture.
pub(super) fn worker_token() -> io::Result<WorkerToken> {
    Ok(WorkerToken)
}

#[cfg(not(windows))]
#[allow(clippy::unnecessary_wraps)] // Match the fallible Windows token attachment.
pub(super) fn apply_worker_token(_: &WorkerToken) -> io::Result<()> {
    Ok(())
}

#[cfg(windows)]
pub(super) use platform::read_dir;

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;

    pub(super) fn details(_: &Path, _: &fs::Metadata) -> io::Result<Details> {
        Ok(Details {
            metadata: None,
            object: None,
            links: None,
            allocated: Bytes::Unknown,
            reparse: false,
            errors: Vec::new(),
        })
    }
}
