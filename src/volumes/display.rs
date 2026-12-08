use std::{ffi::OsStr, path::Path};

use super::*;

impl Report {
    /// Shared plain-text presentation for stdout and the interactive view.
    #[must_use]
    pub fn lines(&self, glyphs: Glyphs) -> Vec<String> {
        let label = |text: &OsStr| escape_label(text, glyphs);
        let path = |path: &Path| label(path.as_os_str());
        let mut lines = vec!["Mounted filesystems".into()];
        if self.mounts.is_empty() {
            lines.push("  No mounts reported.".into());
        }
        for mount in &self.mounts {
            lines.push(format!(
                "{} [{}{}]",
                path(&mount.mount),
                path(&mount.source),
                mount
                    .filesystem
                    .as_ref()
                    .map_or_else(String::new, |fs| format!(", {}", label(OsStr::new(fs))))
            ));
            if let Some(space) = mount.space {
                lines.push(format!(
                    "  Filesystem capacity: {} B | Free: {} B | Available to caller: {} B",
                    space.capacity, space.free, space.available
                ));
            } else {
                lines.push("  Filesystem capacity and free bytes: unknown".into());
            }
            if let Some(error) = &mount.issue {
                lines.push(format!("  Incomplete: {}", label(OsStr::new(error))));
            }
        }
        lines.push(String::new());
        lines.push("Backing images".into());
        if self.images.is_empty() {
            lines.push(
                "  No backing images discovered. Use --disk-image PATH to inspect one.".into(),
            );
        }
        for image in &self.images {
            lines.push(path(&image.path));
            let provider = image.provider.unwrap_or("Unknown");
            let owner = image
                .owner
                .as_ref()
                .map_or_else(|| "Unknown".into(), |owner| label(OsStr::new(owner)));
            lines.push(format!(
                "  Owner: {owner} | Provider: {provider} | Format: {}",
                image.format.unwrap_or("Unknown")
            ));
            lines.push(format!(
                "  Image logical capacity: {} | Host allocated: {}",
                bytes(image.logical_capacity),
                bytes(image.host_allocated)
            ));
            if image.guest_mounts.is_empty() {
                lines.push("  Guest filesystem free: unknown".into());
            }
            for guest in &image.guest_mounts {
                let free = self
                    .mounts
                    .iter()
                    .find(|mount| &mount.mount == guest)
                    .and_then(|mount| mount.space)
                    .map(|space| space.free);
                lines.push(format!(
                    "  Guest filesystem free at {}: {}",
                    path(guest),
                    bytes(free)
                ));
            }
            let activity = match image.activity {
                Activity::Active => "active (attached)",
                Activity::Detached => "detached according to provider",
                Activity::Unknown => "unknown",
            };
            let compaction = match image.compaction {
                Compaction::MayBenefit => "may benefit",
                Compaction::Unsupported => "unsupported for this format",
                Compaction::Unknown => "unknown",
            };
            let estimate = image.unwritten_extent_upper_bound.map_or_else(
                || "unknown".into(),
                |bound| format!("up to {bound} B (unwritten extents)"),
            );
            lines.push(format!(
                "  Activity: {activity} | Compaction: {compaction} | Host reclaim estimate: {estimate}"
            ));
            if let Some(evidence) = image.evidence {
                lines.push(format!("  Evidence: {evidence}"));
            }
            if image.logical_capacity.is_none()
                || image.host_allocated.is_none()
                || image.activity == Activity::Unknown
                || image.guest_mounts.is_empty()
                || image.guest_mounts.iter().any(|guest| {
                    !self
                        .mounts
                        .iter()
                        .any(|mount| &mount.mount == guest && mount.space.is_some())
                })
            {
                lines.push(
                    "  Incomplete: one or more measurements or activity checks are unavailable."
                        .into(),
                );
            }
            lines.extend(
                image
                    .issues
                    .iter()
                    .map(|issue| format!("  Incomplete: {}", label(OsStr::new(issue)))),
            );
        }
        lines.extend(
            self.issues
                .iter()
                .map(|issue| format!("Incomplete: {}", label(OsStr::new(issue)))),
        );
        lines
    }
}

fn bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "unknown".into(), |value| format!("{value} B"))
}
