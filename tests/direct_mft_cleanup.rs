use std::{cell::Cell, io, ops::ControlFlow, path::Path};

use zdirstat::{
    api::direct_mft::{
        Checkpoint, DirectContinuity, DirectoryNode, DirectorySource, FencedMft, IdentityCache,
        LinkIdentity, MemoryFrontier, MetadataSource, SourcePage, Traversal,
    },
    scan::{Observation, direct_mft::Child},
};

struct FailingMetadata {
    released: Cell<Option<u64>>,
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
