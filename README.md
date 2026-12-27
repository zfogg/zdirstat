# zdirstat

Your disk is full again. Is it a pile of old builds, a Docker volume everyone forgot about, or one enormous file you downloaded six months ago? By the time you've opened a few directories and run `du` in each one, you've already done a lot of work just to figure out where to look.

zdirstat is a planned Rust disk usage explorer for people who spend their time in a terminal. Think WinDirStat's size map over SSH, with fast search, a live index, and a shortlist of things you might actually want to remove. Raspberry Pi 5, BeaglePlay, and macOS are the first real machines it needs to feel good on. Windows is part of the cross-platform test plan.

**Project status.** The disk map works with a direct scan or a committed snapshot from the foreground server. The CLI supports indexed search and reviewed local and Docker cleanup. See the [development guide](docs/development.md) for checks and fixture handoffs.

## See where your space went

Open a directory or volume and get a map of where the bytes are. Bigger rectangles represent bigger items. Color helps you follow groups of paths, and graduated Unicode shading shows roughly how recently items were modified. Select a rectangle to see its path, size, and file and directory counts. Zoom into a crowded area, pan around it, then back out with your place in the tree intact.

Search by name or path and narrow the results by size, age, or cleanup category. The text interface and the map should lead to the same items. If you only want the answer in a shell, stdout can show you a ranked list or a terminal-sized map without opening a full-screen view.

Build with `cargo build --locked --release` or install from the checkout with `cargo install --locked --path .`. These commands scan the directory directly and need no daemon.

```sh
zdirstat
zdirstat --json .
zdirstat tree . --display-depth 4
zdirstat tree . --summarize --display-depth 3
zdirstat . --ascii --output-file map.txt
zdirstat . --colorscheme light --output-file map.png
zdirstat . --metric apparent --format png --width 1200 --height 800 --output-file map
zdirstat --tui ~/src
zdirstat --tui backup.tar.gz
```

Omit the path or pass `.` to scan the working directory. Literal `~` and `~/...` resolve to your home, including `~\...` on Windows. Quote paths with spaces and put `--` before a path that starts with a dash. An explicitly requested directory link opens its target. A filesystem root or volume root requires an already elevated process. On Windows, denied reads are retried using the effective token's backup privilege when available. A Windows volume-root scan continues past remaining inaccessible paths and marks its coverage and byte totals as partial or unknown; check the reported issues for the paths. Other foreground directory scans fail on a permission denial. Directory junctions and other directory reparse points are shown but not traversed, and scans do not cross into another filesystem. Filesystem metadata, snapshots, and data that the filesystem does not expose as ordinary files are not included in the map.

`--scan-method mft` is the local foreground default on Windows and prefers a read-only NTFS master file table scan; it can also be selected for an NTFS mount on Unix. `--scan-method walk` is the default on Unix and uses the Dust-based filesystem traversal, including progressive TUI updates. Raw volume access requires elevation on Windows or permission to read the backing device on Unix. When the volume cannot be opened, zdirstat uses ordinary traversal. Sparse and compressed stream allocation is derived from validated MFT runlists when complete; incomplete allocation evidence remains unknown. MFT-derived directory sizes remain unknown unless they are separately measured natively. Windows resident data has a conservative 8-byte-aligned lower bound. Reparse-backed file sizes remain unknown when raw records cannot establish their logical contents.

Interactive scans show files sized over files found so far; the number found can grow until discovery finishes. [Scanner design and performance](docs/scan-performance.md)

Open ZIP, TAR, and gzip TAR directly by passing the archive filename. The archive map shows uncompressed member sizes and leaves the container unchanged. [Archive formats and limits](docs/archive-input.md)

The default output is UTF-8 on stdout. Pass mutually exclusive `--text` or `--json` to select text or structured JSON output on stdout across `zdirstat`, `zdirstat tree`, `zdirstat --volumes`, `zdirstat --view`, `zdirstat cleanup`, and `zdirstat config`. Pass mutually exclusive `--utf8` or `--ascii` (or `--glyphs auto|utf8|ascii`) to choose UTF-8 or pure ASCII characters across CLI output and `--tui`. A `.txt` export uses the selected glyphs and emits plain text. A `.png` export defaults to 1600 × 1000 pixels. Use `--format text|png` to select a format explicitly. An extensionless file defaults to text, and a filename with an extension must use `.txt` or `.png` and agree with any explicit format. `--output` is an alias for `--output-file`. `--color=auto|always|never` works across all commands and `--tui`; auto color respects `NO_COLOR` and leaves redirects plain. Choose `--color=never` for monochrome or `--colorscheme light|dark` for an explicit palette. All presentation, scan, TUI, and `tree` flags also support `ZDIRSTAT_*` environment variables and `config.toml` / `.zdirstat.toml` settings. [Configuration commands, scopes, and defaults](docs/config.md)

Area defaults to allocated bytes, with a labeled switch to apparent bytes if allocation is unavailable across the root. Scan coverage and observation time appear with the map. In the TUI, arrows select, Enter opens, Backspace returns, `+`/`-` zoom, Shift+Arrow pans, and `q` exits. Use `--no-mouse` for a keyboard-only session. [Map controls](docs/map-tui.md)

Run `zdirstat tree [PATH]` for a size-sorted directory tree on stdout (defaulting to `--depth infinity` so sizes and hard-link totals account for the entire subtree, `--display-depth 4` for rendered depth, `--sort size-asc` so the largest items appear at the bottom of the terminal, and `--summarize=false` showing all entries on every displayed level with purple direct child counts in parentheses for directories; pass `--depth N` with `N > 0` to cap local filesystem recursion, `--display-depth N|infinity` to change rendered depth, or `--summarize=true` to summarize to the largest entries with `… N more` rows). Choose `--metric allocated|apparent` to switch byte sizing, `--sort size|size-asc|name|modified|modified-asc|created|created-asc` to change ordering, `--json` for structured JSON output, and `--no-bars` to omit proportional size bars. It supports local walks, archives, and NTFS MFT scans via `--scan-method auto|walk|mft`, as well as `--indexed`, `--index-file PATH`, `--server HOST`, and `--endpoint URL` for local or remote indexed queries.

With `--glyphs auto|utf8|ascii` (default `auto`), `zdirstat tree` detects UTF-8 terminal support automatically to render box-drawing tree connectors, proportional size bars, and file icons, falling back to pure ASCII when UTF-8 is not supported or `--glyphs ascii` is requested. File icons are resolved from special directories, exact filenames, extensions, MIME types, and bounded local file probing for unknown regular files during local scans. Use `--icons auto|nerd|emoji|ascii|always|never` (default `auto`) to select the icon style: `nerd` enables `eza`-style Nerd Font v3 per-language, exact-filename, and special-directory icons with theme-aware foreground colors, `emoji` uses standard single-codepoint UTF-8 emojis, `ascii` uses pure-ASCII tags such as `[D]` and `[C]`, `always` also emits ASCII tags in ASCII mode (while `auto` omits icons in ASCII mode), and `never` hides icons. In `zdirstat tree` (`--icons auto`/`always`) and the interactive TUI tree view, `ZDIRSTAT_ICONS` (`nerd`, `emoji`, `ascii`, `never`) selects the style explicitly (`never` hides icons under `--icons auto` and disables Nerd Font auto-detection; the TUI file-types view uses Nerd Font icons in `nerd` mode and compact `[F]`/`[C]` tags otherwise). When `ZDIRSTAT_ICONS` is unset, interactive TTYs enable Nerd Font icons when `EZA_ICONS_AUTO` or `NERD_FONT` is set to a truthy value (and disable them when set to `0`, `false`, `no`, `off`, or `never`) or on terminals that bundle Nerd Font symbols natively (such as WezTerm and Ghostty), falling back cleanly to UTF-8 emojis on generic UTF-8 terminals and pure ASCII on non-UTF-8 terminals.

## Find something worth cleaning up

The biggest directory is often the one you need to keep. zdirstat should also surface things worth a closer look, such as old temporary files, caches, build directories, large standalone files, and Docker objects. Each suggestion should tell you what matched and how much space you might get back.

If a build directory can be removed as a unit, show it once. If an ordinary project directory contains a mix of build output and source files, show the matching items inside it. Inspect the evidence and flag what you want to delete. Review the selection before anything is removed.

Run `zdirstat cleanup --candidates PATH` for a read-only filesystem report. Use `--expand-candidates` to inspect grouped paths or repeat `--flag-candidate PATH` for a combined reclaim estimate. [Rules, thresholds and index access](docs/filesystem-candidates.md)

Run `zdirstat --volumes` for mounted filesystem usage and read-only backing image inspection. Add `--tui` for the interactive view or `--disk-image PATH` for a specific backing file. The volume report shows guest free space, virtual capacity, host allocation, and available compaction evidence separately. [Volume inspection and provider support](docs/volumes.md)

Use `zdirstat --tui --read-only PATH` to prevent cleanup deletions in the interactive session. The TUI warns before reviewing paths that overlap operating system or package-managed directories, including Homebrew locations.

Use `zdirstat cleanup --root PATH --path ENTRY` to preview a flagged filesystem path or repeat `--path` for a selection. Add `--execute` to review and confirm the same plan. The default sends eligible paths to OS Trash or the Windows Recycle Bin. `--permanent` requires a separate confirmation phrase. Use `zdirstat cleanup --docker-list` for exact Docker selectors and pass `--docker-object KIND:ID` to review one. [Cleanup review and execution](docs/cleanup.md)

## Open it while the disk is busy

Run `zdirstat --view search --query TEXT` to search a committed index, `--view locate`
for whole names or paths, or `--view list` for a filtered report. Add `--tui` to open a
hit in the map, or use `--results json` or `--results paths0` for scripts. For a local
database, pass `--index-file DB`. [Indexed search and filters](docs/indexed-search.md)

Install the managed service with `zdirstat service install`, or run `zdirstat server --index --root ~/src` in a terminal. Use `service start`, `stop`, `restart`, or `uninstall` to manage it, and `--user` for user scope. `zdirstat index --root ~/src` runs the indexer separately; `zdirstat server` can serve its committed database. A normal scan quickly checks the configured API and uses its index when the service covers the requested path; otherwise it scans in process. `--indexed` uses that service and requests catch-up, or reads an existing local index when no covering service is available. If MFT mode is selected and the default database has no matching scope, it reads an accessible NTFS MFT directly; unavailable raw access is reported rather than triggering a walk. Use `--indexed=false` to force an in-process scan. `--index-file PATH` selects the local database and scans it; combine it with `--indexed` to read that database without a refresh. Use `--server HOST` to select a service explicitly and request catch-up. [Managed service setup](docs/service.md) · [Foreground server and API](docs/api.md)

The daemon processes watcher changes in batches. The API streams committed revisions over WebSocket and supports replay after reconnect. Database writes and stream publication each have a ceiling of 60 batches per second. Live application of incoming revisions to the open TUI is tracked in [#14](https://github.com/zfogg/zdirstat/issues/14).

## A terminal interface you can leave open

The map, list, help, and status messages share a visual style. Bright accents mark things like your current selection or a warning. Labels and texture carry meaning when colors are unavailable. The terminal's background picks the light or dark palette when it can be detected, with a dark fallback and an explicit `--colorscheme light|dark` override.

Manage settings with `zdirstat config` or press **F2** in the TUI to open Config. Use `zdirstat config create vimBindings --value true` to add a local Vim preference, or run `zdirstat --tui --vim-bindings` to enable it for one session. Press **?** for the active shortcuts. [Configuration commands, scopes, and defaults](docs/config.md)

The performance target is the experience of using `dust` or `rg`. Measure a cold scan and an indexed reopen separately. Check that live updates still feel responsive when a lot of little files change, and that the service can keep up without monopolizing a small ARM machine. Size accounting should tell you when apparent file size and bytes allocated on disk differ, because that matters when you're trying to free space.

## Inspect telemetry locally

zdirstat emits OpenTelemetry logs, metrics, and traces for CLI commands, TUI sessions, and the server and daemon. Start the project's dedicated Spaniel collector with `docker compose up -d --wait` to see all three signals locally. Configure another collector with the standard `OTEL_EXPORTER_OTLP_*` environment variables, or set `OTEL_SDK_DISABLED=true` to disable telemetry.

[Spaniel setup and dashboards](docs/telemetry-spaniel.md) · [Instruments and dimensions](docs/telemetry-metrics.md)

## Get involved

The [issues](https://github.com/zfogg/zdirstat/issues) lay out the work from filesystem accounting through rendering and cleanup. Real test cases are especially welcome. A sparse file, a build tree with hundreds of thousands of entries, a Docker setup with shared layers, or an SSH terminal with an unusual color configuration can each expose a different problem. When reporting a case, include the OS, filesystem or terminal where relevant, and what you expected to see. A small reproduction is usually enough.
