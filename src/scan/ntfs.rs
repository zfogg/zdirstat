//! Raw NTFS volume discovery for the MFT scanner.
//!
//! A mounted subtree must first be mapped to its actual mount root. A volume
//! open is read-only but still requires permission to read the backing device.

use std::path::Path;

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
