# zdirstat

Your disk is full again. Is it a pile of old builds, a Docker volume everyone forgot about, or one enormous file you downloaded six months ago? By the time you've opened a few directories and run `du` in each one, you've already done a lot of work just to figure out where to look.

zdirstat is a planned Rust disk usage explorer for people who spend their time in a terminal. Think WinDirStat's size map over SSH, with fast search, a live index, and a shortlist of things you might actually want to remove. Raspberry Pi 5, BeaglePlay, and macOS are the first real machines it needs to feel good on. Windows is part of the cross-platform test plan.

**Project status.** The Rust workspace and local-scan command boundaries are available. The commands report that scanning and map output are staged until [M1 integration](https://github.com/zfogg/zdirstat/issues/27). The features below describe the intended workflow. See the [development guide](docs/development.md) for checks and fixture handoffs.

## See where your space went

Open a directory or volume and get a map of where the bytes are. Bigger rectangles represent bigger items. Color helps you follow groups of paths, and graduated Unicode shading shows roughly how recently items were modified. Select a rectangle to see its path, size, and file and directory counts. Zoom into a crowded area, pan around it, then back out with your place in the tree intact.

Search by name or path and narrow the results by size, age, or cleanup category. The text interface and the map should lead to the same items. If you only want the answer in a shell, stdout can show you a ranked list or a terminal-sized map without opening a full-screen view.

The default display is terminal text. UTF-8 gives the map more texture. An ASCII mode keeps it readable in basic terminals, logs, and remote sessions. Run `zdirstat render` for stdout, use `zdirstat render --output-file PATH` to write text or an image to a file, or select Kitty output to draw an image directly in a compatible terminal.

## Find something worth cleaning up

The biggest directory is often the one you need to keep. zdirstat should also surface things worth a closer look, such as old temporary files, caches, build directories, large standalone files, and Docker objects. Each suggestion should tell you what matched and how much space you might get back.

If a build directory can be removed as a unit, show it once. If an ordinary project directory contains a mix of build output and source files, show the matching items inside it. Inspect the evidence and flag what you want to delete. Review the selection before anything is removed.

Some space problems belong in a different list. A volume or disk image can have a large footprint on the host even after you delete files inside it. The volume view should show the figures it can verify and surface candidates for compaction. Docker images, containers, and volumes should have enough context to tell whether a running or stopped container still needs them.

## Open it while the disk is busy

The first scan builds the index. After that, a throttled background service keeps it up to date. Opening the TUI or requesting a stdout report should show the existing data quickly and ask the service to catch up on changed paths and areas it hasn't checked recently. You'll be able to see when the data was refreshed and whether a scan is still in progress.

Watch a tree change as a build runs or a cleanup frees space. The daemon will commit changes in batches and stream them over a local WebSocket. The TUI should feel immediate while updates are coming in, with a ceiling of 60 updates per second for database writes and the live feed.

## A terminal interface you can leave open

The map, list, help, and status messages share a visual style. Bright accents mark things like your current selection or a warning. Labels and texture carry meaning when colors are unavailable. The terminal's background picks the light or dark palette when it can be detected, with a dark fallback and an explicit `--colorscheme light|dark` override.

The planned personal TOML path is `~/.config/zdirstat/config.toml` where that layout applies. Manage settings with `zdirstat config` or the TUI's Config view. Set `vimBindings = true` in your TOML or run `zdirstat tui --vim-bindings` to use Vim bindings. Press `?` in the TUI to see the active shortcuts.

The performance target is the experience of using `dust` or `rg`. Measure a cold scan and an indexed reopen separately. Check that live updates still feel responsive when a lot of little files change, and that the service can keep up without monopolizing a small ARM machine. Size accounting should tell you when apparent file size and bytes allocated on disk differ, because that matters when you're trying to free space.

## Get involved

The [issues](https://github.com/zfogg/zdirstat/issues) lay out the work from filesystem accounting through rendering and cleanup. Real test cases are especially welcome. A sparse file, a build tree with hundreds of thousands of entries, a Docker setup with shared layers, or an SSH terminal with an unusual color configuration can each expose a different problem. When reporting a case, include the OS, filesystem or terminal where relevant, and what you expected to see. A small reproduction is usually enough.
