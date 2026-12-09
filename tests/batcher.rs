use std::cell::Cell;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use zdirstat::utils::batcher::{CommitPipeline, MIN_BATCH_INTERVAL, PushError};

type Pipeline = CommitPipeline<u32, Vec<u32>>;

fn pipeline(inputs: usize, publications: usize) -> Pipeline {
    Pipeline::new(
        NonZeroUsize::new(inputs).unwrap(),
        NonZeroUsize::new(publications).unwrap(),
    )
}

fn commit(items: &[u32]) -> Result<Option<Vec<u32>>, ()> {
    Ok(Some(items.to_vec()))
}

fn no_commit(_: &[u32]) -> Result<Option<Vec<u32>>, ()> {
    panic!("unexpected transaction")
}

fn no_publish(_: &[Vec<u32>]) -> Result<(), ()> {
    panic!("unexpected publication")
}

#[test]
fn first_arrival_opens_window_and_idle_starts_a_new_window() {
    let mut pipeline = pipeline(4, 4);
    let start = Instant::now();
    let one_ns = Duration::from_nanos(1);
    assert_eq!(MIN_BATCH_INTERVAL, Duration::from_nanos(16_666_667));
    assert_eq!(pipeline.next_deadline(), None);
    assert!(!pipeline.is_finished());
    let idle = pipeline.drive(|| start, no_commit, no_publish);
    assert_eq!((idle.commit, idle.publish), (None, None));

    let end = start + MIN_BATCH_INTERVAL;
    pipeline.try_push(9, start).unwrap();
    pipeline.try_push(4, end - one_ns).unwrap();
    assert_eq!(pipeline.next_deadline(), Some(end));
    let before = pipeline.drive(|| end - one_ns, no_commit, no_publish);
    assert_eq!((before.commit, before.publish), (None, None));

    let ready = pipeline.drive(
        || end,
        commit,
        |items| {
            assert_eq!(items, &[vec![9, 4]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((ready.commit, ready.publish), (Some(Ok(())), Some(Ok(()))));
    assert_eq!(pipeline.next_deadline(), None);

    let after_idle = start + Duration::from_secs(10);
    pipeline.try_push(2, after_idle).unwrap();
    assert_eq!(
        pipeline.next_deadline(),
        Some(after_idle + MIN_BATCH_INTERVAL)
    );
    let idle = pipeline.drive(|| after_idle, no_commit, no_publish);
    assert_eq!((idle.commit, idle.publish), (None, None));
}

#[test]
fn continuous_bursts_preserve_every_item_and_bound_both_rates() {
    let mut pipeline = pipeline(5, 2);
    let start = Instant::now();
    let mut commits = Vec::new();
    let mut publications = Vec::new();
    let mut published_items = Vec::new();

    for batch in 0..180 {
        let opened = start + MIN_BATCH_INTERVAL * batch;
        for item in batch * 5..batch * 5 + 5 {
            pipeline.try_push(item, opened).unwrap();
        }
        assert_eq!(
            pipeline.try_push(u32::MAX, opened),
            Err(PushError::Full(u32::MAX))
        );
        let end = opened + MIN_BATCH_INTERVAL;
        assert_eq!(pipeline.next_deadline(), Some(end));
        let ready = pipeline.drive(
            || end,
            |items| {
                commits.push(end);
                commit(items)
            },
            |records| {
                publications.push(end);
                published_items.extend(records.iter().flatten().copied());
                Ok::<_, ()>(())
            },
        );
        assert_eq!((ready.commit, ready.publish), (Some(Ok(())), Some(Ok(()))));
    }

    assert_eq!(published_items, (0..900).collect::<Vec<_>>());
    assert_eq!(commits.len(), 180);
    assert_eq!(publications, commits);
    for attempts in [&commits, &publications] {
        for span in attempts.windows(61) {
            assert!(span[60] - span[0] >= Duration::from_secs(1));
        }
    }
    assert_eq!(pipeline.next_deadline(), None);
}

#[test]
fn transaction_failure_retains_the_exact_prefix_and_never_publishes_it_early() {
    let mut pipeline = pipeline(5, 2);
    let start = Instant::now();
    let first = start + MIN_BATCH_INTERVAL;
    pipeline.try_push(1, start).unwrap();
    pipeline.try_push(2, start).unwrap();
    let failure = pipeline.drive(
        || first,
        |items| {
            assert_eq!(items, &[1, 2]);
            Err("rollback")
        },
        no_publish,
    );
    assert_eq!(
        (failure.commit, failure.publish),
        (Some(Err("rollback")), None)
    );

    let retry_at = first + MIN_BATCH_INTERVAL;
    pipeline.try_push(3, first).unwrap();
    pipeline.try_push(4, first).unwrap();
    pipeline.try_push(5, retry_at).unwrap();
    assert_eq!(pipeline.try_push(6, retry_at), Err(PushError::Full(6)));
    assert_eq!(pipeline.next_deadline(), Some(retry_at));
    let early = pipeline.drive(|| retry_at - Duration::from_nanos(1), no_commit, no_publish);
    assert_eq!((early.commit, early.publish), (None, None));

    let retried = pipeline.drive(
        || retry_at,
        commit,
        |records| {
            assert_eq!(records, &[vec![1, 2]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!(
        (retried.commit, retried.publish),
        (Some(Ok(())), Some(Ok(())))
    );

    pipeline.try_push(6, retry_at).unwrap();
    let next_at = retry_at + MIN_BATCH_INTERVAL;
    let next = pipeline.drive(
        || next_at,
        commit,
        |records| {
            assert_eq!(records, &[vec![3, 4, 5, 6]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((next.commit, next.publish), (Some(Ok(())), Some(Ok(()))));
    assert_eq!(pipeline.next_deadline(), None);
}

#[test]
fn publication_failure_backpressures_writes_and_retries_without_recommitting() {
    let mut pipeline = pipeline(1, 1);
    let start = Instant::now();
    let first = start + MIN_BATCH_INTERVAL;
    pipeline.try_push(1, start).unwrap();
    let failed = pipeline.drive(
        || first,
        commit,
        |records| {
            assert_eq!(records, &[vec![1]]);
            Err("delivery unavailable")
        },
    );
    assert_eq!(
        (failed.commit, failed.publish),
        (Some(Ok(())), Some(Err("delivery unavailable")))
    );
    pipeline.try_push(2, first).unwrap();
    assert_eq!(pipeline.try_push(3, first), Err(PushError::Full(3)));

    let retry_at = first + MIN_BATCH_INTERVAL;
    let failed = pipeline.drive(
        || retry_at,
        no_commit,
        |records| {
            assert_eq!(records, &[vec![1]]);
            Err("still unavailable")
        },
    );
    assert_eq!(
        (failed.commit, failed.publish),
        (None, Some(Err("still unavailable")))
    );
    let recovered_at = retry_at + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(recovered_at));
    let blocked = pipeline.drive(|| retry_at, no_commit, no_publish);
    assert_eq!((blocked.commit, blocked.publish), (None, None));

    let recovered = pipeline.drive(
        || recovered_at,
        |items| {
            assert_eq!(items, &[2]);
            commit(items)
        },
        |records| {
            assert_eq!(records, &[vec![1]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!(
        (recovered.commit, recovered.publish),
        (Some(Ok(())), Some(Ok(())))
    );
    let next_at = recovered_at + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(next_at));
    let next = pipeline.drive(
        || next_at,
        no_commit,
        |records| {
            assert_eq!(records, &[vec![2]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((next.commit, next.publish), (None, Some(Ok(()))));
    assert_eq!(pipeline.next_deadline(), None);
}

#[test]
fn a_failed_publication_keeps_its_membership_while_writes_continue() {
    let mut pipeline = pipeline(3, 3);
    let start = Instant::now();
    let first = start + MIN_BATCH_INTERVAL;
    let second = first + MIN_BATCH_INTERVAL;
    let third = second + MIN_BATCH_INTERVAL;
    pipeline.try_push(1, start).unwrap();
    let unavailable = pipeline.drive(
        || first,
        commit,
        |records| {
            assert_eq!(records, &[vec![1]]);
            Err("unavailable")
        },
    );
    assert_eq!(
        (unavailable.commit, unavailable.publish),
        (Some(Ok(())), Some(Err("unavailable")))
    );

    pipeline.try_push(2, first).unwrap();
    let recovered = pipeline.drive(
        || second,
        commit,
        |records| {
            assert_eq!(records, &[vec![1]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!(
        (recovered.commit, recovered.publish),
        (Some(Ok(())), Some(Ok(())))
    );

    pipeline.try_push(3, second).unwrap();
    let rolled_back = pipeline.drive(
        || third,
        |items| {
            assert_eq!(items, &[3]);
            Err("rollback")
        },
        |records| {
            assert_eq!(records, &[vec![2]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!(
        (rolled_back.commit, rolled_back.publish),
        (Some(Err("rollback")), Some(Ok(())))
    );

    pipeline.close();
    let retry = third + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(retry));
    assert!(!pipeline.is_finished());
    let drained = pipeline.drive(
        || retry,
        commit,
        |records| {
            assert_eq!(records, &[vec![3]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!(
        (drained.commit, drained.publish),
        (Some(Ok(())), Some(Ok(())))
    );
    assert!(pipeline.is_finished());
}

#[test]
fn slow_publication_has_its_own_cadence_and_coalesces_whole_commits() {
    let mut pipeline = pipeline(4, 4);
    let start = Instant::now();
    let now = Cell::new(start + MIN_BATCH_INTERVAL);
    let clock = || now.get();
    pipeline.try_push(1, start).unwrap();
    let first = pipeline.drive(clock, commit, |records| {
        assert_eq!(records, &[vec![1]]);
        now.set(clock() + MIN_BATCH_INTERVAL);
        Ok::<_, ()>(())
    });
    assert_eq!((first.commit, first.publish), (Some(Ok(())), Some(Ok(()))));

    // Represent an upstream observation that arrived during publication.
    pipeline.try_push(2, start + MIN_BATCH_INTERVAL).unwrap();
    let second = pipeline.drive(clock, commit, no_publish);
    assert_eq!((second.commit, second.publish), (Some(Ok(())), None));

    pipeline.try_push(3, clock()).unwrap();
    let next_at = clock() + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(next_at));
    now.set(next_at);
    let next = pipeline.drive(clock, commit, |records| {
        assert_eq!(records, &[vec![2], vec![3]]);
        Ok::<_, ()>(())
    });
    assert_eq!((next.commit, next.publish), (Some(Ok(())), Some(Ok(()))));
}

#[test]
fn slow_transaction_publishes_on_return_and_spaces_the_next_transaction() {
    let mut pipeline = pipeline(4, 4);
    let start = Instant::now();
    let now = Cell::new(start + MIN_BATCH_INTERVAL);
    let clock = || now.get();
    pipeline.try_push(1, start).unwrap();
    let completion = clock() + Duration::from_millis(80);
    let first = pipeline.drive(
        clock,
        |items| {
            now.set(completion);
            commit(items)
        },
        |records| {
            assert_eq!(clock(), completion);
            assert_eq!(records, &[vec![1]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((first.commit, first.publish), (Some(Ok(())), Some(Ok(()))));

    pipeline.try_push(2, start + MIN_BATCH_INTERVAL).unwrap();
    let next_at = completion + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(next_at));
    let too_soon = pipeline.drive(clock, no_commit, no_publish);
    assert_eq!((too_soon.commit, too_soon.publish), (None, None));
}

#[test]
fn shutdown_drains_both_queues_at_their_normal_deadlines() {
    let start = Instant::now();
    let mut idle = pipeline(1, 1);
    idle.close();
    assert!(idle.is_finished());
    assert_eq!(idle.next_deadline(), None);

    let mut pipeline = pipeline(2, 2);
    pipeline.try_push(1, start).unwrap();
    pipeline.close();
    pipeline.close();
    assert_eq!(pipeline.try_push(2, start), Err(PushError::Closed(2)));
    assert!(!pipeline.is_finished());
    let before = pipeline.drive(|| start, no_commit, no_publish);
    assert_eq!((before.commit, before.publish), (None, None));

    let first = start + MIN_BATCH_INTERVAL;
    let failed = pipeline.drive(|| first, commit, |_| Err("shutting down"));
    assert_eq!(
        (failed.commit, failed.publish),
        (Some(Ok(())), Some(Err("shutting down")))
    );
    assert!(!pipeline.is_finished());
    let final_at = first + MIN_BATCH_INTERVAL;
    assert_eq!(pipeline.next_deadline(), Some(final_at));

    let delivered = pipeline.drive(
        || final_at,
        no_commit,
        |records| {
            assert_eq!(records, &[vec![1]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((delivered.commit, delivered.publish), (None, Some(Ok(()))));
    assert!(pipeline.is_finished());
    assert_eq!(pipeline.next_deadline(), None);
}

#[test]
fn no_op_transaction_drains_without_a_publication() {
    let mut pipeline = pipeline(1, 1);
    let start = Instant::now();
    pipeline.try_push(1, start).unwrap();
    pipeline.close();
    let result = pipeline.drive(
        || start + MIN_BATCH_INTERVAL,
        |items| {
            assert_eq!(items, &[1]);
            Ok::<_, ()>(None)
        },
        no_publish,
    );
    assert_eq!((result.commit, result.publish), (Some(Ok(())), None));
    assert!(pipeline.is_finished());
}

#[test]
fn commit_can_report_a_stale_input_and_publish_the_valid_neighbor() {
    let mut pipeline = pipeline(2, 2);
    let start = Instant::now();
    pipeline.try_push(10, start).unwrap();
    pipeline.try_push(11, start).unwrap();
    let mut rejected = Vec::new();
    let ready = pipeline.drive(
        || start + MIN_BATCH_INTERVAL,
        |items| {
            assert_eq!(items, &[10, 11]);
            let (stale, valid): (Vec<_>, Vec<_>) =
                items.iter().copied().partition(|item| *item == 10);
            rejected.extend(stale);
            Ok::<_, ()>(Some(valid))
        },
        |records| {
            assert_eq!(records, &[vec![11]]);
            Ok::<_, ()>(())
        },
    );
    assert_eq!((ready.commit, ready.publish), (Some(Ok(())), Some(Ok(()))));
    assert_eq!(rejected, vec![10]);
    assert_eq!(pipeline.next_deadline(), None);
}
