use clap_builder::{Arg, ArgMatches, Command, builder::PathBufValueParser};
use std::{env, fs, path::PathBuf, sync::Arc};
use zdirstat::{
    api::{self, Api, WriterLease, bridge::IndexerControl},
    daemon::{RefreshHandle, Runtime, Settings},
    index::Index,
    tui::FrameError,
};

/// Keep direct-source discovery tied to the indexer's configured roots while
/// retaining the existing walk indexer's refresh admission and completion.
struct IndexerBridgeControl {
    roots: Vec<PathBuf>,
    walk: RefreshHandle,
    api: Api,
}

impl IndexerControl for IndexerBridgeControl {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn refresh(&self, root: &std::path::Path) -> api::RefreshReply {
        if !self.roots.iter().any(|configured| configured == root) {
            return api::RefreshReply::Busy;
        }
        IndexerControl::refresh(&self.walk, root)
    }

    fn force(&self, root: &std::path::Path, completion: api::ReconcileCompletion) -> Option<u64> {
        if !self.roots.iter().any(|configured| configured == root) {
            return None;
        }
        IndexerControl::force(&self.walk, root, completion)
    }

    fn direct_source(&self, root: &std::path::Path) -> Option<api::bridge::DirectSource> {
        self.roots
            .iter()
            .any(|configured| configured == root)
            .then(|| self.api.bridge_direct_source(root))
            .flatten()
    }

    fn direct_roots(&self) -> Vec<api::bridge::DirectAnnouncement> {
        self.api
            .bridge_direct_roots()
            .unwrap_or_default()
            .into_iter()
            .filter(|source| self.roots.contains(&source.root))
            .collect()
    }

    fn restart_direct(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> std::io::Result<tokio::sync::oneshot::Receiver<std::io::Result<String>>> {
        if !self.roots.iter().any(|configured| configured == root) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "direct root unavailable",
            ));
        }
        self.api.bridge_restart_direct(root, instance)
    }
}

async fn forward_direct_progress(
    mut updates: tokio::sync::watch::Receiver<
        std::collections::BTreeMap<PathBuf, Arc<api::Progress>>,
    >,
    output: tokio::sync::watch::Sender<Option<api::Progress>>,
) {
    while updates.changed().await.is_ok() {
        let current: Vec<_> = updates
            .borrow_and_update()
            .values()
            .map(|progress| (**progress).clone())
            .collect();
        for progress in current {
            output.send_replace(Some(progress));
        }
    }
}

pub fn command() -> Command {
    Command::new("index")
        .arg(crate::ntfs_flag(true))
        .about("Run the filesystem indexer without the API server")
        .arg(
            Arg::new("root")
                .long("root")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .help(
                    "Directory to index [default: filesystem root when elevated, otherwise home]",
                ),
        )
        .arg(
            Arg::new("data-dir")
                .long("data-dir")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .help("Directory containing index.sqlite3"),
        )
        .arg(
            Arg::new("index-file")
                .long("index-file")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .help("Index database to write"),
        )
}

pub fn default_root() -> Result<PathBuf, FrameError> {
    if crate::local_input::is_elevated()? {
        #[cfg(windows)]
        {
            return Ok(PathBuf::from(r"C:\"));
        }
        #[cfg(not(windows))]
        {
            return Ok(PathBuf::from("/"));
        }
    }
    env::home_dir().ok_or_else(|| "cannot resolve the current user's home; supply --root".into())
}

pub fn default_data_dir() -> Result<PathBuf, FrameError> {
    let elevated = crate::local_input::is_elevated()?;
    #[cfg(windows)]
    if elevated {
        return Ok(
            PathBuf::from(env::var_os("WINDIR").ok_or("WINDIR is unavailable")?)
                .join(r"System32\config\systemprofile\AppData\Local\zdirstat"),
        );
    }
    #[cfg(target_os = "macos")]
    if elevated {
        return Ok(PathBuf::from(
            "/Library/Application Support/zdirstat/system/zdirstat/state",
        ));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if elevated {
        return Ok(PathBuf::from("/var/lib/zdirstat/zdirstat"));
    }
    #[cfg(windows)]
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("LOCALAPPDATA is unavailable")?
        .join("zdirstat/service/user/zdirstat/state");
    #[cfg(target_os = "macos")]
    let base = env::home_dir()
        .ok_or("home is unavailable")?
        .join("Library/Application Support/zdirstat/zdirstat/state");
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| env::home_dir().unwrap_or_default().join(".local/state"))
        .join("zdirstat/zdirstat");
    Ok(base)
}

pub fn run(matches: &ArgMatches) -> Result<(), FrameError> {
    let requested = matches
        .get_one::<PathBuf>("root")
        .cloned()
        .map_or_else(default_root, Ok)?;
    let root = crate::local_input::resolve_directory(&requested)?;
    let data = matches
        .get_one::<PathBuf>("data-dir")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?
        .map_or_else(default_data_dir, Ok)?;
    fs::create_dir_all(&data)?;
    let data = dunce::canonicalize(data)?;
    let requested_database = matches
        .get_one::<PathBuf>("index-file")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?
        .unwrap_or_else(|| data.join("index.sqlite3"));
    let (lease, database) = WriterLease::acquire_for_index(&data, &requested_database)?;
    let lease = Arc::new(lease);
    let index = Index::open(&database)?;
    let roots = vec![root.clone()];
    let requested_mft = matches
        .get_one::<String>("scan-method")
        .is_some_and(|value| value == "mft");
    let configured = RefreshHandle::new(roots.clone())?.roots();
    let internal_paths = if requested_mft {
        match zdirstat::daemon::ServiceInternalPaths::register(
            &data,
            &crate::process_log::directory(),
            &database,
            &configured,
        ) {
            Ok(paths) => paths,
            Err(error) => {
                eprintln!("direct MFT unavailable: cannot protect indexer paths: {error}");
                None
            }
        }
    } else {
        None
    };
    let classify = requested_mft
        && internal_paths.is_some()
        && cfg!(any(windows, target_os = "linux", target_os = "macos"));
    let mut candidates = Vec::new();
    let mut walk_roots = Vec::new();
    let read = index.read()?;
    let indexed_roots = read.roots()?;
    for configured_root in &configured {
        match classify
            .then(|| {
                crate::daemon_cli::direct_candidate(configured_root, &indexed_roots, &configured)
            })
            .flatten()
        {
            Some(legacy) => {
                let legacy = legacy
                    .map(|path| read.root_revision(&path).map(|revision| (path, revision)))
                    .transpose()?;
                candidates.push((configured_root.clone(), legacy));
            }
            None => walk_roots.push(configured_root.clone()),
        }
    }
    drop(read);
    let settings = Settings {
        roots: roots.clone(),
        ntfs_mft: false,
        resumable_initial_walk: true,
        state_directory: Some(data.clone()),
        index_file: Some(database.clone()),
        ..Settings::default()
    };
    let rate = settings.observations_per_second.get() as usize;
    let handle = RefreshHandle::new(walk_roots)?;
    let refresh: Arc<dyn api::Refresh> = if classify {
        Arc::new(crate::daemon_cli::ClassifiedRefresh {
            roots: configured.clone(),
            walk: crate::daemon_cli::ManagedRefresh(handle.clone()),
        })
    } else {
        Arc::new(crate::daemon_cli::ManagedRefresh(handle.clone()))
    };
    let direct_api = Api::new(index.clone(), refresh)?;
    let control = IndexerBridgeControl {
        roots: configured,
        walk: handle.clone(),
        api: direct_api.clone(),
    };
    crate::api_cli::runtime()?.block_on(async {
        let (previews, receiver) = zdirstat::api::bridge::PreviewPublisher::channel();
        let (progress, progress_receiver) = tokio::sync::watch::channel(None);
        let direct_progress = tokio::spawn(forward_direct_progress(
            direct_api.subscribe_progress(),
            progress.clone(),
        ));
        let bridge = zdirstat::api::bridge::endpoint::listen_with_progress(
            &database,
            lease,
            Arc::new(control),
            receiver,
            Some(progress_receiver),
        )?;
        let commit_api = direct_api.clone();
        let progress_api = direct_api.clone();
        let indexer = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle.clone(),
            move |revisions| Ok(commit_api.publish_revisions(revisions)?),
            move |status| {
                let phase = if status.committing {
                    zdirstat::api::RefreshPhase::Committing
                } else if status.active {
                    zdirstat::api::RefreshPhase::Scanning
                } else if status.error.is_some() {
                    zdirstat::api::RefreshPhase::Failed
                } else {
                    zdirstat::api::RefreshPhase::Complete
                };
                progress_api.progress(zdirstat::api::Progress {
                    root: status.root,
                    phase,
                    observed: status.observed,
                    issues: status.issues,
                    message: status.error,
                    loading: status.loading,
                });
            },
            move |preview| {
                previews.publish(preview);
            },
        )?;
        let (classification_stop, stopped) = tokio::sync::watch::channel(false);
        let mut classifications = Vec::new();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        for (root, legacy) in candidates {
            classifications.push(tokio::spawn(crate::daemon_cli::classify_managed_root(
                root,
                legacy,
                direct_api.clone(),
                handle.clone(),
                rate,
                false,
                stopped.clone(),
            )));
        }
        eprintln!(
            "zdirstat indexing {root:?}; database {}",
            database.display()
        );
        let mut interrupt = crate::api_cli::interrupt_signal()?;
        interrupt.wait().await;
        classification_stop.send_replace(true);
        for mut task in classifications {
            if tokio::time::timeout(std::time::Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                task.abort();
            }
        }
        direct_progress.abort();
        let _ = direct_progress.await;
        drop(indexer);
        drop(bridge);
        drop(internal_paths);
        Ok::<(), std::io::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_progress_reaches_the_bridge_and_completes() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let walk = RefreshHandle::new(vec![root.clone()]).unwrap();
        let api = Api::new(
            Index::open(root.join("index.sqlite")).unwrap(),
            Arc::new(crate::daemon_cli::ManagedRefresh(walk)),
        )
        .unwrap();
        let (output, mut received) = tokio::sync::watch::channel(None);
        let forward = tokio::spawn(forward_direct_progress(api.subscribe_progress(), output));
        for phase in [api::RefreshPhase::Scanning, api::RefreshPhase::Complete] {
            api.progress(api::Progress {
                root: root.clone(),
                phase,
                observed: 7,
                issues: 0,
                message: None,
                loading: None,
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), received.changed())
                .await
                .unwrap()
                .unwrap();
            let current = received.borrow_and_update().clone().unwrap();
            assert_eq!(current.root, root);
            assert_eq!(current.phase, phase);
            assert_eq!(current.observed, 7);
        }
        forward.abort();
        let _ = forward.await;
    }

    #[test]
    fn bridge_only_exposes_direct_sources_for_configured_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let other = root.join("other");
        let walk = RefreshHandle::new(vec![root.clone()]).unwrap();
        let index = Index::open(root.join("index.sqlite")).unwrap();
        let api = Api::new(
            index,
            Arc::new(crate::daemon_cli::ManagedRefresh(walk.clone())),
        )
        .unwrap();
        let (sender, _receiver) = api::direct_mft::direct_request_channel(2).unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let (other_sender, _other_receiver) = api::direct_mft::direct_request_channel(2).unwrap();
        api.attach_direct(other.clone(), other_sender).unwrap();
        let control = IndexerBridgeControl {
            roots: vec![root.clone()],
            walk,
            api: api.clone(),
        };
        assert_eq!(control.direct_roots().len(), 1);
        assert_eq!(control.direct_source(&root).unwrap().instance, instance);
        assert!(control.direct_source(&other).is_none());
        assert!(matches!(control.refresh(&other), api::RefreshReply::Busy));
        assert!(api.detach_direct_instance(&root, &instance).unwrap());
        assert!(control.direct_source(&root).is_none());
        assert!(control.direct_roots().is_empty());
    }
}
