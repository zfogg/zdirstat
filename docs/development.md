# Development

Install GNU Make, Git, rustup, dprint, and sccache. Run `make setup` from the checkout root to install or update stable Rust with rustfmt and Clippy and nightly Rust for the test and benchmark runners. Setup also initializes submodules recursively at depth 1 and installs the pinned dprint hook. [The rustup toolchain file](../rust-toolchain.toml) selects stable Rust for the checkout. The workspace uses edition 2024 and has one package, with the `zdirstat` library and binary.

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

`make lint` runs Clippy on all workspace targets and treats warnings as errors. GitHub Actions runs Cargo fmt, Clippy, and tests on Linux, macOS, and Windows. Run `cargo run -- render --help` or `cargo run -- tui --help` for the staged local commands. Both require `--scan PATH` and share a snapshot provider. The binary reports an error until [#27](https://github.com/zfogg/zdirstat/issues/27) wires production scanning and output.

## Test suites

- `make test` runs the default Cargo suite, including doctests.
- `make test-extensive` runs only ignored tests in an `extensive` module. Add `#[ignore = "extensive"]` to each `#[test]` in that suite.
- `make benchmark` runs native `#[bench]` functions with Cargo's optimized bench profile. Add benchmarks under `benches/` and register each target with `required-features = ["benchmarks"]` in `Cargo.toml` to keep it out of default builds and tests. [Cargo bench](https://doc.rust-lang.org/cargo/commands/cargo-bench.html)

The Make runners use nightly libtest for `--shuffle`, request pretty output, and set the worker count to the larger of 4 and one fewer than the available logical CPUs. Override it with `TEST_THREADS=N`. Regular `cargo test` and CI use stable Rust and skip both opt-in suites. [Rust test options](https://doc.rust-lang.org/rustc/tests/index.html)

## Compiler cache

Install sccache on PATH. [Cargo's repository config](../.cargo/config.toml) uses it as the rustc wrapper and disables incremental compilation so debug library builds are cacheable. Cargo uses the existing sccache configuration and cache. CI sets `RUSTC_WRAPPER` to an empty value to use rustc directly. For a local one-off without sccache, use `RUSTC_WRAPPER= cargo build --locked` in POSIX shells or `$env:RUSTC_WRAPPER = ''; cargo build --locked` in PowerShell 7.5 or later.

To verify caching, run `cargo build --locked --workspace --target-dir PATH` twice from this checkout, using two different empty target directories. Keep the same toolchain, profile, and build options and set `CARGO_INCREMENTAL=0` if the environment overrides the repository config. Run `sccache --show-stats` immediately before and after the second build and compare the Rust hit count. The `zdirstat` library can hit the cache. Linking the executable runs on each clean build. [sccache Rust behavior](https://github.com/mozilla/sccache/blob/main/docs/Rust.md)

## Staged formatting

`make setup` calls the pinned submodule's `scripts/install.ps1` on Windows and `scripts/install.sh` on POSIX. The installer uses the checkout's effective Git hooks directory. If it reports a conflict, retain the existing hook and follow the installer diagnostic for chaining. The shared hook formats the staged snapshot and keeps unstaged edits separate. Stage your files, then run `git commit` without path arguments.

Run `make format` for repository-wide formatting, `dprint file-paths` to see its coverage, and `make format-check` to verify it. Pinned plugins cover Rust via `rustfmt --edition 2024`, TOML, YAML, Markdown, Python, JSON, and `.gitmodules`. Cargo fmt independently checks Rust. The hook submodule, lockfile, generated images, and build output are excluded. [dprint configuration](https://dprint.dev/config/), [Exec rustfmt setup](https://github.com/dprint/dprint-plugin-exec#example---rustfmt)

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
