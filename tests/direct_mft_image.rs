//! Opt-in direct-query check against an unmounted, immutable NTFS image.
#![cfg(target_os = "linux")]

use std::{cell::Cell, ops::ControlFlow, path::Path};

use zdirstat::{
    api::direct::mft::{Checkpoint, DirectContinuity, Guarded, Raw, children},
    scan::{
        direct::mft::{RecordSource, read_reference},
        ntfs::index::DirectoryIndex,
    },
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

    let outside = children(&source, sample, Path::new("/outside"), None, 64, 2, || {
        ControlFlow::Continue(())
    });
    assert_eq!(
        outside.err().unwrap().kind(),
        std::io::ErrorKind::PermissionDenied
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
        for child in &page.children {
            if child.name == "hello.txt" && !child.directory {
                let record = read_reference(&Raw(&mft), child.reference).unwrap();
                assert_eq!(record.reference, child.reference);
                assert!(
                    record
                        .links
                        .iter()
                        .any(|link| link.parent == sample && link.name == child.name)
                );
                let stale_sequence = child.reference ^ (1_u64 << 48);
                assert_eq!(
                    read_reference(&Raw(&mft), stale_sequence)
                        .unwrap_err()
                        .kind(),
                    std::io::ErrorKind::NotFound
                );
                found = true;
            }
        }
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
