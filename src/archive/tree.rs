use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use crate::snapshot::{
    ArchiveInfo, ByteAttribution, ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind,
    ScanIssue, Snapshot, SnapshotTimes,
};

use super::{ArchiveError, ArchiveLimits};

pub(super) struct Member {
    pub kind: EntryKind,
    pub length: u64,
    pub modified: Option<SystemTime>,
    pub compressed: Option<u64>,
}

pub(super) struct Tree {
    pub limits: ArchiveLimits,
    members: BTreeMap<PathBuf, Option<Member>>,
    issues: Vec<ScanIssue>,
    incomplete: BTreeSet<PathBuf>,
    records: usize,
    path_bytes: u64,
}

impl Tree {
    pub fn new(limits: ArchiveLimits) -> Self {
        Self {
            limits,
            members: BTreeMap::from([(PathBuf::new(), None)]),
            issues: Vec::new(),
            incomplete: BTreeSet::new(),
            records: 0,
            path_bytes: 0,
        }
    }

    pub fn record(&mut self) -> Result<(), ArchiveError> {
        if self.records >= self.limits.max_entries {
            return Err(ArchiveError::Limit("archive record count"));
        }
        self.records += 1;
        Ok(())
    }

    pub fn member_length(&self, length: u64) -> Result<(), ArchiveError> {
        if length > self.limits.max_member_bytes {
            return Err(ArchiveError::Limit("member length"));
        }
        Ok(())
    }

    pub fn add(&mut self, raw: &[u8], member: Member) -> Result<(), ArchiveError> {
        self.member_length(member.length)?;
        let Some(path) = virtual_path(raw, self.limits)? else {
            let label = PathBuf::from(escaped_component(raw));
            return self.warn(label, Path::new(""), "unsafe or empty archive member path");
        };
        if path.as_os_str().is_empty() && member.kind != EntryKind::Directory {
            return self.warn(
                path,
                Path::new(""),
                "archive root record is not a directory",
            );
        }
        if let Some(current) = self.members.get_mut(&path) {
            if current.is_none() && member.kind == EntryKind::Directory {
                *current = Some(member);
                return Ok(());
            }
            let parent = path.parent().unwrap_or(Path::new("")).to_owned();
            return self.warn(path, &parent, "duplicate or conflicting archive member");
        }
        let mut missing = Vec::new();
        for parent in path.ancestors().skip(1) {
            match self.members.get(parent) {
                Some(Some(entry)) if entry.kind != EntryKind::Directory => {
                    let containing = parent.parent().unwrap_or(Path::new("")).to_owned();
                    return self.warn(
                        path,
                        &containing,
                        "archive member parent is not a directory",
                    );
                }
                Some(_) => break,
                None => missing.push(parent.to_owned()),
            }
        }
        // The virtual root is stored but does not consume an entry slot.
        if missing.len()
            >= self
                .limits
                .max_entries
                .saturating_sub(self.members.len() - 1)
        {
            return Err(ArchiveError::Limit("virtual entry count"));
        }
        for parent in missing.into_iter().rev() {
            self.charge_path(&parent)?;
            self.members.insert(parent, None);
        }
        self.charge_path(&path)?;
        self.members.insert(path, Some(member));
        Ok(())
    }

    fn warn(&mut self, path: PathBuf, affected: &Path, message: &str) -> Result<(), ArchiveError> {
        self.charge_path(&path)?;
        self.incomplete.insert(affected.to_owned());
        self.issues.push(ScanIssue {
            path,
            kind: io::ErrorKind::InvalidData,
            message: message.into(),
        });
        Ok(())
    }

    fn charge_path(&mut self, path: &Path) -> Result<(), ArchiveError> {
        self.path_bytes = self
            .path_bytes
            .checked_add(path.as_os_str().len() as u64)
            .filter(|&bytes| bytes <= self.limits.max_metadata_bytes)
            .ok_or(ArchiveError::Limit("virtual path storage"))?;
        Ok(())
    }

    pub fn finish(
        self,
        container: PathBuf,
        container_bytes: u64,
        started: SystemTime,
    ) -> Result<Snapshot, ArchiveError> {
        let ids: BTreeMap<_, _> = self
            .members
            .keys()
            .enumerate()
            .map(|(index, path)| (path.as_path(), EntryId(index as u64)))
            .collect();
        let mut compressed_bytes = BTreeMap::new();
        let mut entries = Vec::with_capacity(ids.len());
        let mut totals = vec![0_u64; ids.len()];
        for (path, member) in &self.members {
            let id = ids[path.as_path()];
            let kind = member.as_ref().map_or(EntryKind::Directory, |row| row.kind);
            let size = member.as_ref().map_or(0, |row| row.length);
            let file = kind == EntryKind::File;
            if file && let Some(bytes) = member.as_ref().and_then(|row| row.compressed) {
                compressed_bytes.insert(id, bytes);
            }
            totals[id.0 as usize] = if file { size } else { 0 };
            entries.push(Entry {
                id,
                parent: path.parent().map(|parent| ids[parent]),
                path: path.clone(),
                kind,
                object: None,
                observed_bytes: sizes(Bytes::Known(size)),
                subtree_bytes: sizes(Bytes::Unknown),
                descendants: Counts::default(),
                observed_at: Some(started),
                modified_at: member.as_ref().and_then(|row| row.modified),
                created_at: None,
                coverage: if self.incomplete.contains(path) {
                    Coverage::Partial
                } else {
                    Coverage::Complete
                },
                stale: false,
            });
        }
        // A path sorts before all of its descendants, so one reverse pass rolls up the tree.
        for index in (0..entries.len()).rev() {
            let entry = &mut entries[index];
            let partial = entry.coverage == Coverage::Partial;
            entry.subtree_bytes.apparent = if partial {
                Bytes::Partial(totals[index])
            } else {
                Bytes::Known(totals[index])
            };
            if let Some(parent) = entry.parent.map(|id| id.0 as usize) {
                let files = entry.descendants.files + u64::from(entry.kind == EntryKind::File);
                let directories =
                    entry.descendants.directories + u64::from(entry.kind == EntryKind::Directory);
                entries[parent].descendants.files += files;
                entries[parent].descendants.directories += directories;
                if partial {
                    entries[parent].coverage = Coverage::Partial;
                }
                totals[parent] = totals[parent]
                    .checked_add(totals[index])
                    .ok_or(ArchiveError::Limit("total apparent bytes"))?;
            }
        }
        let finished = SystemTime::now();
        Snapshot::new(
            EntryId(0),
            entries,
            SnapshotTimes {
                started_at: started,
                finished_at: finished,
                reference_at: finished,
            },
            ByteAttribution::PerPath,
            self.issues,
        )
        .map(|snapshot| {
            snapshot.with_archive(ArchiveInfo {
                container,
                container_bytes,
                compressed_bytes,
            })
        })
        .map_err(|error| ArchiveError::corrupt(error.to_string()))
    }
}

fn sizes(apparent: Bytes) -> ByteSizes {
    ByteSizes {
        apparent,
        allocated: Bytes::Unknown,
    }
}

fn virtual_path(raw: &[u8], limits: ArchiveLimits) -> Result<Option<PathBuf>, ArchiveError> {
    if raw.len() > limits.max_path_bytes {
        return Err(ArchiveError::Limit("member path length"));
    }
    if raw.is_empty() || raw.starts_with(b"/") || raw.contains(&b'\\') || raw.contains(&0) {
        return Ok(None);
    }
    let mut path = PathBuf::new();
    for (depth, part) in raw
        .split(|&byte| byte == b'/')
        .filter(|part| !part.is_empty() && *part != b".")
        .enumerate()
    {
        if depth == limits.max_depth {
            return Err(ArchiveError::Limit("member path depth"));
        }
        if part == b".." || (depth == 0 && matches!(part, [b'a'..=b'z' | b'A'..=b'Z', b':', ..])) {
            return Ok(None);
        }
        path.push(escaped_component(part));
    }
    Ok(Some(path))
}

// Encode raw bytes and Windows path syntax without a lossy decode or an alias with
// an actual percent sequence. Each returned string is a single virtual component.
fn escaped_component(raw: &[u8]) -> String {
    let mut output = String::new();
    for chunk in raw.utf8_chunks() {
        for character in chunk.valid().chars() {
            if character.is_control() || matches!(character, '%' | ':' | '/' | '\\') {
                for byte in character.encode_utf8(&mut [0; 4]).as_bytes() {
                    write!(&mut output, "%{byte:02X}").unwrap();
                }
            } else {
                output.push(character);
            }
        }
        for byte in chunk.invalid() {
            write!(&mut output, "%{byte:02X}").unwrap();
        }
    }
    output
}
