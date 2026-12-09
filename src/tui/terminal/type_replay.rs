//! Dedicated, revision-pinned replay for retained file-type scopes.
//! The caller keeps these feeds alive through proof and staging.
use super::type_marks::PreparedTypes;
use crate::{
    api::Client,
    index::Revision,
    tui::{
        paged_live::PagedFeed,
        types_evidence::{TypeReplayFence, TypeScopeEvidence, VerifiedTypeScope},
    },
};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

struct Feed {
    feed: PagedFeed,
    receipt: TypeReplayFence,
    ready: bool,
}

pub(super) struct TypeReplay {
    evidence: TypeScopeEvidence,
    feeds: Vec<Feed>,
    target: Revision,
    deadline: Instant,
}

impl TypeReplay {
    pub(super) fn start(
        client: &Client,
        prepared: PreparedTypes,
        target: Revision,
        interval: Duration,
        timeout: Duration,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        let mut feeds = Vec::with_capacity(prepared.groups.len());
        for group in prepared.groups {
            if cancelled.load(Ordering::Acquire) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "type proof cancelled",
                ));
            }
            let from = group.frame.page.watermark;
            if from > target {
                return Err(io::Error::other("type baseline is newer than review"));
            }
            let source = group.frame.snapshot.root().path.clone();
            let feed = PagedFeed::start_with_canonical(
                client.clone(),
                group.frame.request.clone(),
                None,
                interval,
            )?;
            feed.offer_saved_baseline(group.frame, group.interests, 0, false)
                .ok_or_else(|| io::Error::other("type proof token exhausted"))?;
            let receipt = prepared.evidence.begin_replay(&feed, &source, from)?;
            feeds.push(Feed {
                feed,
                receipt,
                ready: false,
            });
        }
        Ok(Self {
            evidence: prepared.evidence,
            feeds,
            target,
            deadline: Instant::now() + timeout,
        })
    }

    /// Monitors are useful only while this coordinator continues to own and
    /// service the feeds. The future host lease must keep it alive.
    pub(super) fn monitors(
        &self,
    ) -> io::Result<Vec<crate::tui::types_evidence::TypeReplayMonitor>> {
        self.feeds
            .iter()
            .map(|item| item.receipt.monitor(&item.feed, self.target))
            .collect()
    }

    pub(super) fn poll(&mut self) -> io::Result<Option<Vec<VerifiedTypeScope>>> {
        if self.feeds.iter().any(|feed| !feed.ready) && Instant::now() >= self.deadline {
            return Err(io::Error::other("type proof timed out"));
        }
        for item in &mut self.feeds {
            item.feed.poll_stage();
            let view = item.feed.view.borrow().clone();
            if view.observed.is_some_and(|revision| revision > self.target) {
                return Err(io::Error::other("type proof advanced beyond review"));
            }
            if item.ready {
                if !view.connected
                    || view.refreshing
                    || view.problem.is_some()
                    || !view.identity_changes.is_empty()
                    || view.transition_revision.is_some()
                    || view.observed != Some(self.target)
                    || !item.feed.interest_ready(&view)
                {
                    return Err(io::Error::other("type proof continuity changed"));
                }
                continue;
            }
            match self
                .evidence
                .apply_replayed(&item.feed, &item.receipt, self.target)
            {
                Ok(()) => item.ready = true,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        if self.feeds.iter().all(|item| item.ready) {
            // Each receipt checks the current feed snapshot itself. Recheck all
            // feeds after the last one catches up, not an earlier cloned view.
            for item in &self.feeds {
                self.evidence
                    .apply_replayed(&item.feed, &item.receipt, self.target)?;
            }
            Ok(Some(self.evidence.verified(self.target)?))
        } else {
            Ok(None)
        }
    }
}

/// Owns dedicated replay feeds after capture. Dropping this handle requests
/// cancellation; the background thread retains admission until every feed exits.
pub(super) struct TypeProofWorker {
    cancelled: std::sync::Arc<AtomicBool>,
    alive: std::sync::Arc<AtomicBool>,
    reply: std::sync::mpsc::Receiver<
        Result<
            (
                Vec<crate::cleanup::IndexedScopeMarks>,
                Vec<crate::tui::types_evidence::TypeReplayMonitor>,
            ),
            String,
        >,
    >,
    monitors: Option<Vec<crate::tui::types_evidence::TypeReplayMonitor>>,
}

impl TypeProofWorker {
    pub(super) fn start(
        client: Client,
        marks: super::type_marks::TypeMarks,
        target: Revision,
        admission: &super::source_proofs::ProofAdmission,
        directory: std::path::PathBuf,
        interval: Duration,
        timeout: Duration,
    ) -> io::Result<Self> {
        let lease = admission.acquire()?;
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let alive = std::sync::Arc::new(AtomicBool::new(false));
        let stop = cancelled.clone();
        let running = alive.clone();
        let (send, reply) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("zdirstat-type-proofs".into())
            .spawn(move || {
                let _lease = lease;
                let run = || -> Result<(), String> {
                    let prepared = marks.prepare().map_err(|error| error.to_string())?;
                    let mut replay =
                        TypeReplay::start(&client, prepared, target, interval, timeout, &stop)
                            .map_err(|error| error.to_string())?;
                    let scopes = loop {
                        if stop.load(Ordering::Acquire) {
                            return Err("type proof cancelled".into());
                        }
                        match replay.poll().map_err(|error| error.to_string())? {
                            Some(scopes) => break scopes,
                            None => std::thread::sleep(Duration::from_millis(10)),
                        }
                    };
                    let monitors = replay.monitors().map_err(|error| error.to_string())?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| error.to_string())?;
                    let captured = runtime.block_on(async {
                        let capture = capture_scopes(&client, scopes, &directory, &stop);
                        tokio::pin!(capture);
                        loop {
                            tokio::select! {
                                result = &mut capture => break result,
                                () = tokio::time::sleep(Duration::from_millis(10)) => {
                                    if stop.load(Ordering::Acquire) || !monitors.iter().all(|monitor| monitor.valid()) || replay.poll().is_err() {
                                        stop.store(true, Ordering::Release);
                                        let closed = capture.await;
                                        break Err(match closed {
                                            Err(error) => format!("type proof invalidated during capture: {error}"),
                                            Ok(_) => "type proof invalidated during capture".into(),
                                        });
                                    }
                                }
                            }
                        }
                    })?;
                    if stop.load(Ordering::Acquire)
                        || !monitors.iter().all(|monitor| monitor.valid())
                    {
                        return Err("type proof changed before staging".into());
                    }
                    running.store(true, Ordering::Release);
                    send.send(Ok((captured, monitors.clone())))
                        .map_err(|_| "type proof consumer closed".to_string())?;
                    while !stop.load(Ordering::Acquire) {
                        if !monitors.iter().all(|monitor| monitor.valid()) || replay.poll().is_err()
                        {
                            return Err("type proof changed after staging".into());
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Ok(())
                };
                if let Err(error) = run() {
                    running.store(false, Ordering::Release);
                    let _ = send.send(Err(error));
                }
                running.store(false, Ordering::Release);
            })?;
        Ok(Self {
            cancelled,
            alive,
            reply,
            monitors: None,
        })
    }

    pub(super) fn poll(&mut self) -> io::Result<Option<Vec<crate::cleanup::IndexedScopeMarks>>> {
        match self.reply.try_recv() {
            Ok(Ok((scopes, monitors))) => {
                self.monitors = Some(monitors);
                if !self.valid() {
                    return Err(io::Error::other("type proof changed before handoff"));
                }
                Ok(Some(scopes))
            }
            Ok(Err(error)) => Err(io::Error::other(error)),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("type proof worker stopped"))
            }
        }
    }

    pub(super) fn valid(&self) -> bool {
        self.alive.load(Ordering::Acquire)
            && self
                .monitors
                .as_ref()
                .is_some_and(|monitors| monitors.iter().all(|monitor| monitor.valid()))
    }
}

impl Drop for TypeProofWorker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

/// Capture pinned memberships without abandoning an in-flight ranked session.
/// Cancellation is signalled and the future is awaited so session close errors
/// are not lost.
pub(super) async fn capture_scopes(
    client: &Client,
    scopes: Vec<VerifiedTypeScope>,
    directory: &std::path::Path,
    cancelled: &AtomicBool,
) -> Result<Vec<crate::cleanup::IndexedScopeMarks>, String> {
    let mut captured = Vec::with_capacity(scopes.len());
    for scope in scopes {
        if cancelled.load(Ordering::Acquire) {
            return Err("type capture cancelled".into());
        }
        let (stop, receiver) = tokio::sync::watch::channel(false);
        let operation = scope.capture(client, directory.to_owned(), receiver);
        tokio::pin!(operation);
        let result = loop {
            tokio::select! {
                result = &mut operation => break result,
                () = tokio::time::sleep(Duration::from_millis(10)) => {
                    if cancelled.load(Ordering::Acquire) {
                        stop.send_replace(true);
                        let closed = operation.await;
                        return Err(match closed {
                            Err(error) => format!("type capture cancelled: {error}"),
                            Ok(_) => "type capture cancelled".into(),
                        });
                    }
                }
            }
        }?;
        if cancelled.load(Ordering::Acquire) {
            return Err("type capture cancelled".into());
        }
        captured.push(result);
    }
    Ok(captured)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::{Api, DirectoryRequest, ListenerConfig, Refresh, RefreshReply},
        file_type::TypeKey,
        index::Index,
    };
    use std::{
        collections::BTreeSet,
        fs,
        ops::ControlFlow,
        path::{Path, PathBuf},
        sync::Arc,
    };
    struct Fresh(PathBuf);
    impl Refresh for Fresh {
        fn roots(&self) -> Vec<PathBuf> {
            vec![self.0.clone()]
        }
        fn request(&self, _: &Path) -> RefreshReply {
            RefreshReply::Fresh
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn coordinator_replays_two_mark_time_pages_before_capture() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("docs")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        fs::write(root.join("docs/a.txt"), b"one").unwrap();
        fs::write(root.join("docs/b.bin"), b"two").unwrap();
        let db = Index::open(temp.path().join("index.sqlite")).unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let initial = db.commit(&[scan]).unwrap().unwrap().revision;
        let browse = db
            .read()
            .unwrap()
            .by_path(&root, &root.join("docs"))
            .unwrap()
            .unwrap()
            .entry;
        let api = Api::new(db.clone(), Arc::new(Fresh(root.clone()))).unwrap();
        let listener = ListenerConfig {
            port: 0,
            ..ListenerConfig::default()
        }
        .bind(api.clone())
        .await
        .unwrap();
        let address = listener
            .addresses()
            .iter()
            .copied()
            .find(|address| address.is_ipv4())
            .unwrap();
        let server =
            tokio::spawn(async move { listener.serve(std::future::pending()).await.unwrap() });
        let client = Client::new(&format!("http://{address}"), None, None).unwrap();
        let request = DirectoryRequest {
            root: root.clone(),
            directory: None,
            after: None,
            before: None,
            limit: 256,
            watermark: None,
        };
        let fetch = |client: Client, request: DirectoryRequest| async move {
            let mut feed = PagedFeed::start(client, request, Duration::from_millis(16)).unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(frame) = feed.view.borrow_and_update().frame.clone() {
                        break frame;
                    }
                    feed.view.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            (feed, frame)
        };
        let (first_feed, first) = fetch(client.clone(), request.clone()).await;
        assert_eq!(first.page.watermark, initial);
        // Exercise the real retained-frame limit and verify rejection is
        // transactional; releasing one mark makes room for a retry.
        let mut bounded = super::super::type_marks::TypeMarks::default();
        let mut keys = BTreeSet::new();
        for index in 0..16 {
            let mut page = first.page.clone();
            page.watermark = Revision(100 + index);
            let frame = Arc::new(crate::tui::paged_live::PagedSnapshot {
                snapshot: first.snapshot.clone(),
                page,
                ancestors: first.ancestors.clone(),
                request: first.request.clone(),
                effective_request: first.effective_request.clone(),
            });
            let mut next = keys.clone();
            next.insert(TypeKey::Extension(format!("capacity{index}").into()));
            bounded
                .update(&root, &browse.path, &keys, &next, Some(&frame), browse.id)
                .unwrap();
            keys = next;
        }
        let mut page = first.page.clone();
        page.watermark = Revision(116);
        let extra_frame = Arc::new(crate::tui::paged_live::PagedSnapshot {
            snapshot: first.snapshot.clone(),
            page,
            ancestors: first.ancestors.clone(),
            request: first.request.clone(),
            effective_request: first.effective_request.clone(),
        });
        let extra = TypeKey::Extension("extra".into());
        let mut next = keys.clone();
        next.insert(extra.clone());
        assert!(
            bounded
                .update(
                    &root,
                    &browse.path,
                    &keys,
                    &next,
                    Some(&extra_frame),
                    browse.id
                )
                .is_err()
        );
        assert_eq!(bounded.revisions().len(), 16);
        let mut reduced = keys.clone();
        reduced.remove(&TypeKey::Extension("capacity0".into()));
        bounded
            .update(
                &root,
                &browse.path,
                &keys,
                &reduced,
                Some(&extra_frame),
                browse.id,
            )
            .unwrap();
        let mut retry = reduced.clone();
        retry.insert(extra);
        bounded
            .update(
                &root,
                &browse.path,
                &reduced,
                &retry,
                Some(&extra_frame),
                browse.id,
            )
            .unwrap();
        assert_eq!(bounded.revisions().len(), 16);
        let mut marks = super::super::type_marks::TypeMarks::default();
        let empty = BTreeSet::new();
        let txt = BTreeSet::from([TypeKey::Extension("txt".into())]);
        marks
            .update(&root, &browse.path, &empty, &txt, Some(&first), browse.id)
            .unwrap();
        fs::write(root.join("one"), b"x").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        api.publish(&[commit]).unwrap();
        let (second_feed, second) = fetch(client.clone(), request).await;
        let both = BTreeSet::from([
            TypeKey::Extension("txt".into()),
            TypeKey::Extension("bin".into()),
        ]);
        marks
            .update(&root, &browse.path, &txt, &both, Some(&second), browse.id)
            .unwrap();
        fs::write(root.join("two"), b"y").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let commit = db.commit(&[scan]).unwrap().unwrap();
        let target = commit.revision;
        api.publish(&[commit]).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut proof = TypeReplay::start(
            &client,
            marks.prepare().unwrap(),
            target,
            Duration::from_millis(16),
            Duration::from_secs(10),
            &cancelled,
        )
        .unwrap();
        let scopes = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some(scopes) = proof.poll().unwrap() {
                    break scopes;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(scopes.len(), 2);
        let monitors = proof.monitors().unwrap();
        assert_eq!(monitors.len(), 2);
        assert!(monitors.iter().all(|monitor| monitor.valid()));
        let captured = capture_scopes(&client, scopes, temp.path(), &cancelled)
            .await
            .unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured.iter().all(|scope| scope.marks.len() == 1));
        let previous_epoch = proof.feeds[0].feed.view.borrow().connection_epoch;
        proof.feeds[0].feed.refresh();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                proof.feeds[0].feed.poll_stage();
                let view = proof.feeds[0].feed.view.borrow().clone();
                if view.connected && view.connection_epoch > previous_epoch {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("same-token page refresh must reconnect");
        assert!(
            !monitors[0].valid(),
            "reconnect must invalidate the old proof even if the disconnected view was coalesced"
        );
        drop(proof);
        assert!(monitors.iter().all(|monitor| !monitor.valid()));
        let admission = super::super::source_proofs::ProofAdmission::default();
        let mut lease = TypeProofWorker::start(
            client.clone(),
            marks.clone(),
            target,
            &admission,
            temp.path().to_owned(),
            Duration::from_millis(16),
            Duration::from_secs(10),
        )
        .unwrap();
        let staged = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                if let Some(staged) = lease.poll().unwrap() {
                    break staged;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(staged.len(), 2);
        assert!(lease.valid());
        assert!(admission.is_busy());
        // A replacement with the same path/key cannot overwrite the old
        // mark's evidence, even if the new scope is visible at a newer index.
        let old_revisions = marks.revisions();
        fs::rename(root.join("docs"), temp.path().join("old-docs")).unwrap();
        fs::create_dir(root.join("docs")).unwrap();
        fs::write(root.join("docs/new.txt"), b"replacement").unwrap();
        let scan = db.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        let replacement = db.commit(&[scan]).unwrap().unwrap();
        let replacement_revision = replacement.revision;
        api.publish(&[replacement]).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while lease.valid() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("live lease must invalidate on replacement");
        drop(lease);
        tokio::time::timeout(Duration::from_secs(10), async {
            while admission.is_busy() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("admission must remain held through feed teardown and then release");
        let replacement_browse = db
            .read()
            .unwrap()
            .by_path(&root, &root.join("docs"))
            .unwrap()
            .unwrap()
            .entry;
        let (replacement_feed, replacement_frame) =
            fetch(client.clone(), first.request.clone()).await;
        assert!(
            marks
                .update(
                    &root,
                    &replacement_browse.path,
                    &empty,
                    &txt,
                    Some(&replacement_frame),
                    replacement_browse.id
                )
                .is_err()
        );
        assert_eq!(marks.revisions(), old_revisions);
        let mut invalidated = TypeReplay::start(
            &client,
            marks.prepare().unwrap(),
            replacement_revision,
            Duration::from_millis(16),
            Duration::from_secs(10),
            &cancelled,
        )
        .unwrap();
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                match invalidated.poll() {
                    Err(error) => {
                        assert!(
                            error
                                .to_string()
                                .contains("type replay continuity is unresolved"),
                            "unexpected replay failure: {error}"
                        );
                        break;
                    }
                    Ok(Some(_)) => panic!("replaced scope was accepted"),
                    Ok(None) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
        .await
        .expect("replacement must be detected");
        assert_eq!(marks.revisions(), old_revisions);
        let only_bin = BTreeSet::from([TypeKey::Extension("bin".into())]);
        marks
            .update(&root, &browse.path, &both, &only_bin, None, browse.id)
            .unwrap();
        assert_eq!(marks.revisions().len(), 1);
        drop(invalidated);
        drop(replacement_feed);
        drop(first_feed);
        drop(second_feed);
        server.abort();
    }
}
