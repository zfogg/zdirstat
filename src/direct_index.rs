use clap_builder::ArgMatches;
use std::path::{Path, PathBuf};
use zdirstat::{snapshot::Snapshot, tui::FrameError};

pub fn selected_path(matches: &ArgMatches) -> Result<Option<PathBuf>, FrameError> {
    let Some(path) = matches.get_one::<PathBuf>("direct-index") else {
        return Ok(None);
    };
    if path.as_os_str().is_empty() {
        Ok(Some(
            crate::index_cli::default_data_dir()?.join("index.sqlite3"),
        ))
    } else {
        Ok(Some(crate::local_input::expand_home(path)?))
    }
}

pub fn open(database: &Path, requested: &Path) -> Result<Snapshot, FrameError> {
    use zdirstat::loading::SnapshotSource;
    let requested = crate::local_input::expand_home(requested)?;
    let mut source = zdirstat::index::source::LocalIndexSource {
        database: database.to_owned(),
        requested,
    };
    let progress =
        zdirstat::loading::LoadingTracker::new(zdirstat::loading::LoadingKind::LocalIndex);
    source.load(&progress, &mut |_| std::ops::ControlFlow::Continue(()))
}
