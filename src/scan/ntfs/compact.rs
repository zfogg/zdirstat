//! Compact retained metadata for bulk NTFS scanning.
//!
//! The MFT parser returns a rich owned record. The scanner only needs a small
//! subset after parsing; storing that subset avoids retaining unused stream and
//! timestamp descriptions for every file on a volume.

use std::{
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use ntfs_mft::RawMftEntry;

use super::{FIRST_USER_RECORD, MftEvidence, ReadSeek, provider, record_number};
use crate::scan::Observation;
use crate::snapshot::{ByteSizes, Bytes, EntryKind, ObjectId};

const KIND_DIRECTORY: u16 = 1;
const KIND_SYMLINK: u16 = 2;
const APPARENT_KNOWN: u16 = 1 << 2;
const ALLOCATED_KNOWN: u16 = 1 << 3;
const ALLOCATED_PARTIAL: u16 = 1 << 4;
const MODIFIED_KNOWN: u16 = 1 << 5;
const CREATED_KNOWN: u16 = 1 << 6;
const DIRECTORY: u16 = 1 << 7;
const REPARSE: u16 = 1 << 8;
const HAS_DATA: u16 = 1 << 9;
const NAMES_COMPLETE: u16 = 1 << 10;
#[cfg(all(windows, test))]
const HAS_EXTENSION: u16 = 1 << 11;
#[cfg(all(windows, test))]
const VERIFY_LINK_CHUNK: usize = 16 * 1024;

fn reserve_growth<T>(items: &mut Vec<T>, additional: usize) -> io::Result<()> {
    let needed = items
        .len()
        .checked_add(additional)
        .ok_or_else(|| io::Error::other("NTFS retained-data capacity overflow"))?;
    if needed > items.capacity() {
        let capacity = items
            .capacity()
            .saturating_add(items.capacity() / 4)
            .max(needed);
        items
            .try_reserve_exact(capacity - items.len())
            .map_err(io::Error::other)?;
    }
    Ok(())
}

/// One base record, indexed independently of its hard-link names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Base {
    pub reference: u64,
    apparent: u64,
    allocated: u64,
    modified: u64,
    created: u64,
    links: u16,
    flags: u16,
}

impl Base {
    pub fn from_record(entry: &RawMftEntry, evidence: &MftEvidence) -> Self {
        let (kind, bytes, timestamps_complete) = provider::record_measurements(entry, evidence);
        let mut flags = match kind {
            EntryKind::Directory => KIND_DIRECTORY,
            EntryKind::Symlink => KIND_SYMLINK,
            _ => 0,
        };
        let apparent = match bytes.apparent {
            Bytes::Known(value) => {
                flags |= APPARENT_KNOWN;
                value
            }
            _ => 0,
        };
        let allocated = match bytes.allocated {
            Bytes::Known(value) => {
                flags |= ALLOCATED_KNOWN;
                value
            }
            Bytes::Partial(value) => {
                flags |= ALLOCATED_PARTIAL;
                value
            }
            Bytes::Unknown => 0,
        };
        if timestamps_complete && !entry.si_modified.is_zero() {
            flags |= MODIFIED_KNOWN;
        }
        if timestamps_complete && !entry.si_created.is_zero() {
            flags |= CREATED_KNOWN;
        }
        if entry.is_directory {
            flags |= DIRECTORY;
        }
        if entry.is_reparse_point {
            flags |= REPARSE;
        }
        if entry.has_unnamed_data {
            flags |= HAS_DATA;
        }
        if !evidence.changed_or_unreadable
            && evidence.metadata.is_some_and(|metadata| {
                matches!(
                    metadata.file_names,
                    ntfs_mft::MftFieldState::Present { complete: true }
                )
            })
        {
            flags |= NAMES_COMPLETE;
        }
        Self {
            reference: entry.file_reference.get(),
            apparent,
            allocated,
            modified: entry.si_modified.raw(),
            created: entry.si_created.raw(),
            links: entry.hard_link_count,
            flags,
        }
    }

    pub fn extension_seen(&mut self) {
        #[cfg(all(windows, test))]
        {
            self.flags |= HAS_EXTENSION;
        }
        self.flags &= !NAMES_COMPLETE;
        if self.flags & HAS_DATA == 0 {
            self.flags &= !(APPARENT_KNOWN | ALLOCATED_KNOWN | ALLOCATED_PARTIAL);
        }
    }

    pub fn names_complete(self) -> bool {
        self.flags & NAMES_COMPLETE != 0
    }

    pub fn descend(self) -> bool {
        self.flags & DIRECTORY != 0 && self.flags & REPARSE == 0
    }

    pub fn kind(self) -> EntryKind {
        match self.flags & 3 {
            KIND_DIRECTORY => EntryKind::Directory,
            KIND_SYMLINK => EntryKind::Symlink,
            _ => EntryKind::File,
        }
    }

    #[cfg(test)]
    pub fn observation(self, path: &Path, volume: u64) -> Observation {
        self.observation_owned(path.to_owned(), volume)
    }

    pub fn observation_owned(self, path: PathBuf, volume: u64) -> Observation {
        let apparent = if self.flags & APPARENT_KNOWN != 0 {
            Bytes::Known(self.apparent)
        } else {
            Bytes::Unknown
        };
        let allocated = if self.flags & ALLOCATED_KNOWN != 0 {
            Bytes::Known(self.allocated)
        } else if self.flags & ALLOCATED_PARTIAL != 0 {
            Bytes::Partial(self.allocated)
        } else {
            Bytes::Unknown
        };
        let timestamp = |raw, flag| {
            (self.flags & flag != 0)
                .then(|| ntfs_mft::Filetime::new(raw).to_system_time())
                .flatten()
        };
        #[cfg(windows)]
        let file = u128::from(self.reference);
        #[cfg(not(windows))]
        let file = u128::from(record_number(self.reference));
        Observation {
            path,
            kind: self.kind(),
            object: Some(ObjectId { volume, file }),
            links: Some(u64::from(self.links)),
            bytes: ByteSizes {
                apparent,
                allocated,
            },
            observed_at: SystemTime::now(),
            modified_at: timestamp(self.modified, MODIFIED_KNOWN),
            created_at: timestamp(self.created, CREATED_KNOWN),
        }
    }
}

/// One link into the shared UTF-16 arena. Parent and target references include
/// their sequence numbers so a reused MFT slot cannot acquire an old name.
#[derive(Clone, Copy, Debug)]
struct Link {
    parent: u64,
    target: u64,
    offset: usize,
    len: usize,
    namespace: ntfs_mft::FileNameNamespace,
    extension: bool,
}

#[cfg(all(windows, test))]
fn link_sort_key(names: &Names, index: usize) -> (u64, u64, u64, &[u16]) {
    let link = &names.links[index];
    (
        record_number(link.target),
        link.target,
        link.parent,
        &names.units[link.offset..link.offset + link.len],
    )
}

#[cfg(all(windows, test))]
fn sorted_link_runs(names: &Names, mut cancelled: impl FnMut() -> bool) -> io::Result<Vec<usize>> {
    let mut order = Vec::new();
    order
        .try_reserve_exact(names.links.len())
        .map_err(io::Error::other)?;
    for start in (0..names.links.len()).step_by(VERIFY_LINK_CHUNK) {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "filesystem scan cancelled",
            ));
        }
        let end = start
            .saturating_add(VERIFY_LINK_CHUNK)
            .min(names.links.len());
        order.extend(start..end);
        order[start..end]
            .sort_unstable_by(|&a, &b| link_sort_key(names, a).cmp(&link_sort_key(names, b)));
    }
    Ok(order)
}

#[cfg(all(windows, test))]
type LinkHeap<'a> =
    std::collections::BinaryHeap<std::cmp::Reverse<(u64, u64, u64, &'a [u16], usize)>>;

#[cfg(all(windows, test))]
struct LinkMerge<'a> {
    names: &'a Names,
    order: Vec<usize>,
    cursors: Vec<usize>,
    heap: LinkHeap<'a>,
}

#[cfg(all(windows, test))]
impl<'a> LinkMerge<'a> {
    fn new(names: &'a Names, order: Vec<usize>) -> io::Result<Self> {
        let count = order.len().div_ceil(VERIFY_LINK_CHUNK);
        let mut cursors = Vec::new();
        cursors.try_reserve_exact(count).map_err(io::Error::other)?;
        cursors.extend((0..count).map(|run| run * VERIFY_LINK_CHUNK));
        let mut heap = std::collections::BinaryHeap::new();
        heap.try_reserve(count).map_err(io::Error::other)?;
        let mut merge = Self {
            names,
            order,
            cursors,
            heap,
        };
        for run in 0..count {
            merge.push_next(run);
        }
        Ok(merge)
    }

    fn push_next(&mut self, run: usize) {
        let cursor = self.cursors[run];
        let end = (run + 1)
            .saturating_mul(VERIFY_LINK_CHUNK)
            .min(self.order.len());
        if cursor < end {
            self.cursors[run] += 1;
            let (slot, target, parent, name) = link_sort_key(self.names, self.order[cursor]);
            self.heap
                .push(std::cmp::Reverse((slot, target, parent, name, run)));
        }
    }

    fn peek_slot(&self) -> Option<u64> {
        self.heap.peek().map(|std::cmp::Reverse((slot, ..))| *slot)
    }

    fn pop(&mut self) -> Option<(u64, u64, u64, &'a [u16])> {
        let std::cmp::Reverse((slot, target, parent, name, run)) = self.heap.pop()?;
        self.push_next(run);
        Some((slot, target, parent, name))
    }
}

#[derive(Default)]
pub(super) struct Names {
    units: Vec<u16>,
    links: Vec<Link>,
}

impl Names {
    fn push(
        &mut self,
        parent: u64,
        target: u64,
        name: &[u16],
        namespace: ntfs_mft::FileNameNamespace,
        extension: bool,
    ) -> io::Result<()> {
        if namespace == ntfs_mft::FileNameNamespace::Dos {
            return Ok(());
        }
        reserve_growth(&mut self.units, name.len())?;
        reserve_growth(&mut self.links, 1)?;
        let offset = self.units.len();
        self.units.extend_from_slice(name);
        self.links.push(Link {
            parent,
            target,
            offset,
            len: name.len(),
            namespace,
            extension,
        });
        Ok(())
    }

    pub fn add_base(&mut self, entry: &RawMftEntry) -> io::Result<()> {
        let target = entry.file_reference.get();
        for link in &entry.links {
            self.push(
                link.parent_reference.get(),
                target,
                link.file_name.as_utf16(),
                link.namespace,
                false,
            )?;
        }
        if !entry.file_name.is_empty()
            && entry.namespace != ntfs_mft::FileNameNamespace::Dos
            && !entry.links.iter().any(|link| {
                link.parent_reference == entry.parent_reference && link.file_name == entry.file_name
            })
        {
            self.push(
                entry.parent_reference.get(),
                target,
                entry.file_name.as_utf16(),
                entry.namespace,
                false,
            )?;
        }
        Ok(())
    }

    pub fn add_extension(&mut self, base: u64, entry: &RawMftEntry) -> io::Result<()> {
        for link in &entry.links {
            self.push(
                link.parent_reference.get(),
                base,
                link.file_name.as_utf16(),
                link.namespace,
                true,
            )?;
        }
        Ok(())
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn merge_from(&mut self, mut other: Names) -> io::Result<()> {
        let unit_base = self.units.len();
        self.units
            .try_reserve(other.units.len())
            .map_err(io::Error::other)?;
        self.units.extend_from_slice(&other.units);
        self.links
            .try_reserve(other.links.len())
            .map_err(io::Error::other)?;
        for link in &mut other.links {
            link.offset += unit_base;
        }
        self.links.extend(other.links);
        Ok(())
    }

    /// Group links by parent for traversal and discard exact duplicate names
    /// introduced when the same link appears in a base and extension record.
    pub fn finish(&mut self) {
        let units = &self.units;
        self.links.sort_unstable_by(|a, b| {
            (
                a.parent,
                a.target,
                &units[a.offset..a.offset + a.len],
                a.namespace as u8,
                a.extension,
            )
                .cmp(&(
                    b.parent,
                    b.target,
                    &units[b.offset..b.offset + b.len],
                    b.namespace as u8,
                    b.extension,
                ))
        });
        self.links.dedup_by(|a, b| {
            a.parent == b.parent
                && a.target == b.target
                && a.namespace == b.namespace
                && (a.extension || b.extension)
                && units[a.offset..a.offset + a.len] == units[b.offset..b.offset + b.len]
        });
    }
}

/// Compact records and their names from one live MFT pass.
pub(super) struct Records {
    pub bases: Vec<Base>,
    positions: Vec<usize>,
    names: Names,
    pub unaccounted: u64,
    pub unknown_bitmap: u64,
}

impl Records {
    #[cfg(all(test, windows))]
    pub(super) fn has_extension_record(&self, reference: u64) -> bool {
        self.position(reference)
            .is_some_and(|index| self.bases[index].flags & HAS_EXTENSION != 0)
    }

    /// Reopen the pinned volume and verify every retained base and non-DOS
    /// link before the foreground path publishes any observations. This is a
    /// change detector, not a journal fence or a consistent live snapshot.
    #[cfg(all(windows, test))]
    pub(super) fn verify_fresh(
        &self,
        mft: &ntfs_mft::RawMft<'_>,
        paths: &[super::MftPath],
        mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
    ) -> io::Result<()> {
        use std::{num::NonZeroUsize, ops::ControlFlow};
        let cancelled = || io::Error::new(io::ErrorKind::Interrupted, "filesystem scan cancelled");
        let maximum = self.bases.len() as u64;
        if progress(0, maximum).is_break() {
            return Err(cancelled());
        }
        // Only bases that can be published need a second metadata read. In
        // particular, unrelated system records can change continuously.
        let mut selected = Vec::new();
        selected
            .try_reserve_exact(self.bases.len().div_ceil(64))
            .map_err(io::Error::other)?;
        selected.resize(self.bases.len().div_ceil(64), 0u64);
        let mut total = 0u64;
        for (position, path) in paths.iter().enumerate() {
            if position.is_multiple_of(VERIFY_LINK_CHUNK) && progress(0, maximum).is_break() {
                return Err(cancelled());
            }
            if path.record_index >= self.bases.len() {
                return Err(io::Error::other("NTFS compact path has an invalid record"));
            }
            let word = &mut selected[path.record_index / 64];
            let bit = 1u64 << (path.record_index % 64);
            if *word & bit == 0 {
                *word |= bit;
                total += 1;
            }
        }
        let volume = mft.reopen_volume_object().map_err(io::Error::other)?;
        let fresh = volume.raw_mft().map_err(io::Error::other)?;
        if fresh.volume_serial() != mft.volume_serial()
            || fresh.file_record_size() != mft.file_record_size()
            || fresh.cluster_size() != mft.cluster_size()
            || fresh.record_count() != mft.record_count()
        {
            return Err(io::Error::other("reopened NTFS volume geometry changed"));
        }
        let reader = fresh
            .byte_reader_with_buffer_size(NonZeroUsize::new(4 * 1024 * 1024).unwrap())
            .map_err(io::Error::other)?;
        let options = ntfs_mft::MftStreamOptions::new(fresh.file_record_size())
            .map_err(io::Error::other)?
            .resolve_extensions(true);
        let mut stream =
            ntfs_mft::MftStream::from_reader(reader, options).map_err(io::Error::other)?;

        // The traversal index is grouped by parent. This temporary array
        // groups links by target without copying the filename arena.
        let order = sorted_link_runs(&self.names, || progress(0, total).is_break())?;
        // Merge the bounded sorted runs lazily. The heap retains one borrowed
        // name per run; no second volume-sized array or filename copy is made.
        let mut links = LinkMerge::new(&self.names, order)?;
        let mut inspector = None;
        let mut expensive_checks = 0;
        let mut position = 0usize;
        let mut links_inspected = 0usize;
        for (number, &index) in self.positions.iter().enumerate() {
            if number.is_multiple_of(VERIFY_LINK_CHUNK)
                && progress(position as u64, total).is_break()
            {
                return Err(cancelled());
            }
            if index == usize::MAX {
                continue;
            }
            if index >= self.bases.len() {
                return Err(io::Error::other("NTFS compact index is invalid"));
            }
            if selected[index / 64] & (1u64 << (index % 64)) == 0 {
                continue;
            }
            let old = &self.bases[index];
            if position.is_multiple_of(128) && progress(position as u64, total).is_break() {
                return Err(cancelled());
            }
            let number = number as u64;
            if record_number(old.reference) != number {
                return Err(io::Error::other("NTFS compact index changed"));
            }
            if fresh.bitmap_usage(number) != Some(true) {
                return Err(io::Error::other(
                    "NTFS record allocation or evidence changed",
                ));
            }
            let record = stream.read_record(number).map_err(io::Error::other)?;
            let entry = &record.entry;
            if !entry.is_used || entry.base_reference().is_some() {
                return Err(io::Error::other("NTFS base record changed"));
            }
            super::poll_expensive_verification(
                &mut expensive_checks,
                entry.is_sparse || entry.is_compressed,
                || progress(position as u64, total),
            )?;
            let evidence = super::batched_evidence(&fresh, entry, record.metadata, &mut inspector)?;
            let mut current = Base::from_record(entry, &evidence);
            if old.flags & HAS_EXTENSION != 0 {
                current.extension_seen();
            }
            if evidence.changed_or_unreadable || current != *old {
                return Err(io::Error::other(format!(
                    "NTFS record {number} changed during fresh verification"
                )));
            }
            let mut expected = Vec::new();
            while links.peek_slot().is_some_and(|slot| slot <= number) {
                let (slot, target, parent, name) = links.pop().expect("peeked link");
                if slot == number
                    && target == old.reference
                    && expected.last() != Some(&(parent, name))
                {
                    expected.try_reserve(1).map_err(io::Error::other)?;
                    expected.push((parent, name));
                }
                links_inspected += 1;
                if links_inspected.is_multiple_of(VERIFY_LINK_CHUNK)
                    && progress(position as u64, total).is_break()
                {
                    return Err(cancelled());
                }
            }
            let mut actual = Vec::new();
            actual
                .try_reserve(entry.links.len().saturating_add(1))
                .map_err(io::Error::other)?;
            for link in &entry.links {
                if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                    actual.push((link.parent_reference.get(), link.file_name.as_utf16()));
                }
            }
            if entry.namespace != ntfs_mft::FileNameNamespace::Dos && !entry.file_name.is_empty() {
                actual.push((entry.parent_reference.get(), entry.file_name.as_utf16()));
            }
            actual.sort_unstable();
            actual.dedup();
            if expected != actual {
                if progress(position as u64, total).is_break() {
                    return Err(cancelled());
                }
                let stream_base = stream.last_base_record_bytes().ok_or_else(|| {
                    io::Error::other("NTFS stream did not retain the base record")
                })?;
                let enriched = super::fresh_enriched_record(&fresh, entry, stream_base)?;
                if progress(position as u64, total).is_break() {
                    return Err(cancelled());
                }
                let mut enriched_names = Vec::new();
                enriched_names
                    .try_reserve(enriched.links.len().saturating_add(1))
                    .map_err(io::Error::other)?;
                for link in &enriched.links {
                    if link.namespace != ntfs_mft::FileNameNamespace::Dos {
                        enriched_names
                            .push((link.parent_reference.get(), link.file_name.as_utf16()));
                    }
                }
                if enriched.namespace != ntfs_mft::FileNameNamespace::Dos
                    && !enriched.file_name.is_empty()
                {
                    enriched_names.push((
                        enriched.parent_reference.get(),
                        enriched.file_name.as_utf16(),
                    ));
                }
                enriched_names.sort_unstable();
                enriched_names.dedup();
                if !super::enriched_sets_match(expected == enriched_names, &actual, |name| {
                    enriched_names.binary_search(name).is_ok()
                }) {
                    return Err(io::Error::other(
                        "NTFS link names changed during fresh verification",
                    ));
                }
            }
            position += 1;
        }
        if position as u64 != total {
            return Err(io::Error::other("NTFS compact index is incomplete"));
        }
        if progress(total, total) == ControlFlow::Break(()) {
            return Err(cancelled());
        }
        Ok(())
    }

    /// Release the volume-wide lookup and filename arena once descendant
    /// paths have been resolved; neither is needed to build the snapshot.
    pub fn into_bases(self) -> (Vec<Base>, u64, u64) {
        (self.bases, self.unaccounted, self.unknown_bitmap)
    }

    fn position(&self, reference: u64) -> Option<usize> {
        let slot = usize::try_from(record_number(reference)).ok()?;
        let index = *self.positions.get(slot)?;
        (index != usize::MAX && self.bases[index].reference == reference).then_some(index)
    }

    /// Resolve only descendants of the verified root, retaining hard-link
    /// paths separately while rejecting stale references and directory cycles.
    #[cfg(test)]
    pub fn paths_under(&self, root: u64, root_path: &Path) -> io::Result<Vec<super::MftPath>> {
        self.paths_under_with(root, root_path, |_, _| std::ops::ControlFlow::Continue(()))
    }

    pub fn paths_under_with(
        &self,
        root: u64,
        root_path: &Path,
        mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
    ) -> io::Result<Vec<super::MftPath>> {
        use std::collections::{HashSet, VecDeque};
        use std::path::Component;

        let mut inspected = 0u64;
        let total = self.names.links.len() as u64;
        let cancelled = || io::Error::new(io::ErrorKind::Interrupted, "filesystem scan cancelled");
        if progress(inspected, total).is_break() {
            return Err(cancelled());
        }
        let root_index = self
            .position(root)
            .filter(|&index| self.bases[index].flags & DIRECTORY != 0)
            .ok_or_else(|| io::Error::other("scan root is missing from the NTFS MFT"))?;
        let mut paths = vec![super::MftPath {
            path: root_path.to_owned(),
            record_index: root_index,
            parent: None,
        }];
        let mut pending = VecDeque::from([0usize]);
        let mut directories = HashSet::from([root]);
        let mut seen_names = HashSet::new();
        while let Some(parent) = pending.pop_front() {
            seen_names.clear();
            let reference = self.bases[paths[parent].record_index].reference;
            let first = self
                .names
                .links
                .partition_point(|link| link.parent < reference);
            let last =
                first + self.names.links[first..].partition_point(|link| link.parent <= reference);
            for link in &self.names.links[first..last] {
                if inspected.is_multiple_of(1024) && progress(inspected, total).is_break() {
                    return Err(cancelled());
                }
                inspected += 1;
                if record_number(link.target) < FIRST_USER_RECORD || link.target == root {
                    continue;
                }
                let Some(index) = self.position(link.target) else {
                    continue;
                };
                let units = &self.names.units[link.offset..link.offset + link.len];
                if units.is_empty()
                    || units == [b'.' as u16]
                    || units == [b'.' as u16, b'.' as u16]
                    || units
                        .iter()
                        .any(|&unit| unit == 0 || unit == b'/' as u16 || unit == b'\\' as u16)
                {
                    return Err(io::Error::other("invalid NTFS path component"));
                }
                #[cfg(windows)]
                let name = {
                    use std::os::windows::ffi::OsStringExt;
                    std::ffi::OsString::from_wide(units)
                };
                #[cfg(not(windows))]
                let name =
                    std::ffi::OsString::from(String::from_utf16(units).map_err(io::Error::other)?);
                if units.contains(&(b':' as u16)) {
                    let mut components = Path::new(&name).components();
                    if !matches!(components.next(), Some(Component::Normal(component)) if component == name)
                        || components.next().is_some()
                    {
                        return Err(io::Error::other("invalid NTFS path component"));
                    }
                }
                seen_names.try_reserve(1).map_err(io::Error::other)?;
                if !seen_names.insert(units) {
                    return Err(io::Error::other("duplicate NTFS path"));
                }
                let path = paths[parent].path.join(name);
                let child = paths.len();
                paths.try_reserve(1).map_err(io::Error::other)?;
                paths.push(super::MftPath {
                    path,
                    record_index: index,
                    parent: Some(parent),
                });
                if self.bases[index].descend() {
                    directories.try_reserve(1).map_err(io::Error::other)?;
                    if !directories.insert(link.target) {
                        return Err(io::Error::other("NTFS directory cycle or alias"));
                    }
                    pending.try_reserve(1).map_err(io::Error::other)?;
                    pending.push_back(child);
                }
            }
        }
        if progress(inspected, total).is_break() {
            return Err(cancelled());
        }
        Ok(paths)
    }
}

/// Parse an MFT stream once and retain only compact metadata and names.
pub(super) fn collect(
    volume: &ntfs_mft::Volume,
    mft: &ntfs_mft::RawMft<'_>,
    serial: u64,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
) -> io::Result<Records> {
    #[cfg(windows)]
    let (source, ranges): (Box<dyn ReadSeek>, Option<Vec<std::ops::Range<u64>>>) =
        match super::extents::MftExtentReader::open(volume, mft, serial) {
            Ok(reader) => {
                let ranges = reader.record_ranges(mft.file_record_size());
                (Box::new(reader), Some(ranges))
            }
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                (Box::new(mft.byte_reader().map_err(io::Error::other)?), None)
            }
            Err(error) => return Err(error),
        };
    #[cfg(not(windows))]
    let (source, ranges): (Box<dyn ReadSeek>, Option<Vec<std::ops::Range<u64>>>) = {
        let _ = (volume, serial);
        (Box::new(mft.byte_reader().map_err(io::Error::other)?), None)
    };
    let reader = super::bulk::BufferedSeeker::new(4 * 1024 * 1024, source);
    let options =
        ntfs_mft::MftStreamOptions::new(mft.file_record_size()).map_err(io::Error::other)?;
    let mut stream = ntfs_mft::MftStream::from_reader(reader, options).map_err(io::Error::other)?;
    let total = stream.record_count();
    let count = usize::try_from(total).map_err(io::Error::other)?;
    let mut positions = Vec::new();
    positions
        .try_reserve_exact(count)
        .map_err(io::Error::other)?;
    positions.resize(count, usize::MAX);
    let mut records = Records {
        bases: Vec::new(),
        positions,
        names: Names::default(),
        unaccounted: 0,
        unknown_bitmap: mft.record_count().saturating_sub(total),
    };
    let mut extensions = Vec::new();
    let mut allocation_inspector = None;
    #[cfg(windows)]
    let mut expensive_checks = 0;
    let mut processed = 0u64;
    let allow_sparse_compressed = !super::has_batch_inspection_hook();
    let cluster_size = mft.cluster_size();
    let ranges = ranges.unwrap_or_else(|| std::iter::once(0..total).collect());
    for number in ranges.into_iter().flatten() {
        if processed.is_multiple_of(4096) && progress(processed, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        processed += 1;
        let used = mft.bitmap_usage(number);
        if used.is_none() {
            records.unknown_bitmap += 1;
        }
        let record = match stream.read_record(number) {
            Ok(record) => record,
            Err(error) if error.is_io_error() => return Err(io::Error::other(error)),
            Err(_) => {
                if used == Some(true) {
                    records.unaccounted += 1;
                }
                continue;
            }
        };
        let entry = record.entry;
        if !entry.is_used || used == Some(false) {
            if entry.is_used != (used == Some(true)) && used.is_some() {
                records.unaccounted += 1;
            }
            continue;
        }
        if let Some(base) = entry.base_reference() {
            extensions.try_reserve(1).map_err(io::Error::other)?;
            extensions.push(base.get());
            records.names.add_extension(base.get(), &entry)?;
        } else {
            let slot = usize::try_from(entry.record_number).map_err(io::Error::other)?;
            let position = records
                .positions
                .get_mut(slot)
                .ok_or_else(|| io::Error::other("MFT record is out of range"))?;
            if *position != usize::MAX {
                return Err(io::Error::other("duplicate MFT record"));
            }
            reserve_growth(&mut records.bases, 1)?;
            *position = records.bases.len();
            let evidence = match super::in_memory_evidence(
                &stream,
                &entry,
                record.metadata,
                cluster_size,
                allow_sparse_compressed,
            ) {
                Some(evidence) => evidence,
                None => {
                    #[cfg(windows)]
                    super::poll_expensive_verification(
                        &mut expensive_checks,
                        entry.is_sparse || entry.is_compressed,
                        || progress(processed - 1, total),
                    )?;
                    super::batched_evidence(
                        mft,
                        &entry,
                        record.metadata,
                        &mut allocation_inspector,
                    )?
                }
            };
            records.bases.push(Base::from_record(&entry, &evidence));
            records.names.add_base(&entry)?;
        }
    }
    if processed != total {
        return Err(io::Error::other(
            "MFT retrieval runs do not cover every record",
        ));
    }
    for (index, reference) in extensions.into_iter().enumerate() {
        if index.is_multiple_of(4096) && progress(total, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        if let Some(position) = records.position(reference) {
            records.bases[position].extension_seen();
        } else {
            records.unaccounted += 1;
        }
    }
    records.names.finish();
    if progress(total, total).is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    Ok(records)
}

/// Parallel whole-MFT collector using sharded per-worker record assembly.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(super) fn collect_parallel<F>(
    mft: &ntfs_mft::RawMft<'_>,
    serial: u64,
    workers: usize,
    open_verified: &F,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
) -> io::Result<Records>
where
    F: Fn() -> io::Result<ntfs_mft::Volume> + Sync,
{
    #[derive(Default)]
    struct CompactShard {
        bases: Vec<Base>,
        slots: Vec<usize>,
        names: Names,
        extensions: Vec<u64>,
        fallback_sparse_compressed: Vec<(usize, RawMftEntry, ntfs_mft::MftMetadata)>,
        unaccounted: u64,
        unknown_bitmap: u64,
        processed: u64,
    }

    let size = mft.file_record_size();
    let bytes = mft.byte_reader().map_err(io::Error::other)?.len();
    if !bytes.is_multiple_of(size as u64) || bytes / size as u64 > 1u64 << 48 {
        return Err(io::Error::other("invalid MFT stream length"));
    }
    let total = bytes / size as u64;
    let count = usize::try_from(total).map_err(io::Error::other)?;
    let mut positions = Vec::new();
    positions
        .try_reserve_exact(count)
        .map_err(io::Error::other)?;
    positions.resize(count, usize::MAX);
    let mut records = Records {
        bases: Vec::new(),
        positions,
        names: Names::default(),
        unaccounted: 0,
        unknown_bitmap: mft.record_count().saturating_sub(total),
    };
    let allow_sparse_compressed = !super::has_batch_inspection_hook();
    let shards = super::parallel::full::collect_shards(
        total,
        size,
        serial,
        workers,
        allow_sparse_compressed,
        open_verified,
        &mut progress,
        &|_start, _end| Ok(CompactShard::default()),
        &move |shard, worker_mft, number, record, evidence| {
            shard.processed += 1;
            let used = worker_mft.bitmap_usage(number);
            if used.is_none() {
                shard.unknown_bitmap += 1;
            }
            let Some(record) = record else {
                if used == Some(true) {
                    shard.unaccounted += 1;
                }
                return Ok(());
            };
            let entry = record.entry;
            if !entry.is_used || used == Some(false) {
                if entry.is_used != (used == Some(true)) && used.is_some() {
                    shard.unaccounted += 1;
                }
                return Ok(());
            }
            if let Some(base) = entry.base_reference() {
                shard.extensions.try_reserve(1).map_err(io::Error::other)?;
                shard.extensions.push(base.get());
                shard.names.add_extension(base.get(), &entry)?;
            } else {
                let slot = usize::try_from(entry.record_number).map_err(io::Error::other)?;
                if slot >= count {
                    return Err(io::Error::other("MFT record is out of range"));
                }
                reserve_growth(&mut shard.bases, 1)?;
                reserve_growth(&mut shard.slots, 1)?;
                let local_index = shard.bases.len();
                shard.slots.push(slot);
                match evidence {
                    Some(evidence) => {
                        shard.bases.push(Base::from_record(&entry, &evidence));
                    }
                    None => {
                        let placeholder = super::MftEvidence {
                            metadata: Some(record.metadata),
                            changed_or_unreadable: false,
                            physical_allocation: None,
                        };
                        shard.bases.push(Base::from_record(&entry, &placeholder));
                        shard
                            .fallback_sparse_compressed
                            .try_reserve(1)
                            .map_err(io::Error::other)?;
                        shard.fallback_sparse_compressed.push((
                            local_index,
                            entry.clone(),
                            record.metadata,
                        ));
                    }
                }
                shard.names.add_base(&entry)?;
            }
            Ok(())
        },
    )?;

    let mut processed = 0u64;
    let mut extensions = Vec::new();
    let mut allocation_inspector = None;
    #[cfg(windows)]
    let mut expensive_checks = 0;
    for shard in shards {
        processed += shard.processed;
        records.unaccounted += shard.unaccounted;
        records.unknown_bitmap += shard.unknown_bitmap;
        let base_offset = records.bases.len();
        records
            .bases
            .try_reserve(shard.bases.len())
            .map_err(io::Error::other)?;
        records.bases.extend(shard.bases);
        for (local_index, slot) in shard.slots.into_iter().enumerate() {
            let position = &mut records.positions[slot];
            if *position != usize::MAX {
                return Err(io::Error::other("duplicate MFT record"));
            }
            *position = base_offset + local_index;
        }
        records.names.merge_from(shard.names)?;
        extensions
            .try_reserve(shard.extensions.len())
            .map_err(io::Error::other)?;
        extensions.extend(shard.extensions);
        for (local_index, entry, metadata) in shard.fallback_sparse_compressed {
            #[cfg(windows)]
            super::poll_expensive_verification(
                &mut expensive_checks,
                entry.is_sparse || entry.is_compressed,
                || progress(processed, total),
            )?;
            let evidence =
                super::batched_evidence(mft, &entry, metadata, &mut allocation_inspector)?;
            records.bases[base_offset + local_index] = Base::from_record(&entry, &evidence);
        }
    }
    if processed != total {
        return Err(io::Error::other("missing MFT records"));
    }
    for (index, reference) in extensions.into_iter().enumerate() {
        if index.is_multiple_of(4096) && progress(total, total).is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "NTFS scan cancelled",
            ));
        }
        if let Some(position) = records.position(reference) {
            records.bases[position].extension_seen();
        } else {
            records.unaccounted += 1;
        }
    }
    records.names.finish();
    if progress(total, total).is_break() {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "NTFS scan cancelled",
        ));
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_mft::FileNameNamespace::Win32;

    #[cfg(windows)]
    #[test]
    fn fresh_verification_sorts_bounded_runs_and_cancels_between_them() {
        let mut names = Names::default();
        for number in (0..VERIFY_LINK_CHUNK + 3).rev() {
            names
                .push(
                    5,
                    (2u64 << 48) | number as u64,
                    &[b'x' as u16],
                    Win32,
                    false,
                )
                .unwrap();
        }
        names
            .push(5, (1u64 << 48) | 1, &[b'x' as u16], Win32, false)
            .unwrap();
        names
            .push(5, (2u64 << 48) | 1, &[b'x' as u16], Win32, true)
            .unwrap();
        let mut polls = 0;
        let stopped = sorted_link_runs(&names, || {
            polls += 1;
            polls == 2
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_eq!(polls, 2);
        let order = sorted_link_runs(&names, || false).unwrap();
        assert_eq!(order.len(), names.links.len());
        for run in order.chunks(VERIFY_LINK_CHUNK) {
            assert!(
                run.windows(2)
                    .all(|pair| link_sort_key(&names, pair[0]) <= link_sort_key(&names, pair[1]))
            );
        }
        let mut expected: Vec<_> = (0..names.links.len())
            .map(|index| link_sort_key(&names, index))
            .collect();
        expected.sort_unstable();
        let mut merge = LinkMerge::new(&names, order).unwrap();
        let mut actual = Vec::new();
        while let Some(link) = merge.pop() {
            actual.push(link);
        }
        assert_eq!(actual, expected);
    }

    fn base(reference: u64, flags: u16) -> Base {
        Base {
            reference,
            apparent: 17,
            allocated: 32,
            modified: 0,
            created: 0,
            links: 2,
            flags,
        }
    }

    #[test]
    fn compact_records_keep_hard_links_and_reject_old_sequences() {
        let root = (3u64 << 48) | 5;
        let directory = (7u64 << 48) | 24;
        let file = (9u64 << 48) | 25;
        let stale = (8u64 << 48) | 25;
        let mut names = Names::default();
        names
            .push(root, directory, &['d' as u16], Win32, false)
            .unwrap();
        names
            .push(directory, file, &['a' as u16], Win32, false)
            .unwrap();
        names
            .push(directory, file, &['b' as u16], Win32, false)
            .unwrap();
        names
            .push(directory, file, &['a' as u16], Win32, true)
            .unwrap();
        names
            .push(directory, stale, &['z' as u16], Win32, true)
            .unwrap();
        names.finish();
        let mut positions = vec![usize::MAX; 26];
        positions[5] = 0;
        positions[24] = 1;
        positions[25] = 2;
        let records = Records {
            bases: vec![
                base(root, DIRECTORY | KIND_DIRECTORY),
                base(directory, DIRECTORY | KIND_DIRECTORY),
                base(file, APPARENT_KNOWN | ALLOCATED_KNOWN),
            ],
            positions,
            names,
            unaccounted: 0,
            unknown_bitmap: 0,
        };
        let paths = records.paths_under(root, Path::new("root")).unwrap();
        let found: Vec<_> = paths.iter().map(|path| path.path.clone()).collect();
        assert_eq!(found.len(), 4);
        assert!(found.contains(&Path::new("root").join("d").join("a")));
        assert!(found.contains(&Path::new("root").join("d").join("b")));
        assert!(!found.contains(&Path::new("root").join("d").join("z")));
        assert!(
            records
                .paths_under(root ^ (1 << 48), Path::new("root"))
                .is_err()
        );
        let observed = records.bases[2].observation(Path::new("a"), 42);
        assert_eq!(observed.bytes.apparent, Bytes::Known(17));
        assert_eq!(observed.bytes.allocated, Bytes::Known(32));
        assert_eq!(observed.links, Some(2));
        assert!(std::mem::size_of::<Base>() <= 48);
    }

    #[test]
    fn compact_path_reconstruction_can_be_cancelled_mid_directory() {
        let root = (3u64 << 48) | 5;
        let file = (9u64 << 48) | 25;
        let mut names = Names::default();
        for number in 0..1100 {
            let name: Vec<u16> = format!("link-{number}").encode_utf16().collect();
            names.push(root, file, &name, Win32, false).unwrap();
        }
        names.finish();
        let mut positions = vec![usize::MAX; 26];
        positions[5] = 0;
        positions[25] = 1;
        let records = Records {
            bases: vec![base(root, DIRECTORY | KIND_DIRECTORY), base(file, 0)],
            positions,
            names,
            unaccounted: 0,
            unknown_bitmap: 0,
        };
        let error = records
            .paths_under_with(root, Path::new("root"), |inspected, _| {
                if inspected >= 1024 {
                    std::ops::ControlFlow::Break(())
                } else {
                    std::ops::ControlFlow::Continue(())
                }
            })
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn compact_paths_allow_same_name_in_different_directories() {
        let root = (3u64 << 48) | 5;
        let first = (7u64 << 48) | 24;
        let second = (8u64 << 48) | 25;
        let file = (9u64 << 48) | 26;
        let mut names = Names::default();
        names
            .push(root, first, &[b'a' as u16], Win32, false)
            .unwrap();
        names
            .push(root, second, &[b'b' as u16], Win32, false)
            .unwrap();
        names
            .push(first, file, &[b'x' as u16], Win32, false)
            .unwrap();
        names
            .push(second, file, &[b'x' as u16], Win32, false)
            .unwrap();
        names.finish();
        let mut positions = vec![usize::MAX; 27];
        positions[5] = 0;
        positions[24] = 1;
        positions[25] = 2;
        positions[26] = 3;
        let records = Records {
            bases: vec![
                base(root, DIRECTORY | KIND_DIRECTORY),
                base(first, DIRECTORY | KIND_DIRECTORY),
                base(second, DIRECTORY | KIND_DIRECTORY),
                base(file, 0),
            ],
            positions,
            names,
            unaccounted: 0,
            unknown_bitmap: 0,
        };
        let paths = records.paths_under(root, Path::new("root")).unwrap();
        assert!(
            paths
                .iter()
                .any(|path| path.path == Path::new("root").join("a").join("x"))
        );
        assert!(
            paths
                .iter()
                .any(|path| path.path == Path::new("root").join("b").join("x"))
        );
    }

    #[test]
    fn compact_paths_reject_duplicate_names_with_different_targets() {
        let root = (3u64 << 48) | 5;
        let first = (7u64 << 48) | 24;
        let second = (8u64 << 48) | 25;
        let mut names = Names::default();
        names
            .push(root, first, &[b'x' as u16], Win32, false)
            .unwrap();
        names
            .push(root, second, &[b'x' as u16], Win32, false)
            .unwrap();
        names.finish();
        let mut positions = vec![usize::MAX; 26];
        positions[5] = 0;
        positions[24] = 1;
        positions[25] = 2;
        let mut records = Records {
            bases: vec![
                base(root, DIRECTORY | KIND_DIRECTORY),
                base(first, 0),
                base(second, 0),
            ],
            positions,
            names,
            unaccounted: 0,
            unknown_bitmap: 0,
        };
        assert!(records.paths_under(root, Path::new("root")).is_err());
        let mut invalid = Names::default();
        invalid
            .push(root, first, &[b'x' as u16, b'/' as u16], Win32, false)
            .unwrap();
        invalid.finish();
        records.names = invalid;
        assert!(records.paths_under(root, Path::new("root")).is_err());
    }

    #[test]
    fn extension_without_data_clears_previously_assumed_zero() {
        let mut value = base(25, APPARENT_KNOWN | ALLOCATED_KNOWN | NAMES_COMPLETE);
        value.extension_seen();
        let observed = value.observation(Path::new("a"), 1);
        assert_eq!(observed.bytes.apparent, Bytes::Unknown);
        assert_eq!(observed.bytes.allocated, Bytes::Unknown);
        assert!(!value.names_complete());
    }

    #[test]
    fn changed_or_unreadable_evidence_marks_sizes_timestamps_and_names_incomplete() {
        let mut raw = vec![0u8; 1024];
        raw[..4].copy_from_slice(b"FILE");
        raw[4..6].copy_from_slice(&48u16.to_le_bytes());
        raw[6..8].copy_from_slice(&3u16.to_le_bytes());
        raw[16..18].copy_from_slice(&1u16.to_le_bytes());
        raw[20..22].copy_from_slice(&56u16.to_le_bytes());
        raw[22..24].copy_from_slice(&1u16.to_le_bytes());
        raw[24..28].copy_from_slice(&60u32.to_le_bytes());
        raw[28..32].copy_from_slice(&1024u32.to_le_bytes());
        raw[48..50].copy_from_slice(&0xaaaau16.to_le_bytes());
        raw[510..512].copy_from_slice(&0xaaaau16.to_le_bytes());
        raw[1022..1024].copy_from_slice(&0xaaaau16.to_le_bytes());
        raw[56..60].copy_from_slice(&u32::MAX.to_le_bytes());
        let options = ntfs_mft::MftStreamOptions::new(1024).unwrap();
        let mut stream =
            ntfs_mft::MftStream::from_reader(std::io::Cursor::new(raw), options).unwrap();
        let record = stream.read_record(0).unwrap();
        let mut entry = record.entry;
        entry.is_sparse = true;
        entry.has_unnamed_data = true;
        entry.real_size = 4 * 1024 * 1024;
        entry.allocated_size = 4096;
        entry.si_created = ntfs_mft::Filetime::new(133_000_000_000_000_000);
        entry.si_modified = ntfs_mft::Filetime::new(133_000_000_000_000_000);
        let mut complete_metadata = record.metadata;
        complete_metadata.standard_information =
            ntfs_mft::MftFieldState::Present { complete: true };
        complete_metadata.file_names = ntfs_mft::MftFieldState::Present { complete: true };
        complete_metadata.unnamed_data = ntfs_mft::MftFieldState::Present { complete: true };
        let clean = Base::from_record(
            &entry,
            &MftEvidence {
                metadata: Some(complete_metadata),
                changed_or_unreadable: false,
                physical_allocation: Some(4096),
            },
        );
        assert!(clean.names_complete());
        let clean_observed = clean.observation(Path::new("sparse.bin"), 1);
        assert_eq!(clean_observed.bytes.apparent, Bytes::Known(4 * 1024 * 1024));
        assert_eq!(clean_observed.bytes.allocated, Bytes::Known(4096));
        assert!(clean_observed.modified_at.is_some());
        assert!(clean_observed.created_at.is_some());

        let changed = Base::from_record(
            &entry,
            &MftEvidence {
                metadata: Some(complete_metadata),
                changed_or_unreadable: true,
                physical_allocation: None,
            },
        );
        assert!(!changed.names_complete());
        let observed = changed.observation(Path::new("sparse.bin"), 1);
        assert_eq!(observed.bytes.apparent, Bytes::Unknown);
        assert_eq!(observed.bytes.allocated, Bytes::Unknown);
        assert_eq!(observed.modified_at, None);
        assert_eq!(observed.created_at, None);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with an NTFS image"]
    fn windows_image_compact_collection_matches_single_worker() {
        use std::ops::ControlFlow;
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_fixture_image(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft.read_record(5).unwrap().unwrap().file_reference.get();
        let source = volume.pinned_source().unwrap();
        let serial = mft.volume_serial();
        let started = std::time::Instant::now();
        let sequential = collect(&volume, &mft, serial, |_, _| ControlFlow::Continue(())).unwrap();
        let single_time = started.elapsed();
        let started = std::time::Instant::now();
        let parallel = collect_parallel(
            &mft,
            serial,
            8,
            &|| source.open().map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let parallel_time = started.elapsed();
        assert_eq!(sequential.unaccounted, parallel.unaccounted);
        assert_eq!(sequential.unknown_bitmap, parallel.unknown_bitmap);
        let root = Path::new(r"C:\zdirstat-image-fixture");
        let convert = |records: &Records| {
            let mut entries: Vec<_> = records
                .paths_under(reference, root)
                .unwrap()
                .into_iter()
                .map(|path| {
                    let observation =
                        records.bases[path.record_index].observation_owned(path.path, serial);
                    (
                        observation.path,
                        observation.kind,
                        observation.object,
                        observation.bytes,
                        observation.links,
                    )
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };
        let single = convert(&sequential);
        let multiple = convert(&parallel);
        if let Some(minimum) = std::env::var_os("ZDIRSTAT_NTFS_MIN_ENTRIES") {
            assert!(single.len() >= minimum.to_string_lossy().parse::<usize>().unwrap());
        }
        assert_eq!(single, multiple);
        let started = std::time::Instant::now();
        let paths = parallel.paths_under(reference, root).unwrap();
        let reconstruction = started.elapsed();
        let started = std::time::Instant::now();
        let mut callback = |_: crate::scan::ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = crate::scan::Scan::new(&mut callback);
        for path in paths {
            let observation =
                parallel.bases[path.record_index].observation_owned(path.path, serial);
            scan.add(path.parent, observation, Vec::new());
        }
        for node in &mut scan.nodes {
            if node.entry.kind == EntryKind::Directory {
                node.entry.coverage = crate::snapshot::Coverage::Partial;
                node.retain_missing = true;
            }
        }
        let snapshot = scan
            .finish(None, std::time::SystemTime::now())
            .unwrap()
            .snapshot;
        let snapshot_time = started.elapsed();
        assert_eq!(snapshot.entries().len(), single.len());
        assert_eq!(snapshot.root().coverage, crate::snapshot::Coverage::Partial);
        eprintln!(
            "{} compact image paths: one worker {single_time:?}, eight workers {parallel_time:?}, reconstruction {reconstruction:?}, snapshot {snapshot_time:?}",
            single.len()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_ROOT and ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_compact_collection_matches_sequential_image() {
        use std::{ops::ControlFlow, os::unix::fs::MetadataExt};
        let root = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_ROOT").unwrap());
        let image = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = ntfs_mft::Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let reference = mft
            .read_record(std::fs::metadata(&root).unwrap().ino())
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let started = std::time::Instant::now();
        let sequential = collect(&volume, &mft, 0, |_, _| ControlFlow::Continue(())).unwrap();
        let single_time = started.elapsed();
        let started = std::time::Instant::now();
        let parallel = collect_parallel(
            &mft,
            mft.volume_serial(),
            8,
            &|| ntfs_mft::Volume::from_device_path(&image).map_err(io::Error::other),
            |_, _| ControlFlow::Continue(()),
        )
        .unwrap();
        let parallel_time = started.elapsed();
        assert_eq!(sequential.unaccounted, parallel.unaccounted);
        assert_eq!(sequential.unknown_bitmap, parallel.unknown_bitmap);
        let convert = |records: &Records| {
            let mut entries: Vec<_> = records
                .paths_under(reference, &root)
                .unwrap()
                .into_iter()
                .map(|path| {
                    let observation =
                        records.bases[path.record_index].observation_owned(path.path, 0);
                    (
                        observation.path,
                        observation.kind,
                        observation.object,
                        observation.bytes,
                        observation.links,
                        observation.modified_at,
                        observation.created_at,
                    )
                })
                .collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries
        };
        let single = convert(&sequential);
        let multiple = convert(&parallel);
        assert!(
            single == multiple,
            "parallel compact observations differ from sequential"
        );
        eprintln!(
            "{} compact paths: sequential {single_time:?}, eight workers {parallel_time:?}",
            single.len()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_MOUNT and raw-device access"]
    fn compact_scan_matches_rich_scan_on_mounted_fixture() {
        use std::{
            collections::HashMap, ops::ControlFlow, os::unix::fs::MetadataExt, path::PathBuf,
        };
        let mount = PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_MOUNT").unwrap());
        let root = tempfile::tempdir_in(&mount).unwrap();
        let file = root.path().join("first");
        std::fs::write(&file, b"hello").unwrap();
        for number in 0..20 {
            std::fs::hard_link(&file, root.path().join(format!("hardlink-{number:02}"))).unwrap();
        }
        let volume = ntfs_mft::Volume::from_mount_point(&mount).unwrap();
        let mft = volume.raw_mft().unwrap();
        let root_number = std::fs::metadata(root.path()).unwrap().ino();
        let root_reference = mft
            .read_record(root_number)
            .unwrap()
            .unwrap()
            .file_reference
            .get();
        let (rich, evidence) =
            super::super::bulk::collect(&volume, &mft, 0, |_, _| ControlFlow::Continue(()))
                .unwrap();
        let compact = collect(&volume, &mft, 0, |_, _| ControlFlow::Continue(())).unwrap();
        assert_eq!(rich.unaccounted_count, compact.unaccounted);
        assert_eq!(rich.unknown_bitmap_slots, compact.unknown_bitmap);
        let rich_paths =
            super::super::paths_under(&rich.entries, root_number, root.path()).unwrap();
        let compact_paths = compact.paths_under(root_reference, root.path()).unwrap();
        let expected: HashMap<_, _> = rich_paths
            .into_iter()
            .map(|path| {
                let entry = &rich.entries[path.record_index];
                let observation =
                    provider::observation(&path.path, entry, &evidence[path.record_index], 0);
                (path.path, observation)
            })
            .collect();
        assert_eq!(expected.len(), compact_paths.len());
        for path in compact_paths {
            let actual = compact.bases[path.record_index].observation(&path.path, 0);
            let expected = &expected[&path.path];
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.object, expected.object);
            assert_eq!(actual.bytes, expected.bytes);
            assert_eq!(actual.links, expected.links);
            assert_eq!(actual.modified_at, expected.modified_at);
            assert_eq!(actual.created_at, expected.created_at);
        }
        let (bases, _, _) = compact.into_bases();
        assert!(!bases.is_empty());
    }

    #[test]
    fn compact_paths_support_arbitrary_subdirectory_root() {
        let volume_root = (1u64 << 48) | 5;
        let users = (2u64 << 48) | 24;
        let zach = (3u64 << 48) | 25;
        let target_file = (4u64 << 48) | 26;
        let windows = (5u64 << 48) | 27;
        let other_file = (6u64 << 48) | 28;
        let mut names = Names::default();
        let utf16 = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        names
            .push(volume_root, users, &utf16("Users"), Win32, false)
            .unwrap();
        names
            .push(users, zach, &utf16("zach"), Win32, false)
            .unwrap();
        names
            .push(zach, target_file, &utf16("notes.txt"), Win32, false)
            .unwrap();
        names
            .push(volume_root, windows, &utf16("Windows"), Win32, false)
            .unwrap();
        names
            .push(windows, other_file, &utf16("other.bin"), Win32, false)
            .unwrap();
        names.finish();
        let mut positions = vec![usize::MAX; 29];
        positions[5] = 0;
        positions[24] = 1;
        positions[25] = 2;
        positions[26] = 3;
        positions[27] = 4;
        positions[28] = 5;
        let records = Records {
            bases: vec![
                base(volume_root, DIRECTORY),
                base(users, DIRECTORY),
                base(zach, DIRECTORY),
                base(target_file, 0),
                base(windows, DIRECTORY),
                base(other_file, 0),
            ],
            positions,
            names,
            unaccounted: 0,
            unknown_bitmap: 0,
        };
        let scoped_root = Path::new("C:\\Users\\zach");
        let paths = records.paths_under(zach, scoped_root).unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(paths[0].path, scoped_root);
        assert_eq!(paths[1].path, scoped_root.join("notes.txt"));
    }
}
