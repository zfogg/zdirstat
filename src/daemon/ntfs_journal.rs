//! Windows NTFS USN journal watcher. Errors require a full reconciliation.
use std::{
    collections::HashMap,
    ffi::OsString,
    fmt, io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use notify::{
    Event, EventKind,
    event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
};
use ntfs_reader::{Journal, JournalOptions, Reason, Volume};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetVolumeNameForVolumeMountPointW,
    GetVolumePathNameW,
};

const MAX_RENAMES: usize = 4096;
const MAX_PAGES: usize = 4;
const MAX_BATCH_EVENTS: usize = 4096;
const MAX_BATCH_PATH_BYTES: usize = 4 * 1024 * 1024;
const OBJECT_HINT: &str = "zdirstat-usn-object-v1:";

#[derive(Debug)]
struct UnresolvedJournalEntry;

impl fmt::Display for UnresolvedJournalEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("cannot resolve journal entry")
    }
}

impl std::error::Error for UnresolvedJournalEntry {}

pub(super) fn object_hint(event: &Event) -> Option<(crate::snapshot::ObjectId, u64)> {
    let value = event.info()?.strip_prefix(OBJECT_HINT)?;
    let mut parts = value.split(':');
    let volume = u64::from_str_radix(parts.next()?, 16).ok()?;
    let file = u128::from_str_radix(parts.next()?, 16).ok()?;
    let links = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() || links < 2 {
        return None;
    }
    Some((crate::snapshot::ObjectId { volume, file }, links))
}

fn external_object_event(root: &Path, outside: &Path, volume: u64, id: u128, links: u64) -> Event {
    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
        .add_path(root.to_owned())
        .add_path(outside.to_owned())
        .set_info(&format!("{OBJECT_HINT}{volume:x}:{id:x}:{links}"))
}

pub(crate) struct JournalWatch {
    journal: Journal,
    device: PathBuf,
    mount: PathBuf,
    root: PathBuf,
    root_volume: Option<u64>,
    events: Events,
}

#[derive(Default)]
struct Events {
    old_names: HashMap<u128, PathBuf>,
}

/// All records in a poll have been read before any event is delivered. A root
/// invalidation therefore covers the whole poll, including earlier events.
struct JournalBatch<'a> {
    root: &'a Path,
    events: Vec<Event>,
    path_bytes: usize,
    invalidate_root: bool,
}

impl<'a> JournalBatch<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            events: Vec::new(),
            path_bytes: 0,
            invalidate_root: false,
        }
    }

    fn push(&mut self, event: Event) {
        if self.invalidate_root {
            return;
        }
        let root_invalidated = event.kind == EventKind::Modify(ModifyKind::Name(RenameMode::Any))
            && event.paths.len() == 1
            && event.paths[0] == self.root;
        let path_bytes = event.paths.iter().try_fold(0usize, |total, path| {
            total.checked_add(path.as_os_str().len().checked_mul(2)?)
        });
        if root_invalidated
            || self.events.len() >= MAX_BATCH_EVENTS
            || path_bytes
                .is_none_or(|bytes| bytes > MAX_BATCH_PATH_BYTES.saturating_sub(self.path_bytes))
        {
            self.events.clear();
            self.invalidate_root = true;
            return;
        }
        self.path_bytes += path_bytes.unwrap();
        self.events.push(event);
    }

    fn publish(self, mut visit: impl FnMut(Event)) -> bool {
        if self.invalidate_root {
            visit(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                    .add_path(self.root.to_owned()),
            );
        } else {
            for event in self.events {
                visit(event);
            }
        }
        self.invalidate_root
    }
}

impl Events {
    /// A single unresolvable path loses scope and rename evidence, but the
    /// journal itself remains usable. Invalidate the whole root before
    /// processing subsequent records and discard any unmatched rename halves.
    fn recover_unresolved(
        &mut self,
        root: &Path,
        error: io::Error,
        page_invalidated: &mut bool,
    ) -> io::Result<Option<Event>> {
        if !error
            .get_ref()
            .is_some_and(|source| source.is::<UnresolvedJournalEntry>())
        {
            return Err(error);
        }
        self.old_names.clear();
        // All records in a page precede this signal. The next page may
        // include later changes, so it gets its own root invalidation.
        if std::mem::replace(page_invalidated, true) {
            return Ok(None);
        }
        Ok(Some(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                .add_path(root.to_owned()),
        ))
    }

    fn outside_scope(&self, root: &Path, path: Option<&Path>, reason: Reason, id: u128) -> bool {
        path.is_some_and(|path| !path.starts_with(root))
            && !(reason.contains(Reason::RENAME_NEW_NAME) && self.old_names.contains_key(&id))
    }

    fn relevant(reason: Reason) -> bool {
        reason.bits() & !Reason::CLOSE.bits() != 0
    }

    fn outside_file_fallback(root: &Path, attributes: u32) -> Option<Event> {
        // A journal record identifies one name, not every hard link. A file
        // named outside the scope can still share an object with a path in
        // the scope, including when its data or metadata changes. Directory
        // hard links are not supported by Windows.
        (attributes & 0x10 == 0).then(|| {
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                .add_path(root.to_owned())
        })
    }

    fn may_probe_outside(reason: Reason) -> bool {
        let data = Reason::DATA_OVERWRITE
            | Reason::DATA_EXTEND
            | Reason::DATA_TRUNCATION
            | Reason::BASIC_INFO_CHANGE
            | Reason::NAMED_DATA_OVERWRITE
            | Reason::NAMED_DATA_EXTEND
            | Reason::NAMED_DATA_TRUNCATION;
        // A newly created outside file with a verified single link cannot
        // already have another name inside the watched root. Later hard-link
        // and rename records still take the conservative reconciliation path.
        let probeable = data | Reason::FILE_CREATE;
        reason.intersects(probeable) && reason.bits() & !(probeable | Reason::CLOSE).bits() == 0
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "scope, journal fields and verification are independent"
    )]
    fn translate_scoped(
        &mut self,
        root: &Path,
        reason: Reason,
        id: u128,
        attributes: u32,
        path: Option<PathBuf>,
        excluded: &impl Fn(&Path) -> bool,
        link_count: &impl Fn(&Path, u128) -> Option<(u64, u64)>,
    ) -> io::Result<Option<Event>> {
        // Keep internal database and log writes from triggering the
        // conservative outside-file reconciliation below.
        if !Self::relevant(reason) {
            return Ok(None);
        }
        if path.as_deref().is_some_and(excluded) {
            // The new name may be internal even though the old name was a
            // visible entry. Do not discard the removal from the watched root.
            if reason.contains(Reason::RENAME_NEW_NAME)
                && let Some(old) = self.old_names.remove(&id)
            {
                return Ok(Some(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(old),
                ));
            }
            return Ok(None);
        }
        if let Some(path) = path.as_deref()
            && !path.starts_with(root)
            && possibly_inside_case_insensitive(root, path)?
        {
            // Preserve scope when a journal path uses different casing. Do
            // not rewrite its spelling or assume the directory is case-insensitive.
            self.old_names.clear();
            return Ok(Some(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                    .add_path(root.to_owned()),
            ));
        }
        if self.outside_scope(root, path.as_deref(), reason, id) {
            if attributes & 0x10 == 0
                && Self::may_probe_outside(reason)
                && let Some(outside) = path.as_deref()
                && let Some((volume, links)) = link_count(outside, id)
            {
                if links == 1 {
                    return Ok(None);
                }
                if links > 1 {
                    return Ok(Some(external_object_event(
                        root, outside, volume, id, links,
                    )));
                }
            }
            return Ok(Self::outside_file_fallback(root, attributes));
        }
        self.translate(reason, id, attributes, path)
    }

    fn translate(
        &mut self,
        reason: Reason,
        id: u128,
        attributes: u32,
        path: Option<PathBuf>,
    ) -> io::Result<Option<Event>> {
        if !Self::relevant(reason) {
            return Ok(None);
        }
        let changed = Reason::DATA_OVERWRITE
            | Reason::DATA_EXTEND
            | Reason::DATA_TRUNCATION
            | Reason::BASIC_INFO_CHANGE
            | Reason::HARD_LINK_CHANGE
            | Reason::REPARSE_POINT_CHANGE
            | Reason::COMPRESSION_CHANGE
            | Reason::STREAM_CHANGE
            | Reason::NAMED_DATA_EXTEND
            | Reason::NAMED_DATA_TRUNCATION
            | Reason::NAMED_DATA_OVERWRITE;
        let relevant = Reason::FILE_DELETE
            | Reason::FILE_CREATE
            | Reason::RENAME_OLD_NAME
            | Reason::RENAME_NEW_NAME
            | changed
            | Reason::SECURITY_CHANGE
            | Reason::EA_CHANGE
            | Reason::ENCRYPTION_CHANGE
            | Reason::OBJECT_ID_CHANGE
            | Reason::INTEGRITY_CHANGE
            | Reason::INDEXABLE_CHANGE
            | Reason::DESIRED_STORAGE_CLASS_CHANGE;
        if !reason.intersects(relevant) {
            return if Self::relevant(reason) {
                Err(io::Error::other("unsupported journal change reason"))
            } else {
                Ok(None)
            };
        }
        if reason.bits() & !(relevant | Reason::CLOSE).bits() != 0 {
            return Err(io::Error::other("unsupported journal change reason"));
        }
        let path = path.ok_or_else(|| io::Error::other(UnresolvedJournalEntry))?;
        // CLOSE repeats reasons accumulated over the lifetime of a handle. A
        // rename in that summary is not another half of a rename pair. Its
        // earlier records may predate this watcher, so reconcile the root.
        if reason.contains(Reason::CLOSE)
            && reason.intersects(Reason::RENAME_OLD_NAME | Reason::RENAME_NEW_NAME)
        {
            return Ok(Some(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(path),
            ));
        }
        if reason.contains(Reason::FILE_DELETE) {
            let kind = if attributes & 0x10 != 0 {
                RemoveKind::Folder
            } else {
                RemoveKind::File
            };
            Ok(Some(Event::new(EventKind::Remove(kind)).add_path(path)))
        } else if reason.contains(Reason::RENAME_OLD_NAME)
            && reason.contains(Reason::RENAME_NEW_NAME)
        {
            Err(io::Error::other("ambiguous journal rename"))
        } else if reason.contains(Reason::RENAME_OLD_NAME) {
            if self.old_names.len() >= MAX_RENAMES {
                return Err(io::Error::other("journal rename history overflow"));
            }
            self.old_names.insert(id, path);
            Ok(None)
        } else if reason.contains(Reason::RENAME_NEW_NAME) {
            let Some(old) = self.old_names.remove(&id) else {
                // A move into the watched root can have its old name outside
                // our scope, or the old record may predate the subscription.
                // The missing side requires a root reconciliation.
                return Ok(Some(
                    Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(path),
                ));
            };
            Ok(Some(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                    .add_path(old)
                    .add_path(path),
            ))
        } else if reason.contains(Reason::FILE_CREATE) {
            let kind = if attributes & 0x10 != 0 {
                CreateKind::Folder
            } else {
                CreateKind::File
            };
            Ok(Some(Event::new(EventKind::Create(kind)).add_path(path)))
        } else if reason.intersects(Reason::HARD_LINK_CHANGE | Reason::REPARSE_POINT_CHANGE) {
            // A journal record does not enumerate every hard-link path or the
            // descendants hidden by a changed reparse point.
            Ok(Some(
                Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any))).add_path(path),
            ))
        } else {
            Ok(Some(
                Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path),
            ))
        }
    }
}

fn possibly_inside_case_insensitive(root: &Path, path: &Path) -> io::Result<bool> {
    let mut parts = dunce::simplified(path).components();
    for root_part in dunce::simplified(root).components() {
        let Some(path_part) = parts.next() else {
            return Ok(false);
        };
        let left: Vec<_> = root_part.as_os_str().encode_wide().collect();
        let right: Vec<_> = path_part.as_os_str().encode_wide().collect();
        let left_len = i32::try_from(left.len()).map_err(io::Error::other)?;
        let right_len = i32::try_from(right.len()).map_err(io::Error::other)?;
        // SAFETY: both UTF-16 slices remain valid for the supplied lengths.
        let result =
            unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        if result != CSTR_EQUAL {
            return Ok(false);
        }
    }
    Ok(true)
}

impl JournalWatch {
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        let path: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
        let mut mount = vec![0u16; 32768];
        // SAFETY: both buffers are valid and the input is NUL terminated.
        if unsafe { GetVolumePathNameW(path.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mount_end = mount
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(mount.len());
        let mount_path = match_root_spelling(
            root,
            &PathBuf::from(OsString::from_wide(&mount[..mount_end])),
        );
        let mut guid = vec![0u16; 64];
        // SAFETY: mount remains NUL terminated and guid is writable.
        if unsafe {
            GetVolumeNameForVolumeMountPointW(mount.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let end = guid
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(guid.len());
        let end = if end > 0 && guid[end - 1] == u16::from(b'\\') {
            end - 1
        } else {
            end
        };
        let device = PathBuf::from(OsString::from_wide(&guid[..end]));
        let volume = Volume::new(&device).map_err(io::Error::other)?;
        let journal = Journal::new(volume, JournalOptions::default()).map_err(io::Error::other)?;
        let root_volume = crate::scan::observe_file(root)
            .ok()
            .filter(|(_, issues)| issues.is_empty())
            .and_then(|(entry, _)| entry.object.map(|object| object.volume));
        Ok(Self {
            journal,
            device,
            mount: mount_path,
            root: root.to_owned(),
            root_volume,
            events: Events::default(),
        })
    }

    pub(super) fn verified_link_count(
        path: &Path,
        expected_id: u128,
        volume: Option<u64>,
    ) -> Option<(u64, u64)> {
        let volume = volume?;
        let file = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        let object = crate::scan::file_identity(&file).ok().flatten()?;
        if !metadata.is_file()
            || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || object.volume != volume
            || object.file != expected_id
        {
            return None;
        }
        Some((volume, u64::from(metadata.number_of_links()?)))
    }

    fn path(&self, record: &ntfs_reader::UsnRecord) -> Option<PathBuf> {
        let path = self.journal.resolve_path(record)?;
        // The crate may fall back to the file's current path after its parent
        // disappeared; a deleted or moved object can then have a different name.
        if path.file_name() != Some(record.name.as_os_str()) {
            return None;
        }
        map_volume_path(&self.device, &self.mount, &path)
    }

    /// Visits up to four pages without blocking; returns whether the journal
    /// was caught up. Unresolved changes request a rescan.
    pub(crate) fn poll(
        &mut self,
        excluded: impl Fn(&Path) -> bool,
        mut visit: impl FnMut(Event),
    ) -> io::Result<bool> {
        let mut batch = JournalBatch::new(&self.root);
        let mut caught_up = false;
        for _ in 0..MAX_PAGES {
            let page = self
                .journal
                .read_sized(64 * 1024)
                .map_err(io::Error::other)?;
            let mut page_invalidated = false;
            for record in &page.records {
                let reason = record.reason;
                if !Events::relevant(reason) {
                    continue;
                }
                let path = self.path(record);
                let resolved = path.is_some();
                if reason.contains(Reason::RENAME_NEW_NAME)
                    && !path.as_deref().is_some_and(&excluded)
                    && !self.events.outside_scope(
                        &self.root,
                        path.as_deref(),
                        reason,
                        record.file_id.as_u128(),
                    )
                {
                    // The crate matcher returns the old leaf name; our state also
                    // retains its old parent, needed for directory moves.
                    let _old_name = self.journal.match_rename(record);
                }
                let translated = self.events.translate_scoped(
                    &self.root,
                    reason,
                    record.file_id.as_u128(),
                    record.file_attributes,
                    path,
                    &excluded,
                    &|path, id| Self::verified_link_count(path, id, self.root_volume),
                );
                let event = match translated {
                    Ok(event) => event,
                    Err(error) => self.events.recover_unresolved(&self.root, error, &mut page_invalidated).inspect_err(|_| {
                        // Do not log filenames or identifiers. The reason and
                        // attributes distinguish unresolvable deletion, rename,
                        // and metadata records without weakening invalidation.
                        eprintln!(
                            "zdirstat: NTFS journal record rejected (reason={:#x}, attributes={:#x}, path_resolved={resolved})",
                            reason.bits(), record.file_attributes
                        );
                    })?,
                };
                if let Some(event) = event {
                    batch.push(event);
                }
            }
            if page.caught_up {
                caught_up = true;
                break;
            }
        }
        if batch.publish(&mut visit) {
            // A collapsed or overflowed batch cannot preserve rename pairing.
            self.events.old_names.clear();
        }
        Ok(caught_up)
    }
}

fn map_volume_path(device: &Path, mount: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(device).ok()?;
    // A GUID device is a prefix without a trailing root separator. Strip the
    // resulting RootDir before joining, or a mounted folder would be lost.
    let relative = relative.strip_prefix(Path::new(r"\")).unwrap_or(relative);
    if !relative
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(mount.join(relative))
}

fn match_root_spelling(root: &Path, mount: &Path) -> PathBuf {
    use std::path::{Component, Prefix};
    let verbatim = |path: &Path| matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_)));
    let ordinary = |path: &Path| matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_)));
    match (
        verbatim(root),
        ordinary(root),
        verbatim(mount),
        ordinary(mount),
    ) {
        (true, _, _, true) => {
            let wide: Vec<_> = OsString::from(r"\\?\")
                .encode_wide()
                .chain(mount.as_os_str().encode_wide())
                .collect();
            PathBuf::from(OsString::from_wide(&wide))
        }
        (_, true, true, _) => dunce::simplified(mount).to_owned(),
        _ => mount.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_hard_link_event_schedules_the_verified_indexed_alias() {
        use std::ops::ControlFlow;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let outside = dunce::canonicalize(temp.path()).unwrap().join("outside");
        let inside = root.join("inside");
        std::fs::write(&outside, b"data").unwrap();
        std::fs::hard_link(&outside, &inside).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit(&[scan]).unwrap().unwrap();
        let read = index.read().unwrap();
        let object = read
            .by_path(&root, &inside)
            .unwrap()
            .unwrap()
            .entry
            .object
            .unwrap();
        let event = Events::default()
            .translate_scoped(
                &root,
                Reason::DATA_OVERWRITE,
                object.file,
                0,
                Some(outside),
                &|_| false,
                &|path, id| JournalWatch::verified_link_count(path, id, Some(object.volume)),
            )
            .unwrap()
            .unwrap();
        assert_eq!(object_hint(&event), Some((object, 2)));
        let mut watch = super::super::RootWatch::new(root.clone());
        let handle = super::super::RefreshHandle::new(vec![root.clone()]).unwrap();
        watch.record(event, &handle.0, Some(&read));
        let states = handle.0.roots.lock().unwrap();
        assert_eq!(
            states[&root].pending,
            std::collections::BTreeSet::from([inside])
        );
    }

    #[test]
    fn maps_guid_paths_into_mounted_folders() {
        let device = Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}");
        let path = Path::new(r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\dir\file");
        assert_eq!(
            map_volume_path(device, Path::new(r"C:\mounted"), path),
            Some(PathBuf::from(r"C:\mounted\dir\file"))
        );
        assert_eq!(
            map_volume_path(device, Path::new(r"C:\"), path),
            Some(PathBuf::from(r"C:\dir\file"))
        );
    }

    #[test]
    fn matches_verbatim_root_spelling() {
        assert_eq!(
            match_root_spelling(Path::new(r"\\?\C:\root"), Path::new(r"C:\mount\")),
            PathBuf::from(r"\\?\C:\mount\")
        );
        assert_eq!(
            match_root_spelling(Path::new(r"C:\root"), Path::new(r"\\?\C:\mount\")),
            PathBuf::from(r"C:\mount\")
        );
    }

    #[test]
    fn delete_wins_over_create_and_rename_pairs_keep_both_paths() {
        let mut events = Events::default();
        let old = PathBuf::from(r"C:\old\file");
        let new = PathBuf::from(r"C:\new\file");
        let deleted = events
            .translate(
                Reason::FILE_CREATE | Reason::FILE_DELETE,
                1,
                0,
                Some(old.clone()),
            )
            .unwrap()
            .unwrap();
        assert!(matches!(deleted.kind, EventKind::Remove(RemoveKind::File)));
        assert!(
            events
                .translate(Reason::RENAME_OLD_NAME, 1, 0, Some(old.clone()))
                .unwrap()
                .is_none()
        );
        let moved = events
            .translate(Reason::RENAME_NEW_NAME, 1, 0, Some(new.clone()))
            .unwrap()
            .unwrap();
        assert_eq!(moved.paths, vec![old, new.clone()]);
        let unpaired = events
            .translate(
                Reason::RENAME_NEW_NAME,
                1,
                0,
                Some(PathBuf::from(r"C:\missing")),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            unpaired.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        );
        // CLOSE repeats accumulated rename flags after the pair was consumed.
        assert!(
            events
                .translate(
                    Reason::RENAME_NEW_NAME | Reason::CLOSE,
                    1,
                    0,
                    Some(new.clone())
                )
                .unwrap()
                .is_some_and(|event| matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Any))
                ))
        );
        assert!(
            events
                .translate(
                    Reason::RENAME_OLD_NAME | Reason::RENAME_NEW_NAME | Reason::CLOSE,
                    1,
                    0,
                    Some(new)
                )
                .unwrap()
                .is_some_and(|event| matches!(
                    event.kind,
                    EventKind::Modify(ModifyKind::Name(RenameMode::Any))
                ))
        );
        assert!(events.translate(Reason::DATA_EXTEND, 1, 0, None).is_err());
        assert!(
            events
                .translate(Reason::TRANSACTED_CHANGE, 1, 0, None)
                .is_err()
        );
        assert!(
            events
                .translate(Reason::CLOSE, 1, 0, None)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unrelated_renames_are_skipped_but_moves_across_the_root_are_not() {
        let root = Path::new(r"C:\watched");
        let inside = PathBuf::from(r"C:\watched\file");
        let outside = PathBuf::from(r"C:\other\file");
        let mut events = Events::default();
        assert!(events.outside_scope(root, Some(&outside), Reason::RENAME_NEW_NAME, 1));
        assert!(!events.outside_scope(root, Some(&inside), Reason::RENAME_NEW_NAME, 1));
        assert!(!events.outside_scope(root, None, Reason::RENAME_NEW_NAME, 1));
        events
            .translate(Reason::RENAME_OLD_NAME, 1, 0, Some(inside))
            .unwrap();
        assert!(!events.outside_scope(root, Some(&outside), Reason::RENAME_NEW_NAME, 1));
    }

    #[test]
    fn case_equivalent_journal_paths_reconcile_the_configured_root() {
        let root = Path::new(r"C:\Watched\Ärea");
        let changed = PathBuf::from(r"c:\watched\ärea\subdir");
        let sibling = PathBuf::from(r"C:\Watched\Ärea-other\subdir");
        let mut events = Events::default();
        let translated = events
            .translate_scoped(
                root,
                Reason::FILE_DELETE,
                7,
                0x10,
                Some(changed),
                &|_| false,
                &|_, _| None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(translated.paths, vec![root.to_path_buf()]);
        assert!(matches!(
            translated.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        ));
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::FILE_DELETE,
                    8,
                    0x10,
                    Some(sibling),
                    &|_| false,
                    &|_, _| None,
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn rename_into_excluded_path_invalidates_visible_old_name() {
        let root = Path::new(r"C:\watched");
        let old = root.join("visible");
        let internal = PathBuf::from(r"C:\state\internal");
        let excluded = |path: &Path| path.starts_with(&internal);
        let mut events = Events::default();
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::RENAME_OLD_NAME,
                    42,
                    0,
                    Some(old.clone()),
                    &excluded,
                    &|_, _| None
                )
                .unwrap()
                .is_none()
        );
        let moved = events
            .translate_scoped(
                root,
                Reason::RENAME_NEW_NAME,
                42,
                0,
                Some(internal.join("file")),
                &excluded,
                &|_, _| None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            moved.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        );
        assert_eq!(moved.paths, [old]);
        assert!(events.old_names.is_empty());
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::RENAME_NEW_NAME,
                    43,
                    0,
                    Some(internal.join("other")),
                    &excluded,
                    &|_, _| None
                )
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn journal_batch_preserves_order_or_invalidates_the_entire_poll() {
        let root = Path::new(r"C:\watched");
        let first = Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("first"));
        let second = Event::new(EventKind::Remove(RemoveKind::File)).add_path(root.join("second"));
        let mut ordered = JournalBatch::new(root);
        ordered.push(first.clone());
        ordered.push(second.clone());
        let mut published = Vec::new();
        assert!(!ordered.publish(|event| published.push(event)));
        assert_eq!(published.len(), 2);
        assert_eq!(published[0].kind, first.kind);
        assert_eq!(published[0].paths, first.paths);
        assert_eq!(published[1].kind, second.kind);
        assert_eq!(published[1].paths, second.paths);

        let mut invalidated = JournalBatch::new(root);
        invalidated.push(first);
        invalidated.push(
            Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Any)))
                .add_path(root.to_owned()),
        );
        invalidated.push(second);
        let mut published = Vec::new();
        assert!(invalidated.publish(|event| published.push(event)));
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].paths, [root.to_owned()]);
        assert_eq!(
            published[0].kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        );

        let mut overflow = JournalBatch::new(root);
        for _ in 0..=MAX_BATCH_EVENTS {
            overflow
                .push(Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("item")));
        }
        let mut published = Vec::new();
        assert!(overflow.publish(|event| published.push(event)));
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].paths, [root.to_owned()]);

        let mut path_overflow = JournalBatch::new(root);
        path_overflow.path_bytes = MAX_BATCH_PATH_BYTES - 1;
        path_overflow
            .push(Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("item")));
        let mut published = Vec::new();
        assert!(path_overflow.publish(|event| published.push(event)));
        assert_eq!(published.len(), 1);
        assert_eq!(published[0].paths, [root.to_owned()]);
    }

    #[test]
    fn unresolvable_record_invalidates_root_without_losing_the_watcher() {
        let root = Path::new(r"C:\watched");
        let mut events = Events::default();
        events.old_names.insert(42, root.join("old"));
        let error = events
            .translate_scoped(
                root,
                Reason::FILE_DELETE,
                1,
                0,
                None,
                &|_| false,
                &|_, _| None,
            )
            .unwrap_err();
        let mut page_invalidated = false;
        let event = events
            .recover_unresolved(root, error, &mut page_invalidated)
            .unwrap()
            .unwrap();
        assert_eq!(event.paths, [root.to_owned()]);
        assert_eq!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::Any))
        );
        assert!(events.old_names.is_empty());
        events.old_names.insert(43, root.join("other-old"));
        assert!(
            events
                .recover_unresolved(
                    root,
                    io::Error::other(UnresolvedJournalEntry),
                    &mut page_invalidated
                )
                .unwrap()
                .is_none()
        );
        assert!(events.old_names.is_empty());
        assert!(
            events
                .recover_unresolved(
                    root,
                    io::Error::other("journal failure"),
                    &mut page_invalidated
                )
                .is_err()
        );
        page_invalidated = false;
        assert!(
            events
                .recover_unresolved(
                    root,
                    io::Error::other(UnresolvedJournalEntry),
                    &mut page_invalidated
                )
                .unwrap()
                .is_some()
        );
        let next = events
            .translate_scoped(
                root,
                Reason::FILE_CREATE,
                2,
                0,
                Some(root.join("new")),
                &|_| false,
                &|_, _| None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(next.paths, [root.join("new")]);
    }

    #[test]
    fn outside_file_changes_reconcile_root_for_possible_hard_links() {
        let root = Path::new(r"C:\watched");
        let outside = PathBuf::from(r"C:\other\file");
        let internal = PathBuf::from(r"C:\state\index.sqlite3");
        let excluded = |path: &Path| path == internal;
        let mut events = Events::default();
        for reason in [
            Reason::FILE_CREATE,
            Reason::FILE_CREATE | Reason::DATA_EXTEND,
        ] {
            assert!(
                events
                    .translate_scoped(
                        root,
                        reason,
                        1,
                        0,
                        Some(outside.clone()),
                        &excluded,
                        &|_, _| Some((7, 1)),
                    )
                    .unwrap()
                    .is_none()
            );
            let event = events
                .translate_scoped(
                    root,
                    reason,
                    1,
                    0,
                    Some(outside.clone()),
                    &excluded,
                    &|_, _| Some((7, 2)),
                )
                .unwrap()
                .unwrap();
            assert_eq!(event.paths, [root.to_owned(), outside.clone()]);
            assert_eq!(
                object_hint(&event),
                Some((crate::snapshot::ObjectId { volume: 7, file: 1 }, 2))
            );
        }
        for reason in [
            Reason::HARD_LINK_CHANGE,
            Reason::DATA_OVERWRITE,
            Reason::FILE_DELETE,
            Reason::FILE_CREATE,
        ] {
            let fallback = events
                .translate_scoped(
                    root,
                    reason,
                    1,
                    0,
                    Some(outside.clone()),
                    &excluded,
                    &|_, _| None,
                )
                .unwrap()
                .unwrap();
            assert_eq!(fallback.paths, [root.to_owned()]);
            assert_eq!(
                fallback.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Any))
            );
        }
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::DATA_OVERWRITE,
                    1,
                    0,
                    Some(internal.clone()),
                    &excluded,
                    &|_, _| panic!("excluded paths must not be probed")
                )
                .unwrap()
                .is_none()
        );
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::BASIC_INFO_CHANGE,
                    1,
                    0x10,
                    Some(outside.clone()),
                    &excluded,
                    &|_, _| None
                )
                .unwrap()
                .is_none()
        );
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::CLOSE,
                    1,
                    0,
                    Some(outside.clone()),
                    &excluded,
                    &|_, _| None
                )
                .unwrap()
                .is_none()
        );
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::DATA_OVERWRITE,
                    1,
                    0,
                    None,
                    &excluded,
                    &|_, _| None
                )
                .is_err()
        );
        assert!(
            events
                .translate_scoped(
                    root,
                    Reason::DATA_OVERWRITE,
                    1,
                    0,
                    Some(outside.clone()),
                    &excluded,
                    &|_, _| Some((7, 1))
                )
                .unwrap()
                .is_none()
        );
        for reason in [
            Reason::HARD_LINK_CHANGE | Reason::DATA_OVERWRITE,
            Reason::HARD_LINK_CHANGE | Reason::FILE_CREATE,
        ] {
            assert!(
                events
                    .translate_scoped(
                        root,
                        reason,
                        1,
                        0,
                        Some(outside.clone()),
                        &excluded,
                        &|_, _| Some((7, 1))
                    )
                    .unwrap()
                    .is_some()
            );
        }
        let event = events
            .translate_scoped(
                root,
                Reason::DATA_OVERWRITE,
                1,
                0,
                Some(outside.clone()),
                &excluded,
                &|_, _| Some((7, 2)),
            )
            .unwrap()
            .unwrap();
        assert_eq!(event.paths, [root.to_owned(), outside]);
        assert_eq!(
            object_hint(&event),
            Some((crate::snapshot::ObjectId { volume: 7, file: 1 }, 2))
        );
    }

    #[test]
    fn single_link_probe_checks_identity_volume_and_link_count() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("file");
        std::fs::write(&path, b"data").unwrap();
        let (entry, issues) = crate::scan::observe_file(&path).unwrap();
        assert!(issues.is_empty(), "{issues:?}");
        let object = entry.object.unwrap();
        assert_eq!(
            JournalWatch::verified_link_count(&path, object.file, Some(object.volume)),
            Some((object.volume, 1))
        );
        assert_eq!(
            JournalWatch::verified_link_count(
                &path,
                object.file.wrapping_add(1),
                Some(object.volume)
            ),
            None
        );
        assert_eq!(
            JournalWatch::verified_link_count(&path, object.file, None),
            None
        );
        assert_eq!(
            JournalWatch::verified_link_count(
                &path,
                object.file,
                Some(object.volume.wrapping_add(1))
            ),
            None
        );
        std::fs::hard_link(&path, fixture.path().join("second-name")).unwrap();
        assert_eq!(
            JournalWatch::verified_link_count(&path, object.file, Some(object.volume)),
            Some((object.volume, 2))
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            JournalWatch::verified_link_count(
                &fixture.path().join("file"),
                object.file,
                Some(object.volume)
            ),
            None
        );
    }

    #[test]
    #[ignore = "requires an Administrator token and an active NTFS USN journal"]
    fn reads_live_create_rename_and_delete() {
        use std::time::{Duration, Instant};

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let mut journal = JournalWatch::open(&root).unwrap();
        let old = root.join("old.txt");
        let new = root.join("new.txt");
        let mut observed = Vec::new();
        let mut wait_for = |journal: &mut JournalWatch, predicate: &dyn Fn(&Event) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                journal
                    .poll(|_| false, |event| observed.push(event))
                    .unwrap();
                if observed.iter().any(predicate) {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "journal event did not arrive: {observed:?}"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        std::fs::write(&old, b"hello").unwrap();
        wait_for(&mut journal, &|event| {
            matches!(event.kind, EventKind::Create(_)) && event.paths.contains(&old)
        });
        std::fs::rename(&old, &new).unwrap();
        wait_for(&mut journal, &|event| {
            matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::Both))
            ) && event.paths == [old.clone(), new.clone()]
        });
        std::fs::remove_file(&new).unwrap();
        wait_for(&mut journal, &|event| {
            matches!(event.kind, EventKind::Remove(_)) && event.paths.contains(&new)
        });
    }
}
