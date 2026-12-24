//! Compare native and MFT scan times on one already-mounted test tree.
use std::{ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::scan::{DustSnapshotProvider, NativeSnapshotProvider, ScanEvent};
use zdirstat::snapshot::{EntryKind, Snapshot};

#[derive(Default)]
struct Counts {
    files: usize,
    directories: usize,
    symlinks: usize,
    other: usize,
    stale: usize,
}

fn counts(snapshot: &Snapshot) -> Counts {
    let mut counts = Counts::default();
    for entry in snapshot.entries() {
        match entry.kind {
            EntryKind::File => counts.files += 1,
            EntryKind::Directory => counts.directories += 1,
            EntryKind::Symlink => counts.symlinks += 1,
            EntryKind::Other => counts.other += 1,
        }
        counts.stale += usize::from(entry.stale);
    }
    counts
}

fn report(provider: &str, elapsed: std::time::Duration, snapshot: &Snapshot, iteration: usize) {
    let counts = counts(snapshot);
    println!(
        "{} {:.4}s entries={} apparent={:?} allocated={:?} coverage={:?} iteration={} files={} directories={} symlinks={} other={} stale={} issues={}",
        provider,
        elapsed.as_secs_f64(),
        snapshot.entries().len(),
        snapshot.root().subtree_bytes.apparent,
        snapshot.root().subtree_bytes.allocated,
        snapshot.root().coverage,
        iteration + 1,
        counts.files,
        counts.directories,
        counts.symlinks,
        counts.other,
        counts.stale,
        snapshot.issues().len(),
    );
}

#[derive(Default)]
struct Progress {
    used_mft: bool,
    provider: Option<&'static str>,
    directories: usize,
    files: usize,
    traversal_finished: Option<std::time::Duration>,
    fallback_at: Option<std::time::Duration>,
    mft_progress: Option<(u64, u64)>,
}

impl Progress {
    fn observe(
        &mut self,
        event: ScanEvent<'_>,
        started: Instant,
        use_mft: bool,
        allow_fallback: bool,
    ) -> ControlFlow<()> {
        match event {
            ScanEvent::Provider(name) => {
                self.used_mft = name == "ntfs-mft";
                self.provider = Some(name);
            }
            ScanEvent::DirectoryFinished { .. } => self.directories += 1,
            ScanEvent::FileFound => self.files += 1,
            ScanEvent::TraversalFinished => self.traversal_finished = Some(started.elapsed()),
            ScanEvent::MftProgress {
                processed, total, ..
            } => self.mft_progress = Some((processed, total)),
            ScanEvent::Fallback => {
                self.fallback_at.get_or_insert_with(|| started.elapsed());
                self.directories = 0;
                self.files = 0;
                self.traversal_finished = None;
                self.provider = None;
                self.used_mft = false;
                if use_mft && !allow_fallback {
                    return ControlFlow::Break(());
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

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
    for iteration in 0..iterations {
        if dust_walk {
            let started = Instant::now();
            let snapshot = DustSnapshotProvider
                .dust_try_open(&root)?
                .ok_or("Dust-backed scan required fallback")?;
            report("dust-walk", started.elapsed(), &snapshot, iteration);
            continue;
        }
        let mut run_order = providers.to_vec();
        if iteration % 2 == 1 {
            run_order.reverse();
        }
        for use_mft in run_order {
            let mut progress = Progress::default();
            let started = Instant::now();
            let observe =
                |event: ScanEvent<'_>| progress.observe(event, started, use_mft, allow_fallback);
            let result = if use_mft {
                NativeSnapshotProvider.scan_with_ntfs(&root, None, observe)
            } else {
                NativeSnapshotProvider.scan(&root, None, observe)
            };
            let elapsed = started.elapsed();
            if let Some(at) = progress.fallback_at {
                eprintln!("NTFS MFT provider fell back after {:.4}s", at.as_secs_f64());
            }
            if let Some(at) = progress.traversal_finished {
                eprintln!(
                    "traversal finished after {:.4}s, {} directories, {} files",
                    at.as_secs_f64(),
                    progress.directories,
                    progress.files
                );
            }
            if let Some((processed, total)) = progress.mft_progress {
                eprintln!("last MFT progress {processed}/{total} records");
            }
            if use_mft && !allow_fallback && progress.fallback_at.is_some() {
                return Err("MFT unavailable; comparison would use fallback".into());
            }
            let snapshot = result?;
            report(
                if progress.used_mft {
                    "mft"
                } else {
                    progress.provider.unwrap_or("native")
                },
                elapsed,
                &snapshot,
                iteration,
            );
            if use_mft && !progress.used_mft && !allow_fallback {
                return Err("MFT unavailable; comparison would use fallback".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zdirstat::snapshot::Coverage;

    #[test]
    fn fallback_discards_abandoned_counts_and_keeps_first_fallback_time() {
        let mut progress = Progress::default();
        let started = Instant::now();
        let directory = std::path::Path::new("fixture");
        let observe = |progress: &mut Progress, event| {
            assert!(progress.observe(event, started, true, true).is_continue());
        };
        observe(&mut progress, ScanEvent::FileFound);
        observe(
            &mut progress,
            ScanEvent::DirectoryFinished {
                path: directory,
                coverage: Coverage::Partial,
            },
        );
        observe(&mut progress, ScanEvent::Fallback);
        let first_fallback = progress.fallback_at.unwrap();
        assert_eq!((progress.files, progress.directories), (0, 0));
        observe(&mut progress, ScanEvent::FileFound);
        observe(&mut progress, ScanEvent::Fallback);
        assert_eq!(progress.fallback_at, Some(first_fallback));
        assert_eq!((progress.files, progress.directories), (0, 0));
        observe(&mut progress, ScanEvent::FileFound);
        observe(&mut progress, ScanEvent::Provider("walk"));
        assert_eq!(progress.files, 1);
        assert_eq!(progress.provider, Some("walk"));
        assert!(!progress.used_mft);
    }
}
