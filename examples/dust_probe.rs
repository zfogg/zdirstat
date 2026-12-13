use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
};

use zdirstat::scan::dust::{DustPAtomicInfo, DustRuntimeErrors, DustWalkData, dust_walk_it};

fn main() {
    let root = PathBuf::from(std::env::args_os().nth(1).expect("root path"));
    let by_filetime = None;
    let data = DustWalkData {
        observe: None,
        observe_directory: None,
        cancelled: None,
        ignore_directories: HashSet::new(),
        filter_regex: &[],
        invert_filter_regex: &[],
        allowed_filesystems: HashSet::new(),
        filter_modified_time: None,
        filter_accessed_time: None,
        filter_changed_time: None,
        use_apparent_size: true,
        by_filecount: false,
        by_filetime: &by_filetime,
        ignore_hidden: false,
        follow_links: false,
        progress_data: Arc::new(DustPAtomicInfo::default()),
        errors: Arc::new(Mutex::new(DustRuntimeErrors::default())),
        has_any_filter: false,
    };
    let result = dust_walk_it(HashSet::from([root]), &data);
    for node in result {
        println!("{}", node.size);
    }
}
