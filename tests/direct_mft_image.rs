//! Opt-in direct-query check against an unmounted, immutable NTFS image.
#![cfg(target_os = "linux")]

use std::{cell::Cell, ops::ControlFlow, path::Path};

use zdirstat::{
    api::direct_mft::{Checkpoint, DirectContinuity, Guarded, Raw, children},
    scan::{direct_mft::RecordSource, ntfs_index::DirectoryIndex},
};

#[test]
#[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE with the sample fixture"]
fn bounded_direct_queries_reject_a_changed_generation_on_ntfs_image() {
    let image = std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").expect("NTFS fixture path");
    let volume = ntfs_mft::Volume::from_device_path(&image).unwrap();
    let mft = volume.raw_mft().unwrap();
    let mut index = DirectoryIndex::new(std::fs::File::open(&image).unwrap()).unwrap();
    let volume_root = index.root_reference().unwrap();
    let mut sample = None;
    index
        .visit_children(
            volume_root,
            || false,
            |child| {
                if child.directory
                    && String::from_utf16(&child.name).ok().as_deref() == Some("sample")
                {
                    sample = Some(child.reference);
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
    let sample = sample.expect("sample directory missing from fixture");
    let generation = Cell::new(1);
    // This synthetic checkpoint is meaningful only for the unchanged,
    // unmounted fixture; it does not prove continuity on a live volume.
    let source = Guarded::new(
        Raw(&mft),
        || {
            Ok(Checkpoint {
                instance: [1; 16],
                volume: [2; 16],
                journal: 1,
                generation: generation.get(),
                continuity: DirectContinuity::Fenced,
            })
        },
        |reference, path: &Path| {
            if reference == sample && path == Path::new("/sample") {
                Ok(())
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            }
        },
    );

    let mut cursor = None;
    let mut found = false;
    let mut pages = 0;
    loop {
        let page = children(
            &source,
            sample,
            Path::new("/sample"),
            cursor.as_ref(),
            64,
            2,
            || ControlFlow::Continue(()),
        )
        .unwrap();
        assert!(page.children.len() <= 2);
        found |= page
            .children
            .iter()
            .any(|child| child.name == "hello.txt" && !child.directory);
        pages += 1;
        assert!(pages <= (mft.count() as usize / 64 + 128));
        if let Some(next) = page.next {
            // A continuation must never silently cross generations.
            generation.set(2);
            assert!(
                children(
                    &source,
                    sample,
                    Path::new("/sample"),
                    Some(&next),
                    64,
                    2,
                    || { ControlFlow::Continue(()) }
                )
                .is_err()
            );
            generation.set(1);
            cursor = Some(next);
        } else {
            break;
        }
    }
    assert!(found, "fixture file was not returned by the direct reader");
    assert!(pages > 1, "fixture did not exercise continuation");
}
