//! Convert raw NTFS records into the same snapshot contract as native scans.
use std::{io, num::NonZeroUsize, ops::ControlFlow, path::Path, time::SystemTime};

use ntfs_mft::{MftError, MftFieldState, RawMftEntry, Volume};

use super::{ntfs, *};

pub(super) const WINDOWS_MFT_CONSISTENCY_ERROR: &str =
    "Windows MFT scan consistency cannot be verified";

#[cfg(windows)]
fn require_windows_mft_consistency() -> io::Result<()> {
    // Clone and remap fixtures exercise root-to-volume identity, but live
    // metadata continuity and staged publication are not yet fenced. Keep
    // the Windows raw-MFT provider disabled until those guarantees hold.
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        WINDOWS_MFT_CONSISTENCY_ERROR,
    ))
}

#[cfg(windows)]
fn windows_device_path(file: &std::fs::File) -> io::Result<Vec<u16>> {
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
fn verify_windows_root_volume(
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
fn verify_windows_root_path(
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
fn volume_for(root: &Path) -> Result<Volume, MftError> {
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
fn volume_for(root: &Path) -> Result<Volume, MftError> {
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn verify_scoped_root<R: io::Read + io::Seek>(
    index: &mut super::ntfs_index::DirectoryIndex<R>,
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
fn verify_scoped_root_with_flow<R: io::Read + io::Seek>(
    index: &mut super::ntfs_index::DirectoryIndex<R>,
    root: &Path,
    mount: &Path,
    expected: u64,
    root_object: ObjectId,
    flow: &impl RootVerificationFlow,
) -> io::Result<()> {
    use super::ntfs_index::{Namespace, Visit};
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
    root: PathBuf,
    mount: PathBuf,
    object: ObjectId,
    reference: u64,
    reader: super::ntfs_volume::AlignedReader<std::fs::File>,
    pinned: ntfs_mft::volume::PinnedVolumeSource,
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
        let reader = super::ntfs_volume::open(&volume)?;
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
        super::ntfs_index::DirectoryIndex<
            super::ntfs_volume::AlignedReader<super::ntfs_volume::PinnedReader>,
        >,
    > {
        self.open_index_with_flow(&())
    }

    /// Revalidate the root for this worker, charging every ancestor-index
    /// entry and end marker to the caller's cancellable work flow.
    pub(crate) fn open_index_with_flow(
        &self,
        flow: &impl RootVerificationFlow,
    ) -> io::Result<
        super::ntfs_index::DirectoryIndex<
            super::ntfs_volume::AlignedReader<super::ntfs_volume::PinnedReader>,
        >,
    > {
        if flow.cancelled() {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        self.open_verified_volume()?;
        let mut index = super::ntfs_index::DirectoryIndex::new(self.reader.pinned_reader()?)?;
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

/// Windows readers are created on their owning thread from duplicates of the
/// same open volume handle. Live NTFS continuity is a separate requirement.
#[cfg(windows)]
#[allow(dead_code)]
pub(crate) struct PinnedScopedIndex {
    root: PathBuf,
    requested_root: PathBuf,
    retained_root: std::fs::File,
    selection: Option<std::sync::Arc<DirectRootSelection>>,
    object: ObjectId,
    reference: u64,
    record_capacity: u64,
    pinned: ntfs_mft::volume::PinnedVolumeSource,
}

#[cfg(windows)]
pub(crate) struct DirectRootSelection {
    requested: PathBuf,
    root: PathBuf,
    retained: std::fs::File,
    object: ObjectId,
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

    fn verify_current(&self) -> io::Result<()> {
        let current = dunce::canonicalize(&self.requested)?;
        verify_windows_root_path(&self.retained, &current, self.object)?;
        verify_windows_root_path(&self.retained, &self.root, self.object)
    }

    fn verify_open_root(&self, root: &std::fs::File) -> io::Result<()> {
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
fn verify_windows_root_identity(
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
    ) -> io::Result<super::ntfs_index::DirectoryIndex<ntfs_mft::raw_mft::VolumeByteReader>> {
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
        let index = super::ntfs_index::DirectoryIndex::new(reader)?;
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

fn present_complete(state: MftFieldState) -> bool {
    matches!(state, MftFieldState::Present { complete: true })
}

fn object_id(entry: &RawMftEntry, volume: u64) -> ObjectId {
    #[cfg(windows)]
    let file = u128::from(entry.file_reference.get());
    #[cfg(not(windows))]
    let file = u128::from(entry.record_number);
    ObjectId { volume, file }
}

pub(super) fn entry_kind(entry: &RawMftEntry) -> EntryKind {
    if entry.is_reparse_point && (entry.is_directory || entry.reparse_tag == Some(0xA000_000C)) {
        EntryKind::Symlink
    } else if entry.is_directory {
        EntryKind::Directory
    } else {
        EntryKind::File
    }
}

pub(super) fn observation(
    path: &Path,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    observation_owned(path.to_owned(), entry, evidence, volume)
}

pub(super) fn observation_owned(
    path: PathBuf,
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
    volume: u64,
) -> Observation {
    let (kind, bytes, timestamps_complete) = record_measurements(entry, evidence);
    let timestamp = |value: ntfs_mft::Filetime| {
        (timestamps_complete && !value.is_zero())
            .then(|| value.to_system_time())
            .flatten()
    };
    Observation {
        path,
        kind,
        object: Some(object_id(entry, volume)),
        links: Some(entry.hard_link_count.into()),
        bytes,
        observed_at: SystemTime::now(),
        modified_at: timestamp(entry.si_modified),
        created_at: timestamp(entry.si_created),
    }
}

/// Interpret a parsed record without allocating a path or reading the clock.
pub(super) fn record_measurements(
    entry: &RawMftEntry,
    evidence: &ntfs::MftEvidence,
) -> (EntryKind, ByteSizes, bool) {
    let kind = entry_kind(entry);
    let data = evidence.metadata.map(|metadata| metadata.unnamed_data);
    // A directory's native size can include its index allocation. An absent
    // unnamed $DATA stream does not prove that its native size is zero.
    let size = if kind == EntryKind::Directory
        || evidence.changed_or_unreadable
        || (entry.is_reparse_point && kind == EntryKind::File)
    {
        None
    } else {
        match data {
            Some(MftFieldState::Present { complete: true }) => Some(entry.real_size),
            Some(MftFieldState::Absent) => Some(0),
            _ => None,
        }
    };
    let allocated = if size.is_none() {
        Bytes::Unknown
    } else if entry.is_compressed || entry.is_sparse {
        evidence
            .physical_allocation
            .map_or(Bytes::Unknown, Bytes::Known)
    } else if entry.is_resident {
        resident_allocation(entry.real_size)
    } else {
        Bytes::Known(entry.allocated_size)
    };
    let timestamps_complete = !evidence.changed_or_unreadable
        && evidence
            .metadata
            .is_some_and(|metadata| present_complete(metadata.standard_information));
    (
        kind,
        ByteSizes {
            apparent: size.map_or(Bytes::Unknown, Bytes::Known),
            allocated,
        },
        timestamps_complete,
    )
}

fn resident_allocation(size: u64) -> Bytes {
    #[cfg(windows)]
    {
        // NTFS reports resident allocations in 8-byte units. The open file may
        // have reserved more than its current EOF, so only claim a lower bound.
        size.checked_add(7)
            .map_or(Bytes::Unknown, |value| Bytes::Partial(value & !7))
    }
    #[cfg(not(windows))]
    {
        // Drivers differ in how they report resident data as allocated blocks.
        let _ = size;
        Bytes::Unknown
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "scan context, provider and callback are independent"
)]
fn scan_scoped<R, F, V, P>(
    index: super::ntfs_index::DirectoryIndex<R>,
    root: &Path,
    root_reference: u64,
    root_object: ObjectId,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    previous: Option<&Snapshot>,
    started: SystemTime,
    workers: usize,
    open_verified: F,
    validate_root: V,
    on_event: &mut P,
) -> io::Result<ScanTree>
where
    R: ScopedReader,
    F: Fn() -> io::Result<Volume> + Sync,
    V: FnOnce() -> io::Result<()>,
    P: FnMut(ScanEvent<'_>) -> ControlFlow<()>,
{
    use super::bounded_pipeline::Event;
    use std::sync::atomic::AtomicBool;
    let mut scan = Scan::new(on_event);
    scan.add(None, root_observation, root_issues);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let mut parents = HashMap::from([(root.to_owned(), 0usize)]);
    let mut publication_error = None;
    let cancelled = AtomicBool::new(false);
    let mut publish = |event| {
        match event {
            Event::Discovered => scan.emit(ScanEvent::FileFound),
            Event::DiscoveryFinished => scan.emit(ScanEvent::DiscoveryFinished),
            #[cfg(any(windows, all(test, target_os = "linux")))]
            Event::Processed(super::ntfs_pipeline::ScanOutput::Progress) => {
                scan.emit(ScanEvent::Discovering)
            }
            Event::Processed(super::ntfs_pipeline::ScanOutput::Vanished(path, error)) => {
                scan.issue(&path, &error);
            }
            Event::Processed(super::ntfs_pipeline::ScanOutput::Observation(observation)) => {
                let parent = observation
                    .path
                    .parent()
                    .and_then(|path| parents.get(path).copied());
                let Some(parent) = parent else {
                    publication_error = Some(io::Error::other(
                        "NTFS observation arrived before its parent",
                    ));
                    return ControlFlow::Break(());
                };
                let path =
                    (observation.kind == EntryKind::Directory).then(|| observation.path.clone());
                let id = scan.nodes.len();
                scan.add(Some(parent), observation, Vec::new());
                if let Some(path) = path {
                    parents.insert(path, id);
                }
            }
        }
        if scan.cancelled {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    #[cfg(windows)]
    let result = {
        let _ = (workers, &cancelled);
        let volume = open_verified()?;
        super::ntfs_pipeline::run_scoped_batched(
            index,
            root,
            root_reference,
            &volume,
            root_object.volume,
            workers,
            &open_verified,
            &mut publish,
        )
    };
    #[cfg(not(windows))]
    let result = super::ntfs_pipeline::run_scoped(
        index,
        root.to_owned(),
        root_reference,
        root_object.volume,
        &cancelled,
        workers.saturating_mul(4).max(1),
        workers,
        open_verified,
        &mut publish,
    );
    if let Some(error) = publication_error {
        return Err(error);
    }
    result?;
    let current = native::observe(root)?.0;
    if current.object != Some(root_object) || current.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    scan.issue(
        root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    validate_root()?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}

#[cfg(windows)]
trait ScopedReader: io::Read + io::Seek {}
#[cfg(windows)]
impl<T: io::Read + io::Seek> ScopedReader for T {}
#[cfg(not(windows))]
trait ScopedReader: io::Read + io::Seek + Send {}
#[cfg(not(windows))]
impl<T: io::Read + io::Seek + Send> ScopedReader for T {}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    // Query the retained volume object directly. This is a diagnostic only:
    // comparing two records cannot establish a consistent live snapshot.
    fn fixture_ntfs_record(
        volume: &ntfs_mft::Volume,
        reference: u64,
        record_size: usize,
    ) -> io::Result<Vec<u8>> {
        use std::os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::{
            Foundation::{ERROR_IO_PENDING, GetLastError},
            System::{
                IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED},
                Ioctl::FSCTL_GET_NTFS_FILE_RECORD,
                Threading::CreateEventW,
            },
        };

        let size = record_size
            .checked_add(12)
            .filter(|&size| size <= 1024 * 1024)
            .ok_or_else(|| io::Error::other("invalid NTFS record size"))?;
        let mut output = vec![0u8; size];
        let input = reference & 0x0000_ffff_ffff_ffff;
        // SAFETY: an event is created without a name or security attributes.
        let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: this newly created handle is owned exactly once.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let mut overlapped = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..Default::default()
        };
        let mut returned = 0u32;
        let handle = volume.as_handle().as_raw_handle();
        // SAFETY: the handle is borrowed and all buffers and the event remain
        // alive until the synchronous completion wait below returns.
        let success = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_GET_NTFS_FILE_RECORD,
                (&input as *const u64).cast(),
                std::mem::size_of::<u64>() as u32,
                output.as_mut_ptr().cast(),
                output.len() as u32,
                &mut returned,
                &mut overlapped,
            )
        };
        if success == 0 {
            // SAFETY: GetLastError reads the current thread's last error.
            if unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the operation and its buffers are still live; wait for
            // completion before releasing them.
            if unsafe { GetOverlappedResult(handle, &overlapped, &mut returned, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let returned = returned as usize;
        if returned < 12 || returned > output.len() {
            return Err(io::Error::other("invalid NTFS record response length"));
        }
        let actual = u64::from_le_bytes(output[..8].try_into().unwrap());
        let length = u32::from_le_bytes(output[8..12].try_into().unwrap()) as usize;
        if actual & 0x0000_ffff_ffff_ffff != input
            || length != record_size
            || length < 18
            || length > returned - 12
        {
            return Err(io::Error::other(
                "NTFS record response does not match request",
            ));
        }
        let sequence = u16::from_le_bytes(output[28..30].try_into().unwrap());
        if sequence != (reference >> 48) as u16 {
            return Err(io::Error::other(
                "NTFS record sequence does not match request",
            ));
        }
        Ok(output[12..12 + length].to_vec())
    }

    fn query_dos_device(name: &[u16]) -> io::Result<Option<Vec<u16>>> {
        use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
        let mut buffer = vec![0u16; 32768];
        // SAFETY: name is NUL-terminated and buffer is writable for its length.
        let length =
            unsafe { QueryDosDeviceW(name.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
        if length == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(2) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let end = buffer
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(length as usize);
        buffer.truncate(end);
        Ok(Some(buffer))
    }

    struct TemporaryDosAlias {
        name: Vec<u16>,
        targets: Vec<Vec<u16>>,
    }

    impl TemporaryDosAlias {
        fn unused() -> io::Result<(Self, char)> {
            for letter in (b'D'..=b'Z').rev() {
                let name: Vec<_> = format!("{}:\0", char::from(letter))
                    .encode_utf16()
                    .collect();
                if query_dos_device(&name)?.is_none() {
                    return Ok((
                        Self {
                            name,
                            targets: Vec::new(),
                        },
                        char::from(letter),
                    ));
                }
            }
            Err(io::Error::other("no unused DOS drive alias"))
        }

        fn push(&mut self, mut target: Vec<u16>) -> io::Result<()> {
            use windows_sys::Win32::Storage::FileSystem::{
                DDD_NO_BROADCAST_SYSTEM, DDD_RAW_TARGET_PATH, DefineDosDeviceW,
            };
            if query_dos_device(&self.name)?.is_some() {
                return Err(io::Error::other("DOS drive alias is already occupied"));
            }
            target.push(0);
            // SAFETY: name and target are NUL-terminated and live for the call.
            if unsafe {
                DefineDosDeviceW(
                    DDD_RAW_TARGET_PATH | DDD_NO_BROADCAST_SYSTEM,
                    self.name.as_ptr(),
                    target.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.targets.push(target);
            Ok(())
        }

        fn remove_last(&mut self) -> io::Result<()> {
            use windows_sys::Win32::Storage::FileSystem::{
                DDD_EXACT_MATCH_ON_REMOVE, DDD_NO_BROADCAST_SYSTEM, DDD_RAW_TARGET_PATH,
                DDD_REMOVE_DEFINITION, DefineDosDeviceW,
            };
            let Some(target) = self.targets.last() else {
                return Ok(());
            };
            // SAFETY: this NUL-terminated mapping was created by the test;
            // exact matching avoids removing an unrelated mapping.
            if unsafe {
                DefineDosDeviceW(
                    DDD_REMOVE_DEFINITION
                        | DDD_EXACT_MATCH_ON_REMOVE
                        | DDD_RAW_TARGET_PATH
                        | DDD_NO_BROADCAST_SYSTEM,
                    self.name.as_ptr(),
                    target.as_ptr(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            self.targets.pop();
            Ok(())
        }

        fn clear(&mut self) -> io::Result<()> {
            while !self.targets.is_empty() {
                self.remove_last()?;
            }
            if query_dos_device(&self.name)?.is_some() {
                return Err(io::Error::other("DOS drive alias remains occupied"));
            }
            Ok(())
        }
    }

    impl Drop for TemporaryDosAlias {
        fn drop(&mut self) {
            let _ = self.clear();
        }
    }

    fn device_for_immediate_child(root: &std::fs::File) -> io::Result<Vec<u16>> {
        let mut path = windows_device_path(root)?;
        let separator = path
            .iter()
            .rposition(|unit| *unit == u16::from(b'\\'))
            .ok_or_else(|| io::Error::other("NTFS root device path has no parent"))?;
        path.truncate(separator);
        Ok(path)
    }

    #[test]
    fn root_device_proof_rejects_a_different_file_reference() {
        let temp = tempfile::tempdir().unwrap();
        let root = native::open_mft_root(temp.path()).unwrap();
        let (observed, issues) = native::observe_mft_root(temp.path(), &root).unwrap();
        assert!(issues.is_empty());
        let object = observed.object.unwrap();
        verify_windows_root_volume(&root, &root, object).unwrap();
        let other = ObjectId {
            file: object.file ^ 1,
            ..object
        };
        assert!(verify_windows_root_volume(&root, &root, other).is_err());
    }

    #[test]
    fn root_device_proof_rejects_renamed_or_replaced_path() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("root");
        std::fs::create_dir(&path).unwrap();
        let root = native::open_mft_root(&path).unwrap();
        let expected = native::observe_mft_root(&path, &root)
            .unwrap()
            .0
            .object
            .unwrap();
        verify_windows_root_path(&root, &path, expected).unwrap();
        std::fs::rename(&path, temp.path().join("moved")).unwrap();
        assert!(verify_windows_root_path(&root, &path, expected).is_err());
        std::fs::create_dir(&path).unwrap();
        assert!(verify_windows_root_path(&root, &path, expected).is_err());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and raw NTFS volume access"]
    fn live_root_device_proof_matches_pinned_volume() {
        let root_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let root = native::open_mft_root(&root_path).unwrap();
        let (observation, _) = native::observe_mft_root(&root_path, &root).unwrap();
        let volume = volume_for(&root_path).unwrap();
        let pinned = volume.pinned_source().unwrap().open().unwrap();
        let object = observation.object.unwrap();
        verify_windows_root_volume(&pinned, &root, object).unwrap();
        let wrong_reference = ObjectId {
            file: object.file ^ 1,
            ..object
        };
        assert!(verify_windows_root_volume(&pinned, &root, wrong_reference).is_err());
    }

    #[test]
    #[ignore = "requires two mounted NTFS clones, raw access, and an unused DOS drive alias"]
    fn live_root_device_proof_rejects_cloned_volume() {
        let first_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_A").unwrap());
        let second_path = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_CLONE_B").unwrap());
        assert_eq!(
            first_path.file_name(),
            Some(std::ffi::OsStr::new("fixture"))
        );
        assert_eq!(first_path.file_name(), second_path.file_name());
        assert!(
            first_path
                .parent()
                .is_some_and(|parent| parent.parent().is_none())
        );
        assert!(
            second_path
                .parent()
                .is_some_and(|parent| parent.parent().is_none())
        );
        let first_root = native::open_mft_root(&first_path).unwrap();
        let second_root = native::open_mft_root(&second_path).unwrap();
        let first_object = native::observe_mft_root(&first_path, &first_root)
            .unwrap()
            .0
            .object
            .unwrap();
        let second_object = native::observe_mft_root(&second_path, &second_root)
            .unwrap()
            .0
            .object
            .unwrap();
        assert_eq!(
            first_object, second_object,
            "fixture must preserve serial and reference"
        );
        assert_ne!(
            windows_device_path(&first_root).unwrap(),
            windows_device_path(&second_root).unwrap(),
            "fixture must use two distinct mounted devices"
        );
        let first_volume = volume_for(&first_path).unwrap();
        let second_volume = volume_for(&second_path).unwrap();
        let first_pinned = first_volume.pinned_source().unwrap().open().unwrap();
        let second_pinned = second_volume.pinned_source().unwrap().open().unwrap();
        verify_windows_root_volume(&first_pinned, &first_root, first_object).unwrap();
        verify_windows_root_volume(&second_pinned, &second_root, second_object).unwrap();
        for error in [
            verify_windows_root_volume(&first_pinned, &second_root, second_object).unwrap_err(),
            verify_windows_root_volume(&second_pinned, &first_root, first_object).unwrap_err(),
        ] {
            assert_eq!(
                error.to_string(),
                "NTFS root and volume identities disagree"
            );
        }

        // Exercise the real scan body behind the production safety gate on the
        // disposable volume. The fixture has two hard-linked file paths.
        let native = NativeSnapshotProvider
            .scan(&first_path, None, |_| ControlFlow::Continue(()))
            .unwrap();
        let fields = |snapshot: &Snapshot| {
            snapshot
                .entries()
                .map(|entry| {
                    (
                        entry.path.clone(),
                        (entry.kind, entry.object, entry.observed_bytes.apparent),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let expected = fields(&native);
        assert_eq!(expected.len(), 3, "fixture root and two hard-link paths");
        let first_file = expected.get(&first_path.join("file.txt")).unwrap();
        let alias_file = expected.get(&first_path.join("alias.txt")).unwrap();
        assert_eq!(first_file.1, alias_file.1);
        assert!(first_file.1.is_some());
        for worker_limit in [1, 8] {
            let tree = scan_with_selection(&first_path, None, worker_limit, |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(fields(&tree.snapshot), expected);
            assert_eq!(tree.snapshot.root().coverage, Coverage::Partial);
            assert!(
                tree.snapshot
                    .issues()
                    .iter()
                    .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
            );
        }
        let staging = tempfile::tempdir().unwrap();
        let staged =
            scan_staged_verified(
                &first_path,
                2,
                staging.path(),
                |_| ControlFlow::Continue(()),
            )
            .unwrap();
        let mut staged_fields = std::collections::BTreeMap::new();
        staged
            .stage
            .visit_nodes(|node| {
                if node.entry.kind == EntryKind::File {
                    assert_eq!(node.links, Some(2));
                } else if node.entry.kind == EntryKind::Directory {
                    assert_eq!(node.entry.coverage, Coverage::Partial);
                    assert!(node.retain_missing);
                }
                staged_fields.insert(
                    node.entry.path,
                    (
                        node.entry.kind,
                        node.entry.object,
                        node.entry.observed_bytes.apparent,
                    ),
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(staged_fields, expected);
        assert!(
            staged
                .issues
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        let volume_root = first_path.parent().unwrap();
        let mut verification_progress = Vec::new();
        let full = scan_with_selection(volume_root, None, 8, |event| {
            if let ScanEvent::MftProgress {
                processed,
                total,
                verifying: true,
            } = event
            {
                verification_progress.push((processed, total));
            }
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(!verification_progress.is_empty());
        assert!(
            verification_progress
                .windows(2)
                .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 == pair[1].1)
        );
        assert_eq!(
            verification_progress.last().unwrap().0,
            verification_progress.last().unwrap().1
        );
        let full_fields = fields(&full.snapshot);
        for path in [first_path.join("file.txt"), first_path.join("alias.txt")] {
            assert_eq!(full_fields.get(&path), expected.get(&path));
        }
        let many_links = volume_root.join("accounting/many-links");
        let linked: Vec<_> = full
            .snapshot
            .entries()
            .filter(|entry| entry.path.parent() == Some(many_links.as_path()))
            .collect();
        assert_eq!(
            linked.len(),
            21,
            "extension-record links must all be visible"
        );
        assert!(linked.iter().all(|entry| entry.object == linked[0].object));
        assert_eq!(full.snapshot.root().coverage, Coverage::Partial);
        assert!(
            full.snapshot
                .issues()
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        let raw = first_volume.raw_mft().unwrap();
        let pinned = first_volume.pinned_source().unwrap();
        let parallel = super::ntfs_compact::collect_parallel(
            &raw,
            raw.volume_serial(),
            2,
            &|| pinned.open().map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let linked_reference = u64::try_from(linked[0].object.unwrap().file).unwrap();
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = hits.clone();
        let staged_with_enriched_data =
            super::ntfs::with_test_fresh_enrichment(
                move |entry, _| {
                    if entry.file_reference.get() == linked_reference {
                        observed.set(observed.get() + 1);
                        // Enrichment can supply data stored outside the base. The
                        // verifier must use only its names, not replace the scan's data.
                        entry.real_size ^= 1;
                    }
                },
                || {
                    scan_staged_verified(volume_root, 2, staging.path(), |_| {
                        ControlFlow::Continue(())
                    })
                },
            )
            .unwrap();
        assert!(hits.get() > 0, "staged enrichment hook was not reached");
        let mut staged_bytes = None;
        staged_with_enriched_data
            .stage
            .visit_nodes(|node| {
                if node.entry.path == many_links.join("original.txt") {
                    staged_bytes = Some(node.entry.observed_bytes);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(staged_bytes, Some(linked[0].observed_bytes));
        for change_metadata in [false, true] {
            let hits = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed = hits.clone();
            let result = super::ntfs::with_test_fresh_enrichment(
                move |entry, base| {
                    if entry.file_reference.get() == linked_reference {
                        observed.set(observed.get() + 1);
                        if change_metadata {
                            base[0] ^= 1;
                        } else {
                            entry.links = Box::default();
                            entry.file_name = ntfs_mft::NtfsName::from("");
                        }
                    }
                },
                || {
                    scan_staged_verified(&first_path, 2, staging.path(), |_| {
                        ControlFlow::Continue(())
                    })
                },
            );
            let error = result
                .err()
                .expect("staged verification accepted changed enrichment");
            assert!(hits.get() > 0, "staged enrichment hook was not reached");
            assert!(
                error.to_string().contains(if change_metadata {
                    "base record changed during link verification"
                } else {
                    "link names"
                }),
                "unexpected staged verification error: {error}"
            );
        }
        assert!(
            parallel.has_extension_record(linked_reference),
            "fixture did not create an MFT extension record"
        );
        let root_reference = u64::try_from(full.snapshot.root().object.unwrap().file).unwrap();
        let parallel_paths = parallel.paths_under(root_reference, volume_root).unwrap();
        parallel
            .verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(()))
            .unwrap();
        let hits = std::rc::Rc::new(std::cell::Cell::new(0));
        let observed = hits.clone();
        super::ntfs::with_test_fresh_enrichment(
            move |entry, _| {
                if entry.file_reference.get() == linked_reference {
                    observed.set(observed.get() + 1);
                    entry.real_size ^= 1;
                }
            },
            || parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(())),
        )
        .unwrap();
        assert!(hits.get() > 0, "compact enrichment hook was not reached");
        let retained = parallel
            .bases
            .iter()
            .find(|base| base.reference == linked_reference)
            .unwrap();
        assert_eq!(
            retained
                .observation(&many_links.join("original.txt"), raw.volume_serial())
                .bytes,
            linked[0].observed_bytes
        );
        for change_metadata in [false, true] {
            let hits = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed = hits.clone();
            let result = super::ntfs::with_test_fresh_enrichment(
                move |entry, base| {
                    if entry.file_reference.get() == linked_reference {
                        observed.set(observed.get() + 1);
                        if change_metadata {
                            base[0] ^= 1;
                        } else {
                            entry.links = Box::default();
                            entry.file_name = ntfs_mft::NtfsName::from("");
                        }
                    }
                },
                || parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(())),
            );
            let error = result.expect_err("compact verification accepted changed enrichment");
            assert!(hits.get() > 0, "compact enrichment hook was not reached");
            assert!(
                error.to_string().contains(if change_metadata {
                    "base record changed during link verification"
                } else {
                    "link names changed during fresh verification"
                }),
                "unexpected compact verification error: {error}"
            );
        }
        assert_eq!(
            parallel
                .verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Break(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        let mut verification_advanced = false;
        let stopped = parallel.verify_fresh(&raw, &parallel_paths, |processed, _| {
            if processed > 0 {
                verification_advanced = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(verification_advanced);
        assert_eq!(stopped.err().unwrap().kind(), io::ErrorKind::Interrupted);
        let old_link = many_links.join("link-00.txt");
        let renamed_link = many_links.join("renamed-link.txt");
        std::fs::rename(&old_link, &renamed_link).unwrap();
        let renamed =
            parallel.verify_fresh(&raw, &parallel_paths, |_, _| ControlFlow::Continue(()));
        std::fs::rename(&renamed_link, &old_link).unwrap();
        assert!(
            renamed.is_err(),
            "compact verification accepted a renamed link"
        );

        // The compact generation must not publish observations when a fresh
        // verification is cancelled or detects changed file metadata.
        let mut observed = false;
        let cancelled = scan_with_selection(volume_root, None, 1, |event| match event {
            ScanEvent::Observed(_) => {
                observed = true;
                ControlFlow::Continue(())
            }
            ScanEvent::MftProgress {
                verifying: true, ..
            } => ControlFlow::Break(()),
            _ => ControlFlow::Continue(()),
        });
        assert_eq!(cancelled.err().unwrap().kind(), io::ErrorKind::Interrupted);
        assert!(!observed);
        let mut progressed = false;
        let cancelled_midway = scan_with_selection(volume_root, None, 1, |event| match event {
            ScanEvent::MftProgress {
                verifying: true,
                processed,
                ..
            } if processed > 0 => {
                progressed = true;
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        });
        assert!(progressed, "verification did not advance");
        assert_eq!(
            cancelled_midway.err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        let mut changed = false;
        let mut observed = false;
        let changed_scan = scan_with_selection(volume_root, None, 1, |event| {
            match event {
                ScanEvent::Observed(_) => observed = true,
                ScanEvent::MftProgress {
                    verifying: true, ..
                } if !changed => {
                    std::fs::write(first_path.join("file.txt"), b"changed during verification")
                        .unwrap();
                    changed = true;
                }
                _ => {}
            }
            ControlFlow::Continue(())
        });
        std::fs::write(first_path.join("file.txt"), b"clone fixture").unwrap();
        assert!(changed, "compact verification did not start");
        assert_eq!(
            changed_scan
                .err()
                .expect("changed compact generation was accepted")
                .to_string(),
            format!(
                "NTFS record {} changed during fresh verification",
                u64::try_from(first_file.1.unwrap().file).unwrap() & 0x0000_ffff_ffff_ffff
            )
        );
        assert!(
            !observed,
            "changed compact generation published observations"
        );

        // Real NTFS size semantics: compare every path and identity, each
        // claimed apparent size, and the supported allocation observations.
        // Unknown or partial evidence must stay explicit.
        let accounting = volume_root.join("accounting");
        let native_accounting = NativeSnapshotProvider
            .scan(&accounting, None, |_| ControlFlow::Continue(()))
            .unwrap();
        assert!(matches!(
            native_accounting.root().observed_bytes.apparent,
            Bytes::Known(value) if value > 0
        ));
        let directory_object = native_accounting.root().object.unwrap();
        let directory_mft = first_volume.raw_mft().unwrap();
        let mut inspector = super::ntfs::MftInspector::new(&directory_mft).unwrap();
        let directory_entry = inspector
            .read_reference(
                &directory_mft,
                u64::try_from(directory_object.file).unwrap(),
            )
            .unwrap();
        let directory_evidence = inspector.inspect(&directory_entry);
        let direct = observation(
            &accounting,
            &directory_entry,
            &directory_evidence,
            directory_object.volume,
        );
        let compact =
            crate::scan::ntfs_compact::Base::from_record(&directory_entry, &directory_evidence)
                .observation(&accounting, directory_object.volume);
        for observed in [direct, compact] {
            assert_eq!(observed.kind, EntryKind::Directory);
            assert_eq!(observed.bytes.apparent, Bytes::Unknown);
            assert_eq!(observed.bytes.allocated, Bytes::Unknown);
        }
        assert_eq!(native_accounting.root().coverage, Coverage::Complete);
        assert!(native_accounting.issues().is_empty());
        let mft_accounting =
            scan_verified(&accounting, None, 2, |_| ControlFlow::Continue(()), None)
                .unwrap()
                .snapshot;
        let mft_fields = fields(&mft_accounting);
        let native_fields = fields(&native_accounting);
        assert_eq!(
            mft_fields.keys().collect::<Vec<_>>(),
            native_fields.keys().collect::<Vec<_>>()
        );
        for (path, (kind, object, apparent)) in &mft_fields {
            let (native_kind, native_object, native_apparent) = native_fields.get(path).unwrap();
            assert_eq!((kind, object), (native_kind, native_object), "{path:?}");
            match apparent {
                Bytes::Known(value) => {
                    assert_eq!(*native_apparent, Bytes::Known(*value), "{path:?}")
                }
                Bytes::Partial(value) => assert!(
                    matches!(native_apparent, Bytes::Known(total) if value <= total),
                    "{path:?}"
                ),
                Bytes::Unknown => {}
            }
        }
        let linked_path = many_links.join("original.txt");
        let Bytes::Known(native_link_bytes) = native_fields[&linked_path].2 else {
            panic!("native hard-link fixture size is unavailable");
        };
        assert!(native_link_bytes > 0);
        match mft_fields[&linked_path].2 {
            Bytes::Known(value) => assert_eq!(value, native_link_bytes),
            Bytes::Partial(value) => assert!(value <= native_link_bytes),
            // The current metadata evidence cannot prove this file's data
            // completeness; do not manufacture a known size.
            Bytes::Unknown => {}
        }
        assert_eq!(mft_accounting.root().coverage, Coverage::Partial);
        assert!(
            mft_accounting
                .issues()
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );
        for name in ["sparse.bin", "compressed.bin", "streams.txt"] {
            let path = accounting.join(name);
            let native = native_accounting
                .entries()
                .find(|entry| entry.path == path)
                .unwrap();
            let mft = mft_accounting
                .entries()
                .find(|entry| entry.path == path)
                .unwrap();
            let Bytes::Known(native_bytes) = native.observed_bytes.allocated else {
                panic!("native allocation is unavailable for {name}");
            };
            if name != "streams.txt" {
                let Bytes::Known(apparent) = native.observed_bytes.apparent else {
                    panic!("native apparent size is unavailable for {name}");
                };
                assert!(
                    native_bytes < apparent,
                    "{name} fixture is not space-saving"
                );
                assert_eq!(
                    mft.observed_bytes.allocated,
                    Bytes::Known(native_bytes),
                    "{name}"
                );
            } else {
                match mft.observed_bytes.allocated {
                    Bytes::Known(mft_bytes) => assert_eq!(mft_bytes, native_bytes, "{name}"),
                    Bytes::Partial(mft_bytes) => assert!(mft_bytes <= native_bytes, "{name}"),
                    Bytes::Unknown => panic!("MFT allocation is unavailable for {name}"),
                }
            }
        }
        for (name, expected_size) in [
            ("sparse.bin", 4 * 1024 * 1024),
            ("compressed.bin", 128 * 1024),
            ("streams.txt", 7),
        ] {
            let entry = mft_accounting
                .entries()
                .find(|entry| entry.path == accounting.join(name))
                .unwrap();
            assert_eq!(
                entry.observed_bytes.apparent,
                Bytes::Known(expected_size),
                "{name}"
            );
        }
        assert_eq!(mft_accounting.root().coverage, Coverage::Partial);
        let accounting_stage = tempfile::tempdir().unwrap();
        let staged_accounting =
            scan_staged_verified(&accounting, 2, accounting_stage.path(), |_| {
                ControlFlow::Continue(())
            })
            .unwrap();
        let mut staged_accounting_fields = std::collections::BTreeMap::new();
        staged_accounting
            .stage
            .visit_nodes(|node| {
                if node.entry.kind == EntryKind::Directory {
                    assert_eq!(node.entry.coverage, Coverage::Partial);
                    assert!(node.retain_missing);
                }
                staged_accounting_fields.insert(
                    node.entry.path,
                    (
                        node.entry.kind,
                        node.entry.object,
                        node.entry.observed_bytes,
                    ),
                );
                Ok(())
            })
            .unwrap();
        let mft_accounting_fields = mft_accounting
            .entries()
            .map(|entry| {
                (
                    entry.path.clone(),
                    (entry.kind, entry.object, entry.observed_bytes),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(staged_accounting_fields, mft_accounting_fields);
        for (path, expected) in &mft_accounting_fields {
            let entry = full
                .snapshot
                .entries()
                .find(|entry| entry.path == *path)
                .unwrap();
            assert_eq!((entry.kind, entry.object), (expected.0, expected.1));
            if path == &accounting {
                // The scoped root is observed through a native handle. The
                // whole-volume record has no validated directory-index size.
                assert!(matches!(expected.2.apparent, Bytes::Known(_)));
                assert_eq!(entry.observed_bytes.apparent, Bytes::Unknown);
                assert_eq!(entry.observed_bytes.allocated, Bytes::Unknown);
            } else {
                assert_eq!(entry.observed_bytes, expected.2, "{}", path.display());
            }
        }
        let volume_stage = tempfile::tempdir().unwrap();
        let staged_volume = scan_staged_verified(volume_root, 2, volume_stage.path(), |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let mut staged_directory = None;
        staged_volume
            .stage
            .visit_nodes(|node| {
                if node.entry.path == accounting {
                    staged_directory = Some(node.entry.observed_bytes);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            staged_directory.unwrap(),
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            }
        );
        assert!(
            staged_accounting
                .issues
                .iter()
                .any(|issue| issue.message == UNFENCED_NTFS_ISSUE)
        );

        // Request cancellation after a real expensive verification has begun.
        // Each collector must notice it at its next expensive-record poll,
        // even when the normal 4096-record progress interval is not reached.
        for collector in 0..3 {
            let inspected = std::rc::Rc::new(std::cell::Cell::new(0usize));
            let stopped_at = std::cell::Cell::new(None);
            let hook_inspected = inspected.clone();
            let raw = first_volume.raw_mft().unwrap();
            let serial = raw.volume_serial();
            let pinned = first_volume.pinned_source().unwrap();
            let open = || pinned.open().map_err(io::Error::other);
            let result = super::ntfs::with_test_batch_inspection(
                move |_| {
                    hook_inspected.set(hook_inspected.get() + 1);
                    Ok(())
                },
                || {
                    let mut progress = |processed, _| {
                        if inspected.get() > 0 {
                            stopped_at.set(Some(processed));
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    };
                    match collector {
                        0 => crate::scan::ntfs_bulk::collect(
                            &first_volume,
                            &raw,
                            serial,
                            &mut progress,
                        )
                        .map(|_| ()),
                        1 => crate::scan::ntfs_compact::collect(
                            &first_volume,
                            &raw,
                            serial,
                            &mut progress,
                        )
                        .map(|_| ()),
                        _ => crate::scan::ntfs_compact::collect_parallel(
                            &raw,
                            serial,
                            2,
                            &open,
                            &mut progress,
                        )
                        .map(|_| ()),
                    }
                },
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
            assert_eq!(inspected.get(), 16, "collector {collector}");
            assert_ne!(stopped_at.get().unwrap() % 4096, 0, "collector {collector}");
        }

        // Inject a mismatched record into the actual collectors before their
        // verification read. Both hard-link paths share the affected record.
        let sparse_path = accounting.join("sparse.bin");
        let sparse_alias = accounting.join("sparse-alias.bin");
        let sparse_object = native::observe(&sparse_path).unwrap().0.object.unwrap();
        assert_eq!(
            native::observe(&sparse_alias).unwrap().0.object,
            Some(sparse_object)
        );
        let reference = u64::try_from(sparse_object.file).unwrap();
        for staged in [false, true] {
            let called = std::rc::Rc::new(std::cell::Cell::new(false));
            let hook_called = called.clone();
            let staging = tempfile::tempdir().unwrap();
            let mut observed = Vec::new();
            let mut finished = false;
            let result = super::ntfs::with_test_batch_inspection(
                move |entry| {
                    if entry.file_reference.get() == reference && !hook_called.replace(true) {
                        entry.real_size = entry.real_size.checked_add(1).unwrap();
                    }
                    Ok(())
                },
                || {
                    let mut event = |event: ScanEvent<'_>| {
                        match event {
                            ScanEvent::Observed(value) => observed.push(value.path.clone()),
                            ScanEvent::TraversalFinished => finished = true,
                            _ => {}
                        }
                        ControlFlow::Continue(())
                    };
                    if staged {
                        scan_staged_verified(&accounting, 2, staging.path(), &mut event).map(|_| ())
                    } else {
                        scan_verified(&accounting, None, 2, &mut event, None).map(|_| ())
                    }
                },
            );
            assert!(called.get(), "the mutation hook was not reached");
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("changed during verification")
            );
            assert!(!finished);
            assert!(!observed.contains(&sparse_path));
            assert!(!observed.contains(&sparse_alias));
            if staged {
                assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);
            }
        }

        // Diverge the clone without changing the root reference or NTFS
        // serial. A later scan must not confuse these two generations simply
        // because their on-disk identifiers originated from the same image.
        let second_only = second_path.join("second-only.txt");
        std::fs::write(&second_only, b"different volume contents").unwrap();
        assert!(!first_path.join("second-only.txt").exists());
        assert_eq!(
            native::file_identity(&second_root).unwrap(),
            Some(first_object)
        );

        let first_device = device_for_immediate_child(&first_root).unwrap();
        let second_device = device_for_immediate_child(&second_root).unwrap();
        assert_ne!(first_device, second_device);
        let (mut alias, letter) = TemporaryDosAlias::unused().unwrap();
        let name = alias.name.clone();
        let alias_path = PathBuf::from(format!("{letter}:\\fixture"));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            alias.push(first_device.clone()).unwrap();
            assert_eq!(query_dos_device(&name).unwrap(), Some(first_device.clone()));
            verify_windows_root_path(&first_root, &alias_path, first_object).unwrap();
            let selection = std::sync::Arc::new(DirectRootSelection::capture(&alias_path).unwrap());
            let mut scoped = PinnedScopedIndex::open(&alias_path).unwrap();
            scoped.bind_selection(selection.clone()).unwrap();
            scoped.open_verified_volume().unwrap();
            alias.remove_last().unwrap();
            assert!(query_dos_device(&name).unwrap().is_none());
            alias.push(second_device.clone()).unwrap();
            assert_eq!(
                query_dos_device(&name).unwrap(),
                Some(second_device.clone())
            );
            let remapped = native::open_mft_root(&alias_path).unwrap();
            assert_eq!(
                native::file_identity(&remapped).unwrap(),
                Some(first_object)
            );
            assert!(alias_path.join("second-only.txt").exists());
            assert!(scoped.open_verified_volume().is_err());
            let second_scope = PinnedScopedIndex::open(&alias_path).unwrap();
            assert!(selection.verify_scope(&second_scope).is_err());
            let mut early_observation = false;
            let changed_before_start = scan_verified(
                &alias_path,
                None,
                2,
                |event| {
                    early_observation |= matches!(event, ScanEvent::Observed(_));
                    ControlFlow::Continue(())
                },
                Some(&selection),
            );
            assert_eq!(
                changed_before_start
                    .err()
                    .expect("replacement was accepted")
                    .to_string(),
                "NTFS scan root changed"
            );
            assert!(!early_observation);
            assert_eq!(
                verify_windows_root_path(&first_root, &alias_path, first_object)
                    .unwrap_err()
                    .to_string(),
                "NTFS scan root changed"
            );

            // Remap only after traversal has reported completion. The later
            // root check must still reject the generation and discard its
            // disk-backed stage, even though observations were published.
            alias.remove_last().unwrap();
            alias.push(first_device.clone()).unwrap();
            assert!(!alias_path.join("second-only.txt").exists());
            let staging = tempfile::tempdir().unwrap();
            let mut observed = false;
            let mut switched = false;
            let result = scan_staged_verified(&alias_path, 2, staging.path(), |event| {
                observed |= matches!(event, ScanEvent::Observed(_));
                if matches!(event, ScanEvent::TraversalFinished) {
                    alias.remove_last().unwrap();
                    alias.push(second_device.clone()).unwrap();
                    assert_eq!(
                        query_dos_device(&name).unwrap(),
                        Some(second_device.clone())
                    );
                    switched = true;
                }
                ControlFlow::Continue(())
            });
            assert!(observed && switched);
            assert_eq!(
                result
                    .err()
                    .expect("remapped generation was accepted")
                    .to_string(),
                "NTFS scan root changed"
            );
            assert_eq!(std::fs::read_dir(staging.path()).unwrap().count(), 0);

            alias.remove_last().unwrap();
            alias.push(first_device.clone()).unwrap();
            let mut foreground_switched = false;
            let result = scan_with_selection(&alias_path, None, 2, |event| {
                if matches!(event, ScanEvent::TraversalFinished) {
                    alias.remove_last().unwrap();
                    alias.push(second_device.clone()).unwrap();
                    foreground_switched = true;
                }
                ControlFlow::Continue(())
            });
            assert!(foreground_switched);
            assert_eq!(
                result
                    .err()
                    .expect("foreground accepted a replaced root")
                    .to_string(),
                "NTFS scan root changed"
            );
        }));
        let cleanup = alias.clear();
        if let Err(panic) = result {
            if let Err(error) = cleanup {
                eprintln!("DOS drive alias cleanup failed: {error}");
            }
            std::panic::resume_unwind(panic);
        }
        cleanup.unwrap();

        // Integration probe: a normal filesystem write may not be visible
        // immediately to a raw MFT reader, even after a flush. Treat lack of
        // visibility as a failed probe rather than proof of no change.
        let raw_mft = first_volume.raw_mft().unwrap();
        let options = ntfs_mft::MftStreamOptions::new(raw_mft.file_record_size())
            .unwrap()
            .resolve_extensions(true);
        let mut stream =
            ntfs_mft::MftStream::from_reader(raw_mft.byte_reader().unwrap(), options).unwrap();
        let old = stream
            .read_record(reference & 0x0000_ffff_ffff_ffff)
            .unwrap();
        assert_eq!(old.entry.file_reference.get(), reference);
        assert!(old.entry.is_sparse);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&sparse_alias)
            .unwrap();
        file.set_len(4 * 1024 * 1024 + 1).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            native::observe(&sparse_path).unwrap().0.bytes.apparent,
            Bytes::Known(4 * 1024 * 1024 + 1)
        );
        let direct_result = super::ntfs::MftInspector::new(&raw_mft)
            .map(|mut inspector| inspector.inspect(&old.entry));
        let mut inspector = None;
        let verified_result =
            super::ntfs::batched_evidence(&raw_mft, &old.entry, old.metadata, &mut inspector);
        // Probe a new file object opened from the retained volume handle,
        // before any path-based reopen can affect volume visibility.
        let handle_reopen_result = (|| -> io::Result<_> {
            let reopened = first_volume.reopen_object().map_err(io::Error::other)?;
            verify_windows_root_volume(&reopened, &first_root, first_object)?;
            let reopened_mft = reopened.raw_mft().map_err(io::Error::other)?;
            Ok(super::ntfs::MftInspector::new(&reopened_mft)?.inspect(&old.entry))
        })();
        let retained_after_handle_reopen = super::ntfs::MftInspector::new(&raw_mft)
            .map(|mut inspector| inspector.inspect(&old.entry));
        // Diagnose whether an independently opened, identity-checked volume
        // sees a newer record than the retained source. This is a fixture
        // probe only; production readers remain pinned to their original handle.
        let reopened = volume_for(&sparse_alias).unwrap();
        verify_windows_root_volume(&reopened, &first_root, first_object).unwrap();
        let reopened_mft = reopened.raw_mft().unwrap();
        let reopened_result =
            super::ntfs::batched_evidence(&reopened_mft, &old.entry, old.metadata, &mut None);
        let retained_after_reopen = super::ntfs::MftInspector::new(&raw_mft)
            .map(|mut inspector| inspector.inspect(&old.entry));
        eprintln!(
            "direct retained MFT: {direct_result:?}; same-object verification: {verified_result:?}; handle reopen: {handle_reopen_result:?}; retained after handle reopen: {retained_after_handle_reopen:?}; path reopen: {reopened_result:?}; retained after path reopen: {retained_after_reopen:?}"
        );
        // Run this experiment after the raw-reader probes so the control code
        // cannot alter their setup.
        let control_before =
            fixture_ntfs_record(&first_volume, reference, raw_mft.file_record_size());
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&sparse_alias)
            .unwrap();
        file.set_len(4 * 1024 * 1024 + 2).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let control_after =
            fixture_ntfs_record(&first_volume, reference, raw_mft.file_record_size());
        let control_changed = match (&control_before, &control_after) {
            (Ok(before), Ok(after)) => Ok(before != after),
            (Err(error), _) | (_, Err(error)) => Err(error.to_string()),
        };
        eprintln!("filesystem control record changed: {control_changed:?}");
        let error = verified_result
            .expect_err("same-object verification did not expose the flushed file change");
        assert!(error.to_string().contains("changed during verification"));
        assert!(
            reopened_result
                .expect_err("reopened MFT did not expose the flushed file change")
                .to_string()
                .contains("changed during verification")
        );

        // Ordinary records do not currently receive this verification in the
        // batched collectors. Probe whether one newly opened volume object can
        // observe a flushed ordinary-file change before designing a bounded
        // second pass; this does not establish live snapshot continuity.
        let ordinary = first_path.join("file.txt");
        let ordinary_object = native::observe(&ordinary).unwrap().0.object.unwrap();
        let ordinary_reference = u64::try_from(ordinary_object.file).unwrap();
        let before = stream
            .read_record(ordinary_reference & 0x0000_ffff_ffff_ffff)
            .unwrap();
        assert_eq!(before.entry.file_reference.get(), ordinary_reference);
        assert!(!before.entry.is_sparse && !before.entry.is_compressed);
        assert_eq!(
            native::observe(&ordinary).unwrap().0.bytes.apparent,
            Bytes::Known(before.entry.real_size)
        );
        let new_length = before.entry.real_size.checked_add(37).unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&ordinary)
            .unwrap();
        file.set_len(new_length).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(
            native::observe(&ordinary).unwrap().0.bytes.apparent,
            Bytes::Known(new_length)
        );
        let reopened = first_volume.reopen_object().unwrap();
        verify_windows_root_volume(&reopened, &first_root, first_object).unwrap();
        let fresh = reopened.raw_mft().unwrap();
        let mut inspector = super::ntfs::MftInspector::new(&fresh).unwrap();
        let current = inspector
            .read_reference(&fresh, ordinary_reference)
            .unwrap();
        assert_eq!(current.file_reference.get(), ordinary_reference);
        assert_eq!(current.real_size, new_length);
        let evidence = inspector.inspect(&before.entry);
        assert!(
            evidence.changed_or_unreadable,
            "reopened volume did not detect the ordinary-file change"
        );
        let old_evidence = super::ntfs::MftEvidence {
            metadata: Some(before.metadata),
            changed_or_unreadable: false,
            physical_allocation: None,
        };
        let error = super::ntfs::verify_fresh_bulk_records(
            &raw_mft,
            std::slice::from_ref(&before.entry),
            std::slice::from_ref(&old_evidence),
            || ControlFlow::Continue(()),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("changed during fresh verification"),
            "{error}"
        );
        let current_evidence = inspector.inspect(&current);
        assert!(!current_evidence.changed_or_unreadable);
        super::ntfs::verify_fresh_bulk_records(
            &fresh,
            std::slice::from_ref(&current),
            std::slice::from_ref(&current_evidence),
            || ControlFlow::Continue(()),
        )
        .unwrap();
        let incomplete = super::ntfs::MftEvidence {
            metadata: current_evidence.metadata,
            changed_or_unreadable: true,
            physical_allocation: None,
        };
        assert!(
            super::ntfs::verify_fresh_bulk_records(
                &fresh,
                std::slice::from_ref(&current),
                std::slice::from_ref(&incomplete),
                || ControlFlow::Continue(()),
            )
            .unwrap_err()
            .to_string()
            .contains("already incomplete")
        );
        assert_eq!(
            super::ntfs::verify_fresh_bulk_records(&fresh, &[], &[], || ControlFlow::Break(()))
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted,
        );
        let many_records = vec![current.clone(); 129];
        let many_evidence: Vec<_> = (0..many_records.len())
            .map(|_| super::ntfs::MftEvidence {
                metadata: current_evidence.metadata,
                changed_or_unreadable: false,
                physical_allocation: None,
            })
            .collect();
        let calls = std::cell::Cell::new(0);
        let cancelled =
            super::ntfs::verify_fresh_bulk_records(&fresh, &many_records, &many_evidence, || {
                calls.set(calls.get() + 1);
                if calls.get() == 3 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap_err();
        assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn unproven_windows_mft_consistency_fails_closed() {
        assert_eq!(
            require_windows_mft_consistency().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with an NTFS image"]
    fn scoped_index_reader_stays_pinned_after_source_path_replacement() {
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("volume.img");
        std::fs::copy(image, &path).unwrap();
        let volume = Volume::from_fixture_image(&path).unwrap();
        let source = volume.pinned_source().unwrap();
        let mft = volume.raw_mft().unwrap();
        let expected = mft.read_record(5).unwrap().unwrap().file_reference.get();
        std::fs::rename(&path, temp.path().join("original.img")).unwrap();
        std::fs::write(&path, [0u8; 512]).unwrap();

        for candidate in [&volume, &source.open().unwrap()] {
            let raw = candidate.raw_mft().unwrap();
            let reader = raw
                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .unwrap();
            let mut index = super::super::ntfs_index::DirectoryIndex::new(reader).unwrap();
            assert_eq!(index.volume_serial(), mft.volume_serial());
            assert_eq!(index.root_reference().unwrap(), expected);
        }
    }

    #[test]
    fn windows_root_identity_requires_volume_reference_and_native_match() {
        let expected = ObjectId {
            volume: 42,
            file: u128::from((7_u64 << 48) | 33),
        };
        let reference = expected.file as u64;
        assert!(
            verify_windows_root_identity(expected, reference, reference, 42, Some(expected))
                .is_ok()
        );
        assert!(
            verify_windows_root_identity(expected, reference, reference, 43, Some(expected))
                .is_err()
        );
        assert!(
            verify_windows_root_identity(
                expected,
                reference,
                reference ^ (1 << 48),
                42,
                Some(expected)
            )
            .is_err()
        );
        assert!(verify_windows_root_identity(expected, reference, reference, 42, None).is_err());
        let mut replacement = expected;
        replacement.file ^= 1;
        assert!(
            verify_windows_root_identity(expected, reference, reference, 42, Some(replacement))
                .is_err()
        );
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and elevated raw-volume access"]
    fn pinned_windows_workers_reject_root_and_volume_mismatches() {
        let root = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let mut source = PinnedScopedIndex::open(&root).unwrap();
        let expected = source.reference;
        let first = source.open_index_with_flow(&()).unwrap();
        let second = source.open_index_with_flow(&()).unwrap();
        assert_eq!(first.volume_serial(), source.object.volume);
        assert_eq!(second.volume_serial(), source.object.volume);
        source.reference ^= 1 << 48;
        assert!(source.open_index_with_flow(&()).is_err());
        source.reference = expected;
        source.object.volume = source.object.volume.wrapping_add(1);
        assert!(source.open_index_with_flow(&()).is_err());
    }

    #[test]
    fn resident_lower_bound_agrees_with_windows_allocation_units() {
        let fixture = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(fixture.path(), [0u8; 9]).unwrap();
        let native = native::observe(fixture.path()).unwrap().0;
        assert_eq!(native.bytes.allocated, Bytes::Known(16));
        assert_eq!(resident_allocation(9), Bytes::Partial(16));
        assert_eq!(resident_allocation(u64::MAX), Bytes::Unknown);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod scoped_identity_tests {
    use super::*;
    use std::{io::BufReader, os::unix::fs::MetadataExt};

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn pinned_scoped_workers_verify_the_full_root_reference() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let mut source = PinnedScopedIndex::open(&mount.join("sample")).unwrap();
        let expected = source.root_reference();
        let mut first = source.open_index().unwrap();
        let mut second = source.open_index().unwrap();
        assert_eq!(
            first.root_reference().unwrap(),
            second.root_reference().unwrap()
        );
        assert_ne!(expected, 0);
        source.reference ^= 1 << 48;
        assert!(source.open_index().is_err());
        source.reference = expected;
        source.object.volume = source.object.volume.wrapping_add(1);
        assert!(source.open_index().is_err());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn scoped_worker_charges_ancestor_entries_and_honors_cancellation() {
        use std::cell::Cell;
        struct Budget {
            credits: Cell<usize>,
            inspected: Cell<usize>,
            limit: usize,
        }
        impl RootVerificationFlow for Budget {
            fn cancelled(&self) -> bool {
                false
            }
            fn credit(&self) -> io::Result<()> {
                let count = self.credits.get();
                if count == self.limit {
                    return Err(io::Error::from(io::ErrorKind::Interrupted));
                }
                self.credits.set(count + 1);
                Ok(())
            }
            fn inspected(&self, _child: bool) -> io::Result<()> {
                self.inspected.set(self.inspected.get() + 1);
                Ok(())
            }
        }
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let initial = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 1,
        };
        assert_eq!(
            PinnedScopedIndex::open_with_flow(&mount.join("sample"), &initial)
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(initial.credits.get(), 1);
        assert_eq!(initial.inspected.get(), 1);
        let source = PinnedScopedIndex::open(&mount.join("sample")).unwrap();
        let limited = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 1,
        };
        assert_eq!(
            source.open_index_with_flow(&limited).err().unwrap().kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(limited.credits.get(), 1);
        assert_eq!(limited.inspected.get(), 1);
        let complete = Budget {
            credits: Cell::new(0),
            inspected: Cell::new(0),
            limit: 10_000,
        };
        source.open_index_with_flow(&complete).unwrap();
        assert!(complete.inspected.get() > 1);
        assert_eq!(complete.credits.get(), complete.inspected.get());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn scoped_provider_preserves_nested_parents() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let (root_observation, issues) = native::observe(&root).unwrap();
        let object = root_observation.object.unwrap();
        let reference = mft
            .read_record(std::fs::metadata(&root).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let reader = super::super::ntfs_volume::open(&volume).unwrap();
        let index = super::super::ntfs_index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        let tree = scan_scoped(
            index,
            &root,
            reference,
            object,
            root_observation,
            issues,
            None,
            SystemTime::now(),
            2,
            || Volume::from_mount_point(&mount).map_err(io::Error::other),
            || Ok(()),
            &mut |_| ControlFlow::Continue(()),
        )
        .unwrap();
        let find = |path: &Path| {
            tree.snapshot
                .entries()
                .find(|entry| entry.path == path)
                .unwrap()
        };
        let directory = find(&root.join("sub"));
        assert_eq!(directory.parent, Some(tree.snapshot.root().id));
        assert_eq!(
            find(&root.join("hello.txt")).parent,
            Some(tree.snapshot.root().id)
        );
        assert_eq!(
            find(&root.join("sub/hardlink.txt")).parent,
            Some(directory.id)
        );

        let (observation, issues) = native::observe(&root).unwrap();
        let reader = super::super::ntfs_volume::open(&volume).unwrap();
        let index = super::super::ntfs_index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        let mut observations = 0;
        let mut finished = false;
        let result = scan_scoped(
            index,
            &root,
            reference,
            object,
            observation,
            issues,
            None,
            SystemTime::now(),
            2,
            || Volume::from_mount_point(&mount).map_err(io::Error::other),
            || Err(io::Error::other("injected final root validation failure")),
            &mut |event| {
                match event {
                    ScanEvent::Observed(_) => observations += 1,
                    ScanEvent::TraversalFinished => finished = true,
                    _ => {}
                }
                ControlFlow::Continue(())
            },
        );
        assert!(result.is_err());
        assert!(observations > 0);
        assert!(!finished);
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn rejects_scoped_root_identity_or_sequence_mismatch() {
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = mount.join("sample");
        let metadata = std::fs::metadata(&root).unwrap();
        let object = ObjectId {
            volume: metadata.dev(),
            file: u128::from(metadata.ino()),
        };
        let volume = Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(metadata.ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let reader = super::super::ntfs_volume::open(&volume).unwrap();
        let mut index =
            super::super::ntfs_index::DirectoryIndex::new(BufReader::new(reader)).unwrap();
        verify_scoped_root(&mut index, &root, &mount, reference, object, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(
            verify_scoped_root(
                &mut index,
                &root,
                &mount,
                reference ^ (1 << 48),
                object,
                || ControlFlow::Continue(())
            )
            .is_err()
        );
        let wrong_volume = ObjectId {
            volume: object.volume.wrapping_add(1),
            ..object
        };
        assert!(
            verify_scoped_root(&mut index, &root, &mount, reference, wrong_volume, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }
}

/// Convert compact bulk records into the ordinary scan and accounting model.
#[cfg(windows)]
#[expect(
    clippy::too_many_arguments,
    reason = "scan context and event callback are independent"
)]
fn scan_bulk_compact(
    root: &Path,
    retained_root: &std::fs::File,
    root_object: ObjectId,
    root_observation: Observation,
    root_issues: Vec<io::Error>,
    volume: &Volume,
    mft: &ntfs_mft::RawMft<'_>,
    workers: usize,
    previous: Option<&Snapshot>,
    started: SystemTime,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    let mut progress = |processed, total| {
        on_event(ScanEvent::MftProgress {
            processed,
            total,
            verifying: false,
        })
    };
    let records = if workers > 1 && super::ntfs_volume::has_no_seek_penalty(volume) {
        let source = volume.pinned_source().map_err(io::Error::other)?;
        super::ntfs_compact::collect_parallel(
            mft,
            root_object.volume,
            workers,
            &|| source.open().map_err(io::Error::other),
            &mut progress,
        )?
    } else {
        super::ntfs_compact::collect(volume, mft, root_object.volume, &mut progress)?
    };
    let reference = u64::try_from(root_object.file).map_err(io::Error::other)?;
    let (link_units, verification_total) = records.verification_progress_units()?;
    let paths = records.paths_under_with(reference, root, |processed, _| {
        on_event(ScanEvent::MftProgress {
            processed,
            total: verification_total,
            verifying: true,
        })
    })?;
    records.verify_fresh(mft, &paths, |processed, _| {
        on_event(ScanEvent::MftProgress {
            processed: link_units + processed,
            total: verification_total,
            verifying: true,
        })
    })?;
    if on_event(ScanEvent::MftProgress {
        processed: verification_total,
        total: verification_total,
        verifying: true,
    })
    .is_break()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    let (bases, unaccounted, unknown_bitmap) = records.into_bases();
    let current_root = native::observe(root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    let incomplete_evidence = unaccounted != 0
        || unknown_bitmap != 0
        || bases
            .iter()
            .any(|entry| entry.reference & 0x0000_ffff_ffff_ffff >= 24 && !entry.names_complete());
    let mut scan = Scan::new(on_event);
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if bases[path.record_index].kind() == EntryKind::File {
            scan.emit(ScanEvent::FileFound);
        }
        if scan.cancelled {
            break;
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    for path in paths.into_iter().skip(1) {
        if scan.cancelled {
            break;
        }
        let observation = bases[path.record_index].observation_owned(path.path, root_object.volume);
        scan.add(path.parent, observation, Vec::new());
    }
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    if incomplete_evidence {
        scan.issue(
            root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    scan.issue(
        root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    verify_windows_root_path(retained_root, root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}

/// Attempt a foreground MFT snapshot; callers can fall back before any events
/// are emitted. The foreground caller consumes only the snapshot; staged
/// indexing uses `scan_staged` and maintains its own observation metadata.
pub(super) fn scan(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    #[cfg(windows)]
    require_windows_mft_consistency()?;
    scan_with_selection(root, previous, worker_limit, on_event)
}

fn scan_with_selection(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<ScanTree> {
    #[cfg(windows)]
    let selection = DirectRootSelection::capture(root)?;
    let result = scan_verified(
        root,
        previous,
        worker_limit,
        on_event,
        #[cfg(windows)]
        Some(&selection),
    )?;
    #[cfg(windows)]
    selection.verify_current()?;
    Ok(result)
}

// The production entry point retains the Windows safety gate. Unit tests on
// disposable mounted volumes can exercise the identical verified scan body.
fn scan_verified(
    root: &Path,
    previous: Option<&Snapshot>,
    worker_limit: usize,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
    #[cfg(windows)] selection: Option<&DirectRootSelection>,
) -> io::Result<ScanTree> {
    let started = SystemTime::now();
    let root = absolute_root(root)?;
    if previous.is_some_and(|snapshot| snapshot.root().path != root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "previous snapshot is for a different scan root",
        ));
    }
    #[cfg(windows)]
    let retained_root = native::open_mft_root(&root)?;
    #[cfg(windows)]
    if let Some(selection) = selection {
        selection.verify_open_root(&retained_root)?;
    }
    #[cfg(windows)]
    let (root_observation, root_issues) = native::observe_mft_root(&root, &retained_root)?;
    #[cfg(not(windows))]
    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let root_record = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(io::Error::other)?;
    #[cfg(windows)]
    verify_windows_root_volume(&volume, &retained_root, root_object)?;
    let scoped = root_record != 5;
    #[cfg(not(windows))]
    let mut scoped_reader = if scoped {
        Some(super::ntfs_volume::open(&volume)?)
    } else {
        None
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_device = scoped_reader
        .as_ref()
        .map(|reader| reader.pin_device())
        .transpose()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_volume = {
        use std::os::fd::AsRawFd;
        let prefix = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        pinned_device
            .as_ref()
            .map(|file| {
                Volume::from_device_path(format!("{prefix}/{}", file.as_raw_fd()))
                    .map_err(io::Error::other)
            })
            .transpose()?
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mft_volume = pinned_volume.as_ref().unwrap_or(&volume);
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mft_volume = &volume;
    let mft = mft_volume.raw_mft().map_err(io::Error::other)?;
    #[cfg(windows)]
    let mut scoped_reader = if scoped {
        Some(
            mft.volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .map_err(io::Error::other)?,
        )
    } else {
        None
    };
    #[cfg(windows)]
    if mft.volume_serial() != root_object.volume {
        return Err(io::Error::other("NTFS MFT volume does not match scan root"));
    }
    let workers = NonZeroUsize::new(
        thread::available_parallelism()
            .map_or(1, |v| v.get())
            .min(MAX_WORKERS)
            .min(worker_limit.max(1)),
    )
    .unwrap();
    // The volume root benefits from the parallel whole-MFT path. For a
    // subtree, enumerate its directory indexes so unrelated volume records do
    // not dominate latency or memory. Any unsafe observation falls back to
    // native traversal before snapshot observations have been emitted.
    let use_bulk = cfg!(windows) && !scoped;
    let (records, evidence) = if use_bulk {
        if on_event(ScanEvent::Started(&root)).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        #[cfg(windows)]
        {
            let reader = mft
                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                .map_err(io::Error::other)?;
            let index = super::ntfs_index::DirectoryIndex::new(reader)?;
            if index.volume_serial() != root_object.volume {
                return Err(io::Error::other("NTFS volume does not match scan root"));
            }
        }
        #[cfg(windows)]
        let tree = scan_bulk_compact(
            &root,
            &retained_root,
            root_object,
            root_observation,
            root_issues,
            &volume,
            &mft,
            workers.get(),
            previous,
            started,
            &mut on_event,
        )?;
        #[cfg(windows)]
        {
            verify_windows_root_path(&retained_root, &root, root_object)?;
            return Ok(tree);
        }
        #[cfg(not(windows))]
        unreachable!("bulk MFT scanning is only selected on Windows");
    } else if scoped {
        if on_event(ScanEvent::Started(&root)).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        let root_entry = mft
            .read_record(root_record)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?;
        #[cfg(windows)]
        if u128::from(root_entry.file_reference.get()) != root_object.file {
            return Err(io::Error::other(
                "NTFS scan root identity does not match the MFT",
            ));
        }
        let reader = scoped_reader.take().expect("scoped volume reader");
        #[cfg_attr(windows, allow(unused_mut))]
        let mut index = super::ntfs_index::DirectoryIndex::new(
            super::ntfs_bulk::BufferedSeeker::new(16 * 1024, reader),
        )?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        verify_scoped_root(
            &mut index,
            &root,
            volume
                .mount_point()
                .ok_or_else(|| io::Error::other("missing NTFS mount root"))?,
            root_entry.file_reference.get(),
            root_object,
            || on_event(ScanEvent::Discovering),
        )?;
        #[cfg(windows)]
        if index.volume_serial() != root_object.volume {
            return Err(io::Error::other(
                "NTFS index volume does not match scan root",
            ));
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let source = {
            use std::os::fd::AsRawFd;
            let fd = pinned_device
                .as_ref()
                .expect("pinned scoped device")
                .as_raw_fd();
            let prefix = if cfg!(target_os = "linux") {
                "/proc/self/fd"
            } else {
                "/dev/fd"
            };
            format!("{prefix}/{fd}")
        };
        let expected_reference = root_entry.file_reference.get();
        #[cfg(windows)]
        let pinned_source = volume.pinned_source().map_err(io::Error::other)?;
        let open_verified = || -> io::Result<Volume> {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let candidate = Volume::from_device_path(&source).map_err(io::Error::other)?;
            #[cfg(windows)]
            let candidate = pinned_source.open().map_err(io::Error::other)?;
            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
            let candidate = volume_for(&root).map_err(io::Error::other)?;
            let raw = candidate.raw_mft().map_err(io::Error::other)?;
            #[cfg(windows)]
            {
                if raw.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS worker MFT volume changed"));
                }
                let reader = raw
                    .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?;
                let index = super::ntfs_index::DirectoryIndex::new(reader)?;
                if index.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS worker volume changed"));
                }
            }
            let entry = raw
                .read_record(root_record)
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("NTFS worker root is unavailable"))?;
            if entry.file_reference.get() != expected_reference
                || native::observe(&root)?.0.object != Some(root_object)
            {
                return Err(io::Error::other("NTFS worker root changed"));
            }
            Ok(candidate)
        };
        let tree = scan_scoped(
            index,
            &root,
            expected_reference,
            root_object,
            root_observation,
            root_issues,
            previous,
            started,
            workers.get(),
            open_verified,
            || {
                #[cfg(windows)]
                verify_windows_root_path(&retained_root, &root, root_object)?;
                Ok(())
            },
            &mut on_event,
        )?;
        #[cfg(windows)]
        verify_windows_root_path(&retained_root, &root, root_object)?;
        return Ok(tree);
    } else {
        let records = ntfs::read_records_cancellable(&mft, workers, |processed, total| {
            on_event(ScanEvent::MftProgress {
                processed,
                total,
                verifying: false,
            })
        })?;
        let evidence = ntfs::inspect_records_cancellable(&mft, &records, |processed, total| {
            on_event(ScanEvent::MftProgress {
                processed,
                total,
                verifying: true,
            })
        })?;
        (records, evidence)
    };
    let paths = ntfs::paths_under(&records.entries, root_record, &root)?;
    #[cfg(windows)]
    if u128::from(records.entries[paths[0].record_index].file_reference.get()) != root_object.file {
        return Err(io::Error::other(
            "NTFS scan root identity does not match the MFT",
        ));
    }
    let current_root = native::observe(&root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    let incomplete_evidence = records.unaccounted_count != 0
        || records.unknown_bitmap_slots != 0
        || records
            .entries
            .iter()
            .zip(&evidence)
            .any(|(entry, evidence)| {
                entry.record_number >= 24
                    && (evidence.changed_or_unreadable
                        || evidence
                            .metadata
                            .is_none_or(|metadata| !present_complete(metadata.file_names)))
            });
    let mut scan = Scan::new(&mut on_event);
    if !scoped && !use_bulk {
        scan.emit(ScanEvent::Started(&root));
    }
    scan.add(None, root_observation, root_issues);
    for path in paths.iter().skip(1) {
        if (!scoped || use_bulk)
            && entry_kind(&records.entries[path.record_index]) == EntryKind::File
        {
            scan.emit(ScanEvent::FileFound);
        }
        if scan.cancelled {
            break;
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    for path in paths.iter().skip(1) {
        if scan.cancelled {
            break;
        }
        let entry = &records.entries[path.record_index];
        let observed = observation(
            &path.path,
            entry,
            &evidence[path.record_index],
            root_object.volume,
        );
        scan.add(path.parent, observed, Vec::new());
        if scan.cancelled {
            break;
        }
    }
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    // Live MFT enumeration is not atomic. Without journal continuity or a
    // stable snapshot, omissions must not be committed as confirmed deletions.
    for node in &mut scan.nodes {
        if node.entry.kind == EntryKind::Directory {
            node.entry.coverage = Coverage::Partial;
            node.retain_missing = true;
        }
    }
    if incomplete_evidence {
        scan.issue(
            &root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    scan.issue(
        &root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "filesystem scan cancelled",
        ));
    }
    scan.finish(previous, started)
}

fn stage_paths(
    staged: &mut crate::index::mft_staging::MftStage,
    root: &Path,
    root_number: u64,
    root_reference: u64,
    total: u64,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<()> {
    use std::path::Component;
    staged.append_path(
        i64::try_from(root_number).map_err(io::Error::other)?,
        root,
        None,
    )?;
    staged.visit_directory(root_reference)?;
    let mut discovered = 0_u64;
    while let Some(parent) = staged.next_path()? {
        discovered += 1;
        if discovered.is_multiple_of(256)
            && on_event(ScanEvent::MftProgress {
                processed: discovered,
                total,
                verifying: true,
            })
            .is_break()
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        let record = staged
            .record(parent.record)?
            .ok_or_else(|| io::Error::other("missing staged MFT record"))?;
        if record.directory && !record.reparse {
            let mut after_record = -1;
            let mut after_name = Vec::new();
            loop {
                let links = staged.links(record.reference, after_record, &after_name)?;
                if links.is_empty() {
                    break;
                }
                for (number, name) in links {
                    after_record = number;
                    after_name = name;
                    if number == i64::try_from(root_number).map_err(io::Error::other)? {
                        continue;
                    }
                    let utf16: Vec<u16> =
                        bincode::deserialize(&after_name).map_err(io::Error::other)?;
                    #[cfg(windows)]
                    let name = {
                        use std::os::windows::ffi::OsStringExt;
                        std::ffi::OsString::from_wide(&utf16)
                    };
                    #[cfg(unix)]
                    let name = std::ffi::OsString::from(
                        String::from_utf16(&utf16).map_err(io::Error::other)?,
                    );
                    let mut parts = Path::new(&name).components();
                    if !matches!(parts.next(), Some(Component::Normal(_))) || parts.next().is_some()
                    {
                        return Err(io::Error::other("invalid NTFS path component"));
                    }
                    let path = parent.path.join(name);
                    if staged.owns_path(&path) {
                        continue;
                    }
                    let child = staged
                        .record(number)?
                        .ok_or_else(|| io::Error::other("missing staged MFT child"))?;
                    if child.directory && !child.reparse {
                        staged.visit_directory(child.reference)?;
                    }
                    staged.append_path(number, &path, Some(parent.position))?;
                }
            }
        }
        staged.finish_path(parent.position)?;
    }
    Ok(())
}

fn stage_expected_names(
    staged: &crate::index::mft_staging::MftStage,
    entry: &RawMftEntry,
) -> io::Result<()> {
    for link in &entry.links {
        if link.namespace != ntfs_mft::FileNameNamespace::Dos {
            staged.insert_expected_link(
                link.parent_reference.get(),
                entry.record_number,
                link.file_name.as_utf16(),
            )?;
        }
    }
    if entry.namespace != ntfs_mft::FileNameNamespace::Dos && !entry.file_name.is_empty() {
        staged.insert_expected_link(
            entry.parent_reference.get(),
            entry.record_number,
            entry.file_name.as_utf16(),
        )?;
    }
    Ok(())
}

/// Traverse only the requested directory indexes while keeping the pending paths on disk.
fn stage_scoped(
    staged: &mut crate::index::mft_staging::MftStage,
    root: &Path,
    root_object: ObjectId,
    volume: &Volume,
    on_event: &mut impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<(bool, Vec<(PathBuf, io::Error)>)> {
    use super::ntfs_index::{DirectoryIndex, Namespace, Visit};
    use std::path::Component;
    #[cfg(not(windows))]
    let reader = super::ntfs_volume::open(volume)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_device = reader.pin_device()?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let pinned_volume = {
        use std::os::fd::AsRawFd;
        let prefix = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        Volume::from_device_path(format!("{prefix}/{}", pinned_device.as_raw_fd()))
            .map_err(io::Error::other)?
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let mft = pinned_volume.raw_mft().map_err(io::Error::other)?;
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let mft = volume.raw_mft().map_err(io::Error::other)?;
    #[cfg(windows)]
    let reader = mft
        .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
        .map_err(io::Error::other)?;
    let number = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let root_entry = mft
        .read_record(number)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("NTFS scan root is missing"))?;
    #[cfg(windows)]
    if u128::from(root_entry.file_reference.get()) != root_object.file {
        return Err(io::Error::other(
            "NTFS scan root identity does not match the MFT",
        ));
    }
    let reference = root_entry.file_reference.get();
    let mut index = DirectoryIndex::new(std::io::BufReader::with_capacity(1024 * 1024, reader))?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    verify_scoped_root(
        &mut index,
        root,
        volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS mount root"))?,
        reference,
        root_object,
        || {
            on_event(ScanEvent::MftProgress {
                processed: 0,
                total: 0,
                verifying: false,
            })
        },
    )?;
    let mut inspector = ntfs::MftInspector::new(&mft)?;
    let root_entry = inspector.read_reference(&mft, reference)?;
    if !root_entry.is_directory || root_entry.is_reparse_point {
        return Err(io::Error::other(
            "NTFS scoped root is not a normal directory",
        ));
    }
    let evidence = inspector.inspect(&root_entry);
    if on_event(ScanEvent::MftProgress {
        processed: 0,
        total: 0,
        verifying: true,
    })
    .is_break()
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    let mut incomplete = evidence.changed_or_unreadable
        || evidence
            .metadata
            .is_none_or(|metadata| !present_complete(metadata.file_names));
    let root_value = observation(Path::new(""), &root_entry, &evidence, root_object.volume);
    staged.insert_record(number, reference, true, false, &root_value)?;
    stage_expected_names(staged, &root_entry)?;
    staged.append_path(i64::try_from(number).map_err(io::Error::other)?, root, None)?;
    staged.visit_directory(reference)?;
    let mut count = 0_u64;
    let mut extended_index = None;
    let mut missing = Vec::new();
    while let Some(parent) = staged.next_path()? {
        let parent_record = staged
            .record(parent.record)?
            .ok_or_else(|| io::Error::other("missing staged MFT directory"))?;
        if parent_record.directory && !parent_record.reparse {
            let mut failure = None;
            let status = index.visit_children_for_mft_verification(
                parent_record.reference,
                || false,
                |child| {
                    let result = (|| -> io::Result<()> {
                        count = count.saturating_add(1);
                        if count.is_multiple_of(256)
                            && on_event(ScanEvent::MftProgress {
                                processed: count,
                                total: 0,
                                verifying: false,
                            })
                            .is_break()
                        {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "NTFS scan cancelled",
                            ));
                        }
                        if child.namespace == Namespace::Dos
                            || (child.reference & 0x0000_ffff_ffff_ffff) < 24
                        {
                            return Ok(());
                        }
                        #[cfg(windows)]
                        let name = {
                            use std::os::windows::ffi::OsStringExt;
                            std::ffi::OsString::from_wide(&child.name)
                        };
                        #[cfg(unix)]
                        let name = std::ffi::OsString::from(
                            String::from_utf16(&child.name).map_err(io::Error::other)?,
                        );
                        let mut parts = Path::new(&name).components();
                        if !matches!(parts.next(), Some(Component::Normal(_)))
                            || parts.next().is_some()
                        {
                            return Err(io::Error::other("invalid NTFS path component"));
                        }
                        let path = parent.path.join(name);
                        if staged.owns_path(&path) {
                            return Ok(());
                        }
                        let entry = match inspector.read_reference(&mft, child.reference) {
                            Ok(entry) => entry,
                            Err(error)
                                if error.kind() == io::ErrorKind::NotFound && !child.directory =>
                            {
                                incomplete = true;
                                if missing.len() < 1024 {
                                    missing.push((path, error));
                                }
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        };
                        let matched = entry.links.iter().any(|link| {
                            link.namespace != ntfs_mft::FileNameNamespace::Dos
                                && link.parent_reference.get() == parent_record.reference
                                && link.file_name.as_utf16() == child.name
                        }) || (entry.namespace != ntfs_mft::FileNameNamespace::Dos
                            && entry.parent_reference.get() == parent_record.reference
                            && entry.file_name.as_utf16() == child.name);
                        if !matched && extended_index.is_none() {
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            let source = &pinned_volume;
                            #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
                            let source = &volume;
                            #[cfg(not(windows))]
                            let reader = super::ntfs_volume::open(source)?;
                            #[cfg(windows)]
                            let reader = mft
                                .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                                .map_err(io::Error::other)?;
                            let index = DirectoryIndex::new(reader)?;
                            #[cfg(windows)]
                            index.verify_volume_serial(root_object.volume)?;
                            extended_index = Some(index);
                        }
                        let matched = matched
                            || extended_index
                                .as_mut()
                                .unwrap()
                                .verify_extended_name(parent_record.reference, &child)?;
                        if !matched || child.directory != entry.is_directory {
                            return Err(io::Error::other(
                                "NTFS index and MFT names changed or disagree",
                            ));
                        }
                        let number =
                            i64::try_from(entry.record_number).map_err(io::Error::other)?;
                        let evidence = inspector.inspect(&entry);
                        incomplete |= evidence.changed_or_unreadable
                            || evidence
                                .metadata
                                .is_none_or(|metadata| !present_complete(metadata.file_names));
                        let value =
                            observation(Path::new(""), &entry, &evidence, root_object.volume);
                        if let Some(previous) = staged.record(number)? {
                            let old = &previous.observation;
                            if previous.reference != entry.file_reference.get()
                                || previous.directory != entry.is_directory
                                || previous.reparse != entry.is_reparse_point
                                || old.kind != value.kind
                                || old.object != value.object
                                || old.links != value.links
                                || old.bytes != value.bytes
                                || old.modified_at != value.modified_at
                                || old.created_at != value.created_at
                            {
                                return Err(io::Error::other(
                                    "NTFS hard-link metadata changed during discovery",
                                ));
                            }
                        } else {
                            staged.insert_record(
                                entry.record_number,
                                entry.file_reference.get(),
                                entry.is_directory,
                                entry.is_reparse_point,
                                &value,
                            )?;
                            stage_expected_names(staged, &entry)?;
                        }
                        staged.insert_link(
                            parent_record.reference,
                            entry.record_number,
                            &child.name,
                        )?;
                        if entry.is_directory && !entry.is_reparse_point {
                            staged.visit_directory(entry.file_reference.get())?;
                        }
                        staged.append_path(number, &path, Some(parent.position))?;
                        Ok(())
                    })();
                    match result {
                        Ok(()) => ControlFlow::Continue(()),
                        Err(error) => {
                            failure = Some(error);
                            ControlFlow::Break(())
                        }
                    }
                },
            )?;
            if let Some(error) = failure {
                return Err(error);
            }
            if status != Visit::Complete {
                return Err(io::Error::other("NTFS directory visit stopped early"));
            }
        }
        staged.finish_path(parent.position)?;
    }
    if staged.has_missing_expected_link()? {
        return Err(io::Error::other("NTFS index is missing an MFT name"));
    }
    Ok((incomplete, missing))
}

/// Collect a complete MFT scan into a disk-backed traversal stage.
pub(super) fn scan_staged(
    root: &Path,
    worker_limit: usize,
    staging_directory: &Path,
    on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    #[cfg(windows)]
    require_windows_mft_consistency()?;
    scan_staged_verified(root, worker_limit, staging_directory, on_event)
}

fn scan_staged_verified(
    root: &Path,
    worker_limit: usize,
    staging_directory: &Path,
    mut on_event: impl FnMut(ScanEvent<'_>) -> ControlFlow<()>,
) -> io::Result<StagedScan> {
    use crate::index::mft_staging::MftStage;
    use std::cell::Cell;

    let started_at = SystemTime::now();
    let root = absolute_root(root)?;
    #[cfg(windows)]
    let retained_root = native::open_mft_root(&root)?;
    #[cfg(windows)]
    let (root_observation, root_issues) = native::observe_mft_root(&root, &retained_root)?;
    #[cfg(not(windows))]
    let (root_observation, root_issues) = native::observe(&root)?;
    if root_observation.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root is not a directory"));
    }
    let root_object = root_observation
        .object
        .ok_or_else(|| io::Error::other("NTFS root identity unavailable"))?;
    let root_number = (root_object.file as u64) & 0x0000_ffff_ffff_ffff;
    let volume = volume_for(&root).map_err(io::Error::other)?;
    #[cfg(windows)]
    verify_windows_root_volume(&volume, &retained_root, root_object)?;
    let mut staged = MftStage::new(staging_directory)?;
    let mut incomplete = false;
    let mut scoped_problem = None;
    let mut missing = Vec::new();
    let scoped = if cfg!(windows) {
        false
    } else if root_number != 5 {
        match stage_scoped(&mut staged, &root, root_object, &volume, &mut on_event) {
            Ok((value, issues)) => {
                incomplete = value;
                missing = issues;
                true
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => {
                scoped_problem = Some(error.to_string());
                staged = MftStage::new(staging_directory)?;
                false
            }
        }
    } else {
        false
    };
    if !scoped {
        let mft = volume.raw_mft().map_err(io::Error::other)?;
        let total = mft.record_count();
        if cfg!(windows) {
            #[cfg(windows)]
            {
                let source = mft
                    .volume_byte_reader(NonZeroUsize::new(16 * 1024).unwrap())
                    .map_err(io::Error::other)?;
                let index = super::ntfs_index::DirectoryIndex::new(source)?;
                if index.volume_serial() != root_object.volume {
                    return Err(io::Error::other("NTFS volume does not match scan root"));
                }
            }
            let (records, evidence) = super::ntfs_bulk::collect(
                &volume,
                &mft,
                root_object.volume,
                |processed, total| {
                    on_event(ScanEvent::MftProgress {
                        processed,
                        total,
                        verifying: false,
                    })
                },
            )?;
            incomplete |= records.unaccounted_count != 0 || records.unknown_bitmap_slots != 0;
            for (number, (entry, evidence)) in records.entries.iter().zip(&evidence).enumerate() {
                if number % 4096 == 0
                    && on_event(ScanEvent::MftProgress {
                        processed: number as u64,
                        total: records.entries.len() as u64,
                        verifying: true,
                    })
                    .is_break()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "NTFS scan cancelled",
                    ));
                }
                incomplete |= entry.record_number >= 24
                    && evidence
                        .metadata
                        .is_none_or(|metadata| !present_complete(metadata.file_names));
                let value = observation(Path::new(""), entry, evidence, root_object.volume);
                staged.insert_record(
                    entry.record_number,
                    entry.file_reference.get(),
                    entry.is_directory,
                    entry.is_reparse_point,
                    &value,
                )?;
                if entry.record_number >= 24 {
                    for link in &entry.links {
                        if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                            staged.insert_link(
                                link.parent_reference.get(),
                                entry.record_number,
                                link.file_name.as_utf16(),
                            )?;
                        }
                    }
                    if !entry.file_name.is_empty()
                        && entry.namespace != ntfs_mft::FileNameNamespace::Dos
                        && !entry.links.iter().any(|link| {
                            link.parent_reference == entry.parent_reference
                                && link.file_name == entry.file_name
                        })
                    {
                        staged.insert_link(
                            entry.parent_reference.get(),
                            entry.record_number,
                            entry.file_name.as_utf16(),
                        )?;
                    }
                }
            }
        } else {
            let workers = NonZeroUsize::new(
                thread::available_parallelism()
                    .map_or(1, |v| v.get())
                    .min(MAX_WORKERS)
                    .min(worker_limit.max(1)),
            )
            .unwrap();
            let progress = Cell::new(0);
            let cancelled = Cell::new(false);
            ntfs::visit_record_batches(
                &mft,
                workers,
                |done, _| {
                    progress.set(done);
                    if cancelled.get() {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                },
                |entries| {
                    if on_event(ScanEvent::MftProgress {
                        processed: progress.get(),
                        total,
                        verifying: false,
                    })
                    .is_break()
                    {
                        cancelled.set(true);
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "NTFS scan cancelled",
                        ));
                    }
                    let records = ntfs::MftRecords {
                        entries,
                        unaccounted_slots: Vec::new(),
                        unaccounted_count: 0,
                        unknown_bitmap_slots: 0,
                    };
                    ntfs::inspect_records_visit(
                        &mft,
                        &records,
                        |_, _| ControlFlow::Continue(()),
                        |entry, evidence| {
                            if entry.record_number >= total {
                                return Err(io::Error::other(
                                    "NTFS reader returned an out-of-range record",
                                ));
                            }
                            let uncertain = entry.record_number >= 24
                                && (evidence.changed_or_unreadable
                                    || evidence.metadata.is_none_or(|metadata| {
                                        !present_complete(metadata.file_names)
                                    }));
                            incomplete |= uncertain;
                            let value =
                                observation(Path::new(""), entry, &evidence, root_object.volume);
                            staged.insert_record(
                                entry.record_number,
                                entry.file_reference.get(),
                                entry.is_used && entry.is_directory,
                                entry.is_reparse_point,
                                &value,
                            )?;
                            if entry.is_used
                                && entry.base_reference().is_none()
                                && entry.record_number >= 24
                            {
                                for link in &entry.links {
                                    if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                                        staged.insert_link(
                                            link.parent_reference.get(),
                                            entry.record_number,
                                            link.file_name.as_utf16(),
                                        )?;
                                    }
                                }
                                if !entry.file_name.is_empty()
                                    && !entry.links.iter().any(|link| {
                                        link.parent_reference == entry.parent_reference
                                            && link.file_name == entry.file_name
                                    })
                                {
                                    staged.insert_link(
                                        entry.parent_reference.get(),
                                        entry.record_number,
                                        entry.file_name.as_utf16(),
                                    )?;
                                }
                            }
                            Ok(())
                        },
                    )?;
                    if on_event(ScanEvent::MftProgress {
                        processed: progress.get(),
                        total,
                        verifying: true,
                    })
                    .is_break()
                    {
                        cancelled.set(true);
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "NTFS scan cancelled",
                        ));
                    }
                    Ok(())
                },
            )?;
            for number in 0..total {
                if number % 8192 == 0
                    && on_event(ScanEvent::MftProgress {
                        processed: number,
                        total,
                        verifying: true,
                    })
                    .is_break()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "NTFS scan cancelled",
                    ));
                }
                match mft.bitmap_usage(number) {
                    Some(true)
                        if !staged
                            .has_record(i64::try_from(number).map_err(io::Error::other)?)?
                            && !matches!(mft.read_record(number), Ok(Some(entry)) if entry.is_used && entry.base_reference().is_some()) =>
                    {
                        incomplete = true;
                    }
                    None => incomplete = true,
                    _ => {}
                }
            }
        }
        let root_record = staged
            .record(i64::try_from(root_number).map_err(io::Error::other)?)?
            .ok_or_else(|| io::Error::other("scan root is missing from the NTFS MFT"))?;
        if !root_record.directory {
            return Err(io::Error::other("NTFS scan root is not a directory record"));
        }
        #[cfg(windows)]
        if u128::from(root_record.reference) != root_object.file {
            return Err(io::Error::other(
                "NTFS scan root identity does not match the MFT",
            ));
        }
        stage_paths(
            &mut staged,
            &root,
            root_number,
            root_record.reference,
            total,
            &mut on_event,
        )?;
    }
    let current_root = native::observe(&root)?.0;
    if current_root.object != Some(root_object) || current_root.kind != EntryKind::Directory {
        return Err(io::Error::other("NTFS scan root changed during the scan"));
    }
    let mut scan = Scan::new(&mut on_event);
    scan.stage = Some(DiskTree::new(staging_directory)?);
    scan.emit(ScanEvent::Started(&root));
    let mut after = -1;
    loop {
        let page = staged.paths(after)?;
        if page.is_empty() {
            break;
        }
        for item in page {
            after = item.position;
            if item.parent.is_some()
                && staged
                    .record(item.record)?
                    .ok_or_else(|| io::Error::other("missing staged MFT record"))?
                    .observation
                    .kind
                    == EntryKind::File
            {
                scan.emit(ScanEvent::FileFound);
            }
        }
        if scan.cancelled {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
    }
    scan.emit(ScanEvent::DiscoveryFinished);
    let mut after = -1;
    loop {
        let page = staged.paths(after)?;
        if page.is_empty() {
            break;
        }
        for item in page {
            after = item.position;
            let record = staged
                .record(item.record)?
                .ok_or_else(|| io::Error::other("missing staged MFT record"))?;
            let mut value = if item.parent.is_none() {
                root_observation.clone()
            } else {
                record.observation
            };
            value.path = item.path;
            let parent = item
                .parent
                .map(usize::try_from)
                .transpose()
                .map_err(io::Error::other)?;
            let issues = if parent.is_none() {
                root_issues
                    .iter()
                    .map(|error| io::Error::new(error.kind(), error.to_string()))
                    .collect()
            } else {
                Vec::new()
            };
            scan.add(parent, value, issues);
            if let Some(error) = scan.stage_error.take() {
                return Err(error);
            }
            if scan.cancelled {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS scan cancelled",
                ));
            }
            if record.directory && !record.reparse {
                let position = usize::try_from(item.position).map_err(io::Error::other)?;
                let tree = scan.stage.as_mut().expect("MFT disk stage");
                let mut node = tree.get(position)?;
                // Until a journal fence proves continuity, absent names cannot
                // safely delete entries from the previously committed index.
                node.entry.coverage = Coverage::Partial;
                node.retain_missing = true;
                tree.finish_directory(position, &node)?;
            }
        }
    }
    if let Some(problem) = scoped_problem {
        scan.issue(
            &root,
            &io::Error::other(format!("scoped NTFS discovery failed: {problem}")),
        );
    }
    if incomplete {
        scan.issue(
            &root,
            &io::Error::other("NTFS MFT records changed or could not be inspected completely"),
        );
    }
    for (path, error) in missing {
        scan.issue(&path, &error);
    }
    scan.issue(
        &root,
        &io::Error::new(io::ErrorKind::Unsupported, UNFENCED_NTFS_ISSUE),
    );
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
    scan.emit(ScanEvent::TraversalFinished);
    if scan.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    let finished_at = SystemTime::now();
    #[cfg(windows)]
    verify_windows_root_path(&retained_root, &root, root_object)?;
    Ok(StagedScan {
        stage: scan.stage.take().expect("MFT disk stage"),
        issues: scan.issues,
        failed_paths: scan.failed_paths,
        root_error: None,
        times: SnapshotTimes {
            started_at,
            finished_at,
            reference_at: finished_at,
        },
    })
}

#[cfg(test)]
mod staged_paths_tests {
    use super::*;
    use crate::index::mft_staging::MftStage;

    fn value(kind: EntryKind, file: u128) -> Observation {
        Observation {
            path: PathBuf::new(),
            kind,
            object: Some(ObjectId { volume: 1, file }),
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(5),
                allocated: Bytes::Unknown,
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        }
    }

    #[test]
    fn disk_queue_reconstructs_paged_hardlinks_and_rejects_directory_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let mut stage = MftStage::new(temp.path()).unwrap();
        stage
            .insert_record(5, 100, true, false, &value(EntryKind::Directory, 5))
            .unwrap();
        stage
            .insert_record(25, 200, true, false, &value(EntryKind::Directory, 25))
            .unwrap();
        stage
            .insert_record(26, 300, false, false, &value(EntryKind::File, 26))
            .unwrap();
        stage
            .insert_link(100, 25, &"sub".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        for n in 0..300 {
            stage
                .insert_link(
                    100,
                    26,
                    &format!("file{n:03}").encode_utf16().collect::<Vec<_>>(),
                )
                .unwrap();
        }
        stage
            .insert_link(200, 26, &"alias".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        stage_paths(&mut stage, &root, 5, 100, 400, &mut |_| {
            ControlFlow::Continue(())
        })
        .unwrap();
        let mut cursor = -1;
        let mut paths = Vec::new();
        loop {
            let page = stage.paths(cursor).unwrap();
            if page.is_empty() {
                break;
            }
            cursor = page.last().unwrap().position;
            paths.extend(page.into_iter().map(|entry| entry.path));
        }
        assert_eq!(paths.len(), 303);
        assert!(paths.contains(&root.join("file000")));
        assert!(paths.contains(&root.join("file299")));
        assert!(paths.contains(&root.join("sub/alias")));
        let mut cycle = MftStage::new(temp.path()).unwrap();
        cycle
            .insert_record(5, 100, true, false, &value(EntryKind::Directory, 5))
            .unwrap();
        cycle
            .insert_record(25, 200, true, false, &value(EntryKind::Directory, 25))
            .unwrap();
        cycle
            .insert_link(100, 25, &"sub".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        cycle
            .insert_link(200, 25, &"again".encode_utf16().collect::<Vec<_>>())
            .unwrap();
        assert!(
            stage_paths(&mut cycle, &root, 5, 100, 30, &mut |_| {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }
}
