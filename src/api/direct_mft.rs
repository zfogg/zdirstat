//! Bounded, generation-fenced service queries over live MFT records.
//!
//! This boundary does not manufacture a revision from an unfenced MFT scan.
//! A production source must establish the identity of the volume and its
//! journal and detect all changes, gaps and replacement before it can return
//! a checkpoint. A source without that evidence must return an error.

use std::{io, ops::ControlFlow};

use crate::scan::direct_mft::{self, Child, Cursor, RecordSource};

const MAX_RECORDS: usize = 65_536;
const MAX_CHILDREN: usize = 1_024;
const MAX_NAME_BYTES: usize = 4_096;

/// A source-defined, process-scoped revision. All fields participate in the
/// comparison: a restarted provider, replaced volume, journal reset or any
/// relevant change must invalidate previously issued cursors.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub instance: [u8; 16],
    pub volume: [u8; 16],
    pub journal: u64,
    pub generation: u64,
}

/// A source supplies bounded raw reads and a verified scope and continuity
/// boundary. `checkpoint` must fail when continuity cannot be proven, rather
/// than return a value representing an unfenced observation.
pub trait FencedMft: RecordSource {
    fn checkpoint(&self) -> io::Result<Checkpoint>;

    /// Verify this full sequence-bearing reference remains within the root
    /// authorized for this source. Fail closed on ambiguous ancestry.
    fn authorize_directory(&self, reference: u64) -> io::Result<()>;
}

/// Bind a raw record reader to independently supplied continuity and scope
/// proofs. The closures must inspect the same pinned volume as `source`.
pub struct Guarded<S, C, A> {
    source: S,
    checkpoint: C,
    authorize: A,
}

/// Borrow an already opened MFT so its owner can keep the selected volume
/// pinned for the entire query.
pub struct Raw<'a, 'volume>(pub &'a ntfs_mft::RawMft<'volume>);

impl RecordSource for Raw<'_, '_> {
    fn count(&self) -> u64 {
        self.0.count()
    }
    fn slot(&self, number: u64) -> io::Result<direct_mft::Slot> {
        self.0.slot(number)
    }
}

impl<S, C, A> Guarded<S, C, A> {
    pub fn new(source: S, checkpoint: C, authorize: A) -> Self {
        Self {
            source,
            checkpoint,
            authorize,
        }
    }
}

impl<S: RecordSource, C, A> RecordSource for Guarded<S, C, A> {
    fn count(&self) -> u64 {
        self.source.count()
    }
    fn slot(&self, number: u64) -> io::Result<direct_mft::Slot> {
        self.source.slot(number)
    }
}

impl<S, C, A> FencedMft for Guarded<S, C, A>
where
    S: RecordSource,
    C: Fn() -> io::Result<Checkpoint>,
    A: Fn(u64) -> io::Result<()>,
{
    fn checkpoint(&self) -> io::Result<Checkpoint> {
        (self.checkpoint)()
    }
    fn authorize_directory(&self, reference: u64) -> io::Result<()> {
        (self.authorize)(reference)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryCursor {
    checkpoint: Checkpoint,
    parent: u64,
    next: Cursor,
}

/// The raw reader does not prove complete names or directory coverage. Results
/// are explicitly provisional even if the bounded scan reaches its end.
pub struct DirectoryPage {
    pub checkpoint: Checkpoint,
    pub children: Vec<Child>,
    pub next: Option<DirectoryCursor>,
}

/// Inspect a bounded number of records and return at most `max_children`
/// names. A changed or unavailable checkpoint rejects the entire page, so no
/// caller can mistake mixed live reads for one stable revision.
pub fn children<S: FencedMft>(
    source: &S,
    parent: u64,
    cursor: Option<&DirectoryCursor>,
    max_records: usize,
    max_children: usize,
    cancelled: impl FnMut() -> ControlFlow<()>,
) -> io::Result<DirectoryPage> {
    if !(1..=MAX_RECORDS).contains(&max_records) || !(1..=MAX_CHILDREN).contains(&max_children) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MFT query bounds",
        ));
    }
    let before = source.checkpoint()?;
    if cursor.is_some_and(|cursor| cursor.parent != parent || cursor.checkpoint != before) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT query cursor is stale",
        ));
    }
    source.authorize_directory(parent)?;
    let page = direct_mft::children_page(
        source,
        parent,
        cursor.map_or_else(Cursor::default, |cursor| cursor.next),
        max_records,
        max_children,
        cancelled,
    )?;
    if page
        .children
        .iter()
        .any(|child| child.name.len() > MAX_NAME_BYTES)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT name exceeds query limit",
        ));
    }
    if source.checkpoint()? != before {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "MFT changed during query",
        ));
    }
    let next = page.next.map(|next| DirectoryCursor {
        checkpoint: before.clone(),
        parent,
        next,
    });
    Ok(DirectoryPage {
        checkpoint: before,
        children: page.children,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::direct_mft::{Link, Record, Slot};
    use std::cell::Cell;

    struct Source {
        generation: Cell<u64>,
        change_during_read: Cell<bool>,
        allowed: Cell<bool>,
        continuity: Cell<bool>,
    }

    impl RecordSource for Source {
        fn count(&self) -> u64 {
            3
        }

        fn slot(&self, number: u64) -> io::Result<Slot> {
            if self.change_during_read.replace(false) {
                self.generation.set(self.generation.get() + 1);
            }
            Ok(match number {
                0 => Slot::Record(Record {
                    reference: 1_u64 << 48,
                    directory: true,
                    links: vec![],
                }),
                1 | 2 => Slot::Record(Record {
                    reference: (1_u64 << 48) | number,
                    directory: false,
                    links: vec![Link {
                        parent: 1_u64 << 48,
                        name: format!("file-{number}").into(),
                    }],
                }),
                _ => Slot::Unused,
            })
        }
    }

    impl FencedMft for Source {
        fn checkpoint(&self) -> io::Result<Checkpoint> {
            if !self.continuity.get() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "journal continuity unavailable",
                ));
            }
            Ok(Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 3,
                generation: self.generation.get(),
            })
        }
        fn authorize_directory(&self, _: u64) -> io::Result<()> {
            if self.allowed.get() {
                Ok(())
            } else {
                Err(io::Error::from(io::ErrorKind::PermissionDenied))
            }
        }
    }

    fn source() -> Source {
        Source {
            generation: Cell::new(1),
            change_during_read: Cell::new(false),
            allowed: Cell::new(true),
            continuity: Cell::new(true),
        }
    }

    #[test]
    fn pages_are_bounded_and_cursor_rejects_a_changed_generation() {
        let source = source();
        let parent = 1_u64 << 48;
        let first = children(&source, parent, None, 3, 1, || ControlFlow::Continue(())).unwrap();
        assert_eq!(first.children.len(), 1);
        let cursor = first.next.unwrap();
        let second = children(&source, parent, Some(&cursor), 3, 1, || {
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(second.children.len(), 1);
        assert_ne!(first.children[0].name, second.children[0].name);
        source.generation.set(2);
        assert!(
            children(&source, parent, Some(&cursor), 3, 1, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
        source.generation.set(1);
        assert!(
            children(&source, parent + 1, Some(&cursor), 3, 1, || {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }

    #[test]
    fn change_during_read_and_unauthorized_scope_never_return_a_page() {
        let source = source();
        let parent = 1_u64 << 48;
        source.change_during_read.set(true);
        assert!(children(&source, parent, None, 3, 2, || ControlFlow::Continue(())).is_err());
        source.allowed.set(false);
        assert_eq!(
            children(&source, parent, None, 3, 2, || ControlFlow::Continue(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        source.allowed.set(true);
        source.continuity.set(false);
        assert_eq!(
            children(&source, parent, None, 3, 2, || ControlFlow::Continue(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Unsupported
        );
    }

    #[test]
    fn cancellation_and_unbounded_requests_are_rejected() {
        let source = source();
        let parent = 1_u64 << 48;
        assert_eq!(
            children(&source, parent, None, 3, 2, || ControlFlow::Break(()))
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(
            children(&source, parent, None, MAX_RECORDS + 1, 2, || {
                ControlFlow::Continue(())
            })
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
