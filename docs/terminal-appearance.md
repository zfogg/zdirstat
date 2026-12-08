# Terminal appearance

The read-only map supports automatic appearance on eligible terminals. Use `--colorscheme light` or `--colorscheme dark` to override it. Text and PNG exports, redirected output, help and parser diagnostics use the explicit choice or the dark fallback. Glyphs remain independent. Automatic appearance sends no query for an explicit scheme, `--color never`, a nonempty `NO_COLOR`, non-terminal stdin or stdout, or an unsupported terminal. An explicit `--color always` can still force styling without enabling probing on those paths.

## Input ownership and timing

- The one-shot renderer calls `terminal_colorsaurus::background_color` (terminal-colorsaurus 1.0.3) after the scan and before writing styled output. It uses a 120 ms read deadline and shares the result with scan diagnostics. The library opens and reads the controlling TTY, looks for the OSC 11 reply and a device-attributes sentinel, and can consume unrelated input while reading. It cannot be used alongside an interactive event reader, even on another thread.
- The eligible Unix TUI enters the existing Crossterm session and assigns all input reads to one poll loop. That loop handles resize, routes OSC separately and uses Termina 0.4 for keys, mouse and bracketed paste. It reuses terminal-colorsaurus's perceived lightness calculation for the parsed RGB reply. The first frame can use dark immediately. The event loop applies a changed cached theme on its next frame and never waits for an OSC reply to paint or handle input.
- Demand comes from startup, focus and redraws driven by input. The minimum spacing is 166,666,667 ns. There is one outstanding request, and a successful reply keeps its theme until another successful reply changes it. Idle and theme-driven redraws do not initiate polls. A missing or invalid reply leaves the cache in place and ends probing for the session because OSC 11 replies carry no request ID. Late framed replies still go to the input owner and do not become shortcuts.
- On quit or error, the input owner can drain an outstanding reply within its original 120 ms window before restoring the terminal. It never waits for a new window. A terminal that replies after teardown is outside the application's input ownership. Terminals serialize complete keystrokes, paste and protocol frames on one byte stream. Ordinary printable bytes inserted into an unterminated OSC payload cannot be distinguished from the payload. Framing bounds incomplete and oversized OSC input without handing it to the keyboard parser.
- Termina events reach the map directly on every supported platform. Unix uses the same reader for explicit and automatic schemes. Windows reads native console key, mouse and resize records through Termina's legacy input mode. Crossterm still handles drawing and terminal output controls. Windows TUI and unsupported terminal types send zero appearance queries. [#22 historical input comparison](https://github.com/zfogg/zdirstat/pull/36)

## Verification matrix

| Path                                      | Status                                                                                                                                                                                                                                                                                                              |
| ----------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| WSL2 Arch and Raspberry Pi 5 Arch AArch64 | Real PTY replay of the built executable exercised one-shot light, dark and timeout paths and the single-reader interactive flow. The Pi replay ran on the remote host over SSH.                                                                                                                                     |
| Intel macOS 26.7.2                        | Real PTY replay on the remote Mac exercised both automatic paths, resize and terminal restoration. The test masks only Darwin's transient `PENDIN` line-discipline bit. Apple Terminal 2.15's real OSC reply and the old key-event behavior were checked in #36. The new input owner has PTY coverage on this host. |
| Windows ConPTY                            | The one-shot path emitted a query with a Windows Terminal session marker, classified light and dark, and fell back on a missing reply. A ConPTY TUI run resized and exited with zero query bytes. The interactive Windows backend uses Termina console records and the explicit/dark fallback.                      |
| tmux 3.8 on Pi over SSH                   | The real tmux pane started, resized and quit with no query in its output. Screen, tmux and tmux sessions advertising an xterm alias use the explicit/dark fallback. #36's pane replay saw keys and paste but did not surface its injected OSC reply.                                                                |
| Other or absent terminal identification   | The conservative Unix eligibility gate requires an xterm, Alacritty, WezTerm, foot or Kitty terminal type. On Windows, the one-shot probe requires `WT_SESSION`. A type can still be advertised by an older emulator. Timeout falls back when it fails to reply.                                                    |

The native Windows Terminal and Apple Terminal GUI paths have the baseline evidence linked above. The automated appearance checks use PTY/ConPTY fixtures with controlled replies. A full GUI replay of the new path remains unverified.

Run the controlled Unix replay against the production binary:

```sh
cargo build --locked --bin zdirstat
python3 tests/terminal_appearance.py target/debug/zdirstat
```
