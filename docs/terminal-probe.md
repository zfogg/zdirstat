# Terminal backend probe

Use Ratatui 0.30.2 with Crossterm 0.29.0 for the M1 map. Ratatui supplies the cell buffer, diff and stock text widgets. The map uses the production quantized cells for drawing and picking. The application owns focus, help/details isolation, resize, and the redraw policy. The shared semantic palette supplies Ratatui styles and CLI anstyle values. Cargo locks Ratatui Core and the Crossterm adapter to 0.1.2.

The [tui_widgets](../tests/tui_widgets.rs) TestBackend test checks the production palette, tile symbols, selection, details and legend at 120×40, then keeps the selection and reflows details at 40×12. [Adapter acceptance](../tests/adapters/navigation.rs) compares the crowded map's drawn cells and hit targets through zoom, pan and resize, and checks opening an unlabeled group with only arrows and Enter in the split.

## Reproduce

Build the standalone example from the repository root with `cargo build --locked --example terminal_probe --release`. Use `target/release/examples/terminal_probe` on Unix and add `.exe` on Windows.

- Run `map --crowded`. Resize from 120×40 through 80×24 and 40×12. Use arrows and Enter to open a group or directory, Backspace to return, and Tab to reach entries. Use `+`, Shift+Arrow, and `-`, then repeat with click, wheel and drag. Open help with `?`, check that pan/zoom keys stay out of the map, and close it with Escape. Repeat with `--keyboard` for the keyboard-only path.
- Use `--light --ascii` or `--mono` to check the same fixture with independent appearance options. Without `--crowded` the example uses the shared mixed fixture. On Unix, paste a string containing `q+?` and check that it does not control the read-only map. Run separate sessions for `q` and Ctrl+C and check that the original screen, cursor and normal shell input return.
- Run `fault` and press `+` after the initial map. The second layout request returns an injected error through the production terminal lifecycle. Check that the error is visible after restoration and the shell accepts and echoes input.
- Run `input` and try keys, paste, resize, click, wheel and drag. It prints the tagged, escaped Crossterm events after Ctrl+C or a ten-second deadline. `osc` adds one OSC 11 query for the isolated input experiment.
- Run `bench --crowded` at a fixed size. Press Enter at the prompt, then alternate `+` and `-` during the burst. The probe requires a zoom change during the burst and a frame that accounts for the event. Repeat at 120×40, 80×24 and 40×12.

Replay both experiments with Python 3.11 or newer on Unix. The replay program allocates a TTY, optionally around an SSH client, and supplies the terminal bytes to that TTY. The timing replay requires all eight zoom keys to reach a drawn frame. The Rust process continues to use one Crossterm reader.

The replay deadline also covers process exit. On failure the runner gives the PTY child 250 ms after SIGTERM, then sends SIGKILL and bounds the final reap. A test child closed its terminal descriptors, ignored SIGTERM, and stayed alive. With a one-second test deadline, the runner force-stopped and reaped it in 1.27 seconds on the Pi and 1.48 seconds on macOS.

```sh
python3 examples/terminal_probe/replay.py osc 80 24 target/release/examples/terminal_probe osc
python3 examples/terminal_probe/replay.py bench 120 40 target/release/examples/terminal_probe bench --crowded
python3 examples/terminal_probe/replay.py bench 40 12 ssh -tt benchmark-host /path/to/terminal_probe bench --crowded
```

## Production binary replay

With the [#27 positional CLI](https://github.com/zfogg/zdirstat/issues/27), start the read-only map on an explicit fixture path or run from the fixture directory and omit the path. Use a build of `zdirstat` on PATH or invoke the executable by its absolute path when changing directories.

```sh
zdirstat --tui "/path/to/fixture"
cd "/path/to/fixture"
zdirstat --tui
```

Use the same resize, navigation and exit checks as for the standalone map. The terminal matrix and the timing samples below were captured with the standalone example and its shared fixtures. The injected layout error is reproduced with the standalone `fault` command.

Windows ConPTY replay with the production binary at [#38 head `59338f5`](https://github.com/zfogg/zdirstat/commit/59338f5345fc466672d77f620f4b3a479fd1da0e) opened the same real fixture using `--tui PATH`, `PATH --tui`, `--tui` from the fixture directory, `--tui .`, and `--tui` with a relative path containing spaces. Each showed the expected root and file, redrew after resize, and exited with status 0 while restoring the alternate screen. The runs used both `q` and Ctrl+C.

An earlier Windows ConPTY check used `zdirstat tui --scan PATH` at [#38 head `196140c`](https://github.com/zfogg/zdirstat/commit/196140cdec81adbb79a322b5ae861cd9d9f6560e). It opened a real path containing spaces and exited cleanly. That build rejected the new flag form.

## Terminal results

The Windows ConPTY driver sent key sequences, SGR mouse reports and resize requests. The remote tests used the same driver over OpenSSH_for_Windows 9.8p1 and a forced PTY. tmux used an isolated server with its status line off for matching pane dimensions. The tmux pane transcript preserves early diagnostic lines that scroll off the client view.

| Host and terminal path                                                       | Observed behavior                                                                                                                                                                                                                                                                                                                                                                                                       |
| ---------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Windows 10.0.26300, native ConPTY                                            | Production alternate-screen startup, resize to 40×12, arrow and zoom/pan input, keyboard-only workflow, SGR wheel and drag. Win32 reported press and release, and delivered the injected paste payload as separate key events. Pixel size is unsupported by Crossterm on Windows. Console input/output modes before and after both regular exits and the injected layout error matched (503/7).                         |
| Windows Terminal 1.25.3131.0                                                 | A dedicated native probe window started with `WT_SESSION` set. In-band resize requests produced Crossterm resize events at 40×12, 48×12, 80×24 and 120×40. The settled size after the 40×12 request was 48×12. The input trace included mouse motion and a left click. Resize also triggered the standalone renderer fault, which printed the injected error, exited with status 1 and restored console modes to 503/7. |
| macOS 26.7.2, Intel, OpenSSH 10.5p1                                          | Production startup, resize, keyboard-only navigation, wheel/drag, paste containing action keys, normal quit, Ctrl+C, and injected error exit. `stty -g` matched before and after each exit.                                                                                                                                                                                                                             |
| Apple Terminal 2.15 (build 470.2)                                            | A dedicated window resized from 80×24 to 40×12 and back. Its reported pixels changed from 560×336 to 280×168 and back. A PTY recorder mirrored the actual outer dimensions and captured both resize events. In a separate direct run, the 40×12 resize triggered the standalone renderer fault, which exited with status 1 and restored the original terminal modes. A real OSC 11 response appeared as key events.     |
| Raspberry Pi 5, Arch Linux AArch64 6.18.66-1-rpi, OpenSSH 10.6p2, direct SSH | Startup, resize, keyboard-only navigation, SGR wheel/drag and tagged paste reached Crossterm. Paste in the map left it running. `q` and Ctrl+C exited successfully. The injected error exited with status 1 and the original terminal flags in all three cases.                                                                                                                                                         |
| Same Pi, tmux 3.8 over SSH                                                   | Pane transcript confirmed `Resize(40, 12)`, Shift+Right, scroll, drag and exact bracketed paste. The map started and exited via `q` and Ctrl+C, and restored the shell after an injected layout failure. The keyboard-only path passed.                                                                                                                                                                                 |

The native resize runs sent the terminal window-operation sequence `CSI 8 ; rows ; columns t` to the dedicated windows. They did not change emulator preferences. The resize-triggered fault runs exercised the same production terminal cleanup as the keyboard-triggered fault.

Native GUI clipboard paste, wheel/drag and Ctrl+C remain outstanding on Windows Terminal and Apple Terminal. The Windows Computer Use integration prohibits driving terminal apps through GUI automation. On the Mac, Terminal Apple Events returned `-1743` (not authorized), and both Accessibility trust and Core Graphics event-posting preflight returned false. The PTY and SSH rows above cover the underlying key, paste and mouse event paths where supported.

The SSH client supplied pixel reports, but they were not consistently proportional to the resized client viewport. The tmux pane reported values such as 1,920×1,280 at 120×40. These describe the PTY report, with no guarantee of physical window dimensions. A local Unix PTY with zero pixels and Windows ConPTY both use the 1:2 fallback. TestBackend covers the same render and hit-target path without pixel or mouse events.

## Timing handoff for #18

One release-mode sample per row uses the crowded 4,098-file fixture, dark truecolor, UTF-8, 240 synthetic revisions every 2 ms, and eight zoom keystrokes about 55 ms apart. Revision `n` adds `1024 + n` bytes to a measured fixture file and its ancestor rollups. Each draw batch freezes a new snapshot and gives it to the production map adapter, with the benchmark's zoom restored around the root center. Draw starts are capped at one per 33 ms.

The benchmark checks the production root-details cells against an independent sum at every successful draw, including the final change from 36,864 to 311,544 bytes. All rows applied and presented all 240 revisions, measured all eight zoom inputs, and emitted zero frames in the 200 ms idle window. An additional 40×12 Windows ConPTY run under concurrent activity recorded only five zoom changes and was excluded from the complete-input samples. Live snapshot application and reconnect/backpressure belong to #14.

Input time starts when Crossterm delivers the key in the application and ends after the frame writer flushes. Draw time starts before snapshot materialization on revision frames and includes application view preparation, layout, paint, buffer diff, write and flush. Byte counts are at the application writer before SSH or tmux encodes or redraws the output. First-frame bytes are separate from the later p50/p95 figures. These samples exclude scan time, system CPU counters, transport latency before input delivery, emulator painting after flush and network bytes. Small sample p95 values are descriptive.

| Runtime path         | Cells  | Revision frames / largest batch | Input p50 / p95 ms | Draw p50 / p95 ms | Bytes p50 / p95 | First frame bytes |
| -------------------- | ------ | ------------------------------: | -----------------: | ----------------: | --------------: | ----------------: |
| Windows ConPTY       | 120×40 |                         13 / 27 |        21.1 / 41.4 |       4.47 / 5.37 |   1,559 / 3,514 |            11,234 |
| Windows ConPTY       | 80×24  |                         13 / 22 |        27.4 / 48.8 |       7.27 / 9.63 |     593 / 1,328 |             4,034 |
| Windows ConPTY       | 40×12  |                         12 / 23 |        36.2 / 49.2 |       6.49 / 8.24 |       136 / 261 |               846 |
| macOS over SSH       | 120×40 |                         14 / 25 |        17.1 / 52.4 |      9.34 / 25.39 |   3,032 / 5,427 |            15,386 |
| macOS over SSH       | 80×24  |                         14 / 23 |        27.3 / 53.9 |      8.53 / 25.53 |     580 / 2,452 |             6,330 |
| macOS over SSH       | 40×12  |                         14 / 24 |        27.8 / 48.6 |      9.53 / 23.37 |       332 / 455 |             1,228 |
| Pi 5 over SSH        | 120×40 |                         15 / 17 |        30.4 / 40.3 |      9.46 / 12.26 |   3,168 / 5,427 |            15,386 |
| Pi 5 over SSH        | 80×24  |                         15 / 19 |        29.8 / 43.6 |     12.62 / 16.02 |     570 / 2,312 |             6,330 |
| Pi 5 over SSH        | 40×12  |                         15 / 19 |        27.3 / 58.8 |     22.23 / 38.52 |       332 / 455 |             1,228 |
| Pi 5 over SSH + tmux | 120×40 |                         14 / 28 |        31.4 / 67.7 |     23.09 / 56.72 |   1,901 / 5,521 |            15,386 |
| Pi 5 over SSH + tmux | 80×24  |                         14 / 22 |        31.1 / 54.4 |     24.83 / 43.66 |     979 / 2,312 |             6,330 |
| Pi 5 over SSH + tmux | 40×12  |                         15 / 17 |        30.5 / 42.9 |     11.99 / 19.47 |       333 / 466 |             1,228 |

Keep this workload for terminal-to-terminal comparisons in [#18](https://github.com/zfogg/zdirstat/issues/18). Measure cold scan and scan-to-first-map separately with the actual scanner and record filesystem/cache state there. The synthetic fixture supplies no storage workload.

## Theme and inline graphics

At the revision measured here, the production map used explicit light/dark themes and sent zero background queries. See [terminal appearance](terminal-appearance.md) for the subsequent implementation and fallback matrix. On Unix, Crossterm's event source feeds its private input parser, which handles ESC followed by `]` as an Alt-modified character. The rest becomes ordinary key events. The public `poll` / `read` route has no raw reply to recover. The Windows event source reads console input records and also exposes no OSC reply event. [Crossterm 0.29.0 parser](https://github.com/crossterm-rs/crossterm/blob/36d95b26a26e64b0f8c12edfe11f410a6d56a812/src/event/sys/unix/parse.rs)

The checked-in replay sent `K`, one bracketed `q+?` paste, a fragmented OSC reply and `Z`, about 55 ms apart. On the Pi PTY and macOS PTY the surrounding keys and exact paste arrived in order and the raw reply was never echoed. The event list nevertheless contained Alt+right bracket, the digits and color text as character events, and Alt+backslash. This fails safe demultiplexing because application shortcuts could see reply bytes. In the tmux run keys and paste reached the app, while the synthetic OSC reply did not surface through the pane's event reader. Apple Terminal itself returned an OSC reply in the native input probe, which likewise appeared as keys.

Termwiz 0.23.3 has a raw escape parser that recognizes dynamic colors. Its normal input parser sends supported CSI mouse actions to callbacks, then falls through to key-map handling for other input. The public `InputEvent` has no OSC variant. That makes its lower-level parser a candidate building block for a future single-reader implementation. [Termwiz input parser](https://docs.rs/termwiz/0.23.3/src/termwiz/input.rs.html) [OSC types](https://docs.rs/termwiz/0.23.3/termwiz/escape/osc/enum.OperatingSystemCommand.html)

For [#16](https://github.com/zfogg/zdirstat/issues/16), keep reply ownership with terminal input, with a bounded deadline and handling of late or fragmented replies. For [#23](https://github.com/zfogg/zdirstat/issues/23), the standalone PNG stays independent. Future interactive graphics capability replies need the same input owner, plus placement/cleanup tests and text fallback in unsupported terminals or transports.

## Other libraries

- iocraft's Canvas and Taffy components could help if the surrounding UI grows into a component tree. The small breadcrumb, details and legend already fit direct stock widgets. The custom map would still need the same cells, picking and zoom state, and reply routing would still require backend work. The comparison stayed at the API level. [iocraft Canvas](https://github.com/ccbrown/iocraft/blob/main/packages/iocraft/src/canvas.rs)
- tui-realm layers component state and messages over Ratatui. The current map owns resize, modal focus and input in one place, and TestBackend can directly assert both cells and styles. Revisit component ownership for a larger set of routes. [tui-realm](https://github.com/veeso/tui-realm)
- R3BL offers a full-screen engine and more editing infrastructure. The map needs its own picking and semantic CLI/TUI styles regardless of engine. The spike did not establish native Windows input or redraw results for R3BL. [R3BL](https://github.com/r3bl-org/r3bl-open-core)
