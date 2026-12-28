//! Raw NTFS volume discovery, MFT scanning, and directory-index readers.
//!
//! A mounted subtree must first be mapped to its actual mount root. A volume
//! open is read-only but still requires permission to read the backing device.

mod alloc;
mod bulk;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod compact;
#[cfg(windows)]
mod extents;
pub mod index;
mod parallel;
mod pipeline;
mod provider;
pub mod volume;

#[allow(
    unused_imports,
    reason = "direct-MFT service integration consumes this seam"
)]
pub(crate) use pipeline::verified_mft_link_observation;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(unused_imports, reason = "direct-MFT service source integration")]
pub(crate) use provider::PinnedScopedIndex;
#[cfg(windows)]
pub(crate) use provider::{DirectRootSelection, full_volume_record_capacity};
#[allow(
    unused_imports,
    reason = "resumable daemon MFT initial scan consumes these exports"
)]
pub(crate) use provider::{
    MftCompletion, MftEmittedEntry, MftScanPhase, MftStep, MftStepProgress, ResumableMftScan,
};
#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
#[doc(hidden)]
pub use provider::{probe_windows_retained_root_path, probe_windows_root_volume_binding};
pub(super) use provider::{scan, scan_staged};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    num::{NonZeroU64, NonZeroUsize},
    path::{Component, Path, PathBuf},
};

use ntfs_mft::{MftError, RawMft, RawMftEntry, RawMftScanOptions};

/// Mask for the 48-bit MFT record number inside a 64-bit NTFS file reference.
pub(super) const RECORD_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// Record number of the NTFS root directory (`\`).
pub(super) const ROOT_DIRECTORY_RECORD: u64 = 5;

/// First MFT record slot used by ordinary user files and directories.
pub(super) const FIRST_USER_RECORD: u64 = 24;

/// Extract the 48-bit MFT record number from a sequence-bearing file reference.
pub(super) const fn record_number(reference: u64) -> u64 {
    reference & RECORD_MASK
}

/// Combined read+seek trait object boundary shared by buffered MFT streams.
pub(super) trait ReadSeek: io::Read + io::Seek {}
impl<T: io::Read + io::Seek> ReadSeek for T {}

/// Convert an `ntfs-mft` error into an `io::Error` while preserving permission
/// and unsupported-volume classifications for fallback reporting.
pub(super) fn mft_io_error(error: MftError) -> io::Error {
    match error {
        MftError::NotElevated => io::Error::new(io::ErrorKind::PermissionDenied, error),
        MftError::Io(io) => io,
        #[cfg(windows)]
        MftError::WinApi(ref win) if win.code().0 as u32 == 0x8007_0005 => {
            io::Error::new(io::ErrorKind::PermissionDenied, error)
        }
        MftError::InvalidMountPoint(_) => io::Error::new(io::ErrorKind::Unsupported, error),
        other => io::Error::other(other),
    }
}

/// Flow-control and cancellation interface used while verifying scoped NTFS roots.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) trait RootVerificationFlow {
    fn cancelled(&self) -> bool;
    fn credit(&self) -> io::Result<()>;
    fn inspected(&self, child: bool) -> io::Result<()>;
}

#[cfg(all(test, any(windows, target_os = "linux", target_os = "macos")))]
impl RootVerificationFlow for () {
    fn cancelled(&self) -> bool {
        false
    }
    fn credit(&self) -> io::Result<()> {
        Ok(())
    }
    fn inspected(&self, _child: bool) -> io::Result<()> {
        Ok(())
    }
}

/// Geometry of a readable NTFS master file table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MftGeometry {
    /// Allocation unit of the underlying NTFS filesystem, in bytes.
    pub cluster_size: u64,
    /// Size of an individual MFT record, in bytes.
    pub file_record_size: usize,
    /// Addressable record capacity, including unused and extension slots.
    pub record_capacity: u64,
}

/// Fast, read-only check whether `path` resides on an NTFS filesystem.
///
/// Safe for both privileged and unprivileged callers; never prints errors and
/// returns `false` if `path` does not exist or cannot be inspected.
pub fn is_ntfs_path(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        is_ntfs_path_linux(path)
    }
    #[cfg(windows)]
    {
        is_ntfs_path_windows(path)
    }
    #[cfg(target_os = "macos")]
    {
        is_ntfs_path_macos(path)
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = path;
        false
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
struct LinuxMountMatch {
    mount_point: PathBuf,
    fstype: Vec<u8>,
    major: u32,
    minor: u32,
}

#[cfg(target_os = "linux")]
fn is_ntfs_path_linux(path: &Path) -> bool {
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

    const NTFS_SB_MAGIC: u64 = 0x5346_544e;

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(metadata) = std::fs::metadata(&resolved) else {
        return false;
    };
    if let Ok(c_path) = std::ffi::CString::new(resolved.as_os_str().as_bytes()) {
        let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: c_path is NUL-terminated and stat points to valid writable storage.
        if unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) } == 0 {
            // SAFETY: libc::statfs succeeded and initialized stat.
            let stat = unsafe { stat.assume_init() };
            #[allow(
                clippy::unnecessary_cast,
                reason = "libc::statfs::f_type width and signedness vary by Linux target"
            )]
            if (stat.f_type as u64) == NTFS_SB_MAGIC {
                return true;
            }
        }
    }
    let Ok(mountinfo) = std::fs::read("/proc/self/mountinfo") else {
        return false;
    };
    let dev = metadata.dev();
    let target_dev = (libc::major(dev), libc::minor(dev));
    let Some(matched) = find_linux_mount(&mountinfo, &resolved, target_dev) else {
        return false;
    };
    match matched.fstype.as_slice() {
        b"ntfs" | b"ntfs3" => true,
        b"fuseblk" => {
            let udev_path = format!("/run/udev/data/b{}:{}", matched.major, matched.minor);
            if let Ok(data) = std::fs::read(&udev_path)
                && let Some(is_ntfs) = udev_data_is_ntfs(&data)
            {
                return is_ntfs;
            }
            ntfs_mft::Volume::from_mount_point(&matched.mount_point).is_ok()
        }
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn find_linux_mount(
    mountinfo: &[u8],
    target: &Path,
    target_dev: (u32, u32),
) -> Option<LinuxMountMatch> {
    use std::os::unix::ffi::OsStringExt;

    let mut best: Option<LinuxMountMatch> = None;
    for line in mountinfo.split(|&c| c == b'\n') {
        let Some(split) = line.windows(3).position(|v| v == b" - ") else {
            continue;
        };
        let left: Vec<_> = line[..split].split(|&c| c == b' ').collect();
        let right: Vec<_> = line[split + 3..].split(|&c| c == b' ').collect();
        if left.len() < 5 || right.len() < 2 {
            continue;
        }
        let Ok((major, minor)) = parse_linux_mount_device(left[2]) else {
            continue;
        };
        if (major, minor) != target_dev {
            continue;
        }
        let Ok(unescaped) = unescape_linux_mount(left[4]) else {
            continue;
        };
        let mount_point = PathBuf::from(std::ffi::OsString::from_vec(unescaped));
        if !target.starts_with(&mount_point) {
            continue;
        }
        let mount_len = mount_point.as_os_str().len();
        if best
            .as_ref()
            .is_none_or(|current| mount_len >= current.mount_point.as_os_str().len())
        {
            best = Some(LinuxMountMatch {
                mount_point,
                fstype: right[0].to_vec(),
                major,
                minor,
            });
        }
    }
    best
}

#[cfg(target_os = "linux")]
fn parse_linux_mount_device(input: &[u8]) -> io::Result<(u32, u32)> {
    let value = std::str::from_utf8(input).map_err(io::Error::other)?;
    let (major, minor) = value
        .split_once(':')
        .ok_or_else(|| io::Error::other("invalid mount device identity"))?;
    Ok((
        major.parse().map_err(io::Error::other)?,
        minor.parse().map_err(io::Error::other)?,
    ))
}

#[cfg(target_os = "linux")]
fn unescape_linux_mount(input: &[u8]) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] != b'\\' {
            output.push(input[i]);
            i += 1;
            continue;
        }
        let digits = input
            .get(i + 1..i + 4)
            .ok_or_else(|| io::Error::other("invalid mount escape"))?;
        if !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
            return Err(io::Error::other("invalid mount escape"));
        }
        let value = u16::from(digits[0] - b'0') * 64
            + u16::from(digits[1] - b'0') * 8
            + u16::from(digits[2] - b'0');
        output.push(u8::try_from(value).map_err(io::Error::other)?);
        i += 4;
    }
    Ok(output)
}

#[cfg(target_os = "linux")]
fn udev_data_is_ntfs(data: &[u8]) -> Option<bool> {
    let mut saw_fs_type = false;
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(value) = line.strip_prefix(b"E:ID_FS_TYPE=") {
            saw_fs_type = true;
            if value.len() >= 4 && value[..4].eq_ignore_ascii_case(b"ntfs") {
                return Some(true);
            }
        }
    }
    saw_fs_type.then_some(false)
}

#[cfg(windows)]
fn is_ntfs_path_windows(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};

    if std::fs::metadata(path).is_err() {
        return false;
    }
    let input: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut volume_root = vec![0u16; 32768];
    // SAFETY: input is NUL-terminated and volume_root is writable for its full length.
    if unsafe {
        GetVolumePathNameW(
            input.as_ptr(),
            volume_root.as_mut_ptr(),
            volume_root.len() as u32,
        )
    } == 0
    {
        return false;
    }
    let mut fs_name = [0u16; 64];
    // SAFETY: volume_root is NUL-terminated and fs_name is writable for its full length.
    if unsafe {
        GetVolumeInformationW(
            volume_root.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    } == 0
    {
        return false;
    }
    let end = fs_name
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(fs_name.len());
    String::from_utf16(&fs_name[..end]).is_ok_and(|name| name.eq_ignore_ascii_case("ntfs"))
}

#[cfg(target_os = "macos")]
fn is_ntfs_path_macos(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if std::fs::metadata(&resolved).is_err() {
        return false;
    }
    let Ok(c_path) = std::ffi::CString::new(resolved.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: c_path is NUL-terminated and stat points to valid writable storage.
    if unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: libc::statfs succeeded and initialized stat.
    let stat = unsafe { stat.assume_init() };
    let raw: Vec<u8> = stat
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    std::str::from_utf8(&raw).is_ok_and(|name| name.to_ascii_lowercase().contains("ntfs"))
}

/// Inspect an NTFS mount without changing the volume.
///
/// `mount_root` must be the volume's mount root, not a directory inside it.
/// This is a capability probe; record capacity is not a count of files.
pub fn probe(mount_root: &Path) -> ntfs_mft::MftResult<MftGeometry> {
    let volume = ntfs_mft::Volume::from_mount_point(mount_root)?;
    geometry(&volume)
}

/// Inspect a raw NTFS partition or image on Unix-like systems.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn probe_device(device: &Path) -> ntfs_mft::MftResult<MftGeometry> {
    let volume = ntfs_mft::Volume::from_device_path(device)?;
    geometry(&volume)
}

fn geometry(volume: &ntfs_mft::Volume) -> ntfs_mft::MftResult<MftGeometry> {
    let mft = volume.raw_mft()?;
    Ok(MftGeometry {
        cluster_size: mft.cluster_size(),
        file_record_size: mft.file_record_size(),
        record_capacity: mft.record_count(),
    })
}

/// Entries from an MFT scan and evidence of slots that could not be accounted for.
///
/// This is a live observation, not an atomic snapshot. The filesystem can
/// change during collection, including while the allocation bitmap is read.
pub struct MftRecords {
    pub entries: Vec<RawMftEntry>,
    /// Bitmap-used slots that were neither returned nor verified as extensions.
    /// The list retains at most 4096 examples; see `unaccounted_count` for the total.
    pub unaccounted_slots: Vec<u64>,
    pub unaccounted_count: u64,
    /// Slots without allocation evidence; their absence cannot prove deletion.
    pub unknown_bitmap_slots: u64,
}

/// Completeness evidence for one returned base record.
#[derive(Debug)]
pub struct MftEvidence {
    /// Metadata categories inspected successfully, when the record was readable.
    pub metadata: Option<ntfs_mft::MftMetadata>,
    /// The two observations differed, or the verification read failed.
    pub changed_or_unreadable: bool,
    /// Physical bytes validated from the unnamed sparse/compressed runlist.
    pub physical_allocation: Option<u64>,
}

/// Inspect record attributes and detect records that changed during a live scan.
///
/// This reads the logical MFT stream, not the individual filesystem paths.
/// A caller must not infer complete coverage from a missing or incomplete field.
pub fn inspect_records(
    mft: &RawMft<'_>,
    records: &MftRecords,
) -> ntfs_mft::MftResult<Vec<MftEvidence>> {
    inspect_records_cancellable(mft, records, |_, _| std::ops::ControlFlow::Continue(()))
        .map_err(ntfs_mft::MftError::Io)
}

/// Inspect MFT metadata while reporting progress and honoring cancellation.
pub fn inspect_records_cancellable(
    mft: &RawMft<'_>,
    records: &MftRecords,
    progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
) -> io::Result<Vec<MftEvidence>> {
    let mut output = Vec::with_capacity(records.entries.len());
    inspect_records_visit(mft, records, progress, |_, evidence| {
        output.push(evidence);
        Ok(())
    })?;
    Ok(output)
}

/// Visit verified records individually so callers can stage evidence on disk.
pub(crate) fn inspect_records_visit(
    mft: &RawMft<'_>,
    records: &MftRecords,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
    mut visit: impl FnMut(&RawMftEntry, MftEvidence) -> io::Result<()>,
) -> io::Result<()> {
    let mut inspector = MftInspector::new(mft)?;
    for (index, entry) in records.entries.iter().enumerate() {
        if index.is_multiple_of(256)
            && progress(index as u64, records.entries.len() as u64).is_break()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        visit(entry, inspector.inspect(entry))?;
    }
    Ok(())
}

/// Reuses independent MFT readers across random record inspections. This permits
/// scoped directory discovery to validate only records in the selected subtree.
pub(crate) struct MftInspector {
    stream: ntfs_mft::MftStream<bulk::BufferedSeeker<ntfs_mft::MftByteReader>>,
    cluster_size: u64,
}

/// Poll cancellation at most sixteen expensive allocation checks apart.
#[cfg(windows)]
pub(super) fn poll_expensive_verification(
    counter: &mut u8,
    expensive: bool,
    poll: impl FnOnce() -> std::ops::ControlFlow<()>,
) -> io::Result<()> {
    if expensive {
        if *counter == 0 && poll().is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        *counter = (*counter + 1) % 16;
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod expensive_verification_tests {
    use super::poll_expensive_verification;
    use std::ops::ControlFlow;

    #[test]
    fn cancellation_is_checked_before_each_batch_of_expensive_verifications() {
        let mut counter = 0;
        let mut polls = 0;
        for _ in 0..16 {
            poll_expensive_verification(&mut counter, true, || {
                polls += 1;
                ControlFlow::Continue(())
            })
            .unwrap();
            poll_expensive_verification(&mut counter, false, || panic!("ordinary record polled"))
                .unwrap();
        }
        assert_eq!(polls, 1);
        let error =
            poll_expensive_verification(&mut counter, true, || ControlFlow::Break(())).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(counter, 0);
    }
}

#[cfg(all(test, windows))]
type BatchInspectionHook = Box<dyn FnMut(&mut RawMftEntry) -> io::Result<()>>;
#[cfg(all(test, windows))]
thread_local! {
    static BEFORE_BATCH_INSPECTION: std::cell::RefCell<Option<BatchInspectionHook>> = std::cell::RefCell::new(None);
}

#[cfg(all(test, windows))]
pub(crate) fn with_test_batch_inspection<T>(
    hook: impl FnMut(&mut RawMftEntry) -> io::Result<()> + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_BATCH_INSPECTION.with(|slot| *slot.borrow_mut() = None);
        }
    }
    BEFORE_BATCH_INSPECTION.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(Box::new(hook));
    });
    let _reset = Reset;
    run()
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn has_batch_inspection_hook() -> bool {
    #[cfg(all(test, windows))]
    {
        BEFORE_BATCH_INSPECTION.with(|slot| slot.borrow().is_some())
    }
    #[cfg(not(all(test, windows)))]
    {
        false
    }
}

/// Compute allocation evidence from the in-memory fixed-up base record when
/// `MftStream::read_record` already holds the complete unnamed `$DATA` runlist.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn in_memory_evidence<R: std::io::Read + std::io::Seek>(
    stream: &ntfs_mft::MftStream<R>,
    entry: &RawMftEntry,
    metadata: ntfs_mft::MftMetadata,
    cluster_size: u64,
    allow_sparse_compressed: bool,
) -> Option<MftEvidence> {
    if !(entry.is_sparse || entry.is_compressed) {
        return Some(MftEvidence {
            metadata: Some(metadata),
            changed_or_unreadable: false,
            physical_allocation: None,
        });
    }
    if !allow_sparse_compressed {
        return None;
    }
    if !matches!(
        metadata.unnamed_data,
        ntfs_mft::MftFieldState::Present { complete: true }
    ) {
        return None;
    }
    let record = stream.last_base_record_bytes()?;
    let physical_allocation = alloc::physical_allocation_fixed(
        record,
        entry.sequence_number,
        entry.real_size,
        cluster_size,
    )?;
    Some(MftEvidence {
        metadata: Some(metadata),
        changed_or_unreadable: false,
        physical_allocation: Some(physical_allocation),
    })
}

/// Preserve allocation evidence when a fast batched reader did not retain the
/// raw runlist. Ordinary records remain on the single-read fast path.
pub(crate) fn batched_evidence(
    mft: &RawMft<'_>,
    entry: &RawMftEntry,
    metadata: ntfs_mft::MftMetadata,
    inspector: &mut Option<MftInspector>,
) -> io::Result<MftEvidence> {
    if entry.is_sparse || entry.is_compressed {
        #[cfg(all(test, windows))]
        let mut test_entry = entry.clone();
        #[cfg(all(test, windows))]
        BEFORE_BATCH_INSPECTION.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(&mut test_entry)?;
            }
            Ok::<(), io::Error>(())
        })?;
        #[cfg(all(test, windows))]
        let entry = &test_entry;
        #[cfg(windows)]
        let evidence = {
            // A duplicate of a retained volume handle can continue to expose
            // stale filesystem metadata. Reopen the same object, never the
            // drive path, before checking sparse/compressed allocation. This
            // is still not a journal fence or an atomic live snapshot.
            let _ = inspector;
            let volume = mft.reopen_volume_object().map_err(io::Error::other)?;
            let fresh = volume.raw_mft().map_err(io::Error::other)?;
            if fresh.volume_serial() != mft.volume_serial()
                || fresh.file_record_size() != mft.file_record_size()
                || fresh.cluster_size() != mft.cluster_size()
            {
                return Err(io::Error::other("reopened NTFS volume geometry changed"));
            }
            MftInspector::new(&fresh)?.inspect(entry)
        };
        #[cfg(not(windows))]
        let evidence = {
            if inspector.is_none() {
                *inspector = Some(MftInspector::new(mft)?);
            }
            inspector.as_mut().unwrap().inspect(entry)
        };
        // Return evidence even when changed_or_unreadable is true so live
        // volumes (like C:\) mark the individual entry incomplete instead of
        // aborting the entire MFT scan and falling back to walk.
        Ok(evidence)
    } else {
        Ok(MftEvidence {
            metadata: Some(metadata),
            changed_or_unreadable: false,
            physical_allocation: None,
        })
    }
}

impl MftInspector {
    pub(crate) fn new(mft: &RawMft<'_>) -> io::Result<Self> {
        let options = ntfs_mft::MftStreamOptions::new(mft.file_record_size())
            .map_err(io::Error::other)?
            .resolve_extensions(true);
        // Scoped record lookups seek between unrelated MFT records. A large
        // sequential buffer amplifies each random read across the volume.
        const RANDOM_READ_BUFFER: std::num::NonZeroUsize =
            std::num::NonZeroUsize::new(16 * 1024).unwrap();
        let reader = bulk::BufferedSeeker::new(
            RANDOM_READ_BUFFER.get(),
            mft.byte_reader_with_buffer_size(RANDOM_READ_BUFFER)
                .map_err(io::Error::other)?,
        );
        Ok(Self {
            stream: ntfs_mft::MftStream::from_reader(reader, options).map_err(io::Error::other)?,
            cluster_size: mft.cluster_size(),
        })
    }

    #[cfg(windows)]
    pub(crate) fn for_discovery(
        mft: &RawMft<'_>,
        _volume: &ntfs_mft::Volume,
        serial: u64,
    ) -> io::Result<Self> {
        if mft.volume_serial() != serial {
            return Err(io::Error::other("NTFS discovery volume changed"));
        }
        const RANDOM_READ_BUFFER: std::num::NonZeroUsize =
            std::num::NonZeroUsize::new(16 * 1024).unwrap();
        let source = mft
            .byte_reader_with_buffer_size(RANDOM_READ_BUFFER)
            .map_err(io::Error::other)?;
        let options = ntfs_mft::MftStreamOptions::new(mft.file_record_size())
            .map_err(io::Error::other)?
            .resolve_extensions(true);
        let stream = ntfs_mft::MftStream::from_reader(
            bulk::BufferedSeeker::new(RANDOM_READ_BUFFER.get(), source),
            options,
        )
        .map_err(io::Error::other)?;
        Ok(Self {
            stream,
            cluster_size: mft.cluster_size(),
        })
    }

    /// Reuse the stream for a sequence-verified base-record read. Bitmap
    /// uncertainty or disagreement is an error, not evidence of deletion.
    pub(crate) fn read_reference(
        &mut self,
        mft: &RawMft<'_>,
        reference: u64,
    ) -> io::Result<RawMftEntry> {
        self.stream.reader_mut().invalidate_cache()?;
        let number = record_number(reference);
        if number >= mft.record_count() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "MFT reference is outside the captured record range",
            ));
        }
        match mft.bitmap_usage(number) {
            Some(true) => {}
            Some(false) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "MFT reference is unavailable",
                ));
            }
            None => return Err(io::Error::other("MFT allocation bitmap unavailable")),
        }
        let entry = self
            .stream
            .read_record(number)
            .map_err(io::Error::other)?
            .entry;
        if !entry.is_used
            || entry.base_reference().is_some()
            || entry.file_reference.get() != reference
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "MFT reference is stale or not a base record",
            ));
        }
        Ok(entry)
    }

    pub(crate) fn inspect(&mut self, entry: &RawMftEntry) -> MftEvidence {
        if self.stream.reader_mut().invalidate_cache().is_err() {
            return MftEvidence {
                metadata: None,
                changed_or_unreadable: true,
                physical_allocation: None,
            };
        }
        match self.stream.read_record(entry.record_number) {
            Ok(inspected) => {
                let current = &inspected.entry;
                let changed = !same_record(entry, current);
                let physical_allocation = if !changed
                    && (entry.is_sparse || entry.is_compressed)
                    && matches!(
                        inspected.metadata.unnamed_data,
                        ntfs_mft::MftFieldState::Present { complete: true }
                    ) {
                    self.stream.last_base_record_bytes().and_then(|record| {
                        alloc::physical_allocation_fixed(
                            record,
                            entry.sequence_number,
                            entry.real_size,
                            self.cluster_size,
                        )
                    })
                } else {
                    None
                };
                MftEvidence {
                    metadata: Some(inspected.metadata),
                    changed_or_unreadable: changed,
                    physical_allocation,
                }
            }
            Err(_) => MftEvidence {
                metadata: None,
                changed_or_unreadable: true,
                physical_allocation: None,
            },
        }
    }
}

fn same_record(entry: &RawMftEntry, current: &RawMftEntry) -> bool {
    record_difference(entry, current).is_none()
}

fn record_difference(entry: &RawMftEntry, current: &RawMftEntry) -> Option<&'static str> {
    record_difference_except_names(entry, current)
        .or_else(|| (!same_names(entry, current)).then_some("link names"))
}

fn record_difference_except_names(
    entry: &RawMftEntry,
    current: &RawMftEntry,
) -> Option<&'static str> {
    if entry.file_reference != current.file_reference || entry.is_used != current.is_used {
        Some("identity")
    } else if entry.is_directory != current.is_directory
        || entry.is_reparse_point != current.is_reparse_point
        || entry.reparse_tag != current.reparse_tag
    {
        Some("type")
    } else if entry.is_sparse != current.is_sparse
        || entry.is_compressed != current.is_compressed
        || entry.is_resident != current.is_resident
        || entry.has_unnamed_data != current.has_unnamed_data
        || entry.real_size != current.real_size
        || entry.allocated_size != current.allocated_size
    {
        Some("data")
    } else if entry.si_modified != current.si_modified
        || entry.si_created != current.si_created
        || entry.si_mft_modified != current.si_mft_modified
    {
        Some("timestamps")
    } else if entry.hard_link_count != current.hard_link_count {
        Some("link count")
    } else {
        None
    }
}

#[cfg(all(test, windows))]
type FreshEnrichmentHook = Box<dyn FnMut(&mut RawMftEntry, &mut Vec<u8>)>;
#[cfg(all(test, windows))]
thread_local! {
    static FRESH_ENRICHMENT_HOOK: std::cell::RefCell<Option<FreshEnrichmentHook>> = std::cell::RefCell::new(None);
}

#[cfg(all(test, windows))]
pub(crate) fn with_test_fresh_enrichment<T>(
    hook: impl FnMut(&mut RawMftEntry, &mut Vec<u8>) + 'static,
    run: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FRESH_ENRICHMENT_HOOK.with(|slot| *slot.borrow_mut() = None);
        }
    }
    FRESH_ENRICHMENT_HOOK.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(Box::new(hook));
    });
    let _reset = Reset;
    run()
}

/// Re-read one base record through the pinned volume's attribute-list reader.
/// Its nonresident-list enrichment can recover names that `MftStream` cannot
/// read. It does not establish completeness or live journal continuity.
#[cfg(all(windows, test))]
pub(super) fn fresh_enriched_record(
    mft: &RawMft<'_>,
    stream_entry: &RawMftEntry,
    stream_base: &[u8],
) -> io::Result<RawMftEntry> {
    #[allow(unused_mut, reason = "test hook simulates incomplete enrichment")]
    let (mut enriched, mut base) = mft
        .read_record_with_base_bytes(stream_entry.record_number)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("NTFS enriched base record is unavailable"))?;
    #[cfg(test)]
    FRESH_ENRICHMENT_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().as_mut() {
            hook(&mut enriched, &mut base);
        }
    });
    if enriched.base_reference().is_some()
        || enriched.file_reference != stream_entry.file_reference
        || base != stream_base
    {
        return Err(io::Error::other(
            "NTFS base record changed during link verification",
        ));
    }
    Ok(enriched)
}

/// Recheck an already collected bulk generation through one newly opened
/// volume object. This detects changes to returned base records; it does not
/// prove that the allocation bitmap or directory traversal missed no entries.
#[cfg(all(windows, test))]
pub(super) fn verify_fresh_bulk_records(
    mft: &RawMft<'_>,
    entries: &[RawMftEntry],
    evidence: &[MftEvidence],
    mut progress: impl FnMut() -> std::ops::ControlFlow<()>,
) -> io::Result<()> {
    if entries.len() != evidence.len() {
        return Err(io::Error::other("NTFS record evidence count changed"));
    }
    if progress().is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let volume = mft.reopen_volume_object().map_err(io::Error::other)?;
    let fresh = volume.raw_mft().map_err(io::Error::other)?;
    if fresh.volume_serial() != mft.volume_serial()
        || fresh.file_record_size() != mft.file_record_size()
        || fresh.cluster_size() != mft.cluster_size()
        || fresh.record_count() != mft.record_count()
    {
        return Err(io::Error::other("reopened NTFS volume geometry changed"));
    }
    let buffer = NonZeroUsize::new(4 * 1024 * 1024).unwrap();
    let reader = fresh
        .byte_reader_with_buffer_size(buffer)
        .map_err(io::Error::other)?;
    let options = ntfs_mft::MftStreamOptions::new(fresh.file_record_size())
        .map_err(io::Error::other)?
        .resolve_extensions(true);
    let mut stream = ntfs_mft::MftStream::from_reader(reader, options).map_err(io::Error::other)?;
    for (index, (entry, original)) in entries.iter().zip(evidence).enumerate() {
        if index.is_multiple_of(128) && progress().is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        if fresh.bitmap_usage(entry.record_number) != Some(true) {
            return Err(io::Error::other(
                "NTFS record allocation changed during verification",
            ));
        }
        if original.changed_or_unreadable {
            return Err(io::Error::other(
                "NTFS record was already incomplete before verification",
            ));
        }
        let current = stream
            .read_record(entry.record_number)
            .map_err(io::Error::other)?;
        let Some(metadata) = original.metadata else {
            return Err(io::Error::other(
                "NTFS record metadata unavailable during verification",
            ));
        };
        let difference = record_difference(entry, &current.entry).or_else(|| {
            (!metadata_preserved(metadata, current.metadata)).then_some("metadata completeness")
        });
        if let Some(difference) = difference {
            if difference == "link names" {
                if progress().is_break() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "filesystem scan cancelled",
                    ));
                }
                let stream_base = stream.last_base_record_bytes().ok_or_else(|| {
                    io::Error::other("NTFS stream did not retain the base record")
                })?;
                let enriched = fresh_enriched_record(&fresh, &current.entry, stream_base)?;
                if progress().is_break() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "filesystem scan cancelled",
                    ));
                }
                if enriched_names_consistent(entry, &current.entry, &enriched)
                    && metadata_preserved(metadata, current.metadata)
                {
                    continue;
                }
                return Err(io::Error::other(format!(
                    "NTFS record {} changed during fresh verification (link names: {} before, {} after; name evidence: {:?} before, {:?} after)",
                    entry.record_number,
                    names(entry).len(),
                    names(&current.entry).len(),
                    metadata.file_names,
                    current.metadata.file_names,
                )));
            }
            return Err(io::Error::other(format!(
                "NTFS record {} changed during fresh verification ({difference})",
                entry.record_number
            )));
        }
    }
    if progress().is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    Ok(())
}

#[cfg(all(windows, test))]
fn metadata_preserved(old: ntfs_mft::MftMetadata, new: ntfs_mft::MftMetadata) -> bool {
    use ntfs_mft::MftFieldState;
    fn preserves(old: MftFieldState, new: MftFieldState) -> bool {
        match old {
            MftFieldState::Present { complete: true } | MftFieldState::Absent => old == new,
            _ => true,
        }
    }
    preserves(old.standard_information, new.standard_information)
        && preserves(old.file_names, new.file_names)
        && preserves(old.unnamed_data, new.unnamed_data)
        && preserves(old.alternate_data_streams, new.alternate_data_streams)
        && preserves(old.reparse_point, new.reparse_point)
}

fn names(entry: &RawMftEntry) -> HashSet<(u64, &ntfs_mft::NtfsName)> {
    let mut names: HashSet<_> = entry
        .links
        .iter()
        .filter(|link| link.namespace != ntfs_mft::FileNameNamespace::Dos)
        .map(|link| (link.parent_reference.get(), &link.file_name))
        .collect();
    if entry.namespace != ntfs_mft::FileNameNamespace::Dos && !entry.file_name.is_empty() {
        names.insert((entry.parent_reference.get(), &entry.file_name));
    }
    names
}

fn same_names(first: &RawMftEntry, second: &RawMftEntry) -> bool {
    // The common case is a stable record in the same on-disk order. Keep the
    // set comparison for reordered links and DOS aliases so the result is
    // identical to the existing order-independent comparison.
    (first.parent_reference == second.parent_reference
        && first.namespace == second.namespace
        && first.file_name == second.file_name
        && first.links == second.links)
        || names(first) == names(second)
}

#[cfg(test)]
fn enriched_names_consistent(
    expected: &RawMftEntry,
    stream: &RawMftEntry,
    enriched: &RawMftEntry,
) -> bool {
    let enriched = names(enriched);
    enriched_sets_match(names(expected) == enriched, names(stream), |name| {
        enriched.contains(&name)
    })
}

/// Check an exact prior/enriched set and ensure the fresh stream contributes no
/// conflicting name. Callers use their existing set or sorted-array storage.
#[cfg(test)]
pub(super) fn enriched_sets_match<T>(
    equal: bool,
    stream: impl IntoIterator<Item = T>,
    mut contains: impl FnMut(T) -> bool,
) -> bool {
    equal && stream.into_iter().all(&mut contains)
}

/// One path reconstructed from an MFT record and its parent link.
#[derive(Debug)]
pub struct MftPath {
    pub path: PathBuf,
    pub record_index: usize,
    /// Index into the returned path list, not into the record list.
    pub parent: Option<usize>,
}

/// Reconstruct the paths under a directory record, preserving hard-link names.
///
/// Parent references include the NTFS sequence number, preventing a reused
/// record slot from being attached to a directory from an older generation.
/// Reparse-point directories are leaves, matching the native scanner.
pub fn paths_under(
    entries: &[RawMftEntry],
    root_record: u64,
    root_path: &Path,
) -> io::Result<Vec<MftPath>> {
    let root = entries
        .iter()
        .position(|entry| entry.record_number == root_record && entry.is_used && entry.is_directory)
        .ok_or_else(|| io::Error::other("scan root is missing from the NTFS MFT"))?;
    let mut children: HashMap<u64, Vec<(usize, &ntfs_mft::NtfsName)>> = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if !entry.is_used
            || entry.base_reference().is_some()
            || (entry.record_number < 24 && index != root)
        {
            continue;
        }
        for link in &entry.links {
            if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                children
                    .entry(link.parent_reference.get())
                    .or_default()
                    .push((index, &link.file_name));
            }
        }
        if !entry.file_name.is_empty()
            && entry.namespace != ntfs_mft::FileNameNamespace::Dos
            && !entry.links.iter().any(|link| {
                link.parent_reference == entry.parent_reference && link.file_name == entry.file_name
            })
        {
            children
                .entry(entry.parent_reference.get())
                .or_default()
                .push((index, &entry.file_name));
        }
    }
    let mut paths = vec![MftPath {
        path: root_path.to_owned(),
        record_index: root,
        parent: None,
    }];
    let mut directories = VecDeque::from([0]);
    let mut visited_directories = HashSet::from([entries[root].file_reference.get()]);
    let mut seen_paths = HashSet::from([root_path.to_owned()]);
    while let Some(parent) = directories.pop_front() {
        let parent_entry = &entries[paths[parent].record_index];
        if let Some(links) = children.get(&parent_entry.file_reference.get()) {
            for &(index, name) in links {
                if index == root {
                    continue;
                }
                // Unix paths cannot losslessly represent an unpaired UTF-16 surrogate.
                #[cfg(unix)]
                if name.try_to_string().is_err() {
                    return Err(io::Error::other(
                        "NTFS name cannot be represented on this host",
                    ));
                }
                let name = name.to_os_string();
                let mut components = Path::new(&name).components();
                if !matches!(components.next(), Some(Component::Normal(_)))
                    || components.next().is_some()
                {
                    return Err(io::Error::other("invalid NTFS path component"));
                }
                let path = paths[parent].path.join(name);
                seen_paths.try_reserve(1).map_err(io::Error::other)?;
                if !seen_paths.insert(path.clone()) {
                    return Err(io::Error::other("duplicate NTFS path"));
                }
                let entry = &entries[index];
                let child = paths.len();
                paths.try_reserve(1).map_err(io::Error::other)?;
                paths.push(MftPath {
                    path,
                    record_index: index,
                    parent: Some(parent),
                });
                if entry.is_directory && !entry.is_reparse_point {
                    if !visited_directories.insert(entry.file_reference.get()) {
                        return Err(io::Error::other("NTFS directory cycle or alias"));
                    }
                    directories.try_reserve(1).map_err(io::Error::other)?;
                    directories.push_back(child);
                }
            }
        }
    }
    Ok(paths)
}

/// Collect only records reachable from one directory index. Names and full
/// sequence-bearing references must agree in both directions with the MFT;
/// callers still need a journal fence to treat the result as an atomic view.
pub fn read_scoped_records<R: io::Read + io::Seek>(
    index: &mut index::DirectoryIndex<R>,
    mft: &RawMft<'_>,
    root: u64,
    mut progress: impl FnMut(u64, bool) -> std::ops::ControlFlow<()>,
) -> io::Result<MftRecords> {
    use index::Namespace;
    let mut record_reader = MftInspector::new(mft)?;
    let root_entry = record_reader.read_reference(mft, root)?;
    if !root_entry.is_directory || root_entry.is_reparse_point {
        return Err(io::Error::other(
            "NTFS scoped root is not a normal directory",
        ));
    }
    let mut entries = vec![root_entry];
    let mut seen_records = HashSet::from([root]);
    let mut directories = HashSet::from([root]);
    let mut discovered = HashSet::new();
    let mut count = 0u64;
    index.walk_for_mft_verification(
        root,
        root,
        usize::MAX,
        || false,
        |parent, child| {
            count = count.saturating_add(1);
            if progress(count, false).is_break() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scoped scan cancelled",
                ));
            }
            if child.namespace == Namespace::Dos
                || record_number(child.reference) < FIRST_USER_RECORD
            {
                return Ok(None);
            }
            let reference = child.reference;
            let key = (*parent, reference, child.name);
            if !discovered.insert(key.clone()) {
                return Ok(None);
            }
            let entry = record_reader.read_reference(mft, reference)?;
            let matched = entry.links.iter().any(|link| {
                link.namespace != ntfs_mft::FileNameNamespace::Dos
                    && link.parent_reference.get() == *parent
                    && link.file_name.as_utf16() == key.2
            }) || (entry.namespace != ntfs_mft::FileNameNamespace::Dos
                && entry.parent_reference.get() == *parent
                && entry.file_name.as_utf16() == key.2);
            if !matched || child.directory != entry.is_directory {
                return Err(io::Error::other(
                    "NTFS index and MFT names changed or disagree",
                ));
            }
            let is_file = !entry.is_directory
                && !(entry.is_reparse_point && entry.reparse_tag == Some(0xA000_000C));
            if is_file && progress(count, true).is_break() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scoped scan cancelled",
                ));
            }
            let descend = entry.is_directory && !entry.is_reparse_point;
            if descend && !directories.insert(reference) {
                return Err(io::Error::other("NTFS directory cycle or alias"));
            }
            if seen_records.insert(reference) {
                reserve_record_batch(&mut entries, 1)?;
                entries.push(entry);
            }
            Ok(descend.then_some(reference))
        },
    )?;
    // An MFT-only name under an enumerated parent indicates an incomplete or
    // concurrently changing index. Never invent that path in the output.
    for entry in entries.iter().skip(1) {
        let mut links: Vec<_> = entry
            .links
            .iter()
            .filter(|link| link.namespace != ntfs_mft::FileNameNamespace::Dos)
            .map(|link| (link.parent_reference.get(), link.file_name.as_utf16()))
            .collect();
        if entry.namespace != ntfs_mft::FileNameNamespace::Dos && !entry.file_name.is_empty() {
            links.push((entry.parent_reference.get(), entry.file_name.as_utf16()));
        }
        for (parent, name) in links {
            if directories.contains(&parent)
                && !discovered.contains(&(parent, entry.file_reference.get(), name.to_vec()))
            {
                return Err(io::Error::other("NTFS index is missing an MFT name"));
            }
        }
    }
    Ok(MftRecords {
        entries,
        unaccounted_slots: Vec::new(),
        unaccounted_count: 0,
        unknown_bitmap_slots: 0,
    })
}

/// Collect rich MFT records in parallel and identify skipped allocated slots.
///
/// The crate's parallel iterator skips malformed and extension records. Check
/// the allocation bitmap and inspect omissions so they do not silently become
/// deletions in an index. `progress` counts record slots, not files.
pub fn read_records(
    mft: &RawMft<'_>,
    workers: NonZeroUsize,
    mut progress: impl FnMut(u64, u64),
) -> ntfs_mft::MftResult<MftRecords> {
    read_records_cancellable(mft, workers, |done, total| {
        progress(done, total);
        std::ops::ControlFlow::Continue(())
    })
    .map_err(ntfs_mft::MftError::Io)
}

/// Visit bounded windows of rich records without retaining a whole volume.
pub(crate) fn visit_record_batches(
    mft: &RawMft<'_>,
    workers: NonZeroUsize,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
    mut visit: impl FnMut(Vec<RawMftEntry>) -> io::Result<()>,
) -> io::Result<()> {
    let total = mft.record_count();
    // Limit the ordered parallel executor's pending results to one window.
    const WINDOW_RECORDS: u64 = 16 * 1024;
    let mut start = 0;
    while start < total {
        let end = start.saturating_add(WINDOW_RECORDS).min(total);
        let options = RawMftScanOptions::builder()
            .range(start..end)
            .collect_dos_file_name_links(false)
            .build();
        mft.parallel()
            .rich()
            .workers(workers)
            .chunk_plan(
                ntfs_mft::RawMftChunkPlanOptions::builder()
                    .max_records_per_chunk(NonZeroU64::new(2048).unwrap())
                    .build(),
            )
            .scan_options(options)
            .try_for_each_batch(|batch| {
                if progress(batch.chunk.end_record.min(total), total).is_break() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "NTFS scan cancelled",
                    ));
                }
                visit(batch.entries)
            })
            .map_err(|error| match error {
                ntfs_mft::ScanError::Scanner(error) => io::Error::other(error),
                ntfs_mft::ScanError::Consumer(error) => error,
            })?;
        start = end;
    }
    Ok(())
}

/// Like [`read_records`], while reporting progress and allowing cancellation.
pub fn read_records_cancellable(
    mft: &RawMft<'_>,
    workers: NonZeroUsize,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
) -> io::Result<MftRecords> {
    let total = mft.record_count();
    let mut entries = Vec::new();
    visit_record_batches(mft, workers, &mut progress, |batch| {
        reserve_record_batch(&mut entries, batch.len())?;
        entries.extend(batch);
        Ok(())
    })?;

    let bitmap_bytes = usize::try_from(total.div_ceil(8))
        .map_err(|_| io::Error::other("NTFS record bitmap is too large"))?;
    let mut returned = Vec::new();
    returned
        .try_reserve_exact(bitmap_bytes)
        .map_err(io::Error::other)?;
    returned.resize(bitmap_bytes, 0u8);
    for entry in &entries {
        if entry.record_number >= total {
            return Err(io::Error::other(
                "NTFS reader returned an out-of-range record",
            ));
        }
        let number = usize::try_from(entry.record_number).map_err(io::Error::other)?;
        returned[number / 8] |= 1 << (number % 8);
    }
    let mut unaccounted_slots = Vec::new();
    let mut unaccounted_count = 0u64;
    let mut unknown_bitmap_slots = 0;
    for number in 0..total {
        if number.is_multiple_of(8192) && progress(total, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        match mft.bitmap_usage(number) {
            Some(true) if returned[(number / 8) as usize] & (1 << (number % 8)) == 0 => {
                match mft.read_record(number) {
                    Ok(Some(entry)) if entry.is_used && entry.base_reference().is_some() => {}
                    _ => {
                        unaccounted_count += 1;
                        if unaccounted_slots.len() < 4096 {
                            unaccounted_slots.push(number);
                        }
                    }
                }
            }
            None => unknown_bitmap_slots += 1,
            _ => {}
        }
    }
    Ok(MftRecords {
        entries,
        unaccounted_slots,
        unaccounted_count,
        unknown_bitmap_slots,
    })
}

// Vec's default doubling can reserve nearly as much unused space as the
// records themselves. Grow more gradually and report allocation failure so
// the caller can safely fall back before publishing observations. This does
// not bound the memory used by path reconstruction or snapshot accounting.
pub(super) fn reserve_record_batch(
    entries: &mut Vec<RawMftEntry>,
    additional: usize,
) -> io::Result<()> {
    let needed = entries
        .len()
        .checked_add(additional)
        .ok_or_else(|| io::Error::other("NTFS record capacity overflow"))?;
    if needed > entries.capacity() {
        let grown = entries
            .capacity()
            .saturating_add(entries.capacity() / 4)
            .max(needed);
        entries
            .try_reserve_exact(grown - entries.len())
            .map_err(io::Error::other)?;
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod scoped_record_tests {
    use super::*;

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with a valid NTFS filesystem"]
    fn record_difference_identifies_changed_evidence() {
        let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
        let volume = ntfs_mft::Volume::from_device_path(image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let original = mft.read_record(5).unwrap().unwrap();
        let mut stream = ntfs_mft::MftStream::from_reader(
            mft.byte_reader().unwrap(),
            ntfs_mft::MftStreamOptions::new(mft.file_record_size()).unwrap(),
        )
        .unwrap();
        stream.read_record(5).unwrap();
        let (_, captured_base) = mft.read_record_with_base_bytes(5).unwrap().unwrap();
        assert_eq!(
            stream.last_base_record_bytes(),
            Some(captured_base.as_slice())
        );
        assert_eq!(record_difference(&original, &original), None);
        let mut changed = original.clone();
        changed.real_size ^= 1;
        assert_eq!(record_difference(&original, &changed), Some("data"));
        let mut changed = original.clone();
        changed.hard_link_count ^= 1;
        assert_eq!(record_difference(&original, &changed), Some("link count"));
        let mut changed = original.clone();
        changed.file_name = ntfs_mft::NtfsName::from("changed-name");
        assert_eq!(record_difference(&original, &changed), Some("link names"));
        assert!(!enriched_names_consistent(&original, &changed, &original));
        assert!(enriched_names_consistent(&original, &original, &original));
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn name_comparison_handles_reordered_and_changed_links() {
        use std::os::unix::fs::MetadataExt;
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let path = root.path().join("first");
        std::fs::write(&path, b"data").unwrap();
        std::fs::hard_link(&path, root.path().join("second")).unwrap();
        let volume = ntfs_mft::Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let entry = mft
            .read_record(std::fs::metadata(&path).unwrap().ino())
            .unwrap()
            .unwrap();
        let mut reordered = entry.clone();
        reordered.links.reverse();
        assert_eq!(
            same_names(&entry, &reordered),
            names(&entry) == names(&reordered)
        );
        let mut changed = entry.clone();
        changed.file_name = ntfs_mft::NtfsName::from("changed");
        assert!(!same_names(&entry, &changed));
        let mut dos_only = entry.clone();
        dos_only.namespace = ntfs_mft::FileNameNamespace::Dos;
        for link in dos_only.links.iter_mut() {
            link.namespace = ntfs_mft::FileNameNamespace::Dos;
        }
        assert!(!same_names(&entry, &dos_only));
        assert!(same_names(&entry, &entry));
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with a valid NTFS filesystem"]
    fn buffered_reference_reader_rejects_stale_sequences() {
        let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
        let volume = ntfs_mft::Volume::from_device_path(image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root = mft.read_record(5).unwrap().unwrap().file_reference.get();
        let mut reader = MftInspector::new(&mft).unwrap();
        assert_eq!(
            reader
                .read_reference(&mft, root)
                .unwrap()
                .file_reference
                .get(),
            root
        );
        assert_eq!(
            reader
                .read_reference(&mft, root ^ (1 << 48))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}

#[cfg(test)]
mod enriched_name_tests {
    use super::enriched_sets_match;

    #[test]
    fn rejects_conflicting_fresh_names_and_unequal_enrichment() {
        let enriched = [(1u64, "old"), (2, "alias")];
        assert!(enriched_sets_match(true, [(1, "old")], |name| enriched.contains(&name)));
        assert!(!enriched_sets_match(true, [(1, "new")], |name| enriched.contains(&name)));
        assert!(!enriched_sets_match(false, [(1, "old")], |name| enriched.contains(&name)));
        assert!(!enriched_sets_match(true, [(3, "old")], |name| enriched.contains(&name)));
    }
}

#[cfg(test)]
mod ntfs_detection_tests {
    use super::*;

    #[test]
    fn is_ntfs_path_returns_false_for_missing_path() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_ntfs_path(&temp.path().join("does-not-exist")));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn is_ntfs_path_returns_false_for_non_ntfs_temp_dir() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!is_ntfs_path(temp.path()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_mountinfo_matches_longest_prefix_and_unescapes() {
        let mountinfo = concat!(
            "25 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n",
            "88 25 259:3 / /mnt/win rw,relatime shared:40 - ext4 /dev/nvme0n1p3 rw\n",
            "89 25 259:3 / /mnt/windows\\040drive rw,relatime shared:41 - fuseblk /dev/nvme0n1p3 rw\n",
            "90 25 259:4 / /mnt/ntfs3 rw,relatime shared:42 - ntfs3 /dev/nvme0n1p4 rw\n",
        )
        .as_bytes();

        let fuse_match = find_linux_mount(
            mountinfo,
            Path::new("/mnt/windows drive/Users/alice"),
            (259, 3),
        )
        .unwrap();
        assert_eq!(fuse_match.mount_point, Path::new("/mnt/windows drive"));
        assert_eq!(fuse_match.fstype, b"fuseblk");
        assert_eq!((fuse_match.major, fuse_match.minor), (259, 3));

        // Component boundary check: /mnt/win must not match /mnt/windows.
        assert_eq!(
            find_linux_mount(mountinfo, Path::new("/mnt/windows/file"), (259, 3)),
            None
        );

        let ntfs3_match =
            find_linux_mount(mountinfo, Path::new("/mnt/ntfs3/sub"), (259, 4)).unwrap();
        assert_eq!(ntfs3_match.mount_point, Path::new("/mnt/ntfs3"));
        assert_eq!(ntfs3_match.fstype, b"ntfs3");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_udev_data_parses_id_fs_type() {
        assert_eq!(
            udev_data_is_ntfs(
                b"S:disk/by-label/Windows\nE:ID_FS_TYPE=ntfs\nE:ID_FS_USAGE=filesystem\n"
            ),
            Some(true)
        );
        assert_eq!(udev_data_is_ntfs(b"E:ID_FS_TYPE=ntfs3\r\n"), Some(true));
        assert_eq!(udev_data_is_ntfs(b"E:ID_FS_TYPE=exfat\n"), Some(false));
        assert_eq!(
            udev_data_is_ntfs(b"S:disk/by-path/pci-0\nE:DEVTYPE=partition\n"),
            None
        );
    }
}
