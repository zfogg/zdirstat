# Windows NTFS provider investigation

Issue [#68](https://github.com/zfogg/zdirstat/issues/68) proposes a fast
whole-volume scanner. This document records the integration constraints; it
does not describe an implemented NTFS provider.

## Upstream assessment

`dirstats-ntfs` 0.1.0 is GPL-3.0-or-later and identifies its MFT code as a
port of WinDirStat. zdirstat currently has no declared project license in
`Cargo.toml` or a root license file. Compatibility and distribution terms
therefore have not been established; this investigation does not add the
dependency. See the [crate metadata](https://crates.io/crates/dirstats-ntfs)
and [upstream credits](https://github.com/iikachu/dirstats/blob/main/CREDITS.md).

The public `scan_with` accepts cancellation and progress, but silently falls
back to `dirstats-scan` when the MFT path fails. Its documentation says an MFT
tree never reports node errors. The Windows-only `scan_mft` fails rather than
falling back, but supplies its own cancellation flag and progress object, so a
caller cannot cancel it or observe progress. The volume reader is private.
See the [0.1.0 implementation](https://docs.rs/dirstats-ntfs/0.1.0/src/dirstats_ntfs/lib.rs.html).

The returned tree is not an observation stream with zdirstat's native object
identities, link counts, and per-directory coverage. The public lower-level
`Table` exposes record numbers and names, but the volume reader does not return
that table to callers. Parsing and tree conversion can skip records or names;
without failure evidence, an adapter cannot assert complete coverage. Record
numbers alone also require the volume identity and appropriate sequence and
reuse semantics before they can serve as cleanup identities. These gaps need
an upstream API change or a separately reviewed provider, not a conversion
that labels missing information complete.

## Integration requirements

- Select the accelerated provider only for an explicitly eligible local NTFS
  volume and compatible scope. Report its selection and any fallback reason.
  Keep ordinary scanning available without elevation.
- Propagate native path spelling, filesystem object identity, link attribution,
  sizes, timestamps, per-directory completion and errors through the existing
  observation and staged-index interfaces. Provider failure must not commit a
  provisional scan as complete. Preserve cancellation and old snapshot recovery.
- Preserve multiple roots, volume boundaries and revision ordering. Establish
  how changes during enumeration are reconciled; a USN journal can identify
  changes but does not supply all required file sizes. Journal reset, lost
  history and permission failure must trigger an explicit recovery path.
- Ask before UAC elevation, preserve the exact requested options, and handle
  refusal and terminal restoration. Avoid a remotely invocable privileged
  operation. A service may be used only with an explicit trust boundary.
- Measure MFT reading, conversion, indexing and usable TUI latency separately
  against the native scanner and WinDirStat with matched scope and accounting.
  Include cold and warm conditions, counts, discrepancies and peak memory.

The existing scanner work in the primary checkout is separate uncommitted
work. In particular, its Windows enumeration and backup-privilege changes are
not an MFT implementation and were not imported into this investigation.
