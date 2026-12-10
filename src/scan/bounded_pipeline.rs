//! Bounded, cancellable discovery and parallel processing for scan adapters.
//!
//! Results are published in discovery order, so an adapter can submit parents
//! before children. A credit is returned only after publication, bounding both
//! queued work and out-of-order results even when an early job is slow.
use std::{
    collections::BTreeMap,
    io,
    ops::ControlFlow,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TryRecvError, TrySendError},
    },
    thread,
    time::Duration,
};

fn interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "scan cancelled")
}

fn send<T>(sender: &SyncSender<T>, cancelled: &AtomicBool, mut value: T) -> io::Result<()> {
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(interrupted());
        }
        match sender.try_send(value) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Disconnected(_)) => return Err(interrupted()),
            Err(TrySendError::Full(returned)) => {
                value = returned;
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// Run a producer and worker pool, publishing results on the calling thread.
///
/// `discover` must stop when `submit` returns an error. Each successful job
/// must classify itself exactly once before sizing, and workers must check the
/// cancellation flag during long operations. An error or cancelled
/// publication discards all outstanding work. Callers must reset provisional
/// generations before falling back after any emitted observations.
pub(super) type Processor<'a, J, O> =
    dyn FnMut(J, &AtomicBool, &mut dyn FnMut(bool) -> io::Result<()>) -> io::Result<O> + 'a;
pub(super) type Drive<'a, J, O> = dyn FnMut(&mut Processor<'_, J, O>) -> io::Result<()> + 'a;
enum Message<O> {
    Classified(bool),
    DiscoveryDone(usize),
    Processed(usize, io::Result<O>),
    Failed(io::Error),
}
pub(super) enum Event<O> {
    Discovered,
    DiscoveryFinished,
    Processed(O),
}

pub(super) fn run<J, O, D, F, P>(
    cancelled: &AtomicBool,
    capacity: usize,
    workers: usize,
    discover: D,
    make_worker: F,
    mut publish: P,
) -> io::Result<()>
where
    J: Send,
    O: Send,
    D: FnOnce(&mut dyn FnMut(J) -> io::Result<()>, &AtomicBool) -> io::Result<()> + Send,
    F: Fn(&mut Drive<'_, J, O>, &AtomicBool) -> io::Result<()> + Sync,
    P: FnMut(Event<O>) -> ControlFlow<()>,
{
    let capacity = capacity.max(1);
    let workers = workers.max(1);
    let (jobs_tx, jobs_rx) = mpsc::sync_channel::<(usize, J)>(capacity);
    let jobs_rx = Arc::new(Mutex::new(jobs_rx));
    let (results_tx, results_rx) = mpsc::sync_channel::<Message<O>>(capacity);
    let (credits_tx, credits_rx) = mpsc::sync_channel::<()>(capacity);
    for _ in 0..capacity {
        credits_tx.send(()).expect("credit receiver exists");
    }
    thread::scope(|scope| {
        let cancel = cancelled;
        let discovery_events = results_tx.clone();
        let producer = scope.spawn(move || {
            let mut sequence = 0usize;
            let mut submit = |job| {
                loop {
                    if cancel.load(Ordering::Acquire) {
                        return Err(interrupted());
                    }
                    match credits_rx.try_recv() {
                        Ok(()) => break,
                        Err(TryRecvError::Disconnected) => return Err(interrupted()),
                        Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(2)),
                    }
                }
                send(&jobs_tx, cancel, (sequence, job))?;
                sequence = sequence
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("too many scan jobs"))?;
                Ok(())
            };
            discover(&mut submit, cancel)?;
            send(&discovery_events, cancel, Message::DiscoveryDone(sequence))
        });
        for _ in 0..workers {
            let jobs = Arc::clone(&jobs_rx);
            let results = results_tx.clone();
            let make_worker = &make_worker;
            scope.spawn(move || {
                let mut drive = |process: &mut Processor<'_, J, O>| {
                    loop {
                        if cancel.load(Ordering::Acquire) {
                            return Err(interrupted());
                        }
                        let job = jobs
                            .lock()
                            .expect("job queue poisoned")
                            .recv_timeout(Duration::from_millis(10));
                        match job {
                            Ok((sequence, job)) => {
                                let mut classified = false;
                                let result =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        process(job, cancel, &mut |is_file| {
                                            if classified {
                                                return Err(io::Error::other(
                                                    "scan job classified twice",
                                                ));
                                            }
                                            classified = true;
                                            send(&results, cancel, Message::Classified(is_file))
                                        })
                                    }))
                                    .unwrap_or_else(|_| {
                                        Err(io::Error::other("scan worker panicked"))
                                    });
                                let result = if result.is_ok() && !classified {
                                    Err(io::Error::other("scan job was not classified"))
                                } else {
                                    result
                                };
                                if send(&results, cancel, Message::Processed(sequence, result))
                                    .is_err()
                                {
                                    return Err(interrupted());
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        }
                    }
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    make_worker(&mut drive, cancel)
                }))
                .unwrap_or_else(|_| Err(io::Error::other("scan worker initialization panicked")));
                if let Err(error) = result {
                    let _ = send(&results, cancel, Message::Failed(error));
                }
            });
        }
        drop(jobs_rx);
        drop(results_tx);
        let mut pending = BTreeMap::new();
        let mut next = 0usize;
        let mut outcome = Ok(());
        let mut classified = 0usize;
        let mut discovered_total = None;
        let mut discovery_finished = false;
        loop {
            if cancel.load(Ordering::Acquire) {
                outcome = Err(interrupted());
                break;
            }
            let message = match results_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let (sequence, result) = match message {
                Message::Classified(is_file) => {
                    classified += 1;
                    if is_file {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            publish(Event::Discovered)
                        })) {
                            Ok(ControlFlow::Continue(())) => {}
                            Ok(ControlFlow::Break(())) => outcome = Err(interrupted()),
                            Err(_) => outcome = Err(io::Error::other("scan publication panicked")),
                        }
                    }
                    if outcome.is_err() {
                        cancel.store(true, Ordering::Release);
                        break;
                    }
                    if !discovery_finished && discovered_total == Some(classified) {
                        discovery_finished = true;
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            publish(Event::DiscoveryFinished)
                        })) {
                            Ok(ControlFlow::Continue(())) => {}
                            Ok(ControlFlow::Break(())) => outcome = Err(interrupted()),
                            Err(_) => outcome = Err(io::Error::other("scan publication panicked")),
                        }
                    }
                    if outcome.is_err() {
                        cancel.store(true, Ordering::Release);
                        break;
                    }
                    continue;
                }
                Message::DiscoveryDone(total) => {
                    discovered_total = Some(total);
                    if !discovery_finished && classified == total {
                        discovery_finished = true;
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            publish(Event::DiscoveryFinished)
                        })) {
                            Ok(ControlFlow::Continue(())) => {}
                            Ok(ControlFlow::Break(())) => outcome = Err(interrupted()),
                            Err(_) => outcome = Err(io::Error::other("scan publication panicked")),
                        }
                    }
                    if outcome.is_err() {
                        cancel.store(true, Ordering::Release);
                        break;
                    }
                    continue;
                }
                Message::Processed(sequence, result) => (sequence, result),
                Message::Failed(error) => {
                    outcome = Err(error);
                    cancel.store(true, Ordering::Release);
                    break;
                }
            };
            pending.insert(sequence, result);
            while let Some(result) = pending.remove(&next) {
                match result {
                    Ok(output) => {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            publish(Event::Processed(output))
                        })) {
                            Ok(ControlFlow::Continue(())) => {}
                            Ok(ControlFlow::Break(())) => outcome = Err(interrupted()),
                            Err(_) => outcome = Err(io::Error::other("scan publication panicked")),
                        }
                    }
                    Err(error) => {
                        outcome = Err(error);
                    }
                }
                if outcome.is_err() {
                    cancel.store(true, Ordering::Release);
                    break;
                }
                next += 1;
                let _ = credits_tx.send(());
            }
            if outcome.is_err() {
                break;
            }
        }
        drop(results_rx);
        drop(credits_tx);
        let discovered = producer
            .join()
            .map_err(|_| io::Error::other("scan discovery panicked"))?;
        let result = outcome.and(discovered);
        if result.is_ok() && cancel.load(Ordering::Acquire) {
            Err(interrupted())
        } else {
            result
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_finishes_after_all_classifications_before_sizing_drains() {
        let gate = AtomicBool::new(false);
        let mut found = 0;
        let mut sized = 0;
        let mut finished = false;
        run(
            &AtomicBool::new(false),
            2,
            2,
            |submit, _| {
                submit(0)?;
                submit(1)
            },
            |drive, _| {
                drive(
                    &mut |n, _: &AtomicBool, classified: &mut dyn FnMut(bool) -> io::Result<()>| {
                        classified(true)?;
                        let deadline = std::time::Instant::now() + Duration::from_secs(5);
                        while !gate.load(Ordering::Acquire) {
                            if std::time::Instant::now() >= deadline {
                                return Err(io::Error::other("discovery completion was delayed"));
                            }
                            thread::yield_now();
                        }
                        Ok(n)
                    },
                )
            },
            |event| {
                match event {
                    Event::Discovered => {
                        assert!(!finished);
                        found += 1;
                    }
                    Event::DiscoveryFinished => {
                        assert_eq!((found, sized), (2, 0));
                        finished = true;
                        gate.store(true, Ordering::Release);
                    }
                    Event::Processed(_) => sized += 1,
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        assert!(finished);
        assert_eq!((found, sized), (2, 2));
    }

    #[test]
    fn missing_classification_cannot_report_discovery_complete() {
        let mut finished = false;
        let result = run(
            &AtomicBool::new(false),
            1,
            1,
            |submit, _| submit(()),
            |drive, _| drive(&mut |(), _, _| Ok(())),
            |event| {
                finished |= matches!(event, Event::DiscoveryFinished);
                ControlFlow::Continue(())
            },
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "scan job was not classified"
        );
        assert!(!finished);
    }
    #[test]
    fn reports_discovery_per_file_path_before_verified_publication() {
        let mut found = 0;
        let mut sized = Vec::new();
        run(
            &AtomicBool::new(false),
            2,
            2,
            |submit, _| {
                submit("dir")?;
                submit("link-a")?;
                submit("link-b")
            },
            |drive, _| {
                drive(
                    &mut |path, _: &AtomicBool, found: &mut dyn FnMut(bool) -> io::Result<()>| {
                        found(path != "dir")?;
                        Ok(path)
                    },
                )
            },
            |event| {
                match event {
                    Event::Discovered => found += 1,
                    Event::DiscoveryFinished => {}
                    Event::Processed(path) => sized.push(path),
                };
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        assert_eq!(found, 2);
        assert_eq!(sized, ["dir", "link-a", "link-b"]);
    }
    #[test]
    fn preserves_discovery_order_with_out_of_order_workers() {
        let mut seen = Vec::new();
        run(
            &AtomicBool::new(false),
            3,
            3,
            |submit, _| {
                for n in 0..20 {
                    submit(n)?;
                }
                Ok(())
            },
            |drive, _| {
                drive(
                    &mut |n, _: &AtomicBool, classify: &mut dyn FnMut(bool) -> io::Result<()>| {
                        classify(false)?;
                        if n == 0 {
                            thread::sleep(Duration::from_millis(20));
                        }
                        Ok(n)
                    },
                )
            },
            |n| {
                if let Event::Processed(n) = n {
                    seen.push(n);
                }
                ControlFlow::Continue(())
            },
        )
        .unwrap();
        assert_eq!(seen, (0..20).collect::<Vec<_>>());
    }
    #[test]
    fn cancelling_publication_releases_full_queues() {
        let result = run(
            &AtomicBool::new(false),
            1,
            2,
            |submit, _| {
                for n in 0..1000 {
                    submit(n)?;
                }
                Ok(())
            },
            |drive, _| {
                drive(
                    &mut |n, _: &AtomicBool, classify: &mut dyn FnMut(bool) -> io::Result<()>| {
                        classify(false)?;
                        Ok(n)
                    },
                )
            },
            |_| ControlFlow::Break(()),
        );
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }

    #[test]
    fn worker_error_stops_discovery_without_publishing_later_results() {
        let mut seen = Vec::new();
        let result = run(
            &AtomicBool::new(false),
            2,
            2,
            |submit, _| {
                for n in 0..1000 {
                    submit(n)?;
                }
                Ok(())
            },
            |drive, _| {
                drive(
                    &mut |n, _: &AtomicBool, classify: &mut dyn FnMut(bool) -> io::Result<()>| {
                        if n == 1 {
                            Err(io::Error::other("verification failed"))
                        } else {
                            classify(false)?;
                            Ok(n)
                        }
                    },
                )
            },
            |n| {
                if let Event::Processed(n) = n {
                    seen.push(n);
                }
                ControlFlow::Continue(())
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "verification failed");
        assert_eq!(seen, [0]);
    }

    #[test]
    fn worker_panic_unblocks_a_backpressured_producer() {
        let result = run(
            &AtomicBool::new(false),
            1,
            1,
            |submit, _| {
                for n in 0..1000 {
                    submit(n)?;
                }
                Ok(())
            },
            |drive, _| {
                drive(&mut |_,
                            _: &AtomicBool,
                            _: &mut dyn FnMut(bool) -> io::Result<()>|
                 -> io::Result<()> { panic!("worker failed") })
            },
            |_| ControlFlow::Continue(()),
        );
        assert_eq!(result.unwrap_err().to_string(), "scan worker panicked");
    }

    #[test]
    fn worker_initialization_error_unblocks_discovery() {
        let result = run(
            &AtomicBool::new(false),
            1,
            2,
            |submit, _| {
                for n in 0..1000 {
                    submit(n)?;
                }
                Ok(())
            },
            |_: &mut Drive<'_, u32, u32>, _| Err(io::Error::other("cannot open inspector")),
            |_| ControlFlow::Continue(()),
        );
        assert_eq!(result.unwrap_err().to_string(), "cannot open inspector");
    }

    #[test]
    fn publication_panic_unblocks_workers_and_discovery() {
        let result = run(
            &AtomicBool::new(false),
            1,
            2,
            |submit, _| {
                for n in 0..1000 {
                    submit(n)?;
                }
                Ok(())
            },
            |drive, _| {
                drive(
                    &mut |n, _: &AtomicBool, classify: &mut dyn FnMut(bool) -> io::Result<()>| {
                        classify(false)?;
                        Ok(n)
                    },
                )
            },
            |_| -> ControlFlow<()> { panic!("publication failed") },
        );
        assert_eq!(result.unwrap_err().to_string(), "scan publication panicked");
    }

    #[test]
    fn external_cancellation_interrupts_inflight_processing() {
        let cancelled = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(20));
                cancelled.store(true, Ordering::Release);
            });
            let result = run(
                &cancelled,
                1,
                1,
                |submit, _| submit(()),
                |drive, _| {
                    drive(&mut |(),
                                stop: &AtomicBool,
                                _: &mut dyn FnMut(bool) -> io::Result<()>|
                     -> io::Result<()> {
                        while !stop.load(Ordering::Acquire) {
                            thread::yield_now();
                        }
                        Err(interrupted())
                    })
                },
                |_| ControlFlow::Continue(()),
            );
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
        });
    }
}
