# Windows NTFS provider investigation

## WinDirStat scanning design

The WinDirStat source at `b1a96a146fee17c9f8ec6101bd716c2f04a85c08`
uses 4 MiB reads of the MFT's allocated runs, parses records while the data is
in memory, and combines extension-record names into a parent-to-child map.
Its accelerated path is selected for local NTFS volume roots; a selected
folder uses batched Windows directory queries instead. See
[`FinderNtfs.cpp`](https://github.com/windirstat/windirstat/blob/b1a96a146fee17c9f8ec6101bd716c2f04a85c08/windirstat/FinderNtfs.cpp)
and [`FinderBasic.cpp`](https://github.com/windirstat/windirstat/blob/b1a96a146fee17c9f8ec6101bd716c2f04a85c08/windirstat/FinderBasic.cpp).

The implementation here uses the existing MIT-licensed `ntfs-mft` parser and
Windows retrieval pointers to apply the sequential-read and parent-reference
design to an explicitly chosen Windows MFT scan, including a selected subtree.
The whole-volume path uses independent readers in parallel when Windows reports
no seek penalty; otherwise it uses a sequential extent reader. Retrieval
pointers provide ordering hints; MFT bytes always come from the pinned volume
source, including if the drive letter changes while the scan starts. Windows
volume reads use overlapped handles, with each reader waiting for its own operation.
WinDirStat's source is
GPL-3.0-or-later; no WinDirStat source is incorporated. A live MFT pass is not
a snapshot: unverified continuity and incomplete metadata remain partial.

The Windows foreground and staged raw-MFT providers currently fall back before
scanning. A disposable cloned-volume fixture now exercises root-to-volume
binding and drive-alias remapping, but it does not establish coherent live
reads, journal continuity, or safe publication after the root changes.
Ordinary readable directories remain scannable without elevation. The managed
direct-MFT service has a separate provisional source when raw access is
available; its observed continuity is not a completed-scan proof.

Issue [#68](https://github.com/zfogg/zdirstat/issues/68) proposes a fast
whole-volume scanner. This document records the investigation and remaining
integration constraints alongside the experimental provider.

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

## Alternative implementation in PR #73

[PR #73](https://github.com/zfogg/zdirstat/pull/73), inspected at
`cc0fea525a12371c8f75606127ab381f881b8f8b`, implements a separate MFT
provider using `ntfs-mft` 0.1.0 and `ntfs-reader` 0.6.0. It does not depend on
`dirstats-ntfs`, so it is a proposed alternative to the specific integration
requested by #68, not completion of that requirement. Its source collects
record and allocation evidence, reports MFT progress, handles cancellation,
and translates records into snapshot observations. This is a static
assessment, not independent validation of correctness.

The project owner subsequently prioritized the fastest suitable libraries over
the specific `dirstats-ntfs` dependency. Continue evaluating the alternative
provider on that basis. The scoped path discovers links and then verifies
selected records using bounded workers; the whole-volume path has a separate
compact collector. Measure these stages on a representative Windows volume
before choosing an optimization. WinDirStat reads MFT extents using aligned 4 MiB
buffers and overlapped I/O, parsing records as they arrive; see its
[scanner implementation](https://github.com/windirstat/windirstat/blob/master/windirstat/FinderNtfs.cpp).
Different evidence and accounting make published timings insufficient for a
library speed ranking; compare equivalent outputs and report discrepancies.

The experimental Windows subtree path now discovers names from directory
indexes, sorts distinct full MFT references by slot, and reads them through a
bounded 4 MiB buffer. Each link is checked against its sequence-bearing record
before publication; extended names use the validated volume index. A previous
large Windows-tree run did not complete successfully, and the current head
still needs a matched live-volume comparison. The separate whole-volume bulk
collector retains volume-wide compact records and names; full-volume peak
memory has not been established. Neither path has journal-fenced coverage.

The published metadata declares `ntfs-mft` MIT and `ntfs-reader` MIT OR
Apache-2.0. Those declarations do not resolve zdirstat's own unspecified
distribution license or replace a transitive dependency and provenance review.
The GPL conclusion above applies to `dirstats-ntfs`, not automatically to
these alternatives.

On `dbff4795`, the hosted Windows cloned-volume fixture passed the independent
root identity and alias-remap checks and the foreground/staged 21-hard-link
tests, including changed-base, missing-name and cancellation cases. A
nonresident attribute list produced 21 names in the sequential pass and only
four in the ordinary fresh stream. The verifier now compares the fixed-up base
bytes from the same reread used to enrich names, then checks that the previously
observed names match and that no fresh-stream name is absent. This remains a
change detector, not a journal fence or proof of name completeness. The
fixture also leaves some extension-record and directory sizes explicitly
unknown; it compares every claimed apparent size and selected allocation cases
against the native scan rather than equating unknown values with zero.

PR #73 reports Windows tests on earlier commits and a warm WSL NTFS image
comparison. Production-scale live continuity, actual MFT selection, and the
combined TUI/service acceptance remain outstanding.
Issue #68 additionally requires a matched Windows comparison with WinDirStat,
including counts, discrepancies, peak memory and separate scan, conversion,
indexing and usable-TUI timings, with cold and warm runs when practical. The
reported small-image timing is not that comparison. Review the final PR head
and its evidence before treating any of these requirements as complete.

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
