use std::{
    collections::HashSet,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use zdirstat::scan::dust::{DustPAtomicInfo, DustRuntimeErrors, DustWalkData, dust_walk_it};

#[test]
fn copied_walker_reports_dust_apparent_totals_and_link_paths() {
    let tree = tempfile::tempdir().unwrap();
    let directory = tree.path().join("directory");
    fs::create_dir(&directory).unwrap();
    let original = directory.join("original");
    let alias = directory.join("alias");
    fs::write(&original, b"seven!!").unwrap();
    match fs::hard_link(&original, &alias) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return,
        Err(error) => panic!("hard-link creation failed: {error}"),
    }
    let filetime = None;
    let errors = Arc::new(Mutex::new(DustRuntimeErrors::default()));
    let data = DustWalkData {
        ignore_directories: HashSet::new(),
        filter_regex: &[],
        invert_filter_regex: &[],
        allowed_filesystems: HashSet::new(),
        filter_modified_time: None,
        filter_accessed_time: None,
        filter_changed_time: None,
        use_apparent_size: true,
        by_filecount: false,
        by_filetime: &filetime,
        ignore_hidden: false,
        follow_links: false,
        progress_data: Arc::new(DustPAtomicInfo::default()),
        errors: errors.clone(),
        has_any_filter: false,
    };
    let mut nodes = dust_walk_it(HashSet::from([PathBuf::from(tree.path())]), &data);
    let root = nodes.pop().unwrap();
    let expected = fs::symlink_metadata(tree.path()).unwrap().len()
        + fs::symlink_metadata(&directory).unwrap().len()
        + 14;
    assert_eq!(root.size, expected);
    let child = root
        .children
        .iter()
        .find(|node| node.name == directory)
        .unwrap();
    assert_eq!(child.children.len(), 2);
    assert!(child.children.iter().all(|node| node.size == 7));
    assert!(errors.lock().unwrap().no_permissions.is_empty());
}
