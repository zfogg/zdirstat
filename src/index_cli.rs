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
        if !self.roots.iter().any(|configured| {
            let configured = dunce::simplified(configured);
            let root = dunce::simplified(root);
            configured == root
                || root.strip_prefix(configured).is_ok_and(|relative| {
                    relative.components().next().is_some()
                        && relative
                            .components()
                            .all(|part| matches!(part, std::path::Component::Normal(_)))
                })
        }) {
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

    fn reconcile(
        &self,
        root: &std::path::Path,
        path: Option<&std::path::Path>,
        completion: api::ReconcileCompletion,
    ) -> bool {
        self.roots.iter().any(|configured| configured == root)
            && IndexerControl::reconcile(&self.walk, root, path, completion)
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

    fn direct_feed(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> std::io::Result<Option<api::bridge::DirectFeed>> {
        if !self.roots.iter().any(|configured| configured == root) {
            return Ok(None);
        }
        self.api.bridge_direct_feed(root, instance)
    }

    fn shared_direct_feed(&self) -> bool {
        true
    }

    fn reserve_direct_restart(
        &self,
        root: &std::path::Path,
        instance: &str,
    ) -> std::io::Result<Option<api::BridgeDirectReservation>> {
        if !self.roots.iter().any(|configured| configured == root) {
            return Ok(None);
        }
        self.api.reserve_bridge_direct(root, instance).map(Some)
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

pub fn command() -> Command {
    Command::new("index")
        .arg(crate::ntfs_flag(true))
        .arg(crate::daemon_cli::database_size_max_arg())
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

#[cfg(all(unix, not(target_os = "macos")))]
fn user_state_dir(
    state: Option<std::ffi::OsString>,
    home: Option<PathBuf>,
) -> Result<PathBuf, FrameError> {
    let base = state
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            home.filter(|path| path.is_absolute())
                .map(|path| path.join(".local/state"))
        })
        .ok_or("cannot resolve an absolute user state directory; supply --data-dir")?;
    Ok(base.join("zdirstat/zdirstat"))
}

/// Prefer the requested user-profile location while preserving older indexes.
pub fn windows_user_data_dir(local_app_data: &std::path::Path) -> std::io::Result<PathBuf> {
    let current = local_app_data.join("zdirstat");
    let nested = current.join("service/user/zdirstat/state");
    let legacy = local_app_data.join("zdirstat-service/zdirstat/state");
    for directory in [&nested, &current, &legacy] {
        let database = directory.join("index.sqlite3");
        match fs::metadata(&database) {
            Ok(metadata) if metadata.is_file() => return Ok(directory.clone()),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("index path is not a regular file: {}", database.display()),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    for directory in [&nested, &legacy] {
        match fs::metadata(directory) {
            Ok(metadata) if metadata.is_dir() => return Ok(directory.clone()),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "index state path is not a directory: {}",
                        directory.display()
                    ),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(current)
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
    let base = windows_user_data_dir(
        &env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or("LOCALAPPDATA is unavailable")?,
    )?;
    #[cfg(target_os = "macos")]
    let base = env::home_dir()
        .ok_or("home is unavailable")?
        .join("Library/Application Support/zdirstat/zdirstat/state");
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = user_state_dir(env::var_os("XDG_STATE_HOME"), env::home_dir())?;
    Ok(base)
}

/// Keep state beside an explicit database without excluding its whole parent.
pub fn data_dir_for_index(
    data: Option<PathBuf>,
    database: Option<&std::path::Path>,
) -> Result<PathBuf, FrameError> {
    if let Some(data) = data {
        return Ok(data);
    }
    if let Some(database) = database {
        return Ok(database
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."))
            .join(".zdirstat-state"));
    }
    default_data_dir()
}

pub fn run(matches: &ArgMatches) -> Result<(), FrameError> {
    let observation_rate = crate::daemon_cli::foreground_observation_rate()?;
    let database_size_max = crate::daemon_cli::foreground_database_size_max(
        matches.get_one::<u64>("database-size-max").copied(),
    )?;
    let requested = matches
        .get_one::<PathBuf>("root")
        .cloned()
        .map_or_else(default_root, Ok)?;
    let requested_mft = matches
        .get_one::<String>("scan-method")
        .is_some_and(|value| value == "mft");
    #[cfg(windows)]
    let selected = requested_mft
        .then(|| {
            crate::local_input::expand_home(&requested)
                .ok()
                .and_then(|path| {
                    zdirstat::api::direct::supervisor::SelectedDirectRoot::capture(&path).ok()
                })
        })
        .flatten();
    let root = crate::local_input::resolve_directory(&requested)?;
    crate::local_input::check_scan_root(&root)?;
    let data = matches
        .get_one::<PathBuf>("data-dir")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?;
    let selected_database = matches
        .get_one::<PathBuf>("index-file")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?;
    let data = data_dir_for_index(data, selected_database.as_deref())?;
    fs::create_dir_all(&data)?;
    let data = dunce::canonicalize(data)?;
    let requested_database = selected_database.unwrap_or_else(|| data.join("index.sqlite3"));
    let (lease, database) = WriterLease::acquire_for_index(&data, &requested_database)?;
    let lease = Arc::new(lease);
    let index = Index::open(&database)?;
    index.set_max_database_bytes(Some(database_size_max));
    index.check_database_size_limit()?;
    let roots = vec![root.clone()];
    let configured = RefreshHandle::new(roots.clone())?.roots();
    let internal_paths = Some(
        zdirstat::daemon::ServiceInternalPaths::register(
            &data,
            &crate::process_log::directory(),
            &database,
            &configured,
        )?
        .ok_or("index state or log directory contains a scan root; choose a separate --data-dir")?,
    );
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
                candidates.push((
                    configured_root.clone(),
                    legacy,
                    #[cfg(windows)]
                    selected.clone(),
                    #[cfg(not(windows))]
                    (),
                ));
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
        observations_per_second: observation_rate
            .unwrap_or(Settings::default().observations_per_second),
        ..Settings::default()
    };
    let rate = settings.observations_per_second.get() as usize;
    let reconcile_interval = settings.reconcile_interval;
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
        let progress_receiver = direct_api.subscribe_progress();
        let commit_api = direct_api.clone();
        let progress_api = direct_api.clone();
        let progress_previews = previews.clone();
        let indexer = Runtime::start_revisions_with_preview(
            index,
            settings,
            handle.clone(),
            move |revisions| Ok(commit_api.publish_revisions(revisions)?),
            move |status| {
                if !status.active {
                    progress_previews.finish_root(&status.root);
                }
                progress_api.progress(status.into());
            },
            move |preview| {
                previews.publish(preview);
            },
        )?;
        indexer.wait_for_initial_watch_setup().await?;
        let bridge = zdirstat::api::bridge::endpoint::listen_with_progress(
            &database,
            lease,
            Arc::new(control),
            receiver,
            Some(progress_receiver),
        )?;
        let (classification_stop, stopped) = tokio::sync::watch::channel(false);
        let mut classifications = Vec::new();
        #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
        for candidate in candidates {
            #[cfg(windows)]
            let (root, legacy, selected) = candidate;
            #[cfg(not(windows))]
            let (root, legacy, ()) = candidate;
            let token = direct_api.begin_managed_classification(&root)?;
            classifications.push(tokio::spawn(crate::daemon_cli::classify_managed_root(
                root,
                token,
                #[cfg(windows)]
                selected,
                legacy,
                direct_api.clone(),
                handle.clone(),
                rate,
                true,
                false,
                true,
                reconcile_interval,
                stopped.clone(),
            )));
        }
        crate::process_log::diagnostic(format_args!(
            "zdirstat indexing {root:?}; database {}",
            database.display()
        ));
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

    #[test]
    fn windows_user_data_preserves_existing_indexes_and_defaults_to_profile() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let current = base.join("zdirstat");
        let nested = current.join("service/user/zdirstat/state");
        let legacy = base.join("zdirstat-service/zdirstat/state");
        assert_eq!(windows_user_data_dir(base).unwrap(), current);
        fs::create_dir_all(&legacy).unwrap();
        assert_eq!(windows_user_data_dir(base).unwrap(), legacy);
        for directory in [&legacy, &current, &nested] {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("index.sqlite3"), b"existing").unwrap();
            assert_eq!(windows_user_data_dir(base).unwrap(), *directory);
        }
        fs::remove_file(nested.join("index.sqlite3")).unwrap();
        fs::create_dir(nested.join("index.sqlite3")).unwrap();
        assert_eq!(
            windows_user_data_dir(base).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn explicit_data_directory_overrides_database_sidecar() {
        let database = PathBuf::from("custom").join("index.sqlite3");
        assert_eq!(
            data_dir_for_index(None, Some(&database)).unwrap(),
            PathBuf::from("custom").join(".zdirstat-state")
        );
        assert_eq!(
            data_dir_for_index(Some(PathBuf::from("state")), Some(&database)).unwrap(),
            PathBuf::from("state")
        );
        assert_eq!(
            data_dir_for_index(None, Some(std::path::Path::new("index.sqlite3"))).unwrap(),
            PathBuf::from(".").join(".zdirstat-state")
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn user_state_directory_requires_an_absolute_base() {
        assert_eq!(
            user_state_dir(Some("/custom/state".into()), None).unwrap(),
            PathBuf::from("/custom/state/zdirstat/zdirstat")
        );
        assert_eq!(
            user_state_dir(Some("relative".into()), Some(PathBuf::from("/home/user"))).unwrap(),
            PathBuf::from("/home/user/.local/state/zdirstat/zdirstat")
        );
        assert!(
            user_state_dir(
                Some("relative".into()),
                Some(PathBuf::from("also-relative"))
            )
            .is_err()
        );
        assert!(user_state_dir(None, None).is_err());
    }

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
        let mut received = api.subscribe_progress();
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
            let current = received.borrow_and_update().get(&root).unwrap().clone();
            assert_eq!(current.root, root);
            assert_eq!(current.phase, phase);
            assert_eq!(current.observed, 7);
        }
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
        let (sender, _receiver) = api::direct::mft::direct_request_channel(2).unwrap();
        let instance = api.attach_direct(root.clone(), sender).unwrap();
        let (other_sender, _other_receiver) = api::direct::mft::direct_request_channel(2).unwrap();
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
