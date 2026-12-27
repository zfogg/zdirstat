use std::{
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use clap_builder::{
    Arg, ArgAction, ArgMatches, Command,
    builder::{PathBufValueParser, PossibleValuesParser, RangedU64ValueParser},
    parser::ValueSource,
};
use zdirstat::{
    api,
    appearance::Appearance,
    config::Config,
    loading::{LoadingKind, LoadingSource},
    map::{Glyphs, StyleRole},
    snapshot::{ByteMetric, Coverage, Snapshot},
    tree::{
        BoundedTree, ClientTreeSource, IconMode, IndexReadTreeSource, RenderOptions, TreeError,
        TreeOptions, TreeSort, build_snapshot_tree, build_tree, render_tree_styled,
    },
    tui::{self, FrameError},
};

use crate::{ScanMode, api_cli, local_input};

pub(crate) fn command() -> Command {
    Command::new("tree")
        .about("Display a size-sorted directory tree with UTF-8/ASCII formatting")
        .args([
            Arg::new("path")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .default_value(".")
                .help("Directory, file, or archive to display"),
            Arg::new("depth")
                .long("depth")
                .value_name("N")
                .value_parser(RangedU64ValueParser::<usize>::new().range(0..=64))
                .default_value("3")
                .help("Maximum directory levels below PATH (0 shows only PATH)"),
            Arg::new("limit")
                .long("limit")
                .value_name("N")
                .value_parser(RangedU64ValueParser::<usize>::new().range(1..=10_000))
                .default_value("20")
                .help("Maximum descendant entries to display below PATH"),
            Arg::new("metric")
                .long("metric")
                .value_parser(PossibleValuesParser::new(["allocated", "apparent"]))
                .default_value("allocated")
                .help("Byte metric used for sizing, sorting, and bars"),
            Arg::new("sort")
                .long("sort")
                .value_parser(PossibleValuesParser::new([
                    "size",
                    "size-asc",
                    "name",
                    "modified",
                    "modified-asc",
                    "created",
                    "created-asc",
                ]))
                .default_value("size")
                .help("Sort order for displayed entries"),
            Arg::new("glyphs")
                .long("glyphs")
                .value_parser(PossibleValuesParser::new(["auto", "utf8", "ascii"]))
                .default_value("auto")
                .help("Tree connectors, bars, and text formatting characters"),
            Arg::new("icons")
                .long("icons")
                .value_parser(PossibleValuesParser::new(["auto", "always", "never"]))
                .default_value("auto")
                .help("Entry icons (auto enables Unicode icons in UTF-8 mode)"),
            Arg::new("no-bars")
                .long("no-bars")
                .action(ArgAction::SetTrue)
                .help("Omit proportional size bars"),
            Arg::new("color")
                .long("color")
                .value_parser(PossibleValuesParser::new(["auto", "always", "never"]))
                .default_value("auto")
                .help("Color policy for terminal output"),
            Arg::new("colorscheme")
                .long("colorscheme")
                .value_parser(PossibleValuesParser::new(["dark", "light"]))
                .help("Override automatic terminal colors (dark fallback)"),
            crate::ntfs_flag(true),
        ])
        .args(api_cli::subcommand_indexed_args())
        .arg(api_cli::index_file_arg())
        .arg(api_cli::refresh_index_arg(false))
}

pub(crate) fn run(options: &ArgMatches, appearance: Appearance) -> Result<(), FrameError> {
    let root = options
        .get_one::<PathBuf>("path")
        .map_or_else(|| Path::new("."), PathBuf::as_path);
    let max_depth = options.get_one::<usize>("depth").copied().unwrap_or(3);
    let limit = options.get_one::<usize>("limit").copied().unwrap_or(20);
    let metric = parse_metric(options.get_one::<String>("metric").map(String::as_str));
    let sort = parse_sort(options.get_one::<String>("sort").map(String::as_str));
    let icons = parse_icon_mode(options.get_one::<String>("icons").map(String::as_str));
    let bars = !options.get_flag("no-bars");

    let stdout = io::stdout();
    let is_tty = stdout.is_terminal();
    let glyphs = crate::resolve_glyphs(
        options.get_one::<String>("glyphs").map(String::as_str),
        options.value_source("glyphs") == Some(ValueSource::DefaultValue),
        is_tty,
        zdirstat::util::terminal::supports_utf8(),
    );

    let resolved_appearance = Appearance {
        theme: Some(appearance.resolve_cli()),
        ..appearance
    };

    let tree_options = TreeOptions {
        max_depth,
        limit,
        sort,
        metric,
    };

    let explicit_indexed = options.get_one::<bool>("indexed").copied();
    let explicit_server = options.get_one::<String>("server").is_some()
        || options.get_one::<String>("endpoint").is_some();
    let mode = crate::select_scan_mode(
        explicit_indexed,
        explicit_server,
        options.get_one::<PathBuf>("index-file").is_some(),
        options.get_flag("refresh-index"),
        || {
            let expanded = local_input::expand_home(root);
            let is_file = expanded.as_deref().unwrap_or(root).is_file();
            if options.get_flag("refresh-index") || (is_file && explicit_indexed != Some(true)) {
                return false;
            }
            startup_config().is_ok_and(|config| api_cli::service_is_live(&config, options, root))
        },
    )
    .map_err(FrameError::from)?;

    let (tree, probe_local, catch_up) = match mode {
        ScanMode::LocalScan => {
            let snapshot = open_local_snapshot(options, root, glyphs, metric)?;
            crate::report_scan(&snapshot, resolved_appearance);
            let probe_local = snapshot.archive().is_none();
            let tree = build_snapshot_tree(&snapshot, tree_options)?;
            (tree, probe_local, None)
        }
        ScanMode::LocalExisting => {
            if api_cli::use_local_mft(options, root)? {
                let tree = build_local_mft_tree(options, root, tree_options, resolved_appearance)?;
                (tree, true, None)
            } else {
                let explicit_index = options.get_one::<PathBuf>("index-file").is_some();
                let explicit_mft = options
                    .get_one::<String>("scan-method")
                    .is_some_and(|value| value == "mft");
                match build_local_index_tree(options, root, tree_options, resolved_appearance) {
                    Ok(tree) => (tree, false, None),
                    Err(error) if explicit_index || explicit_mft => return Err(error),
                    Err(_) => {
                        // Bare `--indexed=true` without a running server or existing DB:
                        // fall back to a local scan.
                        let snapshot = open_local_snapshot(options, root, glyphs, metric)?;
                        crate::report_scan(&snapshot, resolved_appearance);
                        let probe_local = snapshot.archive().is_none();
                        let tree = build_snapshot_tree(&snapshot, tree_options)?;
                        (tree, probe_local, None)
                    }
                }
            }
        }
        ScanMode::LocalRefresh => {
            let snapshot = api_cli::open_local_refreshed(options, root)?;
            crate::report_scan(&snapshot, resolved_appearance);
            let tree = build_snapshot_tree(&snapshot, tree_options)?;
            (tree, true, None)
        }
        ScanMode::ServerLive | ScanMode::ServerExisting => {
            let config = startup_config()?;
            if let Some((client, scope)) = crate::select_direct_server(&config, options, root)? {
                let (progress, animation) = api_cli::loading(options, LoadingKind::RemoteMftRoot);
                let tree =
                    tui::build_direct_mft_tree(&client, &scope, tree_options, progress.as_ref())?;
                drop(animation);
                crate::diagnostic(
                    resolved_appearance,
                    StyleRole::Warning,
                    &format!("scan of {scope:?} has partial coverage"),
                );
                (tree, false, None)
            } else {
                let client = api_cli::client(&config, options)?;
                let runtime = api_cli::runtime()?;
                match try_remote_paged_tree(
                    &client,
                    &runtime,
                    options,
                    root,
                    tree_options,
                    resolved_appearance,
                )? {
                    Some(tree) => (tree, false, None),
                    None => {
                        let (snapshot, catch_up) = if mode == ScanMode::ServerLive {
                            api_cli::open(&config, options, root)?
                        } else {
                            (
                                api_cli::open_existing(&config, options, root, None, None)?,
                                None,
                            )
                        };
                        crate::report_scan(&snapshot, resolved_appearance);
                        let tree = build_snapshot_tree(&snapshot, tree_options)?;
                        (tree, false, catch_up)
                    }
                }
            }
        }
        ScanMode::ServerRefresh => {
            let config = startup_config()?;
            let snapshot =
                api_cli::open_server_refreshed(&config, options, root, None, None, false)?;
            crate::report_scan(&snapshot, resolved_appearance);
            let tree = build_snapshot_tree(&snapshot, tree_options)?;
            (tree, false, None)
        }
    };

    let width = if is_tty {
        crossterm::terminal::size()
            .ok()
            .map(|(w, _)| usize::from(w))
    } else {
        Some(80)
    };
    let render_options = RenderOptions {
        glyphs,
        icons,
        bars,
        width,
        is_tty,
        probe_local,
    };

    let palette = resolved_appearance.palette(&stdout);
    let content = render_tree_styled(
        &tree,
        render_options,
        |role| palette.anstyle(role),
        |color| palette.size_anstyle(color),
    );

    let write_result = {
        let mut stream = palette.stream(stdout.lock(), resolved_appearance.color);
        match stream
            .write_all(content.as_bytes())
            .and_then(|()| stream.flush())
        {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            Err(error) => Err(FrameError::from(format!("write stdout: {error}"))),
        }
    };

    if let Some(catch_up) = catch_up {
        // Flush stdout before waiting for background refresh admission.
        let flushed = stdout.lock().flush();
        catch_up.finish();
        return match (write_result, flushed) {
            (Err(error), _) => Err(error),
            (Ok(()), Err(error)) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            (Ok(()), Err(error)) => Err(format!("write stdout: {error}").into()),
            (Ok(()), Ok(())) => Ok(()),
        };
    }

    write_result
}

fn startup_config() -> Result<Config, FrameError> {
    Ok(Config::startup(std::env::current_dir()?, None, false)?)
}

fn parse_metric(value: Option<&str>) -> ByteMetric {
    match value {
        Some("apparent") => ByteMetric::Apparent,
        _ => ByteMetric::Allocated,
    }
}

fn parse_sort(value: Option<&str>) -> TreeSort {
    match value {
        Some("size-asc") => TreeSort::SizeAscending,
        Some("name") => TreeSort::Name,
        Some("modified") => TreeSort::Modified,
        Some("modified-asc") => TreeSort::ModifiedAscending,
        Some("created") => TreeSort::Created,
        Some("created-asc") => TreeSort::CreatedAscending,
        _ => TreeSort::Size,
    }
}

fn parse_icon_mode(value: Option<&str>) -> IconMode {
    match value {
        Some("always") => IconMode::Always,
        Some("never") => IconMode::Never,
        _ => IconMode::Auto,
    }
}

fn open_local_snapshot(
    options: &ArgMatches,
    root: &Path,
    glyphs: Glyphs,
    metric: ByteMetric,
) -> Result<Snapshot, FrameError> {
    let expanded = local_input::expand_home(root)?;
    if let Ok(canonical) = std::fs::canonicalize(&expanded)
        && std::fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file())
    {
        return match zdirstat::archive::open_archive(&canonical) {
            Ok(Some(snapshot)) => Ok(snapshot),
            Ok(None) => zdirstat::scan::reconcile::single_file_snapshot(&canonical)
                .map_err(FrameError::from),
            Err(zdirstat::archive::ArchiveError::Io(error)) => {
                Err(format!("open {canonical:?}: {error}").into())
            }
            Err(error) => Err(format!("open {canonical:?}: {error}").into()),
        };
    }
    local_input::open_with_options(
        root,
        crate::resolve_requested_scan_method_mft(options, root),
        glyphs == Glyphs::Utf8,
        metric == ByteMetric::Apparent,
    )
}

fn build_local_mft_tree(
    options: &ArgMatches,
    requested: &Path,
    tree_options: TreeOptions,
    appearance: Appearance,
) -> Result<BoundedTree, FrameError> {
    let (progress, animation) = api_cli::loading(options, LoadingKind::LocalMftRoot);
    let abs_root = std::path::absolute(local_input::expand_home(requested)?)?;
    let mut direct = api::LocalDirectMft::open(&abs_root)
        .map_err(|error| format!("cannot open local MFT for {abs_root:?}: {error}"))?;
    let tree = tui::build_direct_mft_tree(
        &direct.client(),
        direct.root(),
        tree_options,
        progress.as_ref(),
    )
    .map_err(|error| {
        let reason = direct.failure().unwrap_or_else(|| error.to_string());
        format!(
            "cannot read local MFT for {abs_root:?}: {reason}. If raw volume access requires elevated privileges, use --server HOST --indexed with an elevated service"
        )
    })?;
    drop(animation);
    crate::diagnostic(
        appearance,
        StyleRole::Warning,
        &format!("scan of {abs_root:?} has partial coverage"),
    );
    Ok(tree)
}

fn build_local_index_tree(
    options: &ArgMatches,
    requested: &Path,
    tree_options: TreeOptions,
    appearance: Appearance,
) -> Result<BoundedTree, FrameError> {
    let (progress, animation) = api_cli::loading(options, LoadingKind::LocalIndex);
    let source = zdirstat::index::source::LocalIndexSource {
        database: api_cli::local_database(options)?,
        requested: local_input::expand_home(requested)?,
    };
    let cancelled = || LoadingSource::is_cancelled(progress.as_ref());
    let (read, index_root, entry) = source.open_pinned(&cancelled)?;
    let issues = read.scoped_scan_issues(&index_root, &entry.entry.path, &cancelled)?;
    let mut tree_source = IndexReadTreeSource::new(&read, index_root, entry.entry.clone());
    let tree = build_tree(&mut tree_source, tree_options)?;
    progress.finish();
    drop(animation);
    if entry.entry.coverage != Coverage::Complete {
        crate::diagnostic(
            appearance,
            StyleRole::Warning,
            &format!(
                "scan of {:?} has {} coverage",
                entry.entry.path,
                entry.entry.coverage.as_str()
            ),
        );
    }
    for issue in issues {
        crate::diagnostic(
            appearance,
            StyleRole::Warning,
            &format!("{:?}: {}", issue.path, issue.message),
        );
    }
    Ok(tree)
}

fn try_remote_paged_tree(
    client: &api::Client,
    runtime: &tokio::runtime::Runtime,
    options: &ArgMatches,
    requested: &Path,
    tree_options: TreeOptions,
    appearance: Appearance,
) -> Result<Option<BoundedTree>, FrameError> {
    let abs_requested = std::path::absolute(local_input::expand_home(requested)?)?;
    let canonical = dunce::canonicalize(&abs_requested).unwrap_or_else(|_| abs_requested.clone());
    let (progress, animation) = api_cli::loading(options, LoadingKind::RemoteIndex);

    for attempt in 0..3 {
        let resolved = runtime.block_on(client.existing_index_directory(
            &abs_requested,
            &canonical,
            false,
            true,
        ));
        let selected = match resolved {
            Ok(Some(selected)) => selected,
            Ok(None) | Err(api::Error::Response { status: 404, .. }) => {
                drop(animation);
                return Ok(None);
            }
            Err(error) if error.watermark_changed() && attempt < 2 => continue,
            Err(error) if error.watermark_changed() => {
                drop(animation);
                return Ok(None);
            }
            Err(api::Error::Protocol(ref message))
                if message.starts_with("indexed directory ")
                    && message.ends_with(" was not found") =>
            {
                drop(animation);
                return Ok(None);
            }
            Err(error) => {
                drop(animation);
                return Err(api_cli::connect_error(client, error).into());
            }
        };

        let mut source = ClientTreeSource::new(
            client,
            runtime,
            selected.source.path.clone(),
            selected.revision,
            selected.directory.clone(),
        );
        match build_tree(&mut source, tree_options) {
            Ok(tree) => {
                progress.finish();
                drop(animation);
                if selected.directory.coverage != Coverage::Complete {
                    crate::diagnostic(
                        appearance,
                        StyleRole::Warning,
                        &format!(
                            "scan of {:?} has {} coverage",
                            selected.directory.path,
                            selected.directory.coverage.as_str()
                        ),
                    );
                }
                return Ok(Some(tree));
            }
            Err(TreeError::Api(api::Error::Response { status: 404, .. })) => {
                drop(animation);
                return Ok(None);
            }
            Err(error) if error.watermark_changed() && attempt < 2 => continue,
            Err(error) if error.watermark_changed() => {
                drop(animation);
                return Ok(None);
            }
            Err(TreeError::Api(error)) => {
                drop(animation);
                return Err(api_cli::connect_error(client, error).into());
            }
            Err(error) => {
                drop(animation);
                return Err(error.into());
            }
        }
    }

    drop(animation);
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_debug_assert_passes() {
        command().debug_assert();
    }

    #[test]
    fn defaults_match_design_contract() {
        let matches = command().try_get_matches_from(["tree"]).unwrap();
        assert_eq!(
            matches.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("."))
        );
        assert_eq!(matches.get_one::<usize>("depth"), Some(&3));
        assert_eq!(matches.get_one::<usize>("limit"), Some(&20));
        assert_eq!(
            parse_metric(matches.get_one::<String>("metric").map(String::as_str)),
            ByteMetric::Allocated
        );
        assert_eq!(
            parse_sort(matches.get_one::<String>("sort").map(String::as_str)),
            TreeSort::Size
        );
        assert_eq!(
            matches.get_one::<String>("glyphs").map(String::as_str),
            Some("auto")
        );
        assert_eq!(
            parse_icon_mode(matches.get_one::<String>("icons").map(String::as_str)),
            IconMode::Auto
        );
        assert!(!matches.get_flag("no-bars"));
        assert_eq!(
            matches.get_one::<String>("color").map(String::as_str),
            Some("auto")
        );
        assert_eq!(matches.get_one::<String>("colorscheme"), None);
        assert_eq!(
            matches.get_one::<String>("scan-method").map(String::as_str),
            Some("auto")
        );
        assert_eq!(matches.get_one::<bool>("indexed"), None);
        assert!(!matches.get_flag("refresh-index"));
    }

    #[test]
    fn explicit_flags_parse_all_options() {
        let matches = command()
            .try_get_matches_from([
                "tree",
                "/tmp/sample",
                "--depth",
                "5",
                "--limit",
                "100",
                "--metric",
                "apparent",
                "--sort",
                "modified-asc",
                "--glyphs",
                "ascii",
                "--icons",
                "always",
                "--no-bars",
                "--color",
                "always",
                "--colorscheme",
                "light",
                "--scan-method",
                "walk",
                "--indexed=true",
                "--server",
                "http://127.0.0.1:8118",
                "--refresh-index",
            ])
            .unwrap();

        assert_eq!(
            matches.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("/tmp/sample"))
        );
        assert_eq!(matches.get_one::<usize>("depth"), Some(&5));
        assert_eq!(matches.get_one::<usize>("limit"), Some(&100));
        assert_eq!(
            parse_metric(matches.get_one::<String>("metric").map(String::as_str)),
            ByteMetric::Apparent
        );
        assert_eq!(
            parse_sort(matches.get_one::<String>("sort").map(String::as_str)),
            TreeSort::ModifiedAscending
        );
        assert_eq!(
            matches.get_one::<String>("glyphs").map(String::as_str),
            Some("ascii")
        );
        assert_eq!(
            parse_icon_mode(matches.get_one::<String>("icons").map(String::as_str)),
            IconMode::Always
        );
        assert!(matches.get_flag("no-bars"));
        assert_eq!(
            matches.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        assert_eq!(
            matches.get_one::<String>("colorscheme").map(String::as_str),
            Some("light")
        );
        assert_eq!(
            matches.get_one::<String>("scan-method").map(String::as_str),
            Some("walk")
        );
        assert_eq!(matches.get_one::<bool>("indexed"), Some(&true));
        assert_eq!(
            matches.get_one::<String>("server").map(String::as_str),
            Some("http://127.0.0.1:8118")
        );
        assert!(matches.get_flag("refresh-index"));
    }

    #[test]
    fn depth_and_limit_bounds_are_enforced() {
        for depth in ["0", "1", "64"] {
            assert!(
                command()
                    .try_get_matches_from(["tree", "--depth", depth])
                    .is_ok(),
                "depth {depth} should be valid"
            );
        }
        for depth in ["65", "-1", "abc"] {
            assert!(
                command()
                    .try_get_matches_from(["tree", "--depth", depth])
                    .is_err(),
                "depth {depth} should be rejected"
            );
        }

        for limit in ["1", "20", "10000"] {
            assert!(
                command()
                    .try_get_matches_from(["tree", "--limit", limit])
                    .is_ok(),
                "limit {limit} should be valid"
            );
        }
        for limit in ["0", "10001", "-5", "abc"] {
            assert!(
                command()
                    .try_get_matches_from(["tree", "--limit", limit])
                    .is_err(),
                "limit {limit} should be rejected"
            );
        }
    }

    #[test]
    fn sort_metric_glyphs_and_icons_variants_parse_completely() {
        for (raw, expected) in [
            ("size", TreeSort::Size),
            ("size-asc", TreeSort::SizeAscending),
            ("name", TreeSort::Name),
            ("modified", TreeSort::Modified),
            ("modified-asc", TreeSort::ModifiedAscending),
            ("created", TreeSort::Created),
            ("created-asc", TreeSort::CreatedAscending),
        ] {
            let matches = command()
                .try_get_matches_from(["tree", "--sort", raw])
                .unwrap();
            assert_eq!(
                parse_sort(matches.get_one::<String>("sort").map(String::as_str)),
                expected
            );
        }
        assert!(
            command()
                .try_get_matches_from(["tree", "--sort", "unknown"])
                .is_err()
        );

        for (raw, expected) in [
            ("allocated", ByteMetric::Allocated),
            ("apparent", ByteMetric::Apparent),
        ] {
            let matches = command()
                .try_get_matches_from(["tree", "--metric", raw])
                .unwrap();
            assert_eq!(
                parse_metric(matches.get_one::<String>("metric").map(String::as_str)),
                expected
            );
        }
        assert!(
            command()
                .try_get_matches_from(["tree", "--metric", "blocks"])
                .is_err()
        );

        for (raw, expected) in [
            ("auto", IconMode::Auto),
            ("always", IconMode::Always),
            ("never", IconMode::Never),
        ] {
            let matches = command()
                .try_get_matches_from(["tree", "--icons", raw])
                .unwrap();
            assert_eq!(
                parse_icon_mode(matches.get_one::<String>("icons").map(String::as_str)),
                expected
            );
        }
        assert!(
            command()
                .try_get_matches_from(["tree", "--icons", "emoji"])
                .is_err()
        );

        for (raw, is_tty, supports_utf8, expected) in [
            ("auto", true, true, Glyphs::Utf8),
            ("auto", true, false, Glyphs::Ascii),
            ("auto", false, false, Glyphs::Utf8),
            ("utf8", true, false, Glyphs::Utf8),
            ("ascii", true, true, Glyphs::Ascii),
            ("ascii", false, true, Glyphs::Ascii),
        ] {
            let matches = command()
                .try_get_matches_from(["tree", "--glyphs", raw])
                .unwrap();
            let resolved = crate::resolve_glyphs(
                matches.get_one::<String>("glyphs").map(String::as_str),
                matches.value_source("glyphs") == Some(ValueSource::DefaultValue),
                is_tty,
                supports_utf8,
            );
            assert_eq!(
                resolved, expected,
                "glyphs={raw} is_tty={is_tty} supports_utf8={supports_utf8}"
            );
        }
        assert!(
            command()
                .try_get_matches_from(["tree", "--glyphs", "unicode"])
                .is_err()
        );
    }

    #[test]
    fn indexed_conflicts_and_requirements_hold() {
        assert!(
            command()
                .try_get_matches_from([
                    "tree",
                    "--server",
                    "localhost",
                    "--index-file",
                    "data.sqlite"
                ])
                .is_err()
        );
        assert!(
            command()
                .try_get_matches_from(["tree", "--refresh-index"])
                .is_err()
        );
        assert!(
            command()
                .try_get_matches_from(["tree", "--indexed", "--refresh-index"])
                .is_ok()
        );
        let matches = command()
            .try_get_matches_from(["tree", "--indexed=false"])
            .unwrap();
        assert_eq!(matches.get_one::<bool>("indexed"), Some(&false));
    }

    #[test]
    fn open_local_snapshot_supports_directories_and_single_files() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("notes.txt");
        std::fs::write(&file, b"hello tree").unwrap();

        let matches = command().try_get_matches_from(["tree"]).unwrap();
        let dir_snap =
            open_local_snapshot(&matches, temp.path(), Glyphs::Utf8, ByteMetric::Allocated)
                .unwrap();
        assert_eq!(
            dir_snap.root().kind,
            zdirstat::snapshot::EntryKind::Directory
        );

        let file_snap =
            open_local_snapshot(&matches, &file, Glyphs::Utf8, ByteMetric::Allocated).unwrap();
        assert_eq!(file_snap.root().kind, zdirstat::snapshot::EntryKind::File);
        assert_eq!(file_snap.entries().len(), 1);
    }
}
