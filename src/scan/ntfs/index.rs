//! Scoped NTFS directory-index discovery on a caller-supplied volume reader.
//!
//! An NTFS `$I30` index supplies names and MFT references without reading every
//! MFT record on the volume. These are live observations, not an atomic view:
//! callers must fence enumeration with journal evidence, reject gaps and
//! restarts, and inspect each record before using its sizes or timestamps.
//! Reparse points and DOS aliases are deliberately not resolved here.
use std::{
    io::{self, Read, Seek},
    ops::ControlFlow,
};

use fast_ntfs::{Ntfs, NtfsAttributeType, NtfsFileFlags, structured_values::NtfsFileNamespace};

fn is_root_self_link(parent: u64, child: u64, directory: bool, name: &[u16]) -> bool {
    super::record_number(parent) == super::ROOT_DIRECTORY_RECORD
        && child == parent
        && directory
        && name == [b'.' as u16]
}

/// The name namespace is preserved so callers can distinguish DOS aliases.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Namespace {
    Posix,
    Win32,
    Dos,
    Win32AndDos,
}

/// One directory-index entry whose target MFT reference was verified.
#[derive(Debug, Eq, PartialEq)]
pub struct Child {
    /// Full 48-bit record number and 16-bit sequence number.
    pub reference: u64,
    /// Native UTF-16 code units, including unpaired surrogates if present.
    pub name: Vec<u16>,
    pub namespace: Namespace,
    pub directory: bool,
}

/// Whether the index was exhausted or the consumer stopped early.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Visit {
    Complete,
    Stopped,
}

#[derive(Debug)]
struct DirectoryWalkError {
    reference: u64,
    source: io::Error,
}

impl std::fmt::Display for DirectoryWalkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NTFS directory {:#x}: {}", self.reference, self.source)
    }
}

impl std::error::Error for DirectoryWalkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

pub(super) fn directory_context(reference: u64, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        DirectoryWalkError {
            reference,
            source: error,
        },
    )
}

/// Reads a whole NTFS partition or image through `Read + Seek` on any host.
///
/// The reader must start at the partition's boot sector. The library may retain
/// index-node bookkeeping while visiting a directory; this API does not claim
/// a fixed process-memory bound. The callback can apply bounded backpressure.
pub struct DirectoryIndex<R> {
    ntfs: Ntfs,
    reader: R,
}

fn packed(number: u64, sequence: u16) -> u64 {
    (u64::from(sequence) << 48) | number
}

impl<R: Read + Seek> DirectoryIndex<R> {
    pub(crate) fn verify_extended_name(&mut self, parent: u64, child: &Child) -> io::Result<bool> {
        let number = super::record_number(child.reference);
        let file = self
            .ntfs
            .file(&mut self.reader, number)
            .map_err(io::Error::other)?;
        if !file.flags().contains(NtfsFileFlags::IN_USE)
            || packed(number, file.sequence_number()) != child.reference
            || file.is_directory() != child.directory
        {
            return Ok(false);
        }
        let mut matches = false;
        let mut attributes = file.attributes();
        while let Some(item) = attributes.next(&mut self.reader) {
            let item = item.map_err(io::Error::other)?;
            let attribute = item.to_attribute().map_err(io::Error::other)?;
            if attribute.ty().map_err(io::Error::other)? != NtfsAttributeType::FileName {
                continue;
            }
            let name = attribute.file_name_ref().map_err(io::Error::other)?;
            let reference = name.parent_directory_reference();
            if name.namespace() != NtfsFileNamespace::Dos
                && packed(reference.file_record_number(), reference.sequence_number()) == parent
                && name.name().u16_iter().eq(child.name.iter().copied())
            {
                matches = true;
            }
        }
        Ok(matches)
    }

    pub fn new(mut reader: R) -> io::Result<Self> {
        let ntfs = Ntfs::new(&mut reader).map_err(io::Error::other)?;
        Ok(Self { ntfs, reader })
    }

    /// NTFS boot-sector serial number, useful for checking the selected volume.
    pub fn volume_serial(&self) -> u64 {
        self.ntfs.serial_number()
    }

    #[cfg(any(windows, all(test, target_os = "linux")))]
    pub(crate) fn verify_volume_serial(&self, expected: u64) -> io::Result<()> {
        if self.volume_serial() != expected {
            return Err(io::Error::other("NTFS extended-name volume changed"));
        }
        Ok(())
    }

    pub fn root_reference(&mut self) -> io::Result<u64> {
        let root = self
            .ntfs
            .root_directory(&mut self.reader)
            .map_err(io::Error::other)?;
        if !root.flags().contains(NtfsFileFlags::IN_USE) || !root.is_directory() {
            return Err(io::Error::other("NTFS root directory is unavailable"));
        }
        Ok(packed(root.file_record_number(), root.sequence_number()))
    }

    /// Visit children in NTFS index order without accumulating them in this
    /// layer. Callback cancellation is separate from scan cancellation; neither
    /// early stop proves complete directory coverage.
    pub fn visit_children(
        &mut self,
        parent: u64,
        cancelled: impl FnMut() -> bool,
        visit: impl FnMut(Child) -> ControlFlow<()>,
    ) -> io::Result<Visit> {
        self.visit_children_impl(parent, true, cancelled, visit)
    }

    // The staged scanner verifies each target against its MFT record before
    // accepting it; it must also report vanished targets as incomplete.
    pub(crate) fn visit_children_for_mft_verification(
        &mut self,
        parent: u64,
        cancelled: impl FnMut() -> bool,
        visit: impl FnMut(Child) -> ControlFlow<()>,
    ) -> io::Result<Visit> {
        self.visit_children_impl(parent, false, cancelled, visit)
    }

    fn visit_children_impl(
        &mut self,
        parent: u64,
        verify_target: bool,
        cancelled: impl FnMut() -> bool,
        visit: impl FnMut(Child) -> ControlFlow<()>,
    ) -> io::Result<Visit> {
        self.visit_children_hooked(
            parent,
            verify_target,
            cancelled,
            || Ok(()),
            || Ok(()),
            || Ok(()),
            visit,
        )
    }

    /// The credit callback runs before every raw index read, including reads
    /// that yield no key or the end marker. `skipped` and `finished` consume
    /// those credits; a child callback consumes the credit for a keyed entry.
    #[allow(
        dead_code,
        reason = "used by the continuity-backed native stream factory"
    )]
    pub(crate) fn visit_children_with_credits(
        &mut self,
        parent: u64,
        cancelled: impl FnMut() -> bool,
        credit: impl FnMut() -> io::Result<()>,
        skipped: impl FnMut() -> io::Result<()>,
        finished: impl FnMut() -> io::Result<()>,
        visit: impl FnMut(Child) -> ControlFlow<()>,
    ) -> io::Result<Visit> {
        self.visit_children_hooked(parent, true, cancelled, credit, skipped, finished, visit)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reader policy and callbacks are independent"
    )]
    fn visit_children_hooked(
        &mut self,
        parent: u64,
        verify_target: bool,
        mut cancelled: impl FnMut() -> bool,
        mut credit: impl FnMut() -> io::Result<()>,
        mut skipped: impl FnMut() -> io::Result<()>,
        mut finished: impl FnMut() -> io::Result<()>,
        mut visit: impl FnMut(Child) -> ControlFlow<()>,
    ) -> io::Result<Visit> {
        let number = super::record_number(parent);
        let sequence = (parent >> 48) as u16;
        let directory = self
            .ntfs
            .file(&mut self.reader, number)
            .map_err(io::Error::other)?;
        if !directory.flags().contains(NtfsFileFlags::IN_USE)
            || !directory.is_directory()
            || directory.sequence_number() != sequence
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "stale NTFS directory reference",
            ));
        }
        let index = directory
            .directory_index(&mut self.reader)
            .map_err(io::Error::other)?;
        let mut entries = index.entries();
        let mut resolver = if verify_target {
            Some(
                self.ntfs
                    .file_resolver(&mut self.reader)
                    .map_err(io::Error::other)?,
            )
        } else {
            None
        };
        loop {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS directory visit cancelled",
                ));
            }
            credit()?;
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "NTFS directory visit cancelled",
                ));
            }
            let Some(entry) = entries.next(&mut self.reader) else {
                finished()?;
                return Ok(Visit::Complete);
            };
            let entry = entry.map_err(io::Error::other)?;
            let Some(key) = entry.key() else {
                skipped()?;
                continue;
            };
            let key = key.map_err(io::Error::other)?;
            let indexed_parent = key.parent_directory_reference();
            if packed(
                indexed_parent.file_record_number(),
                indexed_parent.sequence_number(),
            ) != parent
            {
                return Err(io::Error::other(
                    "NTFS directory index has a stale parent reference",
                ));
            }
            let reference = entry.file_reference();
            let number = reference.file_record_number();
            let sequence = reference.sequence_number();
            let indexed_directory = key.is_directory();
            let namespace = match key.namespace() {
                NtfsFileNamespace::Posix => Namespace::Posix,
                NtfsFileNamespace::Win32 => Namespace::Win32,
                NtfsFileNamespace::Dos => Namespace::Dos,
                NtfsFileNamespace::Win32AndDos => Namespace::Win32AndDos,
            };
            let name: Vec<u16> = key.name().u16_iter().collect();
            // The volume root's index includes its self-parented `.` record.
            // It is not a child; still return the credit consumed by the
            // index entry so bounded stream consumers can make progress.
            if is_root_self_link(parent, packed(number, sequence), indexed_directory, &name) {
                skipped()?;
                continue;
            }
            if let Some(resolver) = &mut resolver {
                let valid = resolver
                    .with_file(&mut self.reader, number, |file, _| {
                        file.flags().contains(NtfsFileFlags::IN_USE)
                            && file.sequence_number() == sequence
                            && file.is_directory() == indexed_directory
                    })
                    .map_err(io::Error::other)?;
                if !valid {
                    return Err(io::Error::other(
                        "NTFS directory index has a stale child reference",
                    ));
                }
            }
            if visit(Child {
                reference: packed(number, sequence),
                name,
                namespace,
                directory: indexed_directory,
            })
            .is_break()
            {
                return Ok(Visit::Stopped);
            }
        }
    }
    /// Walk directories with a bounded queue. The visitor owns each observation
    /// and decides whether to descend by returning a token for the child. A
    /// full queue is an error: silently skipping a subtree would claim false
    /// completeness. Tokens allow callers to retain their own path or node IDs.
    pub fn walk<T>(
        &mut self,
        root: u64,
        root_token: T,
        max_pending: usize,
        cancelled: impl FnMut() -> bool,
        visit: impl FnMut(&T, Child) -> io::Result<Option<T>>,
    ) -> io::Result<()> {
        self.walk_impl(root, root_token, max_pending, true, cancelled, visit)
    }

    // Only the scoped MFT collector may use this path. Its callback must
    // verify every child against the MFT before publication, and every
    // directory before descent; provisional file jobs may be queued for
    // worker verification. DOS aliases and reserved records may be ignored.
    pub(crate) fn walk_for_mft_verification<T>(
        &mut self,
        root: u64,
        root_token: T,
        max_pending: usize,
        cancelled: impl FnMut() -> bool,
        visit: impl FnMut(&T, Child) -> io::Result<Option<T>>,
    ) -> io::Result<()> {
        self.walk_impl(root, root_token, max_pending, false, cancelled, visit)
    }

    fn walk_impl<T>(
        &mut self,
        root: u64,
        root_token: T,
        max_pending: usize,
        verify_target: bool,
        mut cancelled: impl FnMut() -> bool,
        mut visit: impl FnMut(&T, Child) -> io::Result<Option<T>>,
    ) -> io::Result<()> {
        if max_pending == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory queue bound must be nonzero",
            ));
        }
        let mut pending = std::collections::VecDeque::from([(root, root_token)]);
        while let Some((parent, token)) = pending.pop_front() {
            let mut failure = None;
            self.visit_children_impl(parent, verify_target, &mut cancelled, |child| {
                let reference = child.reference;
                let directory = child.directory;
                match visit(&token, child) {
                    Ok(Some(_next)) if !directory => {
                        failure = Some(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "cannot descend into a file",
                        ));
                        ControlFlow::Break(())
                    }
                    Ok(Some(next)) if pending.len() == max_pending => {
                        drop(next);
                        failure = Some(io::Error::other("NTFS directory queue limit exceeded"));
                        ControlFlow::Break(())
                    }
                    Ok(Some(next)) => {
                        if let Err(error) = pending.try_reserve(1) {
                            failure = Some(io::Error::other(error));
                            return ControlFlow::Break(());
                        }
                        pending.push_back((reference, next));
                        ControlFlow::Continue(())
                    }
                    Ok(None) => ControlFlow::Continue(()),
                    Err(error) => {
                        failure = Some(error);
                        ControlFlow::Break(())
                    }
                }
            })
            .map_err(|error| directory_context(parent, error))?;
            if let Some(error) = failure {
                return Err(error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_only_the_sequence_matched_volume_root_self_link() {
        let root = (3_u64 << 48) | 5;
        assert!(is_root_self_link(root, root, true, &[46]));
        assert!(!is_root_self_link(root, root + (1 << 48), true, &[46]));
        assert!(!is_root_self_link(root, root, false, &[46]));
        assert!(!is_root_self_link(root, root, true, &[46, 46]));
        let other = (3_u64 << 48) | 6;
        assert!(!is_root_self_link(other, other, true, &[46]));
    }

    #[test]
    fn rejects_an_invalid_volume() {
        assert!(DirectoryIndex::new(io::Cursor::new(vec![0; 4096])).is_err());
    }
}
