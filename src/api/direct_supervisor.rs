//! Restart a direct-MFT worker without reusing its process-local identities.
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};

use super::{
    Api,
    direct_mft::{DirectRequestSender, DirectStartupPhase},
};

pub type DirectWorker = (DirectRequestSender, JoinHandle<io::Result<()>>);
const CHANGE_BATCH_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectCandidateState {
    Starting,
    Ready,
    Failed { message: String },
}

/// Owns an in-progress capability probe. A timeout leaves the candidate
/// running; it is not evidence that the volume is unsupported. A failed
/// candidate is reported only after its worker has actually exited.
pub struct DirectCandidate {
    root: PathBuf,
    settings: Option<ObservedSettings>,
    sender: Option<DirectRequestSender>,
    worker: Option<JoinHandle<io::Result<()>>>,
    failure: Option<String>,
}

#[derive(Clone)]
struct ObservedSettings {
    max_directories: usize,
    stream_capacity: usize,
    startup_entries_per_window: usize,
    startup_window: Duration,
    estimate_initial_rate: bool,
    #[cfg(windows)]
    selection: Option<std::sync::Arc<crate::scan::DirectRootSelection>>,
}

/// A configured root pinned before its public path is derived.
#[cfg(windows)]
#[derive(Clone)]
pub struct SelectedDirectRoot(std::sync::Arc<crate::scan::DirectRootSelection>);

#[cfg(windows)]
impl SelectedDirectRoot {
    pub fn capture(root: &std::path::Path) -> io::Result<Self> {
        Ok(Self(std::sync::Arc::new(
            crate::scan::DirectRootSelection::capture(root)?,
        )))
    }

    pub fn root(&self) -> &std::path::Path {
        self.0.root()
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
struct InitialTraversalHistory {
    finished: bool,
    latest: DirectRequestSender,
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
impl InitialTraversalHistory {
    fn estimate_next(&mut self, enabled: bool) -> bool {
        self.finished |= self.latest.traversal_finished();
        enabled && !self.finished
    }
}

impl DirectCandidate {
    pub fn root(&self) -> &std::path::Path {
        &self.root
    }

    pub fn sender(&self) -> Option<DirectRequestSender> {
        self.sender.clone()
    }

    pub fn startup_status(&self) -> Option<super::direct_mft::DirectStartupStatus> {
        self.sender
            .as_ref()
            .map(DirectRequestSender::startup_status)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn observed(
        root: PathBuf,
        max_directories: usize,
        stream_capacity: usize,
        startup_entries_per_window: usize,
        startup_window: Duration,
    ) -> io::Result<Self> {
        Self::observed_with_policy(
            root,
            max_directories,
            stream_capacity,
            startup_entries_per_window,
            startup_window,
            false,
        )
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn observed_with_policy(
        root: PathBuf,
        max_directories: usize,
        stream_capacity: usize,
        startup_entries_per_window: usize,
        startup_window: Duration,
        estimate_initial_rate: bool,
    ) -> io::Result<Self> {
        #[cfg(windows)]
        return Self::observed_selected_with_policy(
            SelectedDirectRoot::capture(&root)?,
            max_directories,
            stream_capacity,
            startup_entries_per_window,
            startup_window,
            estimate_initial_rate,
        );
        #[cfg(unix)]
        Self::observed_impl(
            root,
            max_directories,
            stream_capacity,
            startup_entries_per_window,
            startup_window,
            estimate_initial_rate,
        )
    }

    #[cfg(windows)]
    pub fn observed_selected_with_policy(
        selected: SelectedDirectRoot,
        max_directories: usize,
        stream_capacity: usize,
        startup_entries_per_window: usize,
        startup_window: Duration,
        estimate_initial_rate: bool,
    ) -> io::Result<Self> {
        Self::observed_impl(
            selected.root().to_owned(),
            max_directories,
            stream_capacity,
            startup_entries_per_window,
            startup_window,
            estimate_initial_rate,
            selected.0,
        )
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn observed_impl(
        root: PathBuf,
        max_directories: usize,
        stream_capacity: usize,
        startup_entries_per_window: usize,
        startup_window: Duration,
        estimate_initial_rate: bool,
        #[cfg(windows)] selection: std::sync::Arc<crate::scan::DirectRootSelection>,
    ) -> io::Result<Self> {
        #[cfg(unix)]
        let root = std::fs::canonicalize(root)?;
        let (sender, worker) = super::direct_mft::spawn_observed_scoped_mft_with_policy(
            #[cfg(windows)]
            selection.requested().to_owned(),
            #[cfg(unix)]
            root.clone(),
            max_directories,
            stream_capacity,
            startup_entries_per_window,
            startup_window,
            estimate_initial_rate,
            None,
            None,
            None,
            #[cfg(windows)]
            Some(selection.clone()),
        )?;
        Ok(Self {
            root,
            settings: Some(ObservedSettings {
                max_directories,
                stream_capacity,
                startup_entries_per_window,
                startup_window,
                estimate_initial_rate,
                #[cfg(windows)]
                selection: Some(selection),
            }),
            sender: Some(sender),
            worker: Some(worker),
            failure: None,
        })
    }

    pub fn state(&mut self) -> DirectCandidateState {
        if let Some(message) = &self.failure {
            return DirectCandidateState::Failed {
                message: message.clone(),
            };
        }
        let Some(sender) = &self.sender else {
            return DirectCandidateState::Failed {
                message: "direct candidate already consumed".into(),
            };
        };
        match sender.startup_status().phase {
            DirectStartupPhase::Starting => DirectCandidateState::Starting,
            DirectStartupPhase::Ready
                if self
                    .worker
                    .as_ref()
                    .is_some_and(|worker| !worker.is_finished()) =>
            {
                DirectCandidateState::Ready
            }
            _ => {
                if !self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
                    return DirectCandidateState::Starting;
                }
                let result = self
                    .worker
                    .take()
                    .expect("finished candidate worker")
                    .join();
                let message = match result {
                    Ok(Err(error)) => error.to_string(),
                    Ok(Ok(())) => "direct MFT worker stopped during startup".into(),
                    Err(_) => "direct MFT worker panicked during startup".into(),
                };
                self.failure = Some(message.clone());
                DirectCandidateState::Failed { message }
            }
        }
    }

    pub async fn wait_for(&mut self, limit: Duration) -> DirectCandidateState {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let state = self.state();
            if state != DirectCandidateState::Starting || tokio::time::Instant::now() >= deadline {
                return state;
            }
            tokio::time::sleep_until(
                (tokio::time::Instant::now() + Duration::from_millis(25)).min(deadline),
            )
            .await;
        }
    }

    /// Stop a candidate and wait for its worker before admitting a fallback.
    /// Dropping this future leaves the worker signalled and does not block the
    /// caller during an explicit service shutdown.
    pub async fn shutdown(&mut self) {
        if let Some(sender) = &self.sender {
            sender.shutdown();
        }
        while self
            .worker
            .as_ref()
            .is_some_and(|worker| !worker.is_finished())
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        self.sender.take();
    }

    /// Verify a ready candidate before removing its legacy walk index.
    /// A source with unknown continuity is not eligible for the handoff.
    pub async fn verify_for_migration(&mut self) -> io::Result<()> {
        fn ready(candidate: &mut DirectCandidate) -> bool {
            candidate.state() == DirectCandidateState::Ready
                && candidate.startup_status().is_some_and(|status| {
                    status.continuity != super::direct_mft::DirectContinuity::Unknown
                })
        }
        if !ready(self) {
            return Err(io::Error::other(
                "direct MFT candidate is not ready with known continuity",
            ));
        }
        self.sender
            .as_ref()
            .ok_or_else(|| io::Error::other("direct MFT candidate stopped"))?
            .verify()
            .await?;
        if !ready(self) {
            return Err(io::Error::other(
                "direct MFT candidate changed during verification",
            ));
        }
        Ok(())
    }

    /// Transfer a ready worker to its supervisor without reopening the volume.
    pub fn take_ready(&mut self) -> Option<DirectWorker> {
        if self.state() != DirectCandidateState::Ready {
            return None;
        }
        Some((self.sender.take()?, self.worker.take()?))
    }

    /// Adopt this exact ready root and reuse its already-opened worker. Later
    /// generations reopen the same scope with the same resource limits.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn supervise_observed(&mut self, api: Api) -> io::Result<DirectSupervisor> {
        self.supervise_observed_inner(api, None)
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    pub fn supervise_registered(
        &mut self,
        api: Api,
        instance: String,
    ) -> io::Result<DirectSupervisor> {
        self.supervise_observed_inner(api, Some(instance))
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn supervise_observed_inner(
        &mut self,
        api: Api,
        instance: Option<String>,
    ) -> io::Result<DirectSupervisor> {
        let settings = self.settings.clone().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "candidate is not an observed MFT worker",
            )
        })?;
        if self
            .startup_status()
            .is_none_or(|status| status.continuity == super::direct_mft::DirectContinuity::Unknown)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "candidate continuity is unknown",
            ));
        }
        if let Some(instance) = &instance
            && self
                .sender
                .as_ref()
                .is_none_or(|sender| !api.owns_direct(&self.root, instance, sender))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "direct MFT startup registration changed",
            ));
        }
        let initial = self.take_ready().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                "direct MFT candidate is not ready",
            )
        })?;
        let root = self.root.clone();
        let worker_root = root.clone();
        let history = std::sync::Mutex::new(InitialTraversalHistory {
            finished: false,
            latest: initial.0.clone(),
        });
        let initial = std::sync::Mutex::new(Some(initial));
        Ok(DirectSupervisor::start_inner(
            api,
            root,
            instance,
            move || {
                if let Some(worker) = initial
                    .lock()
                    .map_err(|_| io::Error::other("direct MFT startup state unavailable"))?
                    .take()
                {
                    return Ok(worker);
                }
                let mut history = history
                    .lock()
                    .map_err(|_| io::Error::other("direct MFT traversal history unavailable"))?;
                let estimate = history.estimate_next(settings.estimate_initial_rate);
                let worker_hints = history.latest.take_change_hints();
                let continuous = history
                    .latest
                    .continuous_hints()?
                    .filter(|watch| watch.signal().generation().is_ok());
                let hints = match continuous.as_ref() {
                    Some(watch) => {
                        super::direct_changes::merge_complete_batches(worker_hints, watch.drain())
                    }
                    None => worker_hints,
                };
                let worker = super::direct_mft::spawn_observed_scoped_mft_with_policy(
                    #[cfg(windows)]
                    settings.selection.as_ref().map_or_else(
                        || worker_root.clone(),
                        |selection| selection.requested().to_owned(),
                    ),
                    #[cfg(unix)]
                    worker_root.clone(),
                    settings.max_directories,
                    settings.stream_capacity,
                    settings.startup_entries_per_window,
                    settings.startup_window,
                    estimate,
                    hints,
                    continuous,
                    history.latest.take_retired_directories(),
                    #[cfg(windows)]
                    settings.selection.clone(),
                )?;
                history.latest = worker.0.clone();
                Ok(worker)
            },
        ))
    }
}

impl Drop for DirectCandidate {
    fn drop(&mut self) {
        if let Some(sender) = &self.sender {
            sender.shutdown();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectSupervisorStatus {
    Starting,
    Ready { instance: String },
    WaitingForChanges { instance: String },
    Recovering { message: String },
    Stopping { message: String },
    StorageExhausted { message: String },
    Stopped,
}

/// Owns a single root registration and its workers. A replacement gets a new
/// instance ID; the prior worker is stopped and joined before another starts.
pub struct DirectSupervisor {
    stop: watch::Sender<bool>,
    force_stop: watch::Sender<bool>,
    draining: bool,
    runtime: tokio::runtime::Handle,
    status: watch::Receiver<DirectSupervisorStatus>,
    restarter: DirectRestarter,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// Bounded, single-flight restart admission for a specific source instance.
#[derive(Clone)]
pub struct DirectRestarter {
    requests: mpsc::Sender<RestartRequest>,
    pending: Arc<AtomicBool>,
    status: watch::Receiver<DirectSupervisorStatus>,
}

pub(crate) trait RestartSource: Send + Sync {
    fn try_restart(&self, expected: &str) -> io::Result<oneshot::Receiver<io::Result<String>>>;
}

impl RestartSource for DirectRestarter {
    fn try_restart(&self, expected: &str) -> io::Result<oneshot::Receiver<io::Result<String>>> {
        DirectRestarter::try_restart(self, expected)
    }
}

struct RestartRequest {
    expected: String,
    automatic: bool,
    reply: Option<oneshot::Sender<io::Result<String>>>,
    pending: Arc<AtomicBool>,
}

impl RestartRequest {
    fn finish(mut self, result: io::Result<String>) {
        if let Some(reply) = self.reply.take() {
            let _ = reply.send(result);
        }
    }
}

impl Drop for RestartRequest {
    fn drop(&mut self) {
        self.pending.store(false, Ordering::Release);
    }
}

impl DirectRestarter {
    /// Admit only one restart and fence it to the instance the caller saw.
    pub fn try_restart(&self, expected: &str) -> io::Result<oneshot::Receiver<io::Result<String>>> {
        self.enqueue_restart(expected, false)
    }

    pub fn try_restart_after_change(
        &self,
        expected: &str,
    ) -> io::Result<oneshot::Receiver<io::Result<String>>> {
        self.enqueue_restart(expected, true)
    }

    fn enqueue_restart(
        &self,
        expected: &str,
        automatic: bool,
    ) -> io::Result<oneshot::Receiver<io::Result<String>>> {
        if !matches!(&*self.status.borrow(), DirectSupervisorStatus::Ready { instance } if instance == expected)
            && !(!automatic
                && matches!(&*self.status.borrow(), DirectSupervisorStatus::WaitingForChanges { instance } if instance == expected))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "direct MFT instance is not ready",
            ));
        }
        self.pending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct MFT restart already pending",
                )
            })?;
        let (reply, receiver) = oneshot::channel();
        let request = RestartRequest {
            expected: expected.to_owned(),
            automatic,
            reply: Some(reply),
            pending: self.pending.clone(),
        };
        self.requests
            .try_send(request)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "direct MFT restart queue is full",
                ),
                mpsc::error::TrySendError::Closed(_) => {
                    io::Error::new(io::ErrorKind::BrokenPipe, "direct MFT supervisor stopped")
                }
            })?;
        Ok(receiver)
    }
}

impl DirectSupervisor {
    pub fn start<F>(api: Api, root: PathBuf, factory: F) -> Self
    where
        F: Fn() -> io::Result<DirectWorker> + Send + Sync + 'static,
    {
        Self::start_inner(api, root, None, factory)
    }

    #[cfg(test)]
    pub(super) fn start_with_interval<F>(
        api: Api,
        root: PathBuf,
        factory: F,
        interval: Duration,
    ) -> Self
    where
        F: Fn() -> io::Result<DirectWorker> + Send + Sync + 'static,
    {
        Self::start_inner_with_interval(api, root, None, factory, interval)
    }

    fn start_inner<F>(api: Api, root: PathBuf, registration: Option<String>, factory: F) -> Self
    where
        F: Fn() -> io::Result<DirectWorker> + Send + Sync + 'static,
    {
        Self::start_inner_with_interval(api, root, registration, factory, CHANGE_BATCH_INTERVAL)
    }

    fn start_inner_with_interval<F>(
        api: Api,
        root: PathBuf,
        registration: Option<String>,
        factory: F,
        change_interval: Duration,
    ) -> Self
    where
        F: Fn() -> io::Result<DirectWorker> + Send + Sync + 'static,
    {
        let runtime = tokio::runtime::Handle::current();
        let (stop, stopped) = watch::channel(false);
        let (force_stop, force_stopped) = watch::channel(false);
        let (updates, status) = watch::channel(DirectSupervisorStatus::Starting);
        let (requests, restarts) = mpsc::channel(1);
        let restarter = DirectRestarter {
            requests,
            pending: Arc::new(AtomicBool::new(false)),
            status: status.clone(),
        };
        let channels = SupervisorChannels {
            stop: stopped,
            force_stop: force_stopped,
            status: updates,
            restarts,
            restarter: restarter.clone(),
            change_interval,
        };
        // A dropped drain future must not close the force-stop channel while
        // this task is still waiting for its worker.
        let force_guard = force_stop.clone();
        let task = tokio::spawn(async move {
            let _force_guard = force_guard;
            run(api, root, registration, factory, channels).await;
        });
        Self {
            stop,
            force_stop,
            draining: false,
            runtime,
            status,
            restarter,
            task: Some(task),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<DirectSupervisorStatus> {
        self.status.clone()
    }

    pub fn restarter(&self) -> DirectRestarter {
        self.restarter.clone()
    }

    /// Stop promptly when the containing service is shutting down. A blocked
    /// native worker may outlive this method; do not use it to admit fallback.
    pub async fn shutdown(mut self) {
        self.force_stop.send_replace(true);
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }

    /// Cancel the direct source and wait for its worker before admitting a
    /// replacement backend. Service shutdown is the only early-exit path.
    pub fn shutdown_for_fallback(
        mut self,
        service_stop: &watch::Receiver<bool>,
    ) -> impl std::future::Future<Output = io::Result<()>> + Send + 'static {
        // Establish the drain before returning a future that may never be polled.
        self.draining = true;
        self.stop.send_replace(true);
        let mut service_stop = service_stop.clone();
        let mut relay_stop = service_stop.clone();
        let mut relay_status = self.status.clone();
        let relay_force = self.force_stop.clone();
        // Keep service-stop responsiveness even if the caller drops the drain
        // future. The relay ends when the supervisor finishes or panics.
        self.runtime.spawn(async move {
            loop {
                if *relay_stop.borrow() {
                    relay_force.send_replace(true);
                    return;
                }
                if matches!(
                    *relay_status.borrow(),
                    DirectSupervisorStatus::Stopped
                        | DirectSupervisorStatus::StorageExhausted { .. }
                ) {
                    return;
                }
                tokio::select! {
                    changed = relay_stop.changed() => if changed.is_err() {
                        relay_force.send_replace(true);
                        return;
                    },
                    changed = relay_status.changed() => if changed.is_err() { return; },
                }
            }
        });
        async move {
            let Some(mut task) = self.task.take() else {
                return Err(io::Error::other(
                    "direct MFT supervisor task is unavailable",
                ));
            };
            loop {
                if *service_stop.borrow() {
                    self.force_stop.send_replace(true);
                    let _ = task.await;
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "service stopping",
                    ));
                }
                tokio::select! {
                    result = &mut task => {
                        result.map_err(|error| io::Error::other(format!("direct MFT supervisor failed: {error}")))?;
                        if *service_stop.borrow() {
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "service stopping"));
                        }
                        return Ok(());
                    }
                    changed = service_stop.changed() => {
                        if changed.is_err() {
                            self.force_stop.send_replace(true);
                            let _ = task.await;
                            return Err(io::Error::new(io::ErrorKind::Interrupted, "service stop signal closed"));
                        }
                    }
                }
            }
        }
    }
}

impl Drop for DirectSupervisor {
    fn drop(&mut self) {
        if !self.draining {
            self.force_stop.send_replace(true);
        }
        self.stop.send_replace(true);
    }
}

async fn pause(stop: &mut watch::Receiver<bool>, duration: Duration) -> bool {
    if *stop.borrow() {
        return false;
    }
    tokio::select! {
        _ = tokio::time::sleep(duration) => !*stop.borrow(),
        _ = stop.changed() => false,
    }
}

/// Do not announce a failed registration as stopped while its worker can
/// still be reading the root. Shutdown remains responsive to service stop.
async fn stop_unregistered_worker(
    sender: &DirectRequestSender,
    worker: JoinHandle<io::Result<()>>,
    force_stop: &mut watch::Receiver<bool>,
) {
    sender.shutdown();
    while !worker.is_finished() && !*force_stop.borrow() {
        if !pause(force_stop, Duration::from_millis(25)).await {
            break;
        }
    }
    if worker.is_finished() {
        let _ = worker.join();
    }
}

struct ChangeGate {
    last: Option<tokio::time::Instant>,
    interval: Duration,
}

impl ChangeGate {
    fn deadline(&self, now: tokio::time::Instant) -> tokio::time::Instant {
        self.last
            .map_or(now, |last| (last + self.interval).max(now))
    }

    fn started(&mut self, now: tokio::time::Instant) {
        self.last = Some(now);
    }
}

struct SupervisorChannels {
    stop: watch::Receiver<bool>,
    force_stop: watch::Receiver<bool>,
    status: watch::Sender<DirectSupervisorStatus>,
    restarts: mpsc::Receiver<RestartRequest>,
    restarter: DirectRestarter,
    change_interval: Duration,
}

async fn run<F>(
    api: Api,
    root: PathBuf,
    mut initial_registration: Option<String>,
    factory: F,
    channels: SupervisorChannels,
) where
    F: Fn() -> io::Result<DirectWorker> + Send + Sync + 'static,
{
    let SupervisorChannels {
        mut stop,
        mut force_stop,
        status,
        mut restarts,
        restarter,
        change_interval,
    } = channels;
    let mut instance = initial_registration.clone();
    let mut backoff = Duration::from_millis(250);
    let mut restarting: Option<RestartRequest> = None;
    let mut storage_failure = None;
    let mut change_gate = ChangeGate {
        last: None,
        interval: change_interval,
    };
    let mut initial_finished = false;
    while !*stop.borrow() {
        let (sender, worker) = match factory() {
            Ok(worker) => worker,
            Err(error) => {
                if let Some(request) = restarting.take() {
                    request.finish(Err(io::Error::other(format!(
                        "could not start direct MFT replacement: {error}"
                    ))));
                }
                if error.kind() == io::ErrorKind::StorageFull {
                    storage_failure = Some(error.to_string());
                    break;
                }
                status.send_replace(DirectSupervisorStatus::Recovering {
                    message: error.to_string(),
                });
                if !pause(&mut stop, backoff).await {
                    break;
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        let registration = match initial_registration.take() {
            Some(existing) if api.owns_direct(&root, &existing, &sender) => Ok(existing),
            Some(_) => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "direct MFT startup registration changed",
            )),
            None => match &instance {
                None => api.attach_direct(root.clone(), sender.clone()),
                Some(previous) => api.replace_direct(&root, previous, sender.clone()),
            },
        };
        let current = match registration {
            Ok(current) => current,
            Err(error) => {
                if let Some(request) = restarting.take() {
                    request.finish(Err(io::Error::other(format!(
                        "could not register direct MFT replacement: {error}"
                    ))));
                }
                status.send_replace(DirectSupervisorStatus::Stopping {
                    message: error.to_string(),
                });
                // Another owner or an explicit removal wins. Never overwrite it.
                stop_unregistered_worker(&sender, worker, &mut force_stop).await;
                break;
            }
        };
        instance = Some(current.clone());
        if let Err(error) = api.bind_direct_restarter(&root, &current, Arc::new(restarter.clone()))
        {
            let message = error.to_string();
            if let Some(request) = restarting.take() {
                request.finish(Err(error));
            }
            status.send_replace(DirectSupervisorStatus::Stopping { message });
            stop_unregistered_worker(&sender, worker, &mut force_stop).await;
            break;
        }
        status.send_replace(DirectSupervisorStatus::Starting);
        let started = tokio::time::Instant::now();
        let mut requested_restart = false;
        let mut automatic_restart = false;
        let mut change_batch_started = false;
        loop {
            if *stop.borrow() {
                break;
            }
            let phase = sender.startup_status().phase;
            if matches!(
                phase,
                DirectStartupPhase::Failed | DirectStartupPhase::Stopped
            ) {
                status.send_replace(DirectSupervisorStatus::Recovering {
                    message: "direct MFT worker stopped".into(),
                });
                break;
            }
            if phase == DirectStartupPhase::Ready {
                let check = tokio::select! {
                    result = tokio::time::timeout(Duration::from_secs(5), sender.verify()) => result,
                    _ = stop.changed() => break,
                };
                match check {
                    Ok(Ok(())) => {
                        status.send_if_modified(|state| {
                            if matches!(state, DirectSupervisorStatus::Ready { instance } if instance.as_str() == current) {
                                false
                            } else {
                                *state = DirectSupervisorStatus::Ready { instance: current.clone() };
                                true
                            }
                        });
                        if let Some(request) = restarting.take() {
                            request.finish(Ok(current.clone()));
                        }
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Ok(Err(error)) if error.kind() == io::ErrorKind::StorageFull => {
                        storage_failure = Some(error.to_string());
                        break;
                    }
                    Ok(Err(error)) => {
                        status.send_replace(DirectSupervisorStatus::Recovering {
                            message: error.to_string(),
                        });
                        break;
                    }
                    Err(_) => {
                        status.send_replace(DirectSupervisorStatus::Recovering {
                            message: "direct MFT verification timed out".into(),
                        });
                        break;
                    }
                }
            }
            if let Ok(request) = restarts.try_recv() {
                if request.expected != current {
                    request.finish(Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "direct MFT instance changed",
                    )));
                } else {
                    automatic_restart = request.automatic;
                    if automatic_restart {
                        drop(request);
                    } else {
                        restarting = Some(request);
                    }
                    requested_restart = true;
                    status.send_replace(DirectSupervisorStatus::Starting);
                    break;
                }
            }
            if !pause(&mut stop, Duration::from_millis(500)).await {
                break;
            }
        }
        initial_finished |= sender.traversal_finished();
        if sender.change_observed()
            && initial_finished
            && !worker.is_finished()
            && (!requested_restart || automatic_restart)
        {
            let deadline = change_gate.deadline(tokio::time::Instant::now());
            let mut forced = false;
            let mut failed = false;
            if deadline > tokio::time::Instant::now() {
                sender.mark_waiting_for_changes();
                status.send_replace(DirectSupervisorStatus::WaitingForChanges {
                    instance: current.clone(),
                });
                loop {
                    if worker.is_finished() || sender.change_watcher_failed() {
                        failed = true;
                        break;
                    }
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = tokio::time::sleep(Duration::from_millis(250)), if !worker.is_finished() => {},
                        request = restarts.recv() => {
                            let Some(request) = request else { break };
                            if request.expected != current {
                                request.finish(Err(io::Error::new(io::ErrorKind::NotFound, "direct MFT instance changed")));
                            } else if request.automatic {
                                request.finish(Err(io::Error::new(io::ErrorKind::WouldBlock, "direct MFT change batch is waiting")));
                            } else {
                                restarting = Some(request);
                                forced = true;
                                break;
                            }
                        }
                    }
                    if worker.is_finished() || sender.change_watcher_failed() {
                        failed = true;
                        break;
                    }
                }
            }
            if !forced && !failed && !*stop.borrow() {
                change_batch_started = true;
            }
            requested_restart = true;
        }
        sender.shutdown();
        // Do not overlap two workers for the same root. Stop remains
        // responsive if a native operation has not returned yet.
        if !worker.is_finished() {
            status.send_replace(DirectSupervisorStatus::Stopping {
                message: "waiting for the previous direct MFT worker to stop".into(),
            });
        }
        while !worker.is_finished() && !*force_stop.borrow() {
            if !pause(&mut force_stop, Duration::from_millis(25)).await {
                break;
            }
        }
        if worker.is_finished()
            && let Ok(Err(error)) = worker.join()
            && error.kind() == io::ErrorKind::StorageFull
        {
            storage_failure = Some(error.to_string());
        }
        if *stop.borrow() {
            break;
        }
        if storage_failure.is_some() {
            break;
        }
        if change_batch_started {
            change_gate.started(tokio::time::Instant::now());
        }
        if requested_restart {
            // A requested generation must not wait behind failure backoff.
            backoff = Duration::from_millis(250);
            continue;
        }
        if let Some(request) = restarting.take() {
            request.finish(Err(io::Error::other(
                "direct MFT replacement failed before becoming ready",
            )));
        }
        if started.elapsed() >= Duration::from_secs(10) {
            backoff = Duration::from_millis(250);
        }
        if !pause(&mut stop, backoff).await {
            break;
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
    if let Some(instance) = instance {
        let _ = api.detach_direct_instance(&root, &instance);
    }
    status.send_replace(match storage_failure {
        Some(message) => DirectSupervisorStatus::StorageExhausted { message },
        None => DirectSupervisorStatus::Stopped,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        self,
        direct_mft::{DirectQuery, DirectoryProgress, QueryPage},
    };
    use std::{
        ops::ControlFlow,
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    #[test]
    fn change_gate_batches_restarts_without_a_long_stale_interval() {
        let mut gate = ChangeGate {
            last: None,
            interval: CHANGE_BATCH_INTERVAL,
        };
        let now = tokio::time::Instant::now();
        assert_eq!(gate.deadline(now), now);
        gate.started(now);
        assert_eq!(
            gate.deadline(now + Duration::from_millis(100)),
            now + CHANGE_BATCH_INTERVAL
        );
        let later = now + Duration::from_secs(1);
        assert_eq!(gate.deadline(later), later);
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn initial_pacing_survives_failed_generations_but_ends_after_completion() {
        let (first, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        let mut history = InitialTraversalHistory {
            finished: false,
            latest: first,
        };
        assert!(history.estimate_next(true));
        assert!(!history.estimate_next(false));
        let (second, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        history.latest = second.clone();
        assert!(history.estimate_next(true));
        second.mark_traversal_finished();
        assert!(!history.estimate_next(true));
        let (third, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        history.latest = third;
        assert!(!history.estimate_next(true));
    }

    struct NoRoots;
    impl api::Refresh for NoRoots {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }
        fn request(&self, _: &Path) -> api::RefreshReply {
            unreachable!()
        }
    }
    struct Fake {
        generation: usize,
        first_valid: Arc<AtomicBool>,
    }

    #[tokio::test]
    async fn failed_registration_waits_for_worker_before_stopping() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (existing, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        let existing_instance = api.attach_direct(root.clone(), existing).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), move || {
            let wait = wait.lock().unwrap().take().unwrap();
            api::direct_mft::spawn_direct_worker(1, move |_requests| {
                let _ = wait.recv();
                Ok(())
            })
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(&*status.borrow_and_update(), DirectSupervisorStatus::Stopping { message } if message.contains("already registered")) { break; }
                status.changed().await.unwrap();
            }
        }).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), status.changed())
                .await
                .is_err()
        );
        assert_eq!(
            api.bridge_direct_source(&root).unwrap().instance,
            existing_instance
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(*status.borrow_and_update(), DirectSupervisorStatus::Stopped) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(
            api.bridge_direct_source(&root).unwrap().instance,
            existing_instance
        );
        supervisor.shutdown().await;
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn failed_candidate_adoption_retains_worker_until_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (existing, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        let instance = api.attach_direct(root.clone(), existing).unwrap();
        let (sender, requests) = api::direct_mft::direct_request_channel(1).unwrap();
        sender.mark_test_observed();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            let _requests = requests;
            let _ = wait.recv();
            Ok(())
        });
        let mut candidate = DirectCandidate {
            root,
            sender: Some(sender),
            worker: Some(worker),
            failure: None,
            settings: Some(ObservedSettings {
                max_directories: 1,
                stream_capacity: 1,
                startup_entries_per_window: 1,
                startup_window: Duration::from_secs(1),
                estimate_initial_rate: false,
                #[cfg(windows)]
                selection: None,
            }),
        };
        assert!(candidate.supervise_registered(api, instance).is_err());
        assert!(candidate.sender().is_some());
        let shutdown = candidate.shutdown();
        tokio::pin!(shutdown);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut shutdown)
                .await
                .is_err()
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), &mut shutdown)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn migration_requires_ready_observed_or_fenced_and_verified_source() {
        let valid = Arc::new(AtomicBool::new(true));
        let (sender, worker) = api::direct_mft::spawn_direct_worker(2, {
            let valid = valid.clone();
            move |requests| {
                api::direct_mft::serve_direct_requests(
                    &mut Fake {
                        generation: 0,
                        first_valid: valid,
                    },
                    requests,
                );
                Ok(())
            }
        })
        .unwrap();
        let mut candidate = DirectCandidate {
            root: PathBuf::from("root"),
            settings: None,
            sender: Some(sender.clone()),
            worker: Some(worker),
            failure: None,
        };
        assert!(candidate.verify_for_migration().await.is_err());
        sender.mark_test_observed();
        candidate.verify_for_migration().await.unwrap();
        sender.mark_test_fenced();
        candidate.verify_for_migration().await.unwrap();
        valid.store(false, Ordering::Release);
        assert!(candidate.verify_for_migration().await.is_err());
        sender.shutdown();
        assert!(candidate.verify_for_migration().await.is_err());
        let worker = candidate.worker.take().unwrap();
        drop(candidate);
        worker.join().unwrap().unwrap();
    }
    impl DirectQuery for Fake {
        fn verify(&self) -> io::Result<()> {
            if self.generation == usize::MAX && !self.first_valid.load(Ordering::Acquire) {
                Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "injected reserve failure",
                ))
            } else if self.generation == 0 && !self.first_valid.load(Ordering::Acquire) {
                Err(io::Error::new(io::ErrorKind::InvalidData, "changed"))
            } else {
                Ok(())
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
        ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
            Ok(None)
        }
        fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
            unreachable!()
        }
        fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn fallback_shutdown_retains_the_root_until_the_worker_exits() {
        fallback_shutdown_case(false).await;
    }

    #[tokio::test]
    async fn service_shutdown_interrupts_fallback_drain_without_admission() {
        fallback_shutdown_case(true).await;
    }

    #[tokio::test]
    async fn dropped_unpolled_fallback_drain_keeps_worker_ownership() {
        dropped_drain_case(false, false, false).await;
    }

    #[tokio::test]
    async fn dropped_polled_fallback_drain_keeps_worker_ownership() {
        dropped_drain_case(true, false, false).await;
    }

    #[tokio::test]
    async fn service_stop_reaches_a_dropped_fallback_drain() {
        dropped_drain_case(true, true, false).await;
    }

    #[tokio::test]
    async fn service_stop_reaches_an_unpolled_fallback_drain() {
        dropped_drain_case(false, true, false).await;
    }

    #[tokio::test]
    async fn service_stop_reaches_drain_constructed_outside_runtime() {
        dropped_drain_case(false, true, true).await;
    }

    #[tokio::test]
    async fn panicked_supervisor_never_authorizes_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let supervisor = DirectSupervisor::start(api, root, || panic!("injected supervisor panic"));
        let mut status = supervisor.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), status.changed())
                .await
                .unwrap()
                .is_err()
        );
        let (_stop, stopped) = watch::channel(false);
        let error = supervisor
            .shutdown_for_fallback(&stopped)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("supervisor failed"));
    }

    async fn dropped_drain_case(poll: bool, stop_after_drop: bool, outside_runtime: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let entered = Arc::new(std::sync::Mutex::new(Some(entered)));
        let exited = Arc::new(AtomicBool::new(false));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let exited = exited.clone();
            move || {
                let wait = wait.lock().unwrap().take().unwrap();
                let entered = entered.lock().unwrap().take().unwrap();
                let exited = exited.clone();
                api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation: 0,
                            first_valid: Arc::new(AtomicBool::new(true)),
                        },
                        requests,
                    );
                    let _ = entered.send(());
                    let _ = wait.recv();
                    exited.store(true, Ordering::Release);
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *status.borrow_and_update(),
                DirectSupervisorStatus::Ready { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (stop, stopped) = watch::channel(false);
        let mut drain = if outside_runtime {
            let stopped = stopped.clone();
            std::thread::spawn(move || drop(supervisor.shutdown_for_fallback(&stopped)))
                .join()
                .unwrap();
            None
        } else {
            Some(Box::pin(supervisor.shutdown_for_fallback(&stopped)))
        };
        tokio::time::timeout(Duration::from_secs(5), blocked)
            .await
            .unwrap()
            .unwrap();
        if poll {
            assert!(
                tokio::time::timeout(Duration::from_millis(100), drain.as_mut().unwrap())
                    .await
                    .is_err()
            );
        }
        drop(drain);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(api.bridge_direct_source(&root).is_some());
        assert!(api.begin_managed_classification(&root).is_err());
        assert!(!exited.load(Ordering::Acquire));
        if stop_after_drop {
            stop.send_replace(true);
        } else {
            release.send(()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(*status.borrow_and_update(), DirectSupervisorStatus::Stopped) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert!(api.bridge_direct_source(&root).is_none());
        if stop_after_drop {
            assert!(!exited.load(Ordering::Acquire));
            release.send(()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            while !exited.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn managed_token_cannot_admit_walk_until_direct_worker_drains() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let token = api.begin_managed_classification(&root).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
            api::direct_mft::serve_direct_requests(
                &mut Fake {
                    generation: 0,
                    first_valid: Arc::new(AtomicBool::new(true)),
                },
                requests,
            );
            let _ = entered.send(());
            let _ = wait.recv();
            Ok(())
        })
        .unwrap();
        let instance = api
            .attach_managed_direct(root.clone(), sender.clone(), &token)
            .unwrap();
        let initial = Arc::new(std::sync::Mutex::new(Some((sender, worker))));
        let supervisor =
            DirectSupervisor::start_inner(api.clone(), root.clone(), Some(instance), move || {
                initial
                    .lock()
                    .unwrap()
                    .take()
                    .ok_or_else(|| io::Error::other("unexpected restart"))
            });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *status.borrow_and_update(),
                DirectSupervisorStatus::Ready { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (_stop, mut stopped) = watch::channel(false);
        let drain = supervisor.shutdown_for_fallback(&mut stopped);
        tokio::pin!(drain);
        tokio::select! {
            result = &mut drain => panic!("drain returned while worker was blocked: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), blocked) => result.unwrap().unwrap(),
        }
        let attempted = AtomicBool::new(false);
        let before = api.admit_managed_walk(&token, &root, || {
            attempted.store(true, Ordering::Release);
            Ok(true)
        });
        assert!(before.is_err());
        assert!(!attempted.load(Ordering::Acquire));
        assert!(api.bridge_direct_source(&root).is_some());
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), &mut drain)
            .await
            .unwrap()
            .unwrap();
        assert!(api.bridge_direct_source(&root).is_none());
        assert!(
            api.admit_managed_walk(&token, &root, || {
                attempted.store(true, Ordering::Release);
                Ok(true)
            })
            .unwrap()
        );
        assert!(attempted.load(Ordering::Acquire));
    }

    async fn fallback_shutdown_case(interrupt: bool) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let (entered, blocked) = tokio::sync::oneshot::channel();
        let entered = Arc::new(std::sync::Mutex::new(Some(entered)));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), move || {
            let wait = wait.lock().unwrap().take().unwrap();
            let entered = entered.lock().unwrap().take().unwrap();
            api::direct_mft::spawn_direct_worker(2, move |requests| {
                api::direct_mft::serve_direct_requests(
                    &mut Fake {
                        generation: 0,
                        first_valid: Arc::new(AtomicBool::new(true)),
                    },
                    requests,
                );
                let _ = entered.send(());
                let _ = wait.recv();
                Ok(())
            })
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(
                *status.borrow_and_update(),
                DirectSupervisorStatus::Ready { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let (stop, mut stopped) = watch::channel(false);
        let drain = supervisor.shutdown_for_fallback(&mut stopped);
        tokio::pin!(drain);
        tokio::select! {
            result = &mut drain => panic!("drain returned while worker was blocked: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), blocked) => result.unwrap().unwrap(),
        }
        assert!(api.bridge_direct_source(&root).is_some());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut drain)
                .await
                .is_err()
        );
        if interrupt {
            stop.send_replace(true);
            let error = tokio::time::timeout(Duration::from_secs(3), &mut drain)
                .await
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            release.send(()).unwrap();
        } else {
            release.send(()).unwrap();
            tokio::time::timeout(Duration::from_secs(3), &mut drain)
                .await
                .unwrap()
                .unwrap();
        }
        assert!(api.bridge_direct_source(&root).is_none());
    }

    #[tokio::test]
    async fn stalled_replacement_reports_stopping_and_shutdown_remains_responsive() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = api::Api::new(index, Arc::new(NoRoots)).unwrap();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(Some(wait)));
        let supervisor = DirectSupervisor::start(api, root, {
            let wait = wait.clone();
            move || {
                let wait = wait.lock().unwrap().take().unwrap();
                api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation: 0,
                            first_valid: Arc::new(AtomicBool::new(true)),
                        },
                        requests,
                    );
                    let _ = wait.recv();
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        let instance = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let _restart = supervisor.restarter().try_restart(&instance).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if matches!(&*status.borrow_and_update(), DirectSupervisorStatus::Stopping { message } if message.contains("previous direct MFT worker")) {
                    break;
                }
                status.changed().await.unwrap();
            }
        }).await.expect("stalled worker was not reported");
        tokio::time::timeout(Duration::from_secs(2), supervisor.shutdown())
            .await
            .expect("stalled worker blocked shutdown");
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn changed_source_remains_restartable_while_the_next_batch_waits() {
        change_wait_case(0).await;
    }

    #[tokio::test]
    async fn watcher_failure_interrupts_a_change_batch_wait() {
        change_wait_case(1).await;
    }

    #[tokio::test]
    async fn change_batch_restarts_when_its_deadline_arrives() {
        change_wait_case(2).await;
    }

    #[tokio::test]
    async fn shutdown_during_a_change_wait_stops_the_source() {
        change_wait_case(3).await;
    }

    async fn change_wait_case(mode: u8) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let workers = Arc::new(std::sync::Mutex::new(Vec::new()));
        let interval = if mode == 2 {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(600)
        };
        let supervisor = DirectSupervisor::start_inner_with_interval(
            api,
            root,
            None,
            {
                let workers = workers.clone();
                move || {
                    let valid = Arc::new(AtomicBool::new(true));
                    let (sender, thread) = api::direct_mft::spawn_direct_worker(2, {
                        let valid = valid.clone();
                        move |requests| {
                            api::direct_mft::serve_direct_requests(
                                &mut Fake {
                                    generation: 0,
                                    first_valid: valid,
                                },
                                requests,
                            );
                            Ok(())
                        }
                    })?;
                    workers.lock().unwrap().push((sender.clone(), valid));
                    Ok((sender, thread))
                }
            },
            interval,
        );
        let mut status = supervisor.subscribe();
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        {
            let workers = workers.lock().unwrap();
            workers[0].0.mark_traversal_finished();
            workers[0].0.mark_test_change();
            workers[0].1.store(false, Ordering::Release);
        }
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                    && instance != first
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let old = {
            let workers = workers.lock().unwrap();
            workers[1].0.mark_test_change();
            workers[1].1.store(false, Ordering::Release);
            workers[1].0.clone()
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if matches!(&*status.borrow_and_update(), DirectSupervisorStatus::WaitingForChanges { instance } if instance == &second) { break; }
                status.changed().await.unwrap();
            }
        }).await.unwrap();
        assert_eq!(workers.lock().unwrap().len(), 2);
        assert!(old.startup_status().waiting_for_changes);
        assert!(old.verify().await.is_err());
        if mode == 3 {
            supervisor.shutdown().await;
            assert_eq!(old.startup_status().phase, DirectStartupPhase::Stopped);
            return;
        }
        let third = if mode != 0 {
            if mode == 1 {
                old.mark_test_watcher_failure();
            }
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let DirectSupervisorStatus::Ready { instance } =
                        status.borrow_and_update().clone()
                        && instance != second
                    {
                        break instance;
                    }
                    status.changed().await.unwrap();
                }
            })
            .await
            .unwrap()
        } else {
            tokio::time::timeout(
                Duration::from_secs(5),
                supervisor.restarter().try_restart(&second).unwrap(),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        };
        assert_ne!(third, second);
        assert_eq!(workers.lock().unwrap().len(), 3);
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn storage_exhaustion_detaches_without_retrying() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let valid = valid.clone();
            let attempts = attempts.clone();
            move || {
                attempts.fetch_add(1, Ordering::AcqRel);
                let valid = valid.clone();
                api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation: usize::MAX,
                            first_valid: valid,
                        },
                        requests,
                    );
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(
                *status.borrow_and_update(),
                DirectSupervisorStatus::Ready { .. }
            ) {
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        valid.store(false, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let DirectSupervisorStatus::StorageExhausted { message } =
                    status.borrow_and_update().clone()
                {
                    assert!(message.contains("reserve failure"));
                    break;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(attempts.load(Ordering::Acquire), 1);
        assert!(api.bridge_direct_source(&root).is_none());
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn invalidation_replaces_instance_and_shutdown_removes_only_its_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let valid = Arc::new(AtomicBool::new(true));
        let count = Arc::new(AtomicUsize::new(0));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let valid = valid.clone();
            let count = count.clone();
            move || {
                let generation = count.fetch_add(1, Ordering::AcqRel);
                let valid = valid.clone();
                api::direct_mft::spawn_direct_worker(4, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation,
                            first_valid: valid,
                        },
                        requests,
                    );
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        valid.store(false, Ordering::Release);
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                    && instance != first
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let client = api::Client::in_process(api.clone());
        assert_eq!(client.direct_mft_roots().await.unwrap()[0].instance, second);
        assert!(client.verify_direct_mft_root(&root, &first).await.is_err());
        client.verify_direct_mft_root(&root, &second).await.unwrap();
        supervisor.shutdown().await;
        assert!(client.direct_mft_roots().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn requested_restart_is_single_flight_and_returns_a_fresh_verified_instance() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let count = Arc::new(AtomicUsize::new(0));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let active = active.clone();
            let count = count.clone();
            move || {
                let generation = count.fetch_add(1, Ordering::AcqRel);
                let active = active.clone();
                api::direct_mft::spawn_direct_worker(2, move |requests| {
                    assert_eq!(
                        active.fetch_add(1, Ordering::AcqRel),
                        0,
                        "workers overlapped"
                    );
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation,
                            first_valid: Arc::new(AtomicBool::new(true)),
                        },
                        requests,
                    );
                    active.fetch_sub(1, Ordering::AcqRel);
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let restarter = supervisor.restarter();
        let pending = restarter.try_restart(&first).unwrap();
        assert_eq!(
            restarter.try_restart(&first).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let second = tokio::time::timeout(Duration::from_secs(5), pending)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(
            restarter.try_restart(&first).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let client = api::Client::in_process(api.clone());
        assert!(client.verify_direct_mft_root(&root, &first).await.is_err());
        client.verify_direct_mft_root(&root, &second).await.unwrap();
        assert_eq!(count.load(Ordering::Acquire), 2);
        assert_eq!(active.load(Ordering::Acquire), 1);
        supervisor.shutdown().await;
        assert!(client.direct_mft_roots().await.unwrap().is_empty());
        // Service shutdown is intentionally responsive even if a native call
        // has not returned. This cooperative fake must nevertheless exit.
        tokio::time::timeout(Duration::from_secs(5), async {
            while active.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cooperative direct worker did not stop");
    }

    #[tokio::test]
    async fn requested_restart_reports_replacement_start_failure() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let supervisor = DirectSupervisor::start(api, root, {
            let attempts = attempts.clone();
            move || {
                if attempts.fetch_add(1, Ordering::AcqRel) > 0 {
                    return Err(io::Error::other("injected replacement failure"));
                }
                api::direct_mft::spawn_direct_worker(2, |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut Fake {
                            generation: 0,
                            first_valid: Arc::new(AtomicBool::new(true)),
                        },
                        requests,
                    );
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            supervisor.restarter().try_restart(&first).unwrap(),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
        assert!(result.to_string().contains("injected replacement failure"));
        supervisor.shutdown().await;
    }

    #[tokio::test]
    async fn restart_api_returns_a_ticket_for_the_new_source_instance() {
        use crate::snapshot::{ByteSizes, Bytes, EntryKind};
        use api::direct_mft::{DirectRestartState, LinkIdentity, ObservedLink};
        struct FreshSource {
            root: PathBuf,
            calls: Arc<AtomicUsize>,
            sent: bool,
        }
        impl DirectQuery for FreshSource {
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
            ) -> io::Result<Option<Vec<crate::index::IndexedEntry>>> {
                self.calls.fetch_add(1, Ordering::AcqRel);
                if self.sent {
                    return Ok(None);
                }
                self.sent = true;
                Ok(Some(vec![
                    ObservedLink {
                        id: 2,
                        parent_id: 1,
                        link: LinkIdentity {
                            parent: 1,
                            reference: 2,
                            name: "fresh".into(),
                        },
                        observation: crate::scan::Observation {
                            path: self.root.join("fresh"),
                            kind: EntryKind::File,
                            object: None,
                            links: Some(1),
                            bytes: ByteSizes {
                                apparent: Bytes::Known(1),
                                allocated: Bytes::Known(1),
                            },
                            observed_at: std::time::SystemTime::now(),
                            modified_at: None,
                            created_at: None,
                        },
                    }
                    .into_provisional_indexed(),
                ]))
            }
            fn lookup(&self, _: u64) -> io::Result<crate::scan::Observation> {
                unreachable!()
            }
            fn take_directory_updates(&mut self, _: usize) -> io::Result<Vec<DirectoryProgress>> {
                Ok(Vec::new())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index.clone(), Arc::new(NoRoots)).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let supervisor = DirectSupervisor::start(api.clone(), root.clone(), {
            let root = root.clone();
            let calls = calls.clone();
            move || {
                let root = root.clone();
                let calls = calls.clone();
                api::direct_mft::spawn_direct_worker(2, move |requests| {
                    api::direct_mft::serve_direct_requests(
                        &mut FreshSource {
                            root,
                            calls,
                            sent: false,
                        },
                        requests,
                    );
                    Ok(())
                })
            }
        });
        let mut status = supervisor.subscribe();
        let first = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DirectSupervisorStatus::Ready { instance } =
                    status.borrow_and_update().clone()
                {
                    break instance;
                }
                status.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let client = api::Client::in_process(api);
        let ticket = client.restart_direct_mft(&root, &first).await.unwrap();
        let second = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let result = client.direct_mft_restart_status(&ticket).await.unwrap();
                assert_eq!(result.root, root);
                assert_eq!(result.previous, first);
                match result.state {
                    DirectRestartState::Ready { instance } => break instance,
                    DirectRestartState::Failed { message } => panic!("restart failed: {message}"),
                    DirectRestartState::Pending => {
                        tokio::time::sleep(Duration::from_millis(10)).await
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_ne!(first, second);
        assert!(client.restart_direct_mft(&root, &first).await.is_err());
        assert!(
            client
                .direct_mft_restart_status(&api::direct_mft::DirectRestartTicket {
                    id: "0".repeat(32),
                })
                .await
                .is_err()
        );
        client.verify_direct_mft_root(&root, &second).await.unwrap();
        // An unrelated client cannot start the scan before the requester has
        // obtained its first receiver, and the reservation is single-use.
        assert!(client.subscribe_direct_mft(&root, &second).await.is_err());
        assert_eq!(calls.load(Ordering::Acquire), 0);
        let mut stream = client
            .subscribe_restarted_direct_mft(&root, &second, &ticket)
            .await
            .unwrap();
        let api::direct_live::DirectLiveEvent::Batch {
            sequence, entries, ..
        } = stream.recv().await.unwrap()
        else {
            panic!("first fresh observation missing")
        };
        assert_eq!(sequence, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].entry.path, root.join("fresh"));
        assert!(matches!(
            stream.recv().await.unwrap(),
            api::direct_live::DirectLiveEvent::Finished { sequence: 1 }
        ));
        assert!(
            client
                .subscribe_restarted_direct_mft(&root, &second, &ticket)
                .await
                .is_err()
        );
        assert!(index.read().unwrap().roots().unwrap().is_empty());
        supervisor.shutdown().await;
    }

    #[test]
    fn stale_owner_cannot_remove_or_replace_a_new_generation() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
        let api = Api::new(index, Arc::new(NoRoots)).unwrap();
        let (first, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        let first_id = api.attach_direct(root.clone(), first.clone()).unwrap();
        let (second, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        let second_id = api
            .replace_direct(&root, &first_id, second.clone())
            .unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(first.startup_status().phase, DirectStartupPhase::Stopped);
        assert!(!api.detach_direct_instance(&root, &first_id).unwrap());
        let (third, _requests) = api::direct_mft::direct_request_channel(1).unwrap();
        assert_eq!(
            api.replace_direct(&root, &first_id, third)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(second.startup_status().phase, DirectStartupPhase::Ready);
        assert!(api.detach_direct_instance(&root, &second_id).unwrap());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn failed_observed_candidate_is_joined_before_fallback() {
        let temp = tempfile::tempdir().unwrap();
        assert!(matches!(DirectCandidate::observed(
            temp.path().join("missing"),
            16,
            1,
            100,
            Duration::from_millis(10),
        ), Err(error) if error.kind() == io::ErrorKind::NotFound));
        for kind in [io::ErrorKind::Other, io::ErrorKind::StorageFull] {
            let (sender, worker) = api::direct_mft::spawn_direct_worker(1, move |_| {
                Err(io::Error::new(kind, "injected startup failure"))
            })
            .unwrap();
            while !worker.is_finished() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let mut candidate = DirectCandidate {
                root: temp.path().to_owned(),
                settings: None,
                sender: Some(sender),
                worker: Some(worker),
                failure: None,
            };
            let state = candidate.wait_for(Duration::from_secs(3)).await;
            assert!(
                matches!(state, DirectCandidateState::Failed { message } if message.contains("injected startup failure"))
            );
            assert!(candidate.worker.is_none());
            assert!(candidate.take_ready().is_none());
            assert!(matches!(
                candidate.state(),
                DirectCandidateState::Failed { .. }
            ));
        }
    }

    #[test]
    fn ready_candidate_transfers_ownership_without_stopping_worker() {
        let valid = Arc::new(AtomicBool::new(true));
        let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
            api::direct_mft::serve_direct_requests(
                &mut Fake {
                    generation: 0,
                    first_valid: valid,
                },
                requests,
            );
            Ok(())
        })
        .unwrap();
        let mut candidate = DirectCandidate {
            root: std::env::temp_dir(),
            settings: None,
            sender: Some(sender),
            worker: Some(worker),
            failure: None,
        };
        assert_eq!(candidate.state(), DirectCandidateState::Ready);
        let (sender, worker) = candidate.take_ready().unwrap();
        drop(candidate);
        assert_eq!(sender.startup_status().phase, DirectStartupPhase::Ready);
        sender.shutdown();
        worker.join().unwrap().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unsupported_filesystem_does_not_open_a_recursive_mft_watcher() {
        let temp = tempfile::tempdir().unwrap();
        let mut candidate = DirectCandidate::observed(
            temp.path().to_owned(),
            16,
            1,
            100,
            Duration::from_millis(10),
        )
        .unwrap();
        let sender = candidate.sender().unwrap();
        let state = candidate.wait_for(Duration::from_secs(3)).await;
        assert!(
            matches!(state, DirectCandidateState::Failed { .. }),
            "test requires a non-NTFS temp directory"
        );
        assert!(sender.continuous_hints().unwrap().is_none());
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn observed_or_fenced_candidate_is_adopted_under_its_own_root() {
        for continuity in [
            api::direct_mft::DirectContinuity::Observed,
            api::direct_mft::DirectContinuity::Fenced,
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("root");
            std::fs::create_dir(&root).unwrap();
            let index = crate::index::Index::open(temp.path().join("index.sqlite")).unwrap();
            let api = Api::new(index, Arc::new(NoRoots)).unwrap();
            let valid = Arc::new(AtomicBool::new(true));
            let (sender, worker) = api::direct_mft::spawn_direct_worker(2, move |requests| {
                api::direct_mft::serve_direct_requests(
                    &mut Fake {
                        generation: 0,
                        first_valid: valid,
                    },
                    requests,
                );
                Ok(())
            })
            .unwrap();
            match continuity {
                api::direct_mft::DirectContinuity::Observed => sender.mark_test_observed(),
                api::direct_mft::DirectContinuity::Fenced => sender.mark_test_fenced(),
                api::direct_mft::DirectContinuity::Unknown => unreachable!(),
            }
            let continuous =
                Arc::new(super::super::direct_changes::ContinuousHints::open(&root).unwrap());
            let signal = continuous.signal();
            sender.set_test_continuous_hints(continuous);
            let baseline = signal.generation().unwrap();
            let mut candidate = DirectCandidate {
                root: root.clone(),
                settings: Some(ObservedSettings {
                    max_directories: 16,
                    stream_capacity: 1,
                    startup_entries_per_window: 100,
                    startup_window: Duration::from_millis(10),
                    estimate_initial_rate: false,
                    #[cfg(windows)]
                    selection: None,
                }),
                sender: Some(sender.clone()),
                worker: Some(worker),
                failure: None,
            };
            let instance = api.attach_direct(root.clone(), sender.clone()).unwrap();
            let supervisor = candidate
                .supervise_registered(api.clone(), instance.clone())
                .unwrap();
            drop(candidate);
            let mut status = supervisor.subscribe();
            tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if matches!(
                        *status.borrow_and_update(),
                        DirectSupervisorStatus::Ready { .. }
                    ) {
                        break;
                    }
                    status.changed().await.unwrap();
                }
            })
            .await
            .unwrap();
            let roots = api::Client::in_process(api.clone())
                .direct_mft_roots()
                .await
                .unwrap();
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].root, root);
            assert_eq!(roots[0].instance, instance);
            assert_eq!(roots[0].startup.continuity, continuity);
            assert_eq!(sender.startup_status().phase, DirectStartupPhase::Ready);
            std::fs::write(root.join("after-adoption"), b"change").unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while signal.generation().unwrap() == baseline {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            supervisor.shutdown().await;
            assert_eq!(sender.startup_status().phase, DirectStartupPhase::Stopped);
        }
    }
}
