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
        })
    }
}

impl<R: Read + Seek> Read for AlignedReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let requested = output.len().min(1024 * 1024);
        let mask = (self.alignment - 1) as u64;
        let start = self.position & !mask;
        let skip = (self.position - start) as usize;
        let needed = skip
            .checked_add(requested)
            .and_then(|n| n.checked_add(self.alignment - 1))
            .map(|n| n & !(self.alignment - 1))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "device read too large"))?;
        let mut buffer = vec![0; needed];
        self.inner.seek(SeekFrom::Start(start))?;
        let mut count = 0;
        while count <= skip && count < buffer.len() {
            match self.inner.read(&mut buffer[count..]) {
                Ok(0) => break,
                Ok(read) => count += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let copied = count.saturating_sub(skip).min(requested);
        output[..copied].copy_from_slice(&buffer[skip..skip + copied]);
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
    let device = if let Some(path) = volume.device_path() {
        path.to_path_buf()
    } else {
        let mount = volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS mount"))?;
        let content = std::fs::read("/proc/self/mountinfo")?;
        let mut found = None;
        for line in content.split(|&c| c == b'\n') {
            let Some(split) = line.windows(3).position(|v| v == b" - ") else {
                continue;
            };
            let left: Vec<_> = line[..split].split(|&c| c == b' ').collect();
            let right: Vec<_> = line[split + 3..].split(|&c| c == b' ').collect();
            if left.len() < 5 || right.len() < 2 {
                continue;
            }
            if unescape_mount(left[4])? != mount.as_os_str().as_bytes() {
                continue;
            }
            if !matches!(right[0], b"ntfs" | b"ntfs3" | b"fuseblk") {
                return Err(io::Error::other("mount is not NTFS"));
            }
            let source = PathBuf::from(std::ffi::OsString::from_vec(unescape_mount(right[1])?));
            if !source.is_absolute() {
                return Err(io::Error::other("NTFS mount source is not a device path"));
            }
            found = Some(source);
            break;
        }
        found.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "NTFS mount not found"))?
    };
    Ok((File::open(device)?, 4096))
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
    use std::{
        ffi::{CString, OsString},
        mem::MaybeUninit,
        os::{
            fd::AsRawFd,
            unix::ffi::{OsStrExt, OsStringExt},
        },
        path::{Path, PathBuf},
    };
    let path = if let Some(path) = volume.device_path() {
        path.to_path_buf()
    } else {
        let mount = volume
            .mount_point()
            .ok_or_else(|| io::Error::other("missing NTFS mount"))?;
        let input = CString::new(mount.as_os_str().as_bytes()).map_err(io::Error::other)?;
        let mut info = MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: input is NUL terminated and info is writable statfs storage.
        if unsafe { libc::statfs(input.as_ptr(), info.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful statfs initialized the structure.
        let info = unsafe { info.assume_init() };
        let field = |value: &[libc::c_char]| -> io::Result<OsString> {
            let end = value
                .iter()
                .position(|&c| c == 0)
                .ok_or_else(|| io::Error::other("invalid mount field"))?;
            Ok(OsString::from_vec(
                value[..end].iter().map(|&c| c as u8).collect(),
            ))
        };
        if PathBuf::from(field(&info.f_mntonname)?) != mount || field(&info.f_fstypename)? != "ntfs"
        {
            return Err(io::Error::other("mount is not the selected NTFS volume"));
        }
        PathBuf::from(field(&info.f_mntfromname)?)
    };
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
            AlignedReader::new(io::Cursor::new(vec![7u8; 2 * 1024 * 1024]), 4096).unwrap();
        let mut output = vec![0; 2 * 1024 * 1024];
        assert_eq!(reader.read(&mut output).unwrap(), 1024 * 1024);
        assert!(output[..1024 * 1024].iter().all(|&byte| byte == 7));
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
    fn mount_escapes_preserve_native_bytes() {
        assert_eq!(unescape_mount(br"/a\040b\134c").unwrap(), b"/a b\\c");
        assert!(unescape_mount(br"/a\400").is_err());
    }
}
