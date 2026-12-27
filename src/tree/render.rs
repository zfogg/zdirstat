//! Terminal text renderer for bounded directory trees (`zdirstat tree`).

use std::{
    fmt::Write as _,
    path::{Component, Path},
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    file_type::{
        EntryIcon, IconColor, ProbePolicy, ResolvedFileType, resolve_entry, resolve_nerd_icon,
        resolve_nerd_icon_by_name,
    },
    map::{Glyphs, StyleRole, escape_label},
    snapshot::{ByteMetric, Bytes, Coverage, Entry, EntryKind},
    util::format::{
        ByteUnits, SizeColor, display_path, ellipsis, format_byte_measure, size_color,
        truncate_path_start,
    },
};

use super::{BoundedTree, TreeLine, TreeLineKind, TreeSort};

/// Eighth-block fill glyphs for smooth proportional bars in UTF-8 mode.
const EIGHTH_BLOCKS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

/// Controls whether and how entry icons are rendered alongside tree names.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconMode {
    /// Show Unicode emoji icons in UTF-8 mode and omit icons in ASCII mode.
    #[default]
    Auto,
    /// Show Unicode emoji icons in UTF-8 mode and ASCII tags (`[D]`, `[C]`, ...) in ASCII mode.
    Always,
    /// Omit icons in all glyph modes.
    Never,
    /// Show `eza`-style Nerd Font v3 icons in UTF-8 mode and ASCII tags in ASCII mode.
    Nerd,
    /// Show Unicode emoji icons in UTF-8 mode and ASCII tags in ASCII mode.
    Emoji,
    /// Show pure ASCII tags (`[D]`, `[C]`, ...) in both UTF-8 and ASCII modes.
    Ascii,
}

/// Presentation options for rendering a [`BoundedTree`] to terminal text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderOptions {
    pub glyphs: Glyphs,
    pub icons: IconMode,
    pub bars: bool,
    pub width: Option<usize>,
    pub is_tty: bool,
    pub probe_local: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Auto,
            bars: true,
            width: None,
            is_tty: false,
            probe_local: false,
        }
    }
}

/// Render a bounded tree as plain unstyled text with zero ANSI escape codes.
pub fn render_tree(tree: &BoundedTree, options: RenderOptions) -> String {
    render_tree_styled(
        tree,
        options,
        |_| anstyle::Style::new(),
        |_| anstyle::Style::new(),
    )
}

/// Render a bounded tree with semantic palette styling.
///
/// When both style callbacks return `anstyle::Style::new()`, zero ANSI escape
/// sequences are emitted.
pub fn render_tree_styled<F, S>(
    tree: &BoundedTree,
    options: RenderOptions,
    role_style: F,
    size_style: S,
) -> String
where
    F: Fn(StyleRole) -> anstyle::Style,
    S: Fn(SizeColor) -> anstyle::Style,
{
    render_tree_styled_with_icons(tree, options, role_style, size_style, |_| {
        anstyle::Style::new()
    })
}

/// Render a bounded tree with semantic palette styling including per-icon foreground colors.
///
/// When all style callbacks return `anstyle::Style::new()`, zero ANSI escape
/// sequences are emitted.
pub fn render_tree_styled_with_icons<F, S, I>(
    tree: &BoundedTree,
    options: RenderOptions,
    role_style: F,
    size_style: S,
    icon_style: I,
) -> String
where
    F: Fn(StyleRole) -> anstyle::Style,
    S: Fn(SizeColor) -> anstyle::Style,
    I: Fn(IconColor) -> anstyle::Style,
{
    let width = options.width.unwrap_or(80);
    let max_cols = options.is_tty.then(|| width.saturating_sub(1));
    let show_pct = width >= 50;
    let show_bar = options.bars && width >= 60;
    let bar_width = if !show_bar {
        0
    } else if width >= 110 {
        16
    } else if width >= 80 {
        12
    } else {
        8
    };

    let formatted_sizes: Vec<Option<String>> = tree
        .lines
        .iter()
        .map(|line| match &line.kind {
            TreeLineKind::Entry { entry, .. } => Some(format_byte_measure(
                entry.subtree_bytes.get(tree.effective_metric),
                ByteUnits::Iec,
            )),
            TreeLineKind::More { .. } => None,
        })
        .collect();

    let size_width = formatted_sizes
        .iter()
        .flatten()
        .map(|text| text.width())
        .max()
        .unwrap_or(0);

    let mut prefix_width = size_width + 2;
    if show_pct {
        prefix_width += 4 + 2;
    }
    if show_bar {
        prefix_width += bar_width + 2;
    }

    let root_total = match tree.root.subtree_bytes.get(tree.effective_metric) {
        Bytes::Known(total) | Bytes::Partial(total) if total > 0 => Some(total),
        Bytes::Known(_) | Bytes::Partial(_) | Bytes::Unknown => None,
    };

    let focus_style = role_style(StyleRole::Focus);
    let muted_style = role_style(StyleRole::Muted);
    let rule_style = role_style(StyleRole::Rule);
    let warning_style = role_style(StyleRole::Warning);
    let plain = anstyle::Style::new();

    let mut output = String::new();

    // Header line
    let header_spans = build_header_spans(
        tree,
        options.glyphs,
        max_cols,
        focus_style,
        muted_style,
        warning_style,
    );
    emit_line(
        &mut output,
        &header_spans,
        max_cols,
        options.glyphs,
        muted_style,
    );

    // Body rows
    for (line, formatted_size) in tree.lines.iter().zip(formatted_sizes.iter()) {
        let mut spans: Vec<Span> = Vec::with_capacity(12);
        match &line.kind {
            TreeLineKind::Entry {
                entry,
                display_path: entry_display_path,
                expanded,
                child_count,
            } => {
                let bytes = entry.subtree_bytes.get(tree.effective_metric);
                let size_text = formatted_size.as_deref().unwrap_or("");
                let pad = size_width.saturating_sub(size_text.width());
                if pad > 0 {
                    spans.push(Span::new(plain, " ".repeat(pad)));
                }
                push_size_spans(&mut spans, bytes, size_text, &size_style, warning_style);

                if show_pct {
                    spans.push(Span::new(plain, "  ".to_owned()));
                    spans.push(Span::new(muted_style, format_pct(bytes, root_total)));
                }

                if show_bar {
                    spans.push(Span::new(plain, "  ".to_owned()));
                    push_bar_spans(
                        &mut spans,
                        bytes,
                        root_total,
                        bar_width,
                        options.glyphs,
                        focus_style,
                        warning_style,
                        rule_style,
                    );
                }

                spans.push(Span::new(plain, "  ".to_owned()));

                let connectors = format_connectors(line, options.glyphs);
                if !connectors.is_empty() {
                    spans.push(Span::new(rule_style, connectors));
                }

                let icon = resolve_icon(entry, *expanded, options, &icon_style);
                if let Some((icon_glyph, style)) = icon {
                    spans.push(Span::new(style, icon_glyph.to_owned()));
                    spans.push(Span::new(plain, " ".to_owned()));
                }

                let mut name = entry_name(entry_display_path, options.glyphs);
                if entry.kind == EntryKind::Directory && !name.ends_with(std::path::is_separator) {
                    name.push('/');
                }
                if entry.kind == EntryKind::Symlink && icon.is_none() {
                    name.push('@');
                }

                let name_style = if entry.kind == EntryKind::Directory {
                    focus_style
                } else {
                    plain
                };
                spans.push(Span::new(name_style, name));

                if entry.kind == EntryKind::Directory
                    && let Some(count) = child_count
                {
                    spans.push(Span::new(plain, " ".to_owned()));
                    spans.push(Span::new(
                        icon_style(IconColor::Purple),
                        format!("({count})"),
                    ));
                }

                if is_hardlink_alias(entry, tree.effective_metric) {
                    spans.push(Span::new(muted_style, " (hardlink)".to_owned()));
                }
            }
            TreeLineKind::More { omitted } => {
                spans.push(Span::new(plain, " ".repeat(prefix_width)));
                let connectors = format_connectors(line, options.glyphs);
                if !connectors.is_empty() {
                    spans.push(Span::new(rule_style, connectors));
                }
                let more_label = match options.glyphs {
                    Glyphs::Utf8 => format!("… {omitted} more"),
                    Glyphs::Ascii => format!("... {omitted} more"),
                };
                spans.push(Span::new(muted_style, more_label));
            }
        }

        emit_line(&mut output, &spans, max_cols, options.glyphs, muted_style);
    }

    output
}

struct Span {
    style: anstyle::Style,
    text: String,
}

impl Span {
    fn new(style: anstyle::Style, text: String) -> Self {
        Self { style, text }
    }
}

fn push_styled(out: &mut String, style: anstyle::Style, text: &str) {
    if text.is_empty() {
        return;
    }
    if style == anstyle::Style::new() {
        out.push_str(text);
    } else {
        write!(out, "{style}{text}{style:#}").unwrap();
    }
}

fn grapheme_width(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

fn emit_line(
    out: &mut String,
    spans: &[Span],
    max_cols: Option<usize>,
    glyphs: Glyphs,
    ellipsis_style: anstyle::Style,
) {
    let Some(max_cols) = max_cols else {
        for span in spans {
            push_styled(out, span.style, &span.text);
        }
        out.push('\n');
        return;
    };

    let total_width: usize = spans.iter().map(|span| grapheme_width(&span.text)).sum();
    if total_width <= max_cols {
        for span in spans {
            push_styled(out, span.style, &span.text);
        }
        out.push('\n');
        return;
    }

    let marker = ellipsis(glyphs);
    let marker_width = grapheme_width(marker);
    if max_cols < marker_width {
        let clipped: String = marker.chars().take(max_cols).collect();
        push_styled(out, ellipsis_style, &clipped);
        out.push('\n');
        return;
    }

    let budget = max_cols - marker_width;
    let mut used = 0usize;
    for span in spans {
        if used >= budget {
            break;
        }
        let mut chunk_end = 0usize;
        let mut hit_limit = false;
        for (idx, grapheme) in span.text.grapheme_indices(true) {
            let width = grapheme.width();
            if used + width > budget {
                hit_limit = true;
                break;
            }
            used += width;
            chunk_end = idx + grapheme.len();
        }
        if chunk_end > 0 {
            push_styled(out, span.style, &span.text[..chunk_end]);
        }
        if hit_limit {
            break;
        }
    }
    push_styled(out, ellipsis_style, marker);
    out.push('\n');
}

fn build_header_spans(
    tree: &BoundedTree,
    glyphs: Glyphs,
    max_cols: Option<usize>,
    focus_style: anstyle::Style,
    muted_style: anstyle::Style,
    warning_style: anstyle::Style,
) -> Vec<Span> {
    const MIN_TRUNCATED_PATH_COLS: usize = 6;

    let sep = match glyphs {
        Glyphs::Utf8 => " · ",
        Glyphs::Ascii => " | ",
    };
    let mut root_text = display_path(&tree.root_display_path, glyphs);
    let metric = metric_label(tree.requested_metric, tree.effective_metric);
    let sort = sort_label(tree.sort);

    let depth_text = if tree.max_depth == usize::MAX {
        "infinity".to_owned()
    } else {
        tree.max_depth.to_string()
    };
    let mut suffix_spans = vec![Span::new(
        muted_style,
        format!("{sep}{metric}{sep}sort: {sort}{sep}depth {depth_text}"),
    )];

    if tree.root.coverage != Coverage::Complete {
        suffix_spans.push(Span::new(muted_style, sep.to_owned()));
        suffix_spans.push(Span::new(warning_style, "partial coverage".to_owned()));
    }
    if tree.root.stale {
        suffix_spans.push(Span::new(muted_style, sep.to_owned()));
        suffix_spans.push(Span::new(warning_style, "stale".to_owned()));
    }

    if let Some(max_cols) = max_cols {
        let root_width = grapheme_width(&root_text);
        let suffix_width: usize = suffix_spans
            .iter()
            .map(|span| grapheme_width(&span.text))
            .sum();
        if root_width.saturating_add(suffix_width) > max_cols
            && max_cols >= suffix_width.saturating_add(MIN_TRUNCATED_PATH_COLS)
        {
            root_text = truncate_path_start(&root_text, max_cols - suffix_width, glyphs);
        }
    }

    let mut spans = Vec::with_capacity(1 + suffix_spans.len());
    spans.push(Span::new(focus_style, root_text));
    spans.extend(suffix_spans);
    spans
}

fn metric_label(requested: ByteMetric, effective: ByteMetric) -> &'static str {
    if requested != effective && effective == ByteMetric::Apparent {
        "apparent (allocated unavailable)"
    } else {
        match effective {
            ByteMetric::Allocated => "allocated",
            ByteMetric::Apparent => "apparent",
        }
    }
}

fn sort_label(sort: TreeSort) -> &'static str {
    match sort {
        TreeSort::Size => "size",
        TreeSort::SizeAscending => "size-asc",
        TreeSort::Name => "name",
        TreeSort::Modified => "modified",
        TreeSort::ModifiedAscending => "modified-asc",
        TreeSort::Created => "created",
        TreeSort::CreatedAscending => "created-asc",
    }
}

fn push_size_spans<S>(
    spans: &mut Vec<Span>,
    bytes: Bytes,
    text: &str,
    size_style: &S,
    warning_style: anstyle::Style,
) where
    S: Fn(SizeColor) -> anstyle::Style,
{
    let plain = anstyle::Style::new();
    match bytes {
        Bytes::Unknown => {
            spans.push(Span::new(warning_style, text.to_owned()));
        }
        Bytes::Known(_) => {
            let split = numeric_prefix_end(text);
            if let Some(color) = size_color(bytes) {
                spans.push(Span::new(size_style(color), text[..split].to_owned()));
                if split < text.len() {
                    spans.push(Span::new(plain, text[split..].to_owned()));
                }
            } else {
                spans.push(Span::new(plain, text.to_owned()));
            }
        }
        Bytes::Partial(_) => {
            let (body, has_partial) = match text.strip_suffix(" partial") {
                Some(body) => (body, true),
                None => (text, false),
            };
            let split = numeric_prefix_end(body);
            if let Some(color) = size_color(bytes) {
                spans.push(Span::new(size_style(color), body[..split].to_owned()));
                if split < body.len() {
                    spans.push(Span::new(plain, body[split..].to_owned()));
                }
            } else {
                spans.push(Span::new(plain, body.to_owned()));
            }
            if has_partial {
                spans.push(Span::new(plain, " ".to_owned()));
                spans.push(Span::new(warning_style, "partial".to_owned()));
            }
        }
    }
}

fn numeric_prefix_end(text: &str) -> usize {
    text.find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(text.len())
}

fn format_pct(bytes: Bytes, root_total: Option<u64>) -> String {
    let value = match bytes {
        Bytes::Unknown => return "   ?".to_owned(),
        Bytes::Known(value) | Bytes::Partial(value) => value,
    };
    let Some(total) = root_total else {
        return "   -".to_owned();
    };
    if value == 0 {
        return "  0%".to_owned();
    }
    let ratio = value as f64 / total as f64;
    if ratio < 0.005 {
        return " <1%".to_owned();
    }
    let pct = (ratio.clamp(0.0, 1.0) * 100.0).round() as u64;
    format!("{pct:>3}%")
}

#[allow(clippy::too_many_arguments)]
fn push_bar_spans(
    spans: &mut Vec<Span>,
    bytes: Bytes,
    root_total: Option<u64>,
    bar_width: usize,
    glyphs: Glyphs,
    focus_style: anstyle::Style,
    warning_style: anstyle::Style,
    rule_style: anstyle::Style,
) {
    let plain = anstyle::Style::new();
    let (value, fill_style) = match bytes {
        Bytes::Unknown => {
            spans.push(Span::new(plain, " ".repeat(bar_width)));
            return;
        }
        Bytes::Known(value) => (value, focus_style),
        Bytes::Partial(value) => (value, warning_style),
    };

    if root_total.is_none() && value > 0 {
        spans.push(Span::new(plain, " ".repeat(bar_width)));
        return;
    }

    let ratio = match root_total {
        Some(total) if total > 0 => (value as f64 / total as f64).clamp(0.0, 1.0),
        _ => 0.0,
    };

    match glyphs {
        Glyphs::Utf8 => {
            let max_eighths = bar_width * 8;
            let total_eighths = ((ratio * max_eighths as f64).round() as usize).min(max_eighths);
            let full_cells = total_eighths / 8;
            let remainder = total_eighths % 8;
            let mut filled = String::with_capacity((full_cells + usize::from(remainder > 0)) * 3);
            for _ in 0..full_cells {
                filled.push('█');
            }
            if remainder > 0 {
                filled.push(EIGHTH_BLOCKS[remainder]);
            }
            let empty_cells = bar_width - full_cells - usize::from(remainder > 0);
            if !filled.is_empty() {
                spans.push(Span::new(fill_style, filled));
            }
            if empty_cells > 0 {
                spans.push(Span::new(rule_style, "░".repeat(empty_cells)));
            }
        }
        Glyphs::Ascii => {
            let filled_cells = ((ratio * bar_width as f64).round() as usize).min(bar_width);
            let empty_cells = bar_width - filled_cells;
            if filled_cells > 0 {
                spans.push(Span::new(fill_style, "#".repeat(filled_cells)));
            }
            if empty_cells > 0 {
                spans.push(Span::new(rule_style, "-".repeat(empty_cells)));
            }
        }
    }
}

fn format_connectors(line: &TreeLine, glyphs: Glyphs) -> String {
    if line.depth == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(line.depth * 6);
    for &cont in &line.ancestors_continue {
        match (glyphs, cont) {
            (Glyphs::Utf8, true) => out.push_str("│   "),
            (Glyphs::Ascii, true) => out.push_str("|   "),
            (_, false) => out.push_str("    "),
        }
    }
    match (glyphs, line.is_last) {
        (Glyphs::Utf8, true) => out.push_str("└── "),
        (Glyphs::Utf8, false) => out.push_str("├── "),
        (Glyphs::Ascii, true) => out.push_str("`-- "),
        (Glyphs::Ascii, false) => out.push_str("|-- "),
    }
    out
}

fn resolve_icon<I>(
    entry: &Entry,
    expanded: bool,
    options: RenderOptions,
    icon_style: &I,
) -> Option<(&'static str, anstyle::Style)>
where
    I: Fn(IconColor) -> anstyle::Style,
{
    resolve_icon_with(entry, expanded, options, icon_style, resolve_entry)
}

fn resolve_icon_with<I, P>(
    entry: &Entry,
    expanded: bool,
    options: RenderOptions,
    icon_style: &I,
    resolve_file_type: P,
) -> Option<(&'static str, anstyle::Style)>
where
    I: Fn(IconColor) -> anstyle::Style,
    P: FnOnce(&Path, EntryKind, ProbePolicy) -> ResolvedFileType,
{
    let show_icon = match (options.glyphs, options.icons) {
        (Glyphs::Ascii, IconMode::Auto | IconMode::Never) => false,
        (Glyphs::Ascii, IconMode::Always | IconMode::Nerd | IconMode::Emoji | IconMode::Ascii) => {
            true
        }
        (Glyphs::Utf8, IconMode::Never) => false,
        (
            Glyphs::Utf8,
            IconMode::Auto | IconMode::Always | IconMode::Nerd | IconMode::Emoji | IconMode::Ascii,
        ) => true,
    };
    if !show_icon {
        return None;
    }

    if options.glyphs == Glyphs::Utf8
        && options.icons == IconMode::Nerd
        && let Some(nerd) = resolve_nerd_icon_by_name(&entry.path, entry.kind, expanded)
    {
        return Some((nerd.glyph, icon_style(nerd.color)));
    }

    let policy = if options.probe_local {
        ProbePolicy::ProbeUnknownLocal
    } else {
        ProbePolicy::NameOnly
    };
    let resolved = resolve_file_type(&entry.path, entry.kind, policy);
    let entry_icon = if entry.kind == EntryKind::Directory {
        EntryIcon::for_directory(expanded)
    } else {
        resolved.icon
    };

    match (options.glyphs, options.icons) {
        (Glyphs::Ascii, _) | (Glyphs::Utf8, IconMode::Ascii) => Some((
            entry_icon.ascii_tag(),
            icon_style(IconColor::from(entry_icon)),
        )),
        (Glyphs::Utf8, IconMode::Nerd) => {
            let nerd = resolve_nerd_icon(&entry.path, entry.kind, expanded, &resolved);
            Some((nerd.glyph, icon_style(nerd.color)))
        }
        (Glyphs::Utf8, IconMode::Emoji | IconMode::Auto | IconMode::Always) => {
            Some((entry_icon.utf8(), anstyle::Style::new()))
        }
        (Glyphs::Utf8, IconMode::Never) => None,
    }
}

fn entry_name(path: &Path, glyphs: Glyphs) -> String {
    if let Some(name) = path.file_name() {
        return escape_label(name, glyphs);
    }

    let mut output = String::new();
    let mut after_name = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                #[cfg(windows)]
                {
                    use std::path::Prefix;
                    let safe = |part| escape_label(part, glyphs);
                    output = match prefix.kind() {
                        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                            format!("{}:", char::from(drive))
                        }
                        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                            format!(r"\\{}\{}", safe(server), safe(share))
                        }
                        Prefix::DeviceNS(device) => format!(r"\\.\{}", safe(device)),
                        Prefix::Verbatim(device) => format!(r"\\?\{}", safe(device)),
                    };
                }
                #[cfg(not(windows))]
                let _ = prefix;
            }
            Component::RootDir => {
                output.push(std::path::MAIN_SEPARATOR);
                after_name = false;
            }
            other => {
                if after_name {
                    output.push(std::path::MAIN_SEPARATOR);
                }
                output.push_str(&escape_label(other.as_os_str(), glyphs));
                after_name = true;
            }
        }
    }

    if output.is_empty() {
        escape_label(path.as_os_str(), glyphs)
    } else {
        output
    }
}

fn is_hardlink_alias(entry: &Entry, metric: ByteMetric) -> bool {
    entry.kind == EntryKind::File
        && matches!(
            entry.subtree_bytes.get(metric),
            Bytes::Known(0) | Bytes::Partial(0)
        )
        && matches!(
            entry.observed_bytes.get(metric),
            Bytes::Known(n) | Bytes::Partial(n) if n > 0
        )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::{
        palette::{ColorDepth, TerminalPalette, Theme},
        snapshot::{ByteSizes, Counts},
    };

    use super::*;

    fn known(apparent: u64, allocated: u64) -> ByteSizes {
        ByteSizes {
            apparent: Bytes::Known(apparent),
            allocated: Bytes::Known(allocated),
        }
    }

    fn make_entry(
        id: u64,
        parent: Option<u64>,
        path: &str,
        kind: EntryKind,
        observed_bytes: ByteSizes,
        subtree_bytes: ByteSizes,
    ) -> Entry {
        Entry {
            id: crate::snapshot::EntryId(id),
            parent: parent.map(crate::snapshot::EntryId),
            path: PathBuf::from(path),
            kind,
            object: None,
            observed_bytes,
            subtree_bytes,
            descendants: Counts::default(),
            observed_at: None,
            modified_at: None,
            created_at: None,
            coverage: Coverage::Complete,
            stale: false,
        }
    }

    fn strip_ansi(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for code in chars.by_ref() {
                    if ('@'..='~').contains(&code) {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn sample_tree() -> BoundedTree {
        let root = make_entry(
            1,
            None,
            "/tmp/project",
            EntryKind::Directory,
            known(0, 0),
            known(1000, 1000),
        );
        let src_dir = make_entry(
            2,
            Some(1),
            "/tmp/project/src",
            EntryKind::Directory,
            known(0, 0),
            known(800, 800),
        );
        let main_rs = make_entry(
            3,
            Some(2),
            "/tmp/project/src/main.rs",
            EntryKind::File,
            known(600, 600),
            known(600, 600),
        );
        let collapsed_dir = make_entry(
            4,
            Some(2),
            "/tmp/project/src/nested",
            EntryKind::Directory,
            known(0, 0),
            known(200, 200),
        );
        let link = make_entry(
            5,
            Some(1),
            "/tmp/project/latest",
            EntryKind::Symlink,
            known(1, 1),
            known(1, 1),
        );
        let readme = make_entry(
            6,
            Some(1),
            "/tmp/project/README.md",
            EntryKind::File,
            known(199, 199),
            known(199, 199),
        );

        BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("/tmp/project"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Size,
            max_depth: 3,
            limit: 20,
            summarize: true,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("/tmp/project"),
                        expanded: true,
                        child_count: Some(3),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: src_dir,
                        display_path: PathBuf::from("/tmp/project/src"),
                        expanded: true,
                        child_count: Some(6),
                    },
                },
                TreeLine {
                    depth: 2,
                    ancestors_continue: vec![true],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: main_rs,
                        display_path: PathBuf::from("/tmp/project/src/main.rs"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 2,
                    ancestors_continue: vec![true],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: collapsed_dir,
                        display_path: PathBuf::from("/tmp/project/src/nested"),
                        expanded: false,
                        child_count: Some(0),
                    },
                },
                TreeLine {
                    depth: 2,
                    ancestors_continue: vec![true],
                    is_last: true,
                    kind: TreeLineKind::More { omitted: 4 },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: readme,
                        display_path: PathBuf::from("/tmp/project/README.md"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: link,
                        display_path: PathBuf::from("/tmp/project/latest"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        }
    }

    #[test]
    fn utf8_full_layout_connectors_bars_icons_and_more_alignment() {
        let tree = sample_tree();
        let output = render_tree(&tree, RenderOptions::default());
        assert!(!output.contains('\x1b'));

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "{} · allocated · sort: size · depth 3",
                display_path(&tree.root_display_path, Glyphs::Utf8)
            )
        );
        // 1000 B (6 cols), 100%, 12-char bar
        assert_eq!(lines[1], "1000 B  100%  ████████████  📂 project/ (3)");
        // 800 B -> 80% -> 76.8 -> 77 eighths = 9 full + 5/8 (▋) + 2 empty
        assert_eq!(lines[2], " 800 B   80%  █████████▋░░  ├── 📂 src/ (6)");
        // 600 B -> 60% -> 57.6 -> 58 eighths = 7 full + 2/8 (▎) + 4 empty
        assert_eq!(lines[3], " 600 B   60%  ███████▎░░░░  │   ├── 📜 main.rs");
        // Collapsed dir gets 📁
        assert_eq!(
            lines[4],
            " 200 B   20%  ██▍░░░░░░░░░  │   ├── 📁 nested/ (0)"
        );
        // More row aligns connector directly beneath ├── / │   ├──
        // Prefix width = 6 + 2 + 4 + 2 + 12 + 2 = 28 spaces
        assert_eq!(lines[5], "                            │   └── … 4 more");
        assert_eq!(lines[6], " 199 B   20%  ██▍░░░░░░░░░  ├── 📝 README.md");
        // 1/1000 = 0.001 < 0.005 -> <1%, symlink gets 🔗 without trailing @ in UTF-8
        assert_eq!(lines[7], "   1 B   <1%  ░░░░░░░░░░░░  └── 🔗 latest");
    }

    #[test]
    fn ascii_layout_and_icon_modes_stay_pure_ascii() {
        let tree = sample_tree();

        // Auto in ASCII mode omits icons and appends @ to symlinks
        let auto_out = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                icons: IconMode::Auto,
                ..RenderOptions::default()
            },
        );
        assert!(auto_out.is_ascii());
        let lines: Vec<&str> = auto_out.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "{} | allocated | sort: size | depth 3",
                display_path(&tree.root_display_path, Glyphs::Ascii)
            )
        );
        assert_eq!(lines[1], "1000 B  100%  ############  project/ (3)");
        assert_eq!(lines[2], " 800 B   80%  ##########--  |-- src/ (6)");
        assert_eq!(lines[3], " 600 B   60%  #######-----  |   |-- main.rs");
        assert_eq!(lines[4], " 200 B   20%  ##----------  |   |-- nested/ (0)");
        assert_eq!(lines[5], "                            |   `-- ... 4 more");
        assert_eq!(lines[6], " 199 B   20%  ##----------  |-- README.md");
        assert_eq!(lines[7], "   1 B   <1%  ------------  `-- latest@");

        // Always in ASCII mode uses ASCII tags and NEVER leaks UTF-8
        let always_out = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                icons: IconMode::Always,
                ..RenderOptions::default()
            },
        );
        assert!(always_out.is_ascii());
        let always_lines: Vec<&str> = always_out.lines().collect();
        assert!(always_lines[1].ends_with("[D] project/ (3)"));
        assert!(always_lines[3].ends_with("[C] main.rs"));
        assert!(always_lines[4].ends_with("[D] nested/ (0)"));
        assert!(always_lines[6].ends_with("[T] README.md"));
        assert!(always_lines[7].ends_with("[L] latest"));
        assert!(!always_lines[7].ends_with('@'));

        // Never in ASCII mode omits tags and appends @ to symlinks
        let never_ascii = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                icons: IconMode::Never,
                ..RenderOptions::default()
            },
        );
        assert!(never_ascii.is_ascii());
        let never_ascii_lines: Vec<&str> = never_ascii.lines().collect();
        assert!(never_ascii_lines[7].ends_with("`-- latest@"));

        // Always in UTF-8 mode uses 🔗 without redundant @
        let always_utf8 = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Utf8,
                icons: IconMode::Always,
                ..RenderOptions::default()
            },
        );
        let always_utf8_lines: Vec<&str> = always_utf8.lines().collect();
        assert!(always_utf8_lines[7].ends_with("└── 🔗 latest"));
        assert!(!always_utf8_lines[7].ends_with('@'));

        // Never in UTF-8 mode omits icons and appends @ to symlinks
        let never_utf8 = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Utf8,
                icons: IconMode::Never,
                ..RenderOptions::default()
            },
        );
        let never_lines: Vec<&str> = never_utf8.lines().collect();
        assert!(never_lines[1].ends_with("  project/ (3)"));
        assert!(!never_lines[1].contains('📂'));
        assert!(never_lines[7].ends_with("└── latest@"));
    }

    #[test]
    fn partial_coverage_unknown_hardlink_stale_and_metric_fallback() {
        let mut root = make_entry(
            1,
            None,
            "seed",
            EntryKind::Directory,
            known(0, 0),
            ByteSizes {
                apparent: Bytes::Partial(80),
                allocated: Bytes::Unknown,
            },
        );
        root.coverage = Coverage::Partial;
        root.stale = true;

        let docs = make_entry(
            2,
            Some(1),
            "seed/docs",
            EntryKind::Directory,
            known(0, 0),
            ByteSizes {
                apparent: Bytes::Known(48),
                allocated: Bytes::Unknown,
            },
        );
        let archive = make_entry(
            3,
            Some(1),
            "seed/archive.tar.gz",
            EntryKind::File,
            known(32, 0),
            ByteSizes {
                apparent: Bytes::Known(32),
                allocated: Bytes::Unknown,
            },
        );
        let alias = make_entry(
            4,
            Some(1),
            "seed/alias.txt",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Known(32),
                allocated: Bytes::Unknown,
            },
            ByteSizes {
                apparent: Bytes::Known(0),
                allocated: Bytes::Unknown,
            },
        );
        let unknown = make_entry(
            5,
            Some(1),
            "seed/unknown.bin",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        );

        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("seed"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Apparent,
            sort: TreeSort::ModifiedAscending,
            max_depth: 2,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("seed"),
                        expanded: true,
                        child_count: Some(4),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: docs,
                        display_path: PathBuf::from("seed/docs"),
                        expanded: false,
                        child_count: Some(2),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: archive,
                        display_path: PathBuf::from("seed/archive.tar.gz"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: alias,
                        display_path: PathBuf::from("seed/alias.txt"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: unknown,
                        display_path: PathBuf::from("seed/unknown.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };

        let output = render_tree(&tree, RenderOptions::default());
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(
            lines[0],
            "seed · apparent (allocated unavailable) · sort: modified-asc · depth 2 · partial coverage · stale"
        );
        assert_eq!(lines[1], "80 B partial  100%  ████████████  📂 seed/ (4)");
        assert_eq!(
            lines[2],
            "        48 B   60%  ███████▎░░░░  ├── 📁 docs/ (2)"
        );
        assert_eq!(
            lines[3],
            "        32 B   40%  ████▊░░░░░░░  ├── 📦 archive.tar.gz"
        );
        assert_eq!(
            lines[4],
            "         0 B    0%  ░░░░░░░░░░░░  ├── 📝 alias.txt (hardlink)"
        );
        assert_eq!(
            lines[5],
            " unavailable     ?                └── 📄 unknown.bin"
        );

        // Verify zero/unknown root total renders '-' pct and empty track (spaces for Unknown)
        let zero_root = make_entry(
            1,
            None,
            "empty",
            EntryKind::Directory,
            known(0, 0),
            known(0, 0),
        );
        let zero_file = make_entry(
            2,
            Some(1),
            "empty/a",
            EntryKind::File,
            known(0, 0),
            known(0, 0),
        );
        let unk_file = make_entry(
            3,
            Some(1),
            "empty/b",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        );
        let zero_tree = BoundedTree {
            root: zero_root.clone(),
            root_display_path: PathBuf::from("empty"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Name,
            max_depth: 1,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: zero_root,
                        display_path: PathBuf::from("empty"),
                        expanded: true,
                        child_count: Some(2),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: zero_file,
                        display_path: PathBuf::from("empty/a"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: unk_file,
                        display_path: PathBuf::from("empty/b"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };
        let zero_out = render_tree(&zero_tree, RenderOptions::default());
        let zlines: Vec<&str> = zero_out.lines().collect();
        assert_eq!(zlines[1], "        0 B     -  ░░░░░░░░░░░░  📂 empty/ (2)");
        assert_eq!(zlines[2], "        0 B     -  ░░░░░░░░░░░░  ├── 📄 a");
        assert_eq!(zlines[3], "unavailable     ?                └── 📄 b");
    }

    #[test]
    fn responsive_widths_bars_toggle_and_tty_clipping_vs_piped() {
        let root = make_entry(
            1,
            None,
            "/tmp/project",
            EntryKind::Directory,
            known(0, 0),
            known(1000, 1000),
        );
        let long_file = make_entry(
            2,
            Some(1),
            "/tmp/project/super_duper_extraordinarily_long_filename_for_testing_clipping.rs",
            EntryKind::File,
            known(1000, 1000),
            known(1000, 1000),
        );
        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("/tmp/project"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Size,
            max_depth: 1,
            limit: 10,
            summarize: true,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("/tmp/project"),
                        expanded: true,
                        child_count: Some(4),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: long_file,
                        display_path: PathBuf::from(
                            "/tmp/project/super_duper_extraordinarily_long_filename_for_testing_clipping.rs",
                        ),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::More { omitted: 3 },
                },
            ],
        };

        // width = 40: hides PCT and BAR
        let w40 = render_tree(
            &tree,
            RenderOptions {
                width: Some(40),
                is_tty: false,
                ..RenderOptions::default()
            },
        );
        let l40: Vec<&str> = w40.lines().collect();
        assert_eq!(l40[1], "1000 B  📂 project/ (4)");
        // Piped preserves full filename without truncation
        assert!(
            l40[2].ends_with("super_duper_extraordinarily_long_filename_for_testing_clipping.rs")
        );
        assert_eq!(l40[3], "        └── … 3 more");

        // width = 55: shows PCT, hides BAR
        let w55 = render_tree(
            &tree,
            RenderOptions {
                width: Some(55),
                ..RenderOptions::default()
            },
        );
        let l55: Vec<&str> = w55.lines().collect();
        assert_eq!(l55[1], "1000 B  100%  📂 project/ (4)");
        assert_eq!(l55[3], "              └── … 3 more");

        // width = 70: 8-col bar
        let w70 = render_tree(
            &tree,
            RenderOptions {
                width: Some(70),
                ..RenderOptions::default()
            },
        );
        assert_eq!(
            w70.lines().nth(1).unwrap(),
            "1000 B  100%  ████████  📂 project/ (4)"
        );

        // width = 90: 12-col bar
        let w90 = render_tree(
            &tree,
            RenderOptions {
                width: Some(90),
                ..RenderOptions::default()
            },
        );
        assert_eq!(
            w90.lines().nth(1).unwrap(),
            "1000 B  100%  ████████████  📂 project/ (4)"
        );

        // width = 120: 16-col bar
        let w120 = render_tree(
            &tree,
            RenderOptions {
                width: Some(120),
                ..RenderOptions::default()
            },
        );
        assert_eq!(
            w120.lines().nth(1).unwrap(),
            "1000 B  100%  ████████████████  📂 project/ (4)"
        );

        // bars: false omits bar even at width 120
        let no_bars = render_tree(
            &tree,
            RenderOptions {
                bars: false,
                width: Some(120),
                ..RenderOptions::default()
            },
        );
        assert_eq!(
            no_bars.lines().nth(1).unwrap(),
            "1000 B  100%  📂 project/ (4)"
        );

        // TTY clipping enforces plain display width <= width - 1 in UTF-8 and ASCII
        for glyphs in [Glyphs::Utf8, Glyphs::Ascii] {
            let clipped = render_tree(
                &tree,
                RenderOptions {
                    glyphs,
                    width: Some(40),
                    is_tty: true,
                    ..RenderOptions::default()
                },
            );
            for line in clipped.lines() {
                assert!(
                    grapheme_width(line) <= 39,
                    "line exceeded 39 cols ({} cols): {line:?}",
                    grapheme_width(line)
                );
            }
            let file_line = clipped.lines().nth(2).unwrap();
            let expected_suffix = match glyphs {
                Glyphs::Utf8 => "…",
                Glyphs::Ascii => "...",
            };
            assert!(file_line.ends_with(expected_suffix), "got: {file_line:?}");
        }
    }

    #[test]
    fn styled_output_preserves_alignment_resets_and_plain_has_zero_escapes() {
        let tree = sample_tree();
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let options = RenderOptions {
            width: Some(80),
            is_tty: true,
            ..RenderOptions::default()
        };

        let plain = render_tree(&tree, options);
        assert!(!plain.contains('\x1b'));

        let styled = render_tree_styled(
            &tree,
            options,
            |role| palette.anstyle(role),
            |color| palette.size_anstyle(color),
        );
        assert!(styled.contains("\x1b["));
        assert_eq!(strip_ansi(&styled), plain);

        // Verify Monochrome palette emits zero ANSI escapes
        let mono = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::Monochrome,
        };
        let mono_out = render_tree_styled(
            &tree,
            options,
            |role| mono.anstyle(role),
            |color| mono.size_anstyle(color),
        );
        assert!(!mono_out.contains('\x1b'));
        assert_eq!(mono_out, plain);

        // Styled TTY clipping keeps ANSI resets balanced even when clipping inside a styled span
        let mut long_tree = sample_tree();
        if let TreeLineKind::Entry {
            ref mut display_path,
            ..
        } = long_tree.lines[1].kind
        {
            *display_path = PathBuf::from("/tmp/project/very_long_directory_name_that_must_clip");
        }
        let clipped_styled = render_tree_styled(
            &long_tree,
            RenderOptions {
                width: Some(36),
                is_tty: true,
                ..RenderOptions::default()
            },
            |role| palette.anstyle(role),
            |color| palette.size_anstyle(color),
        );
        for line in clipped_styled.lines() {
            assert!(grapheme_width(&strip_ansi(line)) <= 35);
            // Every styled segment is closed before EOL (last escape sequence is a reset).
            if let Some(last_esc) = line.rfind("\x1b[") {
                assert!(
                    line[last_esc..].starts_with("\x1b[0m"),
                    "unclosed ANSI escape in line: {line:?}"
                );
            }
        }
        let clipped_dir_line = clipped_styled.lines().nth(2).unwrap();
        assert!(strip_ansi(clipped_dir_line).ends_with('…'));
        assert!(clipped_dir_line.ends_with("\x1b[0m"));
    }

    #[test]
    fn hostile_control_chars_and_wide_cjk_names_are_escaped_and_aligned() {
        let root = make_entry(
            1,
            None,
            "/",
            EntryKind::Directory,
            known(0, 0),
            known(300, 300),
        );
        let hostile = make_entry(
            2,
            Some(1),
            "/bad\n\x1b[31m\u{202e}evil.txt",
            EntryKind::File,
            known(200, 200),
            known(200, 200),
        );
        let wide = make_entry(
            3,
            Some(1),
            "/界界界界界界界界界界界界界界.rs",
            EntryKind::File,
            known(100, 100),
            known(100, 100),
        );
        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("/"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Size,
            max_depth: 1,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("/"),
                        expanded: true,
                        child_count: Some(2),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: hostile,
                        display_path: PathBuf::from("/bad\n\x1b[31m\u{202e}evil.txt"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: wide,
                        display_path: PathBuf::from("/界界界界界界界界界界界界界界.rs"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };

        let utf8 = render_tree(
            &tree,
            RenderOptions {
                width: Some(40),
                is_tty: true,
                ..RenderOptions::default()
            },
        );
        assert!(!utf8.contains('\x1b'));
        let lines: Vec<&str> = utf8.lines().collect();
        // Root path does not get a duplicate trailing separator
        let expected_root = format!("📂 {} (2)", std::path::MAIN_SEPARATOR);
        assert!(lines[1].ends_with(&expected_root), "got: {:?}", lines[1]);
        // Hostile filename controls are visibly escaped and never break into extra lines
        assert_eq!(lines.len(), 4);
        assert!(lines[2].contains(r"bad\n\x1b[31m\u{202e}"));
        // Wide CJK line is clipped cleanly on grapheme boundary within 39 display columns
        assert!(grapheme_width(lines[3]) <= 39);
        assert!(lines[3].ends_with('…'));

        // ASCII mode escapes CJK as \u{...} and stays strictly ASCII
        let ascii = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                width: Some(80),
                ..RenderOptions::default()
            },
        );
        assert!(ascii.is_ascii());
        assert!(ascii.contains(r"\u{754c}"));
    }

    #[test]
    fn probe_local_controls_magic_byte_icon_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("mystery_payload");
        // Valid PNG signature + IHDR chunk header bytes
        std::fs::write(
            &file_path,
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00",
        )
        .unwrap();

        let root = make_entry(
            1,
            None,
            dir.path().to_str().unwrap(),
            EntryKind::Directory,
            known(0, 0),
            known(33, 33),
        );
        let mystery = make_entry(
            2,
            Some(1),
            file_path.to_str().unwrap(),
            EntryKind::File,
            known(33, 33),
            known(33, 33),
        );
        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: dir.path().to_path_buf(),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Size,
            max_depth: 1,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: dir.path().to_path_buf(),
                        expanded: true,
                        child_count: Some(1),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: mystery,
                        display_path: file_path,
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };

        let no_probe = render_tree(
            &tree,
            RenderOptions {
                probe_local: false,
                ..RenderOptions::default()
            },
        );
        assert!(
            no_probe
                .lines()
                .nth(2)
                .unwrap()
                .contains("📄 mystery_payload")
        );

        let probed = render_tree(
            &tree,
            RenderOptions {
                probe_local: true,
                ..RenderOptions::default()
            },
        );
        assert!(
            probed
                .lines()
                .nth(2)
                .unwrap()
                .contains("📷 mystery_payload")
        );
    }

    #[test]
    fn all_sort_labels_match_lowercase_cli_names() {
        let cases = [
            (TreeSort::Size, "size"),
            (TreeSort::SizeAscending, "size-asc"),
            (TreeSort::Name, "name"),
            (TreeSort::Modified, "modified"),
            (TreeSort::ModifiedAscending, "modified-asc"),
            (TreeSort::Created, "created"),
            (TreeSort::CreatedAscending, "created-asc"),
        ];
        for (sort, expected) in cases {
            assert_eq!(sort_label(sort), expected);
        }
    }

    #[test]
    fn tty_header_truncates_long_root_path_before_clipping_metadata() {
        let long_root = PathBuf::from(
            "/workspace/organization/repositories/zdirstat/worktrees/terminal_file_icons",
        );
        let root = make_entry(
            1,
            None,
            long_root.to_str().unwrap(),
            EntryKind::Directory,
            known(0, 0),
            known(1000, 1000),
        );
        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: long_root.clone(),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Size,
            max_depth: 3,
            limit: 20,
            summarize: false,
            lines: vec![TreeLine {
                depth: 0,
                ancestors_continue: vec![],
                is_last: true,
                kind: TreeLineKind::Entry {
                    entry: root,
                    display_path: long_root.clone(),
                    expanded: true,
                    child_count: Some(0),
                },
            }],
        };

        for (glyphs, expected_prefix, expected_suffix) in [
            (Glyphs::Utf8, "…", " · allocated · sort: size · depth 3"),
            (Glyphs::Ascii, "...", " | allocated | sort: size | depth 3"),
        ] {
            let output = render_tree(
                &tree,
                RenderOptions {
                    glyphs,
                    width: Some(80),
                    is_tty: true,
                    ..RenderOptions::default()
                },
            );
            if glyphs == Glyphs::Ascii {
                assert!(output.is_ascii());
            }
            let header = output.lines().next().unwrap();
            assert!(
                grapheme_width(header) <= 79,
                "header exceeded 79 cols ({} cols): {header:?}",
                grapheme_width(header)
            );
            assert!(
                header.starts_with(expected_prefix),
                "expected left-truncated path with {expected_prefix:?}, got: {header:?}"
            );
            assert!(
                header.ends_with(expected_suffix),
                "expected intact metadata suffix {expected_suffix:?}, got: {header:?}"
            );
            assert!(
                header.contains("terminal_file_icons"),
                "expected trailing path component preserved, got: {header:?}"
            );

            // Piped output keeps the full untruncated root path and suffix.
            let piped = render_tree(
                &tree,
                RenderOptions {
                    glyphs,
                    width: Some(80),
                    is_tty: false,
                    ..RenderOptions::default()
                },
            );
            let piped_header = piped.lines().next().unwrap();
            assert_eq!(
                piped_header,
                format!("{}{expected_suffix}", display_path(&long_root, glyphs))
            );
        }

        // Partial coverage metadata also stays intact on 80-col TTY when room remains for path.
        let mut partial_tree = tree.clone();
        partial_tree.root.coverage = Coverage::Partial;
        let partial_out = render_tree(
            &partial_tree,
            RenderOptions {
                glyphs: Glyphs::Utf8,
                width: Some(80),
                is_tty: true,
                ..RenderOptions::default()
            },
        );
        let partial_header = partial_out.lines().next().unwrap();
        assert!(grapheme_width(partial_header) <= 79);
        assert!(partial_header.starts_with('…'));
        assert!(
            partial_header.ends_with(" · allocated · sort: size · depth 3 · partial coverage"),
            "got: {partial_header:?}"
        );

        // Very narrow TTY (< suffix + 6 cols) falls back to clipping the whole header cleanly.
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        for (glyphs, expected_marker) in [(Glyphs::Utf8, "…"), (Glyphs::Ascii, "...")] {
            let narrow = render_tree_styled(
                &tree,
                RenderOptions {
                    glyphs,
                    width: Some(30),
                    is_tty: true,
                    ..RenderOptions::default()
                },
                |role| palette.anstyle(role),
                |color| palette.size_anstyle(color),
            );
            let header = narrow.lines().next().unwrap();
            let stripped = strip_ansi(header);
            assert!(
                grapheme_width(&stripped) <= 29,
                "narrow header exceeded 29 cols: {stripped:?}"
            );
            assert!(
                stripped.ends_with(expected_marker),
                "expected whole-header clipping suffix {expected_marker:?}, got: {stripped:?}"
            );
            if let Some(last_esc) = header.rfind("\x1b[") {
                assert!(
                    header[last_esc..].starts_with("\x1b[0m"),
                    "unclosed ANSI escape in clipped header: {header:?}"
                );
            }
        }
    }

    #[test]
    fn root_paths_and_directory_trailing_separator_handling() {
        #[cfg(unix)]
        {
            let root = make_entry(
                1,
                None,
                "/",
                EntryKind::Directory,
                known(0, 0),
                known(100, 100),
            );
            let backslash_dir = make_entry(
                2,
                Some(1),
                r"/trailing\",
                EntryKind::Directory,
                known(0, 0),
                known(100, 100),
            );
            let tree = BoundedTree {
                root: root.clone(),
                root_display_path: PathBuf::from("/"),
                requested_metric: ByteMetric::Allocated,
                effective_metric: ByteMetric::Allocated,
                sort: TreeSort::Size,
                max_depth: 1,
                limit: 10,
                summarize: false,
                lines: vec![
                    TreeLine {
                        depth: 0,
                        ancestors_continue: vec![],
                        is_last: true,
                        kind: TreeLineKind::Entry {
                            entry: root,
                            display_path: PathBuf::from("/"),
                            expanded: true,
                            child_count: Some(1),
                        },
                    },
                    TreeLine {
                        depth: 1,
                        ancestors_continue: vec![],
                        is_last: true,
                        kind: TreeLineKind::Entry {
                            entry: backslash_dir,
                            display_path: PathBuf::from(r"/trailing\"),
                            expanded: false,
                            child_count: Some(0),
                        },
                    },
                ],
            };
            let output = render_tree(&tree, RenderOptions::default());
            let lines: Vec<&str> = output.lines().collect();
            assert_eq!(lines[0], "/ · allocated · sort: size · depth 1");
            assert!(lines[1].ends_with("📂 / (1)"), "got: {:?}", lines[1]);
            assert!(!lines[1].contains("//"), "got: {:?}", lines[1]);
            // Unix directory whose basename literally ends in '\' is escaped to '\\' and still gets '/'.
            assert!(
                lines[2].ends_with(r"└── 📁 trailing\\/ (0)"),
                "got: {:?}",
                lines[2]
            );
        }

        #[cfg(windows)]
        {
            for root_str in [r"C:\", r"\\?\C:\"] {
                let root = make_entry(
                    1,
                    None,
                    root_str,
                    EntryKind::Directory,
                    known(0, 0),
                    known(100, 100),
                );
                let child = make_entry(
                    2,
                    Some(1),
                    r"C:\Users",
                    EntryKind::Directory,
                    known(0, 0),
                    known(100, 100),
                );
                let tree = BoundedTree {
                    root: root.clone(),
                    root_display_path: PathBuf::from(root_str),
                    requested_metric: ByteMetric::Allocated,
                    effective_metric: ByteMetric::Allocated,
                    sort: TreeSort::Size,
                    max_depth: 1,
                    limit: 10,
                    summarize: false,
                    lines: vec![
                        TreeLine {
                            depth: 0,
                            ancestors_continue: vec![],
                            is_last: true,
                            kind: TreeLineKind::Entry {
                                entry: root,
                                display_path: PathBuf::from(root_str),
                                expanded: true,
                                child_count: Some(1),
                            },
                        },
                        TreeLine {
                            depth: 1,
                            ancestors_continue: vec![],
                            is_last: true,
                            kind: TreeLineKind::Entry {
                                entry: child,
                                display_path: PathBuf::from(r"C:\Users"),
                                expanded: false,
                                child_count: Some(0),
                            },
                        },
                    ],
                };
                let output = render_tree(&tree, RenderOptions::default());
                let lines: Vec<&str> = output.lines().collect();
                assert_eq!(
                    lines[0], r"C:\ · allocated · sort: size · depth 1",
                    "root_str={root_str:?}"
                );
                assert!(
                    lines[1].ends_with(r"📂 C:\ (1)"),
                    "root_str={root_str:?} got: {:?}",
                    lines[1]
                );
                assert!(
                    !lines[1].contains(r"\/"),
                    "root_str={root_str:?} got: {:?}",
                    lines[1]
                );
                assert!(
                    lines[2].ends_with("└── 📁 Users/ (0)"),
                    "root_str={root_str:?} got: {:?}",
                    lines[2]
                );
            }
        }
    }

    #[test]
    fn hardlink_alias_matches_partial_zero_and_excludes_unknown() {
        let root = make_entry(
            1,
            None,
            "root",
            EntryKind::Directory,
            known(0, 0),
            ByteSizes {
                apparent: Bytes::Partial(100),
                allocated: Bytes::Partial(100),
            },
        );
        let partial_alias = make_entry(
            2,
            Some(1),
            "root/partial_alias.bin",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Partial(64),
                allocated: Bytes::Partial(64),
            },
            ByteSizes {
                apparent: Bytes::Partial(0),
                allocated: Bytes::Partial(0),
            },
        );
        let unknown_subtree = make_entry(
            3,
            Some(1),
            "root/provisional.bin",
            EntryKind::File,
            known(64, 64),
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        );
        let empty_partial = make_entry(
            4,
            Some(1),
            "root/empty_partial.bin",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Partial(0),
                allocated: Bytes::Partial(0),
            },
            ByteSizes {
                apparent: Bytes::Partial(0),
                allocated: Bytes::Partial(0),
            },
        );

        assert!(is_hardlink_alias(&partial_alias, ByteMetric::Allocated));
        assert!(is_hardlink_alias(&partial_alias, ByteMetric::Apparent));
        assert!(!is_hardlink_alias(&unknown_subtree, ByteMetric::Allocated));
        assert!(!is_hardlink_alias(&unknown_subtree, ByteMetric::Apparent));
        assert!(!is_hardlink_alias(&empty_partial, ByteMetric::Allocated));

        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("root"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Name,
            max_depth: 1,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("root"),
                        expanded: true,
                        child_count: Some(3),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: partial_alias,
                        display_path: PathBuf::from("root/partial_alias.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: unknown_subtree,
                        display_path: PathBuf::from("root/provisional.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: empty_partial,
                        display_path: PathBuf::from("root/empty_partial.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };

        let output = render_tree(&tree, RenderOptions::default());
        let lines: Vec<&str> = output.lines().collect();
        assert!(
            lines[2].ends_with("partial_alias.bin (hardlink)"),
            "expected (hardlink) on Bytes::Partial(0) alias, got: {:?}",
            lines[2]
        );
        assert!(
            !lines[3].contains("(hardlink)"),
            "Bytes::Unknown subtree must not be labeled as hardlink, got: {:?}",
            lines[3]
        );
        assert!(
            !lines[4].contains("(hardlink)"),
            "0 B observed file must not be labeled as hardlink, got: {:?}",
            lines[4]
        );
    }

    #[test]
    fn unknown_root_total_renders_blank_bar_for_nonzero_children_and_empty_track_for_zero() {
        let root = make_entry(
            1,
            None,
            "unknown_root",
            EntryKind::Directory,
            known(0, 0),
            ByteSizes {
                apparent: Bytes::Unknown,
                allocated: Bytes::Unknown,
            },
        );
        let known_nonzero = make_entry(
            2,
            Some(1),
            "unknown_root/known.bin",
            EntryKind::File,
            known(128, 128),
            known(128, 128),
        );
        let partial_nonzero = make_entry(
            3,
            Some(1),
            "unknown_root/partial.bin",
            EntryKind::File,
            ByteSizes {
                apparent: Bytes::Partial(64),
                allocated: Bytes::Partial(64),
            },
            ByteSizes {
                apparent: Bytes::Partial(64),
                allocated: Bytes::Partial(64),
            },
        );
        let known_zero = make_entry(
            4,
            Some(1),
            "unknown_root/empty.bin",
            EntryKind::File,
            known(0, 0),
            known(0, 0),
        );

        let tree = BoundedTree {
            root: root.clone(),
            root_display_path: PathBuf::from("unknown_root"),
            requested_metric: ByteMetric::Allocated,
            effective_metric: ByteMetric::Allocated,
            sort: TreeSort::Name,
            max_depth: 1,
            limit: 10,
            summarize: false,
            lines: vec![
                TreeLine {
                    depth: 0,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: root,
                        display_path: PathBuf::from("unknown_root"),
                        expanded: true,
                        child_count: Some(3),
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: known_nonzero,
                        display_path: PathBuf::from("unknown_root/known.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: false,
                    kind: TreeLineKind::Entry {
                        entry: partial_nonzero,
                        display_path: PathBuf::from("unknown_root/partial.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
                TreeLine {
                    depth: 1,
                    ancestors_continue: vec![],
                    is_last: true,
                    kind: TreeLineKind::Entry {
                        entry: known_zero,
                        display_path: PathBuf::from("unknown_root/empty.bin"),
                        expanded: false,
                        child_count: None,
                    },
                },
            ],
        };

        let utf8 = render_tree(&tree, RenderOptions::default());
        let utf8_lines: Vec<&str> = utf8.lines().collect();
        assert_eq!(
            utf8_lines[1],
            " unavailable     ?                📂 unknown_root/ (3)"
        );
        assert_eq!(
            utf8_lines[2],
            "       128 B     -                ├── 📄 known.bin"
        );
        assert_eq!(
            utf8_lines[3],
            "64 B partial     -                ├── 📄 partial.bin"
        );
        assert_eq!(
            utf8_lines[4],
            "         0 B     -  ░░░░░░░░░░░░  └── 📄 empty.bin"
        );

        let ascii = render_tree(
            &tree,
            RenderOptions {
                glyphs: Glyphs::Ascii,
                ..RenderOptions::default()
            },
        );
        assert!(ascii.is_ascii());
        let ascii_lines: Vec<&str> = ascii.lines().collect();
        assert_eq!(
            ascii_lines[1],
            " unavailable     ?                unknown_root/ (3)"
        );
        assert_eq!(
            ascii_lines[2],
            "       128 B     -                |-- known.bin"
        );
        assert_eq!(
            ascii_lines[3],
            "64 B partial     -                |-- partial.bin"
        );
        assert_eq!(
            ascii_lines[4],
            "         0 B     -  ------------  `-- empty.bin"
        );
    }

    #[test]
    fn nerd_icon_mode_skips_disk_probing_for_name_matched_files() {
        use std::cell::Cell;

        let temp = tempfile::tempdir().unwrap();
        let options = RenderOptions {
            glyphs: Glyphs::Utf8,
            icons: IconMode::Nerd,
            probe_local: true,
            ..RenderOptions::default()
        };
        let palette = TerminalPalette {
            theme: Theme::Dark,
            depth: ColorDepth::TrueColor,
        };
        let style_fn = |color| palette.icon_anstyle(color);

        for (name, expected_glyph, expected_color) in [
            ("id_rsa", "\u{f0306}", IconColor::Yellow),
            ("authorized_keys", "\u{f08c0}", IconColor::Yellow),
            (".bashrc", "\u{f1183}", IconColor::Green),
            (".gitconfig", "\u{f02a2}", IconColor::Orange),
            ("TODO", "\u{f0ae}", IconColor::Yellow),
            ("SECURITY", "\u{f0483}", IconColor::Red),
        ] {
            let path = temp.path().join(name);
            std::fs::write(&path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
            let entry = make_entry(
                10,
                Some(1),
                path.to_str().unwrap(),
                EntryKind::File,
                known(16, 16),
                known(16, 16),
            );
            let called = Cell::new(0usize);
            let result = resolve_icon_with(&entry, false, options, &style_fn, |p, k, pol| {
                called.set(called.get() + 1);
                resolve_entry(p, k, pol)
            });
            assert_eq!(
                called.get(),
                0,
                "{name} should match by Nerd filename without calling resolve_entry / probing disk"
            );
            assert_eq!(result, Some((expected_glyph, style_fn(expected_color))));
        }

        // Unknown extensionless files still fall through to ProbeUnknownLocal and resolve via magic bytes.
        let mystery_path = temp.path().join("mystery_png");
        std::fs::write(&mystery_path, b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR").unwrap();
        let mystery = make_entry(
            11,
            Some(1),
            mystery_path.to_str().unwrap(),
            EntryKind::File,
            known(16, 16),
            known(16, 16),
        );
        let called = Cell::new(0usize);
        let result = resolve_icon_with(&mystery, false, options, &style_fn, |p, k, pol| {
            assert_eq!(pol, ProbePolicy::ProbeUnknownLocal);
            called.set(called.get() + 1);
            resolve_entry(p, k, pol)
        });
        assert_eq!(called.get(), 1);
        assert_eq!(result, Some(("\u{f1c5}", style_fn(IconColor::Magenta))));
    }

    #[test]
    fn directory_child_counts_use_colorscheme_purple_without_background() {
        let tree = sample_tree();
        for theme in [Theme::Dark, Theme::Light] {
            let palette = TerminalPalette {
                theme,
                depth: ColorDepth::TrueColor,
            };
            let purple = palette.icon_anstyle(IconColor::Purple);
            assert!(purple.get_fg_color().is_some());
            assert_eq!(purple.get_bg_color(), None);

            let rendered = render_tree_styled_with_icons(
                &tree,
                RenderOptions::default(),
                |role| palette.anstyle(role).bg_color(None),
                |color| palette.size_anstyle(color).bg_color(None),
                |color| palette.icon_anstyle(color),
            );
            let root_line = rendered.lines().nth(1).unwrap();
            let expected_count = format!("{purple}(3){purple:#}");
            assert!(
                root_line.ends_with(&expected_count),
                "expected purple (3) on root ({theme:?}), got: {root_line:?}"
            );
            let nested_line = rendered.lines().nth(4).unwrap();
            let expected_zero = format!("{purple}(0){purple:#}");
            assert!(
                nested_line.ends_with(&expected_zero),
                "expected purple (0) on nested ({theme:?}), got: {nested_line:?}"
            );
            // Files do not receive child count parentheses.
            let file_line = strip_ansi(rendered.lines().nth(3).unwrap());
            assert!(file_line.ends_with("main.rs"), "got: {file_line:?}");
        }
    }
}
