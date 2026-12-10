//! Generation-fenced provisional results for a requested full refresh.
use std::{path::Path, time::Duration};

use super::{Client, ForceRefreshState, StreamEvent};
use crate::{index::Revision, snapshot::Snapshot};

/// Provisional frames are never committed evidence or cleanup authority.
pub enum ForcedRefreshUpdate {
    Preview(Snapshot),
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
                        let response = client.snapshot(&status.root).await.map_err(|error| error.to_string())?;
                        if response.watermark < watermark {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("server returned a snapshot older than the completed refresh".into());
                        }
                        let snapshot = response.snapshot.ok_or_else(|| "completed refresh has no committed snapshot".to_owned())?
                            .into_snapshot().map_err(|error| error.to_string())?;
                        if dunce::simplified(&snapshot.root().path) != dunce::simplified(&status.root) {
                            publish(ForcedRefreshUpdate::Clear);
                            return Err("completed refresh returned a different root".into());
                        }
                        return Ok(snapshot);
                    }
                }
            }
            event = stream.recv_deferred() => {
                match event.map_err(|error| {
                    publish(ForcedRefreshUpdate::Clear);
                    format!("forced refresh stream disconnected: {error}")
                })? {
                    StreamEvent::Preview { generation, instance, base, root, snapshot, problem }
                        if generation == ticket.generation && instance == ticket.instance
                            && dunce::simplified(&root) == dunce::simplified(requested) && base == cursor => {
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
                        stream.acknowledge(commit.revision).await.map_err(|error| error.to_string())?;
                        cursor = commit.revision;
                        publish(ForcedRefreshUpdate::Clear);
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
                        publish(ForcedRefreshUpdate::Clear);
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
