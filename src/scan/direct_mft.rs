//! Bounded raw-MFT queries. Pages are live observations, not snapshots.
//!
//! Callers must fence queries against a journal watermark or discard them on
//! changes, gaps, replacement, or restart. This does not compute aggregates,
//! prove name completeness, or provide a persistent index.
use std::{ffi::OsString, io, ops::ControlFlow};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Link {
    pub parent: u64,
    pub name: OsString,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Record {
    pub reference: u64,
    pub directory: bool,
    pub links: Vec<Link>,
}

/// One addressable slot; a gap must not be treated as an unused slot.
pub enum Slot {
    Unused,
    Extension,
    Record(Record),
}

/// A source must return an error for unreadable, corrupt, or unknown slots.
pub trait RecordSource {
    fn count(&self) -> u64;
    fn slot(&self, number: u64) -> io::Result<Slot>;
}

/// Read raw metadata after verifying allocation and the full sequence-bearing
/// reference. Parsed attribute fields may be incomplete and must not be used
/// as complete byte or name evidence without separate metadata verification.
pub fn read_raw_reference(
    mft: &ntfs_mft::RawMft<'_>,
    reference: u64,
) -> io::Result<ntfs_mft::RawMftEntry> {
    let number = reference & 0x0000_ffff_ffff_ffff;
    if number >= mft.record_count() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "MFT reference is unavailable",
        ));
    }
    match mft.bitmap_usage(number) {
        Some(true) => {}
        Some(false) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "MFT reference is unavailable",
            ));
        }
        None => return Err(io::Error::other("MFT allocation bitmap unavailable")),
    }
    let entry = mft
        .read_record(number)
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("allocated MFT record could not be read"))?;
    if !entry.is_used || entry.base_reference().is_some() || entry.file_reference.get() != reference
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "MFT reference is stale or not a base record",
        ));
    }
    Ok(entry)
}

impl RecordSource for ntfs_mft::RawMft<'_> {
    fn count(&self) -> u64 {
        self.record_count()
    }

    fn slot(&self, number: u64) -> io::Result<Slot> {
        match self.bitmap_usage(number) {
            Some(false) => return Ok(Slot::Unused),
            Some(true) => {}
            None => return Err(io::Error::other("MFT allocation bitmap unavailable")),
        }
        let entry = self
            .read_record(number)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("allocated MFT record could not be read"))?;
        if !entry.is_used {
            return Err(io::Error::other("MFT allocation changed during read"));
        }
        if entry.base_reference().is_some() {
            return Ok(Slot::Extension);
        }
        #[cfg(unix)]
        if entry.links.iter().any(|link| {
            link.namespace != ntfs_mft::FileNameNamespace::Dos
                && link.file_name.try_to_string().is_err()
        }) || (!entry.file_name.is_empty() && entry.file_name.try_to_string().is_err())
        {
            return Err(io::Error::other(
                "NTFS name cannot be represented on this host",
            ));
        }
        let mut links: Vec<Link> = entry
            .links
            .iter()
            .filter(|link| link.namespace != ntfs_mft::FileNameNamespace::Dos)
            .map(|link| Link {
                parent: link.parent_reference.get(),
                name: link.file_name.to_os_string(),
            })
            .collect();
        if !entry.file_name.is_empty() && entry.namespace != ntfs_mft::FileNameNamespace::Dos {
            let name = entry.file_name.to_os_string();
            if !links
                .iter()
                .any(|link| link.parent == entry.parent_reference.get() && link.name == name)
            {
                links.push(Link {
                    parent: entry.parent_reference.get(),
                    name,
                });
            }
        }
        // A name can occur in more than one NTFS namespace. Keep distinct
        // hard-link names while reporting the same parent/name pair only once.
        deduplicate_links(&mut links);
        Ok(Slot::Record(Record {
            reference: entry.file_reference.get(),
            directory: entry.is_directory,
            links,
        }))
    }
}

fn deduplicate_links(links: &mut Vec<Link>) {
    let mut seen = std::collections::HashSet::new();
    links.retain(|link| seen.insert((link.parent, link.name.clone())));
}

/// Read a base record and verify its complete file reference, including sequence.
pub fn read_reference(source: &impl RecordSource, reference: u64) -> io::Result<Record> {
    let number = reference & 0x0000_ffff_ffff_ffff;
    if number >= source.count() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "MFT reference is out of range",
        ));
    }
    match source.slot(number)? {
        Slot::Record(record) if record.reference == reference => Ok(record),
        _ => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "MFT reference is stale or not a base record",
        )),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Cursor {
    pub record: u64,
    pub link: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Child {
    pub reference: u64,
    pub directory: bool,
    pub name: OsString,
}

/// A page is bounded by both inspected records and returned links.
/// Names are provisional: extension attributes and concurrent writes may make
/// them incomplete. Neither exhaustion nor this API proves directory coverage.
pub struct Page {
    pub children: Vec<Child>,
    pub next: Option<Cursor>,
}

pub fn children_page(
    source: &impl RecordSource,
    parent: u64,
    mut cursor: Cursor,
    max_records: usize,
    max_children: usize,
    mut progress: impl FnMut() -> ControlFlow<()>,
) -> io::Result<Page> {
    if max_records == 0 || max_children == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "page bounds must be nonzero",
        ));
    }
    if !read_reference(source, parent)?.directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "parent is not a directory",
        ));
    }
    let end = source.count();
    if cursor.record > end || (cursor.record == end && cursor.link != 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cursor is out of range",
        ));
    }
    let mut children = Vec::new();
    let mut inspected = 0usize;
    while cursor.record < end && inspected < max_records {
        if progress().is_break() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "MFT query cancelled",
            ));
        }
        match source.slot(cursor.record)? {
            Slot::Record(record) => {
                if cursor.link > record.links.len() {
                    return Err(io::Error::other("MFT cursor became stale"));
                }
                while cursor.link < record.links.len() {
                    let link = &record.links[cursor.link];
                    cursor.link += 1;
                    // NTFS gives the volume root (record 5) a self-parented
                    // `.` name. It is not a directory entry and must not be
                    // exposed as a child or treated as a malformed path.
                    let root_self_link = parent & 0x0000_ffff_ffff_ffff == 5
                        && record.reference == parent
                        && record.directory
                        && link.name == std::ffi::OsStr::new(".");
                    if link.parent == parent && !root_self_link {
                        children.push(Child {
                            reference: record.reference,
                            directory: record.directory,
                            name: link.name.clone(),
                        });
                        if children.len() == max_children {
                            return Ok(Page {
                                children,
                                next: Some(cursor),
                            });
                        }
                    }
                }
            }
            Slot::Unused | Slot::Extension if cursor.link != 0 => {
                return Err(io::Error::other("MFT cursor became stale"));
            }
            _ => {}
        }
        cursor.record += 1;
        cursor.link = 0;
        inspected += 1;
    }
    Ok(Page {
        children,
        next: (cursor.record < end).then_some(cursor),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake(Vec<Option<Record>>);
    impl RecordSource for Fake {
        fn count(&self) -> u64 {
            self.0.len() as u64
        }
        fn slot(&self, number: u64) -> io::Result<Slot> {
            Ok(self.0[number as usize]
                .clone()
                .map_or(Slot::Unused, Slot::Record))
        }
    }
    fn reference(number: u64, sequence: u64) -> u64 {
        (sequence << 48) | number
    }
    fn link(parent: u64, name: &str) -> Link {
        Link {
            parent,
            name: name.into(),
        }
    }

    #[test]
    fn omits_only_the_ntfs_root_self_link() {
        let root = reference(5, 2);
        let other = reference(6, 1);
        let file = reference(7, 1);
        let mut slots = vec![None; 8];
        slots[5] = Some(Record {
            reference: root,
            directory: true,
            links: vec![link(root, ".")],
        });
        slots[6] = Some(Record {
            reference: other,
            directory: true,
            links: vec![link(root, "nested"), link(other, ".")],
        });
        slots[7] = Some(Record {
            reference: file,
            directory: false,
            links: vec![link(root, "file")],
        });
        let source = Fake(slots);
        let root_page = children_page(&source, root, Cursor::default(), 8, 8, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(
            root_page
                .children
                .iter()
                .map(|child| child.name.clone())
                .collect::<Vec<_>>(),
            [OsString::from("nested"), OsString::from("file")]
        );
        let other_page = children_page(&source, other, Cursor::default(), 8, 8, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(other_page.children[0].name, OsString::from("."));
    }

    #[test]
    fn verifies_sequences_and_paginates_all_links_without_duplicates() {
        let parent = reference(1, 4);
        let other = reference(2, 3);
        let file = reference(3, 8);
        let source = Fake(vec![
            None,
            Some(Record {
                reference: parent,
                directory: true,
                links: vec![],
            }),
            Some(Record {
                reference: other,
                directory: true,
                links: vec![],
            }),
            Some(Record {
                reference: file,
                directory: false,
                links: vec![
                    link(parent, "a"),
                    link(other, "elsewhere"),
                    link(parent, "b"),
                ],
            }),
        ]);
        assert_eq!(
            read_reference(&source, reference(3, 9)).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let mut cursor = Cursor::default();
        let mut names = Vec::new();
        loop {
            let page =
                children_page(&source, parent, cursor, 1, 1, || ControlFlow::Continue(())).unwrap();
            names.extend(page.children.into_iter().map(|child| child.name));
            match page.next {
                Some(next) => cursor = next,
                None => break,
            }
        }
        assert_eq!(names, [OsString::from("a"), OsString::from("b")]);
        assert_eq!(
            children_page(&source, parent, Cursor::default(), 1, 1, || {
                ControlFlow::Break(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::Interrupted
        );
    }

    #[test]
    fn unreadable_allocated_slot_is_not_silently_omitted() {
        struct Gap(Fake);
        impl RecordSource for Gap {
            fn count(&self) -> u64 {
                self.0.count()
            }
            fn slot(&self, n: u64) -> io::Result<Slot> {
                if n == 2 {
                    Err(io::Error::other("gap"))
                } else {
                    self.0.slot(n)
                }
            }
        }
        let parent = reference(1, 1);
        let source = Gap(Fake(vec![
            None,
            Some(Record {
                reference: parent,
                directory: true,
                links: vec![],
            }),
            None,
        ]));
        assert!(
            children_page(&source, parent, Cursor::default(), 3, 10, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }

    #[test]
    fn duplicate_namespace_names_are_deduplicated_without_losing_aliases() {
        let mut links = vec![link(1, "a"), link(1, "a"), link(1, "b"), link(2, "a")];
        deduplicate_links(&mut links);
        assert_eq!(links, vec![link(1, "a"), link(1, "b"), link(2, "a")]);
    }
}
