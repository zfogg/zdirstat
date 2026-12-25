use std::{
    ffi::OsString,
    io::{self, Write},
    num::NonZeroU16,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use clap_builder::{
    Arg, ArgAction, ArgMatches,
    builder::{OsStringValueParser, PathBufValueParser},
};
use serde_json::{Value, json};
use zdirstat::{
    map::{Glyphs, escape_label},
    palette::TerminalPalette,
    query::{self, Backend, Filters, Hit, Page, Query, View},
    snapshot::EntryKind,
    tui::{self, FrameError, Options},
};

use crate::config_cli;

/// Do not expose entries from an overlapping root that was not refreshed.
struct RefreshedRootBackend {
    inner: Box<dyn Backend>,
    root: PathBuf,
}

/// Fence the private fresh preview against the direct service generation.
struct FreshDirectBackend {
    inner: query::Preview,
    client: zdirstat::api::Client,
    runtime: tokio::runtime::Runtime,
    root: PathBuf,
    instance: String,
}

#[derive(Default)]
struct LiveDirectState {
    page: Option<zdirstat::api::FreshDirectPage>,
    error: Option<String>,
}

struct LiveDirectShared {
    state: Mutex<LiveDirectState>,
    ready: Condvar,
    generation: Arc<AtomicU64>,
    invalidation: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
    progress: query::LiveProgress,
}

struct LiveDirectBackend {
    client: zdirstat::api::Client,
    runtime: tokio::runtime::Runtime,
    shared: Arc<LiveDirectShared>,
}

fn retry_direct_stream(error: &zdirstat::api::Error) -> bool {
    matches!(
        error,
        zdirstat::api::Error::DirectResnapshot
            | zdirstat::api::Error::Disconnected
            | zdirstat::api::Error::Timeout
            | zdirstat::api::Error::Transport(_)
            | zdirstat::api::Error::Response {
                status: 409 | 429 | 503,
                ..
            }
    )
}

async fn follow_direct_search(
    client: &zdirstat::api::Client,
    root: &Path,
    shared: &LiveDirectShared,
) -> Result<(), zdirstat::api::Error> {
    let mut delay = Duration::from_millis(100);
    loop {
        if shared.cancelled.load(Ordering::Acquire) {
            return Err(zdirstat::api::Error::Cancelled);
        }
        let result = zdirstat::api::follow_fresh_direct_pages(
            client,
            root,
            shared.progress.tracker.as_ref(),
            &mut |page| {
                if let Ok(mut state) = shared.state.lock() {
                    if page.is_none() {
                        shared.invalidation.fetch_add(1, Ordering::Release);
                    }
                    shared.progress.active.store(
                        page.as_ref().is_some_and(|page| !page.finished),
                        Ordering::Release,
                    );
                    state.page = page;
                    shared.generation.fetch_add(1, Ordering::Release);
                    shared.ready.notify_all();
                    std::ops::ControlFlow::Continue(())
                } else {
                    std::ops::ControlFlow::Break(())
                }
            },
        )
        .await;
        match result {
            Err(error) if retry_direct_stream(&error) => {}
            result => return result,
        }
        shared.progress.tracker.reset();
        shared.progress.active.store(true, Ordering::Release);
        let deadline = tokio::time::Instant::now() + delay;
        while tokio::time::Instant::now() < deadline {
            if shared.cancelled.load(Ordering::Acquire) {
                return Err(zdirstat::api::Error::Cancelled);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        delay = (delay * 2).min(Duration::from_secs(2));
    }
}

impl LiveDirectBackend {
    fn start(client: zdirstat::api::Client, root: PathBuf) -> io::Result<Self> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(LiveDirectShared {
            state: Mutex::new(LiveDirectState::default()),
            ready: Condvar::new(),
            generation: Arc::new(AtomicU64::new(0)),
            invalidation: Arc::new(AtomicU64::new(0)),
            cancelled: cancelled.clone(),
            progress: query::LiveProgress {
                tracker: Arc::new(zdirstat::loading::LoadingTracker::with_cancellation(
                    zdirstat::loading::LoadingKind::RemoteIndex,
                    cancelled,
                )),
                active: Arc::new(AtomicBool::new(true)),
            },
        });
        let runtime = crate::api_cli::runtime()?;
        let worker_shared = shared.clone();
        let worker_client = client.clone();
        std::thread::Builder::new()
            .name("zdirstat-direct-search".into())
            .spawn(move || {
                let result = crate::api_cli::runtime().and_then(|runtime| {
                    runtime
                        .block_on(follow_direct_search(&worker_client, &root, &worker_shared))
                        .map_err(io::Error::other)
                });
                if let Ok(mut state) = worker_shared.state.lock() {
                    worker_shared
                        .progress
                        .active
                        .store(false, Ordering::Release);
                    state.page = None;
                    worker_shared.invalidation.fetch_add(1, Ordering::Release);
                    if !worker_shared.cancelled.load(Ordering::Acquire) {
                        state.error = Some(result.err().map_or_else(
                            || "direct refresh ended".into(),
                            |error| error.to_string(),
                        ));
                    }
                    worker_shared.generation.fetch_add(1, Ordering::Release);
                    worker_shared.ready.notify_all();
                }
            })?;
        Ok(Self {
            client,
            runtime,
            shared,
        })
    }

    fn publication(
        &self,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(zdirstat::api::FreshDirectPage, u64), query::Error> {
        let mut state = self
            .shared
            .state
            .lock()
            .map_err(|_| query::Error::Source("direct preview unavailable".into()))?;
        loop {
            if cancel() || self.shared.cancelled.load(Ordering::Acquire) {
                return Err(query::Error::Cancelled);
            }
            if let Some(error) = &state.error {
                return Err(query::Error::Source(error.clone().into()));
            }
            if let Some(page) = &state.page {
                return Ok((
                    page.clone(),
                    self.shared.invalidation.load(Ordering::Acquire),
                ));
            }
            state = self
                .shared
                .ready
                .wait_timeout(state, Duration::from_millis(50))
                .map_err(|_| query::Error::Source("direct preview unavailable".into()))?
                .0;
        }
    }

    fn verify(
        &self,
        page: &zdirstat::api::FreshDirectPage,
        generation: u64,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), query::Error> {
        if cancel() || self.shared.cancelled.load(Ordering::Acquire) {
            return Err(query::Error::Cancelled);
        }
        self.runtime
            .block_on(
                self.client
                    .verify_direct_mft_root(&page.root, &page.instance),
            )
            .map_err(|error| query::Error::Source(Box::new(error)))?;
        if self.shared.invalidation.load(Ordering::Acquire) != generation {
            return Err(query::Error::Restart);
        }
        Ok(())
    }
}

impl Drop for LiveDirectBackend {
    fn drop(&mut self) {
        self.shared.cancelled.store(true, Ordering::Release);
        self.shared.ready.notify_all();
    }
}

impl Backend for LiveDirectBackend {
    fn changes(&self) -> Option<Arc<AtomicU64>> {
        Some(self.shared.generation.clone())
    }

    fn invalidations(&self) -> Option<Arc<AtomicU64>> {
        Some(self.shared.invalidation.clone())
    }

    fn live_progress(&self) -> Option<query::LiveProgress> {
        Some(self.shared.progress.clone())
    }

    fn live_snapshot(
        &self,
        root: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(zdirstat::index::Revision, zdirstat::snapshot::Snapshot), query::Error> {
        let (page, epoch) = self.publication(cancel)?;
        if dunce::simplified(root) != dunce::simplified(&page.root) {
            return Err(query::Error::Unindexed(root.to_owned()));
        }
        self.verify(&page, epoch, cancel)?;
        let result = query::Preview(page.handle.clone()).live_snapshot(root, cancel)?;
        self.verify(&page, epoch, cancel)?;
        Ok(result)
    }

    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, query::Error> {
        let (page, generation) = self.publication(cancel)?;
        self.verify(&page, generation, cancel)?;
        let result = query::Preview(page.handle.clone()).page(query, limit, cursor, cancel)?;
        self.verify(&page, generation, cancel)?;
        Ok(result)
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: zdirstat::index::Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<zdirstat::snapshot::Snapshot, query::Error> {
        let (page, generation) = self.publication(cancel)?;
        self.verify(&page, generation, cancel)?;
        let result = query::Preview(page.handle.clone()).jump(hit, revision, cancel)?;
        self.verify(&page, generation, cancel)?;
        Ok(result)
    }
}

impl FreshDirectBackend {
    fn verify(&self, cancel: &dyn Fn() -> bool) -> Result<(), query::Error> {
        if cancel() {
            return Err(query::Error::Cancelled);
        }
        self.runtime
            .block_on(
                self.client
                    .verify_direct_mft_root(&self.root, &self.instance),
            )
            .map_err(|error| query::Error::Source(Box::new(error)))?;
        if cancel() {
            return Err(query::Error::Cancelled);
        }
        Ok(())
    }
}

impl Backend for FreshDirectBackend {
    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, query::Error> {
        self.verify(cancel)?;
        let result = self.inner.page(query, limit, cursor, cancel)?;
        self.verify(cancel)?;
        Ok(result)
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: zdirstat::index::Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<zdirstat::snapshot::Snapshot, query::Error> {
        self.verify(cancel)?;
        let result = self.inner.jump(hit, revision, cancel)?;
        self.verify(cancel)?;
        Ok(result)
    }
}

impl Backend for RefreshedRootBackend {
    fn changes(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        self.inner.changes()
    }

    fn invalidations(&self) -> Option<Arc<AtomicU64>> {
        self.inner.invalidations()
    }

    fn live_progress(&self) -> Option<query::LiveProgress> {
        self.inner.live_progress()
    }

    fn live_snapshot(
        &self,
        root: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(zdirstat::index::Revision, zdirstat::snapshot::Snapshot), query::Error> {
        if dunce::simplified(root) != dunce::simplified(&self.root) {
            return Err(query::Error::Unindexed(root.to_owned()));
        }
        self.inner.live_snapshot(root, cancel)
    }

    fn page(
        &self,
        query: &Query,
        limit: u32,
        cursor: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Page, query::Error> {
        let page = self.inner.page(query, limit, cursor, cancel)?;
        if page
            .hits
            .iter()
            .any(|hit| dunce::simplified(&hit.root) != dunce::simplified(&self.root))
        {
            return Err(query::Error::Source(
                "search selected an overlapping index root that was not refreshed".into(),
            ));
        }
        Ok(page)
    }

    fn jump(
        &self,
        hit: &Hit,
        revision: zdirstat::index::Revision,
        cancel: &dyn Fn() -> bool,
    ) -> Result<zdirstat::snapshot::Snapshot, query::Error> {
        if dunce::simplified(&hit.root) != dunce::simplified(&self.root) {
            return Err(query::Error::Source(
                "search selected an overlapping index root that was not refreshed".into(),
            ));
        }
        self.inner.jump(hit, revision, cancel)
    }
}

pub fn args() -> [Arg; 7] {
    [
        Arg::new("view")
            .long("view")
            .value_parser(["search", "locate", "list"])
            .conflicts_with_all([
                "volumes",
                "scan",
                "output-file",
                "format",
                "width",
                "height",
            ])
            .help("Query an explicitly selected indexed view"),
        Arg::new("index-file")
            .long("index-file")
            .value_name("DB")
            .value_parser(PathBufValueParser::new())
            .help("Read an existing local index database"),
        Arg::new("query")
            .long("query")
            .value_name("TEXT")
            .value_parser(OsStringValueParser::new())
            .requires("view")
            .allow_hyphen_values(true)
            .help("Search text, exact locate text or a glob"),
        Arg::new("filter")
            .long("filter")
            .value_name("KEY=VALUE")
            .action(ArgAction::Append)
            .requires("view")
            .help("Filter/sort the index (repeatable, e.g. type=file, sort=size)"),
        Arg::new("limit")
            .long("limit")
            .value_name("N")
            .requires("view")
            .value_parser(
                clap_builder::value_parser!(u32).range(1..=i64::from(query::MAX_PAGE_SIZE)),
            )
            .help("Number of rows per result page [default: 50]"),
        Arg::new("cursor")
            .long("cursor")
            .value_name("CURSOR")
            .requires("view")
            .conflicts_with("tui")
            .help("Continue a page of the same query at the same committed revision"),
        Arg::new("results")
            .long("results")
            .value_parser(["table", "json", "paths0"])
            .requires("view")
            .conflicts_with("tui")
            .help("Result format [default: table]"),
    ]
}

pub fn run(
    args: &ArgMatches,
    map_options: Options,
    palette: TerminalPalette,
    fps: NonZeroU16,
) -> Result<(), FrameError> {
    let view = match args.get_one::<String>("view").map(String::as_str) {
        Some("search") => View::Search,
        Some("locate") => View::Locate,
        _ => View::List,
    };
    let filter_text = args
        .get_many::<String>("filter")
        .into_iter()
        .flatten()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" ");
    let mut query = Query {
        view,
        text: args
            .get_one::<OsString>("query")
            .cloned()
            .unwrap_or_default(),
        scope: args
            .get_one::<PathBuf>("path")
            .map(|path| {
                let expanded = crate::local_input::expand_home(path)
                    .map_err(|error| query::Error::Source(Box::new(error)))?;
                query::absolute_scope(&expanded)
            })
            .transpose()?,
        metric: map_options.metric,
        filters: Filters::parse(&filter_text)?,
    };
    let limit = args.get_one::<u32>("limit").copied().unwrap_or(50);
    let interactive = args.get_flag("tui");
    let explicit = args.get_one::<bool>("indexed").copied();
    if explicit == Some(false) {
        return Err("indexed search cannot run with --indexed=false".into());
    }
    if args.get_flag("refresh-index") && explicit != Some(true) {
        return Err("--refresh-index requires --indexed=true".into());
    }
    let local_existing = explicit == Some(true)
        && args.get_one::<String>("server").is_none()
        && args.get_one::<String>("endpoint").is_none();
    let default_database = if local_existing && args.get_one::<PathBuf>("index-file").is_none() {
        Some(crate::api_cli::local_database(args)?)
    } else {
        None
    };
    let database = args
        .get_one::<PathBuf>("index-file")
        .or(default_database.as_ref());
    let config = (interactive || database.is_none())
        .then(|| config_cli::startup(args))
        .transpose()?;
    let client = database
        .is_none()
        .then(|| crate::api_cli::client(config.as_ref().expect("managed configuration"), args))
        .transpose()?;
    let mut direct_backend: Option<Box<dyn Backend>> = None;
    let mut provisional_direct = false;
    let refreshed_root = if args.get_flag("refresh-index") {
        let requested = match &query.scope {
            Some(scope) => scope.clone(),
            None => std::env::current_dir()?,
        };
        // A refresh applies to one root. An unscoped search must not mix
        // other roots' older committed entries into the refreshed results.
        if query.scope.is_none() {
            query.scope = Some(requested.clone());
        }
        if let Some(client) = &client {
            let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
            if crate::api_cli::direct_service_supports(client, &requested)
                || (canonical != requested
                    && crate::api_cli::direct_service_supports(client, &canonical))
            {
                if interactive {
                    provisional_direct = true;
                    direct_backend = Some(Box::new(LiveDirectBackend::start(
                        client.clone(),
                        canonical,
                    )?));
                    None
                } else {
                    let (progress, animation) =
                        crate::api_cli::loading(args, zdirstat::loading::LoadingKind::RemoteIndex);
                    let runtime = crate::api_cli::runtime()?;
                    let publication =
                        runtime.block_on(zdirstat::api::stream_fresh_direct_pages(
                            client,
                            &canonical,
                            progress.as_ref(),
                            &mut |_| std::ops::ControlFlow::Continue(()),
                        ))?;
                    zdirstat::loading::LoadingReporter::finish(progress.as_ref());
                    drop(animation);
                    let root = publication.root.clone();
                    direct_backend = Some(Box::new(FreshDirectBackend {
                        inner: query::Preview(publication.handle),
                        client: client.clone(),
                        runtime,
                        root: root.clone(),
                        instance: publication.instance,
                    }));
                    Some(root)
                }
            } else {
                Some(crate::api_cli::refresh_server_search(
                    config.as_ref().expect("managed configuration"),
                    args,
                    &requested,
                )?)
            }
        } else {
            crate::api_cli::refresh_local_search(args, &requested)?;
            Some(crate::local_input::resolve_directory(&requested)?)
        }
    } else {
        None
    };
    let backend: Box<dyn Backend> = if let Some(direct) = direct_backend {
        direct
    } else if let Some(database) = database {
        Box::new(query::Local(database.clone()))
    } else if interactive && explicit == Some(true) {
        tui::managed_existing_paged_search(client.clone().expect("managed client"))?
    } else if interactive {
        tui::managed_paged_search(client.clone().expect("managed client"))?
    } else if explicit == Some(true) {
        Box::new(query::Managed::existing(
            client.clone().expect("managed client"),
        )?)
    } else {
        Box::new(query::Managed::new(
            client.clone().expect("managed client"),
        )?)
    };
    let backend: Box<dyn Backend> = match refreshed_root {
        Some(root) => Box::new(RefreshedRootBackend {
            inner: backend,
            root,
        }),
        None => backend,
    };
    if interactive {
        let vim = config
            .expect("interactive configuration")
            .open(config_cli::scope(args))?
            .vim_bindings()?;
        return tui::run_search_at(
            backend,
            query,
            filter_text,
            limit,
            map_options,
            palette,
            vim,
            if provisional_direct { None } else { client },
            fps,
        );
    }

    let kind = if database.is_some() {
        zdirstat::loading::LoadingKind::LocalIndex
    } else {
        zdirstat::loading::LoadingKind::RemoteIndex
    };
    let (progress, animation) = crate::api_cli::loading(args, kind);
    let page = backend.page(
        &query,
        limit,
        args.get_one::<String>("cursor").map(String::as_str),
        &|| false,
    )?;
    progress.advance(page.hits.len() as u64);
    progress.finish();
    drop(animation);
    let mut out = io::stdout().lock();
    let result = match args.get_one::<String>("results").map(String::as_str) {
        Some("json") => write_json(&mut out, &page),
        Some("paths0") => write_paths(&mut out, &page),
        _ => write_table(&mut out, &page, map_options.glyphs),
    }
    .and_then(|()| out.flush().map_err(Into::into));
    if result.as_ref().is_err_and(|error| {
        error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    }) {
        return Ok(());
    }
    result?;
    if args
        .get_one::<String>("results")
        .is_none_or(|mode| mode != "json")
        && let Some(cursor) = &page.next
    {
        writeln!(io::stderr().lock(), "Next page: --cursor {cursor}")?;
    }
    Ok(())
}

fn write_table(out: &mut impl Write, page: &Page, glyphs: Glyphs) -> Result<(), FrameError> {
    writeln!(
        out,
        "Revision {} | Age reference {}",
        page.revision.0,
        query::time(Some(page.reference_at))
    )?;
    if page.hits.is_empty() {
        writeln!(out, "No matching indexed paths")?;
        return Ok(());
    }
    writeln!(
        out,
        "{:>12} {:>12}  TYPE       PATH",
        "ALLOCATED B", "APPARENT B"
    )?;
    for hit in &page.hits {
        let entry = &hit.indexed.entry;
        let sizes = hit.sizes();
        writeln!(
            out,
            "{:>12} {:>12}  {:<9}  {}",
            query::bytes(sizes.allocated),
            query::bytes(sizes.apparent),
            hit.kind(),
            escape_label(entry.path.as_os_str(), glyphs)
        )?;
        let counts = if entry.kind == EntryKind::Directory {
            format!(
                " | {} files, {} directories",
                entry.descendants.files, entry.descendants.directories
            )
        } else {
            String::new()
        };
        writeln!(
            out,
            "  {} | {} | modified {}{counts} | root {}",
            hit.reason(glyphs),
            hit.freshness(),
            query::time(hit.modified()),
            escape_label(hit.root.as_os_str(), glyphs)
        )?;
    }
    Ok(())
}

fn write_json(out: &mut impl Write, page: &Page) -> Result<(), FrameError> {
    let hits: Vec<Value> = page.hits.iter().map(hit_json).collect();
    serde_json::to_writer(
        &mut *out,
        &json!({
            "revision": page.revision.0,
            "reference_at": query::time(Some(page.reference_at)),
            "hits": hits,
            "next": page.next,
        }),
    )?;
    writeln!(out)?;
    Ok(())
}

fn hit_json(hit: &Hit) -> Value {
    let entry = &hit.indexed.entry;
    json!({
        "root": native_path(&hit.root),
        "path": native_path(&entry.path),
        "id": entry.id.0,
        "type": hit.kind(),
        "bytes": hit.sizes(),
        "descendants": (entry.kind == EntryKind::Directory).then_some(entry.descendants),
        "reason": hit.matched.label(),
        "candidate_category": hit.candidate_category,
        "candidate_reason": hit.candidate_reason,
        "observed_at": entry.observed_at.map(|value| query::time(Some(value))),
        "modified_at": hit.modified().map(|value| query::time(Some(value))),
        "stale": entry.stale,
        "coverage": entry.coverage.as_str(),
    })
}

fn native_path(path: &Path) -> Value {
    if let Some(path) = path.to_str() {
        return json!({ "text": path });
    }
    #[cfg(unix)]
    let (encoding, hex) = (
        "unix-bytes",
        hex::encode(path.as_os_str().as_encoded_bytes()),
    );
    #[cfg(windows)]
    let (encoding, hex) = {
        use std::os::windows::ffi::OsStrExt;
        let bytes: Vec<_> = path
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect();
        ("utf-16le", hex::encode(bytes))
    };
    json!({ "encoding": encoding, "hex": hex })
}

fn write_paths(out: &mut impl Write, page: &Page) -> Result<(), FrameError> {
    let paths =
        page.hits
            .iter()
            .map(|hit| {
                let path = &hit.indexed.entry.path;
                #[cfg(unix)]
                let bytes = path.as_os_str().as_encoded_bytes();
                #[cfg(windows)]
        let bytes = path.to_str()
            .ok_or("paths0 requires Unicode Windows paths; use --results json for native paths")?
            .as_bytes();
                if bytes.contains(&0) {
                    return Err("indexed path contains a NUL");
                }
                Ok(bytes)
            })
            .collect::<Result<Vec<_>, _>>()?;
    for path in paths {
        out.write_all(path)?;
        out.write_all(b"\0")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::ControlFlow;

    #[test]
    fn direct_search_retries_transient_stream_failures_only() {
        use zdirstat::api::Error;
        assert!(retry_direct_stream(&Error::DirectResnapshot));
        assert!(retry_direct_stream(&Error::Disconnected));
        assert!(retry_direct_stream(&Error::Timeout));
        assert!(retry_direct_stream(&Error::Response {
            status: 503,
            code: String::new(),
            message: String::new()
        }));
        assert!(!retry_direct_stream(&Error::Cancelled));
        assert!(!retry_direct_stream(&Error::DirectUnavailable));
        assert!(!retry_direct_stream(&Error::Response {
            status: 403,
            code: String::new(),
            message: String::new()
        }));
    }

    #[test]
    fn refreshed_search_rejects_hits_from_another_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("entry"), b"data").unwrap();
        let database = temp.path().join("index.sqlite");
        let index = zdirstat::index::Index::open(&database).unwrap();
        let update = index.scan(&root, |_| ControlFlow::Continue(())).unwrap();
        index.commit_revision(&[update]).unwrap();
        let query = Query {
            view: View::List,
            text: OsString::new(),
            scope: Some(root.clone()),
            metric: zdirstat::snapshot::ByteMetric::Apparent,
            filters: Filters::default(),
        };
        let accepted = RefreshedRootBackend {
            inner: Box::new(query::Local(database.clone())),
            root: root.clone(),
        };
        let page = accepted.page(&query, 50, None, &|| false).unwrap();
        assert!(!page.hits.is_empty());
        let rejected = RefreshedRootBackend {
            inner: Box::new(query::Local(database)),
            root: root.join("other"),
        };
        assert!(rejected.page(&query, 50, None, &|| false).is_err());
        assert!(
            rejected
                .jump(&page.hits[0], page.revision, &|| false)
                .is_err()
        );
    }
}
