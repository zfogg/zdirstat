use clap_builder::{Arg, ArgMatches, Command, builder::PathBufValueParser};
use std::{env, fs, path::PathBuf};
use zdirstat::{
    api::WriterLease,
    daemon::{RefreshHandle, Runtime, Settings},
    index::Index,
    tui::FrameError,
};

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
        return Ok(PathBuf::from(
            env::var_os("PROGRAMDATA").unwrap_or_else(|| r"C:\ProgramData".into()),
        )
        .join("zdirstat/service/zdirstat/state"));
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
    #[cfg(windows)]
    if crate::local_input::is_elevated()? && !matches.contains_id("data-dir") {
        let root = data
            .ancestors()
            .nth(3)
            .ok_or("system state path has no application root")?;
        zdirstat::daemon::service::validate_privileged_directory(root)?;
    }
    fs::create_dir_all(&data)?;
    let data = dunce::canonicalize(data)?;
    let requested_database = matches
        .get_one::<PathBuf>("index-file")
        .map(|path| crate::local_input::expand_home(path))
        .transpose()?
        .unwrap_or_else(|| data.join("index.sqlite3"));
    let (_lease, database) = WriterLease::acquire_for_index(&data, &requested_database)?;
    let index = Index::open(&database)?;
    let roots = vec![root.clone()];
    let settings = Settings {
        roots: roots.clone(),
        ntfs_mft: matches
            .get_one::<String>("scan-method")
            .is_some_and(|value| value == "mft"),
        state_directory: Some(data.clone()),
        index_file: Some(database.clone()),
        ..Settings::default()
    };
    let handle = RefreshHandle::new(roots)?;
    let runtime = Runtime::start(index, settings, handle, |_| Ok(()), |_| {})?;
    eprintln!(
        "zdirstat indexing {root:?}; database {}",
        database.display()
    );
    crate::api_cli::runtime()?.block_on(async {
        let mut interrupt = crate::api_cli::interrupt_signal()?;
        interrupt.wait().await;
        Ok::<(), std::io::Error>(())
    })?;
    drop(runtime);
    Ok(())
}
