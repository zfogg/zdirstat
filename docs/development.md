# Development

Install GNU Make, Git, rustup, dprint, and sccache. Run `make setup` from the checkout root to install or update nightly Rust with rustfmt and Clippy, initialize submodules recursively at depth 1, and install the pinned dprint hook. The workspace uses edition 2024 and has one package, with the `zdirstat` library and binary. [The rustup toolchain file](../rust-toolchain.toml) selects nightly Rust for this checkout.

```sh
make setup
make build             # Debug, equivalent to make build DEBUG=1
make build DEBUG=0     # Release
make format
make format-check
make lint
cargo fmt --all -- --check
make test
```

`make lint` runs Clippy on all workspace targets and treats warnings as errors. GitHub Actions runs Cargo fmt, Clippy, and tests on Linux, macOS, and Windows. Run `cargo run -- --help` for the local command. `zdirstat [PATH]` and `zdirstat --tui [PATH]` share the native resolver and default to the working directory. Use `cargo test --locked --test cli` to exercise the executable against the shared disposable tree. The [README](../README.md#see-where-your-space-went) has command examples.

## Read-only map acceptance

`tests/cli.rs` runs the executable on #19's disposable tree. The tests compare root, metric, bytes, coverage, age
legend, and UTC observation bounds across stdout, text files, and decoded PNG. Each process scans independently,
so its snapshot time falls within that invocation. `tests/adapter_acceptance.rs` fixes the clock to compare individual
age bands, weights, and coverage across adapters, including Ratatui's buffer. It also checks grouping, resize, and
selection against the painted cells.

The real-tree keyboard run exercised Windows ConPTY on NTFS and Ubuntu WSL2's local POSIX PTY on ext4. At 120 × 40,
the details matched the apparent-byte stdout total and displayed root coverage and the current scan's UTC age reference.
Tab and Enter opened the adjacent directory, an arrow selected a file, zoom redrew the map, and Backspace returned to the
parent. Resizing to 40 × 12 retained the root and navigation. Q restored the original terminal screen. The local
tmux 3.2a smoke run also opened the map, showed keyboard help, and exited. ConPTY checks input and rendering through
the Windows console API. Font rendering in the Windows Terminal application and the wider terminal matrix are tracked
in the [terminal probe](https://github.com/zfogg/zdirstat/pull/36). That probe verified restoration, resize, keyboard-only
navigation, and paste through macOS and Pi 5 SSH, including Pi 5 inside tmux. It found that Crossterm can deliver OSC
reply bytes as keyboard events. The production map uses a single input reader and a 1:2 fallback when the terminal
omits usable pixel dimensions. See [terminal appearance](terminal-appearance.md) for the automatic probe, input
ownership and explicit fallback.

On the disposable tree, ext4 and NTFS totals matched their respective fixtures with sparse allocation and hard-link
attribution. Unix tests exercise denied listing and search access. Windows tests install and remove a deny ACL on a
temporary directory. A controlled ext4 mount opened via a symlink rejected an ordinary process and scanned successfully
under an already elevated one. Native Windows verification covers the drive-root gate and a resolved directory junction.
UNC root parsing has unit coverage. The Windows validation host had a standard token, no NTFS directory mount, and no
accessible UNC share. `mountvol` showed only the C: drive mounted, and the local administrative share could not be opened.
Native verification therefore exercised effective-token handling on the drive root and a directory junction, without a
live mounted-directory or UNC root. The foreground executable stops on a typed permission denial before publishing data.
The deterministic scanner test asserts that a typed metadata denial stops scanning and retains the reported path.
The native provider retains partial results and typed issues for callers such as index refresh. The separate
[Dust comparison](https://github.com/zfogg/zdirstat/pull/39) verified
sparse, linked, and denied entries on both filesystems. It retains Dust v1.2.8 as an external comparator and documents
the overhead and identity differences behind the totals.

### First cold-scan and first-map baseline

The [#18 harness](https://github.com/zfogg/zdirstat/pull/37) measured release builds on Ubuntu WSL2 (Linux
6.18.58.1) on a Ryzen 7 5800X workstation with an NVMe SSD. The disposable tree contains seven regular-file paths,
two descendant directories, a hard-linked object and an 8 MiB sparse file. The controlled tree matches the Dust
comparison with 64 groups, 128 descendant directories, and 16,384 separate 8 KiB files. It totals 134,217,728 B
under both byte metrics.

The 384 MiB ext4 loop image used 1 KiB blocks. Each timed invocation followed a full unmount and remount of that
image to discard its filesystem metadata cache. Host and backing-device cache state was uncontrolled. The test used
a 120 × 40 local PTY with zero reported pixels, so the map used the 1:2 fallback. Values are medians of three samples.

| Workload         | Provider scan | Scan to first encoded frame | Executable launch to first map marker |
| ---------------- | ------------: | --------------------------: | ------------------------------------: |
| Disposable tree  |       2.00 ms |                     3.41 ms |                               6.82 ms |
| 16,384-file tree |     363.74 ms |                   412.40 ms |                             367.88 ms |

Provider scan ends when the immutable snapshot is ready. First encoded frame includes scan, app setup, layout, paint,
and the Crossterm writer, using the harness's fixed-size counted writer. The separate executable PTY sample includes
process startup and stops at the first read containing the map footer. The historical sample ran
`zdirstat tui --scan PATH --no-mouse` at `cffef9e` with the #18 harness at `b60a7a1`. For a new run use
`zdirstat --tui PATH --no-mouse`. The runs use separate remounts and have
run-to-run variance. Neither captures terminal-emulator paint time. Additional hardware and live-update work is
tracked in [#18](https://github.com/zfogg/zdirstat/issues/18).

## Test suites

- `make test` runs the default Cargo suite, including doctests.
- `make test-extensive` runs only ignored tests in an `extensive` module. Add `#[ignore = "extensive"]` to each `#[test]` in that suite.
- `make benchmark` runs native `#[bench]` functions with Cargo's optimized bench profile. Add benchmarks under `benches/` and register each target with `required-features = ["benchmarks"]` in `Cargo.toml` to keep it out of default builds and tests. [Cargo bench](https://doc.rust-lang.org/cargo/commands/cargo-bench.html)

The Make runners use nightly libtest for `--shuffle`, request pretty output, and set the worker count to the larger of 4 and one fewer than the available logical CPUs. Override it with `TEST_THREADS=N`. CI also shuffles the default suite. Regular `cargo test` and CI skip both opt-in suites. [Rust test options](https://doc.rust-lang.org/rustc/tests/index.html)

Both Rust (`src/util/env.rs` via `dotenvy`) and Python (`tests/env_config.py` via `python-dotenv`) centrally load `.env` and `.env.local` in that order (with process environment variables taking highest precedence), covering all environment variables in both files. Integration and Python tests route isolated CLI invocations away from the default service port `8118` using `ZDIRSTAT_TEST_PORT` (default `18118`). Both `.env` and `.env.local` are gitignored.

The [M1 performance baseline](m1-performance.md) has workloads for the production scanner, first map and interactive terminal transport.

`uv run tests/local_loading_console.py BINARY` checks that an in-process walk
opens the TUI immediately and displays a partial map with file counts and
changing UTF-8 animation frames before scanning finishes. It uses a temporary
fixture and does not connect to the managed service. An optional second argument
sets the number of small files (1–1200) for a constrained host. The earlier
Windows-specific entry point remains available.
`uv run tests/process_logging_console.py BINARY` verifies CLI and TUI PID-named
logs and clean exit messages in an isolated temporary log directory.
`uv run tests/windows_index_loading_console.py target/debug/zdirstat.exe`
checks CLI and TUI loading animations for an existing index, both directly and
through a real local service. It uses a temporary SQLite lock and a delayed
loopback proxy to make loading visible, and verifies intermediate download-byte
counts; it is not a performance benchmark.
`uv run tests/windows_live_subdirectory.py target/debug/zdirstat.exe` uses a
temporary server and observes its loopback traffic to check that live TUI
subdirectories request refresh while `--indexed` remains read-only.
`uv run tests/managed_live_console.py BINARY ENDPOINT ROOT` connects a TUI to
an already-running managed service and checks file creation, resize, rename, and
deletion. Use a disposable indexed root containing `sample.txt`; the test creates
and removes `managed-live-update.bin` and `managed-live-renamed.bin` and refuses
to overwrite an existing file.
Add `--cleanup` to create a unique disposable selection under that root, mark a
directory, a separate file and three file-type cohorts (including an overlap),
and exercise a frozen Trash review against a later indexed file. The selected test files are moved to the OS Trash/Recycle
Bin. For an isolated foreground-service fixture, run
`uv run tests/managed_cleanup_local_smoke.py BINARY`. The requested frozen-review
behavior currently fails when the late file advances the indexed revision; add
`--expect-frozen-block` to verify the current fail-closed behavior without
moving the targets.
`uv run tests/separate_index_server_smoke.py BINARY --preview --reconnect`
exercises separate indexer/server live updates, forced refresh, and recovery.
On a fixture volume where raw MFT is unavailable, add `--expect-mft-fallback`
to request MFT and verify the fallback diagnostic before those checks.
`uv run tests/live_first_scan_console.py target/debug/zdirstat.exe` (use
`target/debug/zdirstat` on Unix) checks that a paced first service scan displays progress and a partial TUI map before
commit, then follows a file created after the handoff. Pass `--subdirectory`
to exercise the scoped preview and verify that it does not force another scan;
add `--separate` to run the indexer and server as independent processes,
`--inject-conflict` to check recovery from a directory revision conflict, or
`--disconnect-stream` to interrupt and reconnect the preview WebSocket. With
`--separate --restart-indexer`, it restarts its temporary indexer mid-scan and
checks the view and later updates recover through the local bridge. Add
`--small` to use a smaller, more slowly paced tree for constrained hosts, and
`--expect-catch-up` with `--restart-indexer` to check the rechecking label.
Adding `--hold-preview-until-catch-up` verifies that label and counts before
the first committed-page handoff.
With `--restart-indexer`, `--cli-catch-up` temporarily hides snapshot responses
through the fixture proxy, then checks the CLI's changing catch-up animation
and its rendered result after the responses are released.
On Linux, `python tests/partial_index_probe.py target/debug/zdirstat --automatic`
checks recovery after a denied directory becomes readable and verifies that
later changes in that directory are indexed. Run it as a non-root user.

## Compiler cache

Install sccache on PATH. [Cargo's repository config](../.cargo/config.toml) enables incremental compilation and uses sccache as the rustc wrapper, with `SCCACHE_ALLOW_INCREMENTAL=cache` so eligible incremental crates can also use the shared cache. Reuse the same target directory for subsequent builds. An sccache hit does not populate the incremental directory, so the first rebuild after an edit may be slower. CI sets `RUSTC_WRAPPER` to an empty value to use rustc directly. For a local one-off without sccache, use `RUSTC_WRAPPER= cargo build --locked` in POSIX shells or `$env:RUSTC_WRAPPER = ''; cargo build --locked` in PowerShell 7.5 or later.

To verify sccache across clean targets, set `CARGO_INCREMENTAL=0` and run `cargo build --locked --workspace --target-dir PATH` twice using two different empty target directories. Keep the same toolchain, profile, and build options. Run `sccache --show-stats` immediately before and after the second build and compare the Rust hit count. The `zdirstat` library can hit the cache. Linking the executable runs on each clean build. [sccache Rust behavior](https://github.com/mozilla/sccache/blob/main/docs/Rust.md)

## Staged formatting

`make setup` calls the pinned submodule's `scripts/install.ps1` on Windows and `scripts/install.sh` on POSIX. The installer uses the checkout's effective Git hooks directory. If it reports a conflict, retain the existing hook and follow the installer diagnostic for chaining. The shared hook formats the staged snapshot and keeps unstaged edits separate. Stage your files, then run `git commit` without path arguments.

Run `make format` for repository-wide formatting, `dprint file-paths` to see its coverage, and `make format-check` to verify it. Pinned plugins cover Rust via `rustfmt --edition 2024`, TOML, YAML, Markdown, Python, JSON, and `.gitmodules`. Cargo fmt independently checks Rust. The hook submodule, lockfile, generated images, and build output are excluded. [dprint configuration](https://dprint.dev/config/), [Exec rustfmt setup](https://github.com/dprint/dprint-plugin-exec#example---rustfmt)

## Direct MFT update fixture

On Linux, an NTFS image containing a `sample` directory and the `ntfscp` utility can exercise the provisional file-update reader without mounting the image:

```sh
ZDIRSTAT_NTFS_TEST_IMAGE=/path/to/fixture.img cargo test --locked --lib observed_file_updates_read_changed_ntfs_image -- --ignored
```

The test copies the image to a temporary directory before modifying it. Its watcher observes a separate temporary directory, so this verifies the image reader and update pipeline, not live mounted-volume behavior or journal continuity.

The smaller direct-query integration test reads an unmounted, unchanged image containing `sample/hello.txt`. It checks bounded paging and rejects a continuation after a synthetic generation change:

```sh
ZDIRSTAT_NTFS_TEST_IMAGE=/path/to/fixture.img cargo test --locked --test direct_mft_image -- --ignored
```

Do not modify or mount the image while this test runs. Its synthetic checkpoint is not evidence of live-volume continuity.

## M1 contracts and lane handoff

[`snapshot`](../src/snapshot.rs) holds the read-only scan data. Producers give each native path its own ID and parent. Hard-linked paths may share an object ID. Supply the observed bytes for details and the attributed subtree bytes for rollups, using the snapshot's attribution policy. `Bytes::Known(0)`, `Bytes::Partial(n)`, and `Bytes::Unknown` distinguish known zero, an incomplete sum, and an unavailable measurement. Scan issues retain the native path even when there is no entry. Use the snapshot reference time for age and per-entry observation time and staleness for freshness.

[`map`](../src/map/mod.rs) carries the selected byte metric, root, stable entry and sibling group IDs, exact weights, age evidence, style roles, and physical rectangle edges. Pair a layout with its source snapshot for metadata and details. Use the same metric throughout a layout and surface missing values from the snapshot. Terminal and image consumers snap their own edges. Terminal drawing and picking use the same `TerminalFrame` in paint order.

The [nested seed](../tests/support/snapshot.rs) has eight entries, a charged hard link and its uncharged alias, and partial root totals of 156 apparent and 80 allocated bytes. An entry has unknown allocation and mtime, and one blocked path appears in scan issues. The [sample layout](../tests/support/map.rs) hand-assigns rectangles for the known allocated bytes on an 80 × 60 physical canvas. It includes a directory, its two visible files, an archive, and a selectable group with two members. Both fixtures use a fixed clock and require no disk scan.

| Lane                                                                        | Starting surface and tests                                                                                                                                                                                 |
| --------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [Scanner #3](https://github.com/zfogg/zdirstat/issues/3)                    | Produce `Snapshot` through `LocalSnapshotProvider`. Run `cargo test --locked --test snapshot_contract`, then add real temp-tree tests with accounting from #2.                                             |
| [Layout and terminal text #13](https://github.com/zfogg/zdirstat/issues/13) | Implement `MapLayout`, shared age and grouping logic, and terminal quantization, labels, and text over the seed. Run `cargo test --locked --test map_contract`.                                            |
| [Palette #15](https://github.com/zfogg/zdirstat/issues/15)                  | Map `StyleRole` and sibling IDs to theme adapters. Use the sample layout and `cargo test --locked --test map_contract` as the semantic baseline.                                                           |
| [PNG #17](https://github.com/zfogg/zdirstat/issues/17)                      | Quantize sample layout edges in pixels, draw and encode, and test decoded output. Start with `cargo test --locked --test map_contract`.                                                                    |
| [TUI #24](https://github.com/zfogg/zdirstat/issues/24)                      | Use the seed and sample layout for selection, viewport, and widgets. Draw and pick with `TerminalFrame`. Start with `cargo test --locked --test map_contract` and take the terminal adapter from #22.      |
| [Acceptance #19](https://github.com/zfogg/zdirstat/issues/19)               | Extend the deterministic fixtures and add named rendering and real-tree scenarios. Run `cargo test --locked --workspace`.                                                                                  |
| [Integration #27](https://github.com/zfogg/zdirstat/issues/27)              | Wire both commands in `src/main.rs` and run the scan-to-output acceptance cases. Use `cargo test --locked --bin zdirstat` and `cargo test --locked --test cli` for the dispatch and executable boundaries. |

The accounting experiment [#2](https://github.com/zfogg/zdirstat/issues/2) and terminal probe [#22](https://github.com/zfogg/zdirstat/issues/22) can proceed independently. The full command and settings rollout is tracked in [#1](https://github.com/zfogg/zdirstat/issues/1).

## Palette adapters

- Terminal text uses `TerminalPalette::anstyle` and wraps each output destination with `TerminalPalette::stream`. Help and parser errors use `clap_styles` with the policy for their own stream. Resolve it with `ColorDepth::for_stream` for stdout or stderr, and use `Monochrome` for plain text files. In automatic mode a pipe, a dumb terminal or a nonempty `NO_COLOR` disables color. An explicit always mode overrides automatic suppression. Always mode uses basic ANSI on redirects.
- The TUI uses `TerminalPalette::ratatui`. The adapter depends on `ratatui-core` 0.1, the style and buffer types shared with Ratatui 0.30. PNG can use `Theme::rgb` for individual semantic colors and `Theme::png_style` for paired tile ink and fill.
- Use the explicit theme override or `Theme::default()` for dark. Choose glyphs separately. Sibling fills repeat across five slots based on the stable group entry ID. Keep outlines, labels, age marks and status indicators in the renderer so the map still reads in monochrome. Use `Rule` for decorative separators and `Text` for an outline that must remain visible.

## Treemap geometry and terminal handoff

- Both adapters call `MapLayout::layout` on `Treemap` with a snapshot, a root ID, a byte metric and physical bounds. Use `Treemap::default()` with the pixel canvas for PNG. For terminals use `TerminalMetrics::from_viewport` with the whole terminal's cell and trusted pixel dimensions and then pass the map area's dimensions to `bounds` and the resulting physical rectangle to `metrics.treemap().layout`. When the pixel report is unavailable or unusable, a cell is twice as tall as it is wide.
- Request allocated bytes for the initial view. Use `Layout::metric` as the effective unit in legends. When the root has no allocated measurement but has an apparent measurement, the layout switches the whole view to apparent bytes. `entries_without_bytes` exposes paths missing the effective metric. Exact attributed subtree bytes drive area. A directory's attributed bytes beyond the sum of its children stay assigned to the directory. A charged hard link follows the producer's recorded attribution. Use `Tile::details` or `TileDetails::for_entry` for both metrics, original paths, counts, children and timestamp evidence.
- The partition sorts siblings by descending weight and then ascending entry ID, splits them near half the weight on the longer physical axis, and groups a small suffix under its parent. In terminals the standalone threshold is 4 columns × 2 rows. Group IDs use the parent and the first grouped entry. Weights stay proportional when a group forms. Entries with zero or unknown weight remain in the parent details, and may be members of a group with other measured entries. Nested directories with a single positive child can be opened from their tile. A directory filled by multiple children can be opened from their ancestry.
- Keep layout bounds fixed while panning. Pass the translated origin and clip to `TerminalFrame::quantize`; pass the same frame to `TerminalText::paint` and use `hit_test` for picking. Change the physical bounds to recompute detail on zoom or resize. Snapping moves a shared edge by at most half a cell before clipping. A rectangle with continuous width `w` and height `h` in cells therefore has at most `w + h + 1` cells of rounding error. Parent rectangles retain earlier paint order so any uncovered directory overhead stays selectable. Tiny snapped rectangles can remain selectable without text.
- `TileDetails::age` exposes the age band, usable mtime, age coverage, and independent missing-mtime, future-mtime and incomplete-scan flags for entries and groups. Show partial age coverage when the usable maximum is incomplete, and use the flags to explain unknown age. An unknown band with all flags clear can occur in a fully observed directory without any descendant files. Keep the directory's own mtime and scanner freshness available through its entry.
- `TerminalText::paint` exposes cell symbols and tile IDs for the TUI and palette adapters. Its continuation cells carry empty symbols for wide graphemes. `TerminalText::render` includes root coverage and the snapshot age reference in UTC, using `Coverage::as_str` and `SnapshotTimes::format_reference_utc`. PNG metadata can use the same helpers to compare the identical reference time and coverage. A sub-4×2 viewport, a zero-sized viewport, or a map without drawable weights produces a focused root summary with descendant counts and a reason.
- UTF-8 assumes narrow ambiguous characters. The Windows console screen-buffer probe measured `▀▄▌▐` at one column each, the baseline ramp and box drawing at one column each, and a decomposed accent at two columns despite a one-column grapheme width. The half blocks can depict a half-cell edge, but two age textures sharing a cell would still compete for that cell's single pick ID and label. Keep the conservative full-cell palette so monochrome painting and picking share the same boundaries. ASCII escapes native non-ASCII bytes and code points when the terminal or font disagrees with the UTF-8 width model.

## PNG export

Use `PngOptions::default()` for a 1600 × 1000 image or `PngOptions::new(width, height)` for an override. The minimum is 480 × 240 so the header and age key have space. Each side can be up to 8192 pixels, with a total budget of 16,777,216 pixels. Pass `options.map_bounds()` to `LayoutRequest` so the layout runs in the plot's physical pixel space. Use `with_requested_metric` to show an allocated-to-apparent fallback. Pass `|role| theme.png_style(role)` to `write_png_file` to use the shared palette. Output format selection and CLI dimensions are tracked in [#27](https://github.com/zfogg/zdirstat/issues/27).

The fixed 8 × 8 bitmap font uses integer scaling. Unsupported code points, including wide characters and combining marks outside the font, use readable Unicode escapes. Labels clip only between whole graphemes or native escape units. The PNG `Root` text field preserves valid Unicode, escapes literal backslashes and controls, and records invalid Unix bytes as `\xNN` or unpaired Windows UTF-16 units as `\u{hhhh}`. PNG text fields also carry the metric and exact byte total, coverage, reference time, and legend.

The [dark](mockups/treemap-dark.png) and [light](mockups/treemap-light.png) references use the same fixed snapshot as the map contract tests. To refresh them after a deliberate rendering change, set `UPDATE_PNG_REFERENCES=1` and run `cargo test --locked --test png_export`. Review both images and rerun the test with the variable unset to compare decoded pixels and metadata with the checked-in references.

The `production_adapters_agree_on_the_seed_snapshot` test in `cargo test --locked --test png_export` compares decoded PNG with production ASCII and UTF-8 output. The [mixed-fixture cross-output test](../tests/support/png_cross_output.rs) uses the same adapters with the fixture from #19. In a checkout that includes that fixture, add this test entry point as `tests/png_cross_output.rs` and run `cargo test --locked --test png_cross_output`.

```rust
#[path = "support/png_cross_output.rs"]
mod png_cross_output;
```

## Native scanner handoff

`scan::NativeSnapshotProvider` implements `snapshot::LocalSnapshotProvider` for [#27](https://github.com/zfogg/zdirstat/issues/27). Its `scan` method also takes an optional previous snapshot and an event callback. The callback receives provisional observations, path-specific issues, and directory enumeration completion. Observation order reflects worker completion. A single `read_dir` iterator feeds batches of up to 32 paths to at most eight metadata workers. The scanner uses the standard-library traversal building block with its own native metadata adapter and no Cargo dependencies. See the [scanner parity report](scan-parity.md) for the Dust reuse decision and the equivalent traversal workload for [#18](https://github.com/zfogg/zdirstat/issues/18).

- Each native path has its own entry ID. The scanner allocates new IDs in native path order so worker completion order cannot change them. A refresh reuses IDs for matching paths in the supplied previous snapshot, including paths whose filesystem object changed. For index consumers in [#4](https://github.com/zfogg/zdirstat/issues/4), the observation also carries the volume-scoped filesystem ID and native hard-link count when available. An object ID can be reused by the filesystem after deletion.
- Counts include every regular file path and every directory path below the row, including stale paths retained during refresh. Directory, symlink and special-file metadata can be inspected on their own rows. Rollups measure regular-file data. Both byte measures charge each known file object to the first fresh path in native path order, or to the first retained path if every observation is stale. If identity is unavailable, the measured bytes are included as a partial contribution because deduplication is uncertain.
- Unix uses the device and inode and reports allocated bytes from the native 512-byte block count. Windows uses handle-based file IDs and reads standard or compressed allocation for regular files, including sparse ones. Files that are Windows reparse points may lack an allocation measurement. Allocation and birth time stay unknown when unavailable. A known allocation is filesystem accounting for the file, and actual space freed depends on the final hard link, shared extents, and filesystem snapshots. The scanner exposes the observed link count for future cleanup estimates.
- The scanner observes links without following them. Windows directory reparse points are link rows. With known object IDs, the walk stops at a different volume or an object already in the ancestor chain. A skipped directory remains visible with unobserved coverage. Same-volume mount aliases outside the ancestor chain may be walked.
- Coverage describes traversal. Individual byte measurements can be unknown with complete coverage. A failed or interrupted enumeration retains unverified prior paths as stale, and a failure to stat a listed name retains its prior row if available. Successful enumeration drops paths that disappeared before listing. A changed directory identity prevents retaining the previous directory's children under its replacement. Each retained row keeps the timestamp of its last successful observation. The finished snapshot uses one reference time and carries issues even for paths without a row. A first scan whose root metadata fails returns an I/O error.
- The scanner rechecks the directory around each metadata batch and after callback delivery. If the directory is replaced during enumeration, the scanner drops its provisional children, marks that directory stale with unobserved coverage, and reports an issue. A previous snapshot can still supply stale children of the original directory object. An index consumer should discard provisional child observations when that directory finishes with unobserved coverage. If the filesystem supplies no object ID, detection uses the directory kind and available birth and modification times.
- Returning `ControlFlow::Break` ends callback delivery immediately. A cancelled scan records an `Interrupted` issue in the snapshot and keeps incomplete directories partial or unobserved. Cancellation before any usable root without a previous snapshot returns an `Interrupted` error.

Run `cargo test --locked --test native_scan` for disposable-tree tests. The scanner uses ordinary native lookups, so concurrent filesystem changes can produce partial observations rather than a point-in-time image.

## Telemetry development

zdirstat owns one provider lifetime per process through gotel's Rust process
runtime. The enabled features are `process`, `process-metrics`, `otlp-grpc`,
`http-axum`, `http-headers`, and `db-rusqlite`. Cargo pins the reviewed gotel revision in the manifest and
lockfile. gotel owns exporter configuration, delivery, reusable process
instruments, structured events, W3C propagation, and the Axum and rusqlite
adapters. zdirstat supplies route identity, metric names and dimensions,
and the policy for when to start and shut down telemetry. OpenTelemetry API and SDK
dependencies are aligned with gotel. The rusqlite adapter and the index share
the same bundled SQLite linkage. The fixed watermark query omits SQL text.

OTLP uses HTTP/protobuf on loopback port 29462 by default. For each signal,
gotel resolves the signal-specific protocol setting, then the general
`OTEL_EXPORTER_OTLP_PROTOCOL` setting, then HTTP/protobuf. A signal-specific
endpoint takes precedence over the general `OTEL_EXPORTER_OTLP_ENDPOINT`.
With neither endpoint configured, each signal uses the loopback listener
for its resolved protocol. For example, set only
`OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=grpc` to send traces to port 29463
while logs and metrics continue to use port 29462.
Use `OTEL_SDK_DISABLED=true` to disable the SDK, or set the appropriate
`OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER`, or `OTEL_LOGS_EXPORTER`
to `none`. Transport configuration comes from the process environment.
The default exporter request timeout is 2.5 seconds. Normal shutdown gives the
exporters up to four seconds to drain after output, terminal restoration, or
service shutdown.
Short CLI commands that rely on the local defaults skip provider setup if
neither loopback listener is reachable at launch. Long-lived processes can
export when the collector comes back.

The application emits bounded operation names, categories, status codes, and
numeric measurements. Keep raw filenames, paths, user queries, request data,
configuration values, credentials, and exception messages out of
instrumentation. Attach contexts around synchronous work. Pass owned contexts
or attach them per future poll on asynchronous work and across worker threads.

Run `cargo test --locked --test telemetry` for subprocess and OTLP tests.
Use [the dedicated Spaniel stack](telemetry-spaniel.md) to inspect all three
signals through HTTP and MCP. The [metric catalog](telemetry-metrics.md) lists
the units and emitting production callsites.

### Windows ConPTY screenshots

Use `uv run scripts/conpty-screenshot.py` to capture the actual terminal cell grid from a Windows ConPTY. `uv` installs the script's declared Python dependencies into its cache. For example:

```powershell
uv run scripts/conpty-screenshot.py --output map.png -- target/debug/zdirstat.exe C:/path/to/fixture
uv run scripts/conpty-screenshot.py --output help.png --wait-for "Help" --key "?" --expect "Keyboard shortcuts" -- target/debug/zdirstat.exe --tui C:/path/to/fixture
uv run scripts/test_conpty_screenshot.py
```

Use repeatable `--key` arguments to navigate before capture. Named keys include arrows, Enter, Escape, Tab, PageUp, PageDown, Home, End, Delete, F2–F5, F7, Shift+arrows, and Ctrl+letters; other values are sent literally. `--columns`, `--rows`, `--settle`, and `--timeout` control the terminal and synchronization. Completed CLI captures include terminal scrollback; live TUI captures show the current screen. `--wait-for` and `--expect` wait for visible text and fail on a timeout. PNGs are rendered from the ConPTY stream with terminal styles, not captured from a desktop window.
