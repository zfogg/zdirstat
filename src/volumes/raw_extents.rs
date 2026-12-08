use std::{
    fs::{self, File, Metadata, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::Path,
};

// Linux's asm-generic ioctl encoding used by x86, ARM and RISC-V.
const FS_IOC_FIEMAP: libc::Ioctl = 0xc020_660b;
const LAST: u32 = 0x1;
const UNWRITTEN: u32 = 0x800;
const LIMIT: usize = 128;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Extent {
    logical: u64,
    physical: u64,
    length: u64,
    reserved64: [u64; 2],
    flags: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct Fiemap {
    start: u64,
    length: u64,
    flags: u32,
    mapped_extents: u32,
    extent_count: u32,
    reserved: u32,
    extents: [Extent; LIMIT],
}

pub(super) fn estimate(
    path: &Path,
    expected: &Metadata,
    allocation: u64,
) -> io::Result<Option<u64>> {
    estimate_through(path, expected, allocation, query)
}

fn estimate_through(
    path: &Path,
    expected: &Metadata,
    allocation: u64,
    query: impl FnOnce(&File) -> io::Result<Option<u64>>,
) -> io::Result<Option<u64>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let before = file.metadata()?;
    let changed = || io::Error::other("Backing file changed during extent inspection");
    if !before.is_file()
        || !same_observation(expected, &before)
        || before.blocks().checked_mul(512) != Some(allocation)
    {
        return Err(changed());
    }
    let estimate = query(&file)?;
    if !same_observation(&before, &file.metadata()?)
        || !same_observation(&before, &fs::symlink_metadata(path)?)
    {
        return Err(changed());
    }
    Ok(estimate.filter(|&total| total <= allocation))
}

fn same_observation(first: &Metadata, second: &Metadata) -> bool {
    (
        first.dev(),
        first.ino(),
        first.len(),
        first.blocks(),
        first.ctime(),
        first.ctime_nsec(),
    ) == (
        second.dev(),
        second.ino(),
        second.len(),
        second.blocks(),
        second.ctime(),
        second.ctime_nsec(),
    )
}

fn query(file: &File) -> io::Result<Option<u64>> {
    let mut map = Fiemap {
        start: 0,
        length: u64::MAX,
        flags: 0, // Query only; FIEMAP_FLAG_SYNC requests writeback.
        mapped_extents: 0,
        extent_count: LIMIT as u32,
        reserved: 0,
        extents: [Extent::default(); LIMIT],
    };
    // SAFETY: FIEMAP takes a writable header followed by extent_count records.
    if unsafe { libc::ioctl(file.as_raw_fd(), FS_IOC_FIEMAP, &mut map) } < 0 {
        let error = io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::ENOTTY | libc::EINVAL | libc::ENOSYS)
        ) {
            return Ok(None);
        }
        return Err(error);
    }
    let extents = map
        .extents
        .get(..map.mapped_extents as usize)
        .unwrap_or_default();
    Ok(upper_bound(extents))
}

fn upper_bound(extents: &[Extent]) -> Option<u64> {
    // Decline a partial map. Only ordinary unwritten extents read as zero with
    // allocated blocks. Extra flags can represent shared or special storage.
    (extents.last()?.flags & LAST != 0).then_some(())?;
    extents
        .iter()
        .filter(|extent| extent.flags & !LAST == UNWRITTEN)
        .try_fold(0u64, |total, extent| total.checked_add(extent.length))
        .filter(|&total| total > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_path_replaced_during_the_query_invalidates_the_estimate() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("image.raw");
        fs::write(&path, [0; 4096]).unwrap();
        let expected = fs::metadata(&path).unwrap();
        let error = estimate_through(&path, &expected, expected.blocks() * 512, |_| {
            fs::rename(&path, tmp.path().join("previous.raw")).unwrap();
            fs::write(&path, [0; 4096]).unwrap();
            Ok(Some(4096))
        })
        .unwrap_err();
        assert!(error.to_string().contains("Backing file changed"));
    }

    #[test]
    fn upper_bound_rejects_partial_maps_and_excludes_shared_and_written_extents() {
        let extent = |length, flags| Extent {
            length,
            flags,
            ..Extent::default()
        };
        let unwritten = extent(4096, UNWRITTEN);
        let shared = extent(8192, UNWRITTEN | 0x2000);
        let written = extent(4096, LAST);
        assert_eq!(upper_bound(&[unwritten, shared, written]), Some(4096));
        assert_eq!(upper_bound(&[unwritten, shared]), None);
        assert_eq!(upper_bound(&[written]), None);
    }
}
