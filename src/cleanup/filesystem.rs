use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use crate::{
    scan::observe_file,
    snapshot::{ByteSizes, Bytes, Coverage, Entry, EntryId, EntryKind, ObjectId, Snapshot},
};

use super::{CleanupMode, CleanupOutcome, CleanupRow, CleanupTarget, ReviewMetadata};

#[cfg(unix)]
#[path = "unlink_unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "unlink_windows.rs"]
mod platform;

#[derive(Debug, Clone)]
pub struct FilesystemMark {
    root: PathBuf,
    root_identity: Option<ObjectId>,
    path: PathBuf,
    object: Option<ObjectId>,
    kind: EntryKind,
    created: Option<SystemTime>,
    reasons: Vec<String>,
    selection_order: Option<usize>,
}

impl FilesystemMark {
    /// Capture a remotely indexed entry and its source root at one watermark.
    /// A mark is evidence for later resolution, not authorization to execute.
    pub fn from_indexed(root: &Entry, entry: &Entry, reasons: Vec<String>) -> Option<Self> {
        if root.kind != EntryKind::Directory
            || root.parent.is_some()
            || root.object.is_none()
            || entry.object.is_none()
            || root.id == entry.id
            || entry.path == root.path
            || !entry.path.starts_with(&root.path)
            || entry
                .path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
        {
            return None;
        }
        Some(Self {
            root: root.path.clone(),
            root_identity: root.object,
            path: entry.path.clone(),
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
            reasons,
            selection_order: None,
        })
    }

    pub(crate) fn selection_order(&self) -> Option<usize> {
        self.selection_order
    }

    pub(super) fn set_selection_order(&mut self, order: usize) {
        self.selection_order.get_or_insert(order);
    }

    pub fn from_snapshot(snapshot: &Snapshot, id: EntryId, reasons: Vec<String>) -> Option<Self> {
        let entry = snapshot.entry(id)?;
        if snapshot.archive().is_some() || entry.id == snapshot.root().id {
            return None;
        }
        Some(Self {
            root: snapshot.root().path.clone(),
            root_identity: snapshot.root().object,
            path: entry.path.clone(),
            object: entry.object,
            kind: entry.kind,
            created: entry.created_at,
            reasons,
            selection_order: None,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Indexed source identity captured with this mark, retained across views.
    pub fn source_root(&self) -> &Path {
        &self.root
    }

    pub fn source_root_identity(&self) -> Option<ObjectId> {
        self.root_identity
    }

    pub fn reasons(&self) -> &[String] {
        &self.reasons
    }

    pub(crate) fn indexed_evidence(
        &self,
        root: &Entry,
    ) -> Option<crate::index::selection::SelectionMark> {
        if self.root != root.path
            || self.root_identity.is_none()
            || self.root_identity != root.object
        {
            return None;
        }
        Some(crate::index::selection::SelectionMark {
            path: self.path.clone(),
            object: self.object,
            kind: self.kind,
            created: self.created,
        })
    }

    pub(crate) fn kind(&self) -> EntryKind {
        self.kind
    }

    /// Find the same entry in a later revision without rebinding a stale mark.
    pub fn resolve<'a>(&self, snapshot: &'a Snapshot) -> Option<&'a Entry> {
        if !self.in_scope(snapshot) {
            return None;
        }
        snapshot
            .entries()
            .find(|entry| entry.path == self.path && self.matches(entry))
    }

    fn in_scope(&self, snapshot: &Snapshot) -> bool {
        snapshot.archive().is_none()
            && self.root == snapshot.root().path
            && self.root_identity.is_some()
            && self.root_identity == snapshot.root().object
    }

    pub(crate) fn matches(&self, entry: &Entry) -> bool {
        self.kind == entry.kind
            && self.object.is_some()
            && self.object == entry.object
            && self.created == entry.created_at
    }

    pub(crate) fn matches_in(&self, snapshot: &Snapshot, entry: &Entry) -> bool {
        self.in_scope(snapshot) && self.path == entry.path && self.matches(entry)
    }

    pub(crate) fn matches_hit(&self, root: &Path, entry: &Entry) -> bool {
        root == self.root && self.path == entry.path && self.matches(entry)
    }
}

#[derive(Debug, Clone)]
struct Member {
    path: PathBuf,
    object: ObjectId,
    kind: EntryKind,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    apparent: Bytes,
    allocated: Bytes,
}

impl Member {
    fn from_entry(entry: &Entry) -> Option<Self> {
        if entry.stale || !matches!(entry.kind, EntryKind::File | EntryKind::Directory) {
            return None;
        }
        Some(Self {
            path: entry.path.clone(),
            object: entry.object?,
            kind: entry.kind,
            modified: entry.modified_at,
            created: entry.created_at,
            apparent: entry.observed_bytes.apparent,
            allocated: entry.observed_bytes.allocated,
        })
    }

    fn check(&self, mount: Mount, contents: bool) -> Result<Option<u64>, CleanupOutcome> {
        let changed =
            || CleanupOutcome::Changed(format!("identity or metadata changed at {:?}", self.path));
        if is_reparse(&self.path).map_err(|error| io_outcome(&self.path, error))? {
            return Err(changed());
        }
        let (now, _) = observe_file(&self.path).map_err(|error| io_outcome(&self.path, error))?;
        if now.object != Some(self.object)
            || now.kind != self.kind
            || now.created_at != self.created
            || (contents
                && (now.modified_at != self.modified
                    || (self.kind == EntryKind::File && now.bytes.apparent != self.apparent)))
            || mount != mount_id(&self.path).map_err(|error| io_outcome(&self.path, error))?
        {
            return Err(changed());
        }
        Ok(now.links)
    }
}

pub(super) fn verify_review_root(root: &Entry, resolved: &Path) -> Result<(), CleanupOutcome> {
    let canonical = fs::canonicalize(&root.path).map_err(|error| io_outcome(&root.path, error))?;
    if dunce::simplified(&canonical) != dunce::simplified(resolved) {
        return Err(CleanupOutcome::Changed("scan root redirected".into()));
    }
    let mount = mount_id(&root.path).map_err(|error| io_outcome(&root.path, error))?;
    let member = Member::from_entry(root)
        .ok_or_else(|| CleanupOutcome::Changed("scan root identity is unavailable".into()))?;
    member.check(mount, false)?;
    Ok(())
}

pub(super) fn verify_review_member(
    root: &Entry,
    entry: &Entry,
    contents: bool,
) -> Result<Option<u64>, CleanupOutcome> {
    let mount = mount_id(&root.path).map_err(|error| io_outcome(&root.path, error))?;
    let member = Member::from_entry(entry)
        .filter(|member| Some(member.object.volume) == root.object.map(|object| object.volume))
        .ok_or_else(|| CleanupOutcome::Changed("reviewed identity is unavailable".into()))?;
    member.check(mount, contents)
}

pub(super) fn remove_review_member(
    root: &Entry,
    resolved: &Path,
    entry: &Entry,
    ancestors: &[Entry],
) -> Result<(), CleanupOutcome> {
    verify_review_root(root, resolved)?;
    let mount = mount_id(&root.path).map_err(|error| io_outcome(&root.path, error))?;
    let mut parents = Vec::with_capacity(ancestors.len());
    for ancestor in ancestors {
        let parent = Member::from_entry(ancestor)
            .ok_or_else(|| CleanupOutcome::Changed("parent identity is unavailable".into()))?;
        parent.check(mount, false)?;
        parents.push(parent);
    }
    let member = Member::from_entry(entry)
        .ok_or_else(|| CleanupOutcome::Changed("target identity is unavailable".into()))?;
    member.check(mount, member.kind == EntryKind::File)?;
    let references: Vec<_> = parents.iter().collect();
    platform::remove(&member, &references).map_err(|error| io_outcome(&entry.path, error))
}

pub(super) fn trash_review_target(
    root: &Entry,
    resolved: &Path,
    entry: &Entry,
    ancestors: &[Entry],
) -> Result<(), CleanupOutcome> {
    verify_review_root(root, resolved)?;
    let mount = mount_id(&root.path).map_err(|error| io_outcome(&root.path, error))?;
    let mut parents = Vec::with_capacity(ancestors.len());
    for ancestor in ancestors {
        let parent = Member::from_entry(ancestor)
            .ok_or_else(|| CleanupOutcome::Changed("parent identity is unavailable".into()))?;
        parent.check(mount, false)?;
        parents.push(parent);
    }
    #[cfg(windows)]
    let _handles =
        platform::pin_ancestors(parents.iter()).map_err(|error| io_outcome(&entry.path, error))?;
    let member = Member::from_entry(entry)
        .ok_or_else(|| CleanupOutcome::Changed("target identity is unavailable".into()))?;
    member.check(mount, true)?;
    move_to_trash(dunce::simplified(&entry.path)).map_err(CleanupOutcome::Failed)
}

#[derive(Debug)]
pub(super) struct CheckedTarget {
    resolved_root: PathBuf,
    ancestors: Vec<Member>,
    // Directories sort before their descendants. The first entry is the target.
    members: Vec<Member>,
}

impl CheckedTarget {
    fn capture(
        root: &Entry,
        entry: &Entry,
        paths: &BTreeMap<&Path, &Entry>,
    ) -> Result<Self, &'static str> {
        const INVALID: &str = "target has missing identity, incomplete coverage, or links";
        let relative = entry
            .path
            .strip_prefix(&root.path)
            .map_err(|_| "outside scan root")?;
        if relative.as_os_str().is_empty()
            || !root.path.is_absolute()
            || relative
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err("target must be strictly below the scan root");
        }
        let root_object = root.object.ok_or(INVALID)?;
        let valid = |entry: &Entry| {
            Member::from_entry(entry)
                .filter(|member| member.object.volume == root_object.volume)
                .ok_or(INVALID)
        };
        let mut ancestors = Vec::new();
        for path in entry.path.ancestors().skip(1) {
            let ancestor = paths.get(path).ok_or(INVALID)?;
            if ancestor.kind != EntryKind::Directory {
                return Err(INVALID);
            }
            ancestors.push(valid(ancestor)?);
            if path == root.path {
                break;
            }
        }
        ancestors.reverse();
        let mut members = vec![valid(entry)?];
        if entry.kind == EntryKind::Directory {
            for (_, descendant) in paths
                .range::<Path, _>((
                    std::ops::Bound::Excluded(entry.path.as_path()),
                    std::ops::Bound::Unbounded,
                ))
                .take_while(|(path, _)| path.starts_with(&entry.path))
            {
                if descendant.coverage != Coverage::Complete {
                    return Err(INVALID);
                }
                members.push(valid(descendant)?);
            }
        }
        if entry.coverage != Coverage::Complete {
            return Err(INVALID);
        }
        let resolved_root =
            fs::canonicalize(&root.path).map_err(|_| "could not resolve the local scan root")?;
        Ok(Self {
            resolved_root,
            ancestors,
            members,
        })
    }

    pub(super) fn root(&self) -> &Path {
        &self.ancestors[0].path
    }

    pub(super) fn refresh_scope_matches(&self) -> bool {
        self.validate_root().is_ok()
    }

    fn validate_root(&self) -> Result<Mount, CleanupOutcome> {
        let root = self.root();
        let canonical = fs::canonicalize(root).map_err(|error| io_outcome(root, error))?;
        if dunce::simplified(&canonical) != dunce::simplified(&self.resolved_root) {
            return Err(CleanupOutcome::Changed(format!(
                "scan root redirected at {root:?}"
            )));
        }
        let mount = mount_id(root).map_err(|error| io_outcome(root, error))?;
        self.ancestors[0].check(mount, false)?;
        Ok(mount)
    }

    fn validate_ancestors(&self) -> Result<Mount, CleanupOutcome> {
        let mount = self.validate_root()?;
        for ancestor in &self.ancestors[1..] {
            ancestor.check(mount, false)?;
        }
        Ok(mount)
    }

    fn validate(&self) -> Result<(Mount, Vec<Option<u64>>), CleanupOutcome> {
        let mount = self.validate_ancestors()?;
        let reviewed_paths: HashSet<_> = self
            .members
            .iter()
            .map(|member| member.path.as_path())
            .collect();
        let mut links = Vec::with_capacity(self.members.len());
        for member in &self.members {
            links.push(member.check(mount, true)?);
            if member.kind != EntryKind::Directory {
                continue;
            }
            let path = &member.path;
            for child in fs::read_dir(path).map_err(|error| io_outcome(path, error))? {
                let child = child.map_err(|error| io_outcome(path, error))?.path();
                if !reviewed_paths.contains(child.as_path()) {
                    return Err(CleanupOutcome::Changed(format!(
                        "unreviewed member at {child:?}"
                    )));
                }
            }
        }
        Ok((mount, links))
    }

    pub(super) fn execute(&self, mode: CleanupMode) -> (CleanupOutcome, Vec<PathBuf>) {
        self.execute_with(mode, || {}, move_to_trash, platform::remove)
    }

    fn execute_with(
        &self,
        mode: CleanupMode,
        before_check: impl FnOnce(),
        trash: impl FnOnce(&Path) -> Result<(), String>,
        mut remove: impl FnMut(&Member, &[&Member]) -> io::Result<()>,
    ) -> (CleanupOutcome, Vec<PathBuf>) {
        before_check();
        let mount = match self.validate() {
            Ok((mount, _)) => mount,
            Err(outcome) => return (outcome, Vec::new()),
        };
        let target = &self.members[0];
        if mode == CleanupMode::Trash {
            #[cfg(windows)]
            let _parents = match platform::pin_ancestors(self.ancestors.iter()) {
                Ok(parents) => parents,
                Err(error) => return (io_outcome(self.root(), error), Vec::new()),
            };
            if let Err(outcome) = target.check(mount, true) {
                return (outcome, Vec::new());
            }
            // Native Trash operates on the source name and has no interface
            // for an open file handle or manifest.
            return match trash(dunce::simplified(&target.path)) {
                Ok(()) => (
                    CleanupOutcome::Trashed,
                    self.members
                        .iter()
                        .map(|member| member.path.clone())
                        .collect(),
                ),
                Err(error) => (CleanupOutcome::Failed(error), Vec::new()),
            };
        }

        // Unlink reviewed names only. remove_dir fails on a newly added
        // descendant and never turns this plan into a new recursive walk.
        let by_path: HashMap<_, _> = self
            .members
            .iter()
            .map(|member| (member.path.as_path(), member))
            .collect();
        let mut changed = Vec::new();
        for member in self.members.iter().rev() {
            let mut parents: Vec<_> = member
                .path
                .ancestors()
                .skip(1)
                .map_while(|path| by_path.get(path).copied())
                .collect();
            parents.reverse();
            let checked = self.validate_ancestors().and_then(|_| {
                for parent in &parents {
                    parent.check(mount, false)?;
                }
                member.check(mount, member.kind == EntryKind::File)
            });
            if let Err(outcome) = checked {
                return (outcome, changed);
            }
            parents.splice(0..0, self.ancestors.iter());
            if let Err(error) = remove(member, &parents) {
                return (
                    CleanupOutcome::Failed(format!("remove {:?}: {error}", member.path)),
                    changed,
                );
            }
            changed.push(member.path.clone());
        }
        (CleanupOutcome::Removed, changed)
    }
}

#[cfg(target_os = "macos")]
fn move_to_trash(path: &Path) -> Result<(), String> {
    use trash::macos::{DeleteMethod, TrashContextExtMacos};

    let parent = path.parent().ok_or("Trash requires a parent directory")?;
    let name = path.file_name().ok_or("Trash requires a filename")?;
    let resolved = fs::canonicalize(parent)
        .map_err(|error| error.to_string())?
        .join(name);
    if resolved.to_str().is_none() {
        return Err("macOS Trash backend requires a Unicode pathname".into());
    }
    let mut context = trash::TrashContext::new();
    // Finder automation prompts are unavailable in an SSH session.
    context.set_delete_method(DeleteMethod::NsFileManager);
    context.delete(resolved).map_err(|error| error.to_string())
}

#[cfg(not(target_os = "macos"))]
fn move_to_trash(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|error| error.to_string())
}

fn io_outcome(path: &Path, error: io::Error) -> CleanupOutcome {
    if error.kind() == io::ErrorKind::NotFound {
        CleanupOutcome::Gone
    } else {
        CleanupOutcome::Failed(format!("inspect {path:?}: {error}"))
    }
}

#[cfg(windows)]
pub(super) fn is_reparse(path: &Path) -> io::Result<bool> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    Ok(fs::symlink_metadata(path)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
}

#[cfg(not(windows))]
pub(super) fn is_reparse(_: &Path) -> io::Result<bool> {
    Ok(false)
}

// statx distinguishes Linux bind mounts on the same device. The native object
// volume identity independently rejects cross-device targets on all hosts.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Mount {
    #[cfg(target_os = "linux")]
    id: u64,
}

#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> io::Result<Mount> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stat = std::mem::MaybeUninit::<libc::statx>::zeroed();
    // SAFETY: path is NUL-terminated and stat points to writable storage.
    if unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_MNT_ID,
            stat.as_mut_ptr(),
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statx initialized the output on success.
    let stat = unsafe { stat.assume_init() };
    if stat.stx_mask & libc::STATX_MNT_ID == 0 {
        return Err(io::Error::other("kernel did not report the mount identity"));
    }
    Ok(Mount {
        id: stat.stx_mnt_id,
    })
}

#[cfg(not(target_os = "linux"))]
fn mount_id(_: &Path) -> io::Result<Mount> {
    Ok(Mount {})
}

#[derive(Default)]
struct Reclaim {
    allocated: Option<Bytes>,
    links: Option<u64>,
    selected: u64,
}

fn estimate(objects: impl IntoIterator<Item = Reclaim>) -> Bytes {
    let mut sum = 0u64;
    let mut incomplete = false;
    for object in objects {
        match (object.links, object.allocated) {
            (Some(links), Some(Bytes::Known(bytes))) if links == object.selected => {
                incomplete |= sum.checked_add(bytes).is_none();
                sum = sum.saturating_add(bytes);
            }
            (Some(links), _) if links > object.selected => {}
            _ => incomplete = true,
        }
    }
    if incomplete {
        Bytes::Partial(sum)
    } else {
        Bytes::Known(sum)
    }
}

pub(super) fn review(
    marks: &[FilesystemMark],
    local_snapshot: Option<&Snapshot>,
    local: bool,
) -> (Vec<CleanupRow>, Bytes) {
    let paths: BTreeMap<_, _> = local_snapshot
        .into_iter()
        .flat_map(Snapshot::entries)
        .map(|entry| (entry.path.as_path(), entry))
        .collect();
    let selected: BTreeMap<_, _> = marks
        .iter()
        .enumerate()
        .map(|(index, mark)| (mark.path(), index))
        .collect();
    let selected_order = |path: &Path| {
        path.ancestors()
            .filter_map(|path| selected.get(path).copied())
            .min()
            .unwrap_or(usize::MAX)
    };
    let mut marks: Vec<_> = marks.iter().collect();
    marks.sort_by_key(|mark| mark.path());
    let mut rows = Vec::<CleanupRow>::new();
    let mut directories = BTreeMap::<PathBuf, usize>::new();
    let mut combined = BTreeMap::<(u64, u128), Reclaim>::new();
    for mark in marks {
        let entry = paths.get(mark.path()).copied();
        let mut row = CleanupRow {
            target: CleanupTarget::Filesystem(mark.path.clone()),
            source_root: Some(mark.root.clone()),
            reasons: mark.reasons.clone(),
            members: Vec::new(),
            review_metadata: vec![ReviewMetadata {
                kind: mark.kind,
                sizes: entry.map_or(
                    ByteSizes {
                        apparent: Bytes::Unknown,
                        allocated: Bytes::Unknown,
                    },
                    |entry| entry.observed_bytes,
                ),
                modified: entry.and_then(|entry| entry.modified_at),
                created: mark.created,
                selected: selected_order(mark.path()),
            }],
            coverage: entry.map(|entry| entry.coverage),
            estimate: Bytes::Unknown,
            allocated: Bytes::Unknown,
            unselected_links: false,
            blocked: None,
            checked: None,
            docker_evidence: None,
        };
        let checked = match (local_snapshot, entry) {
            (None, _) => Err("a local scan is required to review filesystem marks"),
            (Some(snapshot), Some(entry)) if mark.in_scope(snapshot) && mark.matches(entry) => {
                CheckedTarget::capture(snapshot.root(), entry, &paths)
            }
            _ => Err("selected path or its identity changed"),
        };
        match checked {
            Ok(checked) => {
                row.review_metadata = checked
                    .members
                    .iter()
                    .map(|member| ReviewMetadata {
                        kind: member.kind,
                        sizes: ByteSizes {
                            apparent: member.apparent,
                            allocated: member.allocated,
                        },
                        modified: member.modified,
                        created: member.created,
                        selected: selected_order(&member.path),
                    })
                    .collect();
                row.members = checked
                    .members
                    .iter()
                    .skip(1)
                    .map(|member| member.path.clone())
                    .collect();
                if let Some(parent) = mark
                    .path()
                    .ancestors()
                    .skip(1)
                    .find_map(|path| directories.get(path))
                    .map(|index| &mut rows[*index])
                {
                    for reason in &row.reasons {
                        if !parent.reasons.contains(reason) {
                            parent.reasons.push(reason.clone());
                        }
                    }
                    continue;
                }
                if !local {
                    row.blocked = Some("filesystem execution requires a local scan");
                    if checked.members[0].kind == EntryKind::Directory {
                        directories.insert(mark.path().into(), rows.len());
                    }
                    rows.push(row);
                    continue;
                }
                match checked.validate() {
                    Ok((_, links)) => {
                        let mut standalone = BTreeMap::<_, Reclaim>::new();
                        for (member, links) in checked.members.iter().zip(links) {
                            let key = (member.object.volume, member.object.file);
                            let links = if member.kind == EntryKind::Directory {
                                Some(1)
                            } else {
                                links
                            };
                            for record in [
                                standalone.entry(key).or_default(),
                                combined.entry(key).or_default(),
                            ] {
                                record.allocated = Some(member.allocated);
                                record.links = links;
                                record.selected += 1;
                            }
                        }
                        row.unselected_links = standalone.values().any(|object| {
                            object.links.is_some_and(|links| links > object.selected)
                        });
                        row.allocated = estimate(standalone.values().map(|object| Reclaim {
                            allocated: object.allocated,
                            links: Some(object.selected),
                            selected: object.selected,
                        }));
                        row.estimate = estimate(standalone.into_values());
                        if checked.members[0].kind == EntryKind::Directory {
                            directories.insert(mark.path.clone(), rows.len());
                        }
                        row.checked = Some(checked);
                    }
                    Err(_) => {
                        row.blocked = Some("target did not match the reviewed local snapshot")
                    }
                }
            }
            Err(reason) => row.blocked = Some(reason),
        }
        rows.push(row);
    }
    (rows, estimate(combined.into_values()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{scan::NativeSnapshotProvider, snapshot::LocalSnapshotProvider};

    fn group_with_manifest(root: &Path) -> CheckedTarget {
        fs::create_dir(root.join("reviewed")).unwrap();
        fs::write(root.join("reviewed/original"), "original").unwrap();
        let snapshot = NativeSnapshotProvider.open(root).unwrap();
        let group = snapshot.root().path.join("reviewed");
        let paths: BTreeMap<_, _> = snapshot
            .entries()
            .map(|entry| (entry.path.as_path(), entry))
            .collect();
        CheckedTarget::capture(snapshot.root(), paths[group.as_path()], &paths).unwrap()
    }

    #[test]
    fn final_trash_check_rejects_replacement_or_new_descendant() {
        for replace in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let group = temp.path().join("reviewed");
            let checked = group_with_manifest(temp.path());
            let (outcome, removed) = checked.execute_with(
                CleanupMode::Trash,
                || {
                    if replace {
                        fs::rename(&group, temp.path().join("original-group")).unwrap();
                        fs::create_dir(&group).unwrap();
                    }
                    fs::write(group.join("late"), "outside manifest").unwrap();
                },
                |_| panic!("Trash must not run for a changed group"),
                |_, _| panic!("permanent removal must not run"),
            );
            assert!(matches!(outcome, CleanupOutcome::Changed(_)), "{outcome:?}");
            assert!(removed.is_empty());
            assert_eq!(fs::read(group.join("late")).unwrap(), b"outside manifest");
        }
    }

    #[test]
    fn failed_trash_keeps_the_source_and_never_falls_back() {
        let temp = tempfile::tempdir().unwrap();
        let checked = group_with_manifest(temp.path());
        let (outcome, removed) = checked.execute_with(
            CleanupMode::Trash,
            || {},
            |_| Err("fixture Trash unavailable".into()),
            |_, _| panic!("Trash failure must never run permanent removal"),
        );
        assert_eq!(
            outcome,
            CleanupOutcome::Failed("fixture Trash unavailable".into())
        );
        assert!(removed.is_empty());
        assert!(temp.path().join("reviewed/original").exists());
    }

    #[test]
    fn recursive_permanent_failure_returns_names_already_removed() {
        let temp = tempfile::tempdir().unwrap();
        let group = temp.path().join("reviewed");
        let checked = group_with_manifest(temp.path());
        let root = checked.root().to_owned();
        let snapshot = NativeSnapshotProvider.open(&root).unwrap();
        let entry = snapshot
            .entries()
            .find(|entry| entry.path == root.join("reviewed"))
            .unwrap();
        let mut selection = super::super::CleanupSelection::default();
        selection.flag_filesystem(
            FilesystemMark::from_snapshot(&snapshot, entry.id, Vec::new()).unwrap(),
        );
        let confirm = selection
            .plan(Some(&snapshot), CleanupMode::Permanent)
            .confirm("DELETE PERMANENTLY")
            .unwrap();
        let mut refreshed = false;
        let results = confirm.execute_with(
            &crate::docker::DockerEngine::default(),
            |scope| {
                assert_eq!(scope, root);
                assert!(!group.join("original").exists());
                assert!(group.join("late").exists());
                refreshed = true;
                Ok(())
            },
            |target, mode| {
                target.execute_with(
                    mode,
                    || {},
                    |_| panic!("permanent mode must not use Trash"),
                    |member, parents| {
                        platform::remove(member, parents)?;
                        if member.kind == EntryKind::File {
                            fs::write(group.join("late"), "outside manifest")?;
                        }
                        Ok(())
                    },
                )
            },
        );
        assert!(matches!(
            results.items[0].outcome,
            CleanupOutcome::Failed(_)
        ));
        assert_eq!(
            results.items[0].changed_paths,
            [root.join("reviewed/original")]
        );
        assert!(refreshed);
        assert_eq!(results.refresh[0].error, None);
        assert!(!group.join("original").exists());
        assert!(group.join("late").exists());
    }
}
