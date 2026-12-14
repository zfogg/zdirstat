//! Local, read-only evidence for mounted filesystems and backing images.
use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use crate::{
    map::{Glyphs, escape_label},
    scan::observe_file,
    snapshot::Bytes,
};

mod display;
mod formats;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(any(target_os = "linux", windows))]
mod mount_usage;
#[cfg(any(test, target_os = "macos", windows))]
mod provider;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86",
        target_arch = "x86_64",
        target_arch = "arm",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
mod raw_extents;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as native;
#[cfg(target_os = "macos")]
use macos as native;
#[cfg(windows)]
use windows as native;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod native {
    use super::*;

    pub(super) fn discover(report: &mut Report) -> Vec<ImageTarget> {
        report
            .issues
            .push("Mounted volume enumeration is unavailable on this platform.".into());
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesystemSpace {
    pub capacity: u64,
    pub free: u64,
    pub available: u64,
}

/// Free space available to this process on the filesystem containing `path`.
#[cfg(unix)]
pub(crate) fn available_space(path: &Path) -> io::Result<u64> {
    unix::space(path).map(|space| space.available)
}

#[cfg(windows)]
pub(crate) fn available_space(path: &Path) -> io::Result<u64> {
    windows::available_space(path)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn available_space(_: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free-space query is unavailable",
    ))
}

impl FilesystemSpace {
    fn from_counts(capacity: u64, free: u64, available: u64, unit: u64) -> Option<Self> {
        (unit != 0 && available <= free && free <= capacity).then_some(())?;
        Some(Self {
            capacity: capacity.checked_mul(unit)?,
            free: free.checked_mul(unit)?,
            available: available.checked_mul(unit)?,
        })
    }
}

#[derive(Debug)]
pub struct MountedVolume {
    pub mount: PathBuf,
    pub source: PathBuf,
    pub filesystem: Option<String>,
    pub space: Option<FilesystemSpace>,
    pub issue: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// There is positive provider evidence of a live attachment.
    Active,
    /// No attachment was reported by the provider at observation time.
    Detached,
    #[default]
    Unknown,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Compaction {
    /// The provider has reported a compactable format. Savings are unverified.
    MayBenefit,
    /// The provider has identified a format outside its compaction support.
    Unsupported,
    #[default]
    Unknown,
}

#[derive(Debug)]
pub struct BackingImage {
    pub path: PathBuf,
    pub owner: Option<String>,
    pub provider: Option<&'static str>,
    pub format: Option<&'static str>,
    pub logical_capacity: Option<u64>,
    pub host_allocated: Option<u64>,
    pub activity: Activity,
    pub guest_mounts: Vec<PathBuf>,
    pub compaction: Compaction,
    /// Upper bound on reclaimable ordinary unwritten host extents, if measured.
    pub unwritten_extent_upper_bound: Option<u64>,
    pub evidence: Option<&'static str>,
    pub issues: Vec<String>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub mounts: Vec<MountedVolume>,
    pub images: Vec<BackingImage>,
    pub issues: Vec<String>,
}

#[derive(Default)]
struct ImageTarget {
    path: PathBuf,
    owner: Option<String>,
    activity: Activity,
    mounts: Vec<PathBuf>,
    raw_capacity: Option<u64>,
    raw_attachment: bool,
    discard_supported: bool,
}

impl ImageTarget {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            ..Self::default()
        }
    }
}

impl BackingImage {
    fn set_format(&mut self, provider: &'static str, format: &'static str, capacity: Option<u64>) {
        self.provider = Some(provider);
        self.format = Some(format);
        self.logical_capacity = capacity;
    }
}

#[must_use]
pub fn inspect(paths: &[PathBuf]) -> Report {
    if !crate::telemetry::enabled() {
        return inspect_impl(paths);
    }
    use crate::operation_metrics::Size;
    use crate::telemetry::{KeyValue, Outcome, Severity};

    static VOLUMES: Size = Size::new("zdirstat.volume.objects", "{object}");
    static ISSUES: Size = Size::new("zdirstat.volume.issues", "{issue}");
    let operation = crate::telemetry::operation("volume.inspect");
    let report = inspect_impl(paths);
    VOLUMES.record(
        report.mounts.len() as u64,
        &[KeyValue::new("volume.kind", "mount")],
    );
    VOLUMES.record(
        report.images.len() as u64,
        &[KeyValue::new("volume.kind", "image")],
    );
    let issues = report.issues.len()
        + report
            .mounts
            .iter()
            .filter(|mount| mount.issue.is_some())
            .count()
        + report
            .images
            .iter()
            .map(|image| image.issues.len())
            .sum::<usize>();
    ISSUES.record(issues as u64, &[]);
    if issues > 0 {
        operation.event(Severity::Warn, "volume inspection incomplete", &[]);
    }
    operation.finish(Outcome::Success);
    report
}

fn inspect_impl(paths: &[PathBuf]) -> Report {
    let mut report = Report::default();
    let discovered = native::discover(&mut report);
    let mut targets = BTreeMap::<_, ImageTarget>::new();
    for mut target in discovered
        .into_iter()
        .chain(paths.iter().cloned().map(ImageTarget::new))
    {
        // Resolve explicit paths before inspecting and collapse aliases of the same path.
        if let Ok(resolved) = target.path.canonicalize() {
            target.path = resolved;
        }
        let combined = targets
            .entry(target.path.clone())
            .or_insert_with(|| ImageTarget::new(target.path));
        combined.owner = combined.owner.take().or(target.owner);
        combined.activity = match (combined.activity, target.activity) {
            (Activity::Active, _) | (_, Activity::Active) => Activity::Active,
            (Activity::Detached, _) | (_, Activity::Detached) => Activity::Detached,
            _ => Activity::Unknown,
        };
        combined.mounts.extend(target.mounts);
        combined.discard_supported |= target.discard_supported;
        if target.raw_attachment {
            combined.raw_capacity =
                if combined.raw_attachment && combined.raw_capacity != target.raw_capacity {
                    None
                } else {
                    target.raw_capacity
                };
            combined.raw_attachment = true;
        }
    }
    report.mounts.sort_by(|a, b| a.mount.cmp(&b.mount));
    report.images = targets.into_values().map(inspect_image).collect();
    report
}

fn inspect_image(target: ImageTarget) -> BackingImage {
    let mut image = BackingImage {
        path: target.path.clone(),
        owner: target.owner,
        provider: None,
        format: None,
        logical_capacity: None,
        host_allocated: None,
        activity: target.activity,
        guest_mounts: target.mounts,
        compaction: Compaction::Unknown,
        unwritten_extent_upper_bound: None,
        evidence: None,
        issues: Vec::new(),
    };
    image.guest_mounts.sort_unstable();
    image.guest_mounts.dedup();

    let metadata = match fs::metadata(&target.path) {
        Ok(metadata) => metadata,
        Err(error) => {
            image.issues.push(error.to_string());
            return image;
        }
    };
    let extension = target
        .path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let extension = extension.to_ascii_lowercase();

    #[cfg(target_os = "macos")]
    if matches!(extension.as_str(), "sparseimage" | "sparsebundle" | "dmg") {
        macos::inspect(&target.path, &metadata, &mut image);
        return image;
    }

    if !metadata.is_file() {
        image
            .issues
            .push("Expected a regular backing file or a supported disk image bundle.".into());
        return image;
    }
    image.host_allocated = host_allocation(&target.path, &mut image.issues);
    let result = match extension.as_str() {
        _ if target.raw_attachment => {
            formats::raw(&mut image, target.raw_capacity, metadata.len());
            if target.discard_supported && image.host_allocated.is_some_and(|bytes| bytes > 0) {
                image.compaction = Compaction::MayBenefit;
                image.evidence = Some(
                    "The Linux loop device advertises discard support. The guest must identify free extents before host space can be released.",
                );
            }
            Ok(())
        }
        "raw" | "img" => {
            formats::raw(&mut image, Some(metadata.len()), metadata.len());
            #[cfg(all(
                target_os = "linux",
                any(
                    target_arch = "x86",
                    target_arch = "x86_64",
                    target_arch = "arm",
                    target_arch = "aarch64",
                    target_arch = "riscv64"
                )
            ))]
            if image.owner.is_none()
                && let Some(allocation) = image.host_allocated.filter(|bytes| *bytes > 0)
            {
                match raw_extents::estimate(&target.path, &metadata, allocation) {
                    Ok(Some(estimate)) => {
                        image.unwritten_extent_upper_bound = Some(estimate);
                        image.compaction = Compaction::MayBenefit;
                        image.evidence = Some(
                            "FIEMAP reported allocated, unwritten host extents. A provider that safely releases zero extents could recover host blocks.",
                        );
                    }
                    Ok(None) => {}
                    Err(error) => image
                        .issues
                        .push(format!("Host extent evidence unavailable: {error}")),
                }
            }
            Ok(())
        }
        "qcow2" | "qcow" => formats::qcow2(&target.path, &mut image),
        "vhd" | "vhdx" => {
            #[cfg(windows)]
            {
                windows::inspect(&target.path, extension == "vhdx", &mut image)
            }
            #[cfg(not(windows))]
            {
                image.provider = Some("Microsoft Virtual Disk");
                image
                    .issues
                    .push("VHD/VHDX metadata requires the Windows Virtual Disk provider.".into());
                Ok(())
            }
        }
        _ => {
            image
                .issues
                .push("Image format is unsupported; only host allocation was inspected.".into());
            Ok(())
        }
    };
    if let Err(error) = result {
        image.issues.push(error.to_string());
    }
    image
}

fn host_allocation(path: &Path, issues: &mut Vec<String>) -> Option<u64> {
    match observe_file(path) {
        Ok((observation, errors)) => {
            issues.extend(errors.into_iter().map(|error| error.to_string()));
            match observation.bytes.allocated {
                Bytes::Known(bytes) => Some(bytes),
                _ => None,
            }
        }
        Err(error) => {
            issues.push(error.to_string());
            None
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn existing_file(
    targets: &mut Vec<ImageTarget>,
    path: PathBuf,
    owner: &str,
    issues: &mut Vec<String>,
) {
    match fs::metadata(&path) {
        Ok(_) => targets.push(ImageTarget {
            owner: Some(owner.into()),
            ..ImageTarget::new(path)
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => issues.push(format!("{path:?}: {error}")),
    }
}
