//! Compare native and MFT scan times on one already-mounted test tree.
use std::{ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::scan::{DustSnapshotProvider, NativeSnapshotProvider};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = args.next().map(PathBuf::from).ok_or("supply a scan root")?;
    let mode = args.next().unwrap_or_else(|| "both".into());
    let iterations: usize = args
        .next()
        .map(|value| value.to_string_lossy().parse())
        .transpose()?
        .unwrap_or(4);
    let allow_fallback = mode.to_str() == Some("auto");
    let dust_walk = mode.to_str() == Some("dust-walk");
    let providers: &[bool] = match mode.to_str() {
        Some("both") => &[true, false],
        Some("mft") => &[true],
        Some("auto") => &[true],
        Some("walk") => &[false],
        Some("dust-walk") => &[],
        _ => return Err("mode must be both, mft, auto, walk, or dust-walk".into()),
    };
    if iterations == 0 || args.next().is_some() {
        return Err("supply a positive iteration count and no extra arguments".into());
    }
    let root = std::fs::canonicalize(root)?;
    for _ in 0..iterations {
        if dust_walk {
            let started = Instant::now();
            let snapshot = DustSnapshotProvider
                .dust_try_open(&root)?
                .ok_or("Dust-backed scan required fallback")?;
            println!(
                "dust-walk {:.4}s entries={} apparent={:?} allocated={:?} coverage={:?}",
                started.elapsed().as_secs_f64(),
                snapshot.entries().len(),
                snapshot.root().subtree_bytes.apparent,
                snapshot.root().subtree_bytes.allocated,
                snapshot.root().coverage,
            );
            continue;
        }
        for &use_mft in providers {
            let mut used_mft = false;
            let mut provider = None;
            let mut last_mft_report = 0;
            let mut discovery_events = 0usize;
            let mut directories = 0usize;
            let mut files = 0usize;
            let started = Instant::now();
            let observe = |event: zdirstat::scan::ScanEvent<'_>| {
                used_mft |= matches!(event, zdirstat::scan::ScanEvent::Provider("ntfs-mft"));
                if let zdirstat::scan::ScanEvent::Provider(name) = event {
                    provider = Some(name);
                }
                if matches!(event, zdirstat::scan::ScanEvent::Discovering) {
                    discovery_events += 1;
                    if discovery_events.is_multiple_of(100) {
                        eprintln!(
                            "discovery checkpoint {discovery_events} after {:.4}s",
                            started.elapsed().as_secs_f64()
                        );
                    }
                }
                if matches!(event, zdirstat::scan::ScanEvent::DirectoryFinished { .. }) {
                    directories += 1;
                }
                if matches!(event, zdirstat::scan::ScanEvent::FileFound) {
                    files += 1;
                }
                if matches!(event, zdirstat::scan::ScanEvent::TraversalFinished) {
                    eprintln!(
                        "traversal finished after {:.4}s, {directories} directories, {files} files",
                        started.elapsed().as_secs_f64()
                    );
                }
                if let zdirstat::scan::ScanEvent::MftProgress {
                    processed, total, ..
                } = event
                    && (processed.saturating_sub(last_mft_report) >= 1_000_000
                        || processed == total)
                {
                    eprintln!(
                        "MFT records {processed}/{total} after {:.4}s",
                        started.elapsed().as_secs_f64()
                    );
                    last_mft_report = processed;
                }
                if matches!(event, zdirstat::scan::ScanEvent::Fallback) {
                    eprintln!(
                        "NTFS MFT provider fell back after {:.4}s",
                        started.elapsed().as_secs_f64()
                    );
                    if use_mft && !allow_fallback {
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
                if used_mft {
                    "mft"
                } else {
                    provider.unwrap_or("native")
                },
                started.elapsed().as_secs_f64(),
                snapshot.entries().len(),
                snapshot.root().subtree_bytes.apparent,
                snapshot.root().subtree_bytes.allocated,
                snapshot.root().coverage,
            );
            if use_mft && !used_mft && !allow_fallback {
                return Err("MFT unavailable; comparison would use fallback".into());
            }
        }
    }
    Ok(())
}
