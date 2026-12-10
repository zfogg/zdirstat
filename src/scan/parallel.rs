//! Parallel directory discovery and bounded metadata work for foreground scans.

use std::sync::{
    Arc, Condvar,
    atomic::{AtomicBool, Ordering},
};

use super::*;

const QUEUE_BYTES: usize = 1024 * 1024 * 1024;
const RESULT_CAPACITY: usize = 2048;
const DIRECTORY_WORKERS: usize = 4;
const SIZING_WORKERS: usize = 8;
const PRIORITY_BURST: usize = 4;
const RESULT_BATCH_SIZE: usize = 256;

struct Job {
    parent: usize,
    path: PathBuf,
    found: bool,
    metadata: Option<fs::Metadata>,
    cancelled: Arc<AtomicBool>,
    cost: usize,
}

#[derive(Default)]
struct QueueState {
    priority: VecDeque<Job>,
    files: VecDeque<Job>,
    priority_streak: usize,
    bytes: usize,
    closed: bool,
}

struct Queue {
    state: Mutex<QueueState>,
    available: Condvar,
    capacity: usize,
}

impl Queue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            available: Condvar::new(),
            capacity,
        }
    }

    fn push(
        &self,
        parent: usize,
        path: PathBuf,
        found: bool,
        metadata: Option<fs::Metadata>,
        cancelled: &Arc<AtomicBool>,
    ) -> bool {
        // Windows paths use UTF-16; charging twice the encoded length is a conservative bound.
        let cost =
            std::mem::size_of::<Job>().saturating_add(path.as_os_str().len().saturating_mul(2));
        let mut state = self.state.lock().unwrap();
        while !state.closed
            && !cancelled.load(Ordering::Relaxed)
            && (!state.priority.is_empty() || !state.files.is_empty())
            && state.bytes.saturating_add(cost) > self.capacity
        {
            state = self.available.wait(state).unwrap();
        }
        if state.closed || cancelled.load(Ordering::Relaxed) {
            return false;
        }
        state.bytes = state.bytes.saturating_add(cost);
        let job = Job {
            parent,
            path,
            found,
            metadata,
            cancelled: Arc::clone(cancelled),
            cost,
        };
        // Directories and unknown types must be examined promptly so that
        // discovery can descend while ordinary files remain in the queue.
        if found {
            state.files.push_back(job);
        } else {
            state.priority.push_back(job);
        }
        self.available.notify_all();
        true
    }

    fn pop(&self) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        loop {
            let prefer_priority = !state.priority.is_empty()
                && (state.priority_streak < PRIORITY_BURST || state.files.is_empty());
            let job = if prefer_priority {
                state.priority_streak = state.priority_streak.saturating_add(1);
                state.priority.pop_front()
            } else {
                state.priority_streak = 0;
                state.files.pop_front()
            };
            if let Some(job) = job {
                state.bytes -= job.cost;
                self.available.notify_all();
                return Some(job);
            }
            if state.closed {
                return None;
            }
            state = self.available.wait(state).unwrap();
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.priority.clear();
        state.files.clear();
        state.bytes = 0;
        self.available.notify_all();
    }
}

enum Message {
    Found(usize),
    Result(usize, Box<StatResult>),
    Discarded(usize),
    Issue(usize, io::Error),
    End(usize, usize, io::Result<Coverage>),
    Fatal(io::Error),
}

struct Pending {
    node: Node,
    batch: Vec<StatResult>,
    received: usize,
    end: Option<(usize, io::Result<Coverage>)>,
    coverage: Coverage,
    retain_missing: bool,
    invalid: bool,
    cancelled: Arc<AtomicBool>,
}

impl Pending {
    fn new(node: Node) -> Self {
        Self {
            node,
            batch: Vec::with_capacity(RESULT_BATCH_SIZE),
            received: 0,
            end: None,
            coverage: Coverage::Complete,
            retain_missing: false,
            invalid: false,
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }
}

#[cfg(windows)]
fn read_dir(path: &Path) -> io::Result<Box<dyn Iterator<Item = io::Result<DirectoryChild>>>> {
    native::read_dir(path)
}

#[cfg(not(windows))]
fn read_dir(path: &Path) -> io::Result<Box<dyn Iterator<Item = io::Result<DirectoryChild>>>> {
    fs::read_dir(path)
        .map(|entries| Box::new(entries.map(|entry| entry.map(DirectoryChild::from_entry))) as _)
}

fn discover(
    index: usize,
    directory: &Entry,
    jobs: &Queue,
    messages: &mpsc::SyncSender<Message>,
    cancelled: &AtomicBool,
    directory_cancelled: &Arc<AtomicBool>,
) {
    let mut submitted = 0;
    let result = (|| -> io::Result<Coverage> {
        check_directory(directory)?;
        #[cfg(unix)]
        fs::metadata(directory.path.join("."))?;
        let entries = read_dir(&directory.path)?;
        let mut coverage = Coverage::Complete;
        for entry in entries {
            if cancelled.load(Ordering::Relaxed) || directory_cancelled.load(Ordering::Relaxed) {
                break;
            }
            match entry {
                Ok(child) => {
                    let found = child.is_file == Some(true);
                    if found && messages.send(Message::Found(index)).is_err() {
                        break;
                    }
                    if !jobs.push(
                        index,
                        directory.path.join(child.name),
                        found,
                        child.metadata,
                        directory_cancelled,
                    ) {
                        break;
                    }
                    submitted += 1;
                }
                Err(error) => {
                    coverage = Coverage::Partial;
                    if messages.send(Message::Issue(index, error)).is_err() {
                        break;
                    }
                }
            }
        }
        check_directory(directory)?;
        Ok(coverage)
    })();
    let _ = messages.send(Message::End(index, submitted, result));
}

fn flush<F: FnMut(ScanEvent<'_>) -> ControlFlow<()>>(
    scan: &mut Scan<'_, F>,
    index: usize,
    pending: &mut Pending,
) {
    if pending.batch.is_empty() || pending.invalid || scan.cancelled {
        pending.batch.clear();
        return;
    }
    if let Err(error) = check_directory(&pending.node.entry) {
        pending.invalid = true;
        pending.cancelled.store(true, Ordering::Relaxed);
        pending.node.entry.stale = true;
        scan.issue(&pending.node.entry.path, &error);
        pending.batch.clear();
        return;
    }
    for result in pending.batch.drain(..) {
        if scan.cancelled {
            break;
        }
        if !scan.record_child(index, result) {
            pending.coverage = Coverage::Partial;
        }
    }
    // A callback can replace this directory while a batch is published. Do
    // not schedule its newly discovered children before checking again.
    if !scan.cancelled
        && let Err(error) = check_directory(&pending.node.entry)
    {
        pending.invalid = true;
        pending.cancelled.store(true, Ordering::Relaxed);
        pending.node.entry.stale = true;
        scan.issue(&pending.node.entry.path, &error);
    }
}

/// Descendants can already be discovering when their parent is invalidated.
/// Discard their provisional observations and stop scheduling that subtree.
fn invalidate_descendants<F>(
    scan: &mut Scan<'_, F>,
    pending: &mut HashMap<usize, Pending>,
    inactive: &mut HashSet<usize>,
    parent: usize,
) {
    for (index, node) in scan.nodes.iter().enumerate().skip(parent + 1) {
        if node
            .parent
            .is_some_and(|ancestor| ancestor == parent || inactive.contains(&ancestor))
        {
            inactive.insert(index);
        }
    }
    scan.directories.retain(|index| !inactive.contains(index));
    for (index, state) in pending.iter_mut() {
        if inactive.contains(index) {
            state.invalid = true;
            state.cancelled.store(true, Ordering::Relaxed);
            state.batch.clear();
        }
    }
}

pub(super) fn walk<F: FnMut(ScanEvent<'_>) -> ControlFlow<()>>(
    scan: &mut Scan<'_, F>,
    worker_limit: usize,
) -> io::Result<()> {
    let cpus = thread::available_parallelism().map_or(1, |count| count.get());
    let discoverers = cpus.clamp(1, DIRECTORY_WORKERS).min(worker_limit.max(1));
    let sizers = cpus.clamp(2, SIZING_WORKERS).min(worker_limit.max(1));
    let jobs = Arc::new(Queue::new(QUEUE_BYTES));
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_token = native::worker_token()?;
    let (directories_tx, directories_rx) = mpsc::channel::<(usize, Entry, Arc<AtomicBool>)>();
    let directories_rx = Mutex::new(directories_rx);
    let (messages_tx, messages_rx) = mpsc::sync_channel(RESULT_CAPACITY);
    let mut inactive = HashSet::new();
    let mut fatal = None;
    thread::scope(|scope| {
        for _ in 0..discoverers {
            let receiver = &directories_rx;
            let jobs = Arc::clone(&jobs);
            let messages = messages_tx.clone();
            let cancelled = Arc::clone(&cancelled);
            let token = worker_token.clone();
            scope.spawn(move || {
                if let Err(error) = native::apply_worker_token(&token) {
                    let _ = messages.send(Message::Fatal(error));
                    return;
                }
                loop {
                    let item = receiver.lock().unwrap().recv();
                    let Ok((index, directory, directory_cancelled)) = item else {
                        break;
                    };
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    if directory_cancelled.load(Ordering::Relaxed) {
                        let _ = messages.send(Message::End(index, 0, Ok(Coverage::Unobserved)));
                    } else {
                        discover(
                            index,
                            &directory,
                            &jobs,
                            &messages,
                            &cancelled,
                            &directory_cancelled,
                        );
                    }
                }
            });
        }
        for _ in 0..sizers {
            let jobs = Arc::clone(&jobs);
            let messages = messages_tx.clone();
            let token = worker_token.clone();
            scope.spawn(move || {
                if let Err(error) = native::apply_worker_token(&token) {
                    let _ = messages.send(Message::Fatal(error));
                    return;
                }
                while let Some(job) = jobs.pop() {
                    if job.cancelled.load(Ordering::Relaxed) {
                        if messages.send(Message::Discarded(job.parent)).is_err() {
                            break;
                        }
                        continue;
                    }
                    let result = native::observe_with_metadata(&job.path, job.metadata);
                    if messages
                        .send(Message::Result(
                            job.parent,
                            Box::new((job.path, job.found, result)),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
        drop(messages_tx);
        let mut pending = HashMap::<usize, Pending>::new();
        loop {
            while !scan.cancelled && pending.len() < discoverers * 2 {
                let Some(index) = scan.directories.pop_front() else {
                    break;
                };
                let node = scan.nodes[index].clone();
                let state = Pending::new(node);
                directories_tx
                    .send((
                        index,
                        state.node.entry.clone(),
                        Arc::clone(&state.cancelled),
                    ))
                    .unwrap();
                pending.insert(index, state);
            }
            if scan.cancelled || (pending.is_empty() && scan.directories.is_empty()) {
                break;
            }
            let Ok(message) = messages_rx.recv() else {
                break;
            };
            let index = match message {
                Message::Found(index) => {
                    if !inactive.contains(&index)
                        && !pending.get(&index).is_some_and(|state| state.invalid)
                    {
                        scan.emit(ScanEvent::FileFound);
                    }
                    continue;
                }
                Message::Result(index, result) => {
                    let directory = matches!(&result.2, Ok((observation, _)) if observation.kind == EntryKind::Directory);
                    let was_invalid = pending.get(&index).is_some_and(|state| state.invalid);
                    if let Some(state) = pending.get_mut(&index) {
                        state.received += 1;
                        state.batch.push(*result);
                        if directory || state.batch.len() >= RESULT_BATCH_SIZE {
                            flush(scan, index, state);
                        }
                    }
                    if !was_invalid && pending.get(&index).is_some_and(|state| state.invalid) {
                        invalidate_descendants(scan, &mut pending, &mut inactive, index);
                        jobs.available.notify_all();
                    }
                    index
                }
                Message::Discarded(index) => {
                    if let Some(state) = pending.get_mut(&index) {
                        state.received += 1;
                    }
                    index
                }
                Message::Issue(index, error) => {
                    if !inactive.contains(&index)
                        && let Some(state) = pending.get_mut(&index)
                    {
                        state.coverage = Coverage::Partial;
                        state.retain_missing = true;
                        scan.issue(&state.node.entry.path, &error);
                    }
                    index
                }
                Message::End(index, submitted, result) => {
                    if let Some(state) = pending.get_mut(&index) {
                        state.end = Some((submitted, result));
                    }
                    index
                }
                Message::Fatal(error) => {
                    fatal = Some(error);
                    scan.cancelled = true;
                    break;
                }
            };
            let ready = pending.get(&index).is_some_and(|state| {
                state
                    .end
                    .as_ref()
                    .is_some_and(|(submitted, _)| *submitted == state.received)
            });
            if ready {
                let mut state = pending.remove(&index).unwrap();
                flush(scan, index, &mut state);
                let (_, result) = state.end.take().unwrap();
                if !inactive.contains(&index) {
                    match result
                        .and_then(|coverage| check_directory(&state.node.entry).map(|_| coverage))
                    {
                        Ok(coverage) if !state.invalid => {
                            if coverage != Coverage::Complete {
                                state.coverage = coverage;
                            }
                        }
                        Ok(_) => {}
                        Err(error) => {
                            if !state.invalid {
                                scan.issue(&state.node.entry.path, &error);
                            }
                            state.invalid = true;
                            state.node.entry.stale = true;
                        }
                    }
                }
                if state.invalid {
                    state.cancelled.store(true, Ordering::Relaxed);
                    invalidate_descendants(scan, &mut pending, &mut inactive, index);
                    jobs.available.notify_all();
                    state.coverage = Coverage::Unobserved;
                    state.retain_missing = true;
                }
                state.node.entry.coverage = if scan.cancelled {
                    Coverage::Partial
                } else {
                    state.coverage
                };
                state.node.retain_missing = state.retain_missing || scan.cancelled;
                let path = state.node.entry.path.clone();
                scan.nodes[index] = state.node;
                if !inactive.contains(&index) {
                    scan.emit(ScanEvent::DirectoryFinished {
                        path: &path,
                        coverage: scan.nodes[index].entry.coverage,
                    });
                }
            }
        }
        cancelled.store(true, Ordering::Relaxed);
        jobs.close();
        drop(directories_tx);
        // Drain bounded results while workers observe cancellation and exit.
        while messages_rx.recv().is_ok() {}
        for (index, mut state) in pending {
            state.node.entry.coverage = Coverage::Partial;
            state.node.retain_missing = true;
            scan.nodes[index] = state.node;
        }
    });
    if !inactive.is_empty() {
        let mut mapping = vec![None; scan.nodes.len()];
        let mut kept = Vec::with_capacity(scan.nodes.len() - inactive.len());
        for (index, mut node) in scan.nodes.drain(..).enumerate() {
            if inactive.contains(&index) {
                continue;
            }
            node.parent = node
                .parent
                .map(|parent| mapping[parent].expect("retained parent"));
            mapping[index] = Some(kept.len());
            kept.push(node);
        }
        scan.nodes = kept;
    }
    fatal
        .or_else(|| scan.stage_error.take())
        .map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn byte_limit_applies_backpressure_and_close_wakes_producers() {
        let queue = Arc::new(Queue::new(1));
        let active = Arc::new(AtomicBool::new(false));
        assert!(queue.push(0, PathBuf::from("first"), true, None, &active));
        let (sent, received) = mpsc::channel();
        let producer = Arc::clone(&queue);
        let token = Arc::clone(&active);
        let thread = thread::spawn(move || {
            sent.send(producer.push(0, PathBuf::from("second"), true, None, &token))
                .unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(100)).is_err());
        assert_eq!(queue.pop().unwrap().path, Path::new("first"));
        assert!(received.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();

        let (sent, received) = mpsc::channel();
        let producer = Arc::clone(&queue);
        let token = Arc::clone(&active);
        let thread = thread::spawn(move || {
            sent.send(producer.push(0, PathBuf::from("third"), true, None, &token))
                .unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(100)).is_err());
        queue.close();
        assert!(!received.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();
    }

    #[test]
    fn directories_are_sized_ahead_of_queued_regular_files() {
        let queue = Queue::new(4096);
        let active = Arc::new(AtomicBool::new(false));
        assert!(queue.push(0, PathBuf::from("file"), true, None, &active));
        assert!(queue.push(0, PathBuf::from("directory"), false, None, &active));
        assert_eq!(queue.pop().unwrap().path, Path::new("directory"));
        assert_eq!(queue.pop().unwrap().path, Path::new("file"));
    }

    #[test]
    fn sustained_directory_discovery_does_not_starve_file_sizing() {
        let queue = Queue::new(4096);
        let active = Arc::new(AtomicBool::new(false));
        assert!(queue.push(0, PathBuf::from("file"), true, None, &active));
        for number in 0..8 {
            assert!(queue.push(
                0,
                PathBuf::from(format!("directory-{number}")),
                false,
                None,
                &active
            ));
        }
        for _ in 0..PRIORITY_BURST {
            assert!(!queue.pop().unwrap().found);
        }
        assert_eq!(queue.pop().unwrap().path, Path::new("file"));
    }

    #[test]
    fn invalidated_directory_wakes_its_blocked_discovery() {
        let queue = Arc::new(Queue::new(1));
        let active = Arc::new(AtomicBool::new(false));
        assert!(queue.push(0, PathBuf::from("first"), true, None, &active));
        let (sent, received) = mpsc::channel();
        let producer = Arc::clone(&queue);
        let token = Arc::clone(&active);
        let thread = thread::spawn(move || {
            sent.send(producer.push(0, PathBuf::from("second"), true, None, &token))
                .unwrap();
        });
        assert!(received.recv_timeout(Duration::from_millis(100)).is_err());
        active.store(true, Ordering::Relaxed);
        queue.available.notify_all();
        assert!(!received.recv_timeout(Duration::from_secs(5)).unwrap());
        thread.join().unwrap();
        assert_eq!(queue.pop().unwrap().path, Path::new("first"));
    }

    #[test]
    fn child_discovery_can_start_before_parent_finishes_and_is_invalidated_with_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_owned();
        let parent = root.join("parent");
        let child = parent.join("child");
        let sibling = root.join("sibling");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir(&sibling).unwrap();
        let file = child.join("file");
        fs::write(&file, b"data").unwrap();

        let mut on_event = |_: ScanEvent<'_>| ControlFlow::Continue(());
        let mut scan = Scan::new(&mut on_event);
        for (path, parent_index) in [(&root, None), (&parent, Some(0))] {
            let (observation, issues) = native::observe(path).unwrap();
            scan.add(parent_index, observation, issues);
        }
        scan.directories.clear();
        let mut parent_state = Pending::new(scan.nodes[1].clone());
        parent_state
            .batch
            .push((child.clone(), false, native::observe(&child)));
        flush(&mut scan, 1, &mut parent_state);
        assert!(parent_state.end.is_none());
        assert!(
            scan.directories.contains(&2),
            "child must be eligible before the parent finishes"
        );

        let (observation, issues) = native::observe(&file).unwrap();
        scan.add(Some(2), observation, issues);
        let (observation, issues) = native::observe(&sibling).unwrap();
        scan.add(Some(0), observation, issues);
        let mut pending = HashMap::from([(2, Pending::new(scan.nodes[2].clone()))]);
        let mut inactive = HashSet::new();
        invalidate_descendants(&mut scan, &mut pending, &mut inactive, 1);
        assert_eq!(inactive, HashSet::from([2, 3]));
        assert!(pending[&2].invalid);
        assert!(pending[&2].cancelled.load(Ordering::Relaxed));
        assert!(!scan.directories.contains(&2));
        assert!(scan.directories.contains(&4));
    }
}
