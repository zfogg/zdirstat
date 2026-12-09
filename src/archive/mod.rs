//! Read archive metadata into a virtual tree without extracting members.

mod tar;
mod tree;
mod zip;

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek},
    path::Path,
    time::SystemTime,
};

use crate::snapshot::Snapshot;

/// Independent ceilings for archive listing and in-memory indexing.
#[derive(Clone, Copy, Debug)]
pub struct ArchiveLimits {
    /// Applies separately to input records and to visible entries, excluding the virtual root.
    pub max_entries: usize,
    pub max_path_bytes: usize,
    pub max_depth: usize,
    /// Caps ZIP directory data, TAR extension storage, and the total length of indexed paths.
    pub max_metadata_bytes: u64,
    pub max_member_bytes: u64,
    /// Maximum input and decoded stream lengths for compressed TAR.
    pub max_stream_bytes: u64,
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: 250_000,
            max_path_bytes: 4096,
            max_depth: 128,
            max_metadata_bytes: 64 << 20,
            max_member_bytes: 1 << 40,
            max_stream_bytes: 16 << 30,
        }
    }
}

#[derive(Debug)]
pub enum ArchiveError {
    Io(io::Error),
    Corrupt(String),
    Unsupported(&'static str),
    Encrypted,
    Limit(&'static str),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "cannot read archive input: {error}"),
            Self::Corrupt(message) => write!(f, "corrupt archive: {message}"),
            Self::Unsupported(feature) => {
                write!(f, "unsupported archive format or feature: {feature}")
            }
            Self::Encrypted => write!(f, "encrypted ZIP metadata or members are unsupported"),
            Self::Limit(limit) => write!(f, "archive exceeds the {limit} limit"),
        }
    }
}

impl std::error::Error for ArchiveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl ArchiveError {
    fn corrupt(message: impl Into<String>) -> Self {
        Self::Corrupt(message.into())
    }
}

/// Open a regular file as an archive, returning `None` for ordinary files.
///
/// Skipped member names can produce a partial snapshot. A malformed or unsupported
/// container and exhausted resource budgets produce an error without a snapshot.
pub fn open_archive(path: &Path) -> Result<Option<Snapshot>, ArchiveError> {
    open_archive_with_limits(path, ArchiveLimits::default())
}

pub fn open_archive_with_limits(
    path: &Path,
    limits: ArchiveLimits,
) -> Result<Option<Snapshot>, ArchiveError> {
    crate::operation_metrics::measured("archive.open", || open_archive_impl(path, limits))
}

fn open_archive_impl(path: &Path, limits: ArchiveLimits) -> Result<Option<Snapshot>, ArchiveError> {
    let started = SystemTime::now();
    let path = std::path::absolute(path).map_err(ArchiveError::Io)?;
    let Some((mut file, container_bytes)) = open_regular(&path)? else {
        return Ok(None);
    };
    let mut header = Vec::with_capacity(2 * tar::BLOCK);
    (&mut file)
        .take(tar::BLOCK as u64)
        .read_to_end(&mut header)
        .map_err(ArchiveError::Io)?;
    if header.len() == tar::BLOCK && header.iter().all(|&byte| byte == 0) {
        (&mut file)
            .take(tar::BLOCK as u64)
            .read_to_end(&mut header)
            .map_err(ArchiveError::Io)?;
    }
    let Some(format) = detect(&header, &path)? else {
        return Ok(None);
    };
    file.rewind().map_err(ArchiveError::Io)?;
    let mut tree = tree::Tree::new(limits);
    match format {
        Format::Zip => zip::read(file, container_bytes, &mut tree)?,
        Format::Tar => tar::read_plain(file, container_bytes, &mut tree)?,
        Format::Gzip => tar::read_gzip(file, container_bytes, &mut tree)?,
    }
    let snapshot = tree.finish(path, container_bytes, started)?;
    if crate::telemetry::enabled() {
        use crate::operation_metrics::Size;
        use crate::telemetry::KeyValue;

        static ENTRIES: Size = Size::new(
            crate::telemetry::INSTRUMENTATION_SCOPE,
            "zdirstat.archive.entries",
            "{entry}",
        );
        static BYTES: Size = Size::new(
            crate::telemetry::INSTRUMENTATION_SCOPE,
            "zdirstat.archive.container.size",
            "By",
        );
        static ISSUES: Size = Size::new(
            crate::telemetry::INSTRUMENTATION_SCOPE,
            "zdirstat.archive.issues",
            "{issue}",
        );
        let format = match format {
            Format::Zip => "zip",
            Format::Tar => "tar",
            Format::Gzip => "tar.gz",
        };
        let attributes = [KeyValue::new("archive.format", format)];
        ENTRIES.record(
            snapshot.entries().len().saturating_sub(1) as u64,
            &attributes,
        );
        BYTES.record(container_bytes, &attributes);
        ISSUES.record(snapshot.issues().len() as u64, &attributes);
    }
    Ok(Some(snapshot))
}

fn open_regular(path: &Path) -> Result<Option<(File, u64)>, ArchiveError> {
    if !fs::metadata(path).map_err(ArchiveError::Io)?.is_file() {
        return Ok(None);
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A file replaced by a FIFO between the lookups must not stall the caller.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(ArchiveError::Io)?;
    let metadata = file.metadata().map_err(ArchiveError::Io)?;
    Ok(metadata.is_file().then_some((file, metadata.len())))
}

enum Format {
    Zip,
    Tar,
    Gzip,
}

fn detect(header: &[u8], path: &Path) -> Result<Option<Format>, ArchiveError> {
    let format = if matches!(header.get(..4), Some(b"PK\x03\x04" | b"PK\x05\x06")) {
        if header.starts_with(b"PK\x03\x04")
            && header.get(6..8).is_some_and(|bits| bits[1] & 0x20 != 0)
        {
            return Err(ArchiveError::Encrypted);
        }
        Format::Zip
    } else if header.starts_with(b"PK\x07\x08") {
        return Err(ArchiveError::Unsupported("split ZIP archive"));
    } else if header.starts_with(b"\x1f\x8b") {
        Format::Gzip
    } else if header.starts_with(b"BZh") {
        return Err(ArchiveError::Unsupported("bzip2 wrapper"));
    } else if header.starts_with(b"\xfd7zXZ\x00") {
        return Err(ArchiveError::Unsupported("xz wrapper"));
    } else if header.starts_with(b"\x28\xb5\x2f\xfd")
        || matches!(header.get(..4), Some([0x50..=0x5f, 0x2a, 0x4d, 0x18]))
    {
        return Err(ArchiveError::Unsupported("Zstandard wrapper"));
    } else if tar::has_signature(header) {
        Format::Tar
    } else if suffix(path, b".zip") {
        Format::Zip
    } else if suffix(path, b".tar") || header.get(257..262) == Some(b"ustar") {
        Format::Tar
    } else if [
        b".tar.gz".as_slice(),
        b".tgz",
        b".tar.bz2",
        b".tbz",
        b".tbz2",
        b".tar.xz",
        b".txz",
        b".tar.zst",
        b".tzst",
    ]
    .iter()
    .any(|extension| suffix(path, extension))
    {
        return Err(ArchiveError::corrupt("missing compression signature"));
    } else {
        return Ok(None);
    };
    Ok(Some(format))
}

fn suffix(path: &Path, extension: &[u8]) -> bool {
    path.file_name()
        .map(|name| name.as_encoded_bytes())
        .and_then(|name| name.get(name.len().checked_sub(extension.len())?..))
        .is_some_and(|end| end.eq_ignore_ascii_case(extension))
}
