use std::{fs, io, path::Path, time::SystemTime};

use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};

use super::Observation;

pub(crate) fn observe(path: &Path) -> io::Result<(Observation, Vec<io::Error>)> {
    let metadata = fs::symlink_metadata(path)?;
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

#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

#[cfg(windows)]
pub(crate) use platform::file_identity;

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
