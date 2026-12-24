//! Bounded fan-out of provisional observations from one direct MFT cursor.
//!
//! A subscription starts at the current cursor, not at the beginning of the
//! scan. Consumers must obtain a directory snapshot before applying events and
//! must discard their view on a gap, invalidation, or instance replacement.

use std::{collections::VecDeque, io, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, watch};

use super::direct_mft::{DirectRequestSender, DirectoryProgress};
use crate::{flow::ThrottledBatch, index::IndexedEntry};

pub(crate) const MAX_BATCH_ITEMS: usize = 8192;
pub(crate) const MAX_DIRECTORY_UPDATES: usize = 512;
pub(crate) const MAX_BATCH_BYTES: usize = 4 * 1024 * 1024;
const MAX_WORK: usize = 256;
const MAX_CHILDREN: usize = 64;
const MAX_FOLLOW_CHILDREN: usize = 1024;
const INTERVAL: Duration = Duration::from_millis(500);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct EntryBudget(usize);

impl io::Write for EntryBudget {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(data.len()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "direct MFT batch byte limit exceeded",
            )
        })?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn account_entry(budget: &mut EntryBudget, entry: &IndexedEntry) -> io::Result<usize> {
    let before = budget.0;
    serde_json::to_writer(&mut *budget, entry).map_err(io::Error::other)?;
    io::Write::write_all(budget, b",")?;
    Ok(before - budget.0)
}

/// Match the producer's encoded-entry budget without building another encoded
/// batch. Each entry includes the same comma allowance used by the producer.
pub(super) fn validate_entry_bytes(entries: &[IndexedEntry]) -> io::Result<()> {
    encoded_entry_bytes(entries).map(|_| ())
}

pub(crate) fn encoded_entry_bytes(entries: &[IndexedEntry]) -> io::Result<usize> {
    let mut budget = EntryBudget(MAX_BATCH_BYTES);
    for entry in entries {
        account_entry(&mut budget, entry)?;
    }
    Ok(MAX_BATCH_BYTES - budget.0)
}

fn metadata_complete_for_migration(indexed: &IndexedEntry) -> bool {
    use crate::snapshot::{Bytes, EntryKind};
    let entry = &indexed.entry;
    let common = entry.object.is_some()
        && entry.modified_at.is_some()
        && entry.created_at.is_some()
        && matches!(entry.observed_bytes.apparent, Bytes::Known(_))
        && matches!(entry.observed_bytes.allocated, Bytes::Known(_));
    common
        && match entry.kind {
            // Direct aggregation does not yet prove multi-link attribution.
            EntryKind::File => indexed.links == Some(1),
            EntryKind::Directory => true,
            // Reparse and other special-file preservation is not established.
            EntryKind::Symlink | EntryKind::Other => false,
        }
}

/// These are provisional observations, not committed index revisions.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DirectLiveEvent {
    Batch {
        sequence: u64,
        entries: Vec<IndexedEntry>,
        directories: Vec<DirectoryProgress>,
    },
    /// Initial discovery finished; the stream remains open for invalidation.
    Finished { sequence: u64 },
    /// The provisional view must be discarded and reopened.
    Invalidated { sequence: u64 },
}

/// The receiver is created before the task starts, so the first subscriber
/// cannot miss the first batch. Broadcast lag is an explicit error, not a
/// request to skip forward. The status watch lets late subscribers see that
/// discovery finished and keeps tracking later invalidation.
pub struct DirectLiveHub {
    events: broadcast::Sender<Arc<DirectLiveEvent>>,
    terminal: watch::Receiver<Option<Arc<DirectLiveEvent>>>,
    identity: Arc<()>,
    background: Option<tokio::task::JoinHandle<()>>,
}

type Observer = Arc<dyn Fn(&DirectLiveEvent) + Send + Sync>;

impl DirectLiveHub {
    #[cfg(test)]
    pub(crate) fn receiver_count(&self) -> usize {
        self.events.receiver_count()
    }

    pub(crate) fn initial_finished(&self) -> bool {
        matches!(
            self.terminal.borrow().as_deref(),
            Some(DirectLiveEvent::Finished { .. })
        )
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self.terminal.borrow().as_deref(),
            Some(DirectLiveEvent::Invalidated { .. })
        )
    }

    pub fn start(source: DirectRequestSender) -> (Self, broadcast::Receiver<Arc<DirectLiveEvent>>) {
        let (hub, first, start) = Self::start_paused(source);
        let _ = start.send(());
        (hub, first)
    }

    /// Delay scanning until the first subscriber has received its ready frame.
    pub fn start_paused(
        source: DirectRequestSender,
    ) -> (
        Self,
        broadcast::Receiver<Arc<DirectLiveEvent>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        Self::start_paused_observed(source, Arc::new(()), None)
    }

    pub(crate) fn is_observer(&self, identity: &Arc<()>) -> bool {
        Arc::ptr_eq(&self.identity, identity)
    }

    pub(crate) fn keep_background_receiver(
        &mut self,
        mut receiver: broadcast::Receiver<Arc<DirectLiveEvent>>,
    ) {
        // Keep the traversal alive without retaining its last eight batches
        // for the lifetime of a service that has no connected clients.
        self.background = Some(tokio::spawn(async move {
            loop {
                match receiver.recv().await {
                    Ok(event) if matches!(event.as_ref(), DirectLiveEvent::Invalidated { .. }) => {
                        break;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }));
    }

    pub(crate) fn ensure_background_receiver(&mut self) {
        if self.background.is_none() {
            let receiver = self.events.subscribe();
            self.keep_background_receiver(receiver);
        }
    }

    pub(crate) fn start_paused_observed(
        source: DirectRequestSender,
        identity: Arc<()>,
        observer: Option<Observer>,
    ) -> (
        Self,
        broadcast::Receiver<Arc<DirectLiveEvent>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (events, first) = broadcast::channel(8);
        let (terminal_tx, terminal) = watch::channel(None);
        let (start, ready) = tokio::sync::oneshot::channel();
        let task_events = events.clone();
        tokio::spawn(async move {
            if ready.await.is_ok() {
                run(source, task_events, terminal_tx, observer).await;
            } else {
                let event = Arc::new(DirectLiveEvent::Invalidated { sequence: 0 });
                terminal_tx.send_replace(Some(event.clone()));
                let _ = task_events.send(event);
            }
        });
        (
            Self {
                events,
                terminal,
                identity,
                background: None,
            },
            first,
            start,
        )
    }

    pub fn subscribe(
        &self,
    ) -> (
        broadcast::Receiver<Arc<DirectLiveEvent>>,
        watch::Receiver<Option<Arc<DirectLiveEvent>>>,
    ) {
        (self.events.subscribe(), self.terminal.clone())
    }
}

impl Drop for DirectLiveHub {
    fn drop(&mut self) {
        if let Some(background) = self.background.take() {
            background.abort();
        }
    }
}

/// A busy worker queue is backpressure, not evidence that the source changed.
/// Bound the entire retry window so a permanently busy source still fails.
async fn request_when_ready<T, F, Fut>(mut operation: F) -> io::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = io::Result<T>>,
{
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        loop {
            match operation().await {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                result => return result,
            }
        }
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "direct MFT live request timed out"))?
}

async fn run(
    source: DirectRequestSender,
    events: broadcast::Sender<Arc<DirectLiveEvent>>,
    terminal: watch::Sender<Option<Arc<DirectLiveEvent>>>,
    observer: Option<Observer>,
) {
    let mut sequence = 0u64;
    let result = pump(&source, &events, &mut sequence, observer.as_ref()).await;
    if let Err(error) = &result {
        eprintln!("direct MFT live scan failed; invalidating provisional results: {error}");
    }
    if result.is_ok() {
        source.mark_traversal_finished();
        let event = Arc::new(DirectLiveEvent::Finished { sequence });
        if let Some(observer) = &observer {
            observer(&event);
        }
        terminal.send_replace(Some(event.clone()));
        let _ = events.send(event);
        let mut delay = INTERVAL;
        let mut next_publication = tokio::time::Instant::now() + INTERVAL;
        loop {
            if events.receiver_count() == 0 {
                break;
            }
            tokio::time::sleep(delay).await;
            let follow = tokio::time::timeout(Duration::from_secs(5), async {
                let entries = match source.follow_next(MAX_FOLLOW_CHILDREN).await {
                    Ok(entries) => entries.unwrap_or_default(),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    Err(error) => return Err(error),
                };
                if entries.len() > MAX_FOLLOW_CHILDREN || validate_entry_bytes(&entries).is_err() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT follow batch exceeds its limit",
                    ));
                }
                if entries
                    .iter()
                    .any(|entry| !metadata_complete_for_migration(entry))
                {
                    source.mark_migration_incomplete();
                }
                // Keep the already-read file entries while a concurrent
                // request temporarily occupies the directory-update queue.
                let directories =
                    request_when_ready(|| source.directory_updates(MAX_DIRECTORY_UPDATES)).await?;
                if directories.len() > MAX_DIRECTORY_UPDATES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT follow directory limit exceeded",
                    ));
                }
                request_when_ready(|| source.verify()).await?;
                Ok(Some((entries, directories)))
            })
            .await;
            match follow {
                Ok(Ok(Some((entries, directories))))
                    if !entries.is_empty() || !directories.is_empty() =>
                {
                    tokio::time::sleep_until(next_publication).await;
                    if request_when_ready(|| source.verify()).await.is_err() {
                        break;
                    }
                    let Some(next) = sequence.checked_add(1) else {
                        break;
                    };
                    sequence = next;
                    let event = Arc::new(DirectLiveEvent::Batch {
                        sequence,
                        entries,
                        directories,
                    });
                    if let Some(observer) = &observer {
                        observer(&event);
                    }
                    let _ = events.send(event);
                    terminal.send_replace(Some(Arc::new(DirectLiveEvent::Finished { sequence })));
                    next_publication = tokio::time::Instant::now() + INTERVAL;
                    delay = INTERVAL;
                }
                Ok(Ok(None)) => delay = Duration::from_millis(10),
                Ok(Ok(Some(_))) => delay = INTERVAL,
                _ => break,
            }
        }
    }
    let event = Arc::new(DirectLiveEvent::Invalidated { sequence });
    if let Some(observer) = &observer {
        observer(&event);
    }
    terminal.send_replace(Some(event.clone()));
    let _ = events.send(event);
}

async fn pump(
    source: &DirectRequestSender,
    events: &broadcast::Sender<Arc<DirectLiveEvent>>,
    sequence: &mut u64,
    observer: Option<&Observer>,
) -> io::Result<()> {
    let mut batch = ThrottledBatch::new(
        INTERVAL,
        std::time::Instant::now(),
        MAX_BATCH_ITEMS,
        MAX_BATCH_BYTES,
    );
    let mut pending = VecDeque::new();
    let mut finished = false;
    let mut next_publication = tokio::time::Instant::now();
    loop {
        if events.receiver_count() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "direct MFT live subscribers disconnected",
            ));
        }
        while let Some(entry) = pending.pop_front() {
            // Include the comma between entries in the size bound. The frame
            // envelope is accounted for separately by the transport.
            let size = account_entry(&mut EntryBudget(MAX_BATCH_BYTES), &entry)?;
            if let Err(entry) = batch.push(entry, size) {
                pending.push_front(entry);
                break;
            }
        }
        if let Some(entries) = batch.take_ready(std::time::Instant::now()) {
            tokio::time::sleep_until(next_publication).await;
            // Recheck immediately before publication: results buffered while a
            // generation changes must never be presented as current.
            let directories =
                request_when_ready(|| source.directory_updates(MAX_DIRECTORY_UPDATES)).await?;
            request_when_ready(|| source.verify()).await?;
            *sequence = sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("direct MFT live sequence exhausted"))?;
            let event = Arc::new(DirectLiveEvent::Batch {
                sequence: *sequence,
                entries,
                directories,
            });
            if let Some(observer) = observer {
                observer(&event);
            }
            let _ = events.send(event);
            next_publication = tokio::time::Instant::now() + INTERVAL;
            continue;
        }
        if !pending.is_empty() || (finished && batch.delay(std::time::Instant::now()).is_some()) {
            tokio::time::sleep(batch.delay(std::time::Instant::now()).unwrap_or(INTERVAL)).await;
            continue;
        }
        if finished {
            tokio::time::sleep_until(next_publication).await;
            let directories =
                request_when_ready(|| source.directory_updates(MAX_DIRECTORY_UPDATES)).await?;
            request_when_ready(|| source.verify()).await?;
            if directories.is_empty() {
                return Ok(());
            }
            *sequence = sequence
                .checked_add(1)
                .ok_or_else(|| io::Error::other("direct MFT live sequence exhausted"))?;
            let event = Arc::new(DirectLiveEvent::Batch {
                sequence: *sequence,
                entries: Vec::new(),
                directories,
            });
            if let Some(observer) = observer {
                observer(&event);
            }
            let _ = events.send(event);
            next_publication = tokio::time::Instant::now() + INTERVAL;
            continue;
        }
        match request_when_ready(|| source.scan_next(MAX_WORK, MAX_CHILDREN)).await {
            Ok(Some(entries)) => {
                if entries.len() > MAX_CHILDREN {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "direct MFT worker exceeded live batch limit",
                    ));
                }
                if entries
                    .iter()
                    .any(|entry| !metadata_complete_for_migration(entry))
                {
                    source.mark_migration_incomplete();
                }
                if entries.is_empty() {
                    if let Some(delay) = batch.delay(std::time::Instant::now()) {
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    let directories =
                        request_when_ready(|| source.directory_updates(MAX_DIRECTORY_UPDATES))
                            .await?;
                    if directories.is_empty() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    } else {
                        tokio::time::sleep_until(next_publication).await;
                        request_when_ready(|| source.verify()).await?;
                        *sequence = sequence.checked_add(1).ok_or_else(|| {
                            io::Error::other("direct MFT live sequence exhausted")
                        })?;
                        let event = Arc::new(DirectLiveEvent::Batch {
                            sequence: *sequence,
                            entries: Vec::new(),
                            directories,
                        });
                        if let Some(observer) = observer {
                            observer(&event);
                        }
                        let _ = events.send(event);
                        next_publication = tokio::time::Instant::now() + INTERVAL;
                    }
                }
                pending.extend(entries);
            }
            Ok(None) => finished = true,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::direct_mft::{self, DirectQuery, DirectoryProgress, QueryPage},
        scan::Observation,
        snapshot::{ByteSizes, Bytes, Counts, Coverage, Entry, EntryId, EntryKind},
    };
    use std::{
        ops::ControlFlow,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    fn entry(id: u64) -> IndexedEntry {
        let sizes = ByteSizes {
            apparent: Bytes::Unknown,
            allocated: Bytes::Unknown,
        };
        IndexedEntry {
            entry: Entry {
                id: EntryId(id),
                parent: Some(EntryId(1)),
                path: format!("file-{id}").into(),
                kind: EntryKind::File,
                object: None,
                observed_bytes: sizes,
                subtree_bytes: sizes,
                descendants: Counts::default(),
                observed_at: None,
                modified_at: None,
                created_at: None,
                coverage: Coverage::Partial,
                stale: false,
            },
            links: None,
            direct_coverage: Coverage::Partial,
            newest_file_mtime: None,
            earliest_file_birth: None,
        }
    }

    #[test]
    fn migration_requires_complete_supported_entry_metadata() {
        let mut file = entry(2);
        assert!(!metadata_complete_for_migration(&file));
        file.entry.object = Some(crate::snapshot::ObjectId { volume: 1, file: 2 });
        file.links = Some(1);
        file.entry.modified_at = Some(std::time::SystemTime::UNIX_EPOCH);
        file.entry.created_at = Some(std::time::SystemTime::UNIX_EPOCH);
        file.entry.observed_bytes = ByteSizes {
            apparent: Bytes::Known(2),
            allocated: Bytes::Known(4),
        };
        assert!(metadata_complete_for_migration(&file));
        file.links = Some(2);
        assert!(!metadata_complete_for_migration(&file));
        file.links = Some(1);
        file.entry.observed_bytes.allocated = Bytes::Unknown;
        assert!(!metadata_complete_for_migration(&file));
        file.entry.observed_bytes.allocated = Bytes::Known(4);
        file.entry.modified_at = None;
        assert!(!metadata_complete_for_migration(&file));
        file.entry.modified_at = Some(std::time::SystemTime::UNIX_EPOCH);
        file.links = Some(0);
        assert!(!metadata_complete_for_migration(&file));
        file.entry.kind = EntryKind::Directory;
        assert!(metadata_complete_for_migration(&file));
        file.entry.observed_bytes.apparent = Bytes::Unknown;
        assert!(!metadata_complete_for_migration(&file));
        file.entry.observed_bytes.apparent = Bytes::Known(2);
        file.entry.created_at = None;
        assert!(!metadata_complete_for_migration(&file));
        file.entry.created_at = Some(std::time::SystemTime::UNIX_EPOCH);
        file.entry.kind = EntryKind::Symlink;
        assert!(!metadata_complete_for_migration(&file));
        file.entry.kind = EntryKind::Other;
        assert!(!metadata_complete_for_migration(&file));
    }

    #[test]
    fn empty_traversal_does_not_prove_root_metadata() {
        let (source, _requests) = direct_mft::direct_request_channel(1).unwrap();
        source.mark_test_fenced();
        source.mark_traversal_finished();
        assert!(!source.migration_metadata_complete());
        source.mark_test_root_metadata_complete();
        assert!(source.migration_metadata_complete());
        source.mark_migration_incomplete();
        assert!(!source.migration_metadata_complete());
    }

    #[tokio::test]
    async fn hard_link_attribution_keeps_completed_traversal_ineligible_for_retirement() {
        struct HardLinks(Stub);
        impl DirectQuery for HardLinks {
            fn verify(&self) -> io::Result<()> {
                self.0.verify()
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                work: usize,
                limit: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                let mut entries = self.0.scan_next(work, limit, cancelled)?;
                if let Some(entries) = &mut entries {
                    for entry in entries {
                        entry.entry.object = Some(crate::snapshot::ObjectId { volume: 1, file: 2 });
                        entry.entry.modified_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        entry.entry.created_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        entry.entry.observed_bytes = ByteSizes {
                            apparent: Bytes::Known(2),
                            allocated: Bytes::Known(4),
                        };
                        entry.links = Some(2);
                    }
                }
                Ok(entries)
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                self.0.take_directory_updates(limit)
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut HardLinks(Stub {
                    valid: Arc::new(AtomicBool::new(true)),
                    scanned: false,
                    updates_sent: false,
                }),
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut events) = DirectLiveHub::start(source.clone());
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), events.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Finished { .. } => break,
                DirectLiveEvent::Invalidated { .. } => panic!("traversal unexpectedly invalidated"),
                _ => {}
            }
        }
        assert!(source.traversal_finished());
        assert!(!source.migration_metadata_complete());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[test]
    fn live_entry_accounting_matches_wire_size() {
        let mut observation = entry(2);
        observation.entry.path = "folder/space \" and \u{1f4c1}".into();
        let expected = serde_json::to_vec(&observation).unwrap().len() + 1;
        let mut budget = EntryBudget(MAX_BATCH_BYTES);
        assert_eq!(account_entry(&mut budget, &observation).unwrap(), expected);
        assert_eq!(budget.0, MAX_BATCH_BYTES - expected);
        assert!(account_entry(&mut EntryBudget(expected - 1), &observation).is_err());
    }

    struct Stub {
        valid: Arc<AtomicBool>,
        scanned: bool,
        updates_sent: bool,
    }
    impl DirectQuery for Stub {
        fn verify(&self) -> io::Result<()> {
            if self.valid.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(io::Error::new(io::ErrorKind::InvalidData, "changed"))
            }
        }
        fn page(
            &mut self,
            _: u64,
            _: Option<&str>,
            _: usize,
            _: usize,
            _: &mut dyn FnMut() -> ControlFlow<()>,
        ) -> io::Result<QueryPage> {
            unreachable!()
        }
        fn scan_next(
            &mut self,
            _: usize,
            _: usize,
            _: &mut dyn FnMut() -> ControlFlow<()>,
        ) -> io::Result<Option<Vec<IndexedEntry>>> {
            if self.scanned {
                Ok(None)
            } else {
                self.scanned = true;
                Ok(Some(vec![entry(2), entry(3)]))
            }
        }
        fn lookup(&self, _: u64) -> io::Result<Observation> {
            unreachable!()
        }
        fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
            if self.updates_sent {
                return Ok(Vec::new());
            }
            self.updates_sent = true;
            Ok(vec![DirectoryProgress {
                id: EntryId(1),
                descendants: Counts {
                    files: 2,
                    directories: 0,
                },
                subtree_bytes: ByteSizes {
                    apparent: Bytes::Partial(7),
                    allocated: Bytes::Partial(8),
                },
            }])
        }
    }

    #[tokio::test]
    async fn completed_live_stream_publishes_later_follow_batches() {
        struct Following {
            source: Stub,
            sent: bool,
            pending: bool,
            update_busy: bool,
            allow_follow: Arc<AtomicBool>,
        }
        impl DirectQuery for Following {
            fn verify(&self) -> io::Result<()> {
                self.source.verify()
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                work: usize,
                limit: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                let mut entries = self.source.scan_next(work, limit, cancelled)?;
                if let Some(entries) = &mut entries {
                    for entry in entries {
                        entry.entry.object = Some(crate::snapshot::ObjectId {
                            volume: 1,
                            file: u128::from(entry.entry.id.0),
                        });
                        entry.entry.modified_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        entry.entry.created_at = Some(std::time::SystemTime::UNIX_EPOCH);
                        entry.entry.observed_bytes = ByteSizes {
                            apparent: Bytes::Known(2),
                            allocated: Bytes::Known(4),
                        };
                        entry.links = Some(1);
                    }
                }
                Ok(entries)
            }
            fn follow_next(
                &mut self,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                if !self.allow_follow.load(Ordering::Acquire)
                    || !std::mem::replace(&mut self.pending, true)
                {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                if std::mem::replace(&mut self.sent, true) {
                    Ok(None)
                } else {
                    let mut linked = entry(2);
                    linked.entry.object = Some(crate::snapshot::ObjectId { volume: 1, file: 2 });
                    linked.entry.modified_at = Some(std::time::SystemTime::UNIX_EPOCH);
                    linked.entry.created_at = Some(std::time::SystemTime::UNIX_EPOCH);
                    linked.entry.observed_bytes = ByteSizes {
                        apparent: Bytes::Known(2),
                        allocated: Bytes::Known(4),
                    };
                    linked.links = Some(2);
                    Ok(Some(vec![linked]))
                }
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                if self.sent && !std::mem::replace(&mut self.update_busy, true) {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.source.take_directory_updates(limit)
            }
        }
        let allow_follow = Arc::new(AtomicBool::new(false));
        let worker_allow_follow = allow_follow.clone();
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Following {
                    source: Stub {
                        valid: Arc::new(AtomicBool::new(true)),
                        scanned: false,
                        updates_sent: false,
                    },
                    sent: false,
                    pending: false,
                    update_busy: false,
                    allow_follow: worker_allow_follow,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let first = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            first.as_ref(),
            DirectLiveEvent::Batch { sequence: 1, .. }
        ));
        let finished = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            finished.as_ref(),
            DirectLiveEvent::Finished { sequence: 1 }
        ));
        assert!(
            !source.migration_metadata_complete(),
            "root metadata is unproven"
        );
        source.mark_test_root_metadata_complete();
        assert!(source.migration_metadata_complete());
        source.mark_test_fenced();
        let retirement_guard = source.retirement_guard().unwrap();
        assert!(!retirement_guard());
        allow_follow.store(true, Ordering::Release);
        let next = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(next.as_ref(), DirectLiveEvent::Batch { sequence: 2, entries, .. } if entries.len() == 1 && entries[0].entry.id == EntryId(2))
        );
        assert!(!source.migration_metadata_complete());
        assert!(retirement_guard());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn completion_waits_for_throttled_directory_updates() {
        struct ThrottledUpdate {
            attempts: usize,
        }
        impl DirectQuery for ThrottledUpdate {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                self.attempts += 1;
                match self.attempts {
                    1..=2 => Err(io::ErrorKind::WouldBlock.into()),
                    3 => Ok(vec![DirectoryProgress {
                        id: EntryId(1),
                        descendants: Counts::default(),
                        subtree_bytes: ByteSizes {
                            apparent: Bytes::Partial(5),
                            allocated: Bytes::Unknown,
                        },
                    }]),
                    _ => Ok(Vec::new()),
                }
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(&mut ThrottledUpdate { attempts: 0 }, requests);
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let first = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(first.as_ref(), DirectLiveEvent::Batch { sequence: 1, entries, directories } if entries.is_empty() && directories.len() == 1 && directories[0].subtree_bytes.apparent == Bytes::Partial(5))
        );
        let finished = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            finished.as_ref(),
            DirectLiveEvent::Finished { sequence: 1 }
        ));
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn completed_stream_drains_directory_updates_without_file_batches() {
        struct DirectoryOnly {
            following: bool,
            next: usize,
        }
        impl DirectQuery for DirectoryOnly {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                Ok(None)
            }
            fn follow_next(
                &mut self,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                self.following = true;
                Ok(None)
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                if !self.following {
                    return Ok(Vec::new());
                }
                let end = (self.next + limit).min(MAX_DIRECTORY_UPDATES + 1);
                let updates = (self.next..end)
                    .map(|id| DirectoryProgress {
                        id: EntryId(id as u64 + 1),
                        descendants: Counts::default(),
                        subtree_bytes: ByteSizes {
                            apparent: Bytes::Partial(id as u64),
                            allocated: Bytes::Unknown,
                        },
                    })
                    .collect();
                self.next = end;
                Ok(updates)
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut DirectoryOnly {
                    following: false,
                    next: 0,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let finished = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            finished.as_ref(),
            DirectLiveEvent::Finished { sequence: 0 }
        ));
        for (sequence, expected) in [(1, MAX_DIRECTORY_UPDATES), (2, 1)] {
            let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(event.as_ref(), DirectLiveEvent::Batch { sequence: actual, entries, directories } if *actual == sequence && entries.is_empty() && directories.len() == expected)
            );
        }
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn transient_worker_backpressure_does_not_invalidate_the_stream() {
        struct Busy {
            source: Stub,
            verifies: AtomicUsize,
            updates: usize,
        }
        impl DirectQuery for Busy {
            fn verify(&self) -> io::Result<()> {
                if self.verifies.fetch_add(1, Ordering::SeqCst) < 2 {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    self.source.verify()
                }
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                work: usize,
                limit: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                self.source.scan_next(work, limit, cancelled)
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                self.updates += 1;
                if self.updates <= 2 {
                    Err(io::ErrorKind::WouldBlock.into())
                } else {
                    self.source.take_directory_updates(limit)
                }
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Busy {
                    source: Stub {
                        valid: Arc::new(AtomicBool::new(true)),
                        scanned: false,
                        updates_sent: false,
                    },
                    verifies: AtomicUsize::new(0),
                    updates: 0,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let mut saw_batch = false;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Batch { entries, .. } => saw_batch |= !entries.is_empty(),
                DirectLiveEvent::Finished { .. } => break,
                DirectLiveEvent::Invalidated { .. } => {
                    panic!("temporary backpressure invalidated the stream")
                }
            }
        }
        assert!(saw_batch);
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn live_batches_coalesce_more_than_512_entries_in_order() {
        struct Many {
            next: u64,
        }
        impl DirectQuery for Many {
            fn verify(&self) -> io::Result<()> {
                Ok(())
            }
            fn page(
                &mut self,
                _: u64,
                _: Option<&str>,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                unreachable!()
            }
            fn scan_next(
                &mut self,
                _: usize,
                limit: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                if self.next == 1026 {
                    return Ok(None);
                }
                let end = (self.next + limit as u64).min(1026);
                let batch = (self.next..end).map(entry).collect();
                self.next = end;
                Ok(Some(batch))
            }
            fn lookup(&self, _: u64) -> io::Result<Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(&mut Many { next: 2 }, requests);
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let mut ids = Vec::new();
        let mut largest = 0;
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            match event.as_ref() {
                DirectLiveEvent::Batch { entries, .. } => {
                    assert!(entries.len() <= MAX_BATCH_ITEMS);
                    assert!(serde_json::to_vec(entries).unwrap().len() <= MAX_BATCH_BYTES + 2);
                    largest = largest.max(entries.len());
                    ids.extend(entries.iter().map(|entry| entry.entry.id.0));
                }
                DirectLiveEvent::Finished { .. } => break,
                DirectLiveEvent::Invalidated { .. } => panic!("unexpected invalidation"),
            }
        }
        assert!(largest > 512, "largest batch: {largest}");
        assert_eq!(ids, (2..1026).collect::<Vec<_>>());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn directory_only_updates_are_published_before_scan_finishes() {
        struct DirectoryOnly(Stub);
        impl DirectQuery for DirectoryOnly {
            fn verify(&self) -> io::Result<()> {
                self.0.verify()
            }
            fn page(
                &mut self,
                id: u64,
                cursor: Option<&str>,
                work: usize,
                limit: usize,
                cancelled: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<QueryPage> {
                self.0.page(id, cursor, work, limit, cancelled)
            }
            fn scan_next(
                &mut self,
                _: usize,
                _: usize,
                _: &mut dyn FnMut() -> ControlFlow<()>,
            ) -> io::Result<Option<Vec<IndexedEntry>>> {
                if self.0.scanned {
                    Ok(None)
                } else {
                    self.0.scanned = true;
                    Ok(Some(Vec::new()))
                }
            }
            fn lookup(&self, id: u64) -> io::Result<Observation> {
                self.0.lookup(id)
            }
            fn take_directory_updates(
                &mut self,
                limit: usize,
            ) -> io::Result<Vec<DirectoryProgress>> {
                self.0.take_directory_updates(limit)
            }
        }
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut DirectoryOnly(Stub {
                    valid: Arc::new(AtomicBool::new(true)),
                    scanned: false,
                    updates_sent: false,
                }),
                requests,
            );
            Ok(())
        })
        .unwrap();
        assert!(!source.traversal_finished());
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(event.as_ref(), DirectLiveEvent::Batch { entries, directories, .. } if entries.is_empty() && directories.len() == 1)
        );
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
            DirectLiveEvent::Finished { .. }
        ));
        assert!(source.traversal_finished());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn background_receiver_drains_batches_without_clients() {
        let valid = Arc::new(AtomicBool::new(true));
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Stub {
                    valid,
                    scanned: false,
                    updates_sent: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (mut hub, receiver, start) = DirectLiveHub::start_paused(source.clone());
        hub.keep_background_receiver(receiver);
        start.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    hub.terminal.borrow().as_deref(),
                    Some(DirectLiveEvent::Finished { .. })
                ) && hub.events.is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_waiting_change_batch_invalidates_the_live_stream() {
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Stub {
                    valid: Arc::new(AtomicBool::new(true)),
                    scanned: false,
                    updates_sent: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut events) = DirectLiveHub::start(source.clone());
        let first = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first.as_ref(), DirectLiveEvent::Batch { .. }));
        source.mark_waiting_for_changes();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(
                    events.recv().await.unwrap().as_ref(),
                    DirectLiveEvent::Invalidated { .. }
                ) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn producer_fans_out_ordered_provisional_observations_and_finishes() {
        let valid = Arc::new(AtomicBool::new(true));
        let worker_valid = valid.clone();
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Stub {
                    valid: worker_valid,
                    scanned: false,
                    updates_sent: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (hub, mut first) = DirectLiveHub::start(source.clone());
        let (mut second, mut terminal) = hub.subscribe();
        for receiver in [&mut first, &mut second] {
            let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            let DirectLiveEvent::Batch {
                sequence,
                entries,
                directories,
            } = event.as_ref()
            else {
                panic!("expected batch")
            };
            assert_eq!(*sequence, 1);
            assert_eq!(directories.len(), 1);
            assert_eq!(directories[0].subtree_bytes.apparent, Bytes::Partial(7));
            assert_eq!(
                entries.iter().map(|e| e.entry.id.0).collect::<Vec<_>>(),
                [2, 3]
            );
        }
        tokio::time::timeout(Duration::from_secs(2), terminal.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            terminal.borrow().as_deref(),
            Some(DirectLiveEvent::Finished { sequence: 1 })
        ));
        assert!(!source.migration_metadata_complete());
        assert!(!hub.is_terminal());
        valid.store(false, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(3), terminal.changed())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            terminal.borrow().as_deref(),
            Some(DirectLiveEvent::Invalidated { sequence: 1 })
        ));
        assert!(hub.is_terminal());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn end_of_scan_propagates_failed_final_verification() {
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Stub {
                    valid: Arc::new(AtomicBool::new(false)),
                    scanned: true,
                    updates_sent: true,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let error = source.scan_next(4, 4).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!source.traversal_finished());
        source.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[tokio::test]
    async fn failed_continuity_invalidates_without_publishing_buffered_entries() {
        let valid = Arc::new(AtomicBool::new(false));
        let (source, worker) = direct_mft::spawn_direct_worker(4, move |requests| {
            direct_mft::serve_direct_requests(
                &mut Stub {
                    valid,
                    scanned: false,
                    updates_sent: false,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let (_hub, mut receiver) = DirectLiveHub::start(source.clone());
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            event.as_ref(),
            DirectLiveEvent::Invalidated { sequence: 0 }
        ));
        source.shutdown();
        worker.join().unwrap().unwrap();
    }
}
