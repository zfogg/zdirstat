//! Restart a direct-MFT worker without reusing its process-local identities.
use std::{io, path::PathBuf, thread::JoinHandle, time::Duration};
use tokio::sync::watch;

use super::{
    Api,
    direct_mft::{DirectRequestSender, DirectStartupPhase},
};

type Worker = (DirectRequestSender, JoinHandle<io::Result<()>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DirectSupervisorStatus {
    Starting,
    Ready { instance: String },
    Recovering { message: String },
    Stopped,
}

/// Owns a single root registration and its workers. A replacement gets a new
/// instance ID; the prior worker is stopped and joined before another starts.
pub struct DirectSupervisor {
    stop: watch::Sender<bool>,
    status: watch::Receiver<DirectSupervisorStatus>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl DirectSupervisor {
    pub fn start<F>(api: Api, root: PathBuf, factory: F) -> Self
    where
        F: Fn() -> io::Result<Worker> + Send + Sync + 'static,
    {
        let (stop, stopped) = watch::channel(false);
        let (updates, status) = watch::channel(DirectSupervisorStatus::Starting);
        let task = tokio::spawn(run(api, root, factory, stopped, updates));
        Self {
            stop,
            status,
            task: Some(task),
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<DirectSupervisorStatus> {
        self.status.clone()
    }

    pub async fn shutdown(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for DirectSupervisor {
    fn drop(&mut self) {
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

async fn run<F>(
    api: Api,
    root: PathBuf,
    factory: F,
    mut stop: watch::Receiver<bool>,
    status: watch::Sender<DirectSupervisorStatus>,
) where
    F: Fn() -> io::Result<Worker> + Send + Sync + 'static,
{
    let mut instance: Option<String> = None;
    let mut backoff = Duration::from_millis(250);
    while !*stop.borrow() {
        let (sender, worker) = match factory() {
            Ok(worker) => worker,
            Err(error) => {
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
        let registration = match &instance {
            None => api.attach_direct(root.clone(), sender.clone()),
            Some(previous) => api.replace_direct(&root, previous, sender.clone()),
        };
        let current = match registration {
            Ok(current) => current,
            Err(error) => {
                sender.shutdown();
                status.send_replace(DirectSupervisorStatus::Recovering {
                    message: error.to_string(),
                });
                // Another owner or an explicit removal wins. Never overwrite it.
                break;
            }
        };
        instance = Some(current.clone());
        status.send_replace(DirectSupervisorStatus::Starting);
        let started = tokio::time::Instant::now();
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
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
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
            if !pause(&mut stop, Duration::from_millis(500)).await {
                break;
            }
        }
        sender.shutdown();
        // Do not overlap two workers for the same root. Stop remains
        // responsive if a native operation has not returned yet.
        while !worker.is_finished() && !*stop.borrow() {
            if !pause(&mut stop, Duration::from_millis(25)).await {
                break;
            }
        }
        if worker.is_finished() {
            let _ = worker.join();
        }
        if *stop.borrow() {
            break;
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
    status.send_replace(DirectSupervisorStatus::Stopped);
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
    impl DirectQuery for Fake {
        fn verify(&self) -> io::Result<()> {
            if self.generation == 0 && !self.first_valid.load(Ordering::Acquire) {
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
}
