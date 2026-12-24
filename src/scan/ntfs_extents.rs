//! Windows MFT reader using retrieval runs as physical ordering hints.
#![cfg(windows)]

use std::{
    fs::OpenOptions,
    io::{self, Read, Seek, SeekFrom},
    os::windows::{fs::OpenOptionsExt, io::AsRawHandle},
    ptr,
};

use windows_sys::Win32::{
    Foundation::ERROR_MORE_DATA,
    System::{IO::DeviceIoControl, Ioctl::FSCTL_GET_RETRIEVAL_POINTERS},
};

struct Run {
    start: u64,
    end: u64,
    physical: u64,
}

pub(super) struct MftExtentReader {
    logical: ntfs_mft::MftByteReader,
    runs: Vec<Run>,
    length: u64,
}

impl MftExtentReader {
    /// Record ranges ordered by their physical volume offsets. A record that
    /// crosses a run boundary belongs to the run containing its first byte.
    pub(super) fn record_ranges(&self, record_size: usize) -> Vec<std::ops::Range<u64>> {
        ordered_record_ranges(&self.runs, self.length, record_size)
    }

    pub(super) fn open(
        volume: &ntfs_mft::Volume,
        mft: &ntfs_mft::RawMft<'_>,
        serial: u64,
    ) -> io::Result<Self> {
        let letter = volume.drive_letter().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "MFT retrieval pointers need a drive letter",
            )
        })?;
        let path = format!(r"\\.\{letter}:\$MFT::$DATA");
        let file = OpenOptions::new()
            .access_mode(0x80)
            .share_mode(7)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(path)?;
        let identity = super::file_identity(&file)?
            .ok_or_else(|| io::Error::other("MFT file identity unavailable"))?;
        if identity.volume != serial || identity.file as u64 & 0x0000_ffff_ffff_ffff != 0 {
            return Err(io::Error::other("MFT retrieval pointer source changed"));
        }
        if mft.volume_serial() != serial {
            return Err(io::Error::other("MFT source volume changed"));
        }
        // Retrieval pointers are an ordering hint only. All bytes must come
        // from the pinned MFT source, even if the drive letter is remapped to
        // a different volume with the same serial while this file is opened.
        let logical = mft.byte_reader().map_err(io::Error::other)?;
        let logical_length = logical.len();
        let mut output = vec![0u64; 8192];
        let input = 0i64;
        let mut returned = 0u32;
        loop {
            let size = u32::try_from(output.len() * 8).map_err(io::Error::other)?;
            // SAFETY: both buffers are valid for the lengths supplied and the
            // synchronous handle remains live until the request completes.
            let ok = unsafe {
                DeviceIoControl(
                    file.as_raw_handle(),
                    FSCTL_GET_RETRIEVAL_POINTERS,
                    (&input as *const i64).cast(),
                    8,
                    output.as_mut_ptr().cast(),
                    size,
                    &mut returned,
                    ptr::null_mut(),
                )
            };
            if ok != 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(1 | 50 | 87)) {
                return Err(io::Error::new(io::ErrorKind::Unsupported, error));
            }
            if error.raw_os_error() != Some(ERROR_MORE_DATA as i32)
                || output.len() >= 2 * 1024 * 1024
            {
                return Err(error);
            }
            output.resize(output.len() * 2, 0);
        }
        if returned as usize > output.len() * 8 {
            return Err(io::Error::other("invalid MFT retrieval output length"));
        }
        let bytes =
            unsafe { std::slice::from_raw_parts(output.as_ptr().cast::<u8>(), returned as usize) };
        let runs = parse_runs(bytes, mft.cluster_size(), logical_length)?;
        Ok(Self {
            logical,
            runs,
            length: logical_length,
        })
    }
}

fn ordered_record_ranges(
    runs: &[Run],
    length: u64,
    record_size: usize,
) -> Vec<std::ops::Range<u64>> {
    let size = record_size as u64;
    let mut ranges: Vec<_> = runs
        .iter()
        .map(|run| {
            let count = length / size;
            let start = run.start.div_ceil(size).min(count);
            let end = run.end.div_ceil(size).min(count);
            (run.physical, start..end)
        })
        .filter(|(_, range)| range.start < range.end)
        .collect();
    ranges.sort_unstable_by_key(|(physical, _)| *physical);
    ranges.into_iter().map(|(_, range)| range).collect()
}

fn parse_runs(bytes: &[u8], cluster: u64, length: u64) -> io::Result<Vec<Run>> {
    if bytes.len() < 16 || cluster == 0 {
        return Err(io::Error::other("short MFT retrieval pointers"));
    }
    let count = u32::from_le_bytes(bytes[0..4].try_into().unwrap()) as usize;
    let starting = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if starting != 0 || count > (bytes.len() - 16) / 16 {
        return Err(io::Error::other("invalid MFT retrieval pointers"));
    }
    let mut runs = Vec::with_capacity(count);
    let mut vcn = 0u64;
    for index in 0..count {
        let at = 16 + index * 16;
        let next = i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let lcn = i64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap());
        if next <= vcn as i64 || lcn < 0 {
            return Err(io::Error::other("invalid or sparse MFT retrieval run"));
        }
        let start = vcn
            .checked_mul(cluster)
            .ok_or_else(|| io::Error::other("MFT run overflow"))?;
        let end = (next as u64)
            .checked_mul(cluster)
            .ok_or_else(|| io::Error::other("MFT run overflow"))?;
        let physical = (lcn as u64)
            .checked_mul(cluster)
            .ok_or_else(|| io::Error::other("MFT run overflow"))?;
        physical
            .checked_add(end - start)
            .ok_or_else(|| io::Error::other("MFT physical run overflow"))?;
        runs.push(Run {
            start,
            end,
            physical,
        });
        vcn = next as u64;
    }
    if runs.last().is_none_or(|run| run.end < length) {
        return Err(io::Error::other("MFT retrieval runs are incomplete"));
    }
    let mut physical: Vec<_> = runs
        .iter()
        .map(|run| (run.physical, run.physical + (run.end - run.start)))
        .collect();
    physical.sort_unstable();
    if physical.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err(io::Error::other("overlapping MFT retrieval runs"));
    }
    Ok(runs)
}

impl Read for MftExtentReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.logical.read(output)
    }
}

impl Seek for MftExtentReader {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        self.logical.seek(from)
    }
}

#[cfg(test)]
mod tests {
    use super::super::ntfs_volume;
    use super::*;

    #[test]
    fn rejects_invalid_or_incomplete_retrieval_runs() {
        let mut bytes = vec![0u8; 48];
        bytes[0..4].copy_from_slice(&2u32.to_le_bytes());
        bytes[16..24].copy_from_slice(&4i64.to_le_bytes());
        bytes[24..32].copy_from_slice(&8i64.to_le_bytes());
        bytes[32..40].copy_from_slice(&9i64.to_le_bytes());
        bytes[40..48].copy_from_slice(&20i64.to_le_bytes());
        let runs = parse_runs(&bytes, 4096, 9 * 4096).unwrap();
        assert_eq!(
            (runs[0].start, runs[0].end, runs[0].physical),
            (0, 4 * 4096, 8 * 4096)
        );
        assert_eq!(
            (runs[1].start, runs[1].end, runs[1].physical),
            (4 * 4096, 9 * 4096, 20 * 4096)
        );
        assert_eq!(
            ordered_record_ranges(&runs, 9 * 4096, 1024),
            vec![0..16, 16..36]
        );
        assert_eq!(
            ordered_record_ranges(&runs, 9 * 4096 - 1, 1024),
            vec![0..16, 16..35]
        );
        bytes[24..32].copy_from_slice(&30i64.to_le_bytes());
        let reordered = parse_runs(&bytes, 4096, 9 * 4096).unwrap();
        assert_eq!(
            ordered_record_ranges(&reordered, 9 * 4096, 1024),
            vec![16..36, 0..16]
        );
        assert!(parse_runs(&bytes[..32], 4096, 4096).is_err());
        assert!(parse_runs(&bytes, 4096, 10 * 4096).is_err());
        bytes[40..48].copy_from_slice(&(-1i64).to_le_bytes());
        assert!(parse_runs(&bytes, 4096, 4096).is_err());
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with allocated MFT records"]
    fn wrong_ordering_hints_cannot_redirect_pinned_mft_reads() {
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_fixture_image(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let logical = mft.byte_reader().unwrap();
        let length = logical.len();
        let size = mft.file_record_size() as u64;
        let midpoint = (length / size / 2) * size;
        assert!(midpoint >= size && midpoint + size <= length);
        // These deliberately false physical positions reverse the ordering
        // and point outside the image. They must never determine read bytes.
        let mut hinted = MftExtentReader {
            logical,
            runs: vec![
                Run {
                    start: 0,
                    end: midpoint,
                    physical: u64::MAX - length,
                },
                Run {
                    start: midpoint,
                    end: length,
                    physical: 0,
                },
            ],
            length,
        };
        assert_eq!(
            hinted.record_ranges(size as usize)[0].start,
            midpoint / size
        );
        let mut expected = mft.byte_reader().unwrap();
        for offset in [0, midpoint - size, midpoint, length - size] {
            hinted.seek(SeekFrom::Start(offset)).unwrap();
            expected.seek(SeekFrom::Start(offset)).unwrap();
            let mut actual = vec![0; size as usize];
            let mut reference = vec![0; size as usize];
            hinted.read_exact(&mut actual).unwrap();
            expected.read_exact(&mut reference).unwrap();
            assert_eq!(actual, reference, "mismatch at logical offset {offset}");
        }
    }

    #[test]
    #[ignore = "requires elevated access to a local NTFS test volume"]
    fn mapped_mft_bytes_match_the_logical_reader() {
        let letter = std::env::var("ZDIRSTAT_NTFS_TEST_DRIVE").unwrap_or_else(|_| "C".into());
        let volume = ntfs_mft::Volume::from_drive_letter(letter.chars().next().unwrap()).unwrap();
        let mft = volume.raw_mft().unwrap();
        let index =
            super::super::ntfs_index::DirectoryIndex::new(ntfs_volume::open(&volume).unwrap())
                .unwrap();
        let mut mapped = MftExtentReader::open(&volume, &mft, index.volume_serial()).unwrap();
        let mut logical = mft.byte_reader().unwrap();
        let mut offsets = vec![0, 4096, 4 * 1024 * 1024];
        let record_size = mft.file_record_size() as u64;
        offsets.extend(
            mapped
                .runs
                .iter()
                .skip(1)
                .map(|run| (run.start / record_size).saturating_sub(1) * record_size),
        );
        for offset in offsets {
            if offset + record_size > mapped.length {
                continue;
            }
            let mut actual = vec![0u8; record_size as usize];
            let mut expected = vec![0u8; record_size as usize];
            mapped.seek(SeekFrom::Start(offset)).unwrap();
            logical.seek(SeekFrom::Start(offset)).unwrap();
            mapped.read_exact(&mut actual).unwrap();
            logical.read_exact(&mut expected).unwrap();
            // A live record can acquire a new update-sequence marker between
            // reads without changing its content. Validate and mask that marker
            // and its sector trailers before comparing the record payload.
            for data in [&mut actual, &mut expected] {
                if &data[..4] != b"FILE" {
                    continue;
                }
                let usa = u16::from_le_bytes([data[4], data[5]]) as usize;
                let count = u16::from_le_bytes([data[6], data[7]]) as usize;
                if usa + 2 > data.len() || count != data.len() / 512 + 1 {
                    continue;
                }
                let marker = [data[usa], data[usa + 1]];
                for sector in 1..count {
                    let end = sector * 512;
                    assert_eq!(&data[end - 2..end], &marker);
                }
                data[usa..usa + 2].fill(0);
                for sector in 1..count {
                    let end = sector * 512;
                    data[end - 2..end].fill(0);
                }
            }
            assert_eq!(actual, expected, "MFT bytes differ at offset {offset}");
        }
        let root = mft.read_record(5).unwrap().unwrap();
        let mut inspector =
            super::super::ntfs::MftInspector::for_discovery(&mft, &volume, index.volume_serial())
                .unwrap();
        let observed = inspector
            .read_reference(&mft, root.file_reference.get())
            .unwrap();
        assert_eq!(observed.file_reference, root.file_reference);
        assert!(observed.is_directory);
        assert!(
            super::super::ntfs::MftInspector::for_discovery(
                &mft,
                &volume,
                index.volume_serial() ^ 1,
            )
            .is_err()
        );
    }
}
