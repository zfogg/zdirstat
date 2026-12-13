//! Dust v1.2.8 scanner, extracted from
//! <https://github.com/bootandy/dust/tree/09f8f43d21d5706baa62375c966fbe33c29a38f1>.
//! Copyright 2023 Andrew Boot, Apache-2.0; see third-party/dust/LICENSE.
//! Extracted scanner definitions use `dust_` and `Dust` prefixes. The walker
//! additionally accepts an optional observation hook for zdirstat metadata.
//!
//! In a warm-cache Windows NTFS run over the 20,000-file fixture described in
//! `docs/scan-performance.md`, five interleaved samples of the extracted
//! walker had a 2.013 s median; Dust 1.2.8 had a 2.080 s median. The host was
//! heavily loaded and individual samples varied widely. The extracted probe
//! measures the walker and prints its total; Dust also runs its CLI and display.
//! This does not measure zdirstat's full snapshot and rendering path.
//! Both reported 4,084,448 apparent bytes on the fixture in that run.
//! A second interleaved five-round run measured medians of 3.201 s for the
//! copied walker probe, 4.922 s for Dust, and 6.038 s for the previous
//! zdirstat CLI. The probe was 47% faster than that CLI median, but does less
//! work: it does not build a zdirstat snapshot or render a map, and Dust's
//! Windows fast path does not collect all metadata required by zdirstat.
//! The extracted walker is exercised by `examples/dust_probe.rs` and used by
//! the local CLI through `DustSnapshotProvider`. The adapter additionally
//! collects and validates the metadata needed for accurate snapshots, and
//! falls back to the native scanner when it cannot reconcile the walk.
//! With the metadata hook and Windows directory-entry reuse, seven warm-cache
//! runs of the full local CLI had a 1.124 s median versus 1.511 s before the
//! hook, with telemetry disabled. Dust's own CLI had a 1.408 s median versus
//! 0.948 s for the updated CLI in a separate run. The workloads count directory
//! bytes differently, and host load varied; see `docs/scan-performance.md`.
//! With the local telemetry collector active, the updated CLI's median was
//! 3.378 s versus Dust's 2.069 s, so the normal command is still slower there.
//! A later loaded-host comparison after progressive-scan integration measured
//! 13.471 s versus Dust's 2.776 s; normal telemetry also made `--help` slow.
//! After fixing the default telemetry probe, three normal-parallelism samples
//! had medians of 0.660 s for zdirstat and 0.597 s for Dust, about 11% slower.
//! See the performance document for the conditions and limitations.

#[cfg(not(target_has_atomic = "64"))]
use portable_atomic::AtomicU64;
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use regex::Regex;
use rustc_hash::FxHashSet;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::AtomicU64;
use std::{
    cmp::Ordering,
    collections::HashSet,
    fs::{self, DirEntry},
    io::Error,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering as AtomicOrdering},
    },
};
const DUST_ORDERING: AtomicOrdering = AtomicOrdering::Relaxed;
static DUST_DAY_SECONDS: i64 = 24 * 60 * 60;

pub trait DustThreadSyncTrait<T> {
    fn dust_set(&self, val: T);
    fn dust_get(&self) -> T;
}

#[derive(Default)]
pub struct DustThreadStringWrapper {
    inner: RwLock<String>,
}

impl DustThreadSyncTrait<String> for DustThreadStringWrapper {
    fn dust_set(&self, val: String) {
        *self.inner.write().unwrap() = val;
    }

    fn dust_get(&self) -> String {
        (*self.inner.read().unwrap()).clone()
    }
}

/* -------------------------------------------------------------------------- */

// creating an enum this way allows to have simpler syntax compared to a Mutex or a RwLock
#[allow(non_snake_case)]
pub mod DustOperation {
    pub const INDEXING: u8 = 0;
    pub const PREPARING: u8 = 1;
}

#[derive(Default)]
pub struct DustPAtomicInfo {
    pub num_files: AtomicUsize,
    pub total_file_size: AtomicU64,
    pub state: AtomicU8,
    pub current_path: DustThreadStringWrapper,
}

impl DustPAtomicInfo {
    pub fn dust_clear_state(&self, dir: &Path) {
        self.state.store(DustOperation::INDEXING, DUST_ORDERING);
        let dir_name = dir.to_string_lossy().to_string();
        self.current_path.dust_set(dir_name);
        self.total_file_size.store(0, DUST_ORDERING);
        self.num_files.store(0, DUST_ORDERING);
    }
}

#[derive(Default)]
pub struct DustRuntimeErrors {
    pub no_permissions: HashSet<String>,
    pub file_not_found: HashSet<String>,
    pub unknown_error: HashSet<String>,
    pub interrupted_error: i32,
}

/* -------------------------------------------------------------------------- */

#[cfg(target_family = "unix")]
fn dust_get_block_size() -> u64 {
    // All os specific implementations of MetadataExt seem to define a block as 512 bytes
    // https://doc.rust-lang.org/std/os/linux/fs/trait.MetadataExt.html#tymethod.st_blocks
    512
}

type DustInodeAndDevice = (u64, u64);
type DustFileTimes = (i64, i64, i64);

/// The parsed stat fields the walker consumes.
pub type DustMetadataTuple = (u64, Option<DustInodeAndDevice>, DustFileTimes);

#[cfg(target_family = "unix")]
pub fn dust_get_metadata<P: AsRef<Path>>(
    path: P,
    use_apparent_size: bool,
    follow_links: bool,
) -> Option<DustMetadataTuple> {
    let metadata = if follow_links {
        path.as_ref().metadata()
    } else {
        path.as_ref().symlink_metadata()
    };
    match metadata {
        Ok(md) => dust_tuple_from_metadata(&md, use_apparent_size),
        Err(_e) => None,
    }
}

/// Extract the data tuple from an already-fetched `Metadata`, no syscall.
#[cfg(target_family = "unix")]
pub fn dust_tuple_from_metadata(
    md: &std::fs::Metadata,
    use_apparent_size: bool,
) -> Option<DustMetadataTuple> {
    use std::os::unix::fs::MetadataExt;
    let file_size = md.len();
    if use_apparent_size {
        Some((
            file_size,
            Some((md.ino(), md.dev())),
            (md.mtime(), md.atime(), md.ctime()),
        ))
    } else {
        // On NTFS mounts, the reported block count can be unexpectedly large.
        // To avoid overestimating disk usage, cap the allocated size to what the
        // file should occupy based on the file system I/O block size (blksize).
        // Related: https://github.com/bootandy/dust/issues/295
        let blksize = md.blksize();
        let target_size = file_size.div_ceil(blksize) * blksize;
        let reported_size = md.blocks() * dust_get_block_size();

        // File systems can pre-allocate more space for a file than what would be necessary
        let pre_allocation_buffer = blksize * 65536;
        let max_size = target_size + pre_allocation_buffer;
        let allocated_size = if reported_size > max_size {
            target_size
        } else {
            reported_size
        };
        Some((
            allocated_size,
            Some((md.ino(), md.dev())),
            (md.mtime(), md.atime(), md.ctime()),
        ))
    }
}

#[cfg(target_family = "windows")]
fn dust_filetime_to_unix_seconds(filetime: u64) -> i64 {
    const TICKS_PER_SECOND: i128 = 10_000_000;
    const UNIX_EPOCH_FILETIME: i128 = 116_444_736_000_000_000;

    ((i128::from(filetime) - UNIX_EPOCH_FILETIME).div_euclid(TICKS_PER_SECOND)) as i64
}

/// Volume serial number of `path`, following links. `dust_get_metadata` usually
/// skips opening a handle, so its tuple carries no device on Windows.
#[cfg(target_family = "windows")]
pub fn dust_get_volume_serial(path: &Path) -> Option<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    // Needed to open a handle to a directory.
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let info = winapi_util::file::information(winapi_util::Handle::from_file(file)).ok()?;
    Some(info.volume_serial_number())
}

#[cfg(target_family = "windows")]
pub fn dust_get_metadata<P: AsRef<Path>>(
    path: P,
    use_apparent_size: bool,
    follow_links: bool,
) -> Option<DustMetadataTuple> {
    // On windows opening the file to get size, file ID and volume can be very
    // expensive because 1) it causes a few system calls, and more importantly 2) it can cause
    // windows defender to scan the file.
    // Therefore we try to avoid doing that for common cases, mainly those of
    // plain files:

    // The idea is to make do with the file size that we get from the OS for
    // free as part of iterating a folder. Therefore we want to make sure that
    // it makes sense to use that free size information:

    // Volume boundaries:
    // The user can ask us not to cross volume boundaries. If the DirEntry is a
    // plain file and not a reparse point or other non-trivial stuff, we assume
    // that the file is located on the same volume as the directory that
    // contains it.

    // File ID:
    // This optimization does deprive us of access to a file ID. As a
    // workaround, we just make one up that hopefully does not collide with real
    // file IDs.
    // Hard links: Unresolved. We don't get inode/file index, so hard links
    // count once for each link. Hopefully they are not too commonly in use on
    // windows.

    // Size:
    // We assume (naively?) that for the common cases the free size info is the
    // same as one would get by doing the expensive thing. Sparse, encrypted and
    // compressed files are not included in the common cases, as one can image
    // there being more than view on their size.

    // Savings in orders of magnitude in terms of time, io and cpu have been
    // observed on hdd, windows 10, some 100Ks files taking up some hundreds of
    // GBs:
    // Consistently opening the file: 30 minutes.
    // With this optimization:         8 sec.

    use std::io;
    use winapi_util::Handle;
    fn dust_handle_from_path_limited(path: &Path) -> io::Result<Handle> {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_READ_ATTRIBUTES: u32 = 0x0080;

        // So, it seems that it does does have to be that expensive to open
        // files to get their info: Avoiding opening the file with the full
        // GENERIC_READ is key:

        // https://docs.microsoft.com/en-us/windows/win32/secauthz/generic-access-rights:
        // "For example, a Windows file object maps the GENERIC_READ bit to the
        // READ_CONTROL and SYNCHRONIZE standard access rights and to the
        // FILE_READ_DATA, FILE_READ_EA, and FILE_READ_ATTRIBUTES
        // object-specific access rights"

        // The flag FILE_READ_DATA seems to be the expensive one, so we'll avoid
        // that, and a most of the other ones. Simply because it seems that we
        // don't need them.

        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .open(path)?;
        Ok(Handle::from_file(file))
    }

    fn dust_get_metadata_expensive(
        path: &Path,
        use_apparent_size: bool,
    ) -> Option<DustMetadataTuple> {
        use winapi_util::file::information;

        let h = dust_handle_from_path_limited(path).ok()?;
        let info = information(&h).ok()?;

        if use_apparent_size {
            use filesize::PathExt;
            Some((
                path.size_on_disk().ok()?,
                Some((info.file_index(), info.volume_serial_number())),
                (
                    dust_filetime_to_unix_seconds(info.last_write_time().unwrap()),
                    dust_filetime_to_unix_seconds(info.last_access_time().unwrap()),
                    dust_filetime_to_unix_seconds(info.creation_time().unwrap()),
                ),
            ))
        } else {
            Some((
                info.file_size(),
                Some((info.file_index(), info.volume_serial_number())),
                (
                    dust_filetime_to_unix_seconds(info.last_write_time().unwrap()),
                    dust_filetime_to_unix_seconds(info.last_access_time().unwrap()),
                    dust_filetime_to_unix_seconds(info.creation_time().unwrap()),
                ),
            ))
        }
    }

    let path = path.as_ref();
    let metadata = if follow_links {
        path.metadata()
    } else {
        path.symlink_metadata()
    };
    match metadata {
        Ok(ref md) => dust_tuple_from_metadata(md, use_apparent_size)
            .or_else(|| dust_get_metadata_expensive(path, use_apparent_size)),
        _ => dust_get_metadata_expensive(path, use_apparent_size),
    }
}

/// Extract the data tuple from an already-fetched `Metadata` on Windows.
/// Returns `None` when the file needs the expensive (handle-open) path —
/// the caller must fall back. Directories and normal files always return
/// `Some` (that's the cheap branch the current code already takes).
#[cfg(target_family = "windows")]
pub fn dust_tuple_from_metadata(
    md: &std::fs::Metadata,
    use_apparent_size: bool,
) -> Option<DustMetadataTuple> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
    const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x02;
    const FILE_ATTRIBUTE_SYSTEM: u32 = 0x04;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x00000200;
    const FILE_ATTRIBUTE_PINNED: u32 = 0x00080000;
    const FILE_ATTRIBUTE_UNPINNED: u32 = 0x00100000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x00040000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x00400000;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x00001000;
    // normally FILE_ATTRIBUTE_SPARSE_FILE would be enough, however Windows sometimes likes to mask it out. see: https://stackoverflow.com/q/54560454
    const IS_PROBABLY_ONEDRIVE: u32 = FILE_ATTRIBUTE_SPARSE_FILE
        | FILE_ATTRIBUTE_PINNED
        | FILE_ATTRIBUTE_UNPINNED
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
        | FILE_ATTRIBUTE_OFFLINE;
    let attr_filtered = md.file_attributes()
        & !(FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_READONLY | FILE_ATTRIBUTE_SYSTEM);
    if ((attr_filtered & FILE_ATTRIBUTE_ARCHIVE) != 0
        || (attr_filtered & FILE_ATTRIBUTE_DIRECTORY) != 0
        || md.file_attributes() == FILE_ATTRIBUTE_NORMAL)
        && !((attr_filtered & IS_PROBABLY_ONEDRIVE != 0) && use_apparent_size)
    {
        Some((
            md.len(),
            None,
            (
                dust_filetime_to_unix_seconds(md.last_write_time()),
                dust_filetime_to_unix_seconds(md.last_access_time()),
                dust_filetime_to_unix_seconds(md.creation_time()),
            ),
        ))
    } else {
        None
    }
}

pub fn dust_is_filtered_out_due_to_regex(filter_regex: &[Regex], dir: &Path) -> bool {
    if filter_regex.is_empty() {
        false
    } else {
        filter_regex
            .iter()
            .all(|f| !f.is_match(&dir.as_os_str().to_string_lossy()))
    }
}

pub fn dust_is_filtered_out_due_to_file_time(
    filter_time: &Option<(DustOperator, i64)>,
    actual_time: i64,
) -> bool {
    match filter_time {
        None => false,
        Some((DustOperator::Equal, bound_time)) => {
            !(actual_time >= *bound_time && actual_time < *bound_time + DUST_DAY_SECONDS)
        }
        Some((DustOperator::GreaterThan, bound_time)) => actual_time < *bound_time,
        Some((DustOperator::LessThan, bound_time)) => actual_time > *bound_time,
    }
}

pub fn dust_is_filtered_out_due_to_invert_regex(filter_regex: &[Regex], dir: &Path) -> bool {
    filter_regex
        .iter()
        .any(|f| f.is_match(&dir.as_os_str().to_string_lossy()))
}

#[derive(Debug, Eq, Clone)]
pub struct DustNode {
    pub name: PathBuf,
    pub size: u64,
    pub children: Vec<DustNode>,
    pub inode_device: Option<(u64, u64)>,
    pub depth: usize,
    pub observation: Option<Box<DustObservation>>,
}

/// Additional metadata obtained by a caller while Dust visits a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DustObservation {
    pub observation: super::Observation,
    pub sparse: bool,
}

/// Optional native observation performed alongside Dust's file traversal.
pub type DustObserve<'a> = dyn Fn(&DirEntry) -> Option<DustObservation> + Send + Sync + 'a;
/// Optional notification before a discovered directory is traversed.
pub type DustObserveDirectory<'a> = dyn Fn(&DirEntry) -> bool + Send + Sync + 'a;

#[derive(Debug, PartialEq)]
pub enum DustFileTime {
    Modified,
    Accessed,
    Changed,
}

/// Build a DustNode for a directory or file.
///
/// If `cached` is `Some`, reuse the already-extracted metadata tuple to
/// avoid a stat. `dust_walk_dir` stats each directory once at entry and threads
/// the result through here via `dust_finalize_chain`. Files pass `None` since
/// `dust_process_entry` doesn't pre-stat them.
#[allow(clippy::too_many_arguments)]
pub fn dust_build_node(
    dir: PathBuf,
    children: Vec<DustNode>,
    cached: Option<DustMetadataTuple>,
    is_symlink: bool,
    is_file: bool,
    depth: usize,
    walk_data: &DustWalkData,
) -> Option<DustNode> {
    let data = match cached {
        Some(t) => t,
        None => dust_get_metadata(
            &dir,
            walk_data.use_apparent_size,
            walk_data.follow_links && is_symlink,
        )?,
    };
    Some(dust_node_from_tuple(
        dir, children, data, is_file, depth, walk_data,
    ))
}

fn dust_node_from_tuple(
    dir: PathBuf,
    children: Vec<DustNode>,
    data: DustMetadataTuple,
    is_file: bool,
    depth: usize,
    walk_data: &DustWalkData,
) -> DustNode {
    let by_filecount = walk_data.by_filecount;
    let by_filetime = &walk_data.by_filetime;
    let inode_device = data.1;

    let size = if dust_is_filtered_out_due_to_regex(walk_data.filter_regex, &dir)
        || dust_is_filtered_out_due_to_invert_regex(walk_data.invert_filter_regex, &dir)
        || by_filecount && !is_file
        || [
            (&walk_data.filter_modified_time, data.2.0),
            (&walk_data.filter_accessed_time, data.2.1),
            (&walk_data.filter_changed_time, data.2.2),
        ]
        .iter()
        .any(|(filter_time, actual_time)| {
            dust_is_filtered_out_due_to_file_time(filter_time, *actual_time)
        }) {
        0
    } else if by_filecount {
        1
    } else if by_filetime.is_some() {
        match by_filetime {
            Some(DustFileTime::Modified) => data.2.0.unsigned_abs(),
            Some(DustFileTime::Accessed) => data.2.1.unsigned_abs(),
            Some(DustFileTime::Changed) => data.2.2.unsigned_abs(),
            None => unreachable!(),
        }
    } else {
        data.0
    };

    DustNode {
        name: dir,
        size,
        children,
        inode_device,
        depth,
        observation: None,
    }
}

impl PartialEq for DustNode {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.size == other.size && self.children == other.children
    }
}

impl Ord for DustNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.size
            .cmp(&other.size)
            .then_with(|| self.name.cmp(&other.name))
            .then_with(|| self.children.cmp(&other.children))
    }
}

impl PartialOrd for DustNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug)]
pub enum DustOperator {
    Equal = 0,
    LessThan = 1,
    GreaterThan = 2,
}

pub struct DustWalkData<'a> {
    pub observe: Option<&'a DustObserve<'a>>,
    pub observe_directory: Option<&'a DustObserveDirectory<'a>>,
    /// When set, stop scheduling work; the caller must discard a cancelled walk.
    pub cancelled: Option<&'a AtomicBool>,
    pub ignore_directories: HashSet<PathBuf>,
    pub filter_regex: &'a [Regex],
    pub invert_filter_regex: &'a [Regex],
    pub allowed_filesystems: HashSet<u64>,
    pub filter_modified_time: Option<(DustOperator, i64)>,
    pub filter_accessed_time: Option<(DustOperator, i64)>,
    pub filter_changed_time: Option<(DustOperator, i64)>,
    pub use_apparent_size: bool,
    pub by_filecount: bool,
    pub by_filetime: &'a Option<DustFileTime>,
    pub ignore_hidden: bool,
    pub follow_links: bool,
    pub progress_data: Arc<DustPAtomicInfo>,
    pub errors: Arc<Mutex<DustRuntimeErrors>>,
    // True iff any of the filter-style DustWalkData fields (ignore_directories,
    // allowed_filesystems, filter_*_time, filter_regex, invert_filter_regex)
    // would do work in `dust_ignore_file`. Computed once in main.rs so the hot
    // path in `dust_process_entry` can skip the function call entirely when no
    // filter flags are set.
    pub has_any_filter: bool,
}

// Per-directory bookkeeping used during the parallel walk. Each directory gets
// one `DustPendingDir`. Subdirectory tasks hold an `Arc` back to their parent so
// they can push their finished `DustNode` into the parent's `children` and
// decrement `pending`. When `pending` reaches zero the directory is ready to
// be built and handed up to its own parent.
struct DustPendingDir {
    dir: PathBuf,
    depth: usize,
    is_symlink: bool,
    parent: Option<Arc<DustPendingDir>>,
    // Starts at 1 for the directory itself; incremented per spawned
    // subdirectory task. Each completion decrements by 1. Reaching 0
    // means this directory and all descendants are done.
    pending: AtomicUsize,
    children: Mutex<Vec<DustNode>>,
    // Cached stat for this directory, set once at `dust_walk_dir` entry and
    // consumed at `dust_finalize_chain`. Avoids a second stat per directory
    // (one for the is_dir/is_file branching, one to build the DustNode).
    // We cache the parsed `DustMetadataTuple` rather than `std::fs::Metadata`
    // Just the info we need, ~120 B/dir smaller, and `Copy`.
    // `None` means the stat failed (broken symlink, raced deletion, ...).
    cached_metadata: OnceLock<Option<DustMetadataTuple>>,
}

pub fn dust_walk_it(dirs: HashSet<PathBuf>, walk_data: &DustWalkData) -> Vec<DustNode> {
    // FxHash is substantially faster than std's default SipHash on small
    // primitive keys. DoS resistance is irrelevant here; the keys are
    // (inode, device) pairs from the filesystem, not user input.
    let mut inodes: FxHashSet<(u64, u64)> = FxHashSet::default();
    let mut top_level_nodes: Vec<DustNode> = Vec::new();

    for d in dirs {
        walk_data.progress_data.dust_clear_state(&d);

        // A root passed on the command line that *is* a symlink-to-dir gets
        // followed regardless of `follow_links`. This preserves the existing
        // behavior.
        let root_is_symlink = fs::symlink_metadata(&d)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);

        // Synthetic outer parent above the root. Lets `dust_finalize_chain` build
        // the root's DustNode via the same code path as every other directory: it
        // pushes the finished root DustNode into `outer.children`, then bubbles
        // one more time and stops at outer's `parent: None` early-return
        // before any further dust_build_node call. We drain `outer.children`
        // afterwards.
        let outer = Arc::new(DustPendingDir {
            dir: PathBuf::new(),
            depth: 0,
            is_symlink: false,
            parent: None,
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });
        let root = Arc::new(DustPendingDir {
            dir: d,
            depth: 0,
            is_symlink: root_is_symlink,
            parent: Some(outer.clone()),
            // Sentinel +1: ensures subdirectory tasks can't bubble through
            // dust_finalize_chain until the root's own scan is done.
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });

        // Single scope per root: all descendant work runs as flat tasks inside
        // it, so stack depth is O(1) regardless of tree depth.
        rayon::scope(|s| {
            s.spawn(move |s| dust_walk_dir(s, root, walk_data));
        });

        walk_data
            .progress_data
            .state
            .store(DustOperation::PREPARING, DUST_ORDERING);

        let mut outer_children = std::mem::take(&mut *outer.children.lock().unwrap());
        if let Some(node) = outer_children.pop()
            && let Some(cleaned) = dust_clean_inodes(node, &mut inodes, walk_data)
        {
            top_level_nodes.push(cleaned);
        }
    }
    top_level_nodes
}

// Remove files which have the same inode, we don't want to double count them.
fn dust_clean_inodes(
    x: DustNode,
    inodes: &mut FxHashSet<(u64, u64)>,
    walk_data: &DustWalkData,
) -> Option<DustNode> {
    if !walk_data.use_apparent_size
        && let Some(id) = x.inode_device
        && !inodes.insert(id)
    {
        return None;
    }

    // Sort Nodes so iteration order is predictable
    let mut tmp: Vec<_> = x.children;
    tmp.sort_by(dust_sort_by_inode);
    let new_children: Vec<_> = tmp
        .into_iter()
        .filter_map(|c| dust_clean_inodes(c, inodes, walk_data))
        .collect();

    let actual_size = if walk_data.by_filetime.is_some() {
        // If by_filetime is Some, directory 'size' is the maximum filetime among child files instead of disk size
        new_children
            .iter()
            .map(|c| c.size)
            .chain(std::iter::once(x.size))
            .max()
            .unwrap_or(0)
    } else {
        // If by_filetime is None, directory 'size' is the sum of disk sizes or file counts of child files
        x.size + new_children.iter().map(|c| c.size).sum::<u64>()
    };

    Some(DustNode {
        name: x.name,
        size: actual_size,
        children: new_children,
        inode_device: x.inode_device,
        depth: x.depth,
        observation: x.observation,
    })
}

fn dust_sort_by_inode(a: &DustNode, b: &DustNode) -> std::cmp::Ordering {
    // Sorting by inode is quicker than by sorting by name/size
    match (a.inode_device, b.inode_device) {
        (Some(x), Some(y)) => {
            if x.0 != y.0 {
                x.0.cmp(&y.0)
            } else if x.1 != y.1 {
                x.1.cmp(&y.1)
            } else {
                a.name.cmp(&b.name)
            }
        }
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => a.name.cmp(&b.name),
    }
}

// Check if `path` is inside ignored directory
fn dust_is_ignored_path(path: &Path, walk_data: &DustWalkData) -> bool {
    if walk_data.ignore_directories.contains(path) {
        return true;
    }

    // Entry is inside an ignored absolute path.
    // Absolute paths should be canonicalized before being added to
    // `DustWalkData.ignore_directories`. Canonicalize `path` at most once
    // (and only if there is at least one absolute ignore path), instead
    // of re-canonicalizing inside the loop per ignored entry.
    let mut absolute_entry_path: Option<PathBuf> = None;
    for ignored_path in walk_data.ignore_directories.iter() {
        if !ignored_path.is_absolute() {
            continue;
        }
        let canon = absolute_entry_path
            .get_or_insert_with(|| std::fs::canonicalize(path).unwrap_or_default());
        if canon.starts_with(ignored_path) {
            return true;
        }
    }

    false
}

// Predicate for whether `dust_ignore_file`'s filter checks would consult any
// `DustMetadataTuple` field (dev or m/a/c times). Path-only filters (regex,
// `--ignore-directory`) don't need a stat.
fn dust_filter_needs_metadata(walk_data: &DustWalkData) -> bool {
    !walk_data.allowed_filesystems.is_empty()
        || walk_data.filter_accessed_time.is_some()
        || walk_data.filter_modified_time.is_some()
        || walk_data.filter_changed_time.is_some()
}

// `metadata` is the entry's pre-fetched stat tuple (or `None` if nothing
// here would have needed it). The caller fetches it once and threads it
// through to `dust_build_node` afterwards, so we never stat the same file
// twice on a filter-active walk.
fn dust_ignore_file(
    entry: &DirEntry,
    path: &Path,
    file_type: std::fs::FileType,
    metadata: Option<&DustMetadataTuple>,
    walk_data: &DustWalkData,
) -> bool {
    // `dust_is_ignored_path` is a no-op when no ignore dirs are configured, but the
    // guard still pays off: it skips the HashSet hash+probe on every entry.
    if !walk_data.ignore_directories.is_empty() && dust_is_ignored_path(path, walk_data) {
        return true;
    }

    let is_dot_file = entry.file_name().to_str().unwrap_or("").starts_with('.');

    if !walk_data.allowed_filesystems.is_empty()
        && let Some((_size, Some((_id, dev)), _gunk)) = metadata
        && !walk_data.allowed_filesystems.contains(dev)
    {
        return true;
    }

    // The cheap Windows metadata path has no volume serial. Only a followed
    // link (symlink, junction, mounted folder) can lead to another volume, so
    // look the serial up for those.
    #[cfg(target_family = "windows")]
    if !walk_data.allowed_filesystems.is_empty()
        && walk_data.follow_links
        && file_type.is_symlink()
        && dust_get_volume_serial(path)
            .is_some_and(|dev| !walk_data.allowed_filesystems.contains(&dev))
    {
        return true;
    }

    let has_time_filter = walk_data.filter_accessed_time.is_some()
        || walk_data.filter_modified_time.is_some()
        || walk_data.filter_changed_time.is_some();

    // `file_type` from the d_type-based DirEntry::file_type already tells
    // us whether this is a regular file. For symlinks we still need one
    // `path.is_file()` syscall (metadata follows the link) to match the
    // previous behavior so do it at most once and cache it.
    let is_file_for_filter = file_type.is_file() || (file_type.is_symlink() && path.is_file());

    if has_time_filter
        && let Some((_, _, (modified_time, accessed_time, changed_time))) = metadata
        && is_file_for_filter
        && [
            (&walk_data.filter_modified_time, *modified_time),
            (&walk_data.filter_accessed_time, *accessed_time),
            (&walk_data.filter_changed_time, *changed_time),
        ]
        .iter()
        .any(|(filter_time, actual_time)| {
            dust_is_filtered_out_due_to_file_time(filter_time, *actual_time)
        })
    {
        return true;
    }

    // Keeping `walk_data.filter_regex.is_empty()` is important for performance reasons, it stops unnecessary work
    if !walk_data.filter_regex.is_empty()
        && is_file_for_filter
        && dust_is_filtered_out_due_to_regex(walk_data.filter_regex, path)
    {
        return true;
    }

    if !walk_data.invert_filter_regex.is_empty()
        && is_file_for_filter
        && dust_is_filtered_out_due_to_invert_regex(walk_data.invert_filter_regex, path)
    {
        return true;
    }

    is_dot_file && walk_data.ignore_hidden
}

fn dust_walk_dir<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: Arc<DustPendingDir>,
    walk_data: &'scope DustWalkData<'scope>,
) {
    if walk_data
        .cancelled
        .is_some_and(|flag| flag.load(AtomicOrdering::Relaxed))
    {
        dust_finalize_chain(pending, walk_data);
        return;
    }
    let md_result = if pending.is_symlink {
        fs::metadata(&pending.dir)
    } else {
        fs::symlink_metadata(&pending.dir)
    };
    let (is_dir_path, is_file_path, tuple) = match &md_result {
        Ok(m) => (
            m.is_dir(),
            m.is_file(),
            dust_tuple_from_metadata(m, walk_data.use_apparent_size),
        ),
        Err(_) => (false, false, None),
    };
    let _ = pending.cached_metadata.set(tuple);

    if is_dir_path {
        // EINTR is the only retryable error. Looping iteratively (rather than
        // recursing on retry, like the old code) keeps stack depth O(1).
        loop {
            let entries = match fs::read_dir(&pending.dir) {
                Ok(entries) => entries,
                Err(ref failed) => {
                    dust_record_error(failed, &pending.dir, walk_data);
                    if dust_is_retryable(failed) {
                        continue;
                    }
                    break;
                }
            };

            // Drain into a Vec before doing anything observable on `pending`.
            // This is the load-bearing structural choice for retry safety: if
            // we decide to retry, we throw the Vec away and re-list, with no
            // spawned subdir tasks or pushed file nodes to roll back.
            let collected: Vec<_> = entries.collect();

            // If any entry yielded a retryable error, throw the Vec away and
            // re-list. We record only that one error (which bumps the EINTR
            // counter and trips a panic threshold if retries are runaway);
            // other errors aren't recorded yet because they'll resurface on
            // retry if they're real, and recording them now would log
            // phantoms when the retry succeeds cleanly.
            if let Some(failed) = collected
                .iter()
                .filter_map(|r| r.as_ref().err())
                .find(|e| dust_is_retryable(e))
            {
                dust_record_error(failed, &pending.dir, walk_data);
                continue;
            }

            // Commit point: from here on we mutate `pending`. File nodes
            // are accumulated thread-locally by rayon's collect (no lock
            // contention in the hot loop) and merged with one extend.
            // Subdirs spawn from inside dust_process_entry and bubble their own
            // DustNode in via dust_finalize_chain later; those still take the lock,
            // but at most once per subdir.
            //
            // Pre-reserve children capacity to `collected.len()` (an upper
            // bound: every entry contributes at most one child DustNode, either
            // as a file via the extend below or as a subdir via bubble-up
            // in dust_finalize_chain).
            {
                let mut children = pending.children.lock().unwrap();
                children.reserve(collected.len());
            }

            let file_nodes: Vec<DustNode> = collected
                .into_par_iter()
                .filter_map(|r| match r {
                    Ok(entry) => dust_process_entry(scope, &pending, &entry, walk_data),
                    Err(failed) => {
                        dust_record_error(&failed, &pending.dir, walk_data);
                        None
                    }
                })
                .collect();

            if !file_nodes.is_empty() {
                pending.children.lock().unwrap().extend(file_nodes);
            }
            break;
        }
    } else if !is_file_path {
        let mut editable_error = walk_data.errors.lock().unwrap();
        let bad_file = pending.dir.as_os_str().to_string_lossy().into();
        editable_error.file_not_found.insert(bad_file);
    }

    dust_finalize_chain(pending, walk_data);
}

// Returns the file's DustNode when the entry is a file (so the caller can
// gather it via rayon's collect). Returns None for ignored entries and
// for subdirectories. Subdirs spawn a walk task and contribute their
// DustNode later via dust_finalize_chain instead.
fn dust_process_entry<'scope>(
    scope: &rayon::Scope<'scope>,
    pending: &Arc<DustPendingDir>,
    entry: &DirEntry,
    walk_data: &'scope DustWalkData<'scope>,
) -> Option<DustNode> {
    if walk_data
        .cancelled
        .is_some_and(|flag| flag.load(AtomicOrdering::Relaxed))
    {
        return None;
    }
    // Compute path + file_type once per entry and thread them through.
    // `entry.path()` allocates a PathBuf; `entry.file_type()` can require a
    // stat on filesystems without d_type support. Previously each was called
    // up to 3 times per entry.
    let path = entry.path();
    let file_type = entry.file_type().ok()?;
    // Fetch metadata at most once per entry. Without filters, the
    // per-file stat lives inside `dust_build_node` as before. With filters,
    // we used to stat twice — once in `dust_ignore_file` for the filter
    // check, once in `dust_build_node` to actually build the DustNode. Now we
    // fetch once and thread the tuple through.
    //
    // Use the user's `use_apparent_size` flag at fetch time so the
    // tuple is already in the form `dust_build_node` wants. `dust_ignore_file`
    // discards the size field, so this is harmless for the filter
    // logic but means the tuple can be reused unchanged below.
    let mut prefetched: Option<DustMetadataTuple> = None;
    // Fast path: no filters means `dust_ignore_file` has nothing to do. On a
    // default walk this avoids a function call, a HashSet probe, and an
    // OsString allocation for `file_name` per entry. We still need to honour
    // `ignore_hidden` separately when no other filters are set.
    if walk_data.has_any_filter {
        if dust_filter_needs_metadata(walk_data) {
            let follow_links = walk_data.follow_links && file_type.is_symlink();
            // Windows directory enumeration already provides ordinary entry
            // metadata. Reuse it when the caller will independently verify
            // the opened file; unusual entries retain Dust's existing path.
            #[cfg(windows)]
            let cached = if walk_data.observe.is_some() && !follow_links {
                entry.metadata().ok().and_then(|metadata| {
                    dust_tuple_from_metadata(&metadata, walk_data.use_apparent_size)
                })
            } else {
                None
            };
            #[cfg(not(windows))]
            let cached = None;
            prefetched = cached
                .or_else(|| dust_get_metadata(&path, walk_data.use_apparent_size, follow_links));
        }
        if dust_ignore_file(entry, &path, file_type, prefetched.as_ref(), walk_data) {
            return None;
        }
    } else if walk_data.ignore_hidden && entry.file_name().to_str().unwrap_or("").starts_with('.') {
        return None;
    }
    let data = entry.file_type().ok()?;
    let is_symlink = data.is_symlink();

    // If the entry is a directory we'll spawn off a new task to walk it.
    if data.is_dir() || (walk_data.follow_links && is_symlink) {
        if let Some(observe) = walk_data.observe_directory
            && !observe(entry)
        {
            return None;
        }
        // Increment must happen before scope.spawn so a fast child's decrement
        // can never observe pending = 0 before this dust_walk_dir's dust_finalize_chain
        // runs. It can be Relaxed ordering because rayon's scope spawn does
        // its own fencing.
        pending.pending.fetch_add(1, AtomicOrdering::Relaxed);

        let child = Arc::new(DustPendingDir {
            dir: entry.path(),
            depth: pending.depth + 1,
            is_symlink,
            parent: Some(pending.clone()),
            pending: AtomicUsize::new(1),
            children: Mutex::new(Vec::new()),
            cached_metadata: OnceLock::new(),
        });
        scope.spawn(move |s| dust_walk_dir(s, child, walk_data));
        return None;
    }

    // Under `-f` / `--filecount` without metadata-needing filters,
    // the file's `DustMetadataTuple` is mostly thrown away, so we create
    // a fake `DustMetadataTuple` to avoid the syscall.
    //
    // `dust_node_from_tuple` sets size to 1 unconditionally and the time
    // fields are only consulted when `-M` / `-A` / `-y` are active.
    // The only field actually consumed downstream is `inode_device`
    // for `dust_clean_inodes` dedup, and both halves are available
    // without a syscall:
    //
    //   * `inode` comes from `getdents64`'s `d_ino` (already returned
    //     from the `read_dir` that gave us this entry; surfaced via
    //     `DirEntry::ino()` on unix). On Linux's getdents64, d_ino
    //     matches statx's stx_ino — confirmed by the kernel's filldir
    //     callback, which copies the inode straight from the dentry.
    //
    //   * `dev` is the parent directory's dev. Cross-mount transitions
    //     can only happen at directory boundaries, and each such
    //     boundary is a fresh `dust_walk_dir` invocation that re-stats the
    //     mount point — so within a single dir's child list, every
    //     non-directory entry shares its dev with the parent.
    //
    // Synthesise the tuple instead of statting. Gated three ways:
    // (a) prefetched is None — no filter wanted metadata. This
    //     transitively guarantees no time filter (`-M` / `-A` / `-y`)
    //     is set, because `dust_filter_needs_metadata()` returns true under
    //     any of those. With no time filter, the synthesised `times=0`
    //     are inert downstream: `dust_is_filtered_out_due_to_file_time(&None,
    //     _)` short-circuits to false in `dust_node_from_tuple`.
    // (b) `-f` is on — otherwise size/times do matter for display.
    // (c) `-L` is off — under follow_links, a symlink-to-file would
    //     have been dedup'd against its target via stat-follow; d_ino
    //     gives the symlink's own inode, a different key. Falling back
    //     to the stat path under `-L` preserves previous behavior.
    // Unix-gated: on Windows there's no cheap `d_ino`-equivalent in
    // `DirEntry`, so the existing stat path keeps running there.
    #[cfg(target_family = "unix")]
    if prefetched.is_none() && walk_data.by_filecount && !walk_data.follow_links {
        use std::os::unix::fs::DirEntryExt;
        let parent_dev = pending
            .cached_metadata
            .get()
            .copied()
            .flatten()
            .and_then(|t| t.1.map(|(_, dev)| dev))
            .unwrap_or(0);
        prefetched = Some((0, Some((entry.ino(), parent_dev)), (0, 0, 0)));
    }

    let mut node = dust_build_node(
        entry.path(),
        vec![],
        prefetched,
        is_symlink,
        data.is_file(),
        pending.depth,
        walk_data,
    );
    if let (Some(node), Some(observe)) = (&mut node, walk_data.observe)
        && data.is_file()
    {
        node.observation = observe(entry).map(Box::new);
    }

    let prog_data = &walk_data.progress_data;
    prog_data.num_files.fetch_add(1, DUST_ORDERING);
    if let Some(ref n) = node {
        prog_data.total_file_size.fetch_add(n.size, DUST_ORDERING);
    }
    node
}

// Iteratively bubbles completions up the parent chain, taking exactly one
// lock per directory along the way.
//
// Each iteration "completes" `pending`. We carry `node_to_push` between
// iterations: it holds the previous level's built DustNode so we can push it
// into `pending.children` in the same critical section as our own
// decrement. That collapses what would otherwise be three separate locks
// per directory (push from child, decrement, take children) into one.
//
// Termination paths:
//   1. pending stays > 0 after decrement: not the last completer. Return
//      with the prior level's DustNode already pushed into our children.
//   2. pending hits 0 and parent is None: this is the synthetic outer
//      created in `dust_walk_it`. Its `children` now holds the finished root
//      DustNode; `dust_walk_it` drains it after `rayon::scope` returns.
fn dust_finalize_chain(mut pending: Arc<DustPendingDir>, walk_data: &DustWalkData) {
    let mut node_to_push: Option<DustNode> = None;
    loop {
        // Single critical section per directory: push the prior level's
        // DustNode, decrement (atomically, since `pending` is a separate
        // primitive from the children Vec), and (if we're the last
        // completer) take our children so we can build our own DustNode
        // outside the lock.
        //
        // The fetch_sub runs while holding the children mutex. That's not
        // required for the atomic itself, but it lets the "am I last?"
        // check and the subsequent `take` happen back-to-back without
        // re-locking, and it serializes against any concurrent push from
        // a sibling task that hasn't yet decremented.
        let (parent, children) = {
            let mut children_guard = pending.children.lock().unwrap();
            if let Some(n) = node_to_push.take() {
                children_guard.push(n);
            }
            // Relaxed: the children mutex carries the happens-before edge
            // an Acquire fence would otherwise provide.
            if pending.pending.fetch_sub(1, AtomicOrdering::Relaxed) != 1 {
                return;
            }
            let Some(parent) = pending.parent.clone() else {
                return;
            };
            (parent, std::mem::take(&mut *children_guard))
        };
        let cached = pending.cached_metadata.get().copied().flatten();
        node_to_push = dust_build_node(
            pending.dir.clone(),
            children,
            cached,
            pending.is_symlink,
            false,
            pending.depth,
            walk_data,
        );
        pending = parent;
    }
}

fn dust_is_retryable(failed: &Error) -> bool {
    failed.kind() == std::io::ErrorKind::Interrupted
}

fn dust_record_error(failed: &Error, dir: &Path, walk_data: &DustWalkData) {
    let mut editable_error = walk_data.errors.lock().unwrap();
    match failed.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::InvalidInput => {
            editable_error
                .no_permissions
                .insert(dir.to_string_lossy().into());
        }
        std::io::ErrorKind::NotFound => {
            editable_error.file_not_found.insert(failed.to_string());
        }
        std::io::ErrorKind::Interrupted => {
            editable_error.interrupted_error += 1;
            // This does happen on some systems. It was set to 3 but sometimes dust runs would exceed this
            // However, if there is no limit this results in infinite retrys and dust never finishes
            if editable_error.interrupted_error > 999 {
                eprintln!(
                    "Too many Interrupted Errors occurred while scanning filesystem, skipping: {}",
                    dir.to_string_lossy()
                );
            }
        }
        _ => {
            editable_error.unknown_error.insert(failed.to_string());
        }
    }
}
