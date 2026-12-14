//! Generation-fenced provisional results for a requested full refresh.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use super::{Client, ForceRefreshState, StreamEvent};
use crate::{index::Revision, snapshot::Snapshot};

/// Provisional frames are never committed evidence or cleanup authority.
pub enum ForcedRefreshUpdate {
    Preview(Snapshot),
    Paged(super::ScanPreviewDescriptor),
    Clear,
    Problem(String),
}

/// Subscribe before admission, accept only the admitted generation, and return
/// the committed snapshot only after its ticket reports completion.
pub async fn stream_forced_refresh(
    client: &Client,
    requested: &Path,
    mut publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<Snapshot, String> {
    let (root, watermark) = stream_forced_refresh_indexed(client, requested, &mut publish).await?;
    let response = client
        .snapshot(&root)
        .await
        .map_err(|error| error.to_string())?;
    if response.watermark < watermark {
        publish(ForcedRefreshUpdate::Clear);
        return Err("server returned a snapshot older than the completed refresh".into());
    }
    let snapshot = response
        .snapshot
        .ok_or_else(|| "completed refresh has no committed snapshot".to_owned())?
        .into_snapshot()
        .map_err(|error| error.to_string())?;
    if dunce::simplified(&snapshot.root().path) != dunce::simplified(&root) {
        publish(ForcedRefreshUpdate::Clear);
        return Err("completed refresh returned a different root".into());
    }
    Ok(snapshot)
}

// A delayed descriptor must not revive a preview after a commit affecting the
// same filesystem scope. Parent and child indexed roots overlap as well.
pub(crate) fn preview_scope_current(
    status: &super::Status,
    root: &Path,
    base: Revision,
    cursor: Revision,
) -> bool {
    status.watermark >= cursor
        && base <= cursor
        && status.roots.iter().all(|entry| {
            let overlaps = crate::query::scope_in_root(&entry.root, root).is_some()
                || crate::query::scope_in_root(root, &entry.root).is_some();
            !overlaps || entry.revision <= base
        })
}

/// Wait for a ticketed refresh without materializing the committed index.
/// The caller must open the resulting root at or after the returned watermark.
pub async fn stream_forced_refresh_indexed(
    client: &Client,
    requested: &Path,
    mut publish: impl FnMut(ForcedRefreshUpdate),
) -> Result<(PathBuf, Revision), String> {
    let mut cursor = client
        .status()
        .await
        .map_err(|error| error.to_string())?
        .watermark;
    let mut stream = client
        .subscribe_preview(cursor)
        .await
        .map_err(|error| error.to_string())?;
    let ticket = client
        .force_refresh(requested)
        .await
        .map_err(|error| error.to_string())?;
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut pending_preview: Option<StreamEvent> = None;
    let mut current_paged: Option<super::ScanPreviewDescriptor> = None;
    loop {
        tokio::select! {
            _ = poll.tick() => {
                let status = client.force_refresh_status(&ticket).await.map_err(|error| {
                    publish(ForcedRefreshUpdate::Clear);
                    error.to_string()
                })?;
                if status.instance != ticket.instance || status.generation != ticket.generation
                    || dunce::simplified(&status.root) != dunce::simplified(requested) {
                    publish(ForcedRefreshUpdate::Clear);
                    return Err("forced refresh ticket no longer identifies the requested root".into());
                }
                match status.state {
                    ForceRefreshState::Pending => {}
                    ForceRefreshState::Failed { message } => {
                        publish(ForcedRefreshUpdate::Clear);
                        return Err(format!("forced refresh failed: {message}"));
                    }
                    ForceRefreshState::Complete { watermark } => {
                        publish(ForcedRefreshUpdate::Clear);
                        return Ok((status.root, watermark));
                    }
                }
            }
            event = async {
                if pending_preview.as_ref().is_some_and(|event| matches!(event,
                    StreamEvent::Preview { base, .. } if *base <= cursor)) {
                    Ok(pending_preview.take().expect("ready preview exists"))
                } else {
                    stream.recv_deferred().await
                }
            } => {
                match event.map_err(|error| {
                    publish(ForcedRefreshUpdate::Clear);
                    format!("forced refresh stream disconnected: {error}")
                })? {
                    event @ StreamEvent::Preview { .. } if matches!(&event,
                        StreamEvent::Preview { generation, instance, base, root, paged: Some(_), .. }
                            if *generation == ticket.generation && *instance == ticket.instance
                                && dunce::simplified(root) == dunce::simplified(requested) && *base > cursor) => {
                        // Keep one future-base paged frame until its ordered commits arrive.
                        pending_preview = Some(event);
                    }
                    StreamEvent::Preview { generation, instance, base, root, snapshot, paged, problem }
                        if generation == ticket.generation && instance == ticket.instance
                            && dunce::simplified(&root) == dunce::simplified(requested)
                            && base <= cursor && (base == cursor || paged.is_some() || snapshot.is_none()) => {
                        if let Some(descriptor) = paged {
                            let current = client.status().await.map_err(|error| {
                                publish(ForcedRefreshUpdate::Clear);
                                error.to_string()
                            })?;
                            if !preview_scope_current(&current, requested, base, cursor) {
                                current_paged = None;
                                publish(ForcedRefreshUpdate::Clear);
                                continue;
                            }
                            if snapshot.is_some() || problem.is_some() || descriptor.instance != instance
                                || descriptor.generation != generation || descriptor.base != base || descriptor.root != root {
                                publish(ForcedRefreshUpdate::Clear);
                                return Err("forced refresh returned an inconsistent preview descriptor".into());
                            }
                            current_paged = Some(descriptor.clone());
                            publish(ForcedRefreshUpdate::Paged(descriptor));
                            continue;
                        }
                        current_paged = None;
                        if let Some(problem) = problem { publish(ForcedRefreshUpdate::Problem(problem)); }
                        match snapshot {
                            Some(snapshot) => {
                                let snapshot = snapshot.into_snapshot().map_err(|error| error.to_string())?;
                                if dunce::simplified(&snapshot.root().path) != dunce::simplified(requested) {
                                    publish(ForcedRefreshUpdate::Clear);
                                    return Err("forced refresh preview returned a different root".into());
                                }
                                publish(ForcedRefreshUpdate::Preview(snapshot));
                            }
                            None => publish(ForcedRefreshUpdate::Clear),
                        }
                    }
                    StreamEvent::Commit { commit } => {
                        if commit.revision != Revision(cursor.0.saturating_add(1)) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("forced refresh stream has a revision gap".into());
                        }
                        let affected = commit.roots.iter().any(|delta| {
                            crate::query::scope_in_root(&delta.root, requested).is_some()
                                || crate::query::scope_in_root(requested, &delta.root).is_some()
                        });
                        stream.acknowledge(commit.revision).await.map_err(|error| error.to_string())?;
                        cursor = commit.revision;
                        if affected {
                            current_paged = None;
                            publish(ForcedRefreshUpdate::Clear);
                        }
                    }
                    StreamEvent::CommitPaged { revision } => {
                        if revision != Revision(cursor.0.saturating_add(1)) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("forced refresh stream has a revision gap".into());
                        }
                        // This consumer keeps no committed replica; the preview is a
                        // complete provisional snapshot fenced by the watermark.
                        stream.acknowledge(revision).await.map_err(|error| error.to_string())?;
                        cursor = revision;
                        let still_current = if let Some(descriptor) = &current_paged {
                            match client.status().await {
                                Ok(status) => preview_scope_current(&status, requested, descriptor.base, cursor),
                                Err(_) => false,
                            }
                        } else { false };
                        if !still_current {
                            current_paged = None;
                            publish(ForcedRefreshUpdate::Clear);
                        }
                    }
                    StreamEvent::Resnapshot { .. } => {
                        publish(ForcedRefreshUpdate::Clear);
                        return Err("forced refresh stream lost its revision history".into());
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_preview_requires_unchanged_overlapping_roots() {
        let parent = std::env::temp_dir().join("zdirstat-preview-fence");
        let root = parent.join("root");
        let sibling = parent.join("sibling");
        let mut status = super::super::Status {
            pid: 1,
            watermark: Revision(2),
            progress: Vec::new(),
            roots: vec![super::super::RootStatus {
                root: sibling,
                revision: Revision(2),
                configured: Some(true),
                reference_at: None,
            }],
        };
        assert!(preview_scope_current(
            &status,
            &root,
            Revision(1),
            Revision(2)
        ));
        assert!(!preview_scope_current(
            &status,
            &root,
            Revision(3),
            Revision(2)
        ));
        assert!(!preview_scope_current(
            &status,
            &root,
            Revision(1),
            Revision(3)
        ));
        status.roots.push(super::super::RootStatus {
            root: root.join("nested"),
            revision: Revision(2),
            configured: Some(true),
            reference_at: None,
        });
        assert!(!preview_scope_current(
            &status,
            &root,
            Revision(1),
            Revision(2)
        ));
        status.roots.pop();
        status.roots.push(super::super::RootStatus {
            root: parent,
            revision: Revision(2),
            configured: Some(true),
            reference_at: None,
        });
        assert!(!preview_scope_current(
            &status,
            &root,
            Revision(1),
            Revision(2)
        ));
    }
    #[tokio::test]
    async fn future_paged_preview_waits_for_commit_and_stops_on_scope_change() {
        use axum::{
            Json, Router,
            extract::{WebSocketUpgrade, ws::Message},
            routing::{get, post},
        };
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicU64, Ordering},
        };
        use tokio::sync::{mpsc, oneshot};
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("root");
        let sibling = fixture.path().join("sibling");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let root = dunce::canonicalize(root).unwrap();
        let sibling = dunce::canonicalize(sibling).unwrap();
        let revision = Arc::new(AtomicU64::new(0));
        let complete = Arc::new(AtomicBool::new(false));
        let (admitted, mut admitted_rx) = mpsc::unbounded_channel();
        let (first_release, first_gate) = oneshot::channel();
        let (second_release, second_gate) = oneshot::channel();
        let first_gate = Arc::new(tokio::sync::Mutex::new(Some(first_gate)));
        let second_gate = Arc::new(tokio::sync::Mutex::new(Some(second_gate)));
        let (acknowledged, mut acks) = mpsc::unbounded_channel();
        let status_root = root.clone();
        let status_sibling = sibling.clone();
        let status_revision = revision.clone();
        let force_root = root.clone();
        let force_complete = complete.clone();
        let stream_root = root.clone();
        let stream_revision = revision.clone();
        let routes = Router::new()
            .route(
                "/v1/status",
                get(move || {
                    let root = status_root.clone();
                    let sibling = status_sibling.clone();
                    let revision = status_revision.load(Ordering::SeqCst);
                    async move {
                        Json(super::super::Status {
                            pid: 1,
                            watermark: Revision(revision),
                            progress: Vec::new(),
                            roots: vec![
                                super::super::RootStatus {
                                    root,
                                    configured: Some(true),
                                    revision: Revision(if revision >= 2 { 2 } else { 0 }),
                                    reference_at: None,
                                },
                                super::super::RootStatus {
                                    root: sibling,
                                    configured: Some(true),
                                    revision: Revision(if revision >= 1 { 1 } else { 0 }),
                                    reference_at: None,
                                },
                            ],
                        })
                    }
                }),
            )
            .route(
                "/v1/refresh/force",
                post(move || {
                    let admitted = admitted.clone();
                    async move {
                        admitted.send(()).unwrap();
                        Json(super::super::ForceRefreshTicket {
                            generation: 1,
                            instance: "fixture".into(),
                        })
                    }
                }),
            )
            .route(
                "/v1/refresh/force-status",
                post(move || {
                    let root = force_root.clone();
                    let done = force_complete.load(Ordering::SeqCst);
                    async move {
                        Json(super::super::ForceRefreshStatus {
                            root,
                            generation: 1,
                            instance: "fixture".into(),
                            state: if done {
                                ForceRefreshState::Complete {
                                    watermark: Revision(2),
                                }
                            } else {
                                ForceRefreshState::Pending
                            },
                        })
                    }
                }),
            )
            .route(
                "/v1/stream",
                get(move |ws: WebSocketUpgrade| {
                    let root = stream_root.clone();
                    let revision = stream_revision.clone();
                    let first_gate = first_gate.clone();
                    let second_gate = second_gate.clone();
                    let acknowledged = acknowledged.clone();
                    async move {
                        ws.on_upgrade(move |mut socket| async move {
                            let send = |event: StreamEvent| {
                                Message::Text(serde_json::to_string(&event).unwrap().into())
                            };
                            socket
                                .send(send(StreamEvent::Ready {
                                    watermark: Revision(0),
                                }))
                                .await
                                .unwrap();
                            first_gate.lock().await.take().unwrap().await.unwrap();
                            revision.store(1, Ordering::SeqCst);
                            let descriptor = super::super::ScanPreviewDescriptor {
                                instance: "fixture".into(),
                                producer: 1,
                                generation: 1,
                                epoch: 0,
                                base: Revision(1),
                                revision: Revision(1),
                                root: root.clone(),
                            };
                            socket
                                .send(send(StreamEvent::Preview {
                                    generation: 1,
                                    instance: "fixture".into(),
                                    base: Revision(1),
                                    root: root.clone(),
                                    snapshot: None,
                                    paged: Some(descriptor),
                                    problem: None,
                                }))
                                .await
                                .unwrap();
                            socket
                                .send(send(StreamEvent::CommitPaged {
                                    revision: Revision(1),
                                }))
                                .await
                                .unwrap();
                            if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                acknowledged.send(ack.to_string()).unwrap();
                            }
                            second_gate.lock().await.take().unwrap().await.unwrap();
                            revision.store(2, Ordering::SeqCst);
                            socket
                                .send(send(StreamEvent::CommitPaged {
                                    revision: Revision(2),
                                }))
                                .await
                                .unwrap();
                            if let Some(Ok(Message::Text(ack))) = socket.recv().await {
                                acknowledged.send(ack.to_string()).unwrap();
                            }
                            std::future::pending::<()>().await;
                        })
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let client = Client::new(&endpoint, None, None).unwrap();
        let requested = root.clone();
        let (events, mut updates) = mpsc::unbounded_channel();
        let worker = tokio::spawn(async move {
            stream_forced_refresh_indexed(&client, &requested, |event| {
                let name = match event {
                    ForcedRefreshUpdate::Paged(_) => "paged",
                    ForcedRefreshUpdate::Clear => "clear",
                    _ => "other",
                };
                events.send(name).unwrap();
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(10), admitted_rx.recv())
            .await
            .unwrap()
            .unwrap();
        first_release.send(()).unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(10), acks.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack, "{\"ack\":1}");
        tokio::time::timeout(Duration::from_secs(10), async {
            while updates.recv().await.unwrap() != "paged" {}
        })
        .await
        .unwrap();
        second_release.send(()).unwrap();
        let ack = tokio::time::timeout(Duration::from_secs(10), acks.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack, "{\"ack\":2}");
        tokio::time::timeout(Duration::from_secs(10), async {
            while updates.recv().await.unwrap() != "clear" {}
        })
        .await
        .unwrap();
        complete.store(true, Ordering::SeqCst);
        let result = tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(result, (root, Revision(2)));
        server.abort();
    }
}
