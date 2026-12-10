//! Compare native and MFT scan times on one already-mounted test tree.
use std::{ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::scan::NativeSnapshotProvider;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = args.next().map(PathBuf::from).ok_or("supply a scan root")?;
    let mode = args.next().unwrap_or_else(|| "both".into());
    let iterations: usize = args
        .next()
        .map(|value| value.to_string_lossy().parse())
        .transpose()?
        .unwrap_or(4);
    let providers: &[bool] = match mode.to_str() {
        Some("both") => &[true, false],
        Some("mft") => &[true],
        Some("walk") => &[false],
        _ => return Err("mode must be both, mft, or walk".into()),
    };
    if iterations == 0 || args.next().is_some() {
        return Err("supply a positive iteration count and no extra arguments".into());
    }
    let root = std::fs::canonicalize(root)?;
    for _ in 0..iterations {
        for &use_mft in providers {
            let mut used_mft = false;
            let mut last_mft_report = 0;
            let mut discovery_events = 0usize;
            let started = Instant::now();
            let observe = |event: zdirstat::scan::ScanEvent<'_>| {
                used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
                if matches!(event, zdirstat::scan::ScanEvent::Discovering) {
                    discovery_events += 1;
                    if discovery_events.is_multiple_of(100) {
                        eprintln!(
                            "discovery checkpoint {discovery_events} after {:.4}s",
                            started.elapsed().as_secs_f64()
                        );
                    }
                }
                if let zdirstat::scan::ScanEvent::MftProgress {
                    processed, total, ..
                } = event
                {
                    if processed.saturating_sub(last_mft_report) >= 1_000_000 || processed == total
                    {
                        eprintln!(
                            "MFT records {processed}/{total} after {:.4}s",
                            started.elapsed().as_secs_f64()
                        );
                        last_mft_report = processed;
                    }
                }
                if matches!(event, zdirstat::scan::ScanEvent::Fallback) {
                    eprintln!(
                        "NTFS provider fell back to native traversal after {:.4}s",
                        started.elapsed().as_secs_f64()
                    );
                    if use_mft {
                        return ControlFlow::Break(());
                    }
                }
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
