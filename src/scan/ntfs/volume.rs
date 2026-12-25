//! Read-only volume bytes for NTFS directory-index discovery.
//!
//! The selected source must be the same volume as the MFT source. Callers must
//! still verify record sequences and fence live reads against journal changes.
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
};

/// Makes unaligned logical reads using aligned underlying device reads.
/// This is required for raw character devices on macOS and is harmless for
/// regular images. The reader owns its cursor; it must not share it externally.
pub struct AlignedReader<R> {
    inner: R,
    position: u64,
    alignment: usize,
    buffer: Vec<u8>,
}

impl<R: Read + Seek> AlignedReader<R> {
    pub fn new(mut inner: R, alignment: usize) -> io::Result<Self> {
        if !alignment.is_power_of_two() || alignment > 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid device alignment",
            ));
        }
        let position = inner.stream_position()?;
        Ok(Self {
            inner,
            position,
            alignment,
            buffer: Vec::new(),
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl AlignedReader<File> {
    /// Keep the exact opened device alive while another reader reopens its
    /// descriptor. The clone is an identity anchor, not a concurrent cursor.
    pub(crate) fn pin_device(&self) -> io::Result<File> {
        self.inner.try_clone()
    }

    /// Anchor the selected handle and preserve the device's alignment for
    /// independently positioned directory readers.
    #[allow(dead_code)] // Used when the direct service source is connected.
    pub(crate) fn pinned_reader(&self) -> io::Result<AlignedReader<PinnedReader>> {
        AlignedReader::new(PinnedReader::new(self.pin_device()?), self.alignment)
    }
}

/// Independent logical cursors over one pinned device handle. Reads use a
/// positional syscall, so one worker cannot move another worker's cursor.
/// This anchors the index reader only; callers must separately prove that the
/// MFT reader and the mounted root refer to the same volume.
#[cfg(unix)]
#[allow(dead_code)] // The direct service source is not wired into startup yet.
#[derive(Clone)]
pub(crate) struct PinnedReader {
    file: std::sync::Arc<File>,
    position: u64,
}

#[cfg(unix)]
#[allow(dead_code)]
impl PinnedReader {
    pub(crate) fn new(file: File) -> Self {
        Self {
            file: std::sync::Arc::new(file),
            position: 0,
        }
    }
}

#[cfg(unix)]
impl Read for PinnedReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let count = self.file.read_at(output, self.position)?;
        self.position = self.position.checked_add(count as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "device position overflow")
        })?;
        Ok(count)
    }
}

#[cfg(unix)]
impl Seek for PinnedReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            // A block device's metadata length may be zero. Seek on a cloned
            // descriptor instead; positional reads never use its shared offset.
            SeekFrom::End(delta) => {
                return self
                    .file
                    .try_clone()?
                    .seek(SeekFrom::End(delta))
                    .inspect(|&position| self.position = position);
            }
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek"))?;
        self.position = position;
        Ok(position)
    }
}

impl<R: Read + Seek> Read for AlignedReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let requested = output.len().min(4 * 1024 * 1024);
        let mask = (self.alignment - 1) as u64;
        let start = self.position & !mask;
        let skip = (self.position - start) as usize;
        let needed = skip
            .checked_add(requested)
            .and_then(|n| n.checked_add(self.alignment - 1))
            .map(|n| n & !(self.alignment - 1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "device read too large"))?;
        self.buffer.resize(needed, 0);
        self.inner.seek(SeekFrom::Start(start))?;
        let mut count = 0;
        while count <= skip && count < self.buffer.len() {
            match self.inner.read(&mut self.buffer[count..]) {
                Ok(0) => break,
                Ok(read) => count += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let copied = count.saturating_sub(skip).min(requested);
        output[..copied].copy_from_slice(&self.buffer[skip..skip + copied]);
        self.position = self.position.checked_add(copied as u64).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "device position overflow")
        })?;
        Ok(copied)
    }
}

impl<R: Read + Seek> Seek for AlignedReader<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => position,
            SeekFrom::Current(delta) => self
                .position
                .checked_add_signed(delta)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid seek"))?,
            SeekFrom::End(delta) => self.inner.seek(SeekFrom::End(delta))?,
        };
        self.position = position;
        Ok(position)
    }
}

/// Open the exact volume selected by `ntfs-mft` as a read-only byte reader.
/// Errors are returned to the caller for an explicit fallback.
pub fn open(volume: &ntfs_mft::Volume) -> io::Result<AlignedReader<File>> {
    let (file, alignment) = open_platform(volume)?;
    AlignedReader::new(file, alignment)
}

/// Use parallel extent reads only when Windows positively reports no seek
/// penalty. Unknown devices retain the sequential, physical-order path.
#[cfg(windows)]
pub(super) fn has_no_seek_penalty(volume: &ntfs_mft::Volume) -> bool {
    use std::{mem::size_of, os::windows::io::AsRawHandle, ptr};
    use windows_sys::Win32::System::{
        IO::DeviceIoControl,
        Ioctl::{
            IOCTL_STORAGE_QUERY_PROPERTY, PropertyStandardQuery, STORAGE_PROPERTY_QUERY,
            StorageDeviceSeekPenaltyProperty,
        },
    };
    let Ok((file, _)) = open_platform(volume) else {
        return false;
    };
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceSeekPenaltyProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    // Use bytes instead of the FFI descriptor's bool, since a malformed driver
    // response must not create an invalid Rust bool value.
    let mut output = [0u8; 12];
    let mut returned = 0u32;
    // SAFETY: the synchronous file handle and both buffers remain valid for
    // the call; returned records the initialized portion of output.
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&query as *const STORAGE_PROPERTY_QUERY).cast(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            output.as_mut_ptr().cast(),
            output.len() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    ok != 0 && seek_penalty_reports_none(&output, returned)
}

#[cfg(windows)]
fn seek_penalty_reports_none(output: &[u8; 12], returned: u32) -> bool {
    let version = u32::from_ne_bytes(output[..4].try_into().unwrap());
    let declared = u32::from_ne_bytes(output[4..8].try_into().unwrap());
    (9..=12).contains(&returned)
        && (9..=returned).contains(&version)
        && (9..=returned).contains(&declared)
        && output[8] == 0
}

#[cfg(all(test, windows))]
#[test]
fn seek_penalty_requires_complete_known_negative_answer() {
    let mut descriptor = [0u8; 12];
    descriptor[..4].copy_from_slice(&12u32.to_ne_bytes());
    descriptor[4..8].copy_from_slice(&12u32.to_ne_bytes());
    assert!(seek_penalty_reports_none(&descriptor, 12));
    assert!(!seek_penalty_reports_none(&descriptor, 8));
    descriptor[8] = 1;
    assert!(!seek_penalty_reports_none(&descriptor, 12));
    descriptor[8] = 2;
    assert!(!seek_penalty_reports_none(&descriptor, 12));
    descriptor[8] = 0;
    descriptor[4..8].copy_from_slice(&8u32.to_ne_bytes());
    assert!(!seek_penalty_reports_none(&descriptor, 12));
    descriptor[4..8].copy_from_slice(&13u32.to_ne_bytes());
    assert!(!seek_penalty_reports_none(&descriptor, 12));
}

#[cfg(windows)]
fn open_platform(volume: &ntfs_mft::Volume) -> io::Result<(File, usize)> {
    use std::{
        ffi::OsString,
        fs::OpenOptions,
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            fs::OpenOptionsExt,
        },
        path::PathBuf,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeNameForVolumeMountPointW,
    };
    let path = if let Some(letter) = volume.drive_letter() {
        PathBuf::from(format!(r"\\.\{letter}:"))
    } else {
        let mount = volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS volume source"))?;
        let mut input: Vec<u16> = mount.as_os_str().encode_wide().collect();
        if input.last() != Some(&(b'\\' as u16)) {
            input.push(b'\\' as u16);
        }
        input.push(0);
        let mut output = vec![0u16; 32768];
        // SAFETY: input is NUL terminated and output is writable for its full length.
        if unsafe {
            GetVolumeNameForVolumeMountPointW(
                input.as_ptr(),
                output.as_mut_ptr(),
                output.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let end = output
            .iter()
            .position(|&c| c == 0)
            .ok_or_else(|| io::Error::other("invalid volume name"))?;
        let end = if output.get(end.wrapping_sub(1)) == Some(&(b'\\' as u16)) {
            end - 1
        } else {
            end
        };
        PathBuf::from(OsString::from_wide(&output[..end]))
    };
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)?;
    Ok((file, 4096))
}

#[cfg(target_os = "linux")]
fn open_platform(volume: &ntfs_mft::Volume) -> io::Result<(File, usize)> {
    use std::{
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::PathBuf,
    };
    if let Some(path) = volume.device_path() {
        return Ok((File::open(path)?, 4096));
    }
    let mount = volume
        .mount_point()
        .ok_or_else(|| io::Error::other("missing NTFS mount"))?;
    let content = std::fs::read("/proc/self/mountinfo")?;
    for line in content.split(|&c| c == b'\n') {
        let Some(split) = line.windows(3).position(|v| v == b" - ") else {
            continue;
        };
        let left: Vec<_> = line[..split].split(|&c| c == b' ').collect();
        let right: Vec<_> = line[split + 3..].split(|&c| c == b' ').collect();
        if left.len() < 5
            || right.len() < 2
            || unescape_mount(left[4])? != mount.as_os_str().as_bytes()
        {
            continue;
        }
        if !matches!(right[0], b"ntfs" | b"ntfs3" | b"fuseblk") {
            return Err(io::Error::other("mount is not NTFS"));
        }
        let source = PathBuf::from(std::ffi::OsString::from_vec(unescape_mount(right[1])?));
        if !source.is_absolute() {
            return Err(io::Error::other("NTFS mount source is not a device path"));
        }
        let identity = parse_mount_device(left[2])?;
        let file = File::open(source)?;
        verify_mount_device(&file, identity)?;
        return Ok((file, 4096));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "NTFS mount not found",
    ))
}

#[cfg(target_os = "linux")]
fn parse_mount_device(input: &[u8]) -> io::Result<(u32, u32)> {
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
fn verify_mount_device(file: &File, (major, minor): (u32, u32)) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let metadata = file.metadata()?;
    if !metadata.file_type().is_block_device()
        || libc::major(metadata.rdev()) != major
        || libc::minor(metadata.rdev()) != minor
    {
        return Err(io::Error::other(
            "opened NTFS device does not match the mounted block device",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn unescape_mount(input: &[u8]) -> io::Result<Vec<u8>> {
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

#[cfg(target_os = "macos")]
fn open_platform(volume: &ntfs_mft::Volume) -> io::Result<(File, usize)> {
    use std::{os::fd::AsRawFd, path::Path};
    // A mounted source path can be replaced after mounting. Until the native
    // mount-to-device identity can be verified, fall back rather than attribute
    // a different raw filesystem to the requested root.
    let path = volume
        .device_path()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot verify the raw device backing this macOS mount",
            )
        })?
        .to_path_buf();
    let raw = if path.parent() == Some(Path::new("/dev")) {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("invalid device name"))?;
        if let Some(suffix) = name.strip_prefix("disk") {
            if !suffix
                .split('s')
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err(io::Error::other("invalid BSD disk name"));
            }
            Path::new("/dev").join(format!("r{name}"))
        } else {
            path
        }
    } else {
        path
    };
    let file = File::open(raw)?;
    if file.metadata()?.is_file() {
        return Ok((file, 1));
    }
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
    let mut alignment = 0u32;
    // SAFETY: file is open and alignment points to writable u32 storage.
    if unsafe { libc::ioctl(file.as_raw_fd(), DKIOCGETBLOCKSIZE, &mut alignment) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok((file, alignment as usize))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn open_platform(_volume: &ntfs_mft::Volume) -> io::Result<(File, usize)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "scoped raw volume reads unavailable on this host",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn pinned_readers_keep_independent_positions_after_unlink() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"0123456789").unwrap();
        let mut first = PinnedReader::new(file.reopen().unwrap());
        let mut second = first.clone();
        file.close().unwrap();
        first.seek(SeekFrom::Start(2)).unwrap();
        second.seek(SeekFrom::End(-2)).unwrap();
        let mut bytes = [0; 2];
        first.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"23");
        second.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"89");
        assert!(first.seek(SeekFrom::Current(-5)).is_err());
        assert_eq!(first.stream_position().unwrap(), 4);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn aligned_pinned_reader_keeps_the_selected_handle_and_alignment() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"0123456789abcdef").unwrap();
        let source = AlignedReader::new(file.reopen().unwrap(), 8).unwrap();
        let mut pinned = source.pinned_reader().unwrap();
        drop(source);
        file.close().unwrap();
        pinned.seek(SeekFrom::Start(3)).unwrap();
        let mut bytes = [0; 4];
        pinned.read_exact(&mut bytes).unwrap();
        assert_eq!(&bytes, b"3456");
    }
    #[test]
    fn aligned_reader_preserves_unaligned_offsets_and_end_of_file() {
        let mut reader =
            AlignedReader::new(io::Cursor::new((0..100).collect::<Vec<u8>>()), 16).unwrap();
        reader.seek(SeekFrom::Start(13)).unwrap();
        let mut data = [0; 10];
        reader.read_exact(&mut data).unwrap();
        assert_eq!(data, [13, 14, 15, 16, 17, 18, 19, 20, 21, 22]);
        reader.seek(SeekFrom::End(-3)).unwrap();
        assert_eq!(reader.read(&mut data).unwrap(), 3);
        assert_eq!(&data[..3], &[97, 98, 99]);
    }
    #[test]
    fn aligned_reader_limits_single_read_allocation() {
        assert!(AlignedReader::new(io::Cursor::new(Vec::<u8>::new()), 0).is_err());
        assert!(AlignedReader::new(io::Cursor::new(Vec::<u8>::new()), 2 * 1024 * 1024).is_err());
        let mut reader =
            AlignedReader::new(io::Cursor::new(vec![7u8; 8 * 1024 * 1024]), 4096).unwrap();
        let mut output = vec![0; 8 * 1024 * 1024];
        assert_eq!(reader.read(&mut output).unwrap(), 4 * 1024 * 1024);
        assert!(output[..4 * 1024 * 1024].iter().all(|&byte| byte == 7));
    }

    #[test]
    fn aligned_reader_handles_short_underlying_reads() {
        struct Short(io::Cursor<Vec<u8>>);
        impl Read for Short {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let length = buffer.len().min(2);
                self.0.read(&mut buffer[..length])
            }
        }
        impl Seek for Short {
            fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
                self.0.seek(from)
            }
        }
        let mut reader = AlignedReader::new(Short(io::Cursor::new((0..30).collect())), 16).unwrap();
        reader.seek(SeekFrom::Start(13)).unwrap();
        let mut output = [0; 5];
        reader.read_exact(&mut output).unwrap();
        assert_eq!(output, [13, 14, 15, 16, 17]);
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn mount_device_validation_rejects_unverified_sources() {
        assert_eq!(parse_mount_device(b"7:2").unwrap(), (7, 2));
        assert!(parse_mount_device(b"7:2:3").is_err());
        let image = tempfile::NamedTempFile::new().unwrap();
        assert!(verify_mount_device(image.as_file(), (7, 2)).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device permission"]
    fn mounted_device_rejects_a_mismatched_identity() {
        let mount = std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap();
        let volume = ntfs_mft::Volume::from_mount_point(mount).unwrap();
        let reader = open(&volume).unwrap();
        let metadata = reader.inner.metadata().unwrap();
        use std::os::unix::fs::MetadataExt;
        let major = libc::major(metadata.rdev());
        let minor = libc::minor(metadata.rdev());
        assert!(verify_mount_device(&reader.inner, (major, minor)).is_ok());
        assert!(verify_mount_device(&reader.inner, (major, minor.wrapping_add(1))).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mount_escapes_preserve_native_bytes() {
        assert_eq!(unescape_mount(br"/a\040b\134c").unwrap(), b"/a b\\c");
        assert!(unescape_mount(br"/a\400").is_err());
    }
}
