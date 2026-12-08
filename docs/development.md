# Development

Use stable Rust with the `rustfmt` and `clippy` components. The workspace uses edition 2024 and has one package, with the `zdirstat` library and binary.

```sh
rustup component add rustfmt clippy
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

GitHub Actions runs these checks on Linux, macOS, and Windows. Run `cargo run -- render --help` or `cargo run -- tui --help` for the staged local commands. Both require `--scan PATH` and share a snapshot provider. The binary reports an error until [#27](https://github.com/zfogg/zdirstat/issues/27) wires production scanning and output.

## Compiler cache

Install sccache on PATH. [Cargo's repository config](../.cargo/config.toml) uses it as the rustc wrapper and disables incremental compilation so debug library builds are cacheable. Cargo uses the existing sccache configuration and cache. CI sets `RUSTC_WRAPPER` to an empty value to use rustc directly. For a local one-off without sccache, use `RUSTC_WRAPPER= cargo build --locked` in POSIX shells or `$env:RUSTC_WRAPPER = ''; cargo build --locked` in PowerShell 7.5 or later.

To verify caching, run `cargo build --locked --workspace --target-dir PATH` twice from this checkout, using two different empty target directories. Keep the same toolchain, profile, and build options and set `CARGO_INCREMENTAL=0` if the environment overrides the repository config. Run `sccache --show-stats` immediately before and after the second build and compare the Rust hit count. The `zdirstat` library can hit the cache. Linking the executable runs on each clean build. [sccache Rust behavior](https://github.com/mozilla/sccache/blob/main/docs/Rust.md)

## Staged formatting

Install dprint and make sure `dprint` and `rustfmt` are on PATH. Initialize the pinned hook and run its installer from the checkout root.

```powershell
git submodule update --init -- deps/dprint-pre-commit
& .\deps\dprint-pre-commit\scripts\install.ps1 --variant dprint
```

```sh
git submodule update --init -- deps/dprint-pre-commit
sh deps/dprint-pre-commit/scripts/install.sh --variant=dprint
```

The installer uses the checkout's effective Git hooks directory. If it reports a conflict, retain the existing hook and follow the installer diagnostic for chaining. The shared hook formats the staged snapshot and keeps unstaged edits separate. Stage your files, then run `git commit` without path arguments.

Run `dprint fmt` for repository-wide formatting, `dprint file-paths` to see its coverage, and `dprint check` to verify it. Pinned plugins cover Rust via `rustfmt --edition 2024`, TOML, YAML, Markdown, Python, JSON, and `.gitmodules`. Cargo fmt independently checks Rust. The hook submodule, lockfile, generated images, and build output are excluded. [dprint configuration](https://dprint.dev/config/), [Exec rustfmt setup](https://github.com/dprint/dprint-plugin-exec#example---rustfmt)

## M1 contracts and lane handoff

[`snapshot`](../src/snapshot.rs) holds the read-only scan data. Producers give each native path its own ID and parent. Hard-linked paths may share an object ID. Supply the observed bytes for details and the attributed subtree bytes for rollups, using the snapshot's attribution policy. `Bytes::Known(0)`, `Bytes::Partial(n)`, and `Bytes::Unknown` distinguish known zero, an incomplete sum, and an unavailable measurement. Scan issues retain the native path even when there is no entry. Use the snapshot reference time for age and per-entry observation time and staleness for freshness.

[`map`](../src/map.rs) carries the selected byte metric, root, stable entry and sibling group IDs, exact weights, age evidence, style roles, and physical rectangle edges. Pair a layout with its source snapshot for metadata and details. Use the same metric throughout a layout and surface missing values from the snapshot. Terminal and image consumers snap their own edges. Terminal drawing and picking use the same `TerminalFrame` in paint order.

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
