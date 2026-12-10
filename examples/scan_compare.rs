//! Compare native and MFT scan times on one already-mounted test tree.
use std::{ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::scan::NativeSnapshotProvider;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or("supply a scan root")?;
    let root = std::fs::canonicalize(root)?;
    for _ in 0..4 {
        for use_mft in [true, false] {
            let mut used_mft = false;
            let started = Instant::now();
            let observe = |event: zdirstat::scan::ScanEvent<'_>| {
                used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
                ControlFlow::Continue(())
            };
            let snapshot = if use_mft {
                NativeSnapshotProvider.scan_with_ntfs(&root, None, observe)?
            } else {
                NativeSnapshotProvider.scan(&root, None, observe)?
            };
            println!(
                "{} {:.4}s entries={} apparent={:?} allocated={:?} coverage={:?}",
                if used_mft { "mft" } else { "native" },
                started.elapsed().as_secs_f64(),
                snapshot.entries().len(),
                snapshot.root().subtree_bytes.apparent,
                snapshot.root().subtree_bytes.allocated,
                snapshot.root().coverage,
            );
            if use_mft && !used_mft {
                return Err("MFT unavailable; comparison would use fallback".into());
            }
        }
    }
    Ok(())
}
