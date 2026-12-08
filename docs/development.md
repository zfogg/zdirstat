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

## Named acceptance fixtures

Run `cargo test --locked --test acceptance_fixtures -- --nocapture` for the fixture checks. They also run in the workspace CI suite. Import the support files with `#[path = "support/…"]` from a Cargo integration test. `DisposableTree::new()` owns both the populated root and a separate empty root and deletes the enclosing temporary directory on drop. Keep the guard alive until all consumers finish. `expected_file_bytes()` counts each file object once and excludes directory metadata. Add the alias's observed bytes for per-path accounting when `hard_link` is true. The sparse file always has the same apparent length. Assert native sparse behavior only when `sparse` is true and use the injected sizes for deterministic allocated-byte assertions.

The [injected snapshots](../tests/support/scenarios.rs) share the foundation reference time (`1_800_000_000` Unix seconds). `InjectedSnapshot` implements `LocalSnapshotProvider` for matching fixture roots. Use it for partial discovery, missing and future mtimes, and exact age boundaries. These conditions are independent of the test runner's privileges, calendar and filesystem support.

| Case              | Inputs                                                                                                                         | Expected result                                                                                                                                                                                                                                               |
| ----------------- | ------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nested-seed`     | Foundation snapshot and sample layout, allocated bytes                                                                         | Partial 80 bytes, visible weights 48/40/8/24/8 in paint order, shared group of two entries, and a selectable boundary at the final snapped cells.                                                                                                             |
| `mixed-fixture`   | Disposable paths or injected initial revision, apparent and allocated                                                          | Injected totals are partial 8,392,785 apparent and 36,864 allocated bytes. The sparse file outweighs the old file in apparent bytes and ranks below it in allocated bytes. The alias contributes zero extra bytes under once-per-object attribution.          |
| `age-fixture`     | Both mixed revisions at the same reference time                                                                                | Exactly one and 30 days are middle. Missing and future are unknown. The partly observed `mixed` directory is recent with the one-byte file and old after its removal. The directory's own mtime and the missing file's freshness are independent of tile age. |
| `crowded-fixture` | 2,048 one-byte files and a 16,384-byte file at each of two levels, 1:1 and 1:2 width-to-height cells plus missing cell metrics | Both levels provide labeled or aggregated access to the small paths. Group membership is contiguous in sibling order, without duplicate weight. Groups reconcile to the selected metric. The missing-metrics view uses the 1:2 fallback.                      |
| `empty-fixture`   | Native empty root or injected empty snapshot                                                                                   | The injected snapshot has zero descendant bytes, complete coverage and no scan issue. The view still identifies the root.                                                                                                                                     |

Use these named output variants with the compatible inputs above when connecting adapters. The foundation contract checks run against native filesystem metadata, the injected provider, and `TerminalFrame`. Production visual checks use the owners below.

| Variant              | Fixed configuration and observable checks                                                                                                                                                                                                                                                                                   | Adapter                                                                                                                                                    |
| -------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ascii-plain`        | Mixed, 80×24, dark, ASCII, color disabled and redirected. Legend and fill agree on `# : . ?`. Same-age middle tiles stay distinct. Output uses ASCII and only line endings as control bytes, with no terminal query.                                                                                                        | [#13](https://github.com/zfogg/zdirstat/issues/13), [#27](https://github.com/zfogg/zdirstat/issues/27)                                                     |
| `utf8-resize`        | Mixed and crowded at 120×40, 80×24, 40×12 and 12×4, UTF-8, color disabled. Legend matches `▓▒░·`. Wide and combining labels fit complete graphemes. Hostile controls display safely. Selection survives resize by identity and picks the displayed cells. A summary preserves the active path when the full map cannot fit. | [#13](https://github.com/zfogg/zdirstat/issues/13), [#22](https://github.com/zfogg/zdirstat/issues/22), [#24](https://github.com/zfogg/zdirstat/issues/24) |
| `theme-capabilities` | Nested seed, 120×40, dark truecolor, light ANSI and monochrome, with each glyph ramp. Test semantic roles, visible boundaries and selection, and the same ramp after a theme switch.                                                                                                                                        | [#15](https://github.com/zfogg/zdirstat/issues/15)                                                                                                         |
| `png-themes`         | Nested seed and mixed, 1600×1000, both themes, the pinned deterministic font supplied by the PNG adapter. Decode and check dimensions, tile containment and area bounds, hatch vs. label space, legend and metadata. An invalid destination reports an error.                                                               | [#17](https://github.com/zfogg/zdirstat/issues/17), [#27](https://github.com/zfogg/zdirstat/issues/27)                                                     |
| `navigation-resize`  | Crowded, 80×24 → 40×12 → 80×24. Select/open a group and return, zoom and pan by keyboard, click, wheel around the pointer, drag and use breadcrumbs. Check active path, label fit and current hit targets after redraw. A modal or text field owns input while focused.                                                     | [#24](https://github.com/zfogg/zdirstat/issues/24), [#26](https://github.com/zfogg/zdirstat/issues/26)                                                     |

Update the fixture input and its named expectations together for intentional changes. Keep dimensions, clock, theme, color capability and font fixed during review. Compare exact totals, bands, cell boundaries and sampled decoded pixels or framebuffer regions before updating expected results. Keep adapter-specific snapshots and tolerances with their tests. [#27](https://github.com/zfogg/zdirstat/issues/27) uses the fixtures for combined scan-to-stdout/TUI/PNG acceptance and records the first [#18](https://github.com/zfogg/zdirstat/issues/18) baseline and [#22](https://github.com/zfogg/zdirstat/issues/22) terminal results.

### Production adapter assertions

The [adapter tests](../tests/adapters/acceptance.rs) call the production library modules using the same mixed fixture for terminal text, palette, PNG and TUI. The `adjacent` directory supplies two middle-age sibling groups with independently visible borders. Use the crowded fixture for geometry and group-navigation stress. The test-only TUI bridge forwards `FrameRequest` to the production treemap, paint and pick functions and drives `MapApp` with Ratatui's `TestBackend`.

| Assertions                                                                                                                      | Required adapter PRs                                                                                                                                                                            |
| ------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Native scan clock, apparent bytes, alias identity, empty scan and recorded sparse allocation                                    | [#3](https://github.com/zfogg/zdirstat/issues/3). The native allocation assertion runs when the fixture detected sparse support. The test logs logical and allocated counts with `--nocapture`. |
| Exact age cases and deletion, selected metric and totals, plain ASCII, safe UTF-8 clipping, 1:1, 1:2 and missing-metrics layout | [#13](https://github.com/zfogg/zdirstat/issues/13)                                                                                                                                              |
| Truecolor and ANSI token output and monochrome across both glyph ramps                                                          | [#13](https://github.com/zfogg/zdirstat/issues/13) and [#15](https://github.com/zfogg/zdirstat/issues/15)                                                                                       |
| Decoded PNG themes, geometry, hatches, labels, metadata and invalid output                                                      | [#13](https://github.com/zfogg/zdirstat/issues/13), [#15](https://github.com/zfogg/zdirstat/issues/15) and [#17](https://github.com/zfogg/zdirstat/issues/17)                                   |
| Resized framebuffer and input, exact paint/pick, group member access, directory navigation and help focus                       | [#13](https://github.com/zfogg/zdirstat/issues/13) and [#24](https://github.com/zfogg/zdirstat/issues/24)                                                                                       |

Cargo runs `tests/adapter_acceptance.rs` in the existing locked workspace CI matrix once the adapter PRs are present together. Use `cargo test --locked --test adapter_acceptance -- --nocapture` for a focused run. Before all adapters merge, run it in a temporary checkout composed from the adapter PRs and their corresponding dependencies.

The library test checks control-free rendered text. [#27](https://github.com/zfogg/zdirstat/issues/27) verifies redirected executable I/O and plain output files, including the absence of terminal queries. Actual terminal display goes through [#22](https://github.com/zfogg/zdirstat/issues/22), and text-field input ownership follows [#26](https://github.com/zfogg/zdirstat/issues/26).
