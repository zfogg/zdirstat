use std::{cell::Cell, io, ops::ControlFlow, path::Path, rc::Rc, time::SystemTime};

use zdirstat::{
    api::direct::mft::{
        Checkpoint, DirectContinuity, DirectoryNode, DirectorySource, FencedMft, IdentityCache,
        LinkIdentity, MemoryFrontier, MetadataSource, QuerySession, SourcePage, Traversal,
    },
    scan::{Observation, direct_mft::Child},
    snapshot::{ByteSizes, Bytes, EntryKind},
};

struct FailingMetadata {
    released: Cell<Option<u64>>,
}

struct CheckpointFailure {
    calls: Rc<Cell<usize>>,
    fail_at: Option<usize>,
    released: Rc<Cell<Option<u64>>>,
}

impl DirectorySource for CheckpointFailure {
    type Position = u64;

    fn release_position(&self, position: &u64) {
        self.released.set(Some(*position));
    }

    fn page(
        &self,
        _parent: u64,
        _position: Option<&u64>,
        _max_work: usize,
        _max_children: usize,
        _cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<u64>> {
        Ok(SourcePage {
            children: vec![Child {
                reference: 2,
                directory: false,
                name: "file".into(),
            }],
            next: Some(42),
        })
    }
}

impl FencedMft for CheckpointFailure {
    fn checkpoint(&self) -> io::Result<Checkpoint> {
        let call = self.calls.get() + 1;
        self.calls.set(call);
        let mut value = checkpoint();
        if self.fail_at.is_some_and(|limit| call >= limit) {
            value.generation += 1;
        }
        Ok(value)
    }

    fn authorize_directory(&self, _reference: u64, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

impl MetadataSource for CheckpointFailure {
    fn authorize_path(&self, _parent: u64, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn observation(&self, path: &Path, link: &LinkIdentity) -> io::Result<Observation> {
        Ok(Observation {
            path: path.join(&link.name),
            kind: EntryKind::File,
            object: None,
            links: Some(1),
            bytes: ByteSizes {
                apparent: Bytes::Known(1),
                allocated: Bytes::Known(1),
            },
            observed_at: SystemTime::now(),
            modified_at: None,
            created_at: None,
        })
    }
}

#[test]
fn changed_checkpoint_after_page_preparation_releases_the_continuation() {
    fn run(fail_at: Option<usize>) -> (usize, Option<u64>, bool) {
        let calls = Rc::new(Cell::new(0));
        let released = Rc::new(Cell::new(None));
        let source = CheckpointFailure {
            calls: calls.clone(),
            fail_at,
            released: released.clone(),
        };
        let root = DirectoryNode {
            reference: 1,
            id: 1,
            path: std::env::current_dir().unwrap(),
        };
        let mut session =
            QuerySession::new(source, root, MemoryFrontier::new(8).unwrap(), 8).unwrap();
        let result = session.page(1, None, 8, 8, || ControlFlow::Continue(()));
        (calls.get(), released.get(), result.is_ok())
    }

    let (last_check, released, success) = run(None);
    assert!(success);
    assert_eq!(released, None);
    let (_, released, success) = run(Some(last_check));
    assert!(!success);
    assert_eq!(released, Some(42));
}

fn checkpoint() -> Checkpoint {
    Checkpoint {
        instance: [1; 16],
        volume: [2; 16],
        journal: 1,
        generation: 1,
        continuity: DirectContinuity::Observed,
    }
}

impl DirectorySource for FailingMetadata {
    type Position = u64;

    fn release_position(&self, position: &u64) {
        self.released.set(Some(*position));
    }

    fn page(
        &self,
        _parent: u64,
        _position: Option<&u64>,
        _max_work: usize,
        _max_children: usize,
        _cancelled: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> io::Result<SourcePage<u64>> {
        Ok(SourcePage {
            children: vec![Child {
                reference: 2,
                directory: false,
                name: "file".into(),
            }],
            next: Some(42),
        })
    }
}

impl FencedMft for FailingMetadata {
    fn checkpoint(&self) -> io::Result<Checkpoint> {
        Ok(checkpoint())
    }

    fn authorize_directory(&self, _reference: u64, _path: &Path) -> io::Result<()> {
        Ok(())
    }
}

impl MetadataSource for FailingMetadata {
    fn authorize_path(&self, _parent: u64, _path: &Path) -> io::Result<()> {
        Ok(())
    }

    fn observation(&self, _path: &Path, _link: &LinkIdentity) -> io::Result<Observation> {
        Err(io::Error::other("metadata became unavailable"))
    }
}

#[test]
fn failed_metadata_read_releases_the_directory_continuation() {
    let source = FailingMetadata {
        released: Cell::new(None),
    };
    let root = DirectoryNode {
        reference: 1,
        id: 1,
        path: std::env::current_dir().unwrap(),
    };
    let mut traversal =
        Traversal::new(checkpoint(), root, MemoryFrontier::new(8).unwrap()).unwrap();
    let mut identities = IdentityCache::new(checkpoint(), 8, 1024).unwrap();
    assert!(
        traversal
            .observed_directory_page(&source, &mut identities, 1, None, 8, 8, || {
                ControlFlow::Continue(())
            })
            .is_err()
    );
    assert_eq!(source.released.get(), Some(42));
}
