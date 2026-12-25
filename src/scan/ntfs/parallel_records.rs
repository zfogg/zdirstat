//! Bounded parallel reads of independently verified MFT record ranges.
use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

#[cfg(any(windows, all(test, target_os = "linux")))]
use ntfs_mft::{MftRecord, Volume};

enum Message<T> {
    Batch(Vec<(usize, u64, io::Result<T>)>),
    Failed(io::Error),
    Done,
}

/// Each worker opens a separately verified source and reads a disjoint sorted
/// range. Results can arrive out of order; callers must retain publication
/// ordering separately. A dropped receiver unblocks workers on any error.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(super) fn visit<F>(
    references: &[u64],
    volume_id: u64,
    workers: usize,
    open_verified: &F,
    publish: impl FnMut(usize, u64, io::Result<MftRecord>) -> io::Result<()>,
) -> io::Result<()>
where
    F: Fn() -> io::Result<Volume> + Sync,
{
    let token = crate::scan::native::worker_token()?;
    run(
        references,
        workers,
        &|slice, emit| {
            crate::scan::native::apply_worker_token(&token)?;
            let volume = open_verified()?;
            let mft = volume.raw_mft().map_err(io::Error::other)?;
            super::bulk::visit_selected(&volume, &mft, volume_id, slice, emit)
        },
        publish,
    )
}

type Emit<'a, T> = dyn FnMut(u64, io::Result<T>) -> io::Result<()> + 'a;

fn run<T: Send, F>(
    references: &[u64],
    workers: usize,
    source: &F,
    mut publish: impl FnMut(usize, u64, io::Result<T>) -> io::Result<()>,
) -> io::Result<()>
where
    F: Fn(&[u64], &mut Emit<'_, T>) -> io::Result<()> + Sync,
{
    if references.is_empty() {
        return Ok(());
    }
    let workers = workers.clamp(1, 8).min(references.len());
    let chunk = references.len().div_ceil(workers);
    let cancelled = AtomicBool::new(false);
    thread::scope(|scope| {
        let (send, receive) = mpsc::sync_channel::<Message<T>>(workers * 2);
        let mut started = 0;
        for (chunk_number, slice) in references.chunks(chunk).enumerate() {
            started += 1;
            let send = send.clone();
            let cancelled = &cancelled;
            scope.spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    const BATCH_SIZE: usize = 64;
                    let mut batch = Vec::new();
                    batch
                        .try_reserve_exact(BATCH_SIZE)
                        .map_err(io::Error::other)?;
                    let mut emitted = 0usize;
                    source(slice, &mut |reference, record| {
                        if cancelled.load(Ordering::Acquire) {
                            return Err(io::Error::new(
                                io::ErrorKind::Interrupted,
                                "NTFS record verification cancelled",
                            ));
                        }
                        if slice.get(emitted) != Some(&reference) {
                            return Err(io::Error::other(
                                "NTFS worker returned an unexpected record",
                            ));
                        }
                        let ordinal = chunk_number * chunk + emitted;
                        emitted += 1;
                        batch.push((ordinal, reference, record));
                        if batch.len() == BATCH_SIZE {
                            send.send(Message::Batch(std::mem::take(&mut batch)))
                                .map_err(|_| {
                                    io::Error::new(
                                        io::ErrorKind::Interrupted,
                                        "NTFS record receiver stopped",
                                    )
                                })?;
                            batch
                                .try_reserve_exact(BATCH_SIZE)
                                .map_err(io::Error::other)?;
                        }
                        Ok(())
                    })?;
                    if emitted != slice.len() {
                        return Err(io::Error::other("NTFS worker omitted a requested record"));
                    }
                    if !batch.is_empty() {
                        send.send(Message::Batch(batch)).map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::Interrupted,
                                "NTFS record receiver stopped",
                            )
                        })?;
                    }
                    Ok::<(), io::Error>(())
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
                            "NTFS record worker panicked",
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
                    .map_err(|_| io::Error::other("NTFS record workers stopped"))?
                {
                    Message::Batch(batch) => {
                        for (ordinal, reference, record) in batch {
                            publish(ordinal, reference, record)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_every_reference_with_bounded_workers() {
        let references: Vec<_> = (0..1000).collect();
        let mut received = Vec::new();
        run(
            &references,
            8,
            &|slice, emit| {
                for &reference in slice {
                    emit(reference, Ok(reference))?;
                }
                Ok(())
            },
            |ordinal, reference, value| {
                assert_eq!(references[ordinal], reference);
                assert_eq!(reference, value?);
                received.push(reference);
                Ok(())
            },
        )
        .unwrap();
        received.sort_unstable();
        assert_eq!(received, references);
    }

    #[test]
    fn callback_failure_unblocks_workers() {
        let references: Vec<_> = (0..1000).collect();
        let result = run(
            &references,
            8,
            &|slice, emit| {
                for &reference in slice {
                    emit(reference, Ok(reference))?;
                }
                Ok(())
            },
            |_, _, _| Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn worker_failure_is_reported() {
        let references = [0, 1, 2, 3];
        let result = run::<u64, _>(
            &references,
            4,
            &|_, _| Err(io::Error::other("source failed")),
            |_, _, _| Ok(()),
        );
        assert_eq!(result.unwrap_err().to_string(), "source failed");
    }

    #[test]
    fn rejects_missing_or_out_of_order_records() {
        let refs = [1, 2, 3];
        let missing = run::<u64, _>(
            &refs,
            1,
            &|slice, emit| {
                emit(slice[0], Ok(slice[0]))?;
                Ok(())
            },
            |_, _, _| Ok(()),
        );
        assert!(missing.is_err());
        let reordered = run::<u64, _>(
            &refs,
            1,
            &|slice, emit| emit(slice[1], Ok(slice[1])),
            |_, _, _| Ok(()),
        );
        assert!(reordered.is_err());
    }
}
