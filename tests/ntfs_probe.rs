#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn rejects_a_non_ntfs_image() {
    let path = tempfile::NamedTempFile::new().unwrap();
    path.as_file().set_len(1024 * 1024).unwrap();
    assert!(zdirstat::scan::ntfs::probe_device(path.path()).is_err());
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE pointing to a disposable NTFS image"]
fn reads_ntfs_image_geometry() {
    let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap();
    let geometry = zdirstat::scan::ntfs::probe_device(image.as_ref()).unwrap();
    assert!(geometry.cluster_size.is_power_of_two());
    assert!(geometry.file_record_size.is_power_of_two());
    assert!(geometry.record_capacity > 24);
}
