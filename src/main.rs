use std::{
    env,
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};

use gotel::process::metrics::{ProcessF64Histogram, ProcessU64Histogram};

use clap_builder::{
    Arg, ArgAction, ArgGroup, ArgMatches, Command,
    builder::{PathBufValueParser, PossibleValuesParser},
    error::ContextValue,
};
use zdirstat::{
    appearance::Appearance,
    config::{
        AppSettings, Config, GlyphPreference, IconPreference, OutputFormat, ScanMethodPreference,
        Scope,
    },
    file_type::IconStyle,
    map::{
        AgeSource, CellRect, Glyphs, LayoutRequest, MapLayout, StagedTreeLimits, StyleRole,
        TerminalFrame, TerminalMetrics, TerminalText, TerminalViewport, Treemap,
    },
    palette::{ColorChoice, PngStyle, Theme},
    png_export::{PngOptions, write_png_file},
    snapshot::{ByteMetric, Coverage, Snapshot},
    telemetry::{self, KeyValue, Mode, Outcome, Severity},
    tui::{self, FrameError, TerminalMapSource},
    util::env::Environment,
    volumes,
};

mod api_cli;
mod candidate_cli;
mod cleanup_cli;
mod cli_preview;
mod config_cli;
mod daemon_cli;
mod index_cli;
mod json_output;
mod local_input;
mod process_log;
mod query_cli;
mod service_cli;
mod tree_cli;

pub(crate) fn ntfs_flag(default: bool) -> Arg {
    let arg = Arg::new("scan-method")
        .long("scan-method")
        .value_name("METHOD")
        .action(ArgAction::Set)
        .value_parser(PossibleValuesParser::new(["auto", "walk", "mft"]))
        .help("Scan by filesystem walk or NTFS MFT (auto uses MFT on NTFS filesystems)");
    if default {
        arg.default_value("auto")
    } else {
        arg
    }
}

pub(crate) fn presentation_args(global: bool) -> [Arg; 7] {
    [
        Arg::new("glyphs")
            .long("glyphs")
            .global(global)
            .value_parser(PossibleValuesParser::new(["auto", "utf8", "ascii"]))
            .conflicts_with_all(["utf8", "ascii"])
            .help("Terminal and text-file characters [default: auto]"),
        Arg::new("utf8")
            .long("utf8")
            .global(global)
            .action(ArgAction::SetTrue)
            .conflicts_with_all(["ascii", "glyphs"])
            .help("Use UTF-8 characters, connectors, and symbols"),
        Arg::new("ascii")
            .long("ascii")
            .global(global)
            .action(ArgAction::SetTrue)
            .conflicts_with_all(["utf8", "glyphs"])
            .help("Use pure ASCII characters, connectors, and symbols"),
        Arg::new("text")
            .long("text")
            .global(global)
            .action(ArgAction::SetTrue)
            .conflicts_with("json")
            .help("Output text to stdout"),
        Arg::new("json")
            .long("json")
            .global(global)
            .action(ArgAction::SetTrue)
            .conflicts_with("text")
            .help("Output JSON to stdout"),
        Arg::new("colorscheme")
            .long("colorscheme")
            .global(global)
            .value_parser(PossibleValuesParser::new(["dark", "light"]))
            .help("Override automatic terminal colors (dark fallback)"),
        Arg::new("color")
            .long("color")
            .global(global)
            .value_parser(["auto", "always", "never"])
            .default_value("auto")
            .help("Color policy for terminal output and PNG")
            .long_help("Use terminal capabilities and NO_COLOR in auto mode. Plain text files are always unstyled. PNG uses the selected palette unless color is set to never."),
    ]
}

pub(crate) fn cli_value_present(options: &ArgMatches, id: &str) -> bool {
    options.value_source(id) == Some(clap_builder::parser::ValueSource::CommandLine)
}

pub(crate) fn flag_is_set(options: &ArgMatches, id: &str) -> bool {
    options
        .try_get_one::<bool>(id)
        .ok()
        .flatten()
        .copied()
        .unwrap_or(false)
}

pub(crate) fn resolve_effective_glyphs(
    options: &ArgMatches,
    configured: GlyphPreference,
    is_tty: bool,
) -> Glyphs {
    let supports_utf8 = zdirstat::util::terminal::supports_utf8();
    if flag_is_set(options, "ascii") {
        return Glyphs::Ascii;
    }
    if flag_is_set(options, "utf8") {
        return Glyphs::Utf8;
    }
    if cli_value_present(options, "glyphs")
        && let Some(raw) = options
            .try_get_one::<String>("glyphs")
            .ok()
            .flatten()
            .map(String::as_str)
        && let Some(pref) = GlyphPreference::parse(raw)
    {
        return pref.resolve(is_tty, supports_utf8);
    }
    configured.resolve(is_tty, supports_utf8)
}

pub(crate) fn resolve_effective_output(
    options: &ArgMatches,
    configured: OutputFormat,
) -> OutputFormat {
    if flag_is_set(options, "json") {
        OutputFormat::Json
    } else if flag_is_set(options, "text") {
        OutputFormat::Text
    } else {
        configured
    }
}

pub(crate) fn resolve_effective_appearance(
    options: &ArgMatches,
    settings: &AppSettings,
) -> Appearance {
    let color = if cli_value_present(options, "color") {
        match options
            .try_get_one::<String>("color")
            .ok()
            .flatten()
            .map(String::as_str)
        {
            Some("always") => ColorChoice::Always,
            Some("never") => ColorChoice::Never,
            _ => ColorChoice::Auto,
        }
    } else {
        settings.color
    };
    let theme = if cli_value_present(options, "colorscheme") {
        match options
            .try_get_one::<String>("colorscheme")
            .ok()
            .flatten()
            .map(String::as_str)
        {
            Some("light") => Some(Theme::Light),
            Some("dark") => Some(Theme::Dark),
            _ => None,
        }
    } else {
        settings.colorscheme
    };
    Appearance { theme, color }
}

pub(crate) fn resolve_scan_method_mft(options: &ArgMatches, path: &Path) -> bool {
    resolve_scan_method_mft_with_default(options, path, ScanMethodPreference::Auto)
}

pub(crate) fn resolve_scan_method_mft_with_default(
    options: &ArgMatches,
    path: &Path,
    configured: ScanMethodPreference,
) -> bool {
    let method = if cli_value_present(options, "scan-method") {
        options
            .try_get_one::<String>("scan-method")
            .ok()
            .flatten()
            .and_then(|value| ScanMethodPreference::parse(value))
            .unwrap_or(ScanMethodPreference::Auto)
    } else {
        configured
    };
    match method {
        ScanMethodPreference::Mft => true,
        ScanMethodPreference::Walk => false,
        ScanMethodPreference::Auto => zdirstat::scan::ntfs::is_ntfs_path(path),
    }
}

pub(crate) fn resolve_requested_scan_method_mft_with_default(
    options: &ArgMatches,
    path: &Path,
    configured: ScanMethodPreference,
) -> bool {
    match local_input::expand_home(path) {
        Ok(expanded) => resolve_scan_method_mft_with_default(options, &expanded, configured),
        Err(_) => resolve_scan_method_mft_with_default(options, path, configured),
    }
}

pub(crate) fn resolve_glyphs(
    explicit: Option<&str>,
    is_default: bool,
    is_tty: bool,
    supports_utf8: bool,
) -> Glyphs {
    match explicit {
        Some("ascii") => Glyphs::Ascii,
        Some("auto") if is_tty && !supports_utf8 => Glyphs::Ascii,
        _ if is_default && is_tty && !supports_utf8 => Glyphs::Ascii,
        _ => Glyphs::Utf8,
    }
}

fn command() -> Command {
    let choices = |id, values: [&'static str; 2], default, help| {
        Arg::new(id)
            .long(id)
            .value_parser(PossibleValuesParser::new(values))
            .default_value(default)
            .help(help)
    };

    Command::new("zdirstat")
        .about("Explore disk usage with a read-only local scan.")
        .subcommand(api_cli::command())
        .subcommand(config_cli::command())
        .subcommand(daemon_cli::command())
        .subcommand(service_cli::command())
        .subcommand(index_cli::command())
        .subcommand(cleanup_cli::command())
        .subcommand(tree_cli::command())
        .subcommand_precedence_over_arg(true)
        .args(query_cli::args())
        .args([
            Arg::new("path")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .help("Directory or archive to open (defaults to the working directory)"),
            Arg::new("scan")
                .long("scan")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .conflicts_with("path")
                .hide(true),
            Arg::new("tui")
                .long("tui")
                .action(ArgAction::SetTrue)
                .conflicts_with_all(["text", "json"])
                .help("Open an interactive view in your terminal"),
            ntfs_flag(true),
            Arg::new("read-only")
                .long("read-only")
                .action(ArgAction::SetTrue)
                .requires("tui")
                .help("Prevent deletion of files and directories in the interactive view"),
            Arg::new("fps")
                .long("fps")
                .value_name("FPS")
                .value_parser(clap_builder::value_parser!(std::num::NonZeroU16))
                .requires("tui")
                .help("Maximum TUI frames per second (capped at 20) [default: 20]"),
            api_cli::refresh_index_arg(true),
            Arg::new("local-file-actions")
                .long("local-file-actions")
                .action(ArgAction::SetTrue)
                .requires_all(["tui", "indexed"])
                .help("Allow editing and desktop opening for verified files under the local indexed root"),
            Arg::new("trust-local-cleanup-index")
                .long("trust-local-cleanup-index")
                .action(ArgAction::SetTrue)
                .requires_all(["tui", "indexed"])
                .help("Assert that the indexed root was scanned on this machine for reviewed cleanup"),
            Arg::new("trust-local-cleanup-root")
                .long("trust-local-cleanup-root")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .action(ArgAction::Append)
                .requires_all(["tui", "indexed"])
                .help("Assert that this indexed source root was scanned on this machine for reviewed cleanup (repeatable)"),
            Arg::new("root")
                .long("root")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .action(ArgAction::Append)
                .requires("tui")
                .conflicts_with_all(["path", "scan", "indexed", "volumes", "view"])
                .help("Open a local root in the map (repeatable; switch roots with [ and ])"),
            Arg::new("volumes")
                .long("volumes")
                .action(ArgAction::SetTrue)
                .conflicts_with_all(["path", "scan", "output-file", "format", "width", "height", "metric", "age"])
                .help("Inspect mounted filesystems and disk images"),
            Arg::new("disk-image")
                .long("disk-image")
                .value_name("PATH")
                .value_parser(PathBufValueParser::new())
                .action(ArgAction::Append)
                .requires("volumes")
                .help("Inspect an additional local backing image (repeatable)"),
            Arg::new("no-mouse")
                .long("no-mouse")
                .action(ArgAction::SetTrue)
                .requires("tui")
                .help("Use the interactive map without enabling mouse capture"),
            config_cli::vim_flag(false).requires("tui"),
            config_cli::selector(false),
            config_cli::trust_repo(false),
            Arg::new("output-file")
                .long("output-file")
                .visible_alias("output")
                .value_name("FILE")
                .value_parser(PathBufValueParser::new())
                .conflicts_with_all(["tui", "text", "json"])
                .help("Write to a file instead of stdout"),
            Arg::new("format")
                .long("format")
                .value_parser(["text", "png"])
                .conflicts_with_all(["tui", "text", "json"])
                .help("Output format; must agree with .txt or .png if present"),
            Arg::new("width")
                .long("width")
                .value_name("PX")
                .value_parser(clap_builder::value_parser!(u32))
                .conflicts_with_all(["tui", "json"])
                .help("PNG width in pixels [default: 1600]"),
            Arg::new("height")
                .long("height")
                .value_name("PX")
                .value_parser(clap_builder::value_parser!(u32))
                .conflicts_with_all(["tui", "json"])
                .help("PNG height in pixels [default: 1000]"),
            choices("metric", ["allocated", "apparent"], "allocated", "Bytes used to size tiles"),
            choices("age", ["mtime", "birth"], "mtime", "Timestamp used for the tile texture"),
        ])
        .args(presentation_args(true))
        .args(api_cli::indexed_args())
        .group(ArgGroup::new("indexed-selection").args(["indexed", "view", "refresh-index"]).multiple(true))
        .after_help("Examples:\n  zdirstat .\n  zdirstat tree ~/src\n  zdirstat --tui ~/src\n  zdirstat . --output-file disk-map.png\n  zdirstat --indexed [--tui] ~/src\n  zdirstat --view search --query report\n  zdirstat --volumes [--tui] [--disk-image PATH]\n  zdirstat cleanup --candidates ~/src")
}

const SUBCOMMAND_NAMES: &[&str] = &[
    "server", "config", "daemon", "service", "index", "cleanup", "tree", "help",
];

const ROOT_ONLY_FLAGS: &[&str] = &[
    "--tui",
    "--volumes",
    "--view",
    "--output-file",
    "--output",
    "--format",
    "--width",
    "--height",
    "--age",
    "--root",
    "--vim-bindings",
    "--vim-keys",
    "--no-mouse",
    "--read-only",
    "--fps",
    "--local-file-actions",
    "--trust-local-cleanup-index",
    "--trust-local-cleanup-root",
    "--disk-image",
    "--query",
    "--filter",
    "--limit",
    "--cursor",
    "--results",
    "--scan",
];

const ROOT_VALUE_FLAGS: &[&str] = &[
    "--scan",
    "--scan-method",
    "--fps",
    "--trust-local-cleanup-root",
    "--root",
    "--disk-image",
    "--config",
    "--output-file",
    "--output",
    "--format",
    "--width",
    "--height",
    "--metric",
    "--age",
    "--glyphs",
    "--colorscheme",
    "--color",
    "--server",
    "--endpoint",
    "--api-token-file",
    "--api-ca-file",
    "--api-config",
    "--view",
    "--index-file",
    "--query",
    "--filter",
    "--limit",
    "--cursor",
    "--results",
];

// Keep the former explicit scan forms. Without --scan, render and tui can
// be positional paths like any other name.
fn normalize_compatibility(args: &mut Vec<OsString>) {
    let Some(mode) = args.get(1).and_then(|arg| arg.to_str()) else {
        return;
    };
    let tui = mode == "tui";
    if !tui && mode != "render" {
        return;
    }
    let has_scan = args
        .iter()
        .skip(2)
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--scan" || arg.as_encoded_bytes().starts_with(b"--scan="));
    if has_scan {
        if tui {
            args[1] = "--tui".into();
        } else {
            args.remove(1);
        }
    }
}

// Prevent `.subcommand_precedence_over_arg(true)` from intercepting a positional
// path colliding with a subcommand name (e.g. a directory named `tree` or `help`)
// once a root-only flag or earlier positional has already appeared, and attach `=`
// to root value flags whose value happens to equal a subcommand name.
fn normalize_positional_subcommand_collision(args: &mut Vec<OsString>) {
    let mut saw_root_only_flag = false;
    let mut saw_positional = false;
    let mut moved_positionals: Vec<OsString> = Vec::new();
    let mut separator_index: Option<usize> = None;
    let mut index = 1;
    while let Some(arg) = args.get(index) {
        let bytes = arg.as_encoded_bytes();
        if bytes == b"--" {
            separator_index = Some(index);
            break;
        }
        if bytes.starts_with(b"-") && bytes.len() > 1 {
            if let Some(text) = arg.to_str() {
                let (flag, has_attached_value) = text
                    .split_once('=')
                    .map_or((text, false), |(flag, _)| (flag, true));
                if ROOT_ONLY_FLAGS.contains(&flag) {
                    saw_root_only_flag = true;
                }
                if !has_attached_value && ROOT_VALUE_FLAGS.contains(&flag) {
                    if let Some(value) = args.get(index + 1).and_then(|value| value.to_str())
                        && SUBCOMMAND_NAMES.contains(&value)
                    {
                        let mut attached = OsString::from(flag);
                        attached.push("=");
                        attached.push(value);
                        args[index] = attached;
                        args.remove(index + 1);
                        index += 1;
                    } else if args.get(index + 1).is_some_and(|value| value != "--") {
                        index += 2;
                    } else {
                        index += 1;
                    }
                    continue;
                }
            }
            index += 1;
            continue;
        }
        let is_subcommand_name = arg
            .to_str()
            .is_some_and(|name| SUBCOMMAND_NAMES.contains(&name));
        if !saw_positional && !saw_root_only_flag && is_subcommand_name {
            // Real subcommand invocation: do not rewrite arguments after it.
            return;
        }
        let disambiguate = is_subcommand_name && (saw_root_only_flag || saw_positional);
        saw_positional = true;
        if disambiguate {
            let trailing = &args[index + 1..];
            let has_separator = trailing.iter().any(|item| item == "--");
            let has_trailing_flags = !has_separator
                && trailing.iter().any(|item| {
                    let item = item.as_encoded_bytes();
                    item.starts_with(b"-") && item.len() > 1
                });
            if has_separator || has_trailing_flags || !moved_positionals.is_empty() {
                moved_positionals.push(args.remove(index));
                continue;
            }
            args.insert(index, OsString::from("--"));
            return;
        }
        index += 1;
    }
    if !moved_positionals.is_empty() {
        if let Some(sep) = separator_index {
            args.splice(sep + 1..sep + 1, moved_positionals);
        } else {
            args.push(OsString::from("--"));
            args.extend(moved_positionals);
        }
    }
}

// Clap can display help or an error before returning matches. Read just the
// presentation flags first so that those early exits use the requested style,
// falling back to env vars and config files when unset on the command line.
fn appearance(args: &[OsString]) -> Appearance {
    let mut cli_color = None;
    let mut cli_theme = None;
    let mut cli_config: Option<Scope> = None;
    let mut trust_repo = false;
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        let Some(arg) = arg.to_str() else { continue };
        if arg == "--" {
            break;
        }
        let (flag, attached) = arg
            .split_once('=')
            .map_or((arg, None), |(flag, value)| (flag, Some(value)));
        match flag {
            "--color" | "--colorscheme" => {
                let value = attached.or_else(|| args.next().and_then(|arg| arg.to_str()));
                match (flag, value) {
                    ("--colorscheme", Some("light")) => cli_theme = Some(Theme::Light),
                    ("--colorscheme", Some("dark")) => cli_theme = Some(Theme::Dark),
                    ("--color", Some("auto")) => cli_color = Some(ColorChoice::Auto),
                    ("--color", Some("always")) => cli_color = Some(ColorChoice::Always),
                    ("--color", Some("never")) => cli_color = Some(ColorChoice::Never),
                    _ => {}
                }
            }
            "--config" => {
                let value = attached
                    .map(OsString::from)
                    .or_else(|| args.next().cloned());
                if let Some(value) = value {
                    cli_config = Some(Scope::parse(&value));
                }
            }
            "--trust-repo-config" => {
                trust_repo = true;
            }
            _ => {}
        }
    }
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Config::startup_appearance(&cwd, cli_config.as_ref(), trust_repo, cli_color, cli_theme)
}

#[derive(Clone, Copy)]
enum Output<'a> {
    Stdout,
    Json,
    Text(&'a Path),
    Png(&'a Path, PngOptions),
}

impl<'a> Output<'a> {
    fn format(&self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Json => "json",
            Self::Text(_) => "text",
            Self::Png(..) => "png",
        }
    }

    fn resolve(
        args: &'a ArgMatches,
        metric: ByteMetric,
        configured_output: OutputFormat,
    ) -> Result<Self, String> {
        let cli_json = flag_is_set(args, "json");
        let cli_text = flag_is_set(args, "text");
        let path = args.get_one::<PathBuf>("output-file").map(PathBuf::as_path);
        let format = args.get_one::<String>("format").map(String::as_str);
        if cli_json {
            return Ok(Self::Json);
        }
        if cli_text {
            return Ok(Self::Stdout);
        }
        let extension = path.and_then(Path::extension);
        let inferred = extension.and_then(|extension| {
            if extension.eq_ignore_ascii_case("png") {
                Some("png")
            } else if extension.eq_ignore_ascii_case("txt") {
                Some("text")
            } else {
                None
            }
        });
        if let Some(extension) = extension
            && inferred.is_none()
        {
            return Err(format!(
                "unsupported output extension {extension:?}. Use .txt, .png, or an extensionless path with --format"
            ));
        }
        if let (Some(format), Some(inferred)) = (format, inferred)
            && format != inferred
        {
            return Err(format!(
                "--format {format} conflicts with the output file extension ({inferred})"
            ));
        }
        let width = args.get_one::<u32>("width").copied();
        let height = args.get_one::<u32>("height").copied();
        match (format.or(inferred), path) {
            (Some("png"), Some(path)) => {
                let (default_width, default_height) = PngOptions::default().dimensions();
                let options = PngOptions::new(
                    width.unwrap_or(default_width),
                    height.unwrap_or(default_height),
                )
                .map_err(|error| error.to_string())?
                .with_requested_metric(metric);
                Ok(Self::Png(path, options))
            }
            (Some("png"), None) => Err("--format png requires --output-file PATH".into()),
            _ if width.is_some() || height.is_some() => {
                Err("--width and --height apply to PNG output".into())
            }
            (_, Some(path)) => Ok(Self::Text(path)),
            (_, None) if configured_output == OutputFormat::Json => Ok(Self::Json),
            (_, None) => Ok(Self::Stdout),
        }
    }
}

pub(crate) fn report_scan(snapshot: &Snapshot, appearance: Appearance) {
    let root = snapshot.root();
    if root.coverage != Coverage::Complete {
        diagnostic(
            appearance,
            StyleRole::Warning,
            &format!(
                "scan of {:?} has {} coverage",
                snapshot.display_path(root),
                root.coverage.as_str()
            ),
        );
    }
    for issue in snapshot.issues() {
        diagnostic(
            appearance,
            StyleRole::Warning,
            &format!("{:?}: {}", issue.path, issue.message),
        );
    }
}

fn escape_controls(message: &str) -> String {
    let mut safe_message = String::with_capacity(message.len());
    for ch in message.chars() {
        if ch.is_control() {
            safe_message.extend(ch.escape_default());
        } else {
            safe_message.push(ch);
        }
    }
    safe_message
}

pub(crate) fn diagnostic(appearance: Appearance, role: StyleRole, message: &str) {
    let safe_message = escape_controls(message);
    process_log::record(&format!("error: {safe_message}"));
    let stderr = io::stderr();
    let palette = appearance.palette(&stderr);
    let style = palette.anstyle(role);
    let _ = writeln!(
        palette.stream(stderr.lock(), appearance.color),
        "{style}zdirstat:{style:#} {safe_message}"
    );
}

fn render(
    snapshot: &Snapshot,
    output: Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
) -> Result<(), FrameError> {
    let format = output.format();
    let attributes = [KeyValue::new("output.format", format)];
    let operation = telemetry::operation_with_attributes("render.output", &attributes);
    let started_render = Instant::now();
    let result = render_inner(snapshot, output, metric, age_source, glyphs, appearance);
    let render_ms = started_render.elapsed().as_secs_f64() * 1000.0;
    zdirstat::profile::record_snapshot_totals(snapshot);
    zdirstat::profile::update(|p| {
        p.render_ms = render_ms;
    });
    if let Ok(Some(bytes)) = &result
        && telemetry::enabled()
    {
        static SIZE: ProcessU64Histogram = ProcessU64Histogram::new(
            telemetry::INSTRUMENTATION_SCOPE,
            "zdirstat.output.size",
            "By",
        );
        SIZE.record(*bytes, &attributes);
    }
    operation.finish_result(&result);
    result.map(|_| ())
}

fn render_inner(
    snapshot: &Snapshot,
    output: Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
) -> Result<Option<u64>, FrameError> {
    let root = snapshot.root().id;
    if matches!(output, Output::Json) {
        let stdout = io::stdout();
        json_output::write_snapshot_json(&mut stdout.lock(), snapshot, metric, age_source)?;
        return Ok(None);
    }
    if let Output::Png(path, options) = output {
        let layout = Treemap::with_minimum_footprint(48, 30)
            .with_age_source(age_source)
            .layout(
                snapshot,
                LayoutRequest {
                    root,
                    metric,
                    bounds: options.map_bounds(),
                },
            )?;
        write_png_file(path, snapshot, &layout, options, |role| {
            png_style(appearance, role)
        })?;
        return Ok(telemetry::enabled()
            .then(|| std::fs::metadata(path).ok())
            .flatten()
            .map(|file| file.len()));
    }

    let stdout = io::stdout();
    let (size, pixels) = if matches!(output, Output::Stdout) && stdout.is_terminal() {
        terminal_viewport()
    } else {
        ((80, 24), None)
    };
    let metrics = TerminalMetrics::from_viewport(size.0, size.1, pixels);
    let (width, height) = cli_map_size(
        size,
        matches!(output, Output::Stdout) && stdout.is_terminal(),
    );
    let clip = CellRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    let layout = metrics.treemap().with_age_source(age_source).layout(
        snapshot,
        LayoutRequest {
            root,
            metric,
            bounds: metrics.bounds(width, height),
        },
    )?;
    let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
    let text = TerminalText { glyphs };
    if let Output::Text(path) = output {
        let content = text.render(snapshot, &layout, &frame, clip, metric);
        write_text_file(path, &content).map_err(|error| format!("write text {path:?}: {error}"))?;
        Ok(Some(content.len() as u64))
    } else {
        let palette = appearance.palette(&stdout);
        let content = text.render_styled(
            snapshot,
            &layout,
            &frame,
            clip,
            metric,
            (
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            ),
        );
        let mut stream = palette.stream(stdout.lock(), appearance.color);
        match stream
            .write_all(content.as_bytes())
            .and_then(|()| stream.flush())
        {
            Ok(()) => Ok(Some(content.len() as u64)),
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(None),
            Err(error) => Err(format!("write stdout: {error}").into()),
        }
    }
}

/// Render an existing local index without materializing its full snapshot.
fn render_local_index_streamed(
    options: &ArgMatches,
    requested: &Path,
    output: Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
) -> Result<(), FrameError> {
    use zdirstat::{
        index::source::LocalIndexSource,
        loading::{LoadingKind, LoadingSource},
    };
    let (progress, animation) = api_cli::loading(options, LoadingKind::LocalIndex);
    let source = LocalIndexSource {
        database: api_cli::local_database(options)?,
        requested: local_input::expand_home(requested)?,
    };
    if let Output::Text(path) | Output::Png(path, _) = &output
        && std::fs::canonicalize(path)
            .ok()
            .zip(std::fs::canonicalize(&source.database).ok())
            .is_some_and(|(destination, database)| destination == database)
    {
        return Err("output path refers to the index database".into());
    }
    let cancelled = || LoadingSource::is_cancelled(progress.as_ref());
    let fetch_started = Instant::now();
    let (read, root, entry) = source.open_pinned(&cancelled)?;
    let issues = read.scoped_scan_issues(&root, &entry.entry.path, &cancelled)?;
    let (size, pixels) = if matches!(output, Output::Stdout) && io::stdout().is_terminal() {
        terminal_viewport()
    } else {
        ((80, 24), None)
    };
    let metrics = TerminalMetrics::from_viewport(size.0, size.1, pixels);
    let clip = CellRect {
        left: 0,
        top: 0,
        right: size.0,
        bottom: size.1,
    };
    let (treemap, bounds) = match &output {
        Output::Png(_, options) => (
            Treemap::with_minimum_footprint(48, 30),
            options.map_bounds(),
        ),
        _ => (metrics.treemap(), metrics.bounds(size.0, size.1)),
    };
    let request = LayoutRequest {
        root: entry.entry.id,
        metric,
        bounds,
    };
    let projection = treemap
        .with_age_source(age_source)
        .layout_streamed_tree_reporting(
            read,
            root,
            request,
            StagedTreeLimits {
                max_children: u32::MAX,
                max_retained: 100_000,
            },
            &cancelled,
            progress.as_ref(),
        )?;
    let fetch_ms = fetch_started.elapsed().as_secs_f64() * 1000.0;
    zdirstat::profile::record_entry_totals(&entry.entry);
    let transferred = projection.entries.len() as u64;
    let files_reused = entry.entry.descendants.files;
    zdirstat::profile::update(|p| {
        p.mode = "local_index_o1".into();
        p.scan_method = "indexed".into();
        p.db_hit = true;
        p.o1_fast_path = true;
        p.server_fetch_ms = fetch_ms;
        p.server_entries_transferred = transferred;
        p.files_reused = files_reused;
    });
    progress.finish();
    drop(animation);
    if entry.entry.coverage != Coverage::Complete {
        diagnostic(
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
        diagnostic(
            appearance,
            StyleRole::Warning,
            &format!("{:?}: {}", issue.path, issue.message),
        );
    }
    render_paged_map(
        projection, output, metric, age_source, glyphs, appearance, metrics, clip,
    )
}

/// Render local direct-MFT data without building a full per-file snapshot.
fn render_local_mft_streamed(
    options: &ArgMatches,
    requested: &Path,
    output: Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
) -> Result<(), FrameError> {
    use zdirstat::loading::LoadingKind;
    let (progress, animation) = api_cli::loading(options, LoadingKind::LocalMftRoot);
    let database = api_cli::local_database(options)?;
    if let Output::Text(path) | Output::Png(path, _) = &output
        && std::fs::canonicalize(path)
            .ok()
            .zip(std::fs::canonicalize(&database).ok())
            .is_some_and(|(destination, database)| destination == database)
    {
        return Err("output path refers to the index database".into());
    }
    let root = std::path::absolute(local_input::expand_home(requested)?)?;
    let mut direct = zdirstat::api::LocalDirectMft::open(&root)
        .map_err(|error| format!("cannot open local MFT for {root:?}: {error}"))?;
    let result = build_direct_map(
        &direct.client(),
        direct.root(),
        &output,
        metric,
        age_source,
        progress.as_ref(),
    );
    let (projection, metrics, clip) = result.map_err(|error| {
        let reason = direct.failure().unwrap_or_else(|| error.to_string());
        format!("cannot read local MFT for {root:?}: {reason}. If raw volume access requires elevated privileges, use --server HOST --indexed with an elevated service")
    })?;
    drop(animation);
    diagnostic(
        appearance,
        StyleRole::Warning,
        &format!("scan of {root:?} has partial coverage"),
    );
    render_paged_map(
        projection, output, metric, age_source, glyphs, appearance, metrics, clip,
    )
}

struct DirectRender<'a> {
    output: Output<'a>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
}

pub(crate) fn select_direct_server(
    config: &zdirstat::config::Config,
    options: &ArgMatches,
    root: &Path,
) -> Result<Option<(zdirstat::api::Client, PathBuf)>, FrameError> {
    let client = api_cli::client(config, options)?;
    let requested = std::path::absolute(local_input::expand_home(root)?)?;
    let canonical = dunce::canonicalize(&requested).unwrap_or_else(|_| requested.clone());
    let selected = if api_cli::direct_service_supports(&client, &requested) {
        Some(requested)
    } else if canonical != requested && api_cli::direct_service_supports(&client, &canonical) {
        Some(canonical)
    } else {
        None
    };
    Ok(selected.map(|root| (client, root)))
}

fn build_direct_map(
    client: &zdirstat::api::Client,
    root: &Path,
    output: &Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    progress: &dyn zdirstat::loading::LoadingReporter,
) -> Result<(zdirstat::map::PagedTreeLayout, TerminalMetrics, CellRect), FrameError> {
    let (treemap, bounds, metrics, clip) = direct_geometry(output);
    let projection = tui::layout_direct_existing(
        client,
        root,
        &treemap.with_age_source(age_source),
        tui::DirectMapOptions {
            metric,
            bounds,
            limits: StagedTreeLimits {
                max_children: u32::MAX,
                max_retained: 100_000,
            },
        },
        progress,
    )?;
    Ok((projection, metrics, clip))
}

fn direct_geometry(
    output: &Output<'_>,
) -> (
    Treemap,
    zdirstat::map::LayoutRect,
    TerminalMetrics,
    CellRect,
) {
    let (size, pixels) = if matches!(output, Output::Stdout) && io::stdout().is_terminal() {
        terminal_viewport()
    } else {
        ((80, 24), None)
    };
    let metrics = TerminalMetrics::from_viewport(size.0, size.1, pixels);
    let clip = CellRect {
        left: 0,
        top: 0,
        right: size.0,
        bottom: size.1,
    };
    let (treemap, bounds) = match output {
        Output::Png(_, options) => (
            Treemap::with_minimum_footprint(48, 30),
            options.map_bounds(),
        ),
        _ => (metrics.treemap(), metrics.bounds(size.0, size.1)),
    };
    (treemap, bounds, metrics, clip)
}

fn render_remote_fresh_mft(
    options: &ArgMatches,
    root: &Path,
    client: &zdirstat::api::Client,
    render: DirectRender<'_>,
    interactive: bool,
) -> Result<(), FrameError> {
    let DirectRender {
        output,
        metric,
        age_source,
        glyphs,
        appearance,
    } = render;
    let mut preview = interactive
        .then(|| {
            cli_preview::CliPreview::new(
                metric,
                age_source,
                glyphs,
                appearance,
                zdirstat::loading::LoadingKind::Files,
                true,
            )
        })
        .flatten();
    let cancellation = preview.as_ref().map(|preview| preview.cancellation_token());
    let (progress, animation) = api_cli::loading_with_cancellation(
        options,
        zdirstat::loading::LoadingKind::RemoteMftRoot,
        cancellation,
    );
    let (treemap, bounds, metrics, clip) = direct_geometry(&output);
    let map_options = tui::DirectMapOptions {
        metric,
        bounds,
        limits: StagedTreeLimits {
            max_children: u32::MAX,
            max_retained: 100_000,
        },
    };
    let treemap = treemap.with_age_source(age_source);
    let mut preview_error = None;
    let projection = if let Some(preview) = preview.as_mut() {
        let mut publish = |frame: Option<tui::FreshPreviewFrame>| match match frame {
            Some(tui::FreshPreviewFrame::Snapshot(snapshot)) => preview.draw(&snapshot),
            Some(tui::FreshPreviewFrame::Paged(projection)) => preview.draw_paged(&projection),
            None => preview.clear(),
        } {
            Ok(()) => std::ops::ControlFlow::Continue(()),
            Err(error) => {
                preview_error = Some(error);
                std::ops::ControlFlow::Break(())
            }
        };
        tui::layout_direct_fresh_with_preview(
            client,
            root,
            &treemap,
            map_options,
            progress.as_ref(),
            metrics.bounds(clip.right, clip.bottom.saturating_sub(1)),
            &mut publish,
        )
    } else {
        tui::layout_direct_fresh(client, root, &treemap, map_options, progress.as_ref())
    };
    drop(preview);
    drop(animation);
    if let Some(error) = preview_error {
        return Err(error);
    }
    let projection = projection?;
    diagnostic(
        appearance,
        StyleRole::Warning,
        &format!("scan of {root:?} has partial coverage"),
    );
    render_paged_map(
        projection, output, metric, age_source, glyphs, appearance, metrics, clip,
    )
}

fn render_remote_mft_streamed(
    options: &ArgMatches,
    root: &Path,
    client: &zdirstat::api::Client,
    render: DirectRender<'_>,
) -> Result<(), FrameError> {
    let DirectRender {
        output,
        metric,
        age_source,
        glyphs,
        appearance,
    } = render;
    let (progress, animation) =
        api_cli::loading(options, zdirstat::loading::LoadingKind::RemoteMftRoot);
    let (projection, metrics, clip) =
        build_direct_map(client, root, &output, metric, age_source, progress.as_ref())?;
    drop(animation);
    diagnostic(
        appearance,
        StyleRole::Warning,
        &format!("scan of {root:?} has partial coverage"),
    );
    render_paged_map(
        projection, output, metric, age_source, glyphs, appearance, metrics, clip,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "paged map rendering requires layout, output, metric, age, glyphs, and viewport"
)]
fn render_paged_map(
    projection: zdirstat::map::PagedTreeLayout,
    output: Output<'_>,
    metric: ByteMetric,
    age_source: AgeSource,
    glyphs: Glyphs,
    appearance: Appearance,
    metrics: TerminalMetrics,
    clip: CellRect,
) -> Result<(), FrameError> {
    let started_render = Instant::now();
    if matches!(output, Output::Json) {
        let stdout = io::stdout();
        let result =
            json_output::write_paged_json(&mut stdout.lock(), &projection, metric, age_source);
        let render_ms = started_render.elapsed().as_secs_f64() * 1000.0;
        zdirstat::profile::update(|p| {
            p.render_ms = render_ms;
        });
        return result;
    }
    let frame = TerminalFrame::quantize(&projection.layout, metrics, TerminalViewport::new(clip));
    let text = TerminalText { glyphs };
    let result: Result<(), FrameError> = match output {
        Output::Json => unreachable!("handled above"),
        Output::Text(path) => {
            let content = text.render(&projection, &projection.layout, &frame, clip, metric);
            write_text_file(path, &content)
                .map_err(|error| format!("write text {path:?}: {error}").into())
        }
        Output::Stdout => {
            let stdout = io::stdout();
            let appearance = Appearance {
                theme: Some(appearance.resolve_cli()),
                ..appearance
            };
            let palette = appearance.palette(&stdout);
            let content = text.render_styled(
                &projection,
                &projection.layout,
                &frame,
                clip,
                metric,
                (
                    |role| palette.anstyle(role),
                    |color| palette.size_anstyle(color),
                ),
            );
            let mut stream = palette.stream(stdout.lock(), appearance.color);
            match stream
                .write_all(content.as_bytes())
                .and_then(|()| stream.flush())
            {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                Err(error) => Err(format!("write stdout: {error}").into()),
            }
        }
        Output::Png(path, options) => {
            write_png_file(path, &projection, &projection.layout, options, |role| {
                png_style(appearance, role)
            })
            .map_err(Into::into)
        }
    };
    let render_ms = started_render.elapsed().as_secs_f64() * 1000.0;
    zdirstat::profile::update(|p| {
        p.render_ms = render_ms;
    });
    result
}

fn png_style(appearance: Appearance, role: StyleRole) -> PngStyle {
    let style = appearance.theme.unwrap_or_default().png_style(role);
    if appearance.color == ColorChoice::Never {
        let gray = |[r, g, b]: [u8; 3]| {
            [(u16::from(r) * 54 + u16::from(g) * 183 + u16::from(b) * 19).div_euclid(256) as u8; 3]
        };
        PngStyle {
            ink: gray(style.ink),
            fill: gray(style.fill),
        }
    } else {
        style
    }
}

fn local_index_snapshot_limit(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if matches!(
            cause.downcast_ref::<zdirstat::index::Error>(),
            Some(zdirstat::index::Error::LimitExceeded {
                operation: "scoped snapshot",
                ..
            })
        ) || zdirstat::scan::preview::is_index_preview_limit(cause)
        {
            return true;
        }
        current = cause.source();
    }
    false
}

pub(crate) fn direct_snapshot_limit(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if matches!(
            cause.downcast_ref::<zdirstat::api::Error>(),
            Some(zdirstat::api::Error::DirectSnapshotLimit)
        ) {
            return true;
        }
        current = cause.source();
    }
    false
}

fn direct_refresh_can_fallback(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if matches!(
            cause.downcast_ref::<zdirstat::api::Error>(),
            Some(
                zdirstat::api::Error::DirectUnavailable
                    | zdirstat::api::Error::DirectRestartFailed(_)
                    | zdirstat::api::Error::DirectResnapshot
            )
        ) {
            return true;
        }
        current = cause.source();
    }
    false
}

fn direct_refresh_cancelled(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(cause) = current {
        if matches!(
            cause.downcast_ref::<zdirstat::api::Error>(),
            Some(zdirstat::api::Error::Cancelled)
        ) || cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::Interrupted)
        {
            return true;
        }
        current = cause.source();
    }
    false
}

type Dimensions = (u16, u16);

fn terminal_viewport() -> (Dimensions, Option<Dimensions>) {
    use crossterm::terminal;
    if let Ok(window) = terminal::window_size()
        && window.columns > 0
        && window.rows > 0
    {
        return (
            (window.columns, window.rows),
            Some((window.width, window.height)),
        );
    }
    (terminal::size().unwrap_or((80, 24)), None)
}

fn write_text_file(path: &Path, content: &str) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let mut file = tempfile::NamedTempFile::new_in(parent.unwrap_or(Path::new(".")))?;
    file.write_all(content.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn render_clap_error(mut error: clap_builder::Error, appearance: Appearance) {
    let stderr = io::stderr();
    let error_palette = appearance.palette(&stderr);
    // Escape user input before Clap adds styles and diagnostic newlines.
    let escaped: Vec<_> = error
        .context()
        .filter_map(|(kind, value)| match value {
            ContextValue::String(value) => {
                Some((kind, ContextValue::String(escape_controls(value))))
            }
            ContextValue::Strings(values) => Some((
                kind,
                ContextValue::Strings(values.iter().map(|value| escape_controls(value)).collect()),
            )),
            _ => None,
        })
        .collect();
    for (kind, value) in escaped {
        error.insert(kind, value);
    }
    let _ = write!(
        error_palette.stream(stderr.lock(), appearance.color),
        "{}",
        error.render().ansi()
    );
}

fn main() -> ExitCode {
    let started = Instant::now();
    let mut args: Vec<_> = env::args_os().collect();
    let tls_password = api_cli::redact_password(&mut args);
    normalize_compatibility(&mut args);
    normalize_positional_subcommand_collision(&mut args);
    let appearance = appearance(&args);
    let stdout = io::stdout();
    let stderr = io::stderr();
    let output_palette = appearance.palette(&stdout);
    let error_palette = appearance.palette(&stderr);
    let parsed = command()
        .styles(output_palette.clap_styles())
        .try_get_matches_from(&args);
    let matches = match parsed {
        Ok(matches) => matches,
        Err(error) if !error.use_stderr() => {
            let _ = write!(
                output_palette.stream(stdout.lock(), appearance.color),
                "{}",
                error.render().ansi()
            );
            return launch(Mode::Cli, "help", started, || ExitCode::SUCCESS);
        }
        Err(_) => {
            let error = command()
                .styles(error_palette.clap_styles())
                .try_get_matches_from(&args)
                .expect_err("same command with different styles must return the same error");
            let error_kind = error.kind();
            render_clap_error(error, appearance);
            return launch(Mode::Cli, "argument_error", started, || {
                process_log::record(&format!("argument error: {error_kind:?}"));
                ExitCode::from(2)
            });
        }
    };
    let (mode, route) = route(&matches);
    launch(mode, route, started, || {
        dispatch(&matches, appearance, tls_password)
    })
}

fn route(matches: &ArgMatches) -> (Mode, &'static str) {
    match matches.subcommand() {
        Some(("server", _)) => (Mode::ForegroundServer, "server"),
        Some(("daemon" | "service", daemon)) if daemon.subcommand().is_none() => {
            (Mode::Daemon, "daemon")
        }
        Some(("daemon" | "service", _)) => (Mode::Cli, "daemon_control"),
        Some(("index", _)) => (Mode::Cli, "index"),
        Some(("config", _)) => (Mode::Cli, "config"),
        Some(("cleanup", cleanup)) => (
            Mode::Cli,
            if cleanup.get_flag("candidates") {
                "candidates"
            } else {
                "cleanup"
            },
        ),
        Some(("tree", _)) => (Mode::Cli, "tree"),
        _ => {
            let interactive = matches.get_flag("tui");
            let mode = if interactive { Mode::Tui } else { Mode::Cli };
            let route = if matches.contains_id("view") {
                match matches.get_one::<String>("view").map(String::as_str) {
                    Some("list") => "list",
                    Some("locate") => "locate",
                    _ => "search",
                }
            } else if matches.get_flag("volumes") {
                "volumes"
            } else if matches.get_one::<bool>("indexed") == Some(&true) {
                "indexed"
            } else if interactive {
                "map"
            } else {
                "render"
            };
            (mode, route)
        }
    }
}

fn launch(
    mode: Mode,
    route: &'static str,
    started: Instant,
    dispatch: impl FnOnce() -> ExitCode,
) -> ExitCode {
    zdirstat::profile::init();
    process_log::initialize(mode);
    process_log::record(&format!("started: {route}"));
    let launch_env = std::env::current_dir()
        .ok()
        .and_then(|cwd| Environment::capture().with_dotenv_dir(&cwd).ok())
        .unwrap_or_else(Environment::capture);
    let runtime = telemetry::initialize(mode, &launch_env);
    let attributes = [KeyValue::new("command.name", route)];
    let operation = telemetry::operation_with_attributes("cli.command", &attributes);
    operation.event(Severity::Info, "command.started", &attributes);
    if telemetry::enabled() {
        static STARTUP: ProcessF64Histogram = ProcessF64Histogram::new(
            telemetry::INSTRUMENTATION_SCOPE,
            "zdirstat.startup.duration",
            "s",
        );
        STARTUP.record(started.elapsed().as_secs_f64(), &attributes);
    }
    let exit = {
        let _parent = operation.attach();
        dispatch()
    };
    let outcome = if exit == ExitCode::SUCCESS {
        Outcome::Success
    } else {
        Outcome::Error
    };
    operation.event(
        Severity::Info,
        "command.completed",
        &[
            KeyValue::new("command.name", route),
            KeyValue::new("operation.outcome", outcome.as_str()),
        ],
    );
    operation.finish(outcome);
    telemetry::shutdown(runtime);
    process_log::record(if exit == ExitCode::SUCCESS {
        "completed: success"
    } else {
        "completed: failure"
    });
    zdirstat::profile::write_if_enabled();
    exit
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanMode {
    LocalScan,
    LocalExisting,
    ServerExisting,
    LocalRefresh,
    ServerRefresh,
    ServerLive,
}

pub(crate) fn select_scan_mode(
    explicit: Option<bool>,
    server: bool,
    local_database: bool,
    refresh: bool,
    probe: impl FnOnce() -> bool,
) -> Result<ScanMode, &'static str> {
    if refresh {
        return match (explicit, server) {
            (Some(true), true) => Ok(ScanMode::ServerRefresh),
            (Some(true), false) => Ok(ScanMode::LocalRefresh),
            _ => Err("--refresh-index requires --indexed=true"),
        };
    }
    match (explicit, server, local_database) {
        (Some(false), true, _) => Err("--indexed=false conflicts with --server"),
        (Some(false), false, true) => Ok(ScanMode::LocalRefresh),
        (Some(false), false, false) => Ok(ScanMode::LocalScan),
        (Some(true), true, _) => Ok(ScanMode::ServerLive),
        (Some(true), false, true) => Ok(ScanMode::LocalExisting),
        (Some(true), false, false) => Ok(if probe() {
            ScanMode::ServerLive
        } else {
            ScanMode::LocalExisting
        }),
        (None, false, true) => Ok(ScanMode::LocalRefresh),
        (None, true, _) => Ok(ScanMode::ServerLive),
        (None, false, false) => Ok(if probe() {
            ScanMode::ServerLive
        } else {
            ScanMode::LocalScan
        }),
    }
}

fn dispatch(
    matches: &ArgMatches,
    appearance: Appearance,
    tls_password: Option<zeroize::Zeroizing<Vec<u8>>>,
) -> ExitCode {
    let stdout = io::stdout();
    if let Some(("config", config)) = matches.subcommand() {
        return config_cli::finish(config, |message| {
            diagnostic(appearance, StyleRole::Error, message)
        });
    }
    if let Some(("server", server)) = matches.subcommand() {
        return finish(api_cli::server(server, tls_password), appearance);
    }
    if let Some(("index", index)) = matches.subcommand() {
        return finish(index_cli::run(index), appearance);
    }
    if let Some(("service", service)) = matches.subcommand() {
        return finish(service_cli::run(service), appearance);
    }
    if let Some(("daemon", daemon)) = matches.subcommand() {
        return finish(daemon_cli::run(daemon), appearance);
    }
    if let Some(("cleanup", cleanup)) = matches.subcommand() {
        let settings = match config_cli::startup(cleanup)
            .and_then(|config| Ok(config.settings(config_cli::explicit_scope(cleanup).as_ref())?))
        {
            Ok(settings) => settings,
            Err(error) => return finish(Err(error), appearance),
        };
        let appearance = resolve_effective_appearance(cleanup, &settings);
        let output_format = resolve_effective_output(cleanup, settings.output);
        if cleanup.get_flag("candidates") {
            let root = cleanup
                .get_one::<PathBuf>("candidate-root")
                .or_else(|| cleanup.get_one::<PathBuf>("root"))
                .map_or_else(|| Path::new("."), PathBuf::as_path);
            let result =
                candidate_cli::report(cleanup, root, |snapshot| report_scan(snapshot, appearance))
                    .and_then(|report| {
                        candidate_cli::write(cleanup, &report, &mut stdout.lock(), output_format)
                    });
            return finish(result, appearance);
        }
        return finish(
            cleanup_cli::run(cleanup, &mut stdout.lock(), output_format),
            appearance,
        );
    }
    if let Some(("tree", tree)) = matches.subcommand() {
        let stderr = io::stderr();
        let error_palette = appearance.palette(&stderr);
        let effective =
            match tree_cli::merge_root_options(matches, tree, error_palette.clap_styles()) {
                Ok(effective) => effective,
                Err(error) => {
                    render_clap_error(error, appearance);
                    return ExitCode::from(2);
                }
            };
        let settings = match config_cli::startup(&effective).and_then(|config| {
            Ok(config.settings(config_cli::explicit_scope(&effective).as_ref())?)
        }) {
            Ok(settings) => settings,
            Err(error) => return finish(Err(error), appearance),
        };
        let appearance = resolve_effective_appearance(&effective, &settings);
        return finish(tree_cli::run(&effective, appearance, &settings), appearance);
    }
    let options = matches;
    let startup_config = match config_cli::startup(options) {
        Ok(config) => config,
        Err(error) => return finish(Err(error), appearance),
    };
    let settings = match startup_config.settings(config_cli::explicit_scope(options).as_ref()) {
        Ok(settings) => settings,
        Err(error) => return finish(Err(error.into()), appearance),
    };
    let appearance = resolve_effective_appearance(options, &settings);
    let output_palette = appearance.palette(&stdout);
    let output_format = resolve_effective_output(options, settings.output);
    let root = options
        .get_one::<PathBuf>("path")
        .or_else(|| options.get_one::<PathBuf>("scan"))
        .map_or_else(|| Path::new("."), PathBuf::as_path);
    let metric = if cli_value_present(options, "metric") {
        match options.get_one::<String>("metric").map(String::as_str) {
            Some("apparent") => ByteMetric::Apparent,
            _ => ByteMetric::Allocated,
        }
    } else {
        settings.metric
    };
    let age_source = if cli_value_present(options, "age") {
        match options.get_one::<String>("age").map(String::as_str) {
            Some("birth") => AgeSource::Birth,
            _ => AgeSource::Modification,
        }
    } else {
        settings.age
    };
    let glyphs = resolve_effective_glyphs(
        options,
        settings.glyphs,
        options.get_flag("tui")
            || (options.get_one::<PathBuf>("output-file").is_none() && io::stdout().is_terminal()),
    );
    let tui_icon_style = match settings.icons {
        IconPreference::Nerd => Some(IconStyle::Nerd),
        IconPreference::Emoji => Some(IconStyle::Emoji),
        IconPreference::Ascii => Some(IconStyle::Ascii),
        IconPreference::Auto | IconPreference::Always | IconPreference::Never => None,
    };
    let map_options = tui::Options {
        metric,
        age_source,
        glyphs,
        icon_style: tui_icon_style,
        mouse: !options.get_flag("no-mouse") && settings.mouse,
        read_only: options.get_flag("read-only") || settings.read_only,
        ..tui::Options::default()
    };
    let fps = options
        .get_one::<std::num::NonZeroU16>("fps")
        .copied()
        .unwrap_or(settings.fps);
    if let Some(roots) = options.get_many::<PathBuf>("root") {
        let result = (|| {
            let config = config_cli::startup(options)?;
            let mut snapshots = Vec::new();
            for path in roots {
                let snapshot = local_input::open_with_ntfs_and_glyphs(
                    path,
                    resolve_requested_scan_method_mft_with_default(
                        options,
                        path,
                        settings.scan_method,
                    ),
                    glyphs == Glyphs::Utf8,
                )?;
                report_scan(&snapshot, appearance);
                let native = snapshot.display_path(snapshot.root());
                if !snapshots
                    .iter()
                    .any(|other: &Snapshot| other.display_path(other.root()) == native)
                {
                    snapshots.push(snapshot);
                }
            }
            let reconcile = options
                .get_flag("refresh-index")
                .then(|| api_cli::client(&config, options))
                .transpose()?;
            tui::run_local_appearance(
                &snapshots,
                map_options,
                TerminalMapSource::new(output_palette),
                config,
                config_cli::scope(options),
                output_palette,
                fps,
                reconcile,
                appearance,
            )
        })();
        return finish(result, appearance);
    }
    if options.contains_id("view") {
        return finish(
            query_cli::run(options, map_options, output_palette, fps, output_format),
            appearance,
        );
    }
    if options.get_flag("volumes") {
        let paths: Vec<_> = options
            .get_many::<PathBuf>("disk-image")
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        let report = volumes::inspect(&paths);
        let result = if options.get_flag("tui") {
            config_cli::startup(options).and_then(|config| {
                let vim = config.open(config_cli::scope(options))?.vim_bindings()?;
                tui::run_volumes_at(&report, glyphs, output_palette, vim, fps)
            })
        } else if output_format == OutputFormat::Json {
            json_output::write_volumes_json(&mut stdout.lock(), &report)
        } else {
            let mut stdout = stdout.lock();
            report
                .lines(glyphs)
                .into_iter()
                .try_for_each(|line| writeln!(stdout, "{line}"))
                .map_err(Into::into)
        };
        return finish(result, appearance);
    }
    let explicit_indexed = options.get_one::<bool>("indexed").copied();
    if explicit_indexed == Some(false)
        && (options.get_flag("local-file-actions")
            || options.get_flag("trust-local-cleanup-index")
            || options.contains_id("trust-local-cleanup-root"))
    {
        return finish(
            Err("indexed-only file and cleanup options require --indexed=true".into()),
            appearance,
        );
    }
    let explicit_server = options.get_one::<String>("server").is_some()
        || options.get_one::<String>("endpoint").is_some();
    let mode = match select_scan_mode(
        explicit_indexed,
        explicit_server,
        options.get_one::<PathBuf>("index-file").is_some(),
        options.get_flag("refresh-index"),
        || {
            if options.get_flag("refresh-index")
                || (root.is_file() && explicit_indexed != Some(true))
            {
                return false;
            }
            config_cli::startup(options)
                .is_ok_and(|config| api_cli::service_is_live(&config, options, root))
        },
    ) {
        Ok(mode) => mode,
        Err(error) => return finish(Err(error.into()), appearance),
    };
    let indexed = mode == ScanMode::ServerLive;
    if options.get_flag("tui") && mode == ScanMode::ServerRefresh {
        let result = (|| {
            let config = config_cli::startup(options)?;
            let client = api_cli::client(&config, options)?;
            let root = std::path::absolute(local_input::expand_home(root)?)?;
            let root = std::fs::canonicalize(&root).unwrap_or(root);
            let local_files = options
                .get_flag("local-file-actions")
                .then(|| local_input::resolve_directory(&root))
                .transpose()?;
            let cleanup_root = options
                .get_flag("trust-local-cleanup-index")
                .then(|| local_input::resolve_directory(&root))
                .transpose()?;
            let cleanup_roots = options
                .get_many::<PathBuf>("trust-local-cleanup-root")
                .into_iter()
                .flatten()
                .map(|path| std::path::absolute(local_input::expand_home(path)?))
                .collect::<std::io::Result<Vec<_>>>()?;
            tui::run_remote_refresh(
                client,
                root,
                local_files,
                cleanup_root,
                cleanup_roots,
                map_options,
                TerminalMapSource::new(output_palette),
                config,
                config_cli::scope(options),
                output_palette,
                fps,
                appearance,
            )
        })();
        return finish(result, appearance);
    }
    if options.get_flag("tui") && mode == ScanMode::LocalExisting && !root.is_file() {
        let result = (|| {
            let config = config_cli::startup(options)?;
            let database = api_cli::local_database(options)?;
            let requested = std::path::absolute(local_input::expand_home(root)?)?;
            if api_cli::use_local_mft(options, &requested)? {
                if options.get_flag("local-file-actions")
                    || options.get_flag("trust-local-cleanup-index")
                    || options
                        .get_many::<PathBuf>("trust-local-cleanup-root")
                        .is_some()
                {
                    return Err("local direct MFT views do not support file or cleanup actions; use a committed index".into());
                }
                let direct = zdirstat::api::LocalDirectMft::open(&requested)?;
                return tui::run_direct_appearance(
                    direct.client(),
                    direct.root().to_owned(),
                    false,
                    map_options,
                    TerminalMapSource::new(output_palette),
                    config,
                    config_cli::scope(options),
                    output_palette,
                    fps,
                    appearance,
                );
            }
            let cleanup_roots = options
                .get_many::<PathBuf>("trust-local-cleanup-root")
                .into_iter()
                .flatten()
                .map(|path| std::path::absolute(local_input::expand_home(path)?))
                .collect::<std::io::Result<Vec<_>>>()?;
            let access = tui::LocalIndexAccess {
                file_actions: options.get_flag("local-file-actions"),
                trust_index: options.get_flag("trust-local-cleanup-index"),
                cleanup_roots,
                resolve: |path| {
                    local_input::resolve_directory(path).map_err(|error| error.to_string())
                },
            };
            tui::run_local_existing(
                requested,
                database,
                access,
                map_options,
                TerminalMapSource::new(output_palette),
                config,
                config_cli::scope(options),
                output_palette,
                fps,
                appearance,
            )
        })();
        return finish(result, appearance);
    }
    if options.get_flag("tui")
        && matches!(mode, ScanMode::LocalScan | ScanMode::LocalRefresh)
        && !root.is_file()
    {
        let result = (|| {
            let config = config_cli::startup(options)?;
            let root = if matches!(mode, ScanMode::LocalScan | ScanMode::LocalRefresh) {
                local_input::resolve_directory(root)?
            } else {
                std::path::absolute(local_input::expand_home(root)?)?
            };
            let database = (mode != ScanMode::LocalScan)
                .then(|| api_cli::local_database(options))
                .transpose()?;
            let ntfs_mft =
                resolve_scan_method_mft_with_default(options, &root, settings.scan_method);
            tui::run_local_scanning(
                root,
                database,
                mode == ScanMode::LocalRefresh,
                ntfs_mft,
                map_options,
                TerminalMapSource::new(output_palette),
                config,
                config_cli::scope(options),
                output_palette,
                fps,
                None,
                appearance,
            )
        })();
        return finish(result, appearance);
    }
    if options.get_flag("tui") && (indexed || mode == ScanMode::ServerExisting) {
        let result = (|| {
            let config = config_cli::startup(options)?;
            let client = api_cli::client(&config, options)?;
            let root = std::path::absolute(local_input::expand_home(root)?)?;
            let canonical = dunce::canonicalize(&root).unwrap_or_else(|_| root.clone());
            let local_files = options
                .get_flag("local-file-actions")
                .then(|| local_input::resolve_directory(&root))
                .transpose()?;
            let cleanup_root = options
                .get_flag("trust-local-cleanup-index")
                .then(|| local_input::resolve_directory(&root))
                .transpose()?;
            let cleanup_roots = options
                .get_many::<PathBuf>("trust-local-cleanup-root")
                .into_iter()
                .flatten()
                .map(|path| std::path::absolute(local_input::expand_home(path)?))
                .collect::<std::io::Result<Vec<_>>>()?;
            if mode == ScanMode::ServerExisting {
                return tui::run_remote_existing(
                    client,
                    root,
                    canonical,
                    local_files,
                    cleanup_root,
                    cleanup_roots,
                    map_options,
                    TerminalMapSource::new(output_palette),
                    config,
                    config_cli::scope(options),
                    output_palette,
                    fps,
                    appearance,
                );
            }
            tui::run_remote_live(
                client,
                root,
                canonical,
                local_files,
                cleanup_root,
                cleanup_roots,
                map_options,
                TerminalMapSource::new(output_palette),
                config,
                config_cli::scope(options),
                output_palette,
                fps,
                appearance,
            )
        })();
        return finish(result, appearance);
    }
    let mut output = if !options.get_flag("tui") {
        match Output::resolve(options, metric, output_format) {
            Ok(output) => Some(output),
            Err(error) => {
                diagnostic(
                    appearance,
                    StyleRole::Error,
                    &format!("{error}. See zdirstat --help"),
                );
                return ExitCode::from(2);
            }
        }
    } else {
        None
    };
    let config = if matches!(mode, ScanMode::ServerLive | ScanMode::ServerRefresh) {
        match config_cli::startup(options) {
            Ok(config) => Some(config),
            Err(error) => return finish(Err(error), appearance),
        }
    } else {
        None
    };
    let show_cli_preview = matches!(output, Some(Output::Stdout))
        && matches!(
            mode,
            ScanMode::ServerLive
                | ScanMode::ServerExisting
                | ScanMode::LocalExisting
                | ScanMode::ServerRefresh
                | ScanMode::LocalScan
        )
        && io::stdout().is_terminal()
        && std::env::var_os("TERM").is_none_or(|term| term != "dumb");
    let appearance = if show_cli_preview {
        Appearance {
            theme: Some(appearance.resolve_cli()),
            ..appearance
        }
    } else {
        appearance
    };
    let mut skip_direct_refresh = false;
    if mode == ScanMode::ServerRefresh
        && let Some(selected_output) = output
    {
        match select_direct_server(config.as_ref().expect("indexed config"), options, root) {
            Ok(Some((client, scope))) => {
                let result = render_remote_fresh_mft(
                    options,
                    &scope,
                    &client,
                    DirectRender {
                        output: selected_output,
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                    },
                    show_cli_preview,
                );
                match result {
                    Ok(()) => return ExitCode::SUCCESS,
                    Err(error) if show_cli_preview && direct_refresh_cancelled(error.as_ref()) => {
                        return ExitCode::from(130);
                    }
                    Err(error) if direct_refresh_can_fallback(error.as_ref()) => {
                        match api_cli::configured_walk_supports(&client, &scope) {
                            Ok(true) => skip_direct_refresh = true,
                            Ok(false) => return finish(Err(error), appearance),
                            Err(error) => return finish(Err(error), appearance),
                        }
                    }
                    Err(error) => return finish(Err(error), appearance),
                }
            }
            Ok(None) => {}
            Err(error) => return finish(Err(error), appearance),
        }
    }
    if matches!(mode, ScanMode::ServerExisting | ScanMode::ServerLive)
        && !show_cli_preview
        && output.is_some()
    {
        let direct = select_direct_server(config.as_ref().expect("indexed config"), options, root);
        match direct {
            Ok(Some((client, root))) => {
                return finish(
                    render_remote_mft_streamed(
                        options,
                        &root,
                        &client,
                        DirectRender {
                            output: output.take().expect("text output selected"),
                            metric,
                            age_source,
                            glyphs,
                            appearance,
                        },
                    ),
                    appearance,
                );
            }
            Ok(None) => {}
            Err(error) => return finish(Err(error), appearance),
        }
    }
    if mode == ScanMode::LocalExisting
        && !show_cli_preview
        && matches!(
            output,
            Some(Output::Stdout | Output::Json | Output::Text(_) | Output::Png(_, _))
        )
    {
        match api_cli::use_local_mft(options, root) {
            Ok(false) => {
                let explicit_index = options.get_one::<PathBuf>("index-file").is_some();
                let explicit_mft = options
                    .get_one::<String>("scan-method")
                    .is_some_and(|v| v == "mft");
                let result = render_local_index_streamed(
                    options,
                    root,
                    output.expect("text output selected"),
                    metric,
                    age_source,
                    glyphs,
                    appearance,
                );
                if result.is_ok() || explicit_index || explicit_mft {
                    return finish(result, appearance);
                }
                // Bare `--indexed=true` without a running server or existing DB: fall back to local scan.
                let fallback = if root.is_file() {
                    let local_started = Instant::now();
                    zdirstat::scan::reconcile::single_file_snapshot(root)
                        .map_err(FrameError::from)
                        .inspect(|_| {
                            let local_ms = local_started.elapsed().as_secs_f64() * 1000.0;
                            zdirstat::profile::update(|p| {
                                p.mode = "local_file_fallback".into();
                                p.scan_method = "walk".into();
                                p.db_hit = false;
                                p.o1_fast_path = false;
                                p.local_scan_ms = local_ms;
                                p.files_stat = 1;
                                p.files_reused = 0;
                                p.total_entries = 1;
                            });
                        })
                } else {
                    local_input::open_with_options(
                        root,
                        resolve_requested_scan_method_mft_with_default(
                            options,
                            root,
                            settings.scan_method,
                        ),
                        glyphs == Glyphs::Utf8,
                        metric == ByteMetric::Apparent,
                    )
                };
                let fallback_result = fallback.and_then(|snapshot| {
                    let appearance = if matches!(output, Some(Output::Stdout)) {
                        Appearance {
                            theme: Some(appearance.resolve_cli()),
                            ..appearance
                        }
                    } else {
                        appearance
                    };
                    report_scan(&snapshot, appearance);
                    let rendered = render(
                        &snapshot,
                        output.take().expect("output selected"),
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                    );
                    if rendered.is_ok() {
                        api_cli::writeback_local_snapshot(options, &snapshot);
                    }
                    rendered
                });
                return finish(fallback_result, appearance);
            }
            Ok(true) => {
                return finish(
                    render_local_mft_streamed(
                        options,
                        root,
                        output.take().expect("text output selected"),
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                    ),
                    appearance,
                );
            }
            Err(error) => return finish(Err(error), appearance),
        }
    }
    let direct_live_preview = if mode == ScanMode::ServerLive && show_cli_preview {
        match select_direct_server(config.as_ref().expect("indexed config"), options, root) {
            Ok(direct) => direct.is_some(),
            Err(error) => return finish(Err(error), appearance),
        }
    } else {
        false
    };
    if mode == ScanMode::ServerLive
        && !direct_live_preview
        && let Some(selected_output) = output.as_ref()
    {
        let (treemap, bounds, metrics, clip) = direct_geometry(selected_output);
        match api_cli::try_cached_view(
            config.as_ref().expect("indexed config"),
            options,
            root,
            treemap,
            bounds,
            metrics,
            clip,
            metric,
            age_source,
        ) {
            Ok(api_cli::CachedViewResult::Paged {
                projection,
                issues,
                metrics,
                clip,
                catch_up,
            }) => {
                for issue in issues {
                    diagnostic(
                        appearance,
                        StyleRole::Warning,
                        &format!("{:?}: {}", issue.path, issue.message),
                    );
                }
                let result = render_paged_map(
                    projection,
                    output.take().expect("output selected"),
                    metric,
                    age_source,
                    glyphs,
                    appearance,
                    metrics,
                    clip,
                );
                if let Some(catch_up) = catch_up {
                    let flushed = stdout.lock().flush();
                    catch_up.finish();
                    return finish(result.and(flushed.map_err(Into::into)), appearance);
                }
                return finish(result, appearance);
            }
            Ok(api_cli::CachedViewResult::Snapshot { snapshot, catch_up }) => {
                let render_appearance = if matches!(output, Some(Output::Stdout)) {
                    Appearance {
                        theme: Some(appearance.resolve_cli()),
                        ..appearance
                    }
                } else {
                    appearance
                };
                report_scan(&snapshot, render_appearance);
                let result = render(
                    &snapshot,
                    output.take().expect("output selected"),
                    metric,
                    age_source,
                    glyphs,
                    render_appearance,
                );
                if let Some(catch_up) = catch_up {
                    let flushed = stdout.lock().flush();
                    catch_up.finish();
                    return finish(result.and(flushed.map_err(Into::into)), appearance);
                }
                return finish(result, appearance);
            }
            Ok(api_cli::CachedViewResult::LocalFallback) => {
                let fallback = if root.is_file() {
                    let local_started = Instant::now();
                    zdirstat::scan::reconcile::single_file_snapshot(root)
                        .map_err(FrameError::from)
                        .inspect(|_| {
                            let local_ms = local_started.elapsed().as_secs_f64() * 1000.0;
                            zdirstat::profile::update(|p| {
                                p.mode = "local_file_fallback".into();
                                p.scan_method = "walk".into();
                                p.db_hit = false;
                                p.o1_fast_path = false;
                                p.local_scan_ms = local_ms;
                                p.files_stat = 1;
                                p.files_reused = 0;
                                p.total_entries = 1;
                            });
                        })
                } else {
                    local_input::open_with_options(
                        root,
                        resolve_requested_scan_method_mft_with_default(
                            options,
                            root,
                            settings.scan_method,
                        ),
                        glyphs == Glyphs::Utf8,
                        metric == ByteMetric::Apparent,
                    )
                };
                let fallback_result = fallback.and_then(|snapshot| {
                    let render_appearance = if matches!(output, Some(Output::Stdout)) {
                        Appearance {
                            theme: Some(appearance.resolve_cli()),
                            ..appearance
                        }
                    } else {
                        appearance
                    };
                    report_scan(&snapshot, render_appearance);
                    let rendered = render(
                        &snapshot,
                        output.take().expect("output selected"),
                        metric,
                        age_source,
                        glyphs,
                        render_appearance,
                    );
                    if rendered.is_ok() {
                        api_cli::writeback_full_root_to_server(
                            config.as_ref().expect("indexed config"),
                            options,
                            &snapshot,
                        );
                    }
                    rendered
                });
                return finish(fallback_result, appearance);
            }
            Ok(api_cli::CachedViewResult::NeedsOpen) => {}
            Err(error) => return finish(Err(error), appearance),
        }
    }
    let snapshot = match mode {
        ScanMode::ServerLive if !direct_live_preview => {
            api_cli::open(config.as_ref().expect("indexed config"), options, root)
        }
        ScanMode::ServerLive
        | ScanMode::ServerExisting
        | ScanMode::LocalExisting
        | ScanMode::ServerRefresh
        | ScanMode::LocalScan => {
            let cooperative_cancel = show_cli_preview
                && (matches!(
                    mode,
                    ScanMode::LocalExisting
                        | ScanMode::ServerExisting
                        | ScanMode::ServerRefresh
                        | ScanMode::ServerLive
                ) || (mode == ScanMode::LocalScan
                    && local_input::expand_home(root).is_ok_and(|path| path.is_dir())));
            let preview = show_cli_preview
                .then(|| {
                    cli_preview::CliPreview::new(
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                        if matches!(mode, ScanMode::LocalScan | ScanMode::ServerRefresh) {
                            zdirstat::loading::LoadingKind::Files
                        } else {
                            zdirstat::loading::LoadingKind::RemoteIndex
                        },
                        cooperative_cancel,
                    )
                })
                .flatten();
            let result = if let Some(mut preview) = preview {
                let mut preview_error = None;
                let cancellation = preview.cancellation_token();
                let result = {
                    let mut publish = |snapshot: Option<Snapshot>| match match snapshot {
                        Some(snapshot) => preview.draw(&snapshot),
                        None => preview.clear(),
                    } {
                        Ok(()) => std::ops::ControlFlow::Continue(()),
                        Err(error) => {
                            preview_error = Some(error);
                            std::ops::ControlFlow::Break(())
                        }
                    };
                    if mode == ScanMode::ServerRefresh {
                        api_cli::open_server_refreshed(
                            config.as_ref().expect("indexed config"),
                            options,
                            root,
                            Some(&mut publish),
                            Some(cancellation.clone()),
                            skip_direct_refresh,
                        )
                    } else if mode == ScanMode::ServerExisting || direct_live_preview {
                        api_cli::open_existing(
                            config.as_ref().expect("indexed config"),
                            options,
                            root,
                            Some(&mut publish),
                            Some(cancellation.clone()),
                        )
                    } else if mode == ScanMode::LocalExisting {
                        api_cli::open_local_existing_with_preview(
                            options,
                            root,
                            Some(&mut publish),
                            Some(cancellation.clone()),
                        )
                    } else {
                        local_input::open_with_preview(
                            root,
                            resolve_requested_scan_method_mft_with_default(
                                options,
                                root,
                                settings.scan_method,
                            ),
                            glyphs == Glyphs::Utf8,
                            metric == ByteMetric::Apparent,
                            cancellation.clone(),
                            cooperative_cancel,
                            &mut publish,
                        )
                    }
                };
                drop(preview);
                if cancellation.load(std::sync::atomic::Ordering::Acquire) {
                    return ExitCode::from(130);
                }
                match preview_error {
                    Some(error) => Err(error),
                    None => result,
                }
            } else {
                if mode == ScanMode::ServerRefresh {
                    api_cli::open_server_refreshed(
                        config.as_ref().expect("indexed config"),
                        options,
                        root,
                        None,
                        None,
                        skip_direct_refresh,
                    )
                } else if mode == ScanMode::ServerExisting || direct_live_preview {
                    api_cli::open_existing(
                        config.as_ref().expect("indexed config"),
                        options,
                        root,
                        None,
                        None,
                    )
                } else if mode == ScanMode::LocalExisting {
                    api_cli::open_local_existing_with_preview(options, root, None, None)
                } else {
                    local_input::open_with_options(
                        root,
                        resolve_requested_scan_method_mft_with_default(
                            options,
                            root,
                            settings.scan_method,
                        ),
                        glyphs == Glyphs::Utf8,
                        output.is_some() && metric == ByteMetric::Apparent,
                    )
                }
            };
            result.map(|snapshot| (snapshot, None))
        }
        ScanMode::LocalRefresh => {
            api_cli::open_local_refreshed(options, root).map(|snapshot| (snapshot, None))
        }
    };
    if ((show_cli_preview
        && matches!(mode, ScanMode::LocalExisting | ScanMode::ServerExisting)
        && matches!(output, Some(Output::Stdout)))
        || (mode == ScanMode::ServerLive && output.is_some()))
        && snapshot
            .as_ref()
            .err()
            .is_some_and(|error| direct_snapshot_limit(error.as_ref()))
    {
        if mode == ScanMode::LocalExisting {
            return finish(
                render_local_mft_streamed(
                    options,
                    root,
                    output.take().expect("stdout selected"),
                    metric,
                    age_source,
                    glyphs,
                    appearance,
                ),
                appearance,
            );
        }
        return match select_direct_server(config.as_ref().expect("indexed config"), options, root) {
            Ok(Some((client, scope))) => finish(
                render_remote_mft_streamed(
                    options,
                    &scope,
                    &client,
                    DirectRender {
                        output: output.take().expect("text output selected"),
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                    },
                ),
                appearance,
            ),
            Ok(None) => finish(
                Err("direct MFT scope is no longer available".into()),
                appearance,
            ),
            Err(error) => finish(Err(error), appearance),
        };
    }
    if show_cli_preview
        && mode == ScanMode::LocalExisting
        && snapshot
            .as_ref()
            .err()
            .is_some_and(|error| local_index_snapshot_limit(error.as_ref()))
        && matches!(output, Some(Output::Stdout))
    {
        match api_cli::use_local_mft(options, root) {
            Ok(false) => {
                return finish(
                    render_local_index_streamed(
                        options,
                        root,
                        output.take().expect("stdout selected"),
                        metric,
                        age_source,
                        glyphs,
                        appearance,
                    ),
                    appearance,
                );
            }
            Ok(true) => {}
            Err(error) => return finish(Err(error), appearance),
        }
    }
    let result = snapshot.and_then(|(snapshot, catch_up)| {
        let rendered = || -> Result<(), FrameError> {
            if let Some(archive) = snapshot.archive()
                && let Some(Output::Text(path) | Output::Png(path, _)) = &output
                && std::fs::canonicalize(path)
                    .is_ok_and(|destination| destination == archive.container())
            {
                return Err(format!("output path {path:?} refers to the input archive").into());
            }
            let appearance = if matches!(output, Some(Output::Stdout)) {
                Appearance {
                    theme: Some(appearance.resolve_cli()),
                    ..appearance
                }
            } else {
                appearance
            };
            report_scan(&snapshot, appearance);
            if let Some(output) = output {
                render(&snapshot, output, metric, age_source, glyphs, appearance)
            } else {
                let config = config.map_or_else(|| config_cli::startup(options), Ok)?;
                if matches!(
                    mode,
                    ScanMode::LocalExisting | ScanMode::LocalRefresh | ScanMode::ServerRefresh
                ) {
                    return tui::run_existing_appearance(
                        std::slice::from_ref(&snapshot),
                        map_options,
                        TerminalMapSource::new(output_palette),
                        config,
                        config_cli::scope(options),
                        output_palette,
                        fps,
                        appearance,
                    );
                }
                tui::run_local_appearance(
                    std::slice::from_ref(&snapshot),
                    map_options,
                    TerminalMapSource::new(output_palette),
                    config,
                    config_cli::scope(options),
                    output_palette,
                    fps,
                    None,
                    appearance,
                )
            }
        };
        let result = rendered();
        if let Some(catch_up) = catch_up {
            // Publish cached stdout before waiting for the background admission.
            let flushed = stdout.lock().flush();
            catch_up.finish();
            result.and(flushed.map_err(Into::into))
        } else {
            result
        }
    });
    finish(result, appearance)
}

fn finish(result: Result<(), FrameError>, appearance: Appearance) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            diagnostic(appearance, StyleRole::Error, &error.to_string());
            ExitCode::FAILURE
        }
    }
}

fn cli_map_size((width, height): Dimensions, interactive: bool) -> Dimensions {
    (width.saturating_sub(u16::from(interactive)), height)
}

#[cfg(test)]
mod automatic_index_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn local_stream_fallback_only_accepts_snapshot_limits() {
        let limit = zdirstat::index::Error::LimitExceeded {
            operation: "scoped snapshot",
            limit: 100,
            unit: "entries",
        };
        assert!(local_index_snapshot_limit(&limit));
        let unrelated = zdirstat::index::Error::LimitExceeded {
            operation: "index page",
            limit: 100,
            unit: "entries",
        };
        assert!(!local_index_snapshot_limit(&unrelated));
        assert!(!local_index_snapshot_limit(&io::Error::new(
            io::ErrorKind::OutOfMemory,
            "unrelated"
        )));
    }

    #[test]
    fn direct_stream_handoff_requires_the_typed_snapshot_limit() {
        assert!(direct_snapshot_limit(
            &zdirstat::api::Error::DirectSnapshotLimit
        ));
        assert!(!direct_snapshot_limit(
            &zdirstat::api::Error::DirectResnapshot
        ));
        assert!(!direct_snapshot_limit(&io::Error::other(
            "direct MFT snapshot exceeds its memory limits"
        )));
    }

    #[test]
    fn fresh_direct_walk_fallback_only_accepts_source_failures() {
        assert!(direct_refresh_can_fallback(
            &zdirstat::api::Error::DirectUnavailable
        ));
        assert!(direct_refresh_can_fallback(
            &zdirstat::api::Error::DirectResnapshot
        ));
        assert!(direct_refresh_can_fallback(
            &zdirstat::api::Error::DirectRestartFailed("failed".into())
        ));
        assert!(!direct_refresh_can_fallback(
            &zdirstat::api::Error::Cancelled
        ));
        assert!(!direct_refresh_can_fallback(
            &zdirstat::api::Error::DirectSnapshotLimit
        ));
        assert!(!direct_refresh_can_fallback(&io::Error::other("unrelated")));
        assert!(direct_refresh_cancelled(&zdirstat::api::Error::Cancelled));
        assert!(direct_refresh_cancelled(&io::Error::from(
            io::ErrorKind::Interrupted
        )));
        assert!(!direct_refresh_cancelled(
            &zdirstat::api::Error::DirectSnapshotLimit
        ));
    }

    #[test]
    fn foreground_defaults_to_platform_scan_method() {
        for (arguments, expected) in [
            (vec!["zdirstat"], "auto"),
            (vec!["zdirstat", "--scan-method", "auto"], "auto"),
            (vec!["zdirstat", "--scan-method", "walk"], "walk"),
            (vec!["zdirstat", "--scan-method", "mft"], "mft"),
        ] {
            let options = command().try_get_matches_from(arguments).unwrap();
            assert_eq!(
                options.get_one::<String>("scan-method").map(String::as_str),
                Some(expected)
            );
            if expected == "mft" {
                assert!(resolve_scan_method_mft(&options, Path::new(".")));
            } else if expected == "walk" {
                assert!(!resolve_scan_method_mft(&options, Path::new(".")));
            }
        }
        for (arguments, expected) in [
            (vec!["zdirstat", "index"], "auto"),
            (vec!["zdirstat", "index", "--scan-method", "auto"], "auto"),
            (vec!["zdirstat", "index", "--scan-method", "walk"], "walk"),
            (vec!["zdirstat", "index", "--scan-method", "mft"], "mft"),
        ] {
            let options = command().try_get_matches_from(arguments).unwrap();
            let index = options.subcommand_matches("index").unwrap();
            assert_eq!(
                index.get_one::<String>("scan-method").map(String::as_str),
                Some(expected)
            );
        }
    }

    #[test]
    fn explicit_choices_do_not_probe() {
        let probes = Cell::new(0);
        for (flag, server, expected) in [
            (Some(false), false, ScanMode::LocalScan),
            (Some(true), true, ScanMode::ServerLive),
            (None, true, ScanMode::ServerLive),
        ] {
            assert_eq!(
                select_scan_mode(flag, server, false, false, || {
                    probes.set(probes.get() + 1);
                    true
                })
                .unwrap(),
                expected
            );
        }
        assert_eq!(probes.get(), 0);
        assert_eq!(
            select_scan_mode(Some(true), false, false, false, || true).unwrap(),
            ScanMode::ServerLive
        );
        assert_eq!(
            select_scan_mode(Some(true), false, false, false, || false).unwrap(),
            ScanMode::LocalExisting
        );
        assert_eq!(
            select_scan_mode(Some(true), false, true, false, || panic!(
                "explicit file must not probe"
            ))
            .unwrap(),
            ScanMode::LocalExisting
        );
        assert_eq!(
            select_scan_mode(None, false, true, false, || panic!(
                "explicit file must not probe"
            ))
            .unwrap(),
            ScanMode::LocalRefresh
        );
        assert_eq!(
            select_scan_mode(None, false, false, false, || true).unwrap(),
            ScanMode::ServerLive
        );
        assert_eq!(
            select_scan_mode(None, false, false, false, || false).unwrap(),
            ScanMode::LocalScan
        );
    }

    #[test]
    fn explicit_refresh_selects_correct_owner_without_probing() {
        for (server, expected) in [
            (false, ScanMode::LocalRefresh),
            (true, ScanMode::ServerRefresh),
        ] {
            assert_eq!(
                select_scan_mode(Some(true), server, false, true, || panic!(
                    "explicit modes must not probe"
                ))
                .unwrap(),
                expected
            );
        }
        assert!(
            select_scan_mode(Some(false), false, false, true, || panic!("must not probe")).is_err()
        );
        assert!(
            command()
                .try_get_matches_from([
                    "zdirstat",
                    "--server",
                    "localhost",
                    "--index-file",
                    "data.sqlite"
                ])
                .is_err()
        );
        assert!(
            command()
                .try_get_matches_from(["zdirstat", "--indexed", "--refresh-index"])
                .is_ok()
        );
    }

    #[test]
    fn indexed_flag_accepts_an_explicit_boolean_or_no_value() {
        for (arg, expected) in [
            ("--indexed", true),
            ("--indexed=true", true),
            ("--indexed=false", false),
        ] {
            let parsed = command().try_get_matches_from(["zdirstat", arg]).unwrap();
            assert_eq!(parsed.get_one::<bool>("indexed"), Some(&expected));
        }
        let parsed = command().try_get_matches_from(["zdirstat"]).unwrap();
        assert_eq!(parsed.get_one::<bool>("indexed"), None);
    }

    #[test]
    fn interactive_map_leaves_last_console_column_unused() {
        let (width, _) = super::cli_map_size((80, 24), true);
        assert_eq!(
            width, 79,
            "a full-width row wraps before its newline in Windows consoles"
        );
        assert_eq!(super::cli_map_size((80, 24), false), (80, 24));
        assert_eq!(super::cli_map_size((1, 24), true), (0, 24));
    }

    #[test]
    fn resolve_glyphs_covers_explicit_and_auto_terminal_modes() {
        assert_eq!(
            resolve_glyphs(Some("ascii"), false, true, true),
            Glyphs::Ascii
        );
        assert_eq!(
            resolve_glyphs(Some("ascii"), false, false, false),
            Glyphs::Ascii
        );
        assert_eq!(
            resolve_glyphs(Some("utf8"), false, true, false),
            Glyphs::Utf8
        );
        assert_eq!(resolve_glyphs(Some("utf8"), true, true, true), Glyphs::Utf8);
        assert_eq!(
            resolve_glyphs(Some("utf8"), true, true, false),
            Glyphs::Ascii
        );
        assert_eq!(
            resolve_glyphs(Some("utf8"), true, false, false),
            Glyphs::Utf8
        );
        assert_eq!(resolve_glyphs(None, true, true, true), Glyphs::Utf8);
        assert_eq!(resolve_glyphs(None, true, true, false), Glyphs::Ascii);
        assert_eq!(resolve_glyphs(None, true, false, false), Glyphs::Utf8);
        assert_eq!(
            resolve_glyphs(Some("auto"), false, true, false),
            Glyphs::Ascii
        );
        assert_eq!(
            resolve_glyphs(Some("auto"), false, true, true),
            Glyphs::Utf8
        );
        assert_eq!(
            resolve_glyphs(Some("auto"), false, false, false),
            Glyphs::Utf8
        );
    }

    fn normalize(args: &[&str]) -> Vec<OsString> {
        let mut owned: Vec<OsString> = args.iter().map(OsString::from).collect();
        normalize_compatibility(&mut owned);
        normalize_positional_subcommand_collision(&mut owned);
        owned
    }

    #[test]
    fn positional_subcommand_collision_disambiguates_root_flags_without_breaking_subcommands() {
        // Subcommand invocations are NOT rewritten.
        let tree_dot = normalize(&["zdirstat", "tree", "."]);
        assert_eq!(tree_dot, ["zdirstat", "tree", "."]);
        let parsed = command().try_get_matches_from(&tree_dot).unwrap();
        let (sub_name, sub) = parsed.subcommand().expect("tree subcommand");
        assert_eq!(sub_name, "tree");
        assert_eq!(sub.get_one::<PathBuf>("path"), Some(&PathBuf::from(".")));

        let tree_flags = normalize(&["zdirstat", "tree", "--depth", "3", "--display-depth", "2"]);
        assert_eq!(
            tree_flags,
            ["zdirstat", "tree", "--depth", "3", "--display-depth", "2"]
        );
        let parsed = command().try_get_matches_from(&tree_flags).unwrap();
        let (sub_name, sub) = parsed.subcommand().expect("tree subcommand");
        assert_eq!(sub_name, "tree");
        assert_eq!(
            sub.get_one::<zdirstat::config::TreeDepth>("depth"),
            Some(&zdirstat::config::TreeDepth::Levels(3))
        );
        assert_eq!(
            sub.get_one::<zdirstat::config::DisplayDepth>("display-depth"),
            Some(&zdirstat::config::DisplayDepth::Levels(2))
        );

        // Shared presentation flags before a subcommand are NOT rewritten and still parse cleanly.
        let color_tree = normalize(&["zdirstat", "--color", "always", "tree", "."]);
        assert_eq!(color_tree, ["zdirstat", "--color", "always", "tree", "."]);
        let parsed = command().try_get_matches_from(&color_tree).unwrap();
        assert_eq!(
            parsed.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        let (sub_name, sub) = parsed.subcommand().expect("tree subcommand");
        assert_eq!(sub_name, "tree");
        assert_eq!(sub.get_one::<PathBuf>("path"), Some(&PathBuf::from(".")));

        // Root-only flags commit the invocation to the root command, so a colliding
        // directory name like `tree` is parsed as positional PATH.
        for args in [
            vec!["zdirstat", "--tui", "--vim-bindings", "tree"],
            vec!["zdirstat", "--tui", "--vim-bindings=true", "tree"],
            vec!["zdirstat", "--tui", "--vim-keys=false", "tree"],
            vec!["zdirstat", "--tui", "tree"],
            vec!["zdirstat", "--tui", "--color", "always", "tree"],
            vec!["zdirstat", "--output-file", "out.png", "tree"],
            vec!["zdirstat", "--output", "out.png", "tree"],
            vec!["zdirstat", "--output-file=out.png", "tree"],
            vec!["zdirstat", "--tui", "tree", "--colorscheme", "light"],
            vec!["zdirstat", "--age", "birth", "tree"],
            vec!["zdirstat", "--age=birth", "tree"],
            vec![
                "zdirstat",
                "--age",
                "birth",
                "tree",
                "--output-file",
                "tree",
            ],
        ] {
            let normalized = normalize(&args);
            let parsed = command()
                .try_get_matches_from(&normalized)
                .unwrap_or_else(|error| panic!("failed for {args:?} -> {normalized:?}: {error}"));
            assert!(
                parsed.subcommand().is_none(),
                "expected root command for {args:?} -> {normalized:?}"
            );
            assert_eq!(
                parsed.get_one::<PathBuf>("path"),
                Some(&PathBuf::from("tree")),
                "expected positional path 'tree' for {args:?} -> {normalized:?}"
            );
        }

        // Trailing value-flag collision is ALSO attached with `=` after moving positional `tree`.
        let tui_both = normalize(&["zdirstat", "--tui", "tree", "--output-file", "tree"]);
        assert_eq!(
            tui_both,
            ["zdirstat", "--tui", "--output-file=tree", "--", "tree"]
        );

        let age_both = normalize(&[
            "zdirstat",
            "--age",
            "birth",
            "tree",
            "--output-file",
            "tree",
        ]);
        assert_eq!(
            age_both,
            [
                "zdirstat",
                "--age",
                "birth",
                "--output-file=tree",
                "--",
                "tree"
            ]
        );
        let parsed = command().try_get_matches_from(&age_both).unwrap();
        assert!(parsed.subcommand().is_none());
        assert_eq!(
            parsed.get_one::<String>("age").map(String::as_str),
            Some("birth")
        );
        assert_eq!(
            parsed.get_one::<PathBuf>("output-file"),
            Some(&PathBuf::from("tree"))
        );
        assert_eq!(
            parsed.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("tree"))
        );

        // Trailing value-flag collision after a non-colliding positional path is also attached.
        let dot_output = normalize(&["zdirstat", ".", "--output-file", "tree"]);
        assert_eq!(dot_output, ["zdirstat", ".", "--output-file=tree"]);
        let parsed = command().try_get_matches_from(&dot_output).unwrap();
        assert!(parsed.subcommand().is_none());
        assert_eq!(parsed.get_one::<PathBuf>("path"), Some(&PathBuf::from(".")));
        assert_eq!(
            parsed.get_one::<PathBuf>("output-file"),
            Some(&PathBuf::from("tree"))
        );

        // Shared flags placed before `tree` are forwarded cleanly into `tree` options.
        let pre_tree = normalize(&[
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
            "tree",
            ".",
        ]);
        let parsed = command().try_get_matches_from(&pre_tree).unwrap();
        let (sub_name, sub) = parsed.subcommand().expect("tree subcommand");
        assert_eq!(sub_name, "tree");
        let effective =
            tree_cli::merge_root_options(&parsed, sub, clap_builder::builder::Styles::plain())
                .unwrap();
        assert_eq!(effective.get_one::<bool>("indexed"), Some(&false));
        assert_eq!(
            effective.get_one::<String>("glyphs").map(String::as_str),
            Some("ascii")
        );
        assert_eq!(
            effective.get_one::<String>("metric").map(String::as_str),
            Some("apparent")
        );
        assert_eq!(
            effective
                .get_one::<String>("scan-method")
                .map(String::as_str),
            Some("walk")
        );
        assert_eq!(
            effective.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        assert_eq!(
            effective.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("."))
        );

        // Flag values that happen to equal a subcommand name are attached with `=`
        // so `.subcommand_precedence_over_arg(true)` does not intercept the value.
        let value_collision = normalize(&["zdirstat", "--output-file", "tree"]);
        assert_eq!(value_collision, ["zdirstat", "--output-file=tree"]);
        let parsed = command().try_get_matches_from(&value_collision).unwrap();
        assert!(parsed.subcommand().is_none());
        assert_eq!(
            parsed.get_one::<PathBuf>("output-file"),
            Some(&PathBuf::from("tree"))
        );
        assert_eq!(parsed.get_one::<PathBuf>("path"), None);

        // Both a flag value and a positional path named `tree` work together.
        let both_collision = normalize(&["zdirstat", "--output-file", "tree", "tree"]);
        assert_eq!(
            both_collision,
            ["zdirstat", "--output-file=tree", "--", "tree"]
        );
        let parsed = command().try_get_matches_from(&both_collision).unwrap();
        assert!(parsed.subcommand().is_none());
        assert_eq!(
            parsed.get_one::<PathBuf>("output-file"),
            Some(&PathBuf::from("tree"))
        );
        assert_eq!(
            parsed.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("tree"))
        );

        // An existing `--` terminator is preserved as-is.
        let already_terminated = normalize(&["zdirstat", "--tui", "--", "tree"]);
        assert_eq!(already_terminated, ["zdirstat", "--tui", "--", "tree"]);

        // Trailing `--` terminator after a colliding positional splices the positional
        // right after the existing `--` instead of inserting a duplicate `--`.
        let trailing_sep = normalize(&["zdirstat", "--tui", "tree", "--"]);
        assert_eq!(trailing_sep, ["zdirstat", "--tui", "--", "tree"]);
        let parsed = command().try_get_matches_from(&trailing_sep).unwrap();
        assert!(parsed.subcommand().is_none());
        assert!(parsed.get_flag("tui"));
        assert_eq!(
            parsed.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("tree"))
        );

        let trailing_flag_and_sep =
            normalize(&["zdirstat", "--tui", "tree", "--color", "always", "--"]);
        assert_eq!(
            trailing_flag_and_sep,
            ["zdirstat", "--tui", "--color", "always", "--", "tree"]
        );
        assert_eq!(
            appearance(&trailing_flag_and_sep).color,
            ColorChoice::Always
        );
        let parsed = command()
            .try_get_matches_from(&trailing_flag_and_sep)
            .unwrap();
        assert!(parsed.subcommand().is_none());
        assert!(parsed.get_flag("tui"));
        assert_eq!(
            parsed.get_one::<String>("color").map(String::as_str),
            Some("always")
        );
        assert_eq!(
            parsed.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("tree"))
        );

        // A value-taking root flag immediately followed by `--` must not skip past `--`
        // and inject a duplicate terminator.
        let value_flag_before_sep =
            normalize(&["zdirstat", "--tui", "--output-file", "--", "tree"]);
        assert_eq!(
            value_flag_before_sep,
            ["zdirstat", "--tui", "--output-file", "--", "tree"]
        );
        let err = command()
            .try_get_matches_from(&value_flag_before_sep)
            .unwrap_err();
        let baseline_err = command()
            .try_get_matches_from(["zdirstat", "--tui", "--output-file", "--", "dir1"])
            .unwrap_err();
        assert_eq!(err.kind(), baseline_err.kind());

        // Second positional colliding with a subcommand name is disambiguated so Clap
        // rejects the unexpected extra positional instead of invoking `tree .`.
        for args in [
            vec!["zdirstat", "dir1", "tree"],
            vec!["zdirstat", "--tui", "dir1", "tree"],
            vec!["zdirstat", "--output-file", "out.txt", "dir1", "tree"],
            vec!["zdirstat", "dir1", "tree", "--output-file", "tree"],
            vec!["zdirstat", "dir1", "help"],
        ] {
            let normalized = normalize(&args);
            let err = command().try_get_matches_from(&normalized).unwrap_err();
            assert_eq!(
                err.kind(),
                clap_builder::error::ErrorKind::UnknownArgument,
                "expected unexpected positional error for {args:?} -> {normalized:?}, got: {err}"
            );
        }

        // Clap's built-in `help` subcommand is also disambiguated when used as a path
        // or flag value, while plain `zdirstat help` still invokes help.
        let tui_help = normalize(&["zdirstat", "--tui", "help"]);
        assert_eq!(tui_help, ["zdirstat", "--tui", "--", "help"]);
        let parsed = command().try_get_matches_from(&tui_help).unwrap();
        assert!(parsed.subcommand().is_none());
        assert!(parsed.get_flag("tui"));
        assert_eq!(
            parsed.get_one::<PathBuf>("path"),
            Some(&PathBuf::from("help"))
        );

        let output_help = normalize(&["zdirstat", "--output-file", "help"]);
        assert_eq!(output_help, ["zdirstat", "--output-file=help"]);
        let parsed = command().try_get_matches_from(&output_help).unwrap();
        assert!(parsed.subcommand().is_none());
        assert_eq!(
            parsed.get_one::<PathBuf>("output-file"),
            Some(&PathBuf::from("help"))
        );
        assert_eq!(parsed.get_one::<PathBuf>("path"), None);

        let plain_help = normalize(&["zdirstat", "help"]);
        assert_eq!(plain_help, ["zdirstat", "help"]);
    }

    #[test]
    fn root_value_flags_and_subcommands_stay_in_sync_with_command() {
        let mut cmd = command();
        cmd.build();
        for subcommand in cmd.get_subcommands() {
            assert!(
                SUBCOMMAND_NAMES.contains(&subcommand.get_name()),
                "subcommand {:?} missing from SUBCOMMAND_NAMES",
                subcommand.get_name()
            );
        }
        for group in cmd.get_groups() {
            assert_eq!(
                group.get_id().as_str(),
                "indexed-selection",
                "unexpected root ArgGroup {:?}: update tree_cli::merge_root_options group skip list",
                group.get_id()
            );
        }
        for arg in cmd.get_arguments() {
            if arg.is_positional()
                || matches!(
                    arg.get_action(),
                    ArgAction::Help
                        | ArgAction::HelpShort
                        | ArgAction::HelpLong
                        | ArgAction::Version
                )
            {
                continue;
            }
            if let Some(long) = arg.get_long() {
                let flag = format!("--{long}");
                assert!(
                    ROOT_ONLY_FLAGS.contains(&flag.as_str())
                        || tree_cli::SHARED_ROOT_FLAGS.contains(&long),
                    "root flag {flag} must be listed in either ROOT_ONLY_FLAGS or tree_cli::SHARED_ROOT_FLAGS"
                );
                if arg.get_action().takes_values() && !arg.is_require_equals_set() {
                    assert!(
                        ROOT_VALUE_FLAGS.contains(&flag.as_str()),
                        "value-taking root flag {flag} missing from ROOT_VALUE_FLAGS"
                    );
                }
            }
            if let Some(aliases) = arg.get_visible_aliases() {
                for alias in aliases {
                    let flag = format!("--{alias}");
                    assert!(
                        ROOT_ONLY_FLAGS.contains(&flag.as_str())
                            || tree_cli::SHARED_ROOT_FLAGS.contains(&alias),
                        "root alias {flag} must be listed in either ROOT_ONLY_FLAGS or tree_cli::SHARED_ROOT_FLAGS"
                    );
                    if arg.get_action().takes_values() && !arg.is_require_equals_set() {
                        assert!(
                            ROOT_VALUE_FLAGS.contains(&flag.as_str()),
                            "value-taking root alias {flag} missing from ROOT_VALUE_FLAGS"
                        );
                    }
                }
            }
        }
    }
}
