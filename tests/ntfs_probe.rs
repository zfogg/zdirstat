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

    let volume = ntfs_mft::Volume::from_device_path(image).unwrap();
    let raw = volume.raw_mft().unwrap();
    let mut progress = Vec::new();
    let records = zdirstat::scan::ntfs::read_records(
        &raw,
        std::num::NonZeroUsize::new(2).unwrap(),
        |done, total| progress.push((done, total)),
    )
    .unwrap();
    assert!(records.entries.iter().any(|entry| {
        entry
            .links
            .iter()
            .any(|link| link.file_name.to_string_lossy() == "hello.txt")
            && entry
                .links
                .iter()
                .any(|link| link.file_name.to_string_lossy() == "hardlink.txt")
    }));
    assert!(progress.iter().all(|(done, total)| done <= total));
    let sample = records
        .entries
        .iter()
        .find(|entry| entry.is_directory && entry.file_name.to_string_lossy() == "sample")
        .unwrap();
    let paths = zdirstat::scan::ntfs::paths_under(
        &records.entries,
        sample.record_number,
        "/sample".as_ref(),
    )
    .unwrap();
    let names: Vec<_> = paths.iter().map(|entry| entry.path.as_path()).collect();
    assert!(names.contains(&std::path::Path::new("/sample/hello.txt")));
    assert!(names.contains(&std::path::Path::new("/sample/sub/hardlink.txt")));
}
