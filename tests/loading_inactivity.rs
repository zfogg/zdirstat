use std::time::Duration;
use zdirstat::loading::timeout_on_inactivity;

#[tokio::test]
async fn growing_progress_extends_deadline_but_repeated_progress_does_not() {
    let (sender, receiver) = tokio::sync::watch::channel(0_u64);
    let producer = tokio::spawn(async move {
        for value in 1..=4 {
            tokio::time::sleep(Duration::from_millis(40)).await;
            sender.send_replace(value);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        42
    });
    assert_eq!(
        timeout_on_inactivity(
            Duration::from_millis(90),
            Duration::from_millis(90),
            receiver,
            producer
        )
        .await
        .unwrap()
        .unwrap(),
        42
    );

    let (sender, receiver) = tokio::sync::watch::channel(0_u64);
    let producer = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            sender.send_replace(0);
        }
    });
    assert!(
        timeout_on_inactivity(
            Duration::from_millis(100),
            Duration::from_millis(100),
            receiver,
            std::future::pending::<()>()
        )
        .await
        .is_err()
    );
    producer.abort();
}

#[tokio::test]
async fn closed_progress_channel_still_times_out() {
    let (sender, receiver) = tokio::sync::watch::channel(0_u64);
    drop(sender);
    assert!(
        timeout_on_inactivity(
            Duration::from_millis(30),
            Duration::from_millis(30),
            receiver,
            std::future::pending::<()>()
        )
        .await
        .is_err()
    );
}
