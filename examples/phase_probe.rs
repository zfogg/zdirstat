//! Time local scan and text-map phases without starting the CLI telemetry runtime.
//! This is not an end-to-end CLI benchmark; it permits and reports MFT fallback.
use std::{ops::ControlFlow, path::PathBuf, time::Instant};
use zdirstat::{
    loading::{LoadingKind, LoadingTracker, ScanCounts},
    map::{
        CellRect, Glyphs, LayoutRequest, MapLayout, TerminalFrame, TerminalMetrics, TerminalText,
        TerminalViewport,
    },
    scan::{NativeSnapshotProvider, ScanEvent},
    snapshot::ByteMetric,
};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::fs::canonicalize(PathBuf::from(
        std::env::args_os().nth(1).ok_or("root required")?,
    ))?;
    for iteration in 1..=3 {
        let start = Instant::now();
        let mut counts = ScanCounts::default();
        let tracker = LoadingTracker::new(LoadingKind::Files);
        let mut provider = "unknown";
        let snapshot = NativeSnapshotProvider.scan_with_ntfs(&root, None, |event| {
            if let ScanEvent::Provider(name) = &event {
                provider = name;
            }
            if let Some(progress) = counts.observe(&event) {
                tracker.update(progress.kind, progress.completed, progress.total);
            }
            ControlFlow::Continue(())
        })?;
        let scanned = start.elapsed();
        let metrics = TerminalMetrics::from_viewport(80, 24, None);
        let clip = CellRect {
            left: 0,
            top: 0,
            right: 80,
            bottom: 24,
        };
        let layout = metrics.treemap().layout(
            &snapshot,
            LayoutRequest {
                root: snapshot.root().id,
                metric: ByteMetric::Allocated,
                bounds: metrics.bounds(80, 24),
            },
        )?;
        let laid_out = start.elapsed();
        let frame = TerminalFrame::quantize(&layout, metrics, TerminalViewport::new(clip));
        let quantized = start.elapsed();
        let output = TerminalText {
            glyphs: Glyphs::Utf8,
        }
        .render(&snapshot, &layout, &frame, clip, ByteMetric::Allocated);
        let rendered = start.elapsed();
        let entries = snapshot.entries().len();
        let coverage = snapshot.root().coverage;
        let issues = snapshot.issues().len();
        let bytes = output.len();
        drop((output, frame, layout, snapshot));
        let dropped = start.elapsed();
        println!(
            "iteration={iteration} provider={provider} entries={entries} coverage={coverage:?} issues={issues} telemetry=not_initialized output_bytes={bytes} scan_s={:.6} layout_s={:.6} quantize_s={:.6} render_s={:.6} drop_s={:.6}",
            scanned.as_secs_f64(),
            (laid_out - scanned).as_secs_f64(),
            (quantized - laid_out).as_secs_f64(),
            (rendered - quantized).as_secs_f64(),
            (dropped - rendered).as_secs_f64()
        );
    }
    Ok(())
}
