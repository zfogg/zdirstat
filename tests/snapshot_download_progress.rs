use axum::{Router, body::Body, response::Response, routing::post};
use futures_util::StreamExt;
use hyper::body::Bytes;
use std::{
    convert::Infallible,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};
use zdirstat::api::{Client, Error};

#[tokio::test]
async fn snapshot_download_reports_bytes_only_for_successful_responses() {
    let calls = Arc::new(AtomicUsize::new(0));
    let routes = Router::new()
        .route(
            "/v1/scoped-snapshot",
            post({
                let calls = calls.clone();
                move || {
                    let call = calls.fetch_add(1, Ordering::SeqCst);
                    async move {
                        if call == 2 {
                            return Response::builder()
                                .status(409)
                                .body(Body::from(
                                    r#"{"code":"watermark_changed","message":"changed"}"#,
                                ))
                                .unwrap();
                        }
                        if call == 3 {
                            return Response::builder()
                                .header("content-length", 512_u64 * 1024 * 1024 + 1)
                                .body(Body::from_stream(
                                    futures_util::stream::once(async {
                                        Ok::<_, Infallible>(Bytes::from_static(b" "))
                                    })
                                    .chain(futures_util::stream::pending()),
                                ))
                                .unwrap();
                        }
                        let parts = [
                            Bytes::from_static(br#"{"watermark":0,"#),
                            Bytes::from_static(br#""snapshot":null}"#),
                        ];
                        let total: usize = parts.iter().map(Bytes::len).sum();
                        let mut builder =
                            Response::builder().header("content-type", "application/json");
                        if call == 0 {
                            builder = builder.header("content-length", total);
                        }
                        builder
                            .body(Body::from_stream(futures_util::stream::iter(
                                parts.into_iter().map(Ok::<_, Infallible>),
                            )))
                            .unwrap()
                    }
                }
            }),
        )
        .route(
            "/v1/snapshot",
            post(|| async {
                Response::builder()
                    .body(Body::from_stream(futures_util::stream::iter([
                        Ok::<_, Infallible>(Bytes::from_static(br#"{"watermark":0,"#)),
                        Ok::<_, Infallible>(Bytes::from_static(br#""snapshot":null}"#)),
                    ])))
                    .unwrap()
            }),
        );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = Client::new(&endpoint, None, None).unwrap();
    let path = std::env::current_dir().unwrap();
    let seen = Mutex::new(Vec::new());
    let report = |done, total| seen.lock().unwrap().push((done, total));
    let response = client
        .scoped_snapshot_at_with_progress(&path, &path, None, &report)
        .await
        .unwrap();
    assert!(response.snapshot.is_none());
    let observed = std::mem::take(&mut *seen.lock().unwrap());
    let total = observed[0].1.unwrap();
    assert_eq!(observed.first(), Some(&(0, Some(total))));
    assert_eq!(observed.last(), Some(&(total, Some(total))));
    assert!(observed.windows(2).all(|pair| pair[0].0 <= pair[1].0));

    client
        .scoped_snapshot_at_with_progress(&path, &path, None, &report)
        .await
        .unwrap();
    let observed = std::mem::take(&mut *seen.lock().unwrap());
    assert!(observed.iter().all(|(_, total)| total.is_none()));
    assert!(observed.last().unwrap().0 > 0);

    assert!(matches!(
        client
            .scoped_snapshot_at_with_progress(&path, &path, None, &report)
            .await,
        Err(Error::Response { status: 409, .. })
    ));
    assert!(seen.lock().unwrap().is_empty());
    let oversized = client
        .scoped_snapshot_at_with_progress(&path, &path, None, &report)
        .await;
    assert!(
        matches!(&oversized, Err(Error::Protocol(message)) if message.contains("length limit")),
        "unexpected oversized response result: {oversized:?}"
    );
    assert!(seen.lock().unwrap().is_empty());
    let response = client.snapshot_with_progress(&path, &report).await.unwrap();
    assert!(response.snapshot.is_none());
    let observed = std::mem::take(&mut *seen.lock().unwrap());
    assert_eq!(observed.first(), Some(&(0, None)));
    assert!(observed.last().unwrap().0 > 0);
    server.abort();
}

#[tokio::test]
async fn fast_chunks_coalesce_progress_and_flush_the_final_count() {
    let prefix = Bytes::from_static(br#"{"watermark":0,"snapshot":null}"#);
    let total = prefix.len() + 80;
    let routes = Router::new().route(
        "/v1/scoped-snapshot",
        post(move || {
            let prefix = prefix.clone();
            async move {
                let chunks =
                    futures_util::stream::unfold((0, prefix), |(index, prefix)| async move {
                        if index > 80 {
                            return None;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        let data = if index == 0 {
                            prefix.clone()
                        } else {
                            Bytes::from_static(b" ")
                        };
                        Some((Ok::<_, Infallible>(data), (index + 1, prefix)))
                    });
                Response::builder()
                    .header("content-length", total)
                    .body(Body::from_stream(chunks))
                    .unwrap()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
    let client = Client::new(&endpoint, None, None).unwrap();
    let path = std::env::current_dir().unwrap();
    let seen = Mutex::new(Vec::new());
    let report = |done, total| {
        seen.lock()
            .unwrap()
            .push((std::time::Instant::now(), done, total))
    };
    client
        .scoped_snapshot_at_with_progress(&path, &path, None, &report)
        .await
        .unwrap();
    let seen = seen.into_inner().unwrap();
    assert_eq!(seen.first().unwrap().1, 0);
    assert_eq!(seen.last().unwrap().1, total as u64);
    assert!(
        seen.iter()
            .any(|(_, done, _)| *done > 0 && *done < total as u64)
    );
    for pair in seen[..seen.len() - 1].windows(2) {
        assert!(pair[1].0.duration_since(pair[0].0) >= std::time::Duration::from_millis(500));
    }
    server.abort();
}
