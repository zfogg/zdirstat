//! Standalone PNG output from a snapshot and the shared physical map layout.
//!
//! Request layout using [PngOptions::map_bounds]. This adapter snaps the resulting
//! edges to image pixels and consumes the tiles in their original paint order.

mod path_label;
mod raster;

use std::{collections::HashSet, fmt, io, path::Path};

use crate::{
    map::{AgeBand, AgeSource, Layout, LayoutRect, MapView, StyleRole, TileId},
    snapshot::{ARCHIVE_METRIC_LABEL, ByteMetric, Bytes, SnapshotTimes},
};

use self::{
    path_label::PathLabel,
    raster::{Canvas, Rect, text_width},
};

pub use crate::palette::PngStyle as PngColors;

pub type Rgb = [u8; 3];

const MIN_WIDTH: u32 = 480;
const MIN_HEIGHT: u32 = 240;
const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16_777_216;

const AGE_KEY: [(AgeBand, &str); 4] = [
    (AgeBand::Recent, "Under 24h"),
    (AgeBand::Middle, "24h to 30d"),
    (AgeBand::Old, "Over 30d"),
    (AgeBand::Unknown, "Unknown"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPngSize {
    pub width: u32,
    pub height: u32,
}

impl fmt::Display for InvalidPngSize {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid PNG size {}x{}; use width {MIN_WIDTH}..={MAX_SIDE}, height {MIN_HEIGHT}..={MAX_SIDE}, and at most {MAX_PIXELS} pixels",
            self.width, self.height
        )
    }
}

impl std::error::Error for InvalidPngSize {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngOptions {
    width: u32,
    height: u32,
    requested_metric: Option<ByteMetric>,
}

impl Default for PngOptions {
    fn default() -> Self {
        Self {
            width: 1600,
            height: 1000,
            requested_metric: None,
        }
    }
}

impl PngOptions {
    pub fn new(width: u32, height: u32) -> Result<Self, InvalidPngSize> {
        if !(MIN_WIDTH..=MAX_SIDE).contains(&width)
            || !(MIN_HEIGHT..=MAX_SIDE).contains(&height)
            || u64::from(width) * u64::from(height) > MAX_PIXELS
        {
            return Err(InvalidPngSize { width, height });
        }
        Ok(Self {
            width,
            height,
            requested_metric: None,
        })
    }

    /// Record the metric requested before layout so any fallback is visible.
    pub fn with_requested_metric(mut self, metric: ByteMetric) -> Self {
        self.requested_metric = Some(metric);
        self
    }

    pub fn dimensions(self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn map_bounds(self) -> LayoutRect {
        let map = self.map_rect();
        LayoutRect {
            left: 0.0,
            top: 0.0,
            right: f64::from(map.width()),
            bottom: f64::from(map.height()),
        }
    }

    fn scale(self) -> u32 {
        if self.width >= 960 && self.height >= 480 {
            2
        } else {
            1
        }
    }

    fn margin(self) -> u32 {
        16 * self.scale()
    }

    fn map_rect(self) -> Rect {
        let margin = self.margin();
        Rect {
            left: margin,
            top: 74 * self.scale(),
            right: self.width - margin,
            bottom: self.height - 84 * self.scale(),
        }
    }
}

/// Encode an RGB PNG to a stream. The style lookup is shared with other output
/// adapters. When saving to a filesystem path, use [write_png_file].
pub fn encode_png(
    writer: impl io::Write,
    snapshot: &dyn MapView,
    layout: &Layout,
    options: PngOptions,
    color: impl Fn(StyleRole) -> PngColors,
) -> io::Result<()> {
    let root = snapshot
        .entry(layout.root)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "PNG map root is missing"))?;
    let bounds = layout.bounds;
    let layout_width = bounds.right - bounds.left;
    let layout_height = bounds.bottom - bounds.top;
    if !bounds.left.is_finite()
        || !bounds.top.is_finite()
        || !layout_width.is_finite()
        || !layout_height.is_finite()
        || layout_width <= 0.0
        || layout_height <= 0.0
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "PNG map bounds must be finite and have positive area",
        ));
    }

    let scale = options.scale();
    let margin = options.margin();
    let map = options.map_rect();
    let mut canvas = Canvas::new(options.width, options.height, color(StyleRole::Canvas).fill);
    let text = color(StyleRole::Text).ink;
    let muted = color(StyleRole::Muted).ink;
    let rule = color(StyleRole::Rule).ink;
    let panel = color(StyleRole::Panel);
    let root_display = snapshot.display_path(root);
    let root_path = PathLabel::new(root_display.as_os_str());
    let root_title = if root_display.is_absolute() {
        PathLabel::new(root_display.file_name().unwrap_or(root_display.as_os_str()))
    } else {
        PathLabel::new(root_display.as_os_str())
    };
    let archive = snapshot.archive_bytes();
    let metric = match layout.metric {
        ByteMetric::Apparent if archive.is_some() => ARCHIVE_METRIC_LABEL,
        ByteMetric::Apparent => "Apparent bytes",
        ByteMetric::Allocated => "Allocated bytes",
    };
    let fallback = match (options.requested_metric, layout.metric) {
        (Some(ByteMetric::Allocated), ByteMetric::Apparent) => " (fallback)",
        _ => "",
    };
    let total = format!(
        "{metric}{fallback} / {}",
        byte_label(root.subtree_bytes.get(layout.metric))
    );
    let displayed_total = format!(
        "{metric}{fallback} / {}",
        crate::util::format::format_byte_measure(
            root.subtree_bytes.get(layout.metric),
            crate::util::format::ByteUnits::Iec
        )
    );
    let coverage = format!("Coverage: {}", root.coverage.as_str());
    let reference = snapshot.reference_at();
    let snapshot_time = SnapshotTimes {
        started_at: reference,
        finished_at: reference,
        reference_at: reference,
    }
    .format_reference_utc();
    let missing = snapshot.unknown_count(layout);

    canvas.path_text(
        margin,
        11 * scale,
        2 * scale,
        map.width(),
        text,
        &root_title,
    );
    canvas.text(
        margin,
        33 * scale,
        scale,
        map.width(),
        text,
        &displayed_total,
    );
    let coverage_line = if let Some(archive) = archive {
        format!("{coverage} | Container {archive} B")
    } else {
        coverage.clone()
    };
    canvas.text(
        margin,
        46 * scale,
        scale,
        map.width(),
        muted,
        &coverage_line,
    );
    canvas.text(
        margin,
        58 * scale,
        scale,
        map.width(),
        muted,
        &format!("Snapshot {snapshot_time}"),
    );
    canvas.fill(map, panel.fill);

    let mut visible = false;
    let mut groups = 0;
    let mut members = 0;
    let expanded: HashSet<_> = layout
        .tiles
        .iter()
        .filter_map(|tile| match tile.id {
            TileId::Entry(id) => snapshot.entry(id).and_then(|entry| entry.parent),
            TileId::Group(id) => Some(id.parent),
        })
        .collect();
    let nested_expanded: HashSet<_> = expanded
        .iter()
        .filter_map(|child| snapshot.entry(*child).and_then(|entry| entry.parent))
        .collect();
    let mut frames = Vec::new();
    for tile in &layout.tiles {
        if matches!(tile.id, TileId::Group(_)) {
            groups += 1;
            members += tile.member_count;
        }
        let rect = snap(tile.rect, bounds, map)?;
        if rect.width() == 0 || rect.height() == 0 {
            continue;
        }
        visible = true;
        let PngColors { fill, ink } = color(tile.style);
        canvas.fill(rect, rule);
        let Some(interior) = rect.inset(1) else {
            continue;
        };
        canvas.fill(interior, fill);
        if let TileId::Entry(id) = tile.id
            && expanded.contains(&id)
        {
            if id != layout.root {
                let nested = nested_expanded.contains(&id);
                frames.push((rect, if nested { scale + 1 } else { 1 }));
            }
            continue;
        }
        if interior.width() >= 16 * scale
            && interior.height() >= 12 * scale
            && let Some(highlight) = interior.inset(2 * scale)
        {
            let tint = |target: u8| {
                fill.map(|channel| ((u16::from(channel) * 9 + u16::from(target)) / 10) as u8)
            };
            canvas.fill(
                Rect {
                    bottom: highlight.top + scale,
                    ..highlight
                },
                tint(255),
            );
            canvas.fill(
                Rect {
                    top: highlight.bottom - scale,
                    ..highlight
                },
                tint(0),
            );
        }

        let band_height = 7 * scale;
        if interior.height() >= band_height {
            canvas.pattern(
                Rect {
                    top: interior.bottom - band_height,
                    ..interior
                },
                tile.age.band,
                scale,
                ink,
            );
        }
        let Some(label) = interior.inset(5 * scale) else {
            continue;
        };
        if label.height() < 8 * scale + band_height || label.width() < 32 * scale {
            continue;
        }
        match tile.id {
            TileId::Entry(id) => {
                let entry = snapshot.entry(id).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "PNG tile entry is missing")
                })?;
                let path = snapshot.display_path(entry);
                let name = PathLabel::new(path.file_name().unwrap_or(path.as_os_str()));
                canvas.path_text(label.left, label.top, scale, label.width(), ink, &name)
            }
            TileId::Group(_) => {
                let count = tile.member_count;
                let full = format!("Other items ({count})");
                let name = if text_width(&full, scale) <= label.width() {
                    full
                } else {
                    format!("Other: {count}")
                };
                canvas.text(label.left, label.top, scale, label.width(), ink, &name);
            }
        }
        let bytes = crate::util::format::format_byte_measure(
            tile.weight,
            crate::util::format::ByteUnits::Iec,
        );
        if label.height() >= 20 * scale + band_height && text_width(&bytes, scale) <= label.width()
        {
            canvas.text(
                label.left,
                label.top + 12 * scale,
                scale,
                label.width(),
                ink,
                &bytes,
            );
        }
    }
    // Directory frames are painted after descendants so nested sibling regions
    // stay legible without changing the proportional geometry.
    for (rect, thickness) in frames.into_iter().rev() {
        canvas.outline(rect, thickness, rule);
    }

    if !visible {
        canvas.text(
            margin * 2,
            map.top + 12 * scale,
            scale,
            map.width() - margin * 2,
            muted,
            "No visible byte area",
        );
    }

    let footer = map.bottom + 12 * scale;
    let source = layout.age_source.subtree_label();
    let age_coverage = layout.root_age_coverage();
    let age_caption = age_coverage.map_or_else(
        || source.to_owned(),
        |coverage| format!("{source} ({})", coverage.as_str()),
    );
    canvas.text(margin, footer, scale, map.width(), text, &age_caption);
    let column = map.width() / 2;
    for (index, (band, label)) in AGE_KEY.into_iter().enumerate() {
        let left = margin + (index as u32 % 2) * column;
        let top = footer + (15 + (index as u32 / 2) * 14) * scale;
        let swatch = Rect {
            left,
            top,
            right: left + 26 * scale,
            bottom: top + 8 * scale,
        };
        canvas.fill(swatch, panel.fill);
        canvas.pattern(swatch, band, scale, panel.ink);
        canvas.text(
            left + 34 * scale,
            top,
            scale,
            column - 34 * scale,
            text,
            label,
        );
    }
    let missing = missing.map_or_else(|| "unavailable".to_owned(), |count| count.to_string());
    let summary =
        format!("Unknown sizes: {missing}  |  Grouped items: {members}  |  Groups: {groups}");
    canvas.text(
        margin,
        footer + 46 * scale,
        scale,
        map.width(),
        muted,
        &summary,
    );

    let mut encoder = png::Encoder::new(writer, options.width, options.height);
    encoder.set_color(png::ColorType::Rgb);
    if let Some(archive) = archive {
        encoder
            .add_itxt_chunk("Container file length".into(), format!("{archive} B"))
            .map_err(png_error)?;
    }
    if let Some(coverage) = age_coverage {
        encoder
            .add_itxt_chunk("Age evidence coverage".into(), coverage.as_str().into())
            .map_err(png_error)?;
    }
    for (key, value) in [
        ("Root", root_path.into_escaped()),
        ("Total", total),
        ("Coverage", coverage),
        ("Snapshot time", snapshot_time),
        ("Summary", summary),
        (
            "Directory age source",
            layout.age_source.subtree_label().into(),
        ),
        (
            match layout.age_source {
                AgeSource::Modification => "Modification age",
                AgeSource::Birth => "Creation age",
            },
            AGE_KEY.map(|(_, label)| label).join(", "),
        ),
    ] {
        encoder
            .add_itxt_chunk(key.into(), value)
            .map_err(png_error)?;
    }
    let mut writer = encoder.write_header().map_err(png_error)?;
    writer
        .write_image_data(canvas.pixels())
        .map_err(png_error)?;
    writer.finish().map_err(png_error)
}

/// Write a complete image through a temporary file in the destination directory.
/// A failed encode or publish leaves an existing destination intact.
pub fn write_png_file(
    path: &Path,
    snapshot: &dyn MapView,
    layout: &Layout,
    options: PngOptions,
    color: impl Fn(StyleRole) -> PngColors,
) -> io::Result<()> {
    let result = (|| {
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        let mut file = tempfile::NamedTempFile::new_in(directory.unwrap_or(Path::new(".")))?;
        encode_png(file.as_file_mut(), snapshot, layout, options, color)?;
        file.as_file().sync_all()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(())
    })();
    result.map_err(|error: io::Error| {
        io::Error::new(error.kind(), format!("write PNG {path:?}: {error}"))
    })
}

fn png_error(error: png::EncodingError) -> io::Error {
    match error {
        png::EncodingError::IoError(error) => error,
        error => io::Error::other(error),
    }
}

fn snap(tile: LayoutRect, bounds: LayoutRect, map: Rect) -> io::Result<Rect> {
    if [tile.left, tile.top, tile.right, tile.bottom]
        .iter()
        .any(|edge| !edge.is_finite())
        || tile.left > tile.right
        || tile.top > tile.bottom
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid PNG tile bounds",
        ));
    }
    let x = |edge: f64| {
        let position =
            (edge.clamp(bounds.left, bounds.right) - bounds.left) / (bounds.right - bounds.left);
        map.left + (position * f64::from(map.width())).round() as u32
    };
    let y = |edge: f64| {
        let position =
            (edge.clamp(bounds.top, bounds.bottom) - bounds.top) / (bounds.bottom - bounds.top);
        map.top + (position * f64::from(map.height())).round() as u32
    };
    Ok(Rect {
        left: x(tile.left),
        top: y(tile.top),
        right: x(tile.right),
        bottom: y(tile.bottom),
    })
}

fn byte_label(bytes: Bytes) -> String {
    match bytes {
        Bytes::Known(bytes) => format!("{bytes} B"),
        Bytes::Partial(bytes) => format!("{bytes} B known"),
        Bytes::Unknown => "Unknown size".into(),
    }
}
