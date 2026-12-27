//! Volume binding, root identity verification, and pinned NTFS index handles.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use std::num::NonZeroUsize;
use std::{io, ops::ControlFlow, path::Path};

use ntfs_mft::{MftError, Volume};

use super::super::{self as ntfs, RootVerificationFlow};
use crate::scan::*;

#[cfg(windows)]
pub(super) fn windows_device_path(file: &std::fs::File) -> io::Result<Vec<u16>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_NT,
    };
    let mut path = vec![0u16; 512];
    loop {
        // SAFETY: file owns a live handle and path is writable for its length.
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                FILE_NAME_NORMALIZED | VOLUME_NAME_NT,
            )
        } as usize;
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        if length < path.len() {
            path.truncate(length);
            if !path.starts_with(&"\\Device\\".encode_utf16().collect::<Vec<_>>()) {
                return Err(io::Error::other("NTFS root device path is ambiguous"));
            }
            return Ok(path);
        }
        if length > 32768 {
            return Err(io::Error::other("NTFS root device path is too long"));
        }
        path.resize(length + 1, 0);
    }
}

#[cfg(windows)]
pub(super) fn verify_windows_root_volume(
    volume: &impl std::os::windows::io::AsHandle,
    root: &std::fs::File,
    expected: ObjectId,
) -> io::Result<()> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_DESCRIPTOR,
            FILE_ID_DESCRIPTOR_0, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdType,
            OpenFileById,
        },
    };
    let id = u64::try_from(expected.file).map_err(io::Error::other)?;
    let descriptor = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: FileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 { FileId: id as i64 },
    };
    let hint = volume.as_handle();
    // SAFETY: hint and descriptor remain live for the call; a successful
    // handle is transferred exactly once into File below.
    let raw = unsafe {
        OpenFileById(
            hint.as_raw_handle(),
            &descriptor,
            0x80,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenFileById returned a uniquely owned, valid handle.
    let opened = unsafe { std::fs::File::from_raw_handle(raw) };
    if native::file_identity(root)? != Some(expected)
        || native::file_identity(&opened)? != Some(expected)
        || !opened.metadata()?.is_dir()
        || windows_device_path(root)? != windows_device_path(&opened)?
    {
        return Err(io::Error::other("NTFS root and volume identities disagree"));
    }
    Ok(())
}

/// Exercise the production root/volume binding proof on explicitly supplied
/// disposable volumes. Available only for the opt-in integration fixture.
#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
#[doc(hidden)]
pub fn probe_windows_root_volume_binding(root: &Path, volume_root: &Path) -> io::Result<ObjectId> {
    let retained_root = native::open_mft_root(root)?;
    let (observation, issues) = native::observe_mft_root(root, &retained_root)?;
    if !issues.is_empty() || observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS root observation is incomplete"));
    }
    let object = observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let volume = volume_for(volume_root).map_err(io::Error::other)?;
    let pinned = volume
        .pinned_source()
        .and_then(|source| source.open())
        .map_err(io::Error::other)?;
    verify_windows_root_volume(&pinned, &retained_root, object)?;
    Ok(object)
}

#[cfg(windows)]
pub(super) fn verify_windows_root_path(
    root: &std::fs::File,
    path: &Path,
    expected: ObjectId,
) -> io::Result<()> {
    let current = native::open_mft_root(path)?;
    let (observation, _) = native::observe_mft_root(path, &current)?;
    if observation.object != Some(expected)
        || windows_device_path(root)? != windows_device_path(&current)?
    {
        return Err(io::Error::other("NTFS scan root changed"));
    }
    Ok(())
}

/// Exercise the production retained-root path check across a test-controlled
/// change. The callback must only manipulate a disposable fixture.
#[cfg(all(windows, feature = "ntfs-root-proof-tests"))]
#[doc(hidden)]
pub fn probe_windows_retained_root_path(
    root: &Path,
    change: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    let retained = native::open_mft_root(root)?;
    let (observation, issues) = native::observe_mft_root(root, &retained)?;
    if !issues.is_empty() || observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS root observation is incomplete"));
    }
    let object = observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    change()?;
    verify_windows_root_path(&retained, root, object)
}

#[cfg(windows)]
pub(super) fn volume_for(root: &Path) -> Result<Volume, MftError> {
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
        path::{Component, Prefix},
    };
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    let input: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
    let mut buffer = vec![0u16; 32768];
    // SAFETY: input is NUL terminated and the output buffer is writable.
    if unsafe { GetVolumePathNameW(input.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) } == 0
    {
        return Err(MftError::Io(io::Error::last_os_error()));
    }
    let end = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    let mount: PathBuf = PathBuf::from(OsString::from_wide(&buffer[..end]))
        .components()
        .collect();
    if mount.parent().is_none()
        && let Some(Component::Prefix(prefix)) = mount.components().next()
    {
        match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                return Volume::from_drive_letter(char::from(letter));
            }
            _ => {}
        }
    }
    // The crate reports errors for mount points it cannot represent. Do not
    // fall through to an ancestor volume: matching record numbers are not
    // proof that two distinct volumes contain the same filesystem object.
    Volume::from_mount_point(mount)
}

/// Cheap capacity estimate for a drive-root walk. MFT slots include unused and
/// extension records, so this is a pacing heuristic, not a file count.
#[cfg(windows)]
pub(crate) fn full_volume_record_capacity(root: &Path) -> io::Result<u64> {
    if root.parent().is_some() {
        return Err(io::Error::other("root is not a drive root"));
    }
    let (observation, issues) = native::observe(root)?;
    let object = observation
        .object
        .filter(|_| issues.is_empty())
        .ok_or_else(|| io::Error::other("root identity is unavailable"))?;
    let volume = volume_for(root).map_err(io::Error::other)?;
    let raw = volume.raw_mft().map_err(io::Error::other)?;
    if raw.volume_serial() != object.volume || native::observe(root)?.0.object != Some(object) {
        return Err(io::Error::other("root volume changed while estimating"));
    }
    let slots = raw.record_count();
    if slots == 0 {
        return Err(io::Error::other("MFT record capacity is unavailable"));
    }
    Ok(slots)
}

#[cfg(not(windows))]
pub(super) fn volume_for(root: &Path) -> Result<Volume, MftError> {
    use std::os::unix::fs::MetadataExt;
    let root_device = std::fs::metadata(root)?.dev();
    for candidate in root.ancestors() {
        if std::fs::metadata(candidate)?.dev() != root_device {
            return Err(MftError::InvalidMountPoint(
                "could not open the scan root's own filesystem".into(),
            ));
        }
        match Volume::from_mount_point(candidate) {
            Ok(volume) => return Ok(volume),
            Err(MftError::InvalidMountPoint(_)) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(MftError::InvalidMountPoint(
        "no NTFS mount for scan root".into(),
    ))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn verify_scoped_root<R: io::Read + io::Seek>(
    index: &mut ntfs::index::DirectoryIndex<R>,
    root: &Path,
    mount: &Path,
    expected: u64,
    root_object: ObjectId,
    progress: impl FnMut() -> ControlFlow<()>,
) -> io::Result<()> {
    struct ScanFlow<F>(std::cell::RefCell<F>);
    impl<F: FnMut() -> ControlFlow<()>> RootVerificationFlow for ScanFlow<F> {
        fn cancelled(&self) -> bool {
            false
        }
        fn credit(&self) -> io::Result<()> {
            Ok(())
        }
        fn inspected(&self, child: bool) -> io::Result<()> {
            if child && (self.0.borrow_mut())().is_break() {
                Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS root verification cancelled",
                ))
            } else {
                Ok(())
            }
        }
    }
    verify_scoped_root_with_flow(
        index,
        root,
        mount,
        expected,
        root_object,
        &ScanFlow(std::cell::RefCell::new(progress)),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn verify_scoped_root_with_flow<R: io::Read + io::Seek>(
    index: &mut ntfs::index::DirectoryIndex<R>,
    root: &Path,
    mount: &Path,
    expected: u64,
    root_object: ObjectId,
    flow: &impl RootVerificationFlow,
) -> io::Result<()> {
    use ntfs::index::{Namespace, Visit};
    use std::{os::unix::fs::MetadataExt, path::Component};
    if flow.cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    let canonical_root = std::fs::canonicalize(root)?;
    let mount = std::fs::canonicalize(mount)?;
    let metadata = std::fs::metadata(&mount)?;
    if metadata.dev() != root_object.volume {
        return Err(io::Error::other("scan root and NTFS mount differ"));
    }
    let relative = canonical_root
        .strip_prefix(&mount)
        .map_err(|_| io::Error::other("scan root is outside its NTFS mount"))?;
    let mut reference = index.root_reference()?;
    if metadata.ino() != (reference & 0x0000_ffff_ffff_ffff) {
        return Err(io::Error::other(
            "native mount identity does not match NTFS root",
        ));
    }
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::other("invalid scoped root component"));
        };
        let name: Vec<u16> = name
            .to_str()
            .ok_or_else(|| {
                io::Error::other("scoped root name is not representable as NTFS UTF-16")
            })?
            .encode_utf16()
            .collect();
        let mut matched = None;
        let mut ambiguous = false;
        let mut report_error = None;
        let status = index.visit_children_with_credits(
            reference,
            || flow.cancelled(),
            || flow.credit(),
            || flow.inspected(false),
            || flow.inspected(false),
            |child| {
                if let Err(error) = flow.inspected(true) {
                    report_error = Some(error);
                    return ControlFlow::Break(());
                }
                if child.namespace != Namespace::Dos && child.directory && child.name == name {
                    if matched.is_some_and(|previous| previous != child.reference) {
                        ambiguous = true;
                    }
                    matched = Some(child.reference);
                }
                ControlFlow::Continue(())
            },
        )?;
        if let Some(error) = report_error {
            return Err(error);
        }
        if status != Visit::Complete || ambiguous {
            return Err(io::Error::other("ambiguous NTFS scoped root"));
        }
        reference = matched
            .ok_or_else(|| io::Error::other("native scoped root is missing from NTFS index"))?;
    }
    if reference != expected || (reference & 0x0000_ffff_ffff_ffff) != root_object.file as u64 {
        return Err(io::Error::other(
            "native scoped root does not match its NTFS reference",
        ));
    }
    Ok(())
}

/// Pinned directory-index source for the direct service. The caller still
/// needs a continuity fence before describing its results as a live snapshot.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(crate) struct PinnedScopedIndex {
    pub(super) root: PathBuf,
    mount: PathBuf,
    pub(super) object: ObjectId,
    pub(super) reference: u64,
    reader: ntfs::volume::AlignedReader<std::fs::File>,
    pub(super) pinned: ntfs_mft::volume::PinnedVolumeSource,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
impl PinnedScopedIndex {
    #[cfg(test)]
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        Self::open_with_flow(root, &())
    }

    /// Open and verify a scoped source under the caller's startup work flow.
    pub(crate) fn open_with_flow(
        root: &Path,
        flow: &impl RootVerificationFlow,
    ) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let root = std::fs::canonicalize(root)?;
        let (observation, _) = native::observe(&root)?;
        if observation.kind != EntryKind::Directory {
            return Err(io::Error::other("NTFS scan root is not a directory"));
        }
        let object = observation
            .object
            .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
        let volume = volume_for(&root).map_err(io::Error::other)?;
        let mount = volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS mount root"))?
            .to_owned();
        let reader = ntfs::volume::open(&volume)?;
        let anchor = reader.pin_device()?;
        let prefix = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        let pinned = Volume::from_device_path(format!("{prefix}/{}", anchor.as_raw_fd()))
            .map_err(io::Error::other)?;
        let pinned_source = pinned.pinned_source().map_err(io::Error::other)?;
        let raw = pinned.raw_mft().map_err(io::Error::other)?;
        let record = (object.file as u64) & 0x0000_ffff_ffff_ffff;
        let reference = raw
            .read_record(record)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS root is unavailable"))?
            .file_reference
            .get();
        let source = Self {
            root,
            mount,
            object,
            reference,
            reader,
            pinned: pinned_source,
        };
        source.open_index_with_flow(flow)?;
        Ok(source)
    }

    pub(crate) fn root_reference(&self) -> u64 {
        self.reference
    }

    pub(crate) fn root_path(&self) -> &Path {
        &self.root
    }

    pub(crate) fn native_volume(&self) -> u64 {
        self.object.volume
    }

    /// Duplicate the retained device and check the full
    /// root reference against the native root before returning the MFT source.
    /// This does not establish a consistent point-in-time view of a live MFT.
    pub(crate) fn open_verified_volume(&self) -> io::Result<Volume> {
        let volume = self.pinned.open().map_err(io::Error::other)?;
        let raw = volume.raw_mft().map_err(io::Error::other)?;
        self.verify_pinned_root(&raw)?;
        drop(raw);
        Ok(volume)
    }

    /// `raw` must come from this source's `open_verified_volume`; it remains
    /// tied to that retained descriptor for its entire lifetime.
    pub(crate) fn verify_pinned_root(&self, raw: &ntfs_mft::RawMft<'_>) -> io::Result<()> {
        let entry = raw
            .read_record((self.object.file as u64) & 0x0000_ffff_ffff_ffff)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS worker root is unavailable"))?;
        if entry.file_reference.get() != self.reference
            || native::observe(&self.root)?.0.object != Some(self.object)
        {
            return Err(io::Error::other("NTFS worker root changed"));
        }
        Ok(())
    }

    /// Open an index without a work budget for fixture tests.
    #[cfg(test)]
    pub(crate) fn open_index(
        &self,
    ) -> io::Result<
        ntfs::index::DirectoryIndex<ntfs::volume::AlignedReader<ntfs::volume::PinnedReader>>,
    > {
        self.open_index_with_flow(&())
    }

    /// Revalidate the root for this worker, charging every ancestor-index
    /// entry and end marker to the caller's cancellable work flow.
    pub(crate) fn open_index_with_flow(
        &self,
        flow: &impl RootVerificationFlow,
    ) -> io::Result<
        ntfs::index::DirectoryIndex<ntfs::volume::AlignedReader<ntfs::volume::PinnedReader>>,
    > {
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        self.open_verified_volume()?;
        let mut index = ntfs::index::DirectoryIndex::new(self.reader.pinned_reader()?)?;
        verify_scoped_root_with_flow(
            &mut index,
            &self.root,
            &self.mount,
            self.reference,
            self.object,
            flow,
        )?;
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        if native::observe(&self.root)?.0.object != Some(self.object) {
            return Err(io::Error::other(
                "NTFS worker root changed during verification",
            ));
        }
        Ok(index)
    }
}

/// Decide whether a scoped subdirectory should use the parallel whole-MFT path
/// instead of walking only the subdirectory's `$I30` index.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn should_use_bulk_for_scoped(
    mft: &ntfs_mft::RawMft<'_>,
    root_reference: u64,
    volume_serial: u64,
) -> bool {
    const SMALL_VOLUME_RECORDS: u64 = 16_384;
    const SMALL_LEAF_CHILDREN_LIMIT: usize = 64;

    if mft.record_count() <= SMALL_VOLUME_RECORDS {
        return true;
    }
    let Ok(reader) = mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap()) else {
        return true;
    };
    let Ok(mut index) = ntfs::index::DirectoryIndex::new(reader) else {
        return true;
    };
    if index.volume_serial() != volume_serial {
        return true;
    }
    let mut children = 0usize;
    let mut exceeded = false;
    let result = index.visit_children(
        root_reference,
        || false,
        |child| {
            children += 1;
            if child.directory || children > SMALL_LEAF_CHILDREN_LIMIT {
                exceeded = true;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        },
    );
    result.is_err() || exceeded
}

#[cfg(windows)]
#[allow(dead_code)]
pub(crate) struct PinnedScopedIndex {
    root: PathBuf,
    requested_root: PathBuf,
    retained_root: std::fs::File,
    selection: Option<std::sync::Arc<DirectRootSelection>>,
    pub(super) object: ObjectId,
    pub(super) reference: u64,
    record_capacity: u64,
    pub(super) pinned: ntfs_mft::volume::PinnedVolumeSource,
}

#[cfg(windows)]
pub(crate) struct DirectRootSelection {
    requested: PathBuf,
    pub(super) root: PathBuf,
    retained: std::fs::File,
    pub(super) object: ObjectId,
}

#[cfg(windows)]
impl DirectRootSelection {
    pub(crate) fn capture(path: &Path) -> io::Result<Self> {
        let requested = std::path::absolute(path)?;
        let root = dunce::canonicalize(&requested)?;
        let retained = native::open_mft_root(&root)?;
        let (observation, _) = native::observe_mft_root(&root, &retained)?;
        let object = observation
            .object
            .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
        let current = dunce::canonicalize(&requested)?;
        verify_windows_root_path(&retained, &current, object)?;
        Ok(Self {
            requested,
            root,
            retained,
            object,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn requested(&self) -> &Path {
        &self.requested
    }

    pub(super) fn verify_current(&self) -> io::Result<()> {
        let current = dunce::canonicalize(&self.requested)?;
        verify_windows_root_path(&self.retained, &current, self.object)?;
        verify_windows_root_path(&self.retained, &self.root, self.object)
    }

    pub(super) fn verify_open_root(&self, root: &std::fs::File) -> io::Result<()> {
        self.verify_current()?;
        if native::file_identity(root)? != Some(self.object)
            || windows_device_path(root)? != windows_device_path(&self.retained)?
        {
            return Err(io::Error::other("NTFS scan root changed"));
        }
        Ok(())
    }

    pub(crate) fn verify_scope(&self, source: &PinnedScopedIndex) -> io::Result<()> {
        let current = dunce::canonicalize(&self.requested)?;
        verify_windows_root_path(&self.retained, &current, self.object)?;
        verify_windows_root_path(&self.retained, &source.root, self.object)?;
        verify_windows_root_path(&source.retained_root, &self.root, self.object)
    }
}

#[cfg(windows)]
pub(super) fn verify_windows_root_identity(
    expected: ObjectId,
    expected_reference: u64,
    observed_reference: u64,
    volume_serial: u64,
    native_object: Option<ObjectId>,
) -> io::Result<()> {
    if volume_serial != expected.volume
        || u128::from(observed_reference) != expected.file
        || observed_reference != expected_reference
        || native_object != Some(expected)
    {
        return Err(io::Error::other("NTFS worker root or volume changed"));
    }
    Ok(())
}

#[cfg(windows)]
#[allow(dead_code)]
impl PinnedScopedIndex {
    #[cfg(test)]
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        Self::open_with_flow(root, &())
    }

    pub(crate) fn open_with_flow(
        root: &Path,
        flow: &impl RootVerificationFlow,
    ) -> io::Result<Self> {
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let requested_root = std::path::absolute(root)?;
        let root = dunce::canonicalize(&requested_root)?;
        let retained_root = native::open_mft_root(&root)?;
        let (observation, _) = native::observe_mft_root(&root, &retained_root)?;
        if observation.kind != EntryKind::Directory {
            return Err(io::Error::other("NTFS scan root is not a directory"));
        }
        let object = observation
            .object
            .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
        let volume = volume_for(&root).map_err(io::Error::other)?;
        verify_windows_root_volume(&volume, &retained_root, object)?;
        verify_windows_root_path(&retained_root, &root, object)?;
        let pinned = volume.pinned_source().map_err(io::Error::other)?;
        let raw = volume.raw_mft().map_err(io::Error::other)?;
        let record = (object.file as u64) & 0x0000_ffff_ffff_ffff;
        let reference = raw
            .read_record(record)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS root is unavailable"))?
            .file_reference
            .get();
        let source = Self {
            root,
            requested_root,
            retained_root,
            selection: None,
            object,
            reference,
            record_capacity: raw.record_count(),
            pinned,
        };
        source.verify_pinned_root(&raw)?;
        source.open_index_with_flow(flow)?;
        Ok(source)
    }

    pub(crate) fn root_reference(&self) -> u64 {
        self.reference
    }

    pub(crate) fn bind_selection(
        &mut self,
        selection: std::sync::Arc<DirectRootSelection>,
    ) -> io::Result<()> {
        selection.verify_scope(self)?;
        self.selection = Some(selection);
        Ok(())
    }
    pub(crate) fn root_path(&self) -> &Path {
        &self.root
    }
    pub(crate) fn record_capacity(&self) -> u64 {
        self.record_capacity
    }
    pub(crate) fn native_volume(&self) -> u64 {
        self.object.volume
    }

    pub(crate) fn open_verified_volume(&self) -> io::Result<Volume> {
        let volume = self.pinned.open().map_err(io::Error::other)?;
        verify_windows_root_volume(&volume, &self.retained_root, self.object)?;
        verify_windows_root_path(&self.retained_root, &self.root, self.object)?;
        let raw = volume.raw_mft().map_err(io::Error::other)?;
        self.verify_pinned_root(&raw)?;
        drop(raw);
        Ok(volume)
    }

    /// `raw` must be created from this source's pinned volume.
    pub(crate) fn verify_pinned_root(&self, raw: &ntfs_mft::RawMft<'_>) -> io::Result<()> {
        if let Some(selection) = &self.selection {
            selection.verify_scope(self)?;
        }
        verify_windows_root_path(&self.retained_root, &self.root, self.object)?;
        let requested = dunce::canonicalize(&self.requested_root)?;
        verify_windows_root_path(&self.retained_root, &requested, self.object)?;
        let record = (self.object.file as u64) & 0x0000_ffff_ffff_ffff;
        let entry = raw
            .read_record(record)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS worker root is unavailable"))?;
        verify_windows_root_identity(
            self.object,
            self.reference,
            entry.file_reference.get(),
            raw.volume_serial(),
            native::observe(&self.root)?.0.object,
        )
    }

    pub(crate) fn open_index_with_flow(
        &self,
        flow: &impl RootVerificationFlow,
    ) -> io::Result<ntfs::index::DirectoryIndex<ntfs_mft::raw_mft::VolumeByteReader>> {
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        // Windows proves the scoped root by its full native file reference;
        // charge that fixed verification as one unit of startup work.
        flow.credit()?;
        let volume = self.open_verified_volume()?;
        let raw = volume.raw_mft().map_err(io::Error::other)?;
        let reader = raw
            .volume_byte_reader(NonZeroUsize::new(64 * 1024).unwrap())
            .map_err(io::Error::other)?;
        let index = ntfs::index::DirectoryIndex::new(reader)?;
        if index.volume_serial() != self.object.volume {
            return Err(io::Error::other("NTFS directory reader volume changed"));
        }
        self.verify_pinned_root(&raw)?;
        flow.inspected(false)?;
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        Ok(index)
    }
}
