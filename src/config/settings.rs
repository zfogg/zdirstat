//! Typed application presentation, scan, TUI, and tree settings resolved across
//! CLI overrides, process environment, `.env`, and layered TOML config files.

use std::{ffi::OsStr, num::NonZeroU16};

use toml_edit::{DocumentMut, Item, TableLike, Value};

use crate::{
    map::{AgeSource, Glyphs},
    palette::{ColorChoice, Theme},
    snapshot::ByteMetric,
    tree::TreeSort,
    util::env::{Environment, parse_boolean},
};

use super::{Error, KeyPath, Origin, document::Located, file::ConfigFile};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

impl OutputFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Json => "json",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("text") {
            Some(Self::Text)
        } else if trimmed.eq_ignore_ascii_case("json") {
            Some(Self::Json)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GlyphPreference {
    #[default]
    Auto,
    Utf8,
    Ascii,
}

impl GlyphPreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Utf8 => "utf8",
            Self::Ascii => "ascii",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            Some(Self::Auto)
        } else if trimmed.eq_ignore_ascii_case("utf8") || trimmed.eq_ignore_ascii_case("utf-8") {
            Some(Self::Utf8)
        } else if trimmed.eq_ignore_ascii_case("ascii") {
            Some(Self::Ascii)
        } else {
            None
        }
    }

    pub fn resolve(self, is_tty: bool, supports_utf8: bool) -> Glyphs {
        match self {
            Self::Utf8 => Glyphs::Utf8,
            Self::Ascii => Glyphs::Ascii,
            Self::Auto if is_tty && !supports_utf8 => Glyphs::Ascii,
            Self::Auto => Glyphs::Utf8,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScanMethodPreference {
    #[default]
    Auto,
    Walk,
    Mft,
}

impl ScanMethodPreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Walk => "walk",
            Self::Mft => "mft",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            Some(Self::Auto)
        } else if trimmed.eq_ignore_ascii_case("walk") {
            Some(Self::Walk)
        } else if trimmed.eq_ignore_ascii_case("mft") {
            Some(Self::Mft)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconPreference {
    #[default]
    Auto,
    Nerd,
    Emoji,
    Ascii,
    Always,
    Never,
}

impl IconPreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nerd => "nerd",
            Self::Emoji => "emoji",
            Self::Ascii => "ascii",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            Some(Self::Auto)
        } else if trimmed.eq_ignore_ascii_case("nerd") {
            Some(Self::Nerd)
        } else if trimmed.eq_ignore_ascii_case("emoji") {
            Some(Self::Emoji)
        } else if trimmed.eq_ignore_ascii_case("ascii") {
            Some(Self::Ascii)
        } else if trimmed.eq_ignore_ascii_case("always") {
            Some(Self::Always)
        } else if trimmed.eq_ignore_ascii_case("never") {
            Some(Self::Never)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TreeDepth {
    #[default]
    Infinity,
    Levels(usize),
}

impl TreeDepth {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("infinity") || trimmed.eq_ignore_ascii_case("inf") {
            Some(Self::Infinity)
        } else {
            parse_ranged_usize(trimmed, 1, 64).map(Self::Levels)
        }
    }

    pub fn as_option(self) -> Option<usize> {
        match self {
            Self::Infinity => None,
            Self::Levels(levels) => Some(levels),
        }
    }

    pub fn to_toml_value(self) -> Value {
        match self {
            Self::Infinity => Value::from("infinity"),
            Self::Levels(levels) => Value::from(levels as i64),
        }
    }
}

impl std::fmt::Display for TreeDepth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Infinity => f.write_str("infinity"),
            Self::Levels(levels) => write!(f, "{levels}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplayDepth {
    Infinity,
    Levels(usize),
}

impl Default for DisplayDepth {
    fn default() -> Self {
        Self::Levels(4)
    }
}

impl DisplayDepth {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("infinity") || trimmed.eq_ignore_ascii_case("inf") {
            Some(Self::Infinity)
        } else {
            parse_ranged_usize(trimmed, 0, 64).map(Self::Levels)
        }
    }

    pub fn as_usize(self) -> usize {
        match self {
            Self::Infinity => usize::MAX,
            Self::Levels(levels) => levels,
        }
    }

    pub fn to_toml_value(self) -> Value {
        match self {
            Self::Infinity => Value::from("infinity"),
            Self::Levels(levels) => Value::from(levels as i64),
        }
    }
}

impl std::fmt::Display for DisplayDepth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Infinity => f.write_str("infinity"),
            Self::Levels(levels) => write!(f, "{levels}"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppSettings {
    pub output: OutputFormat,
    pub color: ColorChoice,
    pub colorscheme: Option<Theme>,
    pub glyphs: GlyphPreference,
    pub metric: ByteMetric,
    pub age: AgeSource,
    pub scan_method: ScanMethodPreference,
    pub icons: IconPreference,
    pub mouse: bool,
    pub read_only: bool,
    pub fps: NonZeroU16,
    pub tree_depth: TreeDepth,
    pub tree_display_depth: DisplayDepth,
    pub tree_summarize: bool,
    pub tree_sort: TreeSort,
    pub tree_bars: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            output: OutputFormat::Text,
            color: ColorChoice::Auto,
            colorscheme: None,
            glyphs: GlyphPreference::Auto,
            metric: ByteMetric::Allocated,
            age: AgeSource::Modification,
            scan_method: ScanMethodPreference::Auto,
            icons: IconPreference::Auto,
            mouse: true,
            read_only: false,
            fps: NonZeroU16::new(20).expect("20 is non-zero"),
            tree_depth: TreeDepth::Infinity,
            tree_display_depth: DisplayDepth::default(),
            tree_summarize: false,
            tree_sort: TreeSort::SizeAscending,
            tree_bars: true,
        }
    }
}

pub(super) const ENV_OUTPUT: &str = "ZDIRSTAT_OUTPUT";
pub(super) const ENV_COLOR: &str = "ZDIRSTAT_COLOR";
pub(super) const ENV_COLORSCHEME: &str = "ZDIRSTAT_COLORSCHEME";
pub(super) const ENV_GLYPHS: &str = "ZDIRSTAT_GLYPHS";
pub(super) const ENV_METRIC: &str = "ZDIRSTAT_METRIC";
pub(super) const ENV_AGE: &str = "ZDIRSTAT_AGE";
pub(super) const ENV_SCAN_METHOD: &str = "ZDIRSTAT_SCAN_METHOD";
pub(super) const ENV_ICONS: &str = "ZDIRSTAT_ICONS";
pub(super) const ENV_MOUSE: &str = "ZDIRSTAT_MOUSE";
pub(super) const ENV_READ_ONLY: &str = "ZDIRSTAT_READ_ONLY";
pub(super) const ENV_FPS: &str = "ZDIRSTAT_FPS";
pub(super) const ENV_TREE_DEPTH: &str = "ZDIRSTAT_TREE_DEPTH";
pub(super) const ENV_TREE_DISPLAY_DEPTH: &str = "ZDIRSTAT_TREE_DISPLAY_DEPTH";
pub(super) const ENV_TREE_SUMMARIZE: &str = "ZDIRSTAT_TREE_SUMMARIZE";
pub(super) const ENV_TREE_SORT: &str = "ZDIRSTAT_TREE_SORT";
pub(super) const ENV_TREE_BARS: &str = "ZDIRSTAT_TREE_BARS";

pub(super) fn parse_color_choice(raw: &str) -> Option<ColorChoice> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        Some(ColorChoice::Auto)
    } else if trimmed.eq_ignore_ascii_case("always") {
        Some(ColorChoice::Always)
    } else if trimmed.eq_ignore_ascii_case("never") {
        Some(ColorChoice::Never)
    } else {
        None
    }
}

fn color_choice_str(value: ColorChoice) -> &'static str {
    match value {
        ColorChoice::Always | ColorChoice::AlwaysAnsi => "always",
        ColorChoice::Never => "never",
        ColorChoice::Auto => "auto",
    }
}

pub(super) fn parse_colorscheme(raw: &str) -> Option<Option<Theme>> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("auto") {
        Some(None)
    } else if trimmed.eq_ignore_ascii_case("dark") {
        Some(Some(Theme::Dark))
    } else if trimmed.eq_ignore_ascii_case("light") {
        Some(Some(Theme::Light))
    } else {
        None
    }
}

fn colorscheme_str(value: Option<Theme>) -> &'static str {
    match value {
        None => "auto",
        Some(Theme::Dark) => "dark",
        Some(Theme::Light) => "light",
    }
}

fn parse_metric(raw: &str) -> Option<ByteMetric> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("allocated") {
        Some(ByteMetric::Allocated)
    } else if trimmed.eq_ignore_ascii_case("apparent") {
        Some(ByteMetric::Apparent)
    } else {
        None
    }
}

fn metric_str(value: ByteMetric) -> &'static str {
    match value {
        ByteMetric::Allocated => "allocated",
        ByteMetric::Apparent => "apparent",
    }
}

fn parse_age(raw: &str) -> Option<AgeSource> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("mtime") {
        Some(AgeSource::Modification)
    } else if trimmed.eq_ignore_ascii_case("birth") {
        Some(AgeSource::Birth)
    } else {
        None
    }
}

fn age_str(value: AgeSource) -> &'static str {
    match value {
        AgeSource::Modification => "mtime",
        AgeSource::Birth => "birth",
    }
}

fn parse_tree_sort(raw: &str) -> Option<TreeSort> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("size") {
        Some(TreeSort::Size)
    } else if trimmed.eq_ignore_ascii_case("size-asc") {
        Some(TreeSort::SizeAscending)
    } else if trimmed.eq_ignore_ascii_case("name") {
        Some(TreeSort::Name)
    } else if trimmed.eq_ignore_ascii_case("modified") {
        Some(TreeSort::Modified)
    } else if trimmed.eq_ignore_ascii_case("modified-asc") {
        Some(TreeSort::ModifiedAscending)
    } else if trimmed.eq_ignore_ascii_case("created") {
        Some(TreeSort::Created)
    } else if trimmed.eq_ignore_ascii_case("created-asc") {
        Some(TreeSort::CreatedAscending)
    } else {
        None
    }
}

fn tree_sort_str(value: TreeSort) -> &'static str {
    match value {
        TreeSort::Size => "size",
        TreeSort::SizeAscending => "size-asc",
        TreeSort::Name => "name",
        TreeSort::Modified => "modified",
        TreeSort::ModifiedAscending => "modified-asc",
        TreeSort::Created => "created",
        TreeSort::CreatedAscending => "created-asc",
    }
}

fn parse_ranged_usize(raw: &str, min: usize, max: usize) -> Option<usize> {
    let value: usize = raw.trim().parse().ok()?;
    (min..=max).contains(&value).then_some(value)
}

fn parse_fps(raw: &str) -> Option<NonZeroU16> {
    raw.trim().parse::<NonZeroU16>().ok()
}

fn item_at<'a>(table: &'a dyn TableLike, path: &[&str]) -> Option<&'a Item> {
    let (&head, tail) = path.split_first()?;
    let item = table.get(head)?;
    if tail.is_empty() {
        Some(item)
    } else {
        item_at(item.as_table_like()?, tail)
    }
}

fn key_path(segments: &[&str]) -> KeyPath {
    KeyPath(segments.iter().map(|&s| s.to_owned()).collect())
}

fn validate_string<T>(
    doc: &DocumentMut,
    path: &[&str],
    expected: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<(), Error> {
    let Some(item) = item_at(doc.as_table(), path) else {
        return Ok(());
    };
    let key = key_path(path);
    let value = item
        .as_str()
        .ok_or_else(|| Error::message(format!("{key} must be a TOML string ({expected})")))?;
    parse(value)
        .ok_or_else(|| Error::message(format!("{key} must be one of {expected}")))
        .map(|_| ())
}

fn validate_bool(doc: &DocumentMut, path: &[&str]) -> Result<(), Error> {
    let Some(item) = item_at(doc.as_table(), path) else {
        return Ok(());
    };
    let key = key_path(path);
    item.as_bool()
        .ok_or_else(|| Error::message(format!("{key} must be a TOML boolean")))
        .map(|_| ())
}

fn validate_int_or_infinity(
    doc: &DocumentMut,
    path: &[&str],
    min: i64,
    max: i64,
) -> Result<(), Error> {
    let Some(item) = item_at(doc.as_table(), path) else {
        return Ok(());
    };
    let key = key_path(path);
    if let Some(value) = item.as_integer() {
        if !(min..=max).contains(&value) {
            return Err(Error::message(format!(
                "{key} must be an integer between {min} and {max} or \"infinity\""
            )));
        }
        return Ok(());
    }
    if let Some(value) = item.as_str() {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("infinity") || trimmed.eq_ignore_ascii_case("inf") {
            return Ok(());
        }
        return Err(Error::message(format!(
            "{key} must be an integer between {min} and {max} or \"infinity\""
        )));
    }
    Err(Error::message(format!(
        "{key} must be a TOML integer ({min}..={max}) or \"infinity\""
    )))
}

fn validate_int_range(doc: &DocumentMut, path: &[&str], min: i64, max: i64) -> Result<(), Error> {
    let Some(item) = item_at(doc.as_table(), path) else {
        return Ok(());
    };
    let key = key_path(path);
    let value = item
        .as_integer()
        .ok_or_else(|| Error::message(format!("{key} must be a TOML integer ({min}..={max})")))?;
    if !(min..=max).contains(&value) {
        return Err(Error::message(format!(
            "{key} must be an integer between {min} and {max}"
        )));
    }
    Ok(())
}

/// Validate all typed application settings present in `doc`.
pub(super) fn validate_document(doc: &DocumentMut) -> Result<(), Error> {
    validate_string(doc, &["output"], "text or json", OutputFormat::parse)?;
    validate_string(
        doc,
        &["color"],
        "auto, always, or never",
        parse_color_choice,
    )?;
    validate_string(
        doc,
        &["colorscheme"],
        "auto, dark, or light",
        parse_colorscheme,
    )?;
    validate_string(
        doc,
        &["glyphs"],
        "auto, utf8, or ascii",
        GlyphPreference::parse,
    )?;
    validate_string(doc, &["metric"], "allocated or apparent", parse_metric)?;
    validate_string(doc, &["age"], "mtime or birth", parse_age)?;
    validate_string(
        doc,
        &["scanMethod"],
        "auto, walk, or mft",
        ScanMethodPreference::parse,
    )?;
    validate_string(
        doc,
        &["icons"],
        "auto, nerd, emoji, ascii, always, or never",
        IconPreference::parse,
    )?;
    validate_bool(doc, &["mouse"])?;
    validate_bool(doc, &["readOnly"])?;
    validate_int_range(doc, &["fps"], 1, i64::from(u16::MAX))?;
    validate_int_or_infinity(doc, &["tree", "depth"], 1, 64)?;
    validate_int_or_infinity(doc, &["tree", "displayDepth"], 0, 64)?;
    validate_bool(doc, &["tree", "summarize"])?;
    validate_string(
        doc,
        &["tree", "sort"],
        "size, size-asc, name, modified, modified-asc, created, or created-asc",
        parse_tree_sort,
    )?;
    validate_bool(doc, &["tree", "bars"])?;
    Ok(())
}

fn env_string<T>(
    env: &Environment,
    var: &'static str,
    expected: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Option<(T, Origin)>, Error> {
    if let Some(value) = env.process(var) {
        let parsed = value.to_str().and_then(&parse).ok_or_else(|| {
            Error::message(format!(
                "Invalid value for {var} from the process environment; use {expected}"
            ))
        })?;
        return Ok(Some((parsed, Origin::EnvironmentVar(var))));
    }
    if let Some((value, path)) = env.dotenv(var) {
        let parsed = parse(value).ok_or_else(|| {
            Error::at(
                "resolve dotenv setting",
                path,
                format!("invalid value for {var}; use {expected}"),
            )
        })?;
        return Ok(Some((parsed, Origin::DotenvVar(path.into(), var))));
    }
    Ok(None)
}

fn env_bool(env: &Environment, var: &'static str) -> Result<Option<(bool, Origin)>, Error> {
    if let Some(value) = env.process(var) {
        let parsed = parse_boolean(value).ok_or_else(|| {
            Error::message(format!(
                "Invalid boolean for {var} from the process environment; use true or false"
            ))
        })?;
        return Ok(Some((parsed, Origin::EnvironmentVar(var))));
    }
    if let Some((value, path)) = env.dotenv(var) {
        let parsed = parse_boolean(OsStr::new(value)).ok_or_else(|| {
            Error::at(
                "resolve dotenv setting",
                path,
                format!("invalid boolean for {var}; use true or false"),
            )
        })?;
        return Ok(Some((parsed, Origin::DotenvVar(path.into(), var))));
    }
    Ok(None)
}

fn layer_string<T>(
    layers: &[(super::Scope, ConfigFile)],
    path: &[&str],
    parse: impl Fn(&str) -> Option<T>,
) -> Option<T> {
    layers
        .iter()
        .rev()
        .find_map(|(_, file)| item_at(file.document.as_table(), path)?.as_str())
        .and_then(parse)
}

fn layer_bool(layers: &[(super::Scope, ConfigFile)], path: &[&str]) -> Option<bool> {
    layers
        .iter()
        .rev()
        .find_map(|(_, file)| item_at(file.document.as_table(), path)?.as_bool())
}

fn layer_tree_depth(layers: &[(super::Scope, ConfigFile)], path: &[&str]) -> Option<TreeDepth> {
    layers.iter().rev().find_map(|(_, file)| {
        let item = item_at(file.document.as_table(), path)?;
        if let Some(v) = item.as_integer() {
            return usize::try_from(v)
                .ok()
                .filter(|&n| (1..=64).contains(&n))
                .map(TreeDepth::Levels);
        }
        item.as_str().and_then(TreeDepth::parse)
    })
}

fn layer_display_depth(
    layers: &[(super::Scope, ConfigFile)],
    path: &[&str],
) -> Option<DisplayDepth> {
    layers.iter().rev().find_map(|(_, file)| {
        let item = item_at(file.document.as_table(), path)?;
        if let Some(v) = item.as_integer() {
            return usize::try_from(v)
                .ok()
                .filter(|&n| n <= 64)
                .map(DisplayDepth::Levels);
        }
        item.as_str().and_then(DisplayDepth::parse)
    })
}

fn layer_int(layers: &[(super::Scope, ConfigFile)], path: &[&str]) -> Option<i64> {
    layers
        .iter()
        .rev()
        .find_map(|(_, file)| item_at(file.document.as_table(), path)?.as_integer())
}

/// Resolve all typed `AppSettings` from process env > `.env` > config layers > defaults.
pub(super) fn resolve_all(
    env: &Environment,
    layers: &[(super::Scope, ConfigFile)],
) -> Result<AppSettings, Error> {
    let defaults = AppSettings::default();
    let output = env_string(env, ENV_OUTPUT, "text or json", OutputFormat::parse)?
        .map(|(v, _)| v)
        .or_else(|| layer_string(layers, &["output"], OutputFormat::parse))
        .unwrap_or(defaults.output);
    let color = env_string(env, ENV_COLOR, "auto, always, or never", parse_color_choice)?
        .map(|(v, _)| v)
        .or_else(|| layer_string(layers, &["color"], parse_color_choice))
        .unwrap_or(defaults.color);
    let colorscheme = env_string(
        env,
        ENV_COLORSCHEME,
        "auto, dark, or light",
        parse_colorscheme,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_string(layers, &["colorscheme"], parse_colorscheme))
    .unwrap_or(defaults.colorscheme);
    let glyphs = env_string(
        env,
        ENV_GLYPHS,
        "auto, utf8, or ascii",
        GlyphPreference::parse,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_string(layers, &["glyphs"], GlyphPreference::parse))
    .unwrap_or(defaults.glyphs);
    let metric = env_string(env, ENV_METRIC, "allocated or apparent", parse_metric)?
        .map(|(v, _)| v)
        .or_else(|| layer_string(layers, &["metric"], parse_metric))
        .unwrap_or(defaults.metric);
    let age = env_string(env, ENV_AGE, "mtime or birth", parse_age)?
        .map(|(v, _)| v)
        .or_else(|| layer_string(layers, &["age"], parse_age))
        .unwrap_or(defaults.age);
    let scan_method = env_string(
        env,
        ENV_SCAN_METHOD,
        "auto, walk, or mft",
        ScanMethodPreference::parse,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_string(layers, &["scanMethod"], ScanMethodPreference::parse))
    .unwrap_or(defaults.scan_method);
    let icons = env_string(
        env,
        ENV_ICONS,
        "auto, nerd, emoji, ascii, always, or never",
        IconPreference::parse,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_string(layers, &["icons"], IconPreference::parse))
    .unwrap_or(defaults.icons);
    let mouse = env_bool(env, ENV_MOUSE)?
        .map(|(v, _)| v)
        .or_else(|| layer_bool(layers, &["mouse"]))
        .unwrap_or(defaults.mouse);
    let read_only = env_bool(env, ENV_READ_ONLY)?
        .map(|(v, _)| v)
        .or_else(|| layer_bool(layers, &["readOnly"]))
        .unwrap_or(defaults.read_only);
    let fps = env_string(env, ENV_FPS, "a positive integer (1..=65535)", parse_fps)?
        .map(|(v, _)| v)
        .or_else(|| {
            layer_int(layers, &["fps"])
                .and_then(|v| u16::try_from(v).ok())
                .and_then(NonZeroU16::new)
        })
        .unwrap_or(defaults.fps);
    let tree_depth = env_string(
        env,
        ENV_TREE_DEPTH,
        "an integer between 1 and 64 or infinity",
        TreeDepth::parse,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_tree_depth(layers, &["tree", "depth"]))
    .unwrap_or(defaults.tree_depth);
    let tree_display_depth = env_string(
        env,
        ENV_TREE_DISPLAY_DEPTH,
        "an integer between 0 and 64 or infinity",
        DisplayDepth::parse,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_display_depth(layers, &["tree", "displayDepth"]))
    .unwrap_or(defaults.tree_display_depth);
    let tree_summarize = env_bool(env, ENV_TREE_SUMMARIZE)?
        .map(|(v, _)| v)
        .or_else(|| layer_bool(layers, &["tree", "summarize"]))
        .unwrap_or(defaults.tree_summarize);
    let tree_sort = env_string(
        env,
        ENV_TREE_SORT,
        "size, size-asc, name, modified, modified-asc, created, or created-asc",
        parse_tree_sort,
    )?
    .map(|(v, _)| v)
    .or_else(|| layer_string(layers, &["tree", "sort"], parse_tree_sort))
    .unwrap_or(defaults.tree_sort);
    let tree_bars = env_bool(env, ENV_TREE_BARS)?
        .map(|(v, _)| v)
        .or_else(|| layer_bool(layers, &["tree", "bars"]))
        .unwrap_or(defaults.tree_bars);

    Ok(AppSettings {
        output,
        color,
        colorscheme,
        glyphs,
        metric,
        age,
        scan_method,
        icons,
        mouse,
        read_only,
        fps,
        tree_depth,
        tree_display_depth,
        tree_summarize,
        tree_sort,
        tree_bars,
    })
}

/// Environment overrides (process env or `.env`) for typed settings other than `vimBindings`,
/// used to display effective overrides in `zdirstat config list` / `get`.
pub(super) fn env_overlays(env: &Environment) -> Result<Vec<(KeyPath, Located)>, Error> {
    let mut out = Vec::new();
    if let Some((v, origin)) = env_string(env, ENV_OUTPUT, "text or json", OutputFormat::parse)? {
        out.push((
            key_path(&["output"]),
            Located {
                value: Value::from(v.as_str()),
                origin,
            },
        ));
    }
    if let Some((v, origin)) =
        env_string(env, ENV_COLOR, "auto, always, or never", parse_color_choice)?
    {
        out.push((
            key_path(&["color"]),
            Located {
                value: Value::from(color_choice_str(v)),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_COLORSCHEME,
        "auto, dark, or light",
        parse_colorscheme,
    )? {
        out.push((
            key_path(&["colorscheme"]),
            Located {
                value: Value::from(colorscheme_str(v)),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_GLYPHS,
        "auto, utf8, or ascii",
        GlyphPreference::parse,
    )? {
        out.push((
            key_path(&["glyphs"]),
            Located {
                value: Value::from(v.as_str()),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(env, ENV_METRIC, "allocated or apparent", parse_metric)? {
        out.push((
            key_path(&["metric"]),
            Located {
                value: Value::from(metric_str(v)),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(env, ENV_AGE, "mtime or birth", parse_age)? {
        out.push((
            key_path(&["age"]),
            Located {
                value: Value::from(age_str(v)),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_SCAN_METHOD,
        "auto, walk, or mft",
        ScanMethodPreference::parse,
    )? {
        out.push((
            key_path(&["scanMethod"]),
            Located {
                value: Value::from(v.as_str()),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_ICONS,
        "auto, nerd, emoji, ascii, always, or never",
        IconPreference::parse,
    )? {
        out.push((
            key_path(&["icons"]),
            Located {
                value: Value::from(v.as_str()),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_bool(env, ENV_MOUSE)? {
        out.push((
            key_path(&["mouse"]),
            Located {
                value: Value::from(v),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_bool(env, ENV_READ_ONLY)? {
        out.push((
            key_path(&["readOnly"]),
            Located {
                value: Value::from(v),
                origin,
            },
        ));
    }
    if let Some((v, origin)) =
        env_string(env, ENV_FPS, "a positive integer (1..=65535)", parse_fps)?
    {
        out.push((
            key_path(&["fps"]),
            Located {
                value: Value::from(i64::from(v.get())),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_TREE_DEPTH,
        "an integer between 1 and 64 or infinity",
        TreeDepth::parse,
    )? {
        out.push((
            key_path(&["tree", "depth"]),
            Located {
                value: v.to_toml_value(),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_TREE_DISPLAY_DEPTH,
        "an integer between 0 and 64 or infinity",
        DisplayDepth::parse,
    )? {
        out.push((
            key_path(&["tree", "displayDepth"]),
            Located {
                value: v.to_toml_value(),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_bool(env, ENV_TREE_SUMMARIZE)? {
        out.push((
            key_path(&["tree", "summarize"]),
            Located {
                value: Value::from(v),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_string(
        env,
        ENV_TREE_SORT,
        "size, size-asc, name, modified, modified-asc, created, or created-asc",
        parse_tree_sort,
    )? {
        out.push((
            key_path(&["tree", "sort"]),
            Located {
                value: Value::from(tree_sort_str(v)),
                origin,
            },
        ));
    }
    if let Some((v, origin)) = env_bool(env, ENV_TREE_BARS)? {
        out.push((
            key_path(&["tree", "bars"]),
            Located {
                value: Value::from(v),
                origin,
            },
        ));
    }
    Ok(out)
}

/// Built-in default value for a known typed key, returned by `zdirstat config get <KEY>`.
pub(super) fn default_located(key: &KeyPath) -> Option<Located> {
    let defaults = AppSettings::default();
    let value = match key.segments() {
        [single] => match single.as_str() {
            "output" => Value::from(defaults.output.as_str()),
            "color" => Value::from(color_choice_str(defaults.color)),
            "colorscheme" => Value::from(colorscheme_str(defaults.colorscheme)),
            "glyphs" => Value::from(defaults.glyphs.as_str()),
            "metric" => Value::from(metric_str(defaults.metric)),
            "age" => Value::from(age_str(defaults.age)),
            "scanMethod" => Value::from(defaults.scan_method.as_str()),
            "icons" => Value::from(defaults.icons.as_str()),
            "mouse" => Value::from(defaults.mouse),
            "readOnly" => Value::from(defaults.read_only),
            "fps" => Value::from(i64::from(defaults.fps.get())),
            _ => return None,
        },
        [first, second] if first == "tree" => match second.as_str() {
            "depth" => defaults.tree_depth.to_toml_value(),
            "displayDepth" => defaults.tree_display_depth.to_toml_value(),
            "summarize" => Value::from(defaults.tree_summarize),
            "sort" => Value::from(tree_sort_str(defaults.tree_sort)),
            "bars" => Value::from(defaults.tree_bars),
            _ => return None,
        },
        _ => return None,
    };
    Some(Located {
        value,
        origin: Origin::Default,
    })
}
