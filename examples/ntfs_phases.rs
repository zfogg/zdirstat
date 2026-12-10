//! Measure the record collection and verification phases on a mounted volume.
use std::{num::NonZeroUsize, time::Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mount = std::env::args_os()
        .nth(1)
        .ok_or("supply an NTFS mount root")?;
    let volume = ntfs_mft::Volume::from_mount_point(std::path::PathBuf::from(mount))?;
    let mft = volume.raw_mft()?;
    let workers = std::thread::available_parallelism()?.min(NonZeroUsize::new(8).unwrap());
    for _ in 0..4 {
        let start = Instant::now();
        let records = zdirstat::scan::ntfs::read_records(&mft, workers, |_, _| {})?;
        let collected = start.elapsed();
        let evidence = zdirstat::scan::ntfs::inspect_records(&mft, &records)?;
        let verification = start.elapsed() - collected;
        println!(
            "records={} collection={:.4}s verification={:.4}s unreadable={}",
            records.entries.len(),
            collected.as_secs_f64(),
            verification.as_secs_f64(),
            evidence
                .iter()
                .filter(|item| item.changed_or_unreadable)
                .count()
        );
    }
    Ok(())
}
