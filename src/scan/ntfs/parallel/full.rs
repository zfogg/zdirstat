//! Bounded independent readers for whole-MFT slot ranges.
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

use ntfs_mft::{MftRecord, Volume};

#[cfg(all(test, target_os = "linux"))]
enum Message {
    Batch(Vec<(u64, Option<MftRecord>)>),
    Failed(io::Error),
    Done,
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn parallel_slots_match_sequential_image() {
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let options = ntfs_mft::MftStreamOptions::new(mft.file_record_size()).unwrap();
        let reader = crate::scan::ntfs::bulk::BufferedSeeker::new(
            4 * 1024 * 1024,
            mft.byte_reader().unwrap(),
        );
        let mut stream = ntfs_mft::MftStream::from_reader(reader, options).unwrap();
        let total = stream.record_count();
        let mut sequential = Vec::new();
        let started = std::time::Instant::now();
        for number in 0..total {
            let record = match stream.read_record(number) {
                Ok(record) => Some((record.entry, record.metadata)),
                Err(error) if error.is_io_error() => panic!("{error}"),
                Err(_) => None,
            };
            sequential.push(record);
        }
        let single_time = started.elapsed();
        let mut parallel: Vec<_> = std::iter::repeat_with(|| None)
            .take(total as usize)
            .collect();
        let mut seen = vec![false; total as usize];
        let started = std::time::Instant::now();
        visit(
            total,
            mft.file_record_size(),
            mft.volume_serial(),
            8,
            &|| Volume::from_device_path(&image).map_err(io::Error::other),
            |number, record| {
                assert!(!seen[number as usize], "duplicate MFT slot");
                seen[number as usize] = true;
                parallel[number as usize] = record.map(|record| (record.entry, record.metadata));
                Ok(())
            },
        )
        .unwrap();
        let parallel_time = started.elapsed();
        assert!(seen.into_iter().all(|value| value), "missing MFT slot");
        assert!(
            sequential == parallel,
            "parallel MFT records differ from sequential records"
        );
        eprintln!("{total} MFT slots: sequential {single_time:?}, eight workers {parallel_time:?}");
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn cancellation_and_geometry_mismatch_stop_workers() {
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let volume = Volume::from_device_path(&image).unwrap();
        let mft = volume.raw_mft().unwrap();
        let options = ntfs_mft::MftStreamOptions::new(mft.file_record_size()).unwrap();
        let stream = ntfs_mft::MftStream::from_reader(mft.byte_reader().unwrap(), options).unwrap();
        let total = stream.record_count();
        let open = || Volume::from_device_path(&image).map_err(io::Error::other);
        let cancelled = visit(
            total,
            mft.file_record_size(),
            mft.volume_serial(),
            8,
            &open,
            |_, _| Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
        )
        .unwrap_err();
        assert_eq!(cancelled.kind(), io::ErrorKind::Interrupted);
        let wrong_size = visit(
            total,
            mft.file_record_size() * 2,
            mft.volume_serial(),
            8,
            &open,
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(wrong_size.to_string(), "NTFS record size changed");
        let wrong_volume = visit(
            total,
            mft.file_record_size(),
            mft.volume_serial() ^ 1,
            8,
            &open,
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert_eq!(wrong_volume.to_string(), "NTFS volume serial changed");
    }

    #[test]
    #[ignore = "requires ZDIRSTAT_NTFS_TEST_IMAGE"]
    fn pinned_source_survives_path_replacement() {
        let image = std::path::PathBuf::from(std::env::var_os("ZDIRSTAT_NTFS_TEST_IMAGE").unwrap());
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.img");
        std::fs::copy(image, &path).unwrap();
        let volume = Volume::from_device_path(&path).unwrap();
        let source = volume.pinned_source().unwrap();
        let raw = volume.raw_mft().unwrap();
        let serial = raw.volume_serial();
        let expected = raw.read_record(0).unwrap().unwrap();
        std::fs::rename(&path, temp.path().join("old.img")).unwrap();
        std::fs::write(&path, b"not an NTFS volume").unwrap();
        drop(raw);
        drop(volume);
        let duplicate = source.open().unwrap();
        let raw = duplicate.raw_mft().unwrap();
        assert_eq!(raw.volume_serial(), serial);
        assert_eq!(raw.read_record(0).unwrap().unwrap(), expected);
        let options = ntfs_mft::MftStreamOptions::new(raw.file_record_size()).unwrap();
        let mut stream =
            ntfs_mft::MftStream::from_reader(raw.byte_reader().unwrap(), options).unwrap();
        assert_eq!(
            stream.read_record(0).unwrap().entry.file_reference,
            expected.file_reference
        );
        let buffer = std::num::NonZeroUsize::new(16 * 1024).unwrap();
        let reader = raw.volume_byte_reader(buffer).unwrap();
        let index = crate::scan::ntfs::index::DirectoryIndex::new(reader).unwrap();
        assert_eq!(index.volume_serial(), serial);
    }
}

/// Read every slot from one of several independently verified volume handles.
/// Results are unordered and bounded; callers must validate and assemble them.
#[cfg(all(test, target_os = "linux"))]
pub(in crate::scan::ntfs) fn visit<F>(
    total: u64,
    record_size: usize,
    serial: u64,
    workers: usize,
    open_verified: &F,
    mut publish: impl FnMut(u64, Option<MftRecord>) -> io::Result<()>,
) -> io::Result<()>
where
    F: Fn() -> io::Result<Volume> + Sync,
{
    if total == 0 {
        return Ok(());
    }
    let workers = workers
        .clamp(1, 8)
        .min(usize::try_from(total).unwrap_or(usize::MAX));
    let chunk = total.div_ceil(workers as u64);
    let cancelled = AtomicBool::new(false);
    let token = crate::scan::native::worker_token()?;
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel::<Message>(workers * 2);
        let mut started = 0;
        for worker in 0..workers {
            let start = worker as u64 * chunk;
            if start >= total {
                break;
            }
            let end = start.saturating_add(chunk).min(total);
            started += 1;
            let send = send.clone();
            let cancelled = &cancelled;
            let token = token.clone();
            scope.spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<()> {
                        crate::scan::native::apply_worker_token(&token)?;
                        let volume = open_verified()?;
                        let mft = volume.raw_mft().map_err(io::Error::other)?;
                        if mft.volume_serial() != serial {
                            return Err(io::Error::other("NTFS volume serial changed"));
                        }
                        if mft.file_record_size() != record_size {
                            return Err(io::Error::other("NTFS record size changed"));
                        }
                        const BUFFER_SIZE: std::num::NonZeroUsize =
                            std::num::NonZeroUsize::new(4 * 1024 * 1024).unwrap();
                        let source = mft
                            .byte_reader_with_buffer_size(BUFFER_SIZE)
                            .map_err(io::Error::other)?;
                        let options = ntfs_mft::MftStreamOptions::new(record_size)
                            .map_err(io::Error::other)?;
                        let mut stream = ntfs_mft::MftStream::from_reader(source, options)
                            .map_err(io::Error::other)?;
                        if stream.record_count() != total {
                            return Err(io::Error::other("NTFS MFT length changed"));
                        }
                        let mut batch = Vec::new();
                        batch.try_reserve_exact(64).map_err(io::Error::other)?;
                        for number in start..end {
                            if cancelled.load(Ordering::Acquire) {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "NTFS scan cancelled",
                                ));
                            }
                            let record = match stream.read_record(number) {
                                Ok(record) => Some(record),
                                Err(error) if error.is_io_error() => {
                                    return Err(io::Error::other(error));
                                }
                                Err(_) => None,
                            };
                            batch.push((number, record));
                            if batch.len() == 64 {
                                send.send(Message::Batch(std::mem::take(&mut batch)))
                                    .map_err(|_| {
                                        io::Error::new(
                                            io::ErrorKind::Interrupted,
                                            "NTFS scan stopped",
                                        )
                                    })?;
                                batch.try_reserve_exact(64).map_err(io::Error::other)?;
                            }
                        }
                        if !batch.is_empty() {
                            send.send(Message::Batch(batch)).map_err(|_| {
                                io::Error::new(io::ErrorKind::Interrupted, "NTFS scan stopped")
                            })?;
                        }
                        Ok(())
                    }));
                match result {
                    Ok(Ok(())) => {
                        let _ = send.send(Message::Done);
                    }
                    Ok(Err(error)) => {
                        let _ = send.send(Message::Failed(error));
                    }
                    Err(_) => {
                        let _ = send.send(Message::Failed(io::Error::other(
                            "NTFS MFT worker panicked",
                        )));
                    }
                }
            });
        }
        drop(send);
        let outcome = (|| {
            let mut remaining = started;
            while remaining != 0 {
                match receive
                    .recv()
                    .map_err(|_| io::Error::other("NTFS MFT workers stopped"))?
                {
                    Message::Batch(batch) => {
                        for (number, record) in batch {
                            publish(number, record)?;
                        }
                    }
                    Message::Failed(error) => return Err(error),
                    Message::Done => remaining -= 1,
                }
            }
            Ok(())
        })();
        cancelled.store(true, Ordering::Release);
        drop(receive);
        outcome
    })
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
enum ShardMessage<S> {
    Done(S),
    Failed(io::Error),
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
type ShardInit<S> = dyn Fn(u64, u64) -> io::Result<S> + Sync;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
type ShardRecordFn<S> = dyn Fn(
        &mut S,
        &ntfs_mft::RawMft<'_>,
        u64,
        Option<MftRecord>,
        Option<crate::scan::ntfs::MftEvidence>,
    ) -> io::Result<()>
    + Sync;

/// Read and aggregate disjoint MFT record ranges in parallel across worker
/// threads, computing in-memory sparse/compressed allocation where available.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[allow(
    clippy::too_many_arguments,
    reason = "shard range, verification, and progress callbacks are independent"
)]
pub(in crate::scan::ntfs) fn collect_shards<S, F>(
    total: u64,
    record_size: usize,
    serial: u64,
    workers: usize,
    allow_sparse_compressed: bool,
    open_verified: &F,
    mut progress: impl FnMut(u64, u64) -> std::ops::ControlFlow<()>,
    init_shard: &ShardInit<S>,
    process_record: &ShardRecordFn<S>,
) -> io::Result<Vec<S>>
where
    S: Send,
    F: Fn() -> io::Result<Volume> + Sync,
{
    if total == 0 {
        return Ok(Vec::new());
    }
    let workers = workers
        .clamp(1, 8)
        .min(usize::try_from(total).unwrap_or(usize::MAX));
    let chunk = total.div_ceil(workers as u64);
    let cancelled = AtomicBool::new(false);
    let processed_total = std::sync::atomic::AtomicU64::new(0);
    let token = crate::scan::native::worker_token()?;
    thread::scope(|scope| {
        let (send, receive) = mpsc::channel::<ShardMessage<S>>();
        let mut started = 0usize;
        for worker in 0..workers {
            let start = worker as u64 * chunk;
            if start >= total {
                break;
            }
            let end = start.saturating_add(chunk).min(total);
            started += 1;
            let send = send.clone();
            let cancelled = &cancelled;
            let processed_total = &processed_total;
            let token = token.clone();
            scope.spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<S> {
                        crate::scan::native::apply_worker_token(&token)?;
                        let volume = open_verified()?;
                        let mft = volume.raw_mft().map_err(io::Error::other)?;
                        if mft.volume_serial() != serial {
                            return Err(io::Error::other("NTFS volume serial changed"));
                        }
                        if mft.file_record_size() != record_size {
                            return Err(io::Error::other("NTFS record size changed"));
                        }
                        const BUFFER_SIZE: std::num::NonZeroUsize =
                            std::num::NonZeroUsize::new(4 * 1024 * 1024).unwrap();
                        let source = mft
                            .byte_reader_with_buffer_size(BUFFER_SIZE)
                            .map_err(io::Error::other)?;
                        let options = ntfs_mft::MftStreamOptions::new(record_size)
                            .map_err(io::Error::other)?;
                        let mut stream = ntfs_mft::MftStream::from_reader(source, options)
                            .map_err(io::Error::other)?;
                        if stream.record_count() != total {
                            return Err(io::Error::other("NTFS MFT length changed"));
                        }
                        let cluster_size = mft.cluster_size();
                        let mut shard = init_shard(start, end)?;
                        let mut local_processed = 0u64;
                        for number in start..end {
                            if cancelled.load(Ordering::Acquire) {
                                return Err(io::Error::new(
                                    io::ErrorKind::Interrupted,
                                    "NTFS scan cancelled",
                                ));
                            }
                            let record = match stream.read_record(number) {
                                Ok(record) => Some(record),
                                Err(error) if error.is_io_error() => {
                                    return Err(io::Error::other(error));
                                }
                                Err(_) => None,
                            };
                            let evidence = record.as_ref().and_then(|rec| {
                                (rec.entry.is_used && rec.entry.base_reference().is_none())
                                    .then(|| {
                                        crate::scan::ntfs::in_memory_evidence(
                                            &stream,
                                            &rec.entry,
                                            rec.metadata,
                                            cluster_size,
                                            allow_sparse_compressed,
                                        )
                                    })
                                    .flatten()
                            });
                            process_record(&mut shard, &mft, number, record, evidence)?;
                            local_processed += 1;
                            if local_processed == 4096 {
                                processed_total.fetch_add(4096, Ordering::Relaxed);
                                local_processed = 0;
                            }
                        }
                        if local_processed != 0 {
                            processed_total.fetch_add(local_processed, Ordering::Relaxed);
                        }
                        Ok(shard)
                    }));
                match result {
                    Ok(Ok(shard)) => {
                        let _ = send.send(ShardMessage::Done(shard));
                    }
                    Ok(Err(error)) => {
                        let _ = send.send(ShardMessage::Failed(error));
                    }
                    Err(_) => {
                        let _ = send.send(ShardMessage::Failed(io::Error::other(
                            "NTFS MFT worker panicked",
                        )));
                    }
                }
            });
        }
        drop(send);
        let outcome = (|| -> io::Result<Vec<S>> {
            let mut shards = Vec::with_capacity(started);
            while shards.len() < started {
                match receive.recv_timeout(std::time::Duration::from_millis(10)) {
                    Ok(ShardMessage::Done(shard)) => shards.push(shard),
                    Ok(ShardMessage::Failed(error)) => return Err(error),
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let seen = processed_total.load(Ordering::Relaxed);
                        if progress(seen, total).is_break() {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "NTFS scan cancelled",
                            ));
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(io::Error::other("NTFS MFT workers stopped"));
                    }
                }
            }
            Ok(shards)
        })();
        cancelled.store(true, Ordering::Release);
        drop(receive);
        outcome
    })
}
