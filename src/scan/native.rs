use std::{
    borrow::Cow,
    fs, io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};

use super::Observation;

pub(crate) fn observe(path: &Path) -> io::Result<(Observation, Vec<io::Error>)> {
    observe_with_metadata(path, None)
}

pub(super) fn observe_with_metadata(
    path: &Path,
    cached: Option<fs::Metadata>,
) -> io::Result<(Observation, Vec<io::Error>)> {
    observe_with_metadata_mode(Cow::Borrowed(path), cached, true, None)
}

pub(super) fn observe_owned_with_metadata(
    path: PathBuf,
    cached: Option<fs::Metadata>,
    include_allocation: bool,
    ntfs_volume: Option<u64>,
) -> io::Result<(Observation, Vec<io::Error>)> {
    observe_with_metadata_mode(Cow::Owned(path), cached, include_allocation, ntfs_volume)
}

fn observe_with_metadata_mode(
    path: Cow<'_, Path>,
    cached: Option<fs::Metadata>,
    _include_allocation: bool,
    _ntfs_volume: Option<u64>,
) -> io::Result<(Observation, Vec<io::Error>)> {
    #[cfg(windows)]
    let metadata = match cached {
        Some(metadata) => metadata,
        None => platform::metadata(&path)?,
    };
    #[cfg(not(windows))]
    let metadata = match cached {
        Some(metadata) => metadata,
        None => fs::symlink_metadata(&path)?,
    };
    #[cfg(windows)]
    let native = platform::details(&path, &metadata, _include_allocation, _ntfs_volume)?;
    #[cfg(not(windows))]
    let native = platform::details(&path, &metadata)?;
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
            path: path.into_owned(),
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
pub(super) use platform::{mft_file_allocation, observe_mft_root, open_mft_root};

#[cfg(windows)]
pub(super) use platform::dust_ntfs_volume;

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
