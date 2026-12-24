//! Compare native and MFT scan times on one already-mounted test tree.
use std::{cmp::Ordering, ops::ControlFlow, path::PathBuf, time::Instant};

use zdirstat::scan::{DustSnapshotProvider, NativeSnapshotProvider, ScanEvent};
use zdirstat::snapshot::{Bytes, Coverage, EntryKind, Snapshot};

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
struct Comparison {
    only_walk: usize,
    only_mft: usize,
    different: usize,
    fields: [usize; 9],
    unavailable_identity: usize,
    incomplete_observed_bytes: usize,
    incomplete_subtree_bytes: usize,
    incomplete_coverage: usize,
    stale: usize,
    unavailable_modified: usize,
    unavailable_created: usize,
    unavailable_observed: usize,
    samples: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Verification {
    Different,
    Inconclusive,
    ComparedFieldsMatch,
}

impl Comparison {
    fn sample(&mut self, message: impl FnOnce() -> String) {
        if self.samples.len() < 20 {
            self.samples.push(message());
        }
    }

    fn outcome(&self, walk: &Snapshot, mft: &Snapshot) -> Verification {
        if self.only_walk + self.only_mft + self.different != 0
            || walk.attribution() != mft.attribution()
        {
            Verification::Different
        } else if self.unavailable_identity != 0
            || self.incomplete_observed_bytes != 0
            || self.incomplete_subtree_bytes != 0
            || self.incomplete_coverage != 0
            || self.stale != 0
            || self.unavailable_modified != 0
            || self.unavailable_created != 0
            || self.unavailable_observed != 0
            || !walk.issues().is_empty()
            || !mft.issues().is_empty()
        {
            Verification::Inconclusive
        } else {
            Verification::ComparedFieldsMatch
        }
    }
}

// Verification is deliberately separate from timing. Sort borrowed entries so
// native path spellings, rather than scan-local IDs, determine correspondence.
fn compare(walk: &Snapshot, mft: &Snapshot) -> Comparison {
    let mut walk_entries: Vec<_> = walk.entries().collect();
    let mut mft_entries: Vec<_> = mft.entries().collect();
    walk_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    mft_entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let (mut left, mut right) = (0, 0);
    let mut comparison = Comparison::default();
    while left < walk_entries.len() || right < mft_entries.len() {
        let order = match (walk_entries.get(left), mft_entries.get(right)) {
            (Some(a), Some(b)) => a.path.cmp(&b.path),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => break,
        };
        match order {
            Ordering::Less => {
                comparison.only_walk += 1;
                comparison.sample(|| format!("only walk: {:?}", walk_entries[left].path));
                left += 1;
            }
            Ordering::Greater => {
                comparison.only_mft += 1;
                comparison.sample(|| format!("only MFT: {:?}", mft_entries[right].path));
                right += 1;
            }
            Ordering::Equal => {
                let (a, b) = (walk_entries[left], mft_entries[right]);
                let fields = [
                    ("kind", a.kind != b.kind),
                    ("object", a.object != b.object),
                    ("observed bytes", a.observed_bytes != b.observed_bytes),
                    ("subtree bytes", a.subtree_bytes != b.subtree_bytes),
                    ("descendants", a.descendants != b.descendants),
                    ("modified", a.modified_at != b.modified_at),
                    ("created", a.created_at != b.created_at),
                    ("coverage", a.coverage != b.coverage),
                    ("stale", a.stale != b.stale),
                ];
                for (index, (_, different)) in fields.iter().enumerate() {
                    comparison.fields[index] += usize::from(*different);
                }
                comparison.unavailable_identity +=
                    usize::from(a.object.is_none() || b.object.is_none());
                comparison.incomplete_observed_bytes += usize::from(
                    !matches!(a.observed_bytes.apparent, Bytes::Known(_))
                        || !matches!(a.observed_bytes.allocated, Bytes::Known(_))
                        || !matches!(b.observed_bytes.apparent, Bytes::Known(_))
                        || !matches!(b.observed_bytes.allocated, Bytes::Known(_)),
                );
                comparison.incomplete_subtree_bytes += usize::from(
                    !matches!(a.subtree_bytes.apparent, Bytes::Known(_))
                        || !matches!(a.subtree_bytes.allocated, Bytes::Known(_))
                        || !matches!(b.subtree_bytes.apparent, Bytes::Known(_))
                        || !matches!(b.subtree_bytes.allocated, Bytes::Known(_)),
                );
                comparison.incomplete_coverage += usize::from(
                    a.coverage != Coverage::Complete || b.coverage != Coverage::Complete,
                );
                comparison.stale += usize::from(a.stale || b.stale);
                comparison.unavailable_modified +=
                    usize::from(a.modified_at.is_none() || b.modified_at.is_none());
                comparison.unavailable_created +=
                    usize::from(a.created_at.is_none() || b.created_at.is_none());
                // Observation times naturally differ between sequential scans,
                // but missing observation times are still incomplete evidence.
                comparison.unavailable_observed +=
                    usize::from(a.observed_at.is_none() || b.observed_at.is_none());
                if fields.iter().any(|(_, different)| *different) {
                    comparison.different += 1;
                    comparison.sample(|| {
                        let labels: Vec<_> = fields
                            .iter()
                            .filter_map(|(name, different)| different.then_some(*name))
                            .collect();
                        format!("different {:?}: {}", a.path, labels.join(", "))
                    });
                }
                left += 1;
                right += 1;
            }
        }
    }
    comparison
}

fn verify(root: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let walk = NativeSnapshotProvider.scan(root, None, |_| ControlFlow::Continue(()))?;
    let mut progress = Progress::default();
    let started = Instant::now();
    let result = NativeSnapshotProvider.scan_with_ntfs(root, None, |event| {
        progress.observe(event, started, true, false)
    });
    if progress.fallback_at.is_some() {
        return Err("MFT unavailable; verification cannot use fallback".into());
    }
    let mft = result?;
    if !progress.used_mft {
        return Err("MFT unavailable; verification cannot use fallback".into());
    }
    let comparison = compare(&walk, &mft);
    let outcome = comparison.outcome(&walk, &mft);
    println!(
        "verification outcome={outcome:?} only_walk={} only_mft={} different={} walk_coverage={:?} mft_coverage={:?} walk_issues={} mft_issues={} attribution_match={}",
        comparison.only_walk,
        comparison.only_mft,
        comparison.different,
        walk.root().coverage,
        mft.root().coverage,
        walk.issues().len(),
        mft.issues().len(),
        walk.attribution() == mft.attribution(),
    );
    println!(
        "fields kind={} object={} observed_bytes={} subtree_bytes={} descendants={} modified={} created={} coverage={} stale={} unavailable_identity={} incomplete_observed_bytes={} incomplete_subtree_bytes={} incomplete_coverage={} stale_entries={} unavailable_modified={} unavailable_created={} unavailable_observed={}",
        comparison.fields[0],
        comparison.fields[1],
        comparison.fields[2],
        comparison.fields[3],
        comparison.fields[4],
        comparison.fields[5],
        comparison.fields[6],
        comparison.fields[7],
        comparison.fields[8],
        comparison.unavailable_identity,
        comparison.incomplete_observed_bytes,
        comparison.incomplete_subtree_bytes,
        comparison.incomplete_coverage,
        comparison.stale,
        comparison.unavailable_modified,
        comparison.unavailable_created,
        comparison.unavailable_observed,
    );
    for sample in comparison.samples {
        eprintln!("{sample}");
    }
    match outcome {
        Verification::Different => Err("snapshot differences found".into()),
        Verification::Inconclusive => {
            Err("snapshot comparison is inconclusive: evidence is incomplete".into())
        }
        Verification::ComparedFieldsMatch => Ok(()),
    }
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
        .unwrap_or(if mode.to_str() == Some("verify") {
            1
        } else {
            4
        });
    let allow_fallback = mode.to_str() == Some("auto");
    let dust_walk = mode.to_str() == Some("dust-walk");
    let providers: &[bool] = match mode.to_str() {
        Some("both") => &[true, false],
        Some("mft") => &[true],
        Some("auto") => &[true],
        Some("walk") => &[false],
        Some("dust-walk") => &[],
        Some("verify") => &[],
        _ => return Err("mode must be both, mft, auto, walk, dust-walk, or verify".into()),
    };
    if iterations == 0 || args.next().is_some() {
        return Err("supply a positive iteration count and no extra arguments".into());
    }
    let root = std::fs::canonicalize(root)?;
    if mode.to_str() == Some("verify") {
        if iterations != 1 {
            return Err("verification requires exactly one iteration".into());
        }
        return verify(&root);
    }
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

    #[test]
    fn verification_detects_missing_paths_and_changed_metadata() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("first"), b"first").unwrap();
        std::fs::write(temp.path().join("second"), b"second").unwrap();
        let original = NativeSnapshotProvider
            .scan(temp.path(), None, |_| ControlFlow::Continue(()))
            .unwrap();
        let matching = compare(&original, &original);
        assert_eq!(
            (matching.only_walk, matching.only_mft, matching.different),
            (0, 0, 0)
        );

        let mut entries: Vec<_> = original.entries().cloned().collect();
        entries.retain(|entry| entry.path.file_name().is_none_or(|name| name != "second"));
        let first = entries
            .iter_mut()
            .find(|entry| entry.path.file_name().is_some_and(|name| name == "first"))
            .unwrap();
        first.observed_bytes.apparent = zdirstat::snapshot::Bytes::Unknown;
        first.observed_at = None;
        let modified = Snapshot::new(
            original.root().id,
            entries,
            original.times(),
            original.attribution(),
            original.issues().to_vec(),
        )
        .unwrap();
        let difference = compare(&original, &modified);
        assert_eq!(
            (
                difference.only_walk,
                difference.only_mft,
                difference.different
            ),
            (1, 0, 1)
        );
        assert_eq!(difference.fields[2], 1);
        assert!(difference.incomplete_observed_bytes >= 1);
        assert_eq!(
            difference.outcome(&original, &modified),
            Verification::Different
        );
        assert!(
            difference
                .samples
                .iter()
                .any(|sample| sample.contains("second"))
        );
        assert!(
            difference
                .samples
                .iter()
                .any(|sample| sample.contains("observed bytes"))
        );

        // Equal missing evidence is not proof of a complete match.
        let equal_unknown = compare(&modified, &modified);
        assert_eq!(equal_unknown.different, 0);
        assert_eq!(equal_unknown.unavailable_observed, 1);
        assert_eq!(
            equal_unknown.outcome(&modified, &modified),
            Verification::Inconclusive
        );
        let mut partial_entries: Vec<_> = original.entries().cloned().collect();
        partial_entries
            .iter_mut()
            .find(|entry| entry.id == original.root().id)
            .unwrap()
            .coverage = Coverage::Partial;
        let partial = Snapshot::new(
            original.root().id,
            partial_entries,
            original.times(),
            original.attribution(),
            original.issues().to_vec(),
        )
        .unwrap();
        let equal_partial = compare(&partial, &partial);
        assert_eq!(equal_partial.different, 0);
        assert_eq!(
            equal_partial.outcome(&partial, &partial),
            Verification::Inconclusive
        );
    }

    #[test]
    fn equal_missing_observation_time_is_inconclusive() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("file"), b"data").unwrap();
        let original = NativeSnapshotProvider
            .scan(temp.path(), None, |_| ControlFlow::Continue(()))
            .unwrap();
        let mut entries: Vec<_> = original.entries().cloned().collect();
        for entry in &mut entries {
            entry.object = Some(zdirstat::snapshot::ObjectId {
                volume: 1,
                file: u128::from(entry.id.0),
            });
            entry.observed_bytes = zdirstat::snapshot::ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Known(0),
            };
            entry.subtree_bytes = entry.observed_bytes;
            entry.coverage = Coverage::Complete;
            entry.stale = false;
            entry.observed_at = Some(original.times().reference_at);
            entry.modified_at = Some(original.times().reference_at);
            entry.created_at = Some(original.times().reference_at);
        }
        let complete = Snapshot::new(
            original.root().id,
            entries.clone(),
            original.times(),
            original.attribution(),
            vec![],
        )
        .unwrap();
        assert_eq!(
            compare(&complete, &complete).outcome(&complete, &complete),
            Verification::ComparedFieldsMatch
        );
        entries[0].observed_at = None;
        let missing = Snapshot::new(
            original.root().id,
            entries,
            original.times(),
            original.attribution(),
            vec![],
        )
        .unwrap();
        assert_eq!(
            compare(&missing, &missing).outcome(&missing, &missing),
            Verification::Inconclusive
        );
    }
}
