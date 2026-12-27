use std::{
    ffi::OsString,
    io::{self, IsTerminal, Write},
    ops::Deref,
    path::{Path, PathBuf},
};

use clap_builder::{
    Arg, ArgAction, ArgMatches, Command,
    builder::{PathBufValueParser, PossibleValuesParser},
    parser::ValueSource,
};
use zdirstat::{
    api,
    appearance::Appearance,
    config::{
        AppSettings, Config, DisplayDepth, IconPreference, OutputFormat, ScanMethodPreference,
        TreeDepth,
    },
    file_type::IconStyle,
    loading::{LoadingKind, LoadingSource},
    map::{Glyphs, StyleRole},
    palette::{SizeColor, TerminalPalette, Theme},
    snapshot::{ByteMetric, Coverage, ScanIssue, Snapshot},
    tree::{
        BoundedTree, ClientTreeSource, IconMode, IndexReadTreeSource, RenderOptions, TreeError,
        TreeOptions, TreeSort, build_snapshot_tree, build_tree, render_tree_styled_with_icons,
    },
    tui::{self, FrameError},
    util::terminal::IconEnvOverride,
};

use crate::{ScanMode, api_cli, config_cli, local_input};

/// Root flags that are shared with `zdirstat tree` and forwarded when passed
/// before the `tree` subcommand (unless overridden after `tree`).
pub(crate) const SHARED_ROOT_FLAGS: &[&str] = &[
    "metric",
    "glyphs",
    "utf8",
    "ascii",
    "text",
    "json",
    "color",
    "colorscheme",
    "scan-method",
    "config",
    "trust-repo-config",
    "indexed",
    "server",
    "endpoint",
    "api-token-file",
    "api-ca-file",
    "api-config",
    "index-file",
    "refresh-index",
];

pub(crate) enum EffectiveMatches<'a> {
    Borrowed(&'a ArgMatches),
    Owned(ArgMatches),
}

impl Deref for EffectiveMatches<'_> {
    type Target = ArgMatches;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(matches) => matches,
            Self::Owned(matches) => matches,
        }
    }
}

/// Forward explicitly-passed shared root flags into `tree` when they were not
/// explicitly overridden after the `tree` subcommand. Rejects any root `path`
/// or root-only flag supplied alongside `tree`.
pub(crate) fn merge_root_options<'a>(
    root: &ArgMatches,
    tree: &'a ArgMatches,
    styles: clap_builder::builder::Styles,
) -> Result<EffectiveMatches<'a>, clap_builder::Error> {
    if root.value_source("path") == Some(ValueSource::CommandLine) {
        let path = root
            .get_one::<PathBuf>("path")
            .map(|p| zdirstat::map::escape_label(p.as_os_str(), Glyphs::Utf8))
            .unwrap_or_default();
        return Err(standalone_command()
            .bin_name("zdirstat tree")
            .styles(styles)
            .error(
                clap_builder::error::ErrorKind::ArgumentConflict,
                format!(
                    "unexpected path '{path}' before 'tree' subcommand; pass PATH after 'tree' or use '--' before a directory named 'tree'"
                ),
            ));
    }
    for id in root.ids() {
        let id = id.as_str();
        if id == "indexed-selection" || SHARED_ROOT_FLAGS.contains(&id) {
            continue;
        }
        if root.value_source(id) == Some(ValueSource::CommandLine) {
            return Err(standalone_command()
                .bin_name("zdirstat tree")
                .styles(styles)
                .error(
                    clap_builder::error::ErrorKind::ArgumentConflict,
                    format!("the argument '--{id}' cannot be used with the 'tree' subcommand"),
                ));
        }
    }

    let any_root_shared = SHARED_ROOT_FLAGS
        .iter()
        .any(|id| root.value_source(id) == Some(ValueSource::CommandLine));
    if !any_root_shared {
        return Ok(EffectiveMatches::Borrowed(tree));
    }

    let pick = |id: &str| -> Option<&ArgMatches> {
        if tree.value_source(id) == Some(ValueSource::CommandLine) {
            Some(tree)
        } else if root.value_source(id) == Some(ValueSource::CommandLine) {
            Some(root)
        } else {
            None
        }
    };

    let mut argv: Vec<OsString> = vec![OsString::from("zdirstat tree")];

    if tree.value_source("depth") == Some(ValueSource::CommandLine)
        && let Some(depth) = tree.get_one::<TreeDepth>("depth")
    {
        argv.push(format!("--depth={depth}").into());
    }
    if tree.value_source("display-depth") == Some(ValueSource::CommandLine)
        && let Some(display_depth) = tree.get_one::<DisplayDepth>("display-depth")
    {
        argv.push(format!("--display-depth={display_depth}").into());
    }
    if tree.value_source("summarize") == Some(ValueSource::CommandLine)
        && let Some(&summarize) = tree.get_one::<bool>("summarize")
    {
        argv.push(format!("--summarize={summarize}").into());
    }
    for id in ["sort", "icons"] {
        if tree.value_source(id) == Some(ValueSource::CommandLine)
            && let Some(value) = tree.get_one::<String>(id)
        {
            argv.push(format!("--{id}={value}").into());
        }
    }
    if tree.value_source("no-bars") == Some(ValueSource::CommandLine) && tree.get_flag("no-bars") {
        argv.push("--no-bars".into());
    }

    for id in [
        "metric",
        "glyphs",
        "color",
        "colorscheme",
        "scan-method",
        "server",
        "endpoint",
    ] {
        if let Some(source) = pick(id)
            && let Some(value) = source.get_one::<String>(id)
        {
            argv.push(format!("--{id}={value}").into());
        }
    }
    for id in ["utf8", "ascii", "text", "json", "trust-repo-config"] {
        if let Some(source) = pick(id)
            && crate::flag_is_set(source, id)
        {
            argv.push(format!("--{id}").into());
        }
    }
    if let Some(source) = pick("config")
        && let Some(value) = source.get_one::<OsString>("config")
    {
        let mut flag = OsString::from("--config=");
        flag.push(value);
        argv.push(flag);
    }
    for id in ["api-token-file", "api-ca-file", "api-config", "index-file"] {
        if let Some(source) = pick(id)
            && let Some(value) = source.get_one::<PathBuf>(id)
        {
            let mut flag = OsString::from(format!("--{id}="));
            flag.push(value.as_os_str());
            argv.push(flag);
        }
    }
    if let Some(source) = pick("indexed")
        && let Some(&value) = source.get_one::<bool>("indexed")
    {
        argv.push(format!("--indexed={value}").into());
    }
    if let Some(source) = pick("refresh-index")
        && source.get_flag("refresh-index")
    {
        argv.push("--refresh-index".into());
    }
    if tree.value_source("path") == Some(ValueSource::CommandLine)
        && let Some(path) = tree.get_one::<PathBuf>("path")
    {
        argv.push("--".into());
        argv.push(path.as_os_str().to_os_string());
    }

    standalone_command()
        .bin_name("zdirstat tree")
        .styles(styles)
        .try_get_matches_from(argv)
        .map(EffectiveMatches::Owned)
}

pub(crate) fn standalone_command() -> Command {
    command().args(crate::presentation_args(false))
}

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
                .value_name("N|infinity")
                .value_parser(parse_depth_arg)
                .default_value("infinity")
                .help("Maximum directory depth to recurse during local scans (1..=64 or infinity; also caps display depth)"),
            Arg::new("display-depth")
                .long("display-depth")
                .value_name("N|infinity")
                .value_parser(parse_display_depth_arg)
                .default_value("4")
                .help("Maximum directory levels to render below PATH (0..=64 or infinity; 0 shows only PATH)"),
            Arg::new("summarize")
                .long("summarize")
                .value_name("true|false")
                .value_parser(clap_builder::value_parser!(bool))
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("true")
                .default_value("false")
                .help("Summarize output to the largest entries and show '... N more' rows"),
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
                .default_value("size-asc")
                .help("Sort order for displayed entries (default: size-asc, biggest at bottom)"),
            Arg::new("icons")
                .long("icons")
                .value_parser(PossibleValuesParser::new([
                    "auto", "nerd", "emoji", "ascii", "always", "never",
                ]))
                .default_value("auto")
                .help(
                    "Entry icons: auto, nerd (Nerd Font / eza-style), emoji (UTF-8), ascii ([D]/[C] tags), always, or never",
                ),
            Arg::new("no-bars")
                .long("no-bars")
                .action(ArgAction::SetTrue)
                .help("Omit proportional size bars"),
            crate::ntfs_flag(true),
            config_cli::selector(false),
            config_cli::trust_repo(false),
        ])
        .args(api_cli::subcommand_indexed_args())
        .arg(api_cli::index_file_arg())
        .arg(api_cli::refresh_index_arg(false))
}

pub(crate) fn run(
    options: &ArgMatches,
    appearance: Appearance,
    settings: &AppSettings,
) -> Result<(), FrameError> {
    let root = options
        .get_one::<PathBuf>("path")
        .map_or_else(|| Path::new("."), PathBuf::as_path);
    let depth = if crate::cli_value_present(options, "depth") {
        options
            .get_one::<TreeDepth>("depth")
            .copied()
            .unwrap_or(TreeDepth::Infinity)
    } else {
        settings.tree_depth
    };
    let display_depth = if crate::cli_value_present(options, "display-depth") {
        options
            .get_one::<DisplayDepth>("display-depth")
            .copied()
            .unwrap_or_default()
    } else {
        settings.tree_display_depth
    };
    let recur_depth = depth.as_option();
    let max_depth = recur_depth.map_or_else(
        || display_depth.as_usize(),
        |d| display_depth.as_usize().min(d),
    );
    let summarize = if crate::cli_value_present(options, "summarize") {
        options
            .get_one::<bool>("summarize")
            .copied()
            .unwrap_or(false)
    } else {
        settings.tree_summarize
    };
    let metric = if crate::cli_value_present(options, "metric") {
        parse_metric(options.get_one::<String>("metric").map(String::as_str))
    } else {
        settings.metric
    };
    let sort = if crate::cli_value_present(options, "sort") {
        parse_sort(options.get_one::<String>("sort").map(String::as_str))
    } else {
        settings.tree_sort
    };
    let bars = if options.get_flag("no-bars") {
        false
    } else {
        settings.tree_bars
    };
    let output_format = crate::resolve_effective_output(options, settings.output);

    let stdout = io::stdout();
    let is_tty = stdout.is_terminal();
    let limit = summarize_limit(is_tty);
    let glyphs = crate::resolve_effective_glyphs(options, settings.glyphs, is_tty);
    let icons = resolve_icon_mode(
        crate::cli_value_present(options, "icons")
            .then(|| options.get_one::<String>("icons").map(String::as_str))
            .flatten(),
        settings.icons,
        glyphs,
        is_tty,
    );

    let resolved_appearance = Appearance {
        theme: Some(appearance.resolve_cli()),
        ..appearance
    };

    let tree_options = TreeOptions {
        max_depth,
        limit,
        summarize,
        sort,
        metric,
    };

    let explicit_indexed = options.get_one::<bool>("indexed").copied();
    let explicit_server = options.get_one::<String>("server").is_some()
        || options.get_one::<String>("endpoint").is_some();
    let explicit_remote = explicit_indexed == Some(true) || explicit_server;
    let mode = crate::select_scan_mode(
        explicit_indexed,
        explicit_server,
        options.get_one::<PathBuf>("index-file").is_some(),
        options.get_flag("refresh-index"),
        || {
            let is_file = is_local_regular_file(root);
            if options.get_flag("refresh-index") || (is_file && explicit_indexed != Some(true)) {
                return false;
            }
            startup_config(options)
                .is_ok_and(|config| api_cli::service_is_live(&config, options, root))
        },
    )
    .map_err(FrameError::from)?;

    let (tree, probe_local, catch_up) = match mode {
        ScanMode::LocalScan => open_local_tree(
            options,
            root,
            glyphs,
            metric,
            tree_options,
            recur_depth,
            resolved_appearance,
            settings.scan_method,
        )?,
        ScanMode::LocalExisting => {
            if !is_local_regular_file(root) && api_cli::use_local_mft(options, root)? {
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
                        open_local_tree(
                            options,
                            root,
                            glyphs,
                            metric,
                            tree_options,
                            recur_depth,
                            resolved_appearance,
                            settings.scan_method,
                        )?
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
            let config = startup_config(options)?;
            open_server_tree(
                &config,
                options,
                root,
                glyphs,
                metric,
                tree_options,
                recur_depth,
                resolved_appearance,
                mode,
                explicit_remote,
                settings.scan_method,
            )?
        }
        ScanMode::ServerRefresh => {
            let config = startup_config(options)?;
            match api_cli::open_server_refreshed(&config, options, root, None, None, false) {
                Ok(snapshot) => {
                    crate::report_scan(&snapshot, resolved_appearance);
                    let tree = build_snapshot_tree(&snapshot, tree_options)?;
                    (tree, false, None)
                }
                Err(error) if crate::direct_snapshot_limit(error.as_ref()) => {
                    let Some((client, scope)) =
                        crate::select_direct_server(&config, options, root)?
                    else {
                        return Err("direct MFT scope is no longer available".into());
                    };
                    let tree = build_remote_mft_tree(
                        options,
                        &client,
                        &scope,
                        tree_options,
                        resolved_appearance,
                        true,
                    )?;
                    (tree, false, None)
                }
                Err(error) => return Err(error),
            }
        }
    };

    let write_result = if output_format == OutputFormat::Json {
        crate::json_output::write_tree_json(&mut stdout.lock(), &tree)
    } else {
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
        let content = render_tree_styled_with_icons(
            &tree,
            render_options,
            |role| tree_role_style(palette, role),
            |color| tree_size_style(palette, color),
            |color| palette.icon_anstyle(color),
        );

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

fn tree_role_style(palette: TerminalPalette, role: StyleRole) -> anstyle::Style {
    // Inline tree text inherits the terminal's own background so tokens never
    // paint patchy opaque boxes on custom or transparent terminals.
    palette.anstyle(role).bg_color(None)
}

fn tree_size_style(palette: TerminalPalette, color: SizeColor) -> anstyle::Style {
    // `TerminalPalette::size_anstyle` uses an inverse surface (dark ink on
    // white fill in Dark mode, light ink on black fill in Light mode). When
    // stripping the background pill for dense tree rows, select the opposite
    // theme's size ink so light inks sit on dark terminals and dark inks sit on
    // light terminals with high contrast.
    let fg_palette = TerminalPalette {
        theme: match palette.theme {
            Theme::Dark => Theme::Light,
            Theme::Light => Theme::Dark,
        },
        depth: palette.depth,
    };
    fg_palette.size_anstyle(color).bg_color(None)
}

fn is_local_regular_file(root: &Path) -> bool {
    let expanded = local_input::expand_home(root);
    expanded.as_deref().unwrap_or(root).is_file()
}

#[allow(clippy::too_many_arguments)]
fn open_server_tree(
    config: &Config,
    options: &ArgMatches,
    root: &Path,
    glyphs: Glyphs,
    metric: ByteMetric,
    tree_options: TreeOptions,
    recur_depth: Option<usize>,
    appearance: Appearance,
    mode: ScanMode,
    explicit_remote: bool,
    configured_scan_method: ScanMethodPreference,
) -> Result<(BoundedTree, bool, Option<api_cli::CatchUp>), FrameError> {
    if let Some((client, scope)) = crate::select_direct_server(config, options, root)? {
        let tree =
            build_remote_mft_tree(options, &client, &scope, tree_options, appearance, false)?;
        return Ok((tree, false, None));
    }
    let client = api_cli::client(config, options)?;
    let runtime = api_cli::runtime()?;
    let check_loopback_freshness = mode == ScanMode::ServerLive && !explicit_remote;
    let paged = try_remote_paged_tree(
        &client,
        &runtime,
        options,
        root,
        tree_options,
        appearance,
        check_loopback_freshness,
    );
    match paged {
        Ok(RemotePagedTree::Found(tree)) => Ok((*tree, false, None)),
        Ok(RemotePagedTree::Unindexed) if mode == ScanMode::ServerLive && !explicit_remote => {
            // Default auto mode: fall back smoothly to a local scan when the
            // local daemon does not have this path indexed yet.
            open_local_tree(
                options,
                root,
                glyphs,
                metric,
                tree_options,
                recur_depth,
                appearance,
                configured_scan_method,
            )
        }
        Ok(RemotePagedTree::Unindexed | RemotePagedTree::Unavailable) => {
            if mode == ScanMode::ServerLive {
                match api_cli::open(config, options, root) {
                    Ok((snapshot, catch_up)) => {
                        crate::report_scan(&snapshot, appearance);
                        let tree = build_snapshot_tree(&snapshot, tree_options)?;
                        Ok((tree, false, catch_up))
                    }
                    Err(error)
                        if should_fallback_to_local_scan(explicit_remote, error.as_ref()) =>
                    {
                        open_local_tree(
                            options,
                            root,
                            glyphs,
                            metric,
                            tree_options,
                            recur_depth,
                            appearance,
                            configured_scan_method,
                        )
                    }
                    Err(error) => Err(error),
                }
            } else {
                let snapshot = api_cli::open_existing(config, options, root, None, None)?;
                crate::report_scan(&snapshot, appearance);
                let tree = build_snapshot_tree(&snapshot, tree_options)?;
                Ok((tree, false, None))
            }
        }
        Err(error)
            if mode == ScanMode::ServerLive
                && should_fallback_to_local_scan(explicit_remote, error.as_ref()) =>
        {
            open_local_tree(
                options,
                root,
                glyphs,
                metric,
                tree_options,
                recur_depth,
                appearance,
                configured_scan_method,
            )
        }
        Err(error) => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
fn open_local_tree(
    options: &ArgMatches,
    root: &Path,
    glyphs: Glyphs,
    metric: ByteMetric,
    tree_options: TreeOptions,
    recur_depth: Option<usize>,
    appearance: Appearance,
    configured_scan_method: ScanMethodPreference,
) -> Result<(BoundedTree, bool, Option<api_cli::CatchUp>), FrameError> {
    let snapshot = open_local_snapshot(
        options,
        root,
        glyphs,
        metric,
        recur_depth,
        configured_scan_method,
    )?;
    crate::report_scan(&snapshot, appearance);
    let probe_local = snapshot.archive().is_none();
    let tree = build_snapshot_tree(&snapshot, tree_options)?;
    Ok((tree, probe_local, None))
}

fn should_fallback_to_local_scan(
    explicit_remote: bool,
    error: &(dyn std::error::Error + 'static),
) -> bool {
    if explicit_remote {
        return false;
    }
    let mut current = Some(error);
    while let Some(cause) = current {
        if let Some(api_error) = cause.downcast_ref::<api::Error>() {
            return match api_error {
                api::Error::Response {
                    status: 403,
                    message,
                    ..
                } => message.contains("outside"),
                api::Error::Response {
                    status: 404 | 429 | 503,
                    ..
                }
                | api::Error::Transport(_)
                | api::Error::Timeout
                | api::Error::Disconnected => true,
                _ => false,
            };
        }
        current = cause.source();
    }
    let message = error.to_string();
    message.contains("indexed refresh queue is full")
        || message.contains("outside the service's")
        || message.contains("outside the configured refresh scope")
        || message.contains("no committed index exists")
        || message.contains("was not found")
        || message.contains("API returned 404:")
        || message.contains("API returned 429:")
        || message.contains("API returned 503:")
        || message.contains("Start zdirstat server or your installed zdirstat daemon")
        || message.contains("timed out waiting for the first committed scan")
}

fn build_remote_mft_tree(
    options: &ArgMatches,
    client: &api::Client,
    scope: &Path,
    tree_options: TreeOptions,
    appearance: Appearance,
    streamed_only: bool,
) -> Result<BoundedTree, FrameError> {
    let (progress, animation) = api_cli::loading(options, LoadingKind::RemoteMftRoot);
    let tree = if streamed_only {
        tui::build_direct_mft_tree_streamed(client, scope, tree_options, progress.as_ref())?
    } else {
        tui::build_direct_mft_tree(client, scope, tree_options, progress.as_ref())?
    };
    drop(animation);
    crate::diagnostic(
        appearance,
        StyleRole::Warning,
        &format!("scan of {scope:?} has partial coverage"),
    );
    Ok(tree)
}

fn startup_config(options: &ArgMatches) -> Result<Config, FrameError> {
    config_cli::startup(options)
}

const DEFAULT_SUMMARIZE_LIMIT: usize = 20;

fn summarize_limit(is_tty: bool) -> usize {
    if is_tty {
        crossterm::terminal::size()
            .ok()
            .map(|(_, rows)| usize::from(rows).saturating_sub(4).clamp(10, 100))
            .unwrap_or(DEFAULT_SUMMARIZE_LIMIT)
    } else {
        DEFAULT_SUMMARIZE_LIMIT
    }
}

fn parse_depth_arg(raw: &str) -> Result<TreeDepth, String> {
    TreeDepth::parse(raw).ok_or_else(|| {
        format!(
            "invalid value '{raw}' for '--depth': expected an integer between 1 and 64 or 'infinity'"
        )
    })
}

fn parse_display_depth_arg(raw: &str) -> Result<DisplayDepth, String> {
    DisplayDepth::parse(raw).ok_or_else(|| {
        format!(
            "invalid value '{raw}' for '--display-depth': expected an integer between 0 and 64 or 'infinity'"
        )
    })
}

fn parse_metric(value: Option<&str>) -> ByteMetric {
    match value {
        Some("apparent") => ByteMetric::Apparent,
        _ => ByteMetric::Allocated,
    }
}

fn parse_sort(value: Option<&str>) -> TreeSort {
    match value {
        Some("size") => TreeSort::Size,
        Some("size-asc") => TreeSort::SizeAscending,
        Some("name") => TreeSort::Name,
        Some("modified") => TreeSort::Modified,
        Some("modified-asc") => TreeSort::ModifiedAscending,
        Some("created") => TreeSort::Created,
        Some("created-asc") => TreeSort::CreatedAscending,
        _ => TreeSort::SizeAscending,
    }
}

fn parse_icon_mode(value: Option<&str>) -> IconMode {
    match value {
        Some("always") => IconMode::Always,
        Some("never") => IconMode::Never,
        Some("nerd") => IconMode::Nerd,
        Some("emoji") => IconMode::Emoji,
        Some("ascii") => IconMode::Ascii,
        _ => IconMode::Auto,
    }
}

fn icon_mode_from_preference(pref: IconPreference) -> IconMode {
    match pref {
        IconPreference::Auto => IconMode::Auto,
        IconPreference::Nerd => IconMode::Nerd,
        IconPreference::Emoji => IconMode::Emoji,
        IconPreference::Ascii => IconMode::Ascii,
        IconPreference::Always => IconMode::Always,
        IconPreference::Never => IconMode::Never,
    }
}

fn resolve_icon_mode(
    raw: Option<&str>,
    configured: IconPreference,
    glyphs: Glyphs,
    is_tty: bool,
) -> IconMode {
    let requested = raw.map_or_else(
        || icon_mode_from_preference(configured),
        |value| parse_icon_mode(Some(value)),
    );
    resolve_icon_mode_with(
        requested,
        glyphs,
        zdirstat::util::terminal::icon_env_override(),
        zdirstat::util::terminal::prefers_nerd_font(is_tty),
    )
}

fn resolve_icon_mode_with(
    requested: IconMode,
    glyphs: Glyphs,
    configured_env: Option<IconEnvOverride>,
    prefers_nerd: bool,
) -> IconMode {
    match (requested, glyphs) {
        (IconMode::Never, _) => IconMode::Never,
        (IconMode::Nerd, _) => IconMode::Nerd,
        (IconMode::Emoji, _) => IconMode::Emoji,
        (IconMode::Ascii, _) => IconMode::Ascii,
        (IconMode::Auto, Glyphs::Utf8) => match configured_env {
            Some(IconEnvOverride::Never) => IconMode::Never,
            Some(IconEnvOverride::Style(IconStyle::Nerd)) => IconMode::Nerd,
            Some(IconEnvOverride::Style(IconStyle::Emoji)) => IconMode::Emoji,
            Some(IconEnvOverride::Style(IconStyle::Ascii)) => IconMode::Ascii,
            None if prefers_nerd => IconMode::Nerd,
            None => IconMode::Emoji,
        },
        (IconMode::Always, Glyphs::Utf8) => match configured_env {
            Some(IconEnvOverride::Style(IconStyle::Nerd)) => IconMode::Nerd,
            Some(IconEnvOverride::Style(IconStyle::Emoji)) => IconMode::Emoji,
            Some(IconEnvOverride::Style(IconStyle::Ascii)) => IconMode::Ascii,
            Some(IconEnvOverride::Never) => IconMode::Emoji,
            None if prefers_nerd => IconMode::Nerd,
            None => IconMode::Emoji,
        },
        (IconMode::Auto, Glyphs::Ascii) => match configured_env {
            Some(IconEnvOverride::Never) => IconMode::Never,
            Some(IconEnvOverride::Style(IconStyle::Ascii)) => IconMode::Ascii,
            Some(IconEnvOverride::Style(IconStyle::Nerd | IconStyle::Emoji)) | None => {
                IconMode::Auto
            }
        },
        (IconMode::Always, Glyphs::Ascii) => IconMode::Always,
    }
}

fn has_supported_archive_suffix(path: &Path) -> bool {
    let Some(name) = path.file_name().map(|name| name.as_encoded_bytes()) else {
        return false;
    };
    [b".zip".as_slice(), b".tar", b".tar.gz", b".tgz"]
        .iter()
        .any(|ext| {
            name.len()
                .checked_sub(ext.len())
                .and_then(|start| name.get(start..))
                .is_some_and(|end| end.eq_ignore_ascii_case(ext))
        })
}

fn open_local_snapshot(
    options: &ArgMatches,
    root: &Path,
    glyphs: Glyphs,
    metric: ByteMetric,
    recur_depth: Option<usize>,
    configured_scan_method: ScanMethodPreference,
) -> Result<Snapshot, FrameError> {
    let expanded = local_input::expand_home(root)?;
    if let Ok(canonical) = std::fs::canonicalize(&expanded)
        && std::fs::metadata(&canonical).is_ok_and(|metadata| metadata.is_file())
    {
        return match zdirstat::archive::open_archive(&canonical) {
            Ok(Some(snapshot)) => Ok(snapshot),
            Ok(None) | Err(zdirstat::archive::ArchiveError::Unsupported(_)) => {
                zdirstat::scan::reconcile::single_file_snapshot(&canonical)
                    .map_err(FrameError::from)
            }
            Err(zdirstat::archive::ArchiveError::Io(ref error))
                if error.kind() == io::ErrorKind::PermissionDenied
                    && !has_supported_archive_suffix(&canonical) =>
            {
                zdirstat::scan::reconcile::single_file_snapshot(&canonical)
                    .map_err(FrameError::from)
            }
            Err(error) => Err(format!("open {canonical:?}: {error}").into()),
        };
    }
    local_input::open_with_max_depth(
        root,
        crate::resolve_requested_scan_method_mft_with_default(
            options,
            root,
            configured_scan_method,
        ),
        glyphs == Glyphs::Utf8,
        metric == ByteMetric::Apparent,
        recur_depth,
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

enum RemotePagedTree {
    Found(Box<BoundedTree>),
    Unindexed,
    Unavailable,
}

fn directory_mutated_locally(directory: &zdirstat::snapshot::Entry) -> bool {
    !matches!(
        zdirstat::scan::reconcile::observe_single_path(&directory.path),
        Ok((live, issues))
            if issues.is_empty()
                && live.kind == zdirstat::snapshot::EntryKind::Directory
                && live.object == directory.object
                && live.modified_at == directory.modified_at
    )
}

fn fetch_remote_scoped_issues(
    client: &api::Client,
    runtime: &tokio::runtime::Runtime,
    source_root: &Path,
    pinned_revision: zdirstat::index::Revision,
    scope: &Path,
) -> Result<Vec<ScanIssue>, api::Error> {
    let request = api::IndexReportRequest {
        root: source_root.to_path_buf(),
        revision: pinned_revision,
    };
    let report = runtime.block_on(client.index_report(&request))?;
    let simplified_scope = dunce::simplified(scope);
    Ok(report
        .issues
        .into_iter()
        .filter(|issue| dunce::simplified(&issue.path).starts_with(simplified_scope))
        .collect())
}

fn try_remote_paged_tree(
    client: &api::Client,
    runtime: &tokio::runtime::Runtime,
    options: &ArgMatches,
    requested: &Path,
    tree_options: TreeOptions,
    appearance: Appearance,
    check_loopback_freshness: bool,
) -> Result<RemotePagedTree, FrameError> {
    let abs_requested = std::path::absolute(local_input::expand_home(requested)?)?;
    let canonical = dunce::canonicalize(&abs_requested).unwrap_or_else(|_| abs_requested.clone());
    let (progress, animation) = api_cli::loading(options, LoadingKind::RemoteIndex);

    for attempt in 0..3 {
        let resolved = runtime.block_on(client.existing_root_directory(
            &abs_requested,
            &canonical,
            false,
            true,
        ));
        let selected = match resolved {
            Ok(Some(selected)) => selected,
            Ok(None) => {
                drop(animation);
                return Ok(RemotePagedTree::Unindexed);
            }
            Err(api::Error::Response { status: 404, .. }) => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(error) if error.watermark_changed() && attempt < 2 => continue,
            Err(error) if error.watermark_changed() => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(api::Error::Protocol(ref message))
                if message.starts_with("indexed directory ")
                    && message.ends_with(" was not found") =>
            {
                drop(animation);
                return Ok(RemotePagedTree::Unindexed);
            }
            Err(error) => {
                drop(animation);
                return Err(api_cli::connect_error(client, error).into());
            }
        };

        if check_loopback_freshness
            && client.is_loopback()
            && (selected.directory.stale || directory_mutated_locally(&selected.directory))
        {
            drop(animation);
            return Ok(RemotePagedTree::Unavailable);
        }

        let mut source = ClientTreeSource::new(
            client,
            runtime,
            selected.source.path.clone(),
            selected.revision,
            selected.directory.clone(),
        );
        let tree = match build_tree(&mut source, tree_options) {
            Ok(tree) => tree,
            Err(TreeError::Api(api::Error::Response { status: 404, .. })) => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(error) if error.watermark_changed() && attempt < 2 => continue,
            Err(error) if error.watermark_changed() => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(TreeError::Api(error)) => {
                drop(animation);
                return Err(api_cli::connect_error(client, error).into());
            }
            Err(error) => {
                drop(animation);
                return Err(error.into());
            }
        };

        let issues = match fetch_remote_scoped_issues(
            client,
            runtime,
            &selected.source.path,
            selected.revision,
            &selected.directory.path,
        ) {
            Ok(issues) => issues,
            Err(api::Error::Response { status: 404, .. }) => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(error) if error.watermark_changed() && attempt < 2 => continue,
            Err(error) if error.watermark_changed() => {
                drop(animation);
                return Ok(RemotePagedTree::Unavailable);
            }
            Err(error) => {
                drop(animation);
                return Err(api_cli::connect_error(client, error).into());
            }
        };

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
        for issue in issues {
            crate::diagnostic(
                appearance,
                StyleRole::Warning,
                &format!("{:?}: {}", issue.path, issue.message),
            );
        }
        return Ok(RemotePagedTree::Found(Box::new(tree)));
    }

    drop(animation);
    Ok(RemotePagedTree::Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_debug_assert_passes() {
        standalone_command().debug_assert();
    }

    #[test]
    fn defaults_match_design_contract() {
        let matches = standalone_command().try_get_matches_from(["tree"]).unwrap();
        assert_eq!(
            matches.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("."))
        );
        assert_eq!(
            matches.get_one::<TreeDepth>("depth"),
            Some(&TreeDepth::Infinity)
        );
        assert_eq!(
            matches.get_one::<DisplayDepth>("display-depth"),
            Some(&DisplayDepth::Levels(4))
        );
        assert_eq!(matches.get_one::<bool>("summarize"), Some(&false));
        assert_eq!(
            parse_metric(matches.get_one::<String>("metric").map(String::as_str)),
            ByteMetric::Allocated
        );
        assert_eq!(
            parse_sort(matches.get_one::<String>("sort").map(String::as_str)),
            TreeSort::SizeAscending
        );
        assert_eq!(matches.get_one::<String>("glyphs"), None);
        assert!(!matches.get_flag("utf8"));
        assert!(!matches.get_flag("ascii"));
        assert!(!matches.get_flag("text"));
        assert!(!matches.get_flag("json"));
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
        let matches = standalone_command()
            .try_get_matches_from([
                "tree",
                "/tmp/sample",
                "--depth",
                "5",
                "--display-depth",
                "3",
                "--summarize=true",
                "--metric",
                "apparent",
                "--sort",
                "modified-asc",
                "--ascii",
                "--json",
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
        assert_eq!(
            matches.get_one::<TreeDepth>("depth"),
            Some(&TreeDepth::Levels(5))
        );
        assert_eq!(
            matches.get_one::<DisplayDepth>("display-depth"),
            Some(&DisplayDepth::Levels(3))
        );
        assert_eq!(matches.get_one::<bool>("summarize"), Some(&true));
        assert_eq!(
            parse_metric(matches.get_one::<String>("metric").map(String::as_str)),
            ByteMetric::Apparent
        );
        assert_eq!(
            parse_sort(matches.get_one::<String>("sort").map(String::as_str)),
            TreeSort::ModifiedAscending
        );
        assert!(matches.get_flag("ascii"));
        assert!(!matches.get_flag("utf8"));
        assert!(matches.get_flag("json"));
        assert!(!matches.get_flag("text"));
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
    fn depth_and_display_depth_bounds_are_enforced() {
        for depth in ["1", "4", "64", "infinity", "INF"] {
            assert!(
                standalone_command()
                    .try_get_matches_from(["tree", "--depth", depth])
                    .is_ok(),
                "depth {depth} should be valid"
            );
        }
        for depth in ["0", "65", "-1", "abc"] {
            assert!(
                standalone_command()
                    .try_get_matches_from(["tree", "--depth", depth])
                    .is_err(),
                "depth {depth} should be rejected"
            );
        }

        for display_depth in ["0", "1", "4", "64", "infinity", "inf"] {
            assert!(
                standalone_command()
                    .try_get_matches_from(["tree", "--display-depth", display_depth])
                    .is_ok(),
                "display-depth {display_depth} should be valid"
            );
        }
        for display_depth in ["65", "-1", "abc"] {
            assert!(
                standalone_command()
                    .try_get_matches_from(["tree", "--display-depth", display_depth])
                    .is_err(),
                "display-depth {display_depth} should be rejected"
            );
        }

        for flag in ["--summarize", "--summarize=true", "--summarize=false"] {
            assert!(
                standalone_command()
                    .try_get_matches_from(["tree", flag])
                    .is_ok(),
                "{flag} should be valid"
            );
        }

        // Removed --limit flag must be rejected.
        assert!(
            standalone_command()
                .try_get_matches_from(["tree", "--limit", "20"])
                .is_err()
        );

        // Mutually exclusive flags reject combinations cleanly.
        assert!(
            standalone_command()
                .try_get_matches_from(["tree", "--text", "--json"])
                .is_err()
        );
        assert!(
            standalone_command()
                .try_get_matches_from(["tree", "--utf8", "--ascii"])
                .is_err()
        );
        assert!(
            standalone_command()
                .try_get_matches_from(["tree", "--utf8", "--glyphs", "ascii"])
                .is_err()
        );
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
            ("nerd", IconMode::Nerd),
            ("emoji", IconMode::Emoji),
            ("ascii", IconMode::Ascii),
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
                .try_get_matches_from(["tree", "--icons", "invalid"])
                .is_err()
        );

        // Effective IconMode resolution across explicit flags, env overrides, and TTY Nerd Font detection.
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Never,
                Glyphs::Utf8,
                Some(IconEnvOverride::Style(IconStyle::Nerd)),
                true
            ),
            IconMode::Never
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Nerd,
                Glyphs::Utf8,
                Some(IconEnvOverride::Style(IconStyle::Emoji)),
                false
            ),
            IconMode::Nerd
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Emoji,
                Glyphs::Utf8,
                Some(IconEnvOverride::Style(IconStyle::Nerd)),
                true
            ),
            IconMode::Emoji
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Ascii,
                Glyphs::Utf8,
                Some(IconEnvOverride::Style(IconStyle::Nerd)),
                true
            ),
            IconMode::Ascii
        );
        for auto_or_always in [IconMode::Auto, IconMode::Always] {
            assert_eq!(
                resolve_icon_mode_with(
                    auto_or_always,
                    Glyphs::Utf8,
                    Some(IconEnvOverride::Style(IconStyle::Nerd)),
                    false
                ),
                IconMode::Nerd
            );
            assert_eq!(
                resolve_icon_mode_with(
                    auto_or_always,
                    Glyphs::Utf8,
                    Some(IconEnvOverride::Style(IconStyle::Emoji)),
                    true
                ),
                IconMode::Emoji
            );
            assert_eq!(
                resolve_icon_mode_with(
                    auto_or_always,
                    Glyphs::Utf8,
                    Some(IconEnvOverride::Style(IconStyle::Ascii)),
                    true
                ),
                IconMode::Ascii
            );
            assert_eq!(
                resolve_icon_mode_with(auto_or_always, Glyphs::Utf8, None, true),
                IconMode::Nerd
            );
            assert_eq!(
                resolve_icon_mode_with(auto_or_always, Glyphs::Utf8, None, false),
                IconMode::Emoji
            );
        }
        // ZDIRSTAT_ICONS=never disables icons under --icons auto (UTF-8 and ASCII),
        // while explicit --icons always overrides ZDIRSTAT_ICONS=never.
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Auto,
                Glyphs::Utf8,
                Some(IconEnvOverride::Never),
                true
            ),
            IconMode::Never
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Auto,
                Glyphs::Utf8,
                Some(IconEnvOverride::Never),
                false
            ),
            IconMode::Never
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Auto,
                Glyphs::Ascii,
                Some(IconEnvOverride::Never),
                false
            ),
            IconMode::Never
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Always,
                Glyphs::Utf8,
                Some(IconEnvOverride::Never),
                true
            ),
            IconMode::Emoji
        );
        // ZDIRSTAT_ICONS=ascii under --glyphs ascii resolves to IconMode::Ascii.
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Auto,
                Glyphs::Ascii,
                Some(IconEnvOverride::Style(IconStyle::Ascii)),
                false
            ),
            IconMode::Ascii
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Auto,
                Glyphs::Ascii,
                Some(IconEnvOverride::Style(IconStyle::Nerd)),
                true
            ),
            IconMode::Auto
        );
        assert_eq!(
            resolve_icon_mode_with(
                IconMode::Always,
                Glyphs::Ascii,
                Some(IconEnvOverride::Style(IconStyle::Nerd)),
                true
            ),
            IconMode::Always
        );

        for (raw, is_tty, supports_utf8, expected) in [
            ("auto", true, true, Glyphs::Utf8),
            ("auto", true, false, Glyphs::Ascii),
            ("auto", false, false, Glyphs::Utf8),
            ("utf8", true, false, Glyphs::Utf8),
            ("ascii", true, true, Glyphs::Ascii),
            ("ascii", false, true, Glyphs::Ascii),
        ] {
            let matches = standalone_command()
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
            standalone_command()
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

        let matches = standalone_command().try_get_matches_from(["tree"]).unwrap();
        let dir_snap = open_local_snapshot(
            &matches,
            temp.path(),
            Glyphs::Utf8,
            ByteMetric::Allocated,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        assert_eq!(
            dir_snap.root().kind,
            zdirstat::snapshot::EntryKind::Directory
        );

        let file_snap = open_local_snapshot(
            &matches,
            &file,
            Glyphs::Utf8,
            ByteMetric::Allocated,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        assert_eq!(file_snap.root().kind, zdirstat::snapshot::EntryKind::File);
        assert_eq!(file_snap.entries().len(), 1);

        // Non-tar compressed files (.log.gz, .zst) fall back to single-file snapshots.
        let log_gz = temp.path().join("app.log.gz");
        {
            use flate2::{Compression, write::GzEncoder};
            let out = std::fs::File::create(&log_gz).unwrap();
            let mut encoder = GzEncoder::new(out, Compression::default());
            encoder
                .write_all(b"plain log line 1\nplain log line 2\n")
                .unwrap();
            encoder.finish().unwrap();
        }
        let gz_snap = open_local_snapshot(
            &matches,
            &log_gz,
            Glyphs::Utf8,
            ByteMetric::Allocated,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        assert_eq!(gz_snap.root().kind, zdirstat::snapshot::EntryKind::File);
        assert!(gz_snap.archive().is_none());
        assert_eq!(gz_snap.entries().len(), 1);

        let zst_file = temp.path().join("backup.tar.zst");
        std::fs::write(&zst_file, b"\x28\xb5\x2f\xfd\x00\x00\x00\x00").unwrap();
        let zst_snap = open_local_snapshot(
            &matches,
            &zst_file,
            Glyphs::Utf8,
            ByteMetric::Allocated,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        assert_eq!(zst_snap.root().kind, zdirstat::snapshot::EntryKind::File);
        assert!(zst_snap.archive().is_none());

        // Genuinely corrupt supported archives still return an error.
        let corrupt_zip = temp.path().join("broken.zip");
        std::fs::write(&corrupt_zip, b"PK\x03\x04not-a-valid-zip").unwrap();
        assert!(
            open_local_snapshot(
                &matches,
                &corrupt_zip,
                Glyphs::Utf8,
                ByteMetric::Allocated,
                None,
                ScanMethodPreference::Auto,
            )
            .is_err(),
            "corrupt supported archive must remain an error"
        );

        // Unreadable regular file (chmod 000 on Unix) falls back to single-file snapshot,
        // while unreadable supported archives propagate PermissionDenied.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            struct RestoreMode(PathBuf);
            impl Drop for RestoreMode {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o644));
                }
            }
            // SAFETY: geteuid has no arguments or side effects.
            if unsafe { libc::geteuid() } != 0 {
                let unreadable = temp.path().join("plain.txt");
                std::fs::write(&unreadable, b"top secret").unwrap();
                std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                let _guard = RestoreMode(unreadable.clone());
                let snap = open_local_snapshot(
                    &matches,
                    &unreadable,
                    Glyphs::Utf8,
                    ByteMetric::Allocated,
                    None,
                    ScanMethodPreference::Auto,
                )
                .unwrap();
                assert_eq!(snap.root().kind, zdirstat::snapshot::EntryKind::File);
                assert!(snap.archive().is_none());
                assert_eq!(snap.entries().len(), 1);

                for archive_name in [
                    "locked.zip",
                    "locked.ZIP",
                    "locked.tar",
                    "locked.tar.gz",
                    "locked.tgz",
                ] {
                    let locked_archive = temp.path().join(archive_name);
                    std::fs::write(&locked_archive, b"PK\x03\x04").unwrap();
                    std::fs::set_permissions(
                        &locked_archive,
                        std::fs::Permissions::from_mode(0o000),
                    )
                    .unwrap();
                    let _archive_guard = RestoreMode(locked_archive.clone());
                    let err = open_local_snapshot(
                        &matches,
                        &locked_archive,
                        Glyphs::Utf8,
                        ByteMetric::Allocated,
                        None,
                        ScanMethodPreference::Auto,
                    )
                    .unwrap_err();
                    assert!(
                        err.to_string().to_ascii_lowercase().contains("permission"),
                        "expected permission error for unreadable {archive_name}, got: {err}"
                    );
                }
            }
        }
    }

    #[test]
    fn directory_mutated_locally_detects_deletion_replacement_recreation_and_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let dir = dunce::canonicalize(temp.path()).unwrap().join("watched");
        std::fs::create_dir(&dir).unwrap();

        let matches = standalone_command().try_get_matches_from(["tree"]).unwrap();
        let recorded = open_local_snapshot(
            &matches,
            &dir,
            Glyphs::Utf8,
            ByteMetric::Allocated,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap()
        .root()
        .clone();
        assert_eq!(recorded.kind, zdirstat::snapshot::EntryKind::Directory);

        // 1. Unchanged directory reports false.
        assert!(!directory_mutated_locally(&recorded));

        // 2. Recreated directory with a distinct object identity reports true even if
        //    modified_at matches.
        let replacement_dir = temp.path().join("replacement");
        std::fs::create_dir(&replacement_dir).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::fs::rename(&replacement_dir, &dir).unwrap();
        let (recreated_live, issues) =
            zdirstat::scan::reconcile::observe_single_path(&dir).unwrap();
        assert!(issues.is_empty());
        assert_ne!(
            recreated_live.object, recorded.object,
            "simultaneous directory creation + rename must yield a distinct object identity"
        );
        let mut same_mtime_recorded = recorded.clone();
        same_mtime_recorded.modified_at = recreated_live.modified_at;
        assert!(
            directory_mutated_locally(&same_mtime_recorded),
            "recreated directory with different object identity must be treated as mutated"
        );

        // 3. Directory replaced by a regular file reports true.
        std::fs::remove_dir(&dir).unwrap();
        std::fs::write(&dir, b"now a file").unwrap();
        assert!(
            directory_mutated_locally(&recorded),
            "directory replaced by a file must be treated as mutated"
        );

        // 4. Deleted directory reports true.
        std::fs::remove_file(&dir).unwrap();
        assert!(
            directory_mutated_locally(&recorded),
            "deleted directory must be treated as mutated"
        );
    }

    #[test]
    fn tree_styles_never_emit_background_colors_and_preserve_theme_contrast() {
        use zdirstat::palette::ColorDepth;

        let roles = [
            StyleRole::Focus,
            StyleRole::Muted,
            StyleRole::Rule,
            StyleRole::Warning,
            StyleRole::Text,
        ];
        let size_colors = [
            SizeColor::Blue,
            SizeColor::Green,
            SizeColor::Yellow,
            SizeColor::Red,
        ];

        for theme in [Theme::Dark, Theme::Light] {
            for depth in [
                ColorDepth::Monochrome,
                ColorDepth::Ansi16,
                ColorDepth::Ansi256,
                ColorDepth::TrueColor,
            ] {
                let palette = TerminalPalette { theme, depth };
                for role in roles {
                    let style = tree_role_style(palette, role);
                    assert_eq!(
                        style.get_bg_color(),
                        None,
                        "role {role:?} under {theme:?}/{depth:?} must not set a background color"
                    );
                    if depth == ColorDepth::Monochrome {
                        assert_eq!(style, anstyle::Style::new());
                    } else {
                        assert!(style.get_fg_color().is_some());
                    }
                }
                for color in size_colors {
                    let style = tree_size_style(palette, color);
                    assert_eq!(
                        style.get_bg_color(),
                        None,
                        "size color {color:?} under {theme:?}/{depth:?} must not set a background color"
                    );
                    if depth == ColorDepth::Monochrome {
                        assert_eq!(style, anstyle::Style::new());
                    } else {
                        assert!(style.get_fg_color().is_some());
                    }
                }
            }
        }

        // Verify dark and light size foreground inks are distinct and high-contrast
        // (bright inks on dark terminals, dark inks on light terminals).
        for depth in [
            ColorDepth::Ansi16,
            ColorDepth::Ansi256,
            ColorDepth::TrueColor,
        ] {
            let dark = TerminalPalette {
                theme: Theme::Dark,
                depth,
            };
            let light = TerminalPalette {
                theme: Theme::Light,
                depth,
            };
            for color in size_colors {
                assert_ne!(
                    tree_size_style(dark, color).get_fg_color(),
                    tree_size_style(light, color).get_fg_color(),
                    "dark and light size foregrounds must differ for {color:?}/{depth:?}"
                );
            }
        }

        // Render an actual tree under TrueColor Dark and Light and confirm zero
        // ANSI background SGR codes (`40`..`48`, `100`..`107`) appear anywhere.
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("alpha.rs"), vec![b'a'; 4_096]).unwrap();
        let matches = standalone_command().try_get_matches_from(["tree"]).unwrap();
        let snapshot = open_local_snapshot(
            &matches,
            temp.path(),
            Glyphs::Utf8,
            ByteMetric::Apparent,
            None,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        let tree = build_snapshot_tree(&snapshot, TreeOptions::default()).unwrap();

        for theme in [Theme::Dark, Theme::Light] {
            for depth in [ColorDepth::Ansi16, ColorDepth::TrueColor] {
                let palette = TerminalPalette { theme, depth };
                for icon_mode in [IconMode::Auto, IconMode::Nerd, IconMode::Ascii] {
                    let rendered = render_tree_styled_with_icons(
                        &tree,
                        RenderOptions {
                            glyphs: Glyphs::Utf8,
                            icons: icon_mode,
                            bars: true,
                            width: Some(80),
                            is_tty: true,
                            probe_local: false,
                        },
                        |role| tree_role_style(palette, role),
                        |color| tree_size_style(palette, color),
                        |color| palette.icon_anstyle(color),
                    );
                    assert!(rendered.contains("\x1b["), "expected ANSI output");
                    for seq in rendered.split("\x1b[").skip(1) {
                        let Some(end) = seq.find('m') else { continue };
                        let params: Vec<&str> = seq[..end].split(';').collect();
                        let mut idx = 0;
                        while idx < params.len() {
                            let code = params[idx];
                            assert!(
                                code != "48"
                                    && !matches!(code.parse::<u16>(), Ok(40..=47 | 100..=107)),
                                "unexpected background SGR code {code:?} in ESC[{}m under {theme:?}/{depth:?}/{icon_mode:?}:\n{rendered}",
                                &seq[..end]
                            );
                            if code == "38" {
                                // Skip 38;5;N or 38;2;R;G;B payload tokens.
                                idx += match params.get(idx + 1).copied() {
                                    Some("5") => 3,
                                    Some("2") => 5,
                                    _ => 1,
                                };
                            } else {
                                idx += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn merge_root_options_forwards_shared_flags_respects_overrides_and_checks_conflicts() {
        let parse_pair = |argv: &[&str]| -> Result<ArgMatches, clap_builder::Error> {
            let root = crate::command().try_get_matches_from(argv).unwrap();
            let (_, tree) = root.subcommand().expect("tree subcommand");
            merge_root_options(&root, tree, clap_builder::builder::Styles::plain())
                .map(|effective| (*effective).clone())
        };

        // Forwarding pre-subcommand shared flags into `tree` preserves defaults for unmentioned flags.
        let merged = parse_pair(&[
            "zdirstat",
            "--indexed=false",
            "--glyphs",
            "ascii",
            "--metric",
            "apparent",
            "--scan-method",
            "walk",
            "--color",
            "always",
            "--colorscheme",
            "light",
            "tree",
            "--depth",
            "2",
            "--display-depth",
            "2",
            "--sort",
            "name",
            "--icons",
            "always",
            "--no-bars",
            "/tmp/sample",
        ])
        .unwrap();
        assert_eq!(merged.get_one::<bool>("indexed"), Some(&false));
        assert_eq!(
            merged.get_one::<String>("glyphs").map(String::as_str),
            Some("ascii")
        );
        assert_eq!(
            merged.value_source("glyphs"),
            Some(ValueSource::CommandLine)
        );
        assert_eq!(
            merged.get_one::<String>("metric").map(String::as_str),
            Some("apparent")
        );
        assert_eq!(
            merged.get_one::<String>("scan-method").map(String::as_str),
            Some("walk")
        );
        assert_eq!(
            merged.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        assert_eq!(
            merged.get_one::<String>("colorscheme").map(String::as_str),
            Some("light")
        );
        assert_eq!(
            merged.get_one::<TreeDepth>("depth"),
            Some(&TreeDepth::Levels(2))
        );
        assert_eq!(
            merged.get_one::<DisplayDepth>("display-depth"),
            Some(&DisplayDepth::Levels(2))
        );
        assert_eq!(
            merged.get_one::<String>("sort").map(String::as_str),
            Some("name")
        );
        assert_eq!(
            merged.get_one::<String>("icons").map(String::as_str),
            Some("always")
        );
        assert!(merged.get_flag("no-bars"));
        assert_eq!(
            merged.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("/tmp/sample"))
        );

        // Unmentioned `glyphs` stays absent even when another root flag is forwarded.
        let default_glyphs = parse_pair(&["zdirstat", "--indexed=false", "tree", "."]).unwrap();
        assert_eq!(default_glyphs.get_one::<bool>("indexed"), Some(&false));
        assert_eq!(default_glyphs.get_one::<String>("glyphs"), None);

        // Explicit flags after `tree` override flags placed before `tree`.
        let overridden = parse_pair(&[
            "zdirstat",
            "--indexed=false",
            "--glyphs",
            "ascii",
            "--metric",
            "apparent",
            "tree",
            "--indexed=true",
            "--glyphs",
            "utf8",
            "--metric",
            "allocated",
            ".",
        ])
        .unwrap();
        assert_eq!(overridden.get_one::<bool>("indexed"), Some(&true));
        assert_eq!(
            overridden.get_one::<String>("glyphs").map(String::as_str),
            Some("utf8")
        );
        assert_eq!(
            overridden.get_one::<String>("metric").map(String::as_str),
            Some("allocated")
        );

        // Server / index-file / refresh-index flags placed before `tree` are forwarded.
        let pre_refresh = parse_pair(&[
            "zdirstat",
            "--indexed=true",
            "--refresh-index",
            "--index-file",
            "custom.sqlite",
            "tree",
            ".",
        ])
        .unwrap();
        assert_eq!(pre_refresh.get_one::<bool>("indexed"), Some(&true));
        assert!(pre_refresh.get_flag("refresh-index"));
        assert_eq!(
            pre_refresh.get_one::<PathBuf>("index-file"),
            Some(&PathBuf::from("custom.sqlite"))
        );

        // Cross-boundary conflict (`--server` before `tree`, `--index-file` after `tree`) is rejected
        // with a clean `zdirstat tree` usage line.
        let conflict = parse_pair(&[
            "zdirstat",
            "--server",
            "http://127.0.0.1:8118",
            "tree",
            "--index-file",
            "custom.sqlite",
            ".",
        ])
        .unwrap_err();
        assert!(
            conflict.to_string().contains("Usage: zdirstat tree"),
            "expected 'Usage: zdirstat tree' in conflict error:\n{conflict}"
        );

        // Root positional path or root-only flags alongside `tree` are also rejected cleanly.
        let root_path_err = parse_pair(&["zdirstat", "dir1", "tree"]).unwrap_err();
        assert!(
            root_path_err.to_string().contains("unexpected path 'dir1'"),
            "expected root path rejection:\n{root_path_err}"
        );
        assert!(root_path_err.to_string().contains("Usage: zdirstat tree"));

        // Terminal control characters in rejected root paths are escaped.
        let control_path_err = parse_pair(&["zdirstat", "bad\x1b[31m\npath", "tree"]).unwrap_err();
        let control_msg = control_path_err.to_string();
        assert!(
            !control_msg.contains('\x1b'),
            "raw ESC must be escaped in merge_root_options error:\n{control_msg:?}"
        );
        assert!(
            control_msg.contains(r"unexpected path 'bad\x1b[31m\npath'"),
            "expected escaped root path in error:\n{control_msg}"
        );

        let root_tui_err = parse_pair(&["zdirstat", "--tui", "tree"]).unwrap_err();
        assert!(
            root_tui_err.to_string().contains("--tui"),
            "expected root-only flag rejection:\n{root_tui_err}"
        );
        assert!(root_tui_err.to_string().contains("Usage: zdirstat tree"));
    }

    #[test]
    fn should_fallback_to_local_scan_distinguishes_auto_and_explicit_remote_modes() {
        let client = api::Client::new("http://127.0.0.1:8118", None, None).unwrap();

        let busy: FrameError = "indexed refresh queue is full for \"/tmp/x\"; retry later".into();
        let outside: FrameError = "path is outside the service's indexed roots".into();
        let typed_403_outside: FrameError = Box::new(api::Error::Response {
            status: 403,
            code: "forbidden".into(),
            message: "root is outside the configured refresh scope".into(),
        });
        let typed_403_auth: FrameError = Box::new(api::Error::Response {
            status: 403,
            code: "forbidden".into(),
            message: "invalid bearer token".into(),
        });
        let typed_404: FrameError = Box::new(api::Error::Response {
            status: 404,
            code: "not_found".into(),
            message: "not found".into(),
        });
        let typed_503: FrameError = Box::new(api::Error::Response {
            status: 503,
            code: "busy".into(),
            message: "busy".into(),
        });

        // Real `api_cli::connect_error`-formatted strings (matching what `try_remote_paged_tree`
        // and `api_cli::open` actually return as `FrameError`).
        let connected_403_outside: FrameError = api_cli::connect_error(
            &client,
            api::Error::Response {
                status: 403,
                code: "forbidden".into(),
                message: "root is outside the configured refresh scope".into(),
            },
        )
        .into();
        let connected_403_auth: FrameError = api_cli::connect_error(
            &client,
            api::Error::Response {
                status: 403,
                code: "forbidden".into(),
                message: "invalid bearer token".into(),
            },
        )
        .into();
        let connected_404: FrameError = api_cli::connect_error(
            &client,
            api::Error::Response {
                status: 404,
                code: "not_found".into(),
                message: "missing".into(),
            },
        )
        .into();
        let connected_429: FrameError = api_cli::connect_error(
            &client,
            api::Error::Response {
                status: 429,
                code: "busy".into(),
                message: "rate limited".into(),
            },
        )
        .into();
        let connected_503: FrameError = api_cli::connect_error(
            &client,
            api::Error::Response {
                status: 503,
                code: "busy".into(),
                message: "service unavailable".into(),
            },
        )
        .into();
        let connected_transport: FrameError = api_cli::connect_error(
            &client,
            api::Error::Transport(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "connection refused",
            )),
        )
        .into();
        let connected_timeout: FrameError =
            api_cli::connect_error(&client, api::Error::Timeout).into();
        let connected_disconnected: FrameError =
            api_cli::connect_error(&client, api::Error::Disconnected).into();
        let permission: FrameError = "permission denied reading local path".into();

        let fallback_cases: [&FrameError; 12] = [
            &busy,
            &outside,
            &typed_403_outside,
            &typed_404,
            &typed_503,
            &connected_403_outside,
            &connected_404,
            &connected_429,
            &connected_503,
            &connected_transport,
            &connected_timeout,
            &connected_disconnected,
        ];

        // Auto mode falls back on unindexed/outside-scope/busy/queue-full/404/429/503/transport errors.
        for error in fallback_cases {
            assert!(
                should_fallback_to_local_scan(false, error.as_ref()),
                "auto mode should fall back for: {error}"
            );
            // Explicit remote mode (`--indexed=true`, `--server`, `--endpoint`) NEVER falls back.
            assert!(
                !should_fallback_to_local_scan(true, error.as_ref()),
                "explicit remote mode must not fall back for: {error}"
            );
        }

        // Unrelated errors (local permission denied, auth 403) do NOT trigger fallback.
        for error in [&permission, &typed_403_auth, &connected_403_auth] {
            assert!(
                !should_fallback_to_local_scan(false, error.as_ref()),
                "auto mode must not fall back for: {error}"
            );
            assert!(!should_fallback_to_local_scan(true, error.as_ref()));
        }
    }

    #[test]
    fn remote_paged_tree_reports_unindexed_and_fetches_scoped_scan_issues() {
        use std::sync::Arc;
        use zdirstat::{
            api::{Api, ListenerConfig, Refresh, RefreshReply},
            index::Index,
        };

        struct BusyRefresh(PathBuf);
        impl Refresh for BusyRefresh {
            fn roots(&self) -> Vec<PathBuf> {
                vec![self.0.clone()]
            }

            fn request(&self, _: &Path) -> RefreshReply {
                RefreshReply::Busy
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let canonical_temp = dunce::canonicalize(temp.path()).unwrap();
        let indexed_root = canonical_temp.join("indexed");
        let sub_a = indexed_root.join("sub_a");
        let sub_b = indexed_root.join("sub_b");
        let unindexed_dir = canonical_temp.join("unindexed");
        std::fs::create_dir_all(&sub_a).unwrap();
        std::fs::create_dir_all(&sub_b).unwrap();
        std::fs::create_dir_all(&unindexed_dir).unwrap();
        std::fs::write(sub_a.join("file.txt"), b"hello").unwrap();

        #[cfg(unix)]
        let blocked_guards = {
            use std::os::unix::fs::PermissionsExt;
            struct RestoreMode(PathBuf);
            impl Drop for RestoreMode {
                fn drop(&mut self) {
                    let _ =
                        std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
                }
            }
            // SAFETY: geteuid has no arguments or side effects.
            if unsafe { libc::geteuid() } != 0 {
                let blocked_a = sub_a.join("blocked_a");
                let blocked_b = sub_b.join("blocked_b");
                std::fs::create_dir(&blocked_a).unwrap();
                std::fs::create_dir(&blocked_b).unwrap();
                std::fs::set_permissions(&blocked_a, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                std::fs::set_permissions(&blocked_b, std::fs::Permissions::from_mode(0o000))
                    .unwrap();
                Some((RestoreMode(blocked_a), RestoreMode(blocked_b)))
            } else {
                None
            }
        };

        let db = temp.path().join("index.sqlite3");
        let index = Index::open(&db).unwrap();
        let update = index
            .scan(&indexed_root, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        index.commit(&[update]).unwrap();

        // Create a subdirectory AFTER committing the index to test unindexed child under configured root.
        let new_unindexed_sub = indexed_root.join("newly_created");
        std::fs::create_dir(&new_unindexed_sub).unwrap();
        std::fs::write(new_unindexed_sub.join("fresh.txt"), b"fresh").unwrap();

        let server_runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let (endpoint, handle) = server_runtime.block_on(async {
            let api = Api::new(index.clone(), Arc::new(BusyRefresh(indexed_root.clone()))).unwrap();
            let bound = ListenerConfig {
                port: 0,
                ..Default::default()
            }
            .bind(api)
            .await
            .unwrap();
            let addr = bound.addresses()[0];
            let task = tokio::spawn(bound.serve(std::future::pending()));
            (format!("http://{addr}"), task)
        });

        let runtime = api_cli::runtime().unwrap();
        let client = api::Client::new(&endpoint, None, None).unwrap();

        // Scoped scan issues include only `sub_a` issues when scoped to `sub_a`,
        // and both when scoped to `indexed_root`, while rejecting a mismatched
        // revision instead of silently retrying at a newer snapshot.
        #[cfg(unix)]
        if blocked_guards.is_some() {
            let status = runtime.block_on(client.status()).unwrap();
            let pinned = status
                .roots
                .iter()
                .find(|entry| entry.root == indexed_root)
                .expect("indexed_root in status")
                .revision;

            let scoped_a =
                fetch_remote_scoped_issues(&client, &runtime, &indexed_root, pinned, &sub_a)
                    .unwrap();
            assert_eq!(scoped_a.len(), 1);
            assert_eq!(scoped_a[0].path, sub_a.join("blocked_a"));

            let scoped_root =
                fetch_remote_scoped_issues(&client, &runtime, &indexed_root, pinned, &indexed_root)
                    .unwrap();
            assert_eq!(scoped_root.len(), 2);

            // Stale pinned revision propagates watermark_changed instead of silently retrying.
            let stale = zdirstat::index::Revision(pinned.0 + 99);
            let err = fetch_remote_scoped_issues(&client, &runtime, &indexed_root, stale, &sub_a)
                .expect_err("stale revision must not silently retry");
            assert!(
                err.watermark_changed(),
                "expected watermark_changed: {err:?}"
            );
        }

        // Unindexed directories (both outside root and newly created under root) return `Unindexed`.
        let matches = standalone_command().try_get_matches_from(["tree"]).unwrap();
        let outside_result = try_remote_paged_tree(
            &client,
            &runtime,
            &matches,
            &unindexed_dir,
            TreeOptions::default(),
            Appearance::default(),
            false,
        )
        .unwrap();
        assert!(matches!(outside_result, RemotePagedTree::Unindexed));

        let new_sub_result = try_remote_paged_tree(
            &client,
            &runtime,
            &matches,
            &new_unindexed_sub,
            TreeOptions::default(),
            Appearance::default(),
            false,
        )
        .unwrap();
        assert!(matches!(new_sub_result, RemotePagedTree::Unindexed));

        // Explicit `--endpoint` against an unindexed directory under a busy server returns an error
        // (does NOT silently walk locally).
        let explicit_matches = standalone_command()
            .try_get_matches_from([
                "tree",
                "--endpoint",
                &endpoint,
                new_unindexed_sub.to_str().unwrap(),
            ])
            .unwrap();
        let explicit_err = run(
            &explicit_matches,
            Appearance::default(),
            &AppSettings::default(),
        )
        .unwrap_err();
        assert!(
            explicit_err.to_string().contains("queue is full")
                || explicit_err.to_string().contains("not found")
                || explicit_err.to_string().contains("404")
                || explicit_err.to_string().contains("outside"),
            "unexpected explicit remote error: {explicit_err}"
        );

        // Default auto mode (`explicit_remote = false`) against the exact same busy server
        // falls back cleanly to a local scan and returns the live contents of `new_unindexed_sub`.
        let config = startup_config(&explicit_matches).unwrap();
        let (fallback_tree, probe_local, catch_up) = open_server_tree(
            &config,
            &explicit_matches,
            &new_unindexed_sub,
            Glyphs::Utf8,
            ByteMetric::Apparent,
            TreeOptions::default(),
            None,
            Appearance::default(),
            ScanMode::ServerLive,
            false,
            ScanMethodPreference::Auto,
        )
        .unwrap();
        assert!(probe_local);
        assert!(catch_up.is_none());
        let rendered = zdirstat::tree::render_tree(&fallback_tree, RenderOptions::default());
        assert!(
            rendered.contains("fresh.txt"),
            "expected local fallback tree to contain fresh.txt:\n{rendered}"
        );

        handle.abort();
        #[cfg(unix)]
        drop(blocked_guards);
    }

    #[test]
    fn is_local_regular_file_distinguishes_files_from_directories() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("single.txt");
        std::fs::write(&file, b"content").unwrap();
        assert!(is_local_regular_file(&file));
        assert!(!is_local_regular_file(temp.path()));
    }

    #[test]
    fn fetch_remote_scoped_issues_stays_pinned_to_tree_revision() {
        struct MultiRoots(Vec<PathBuf>);
        impl api::Refresh for MultiRoots {
            fn roots(&self) -> Vec<PathBuf> {
                self.0.clone()
            }
            fn request(&self, _: &Path) -> api::RefreshReply {
                api::RefreshReply::Fresh
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let base = dunce::canonicalize(temp.path()).unwrap();
        let root_a = base.join("root-a");
        let root_b = base.join("root-b");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::write(root_a.join("a.txt"), b"alpha").unwrap();
        std::fs::write(root_b.join("b.txt"), b"beta").unwrap();

        let index = zdirstat::index::Index::open(base.join("index.sqlite")).unwrap();
        let scan_a = index
            .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let commit_a = index.commit(&[scan_a]).unwrap().unwrap();
        let scan_b = index
            .scan(&root_b, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let commit_b = index.commit(&[scan_b]).unwrap().unwrap();
        assert!(commit_b.revision > commit_a.revision);

        let api = api::Api::new(
            index.clone(),
            std::sync::Arc::new(MultiRoots(vec![root_a.clone(), root_b.clone()])),
        )
        .unwrap();
        let client = api::Client::in_process(api);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // Global watermark is ahead because of root B, but root A's pinned revision stays valid.
        let issues =
            fetch_remote_scoped_issues(&client, &runtime, &root_a, commit_a.revision, &root_a)
                .expect("unrelated root commit must not invalidate root A's pinned warnings");
        assert!(issues.is_empty());

        // Advancing root A itself MUST fail with watermark_changed rather than silently
        // retrying at the newer revision.
        std::fs::write(root_a.join("a2.txt"), b"alpha-2").unwrap();
        let scan_a2 = index
            .scan(&root_a, |_| std::ops::ControlFlow::Continue(()))
            .unwrap();
        let commit_a2 = index.commit(&[scan_a2]).unwrap().unwrap();
        assert!(commit_a2.revision > commit_b.revision);

        let err =
            fetch_remote_scoped_issues(&client, &runtime, &root_a, commit_a.revision, &root_a)
                .expect_err("stale root revision must not silently retry at a newer revision");
        assert!(
            err.watermark_changed(),
            "expected watermark_changed error, got: {err:?}"
        );
    }
}
