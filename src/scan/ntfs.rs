//! Raw NTFS volume discovery for the MFT scanner.
//!
//! A mounted subtree must first be mapped to its actual mount root. A volume
//! open is read-only but still requires permission to read the backing device.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    num::NonZeroUsize,
    path::{Component, Path, PathBuf},
};

use ntfs_mft::{RawMft, RawMftEntry, RawMftScanOptions};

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
    pub unaccounted_slots: Vec<u64>,
    /// Slots without allocation evidence; their absence cannot prove deletion.
    pub unknown_bitmap_slots: u64,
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
        if !entry.is_used || entry.base_reference().is_some() {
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
                if !seen_paths.insert(path.clone()) {
                    return Err(io::Error::other("duplicate NTFS path"));
                }
                let entry = &entries[index];
                let child = paths.len();
                paths.push(MftPath {
                    path,
                    record_index: index,
                    parent: Some(parent),
                });
                if entry.is_directory && !entry.is_reparse_point {
                    if !visited_directories.insert(entry.file_reference.get()) {
                        return Err(io::Error::other("NTFS directory cycle or alias"));
                    }
                    directories.push_back(child);
                }
            }
        }
    }
    Ok(paths)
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
    let options = RawMftScanOptions::builder()
        .start_record(0)
        .collect_dos_file_name_links(false)
        .build();
    let total = mft.record_count();
    let mut entries = Vec::new();
    mft.parallel()
        .rich()
        .workers(workers)
        .scan_options(options)
        .for_each_batch(|batch| {
            progress(batch.chunk.end_record.min(total), total);
            entries.extend(batch.entries);
        })?;

    let returned: HashSet<u64> = entries.iter().map(|entry| entry.record_number).collect();
    let mut unaccounted_slots = Vec::new();
    let mut unknown_bitmap_slots = 0;
    for number in 0..total {
        match mft.bitmap_usage(number) {
            Some(true) if !returned.contains(&number) => match mft.read_record(number) {
                Ok(Some(entry)) if entry.is_used && entry.base_reference().is_some() => {}
                _ => unaccounted_slots.push(number),
            },
            None => unknown_bitmap_slots += 1,
            _ => {}
        }
    }
    Ok(MftRecords {
        entries,
        unaccounted_slots,
        unknown_bitmap_slots,
    })
}
