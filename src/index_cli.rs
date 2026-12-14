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
    if matches
        .get_one::<String>("scan-method")
        .is_some_and(|value| value == "mft")
    {
        eprintln!("standalone direct MFT indexing is unavailable; using filesystem walk");
    }
    let settings = Settings {
        roots: roots.clone(),
        ntfs_mft: false,
        state_directory: Some(data.clone()),
        index_file: Some(database.clone()),
        ..Settings::default()
    };
    let handle = RefreshHandle::new(roots)?;
    let direct_api = Api::new(
        index.clone(),
        Arc::new(crate::daemon_cli::ManagedRefresh(handle.clone())),
    )?;
    let control = IndexerBridgeControl {
        roots: handle.roots(),
        walk: handle.clone(),
        api: direct_api,
    };
    crate::api_cli::runtime()?.block_on(async {
        let (previews, receiver) = zdirstat::api::bridge::PreviewPublisher::channel();
        let (progress, progress_receiver) = tokio::sync::watch::channel(None);
        let bridge = zdirstat::api::bridge::endpoint::listen_with_progress(
            &database,
            lease,
            Arc::new(control),
            receiver,
            Some(progress_receiver),
        )?;
        let indexer = Runtime::start_with_preview(
            index,
            settings,
            handle,
            |_| Ok(()),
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
                progress.send_replace(Some(zdirstat::api::Progress {
                    root: status.root,
                    phase,
                    observed: status.observed,
                    issues: status.issues,
                    message: status.error,
                }));
            },
            move |preview| {
                previews.publish(preview);
            },
        )?;
        eprintln!(
            "zdirstat indexing {root:?}; database {}",
            database.display()
        );
        let mut interrupt = crate::api_cli::interrupt_signal()?;
        interrupt.wait().await;
        drop(indexer);
        drop(bridge);
        Ok::<(), std::io::Error>(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
