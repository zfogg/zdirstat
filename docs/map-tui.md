# Read-only disk map

Details appear beside the map in a wide pane and as a compact summary below it in a split pane. **d** opens scrollable details, including values that exceed the available space. **Tab** lists entries, including paths with no measurable area.

To inspect several local roots in one terminal, run `zdirstat --tui --root PATH --root OTHER_PATH`. **[** and **]** switch roots and restore each root’s selection and viewport. The active path is relative to its owning root, shown as **.** when the root itself is selected. The owner is displayed separately when several roots are open.

| Action                    | Keyboard                                            | Mouse                                   |
| ------------------------- | --------------------------------------------------- | --------------------------------------- |
| Select a tile             | Arrows                                              | Click a tile                            |
| Zoom                      | **+** and **-** around the selection, or the center | Wheel around the pointer                |
| Pan                       | **Shift** + arrows                                  | Drag two or more cells before releasing |
| Open a directory or group | **Enter**                                           | Select it, then click **Open**          |
| Inspect a file in a list  | **Enter** on the focused row                        | Click the row                           |
| Return to an ancestor     | **Backspace**                                       | Click a breadcrumb ancestor             |
| Previous or next map page | **Ctrl+[** and **Ctrl+]**                           |                                         |
| Switch tile age texture   | **a**                                               |                                         |
| Toggle shortcuts          | **?**                                               |                                         |
| Quit                      | **q**, **Esc**, or **Ctrl+C**                       |                                         |

Use **?** or **Esc** to close shortcut help and return to the same pane. Use arrows and Page Up/Page Down to scroll the shortcuts. The modal captures keyboard and mouse input while open.

Use `zdirstat --tui --vim-bindings [PATH]` to add **h/j/k/l** for direction, **gg/G** for the first or last item in lists, and **Ctrl+B/Ctrl+F** to page up or down. The flag defaults to off and accepts an explicit `=true` or `=false`. `--vim-keys` is an alias.

The TUI map shows one level at a time. Enter on an aggregate opens its members as a new map, and Tab lists those members including entries without measurable area. Backspace returns from a group to the previous map. Page history restores selection and viewport. Terminals that send Ctrl+[ as Escape also go back from the map when there is history. Escape still closes overlays first. Visible selections have a `>` marker in every theme.

Viewport scales are 1×, 1.5×, 2×, 3×, 4×, 6×, and 8×. At 1× the current directory fits the pane. Zoom preserves the anchor wherever the map bounds allow it. The terminal draws on demand, with at least 33 ms between frame starts. It processes input in order and waits for input while idle.

## Development fixture

The fixture runs the Ratatui 0.30.2 and Crossterm 0.29.0 session over the shared test snapshot with the production treemap adapter. Run it inside an interactive terminal.

```sh
cargo test --locked --test tui_widgets -- --ignored --exact interactive_fixture --nocapture
```

Set `ZDIRSTAT_FIXTURE_NO_MOUSE=1` for the keyboard-only path or `ZDIRSTAT_FIXTURE_FAIL=1` to inject an error after terminal setup. On Unix the session enables bracketed paste and consumes input through one Crossterm reader. Cell metrics use the local pixel report when usable and fall back to cells twice as tall as they are wide. Themes are explicit.

## Renderer and command handoff

`tui::run` accepts a snapshot, options, and a `FrameSource`. Use `TerminalMapSource::new(palette)` with the resolved `TerminalPalette` for production. The source builds the treemap at the requested zoom and cell aspect, quantizes once, and passes that frame to `TerminalText::paint`. The widget uses the same clipped rectangles for style, directional focus, and picking. Other fixture tests use sample geometry to isolate input and viewport behavior. [Layout and terminal text #13](https://github.com/zfogg/zdirstat/issues/13) [Palette #15](https://github.com/zfogg/zdirstat/issues/15)

The map header shows the snapshot age reference in local time. Details give each timestamp a local calendar line and a relative age against one clock reading per frame. Sizes use binary units.

Both renderers pack weighted siblings into rows that improve the worst aspect ratio within each row. The TUI limits standalone tiles and groups the remaining siblings at true weight. PNG expands directory regions recursively where the rectangles have enough room and draws their boundaries over the child tiles.

The default texture uses each file's modification time and the newest indexed file modification in each subtree. Press **a** to switch to filesystem birth time. A subtree then uses its earliest known descendant creation time. Directory details show the directory's own birth time alongside its modification time. Unix ctime records status changes. Missing or future timestamps use the unknown texture, and a subtree with a usable timestamp and incomplete evidence reports partial age coverage in details.

Select a directory and press **d** to see its bytes by file modification age. Each bucket uses the current map's byte metric, including any whole-view fallback, and the same hard-link attribution as tile area. The breakdown lists measured bytes with unknown modification times and measured directory overhead or other non-file bytes separately. Partial totals count the observed bytes and flag incomplete sizes. The breakdown stays on modification age when the texture switches to birth time.

Use `--age birth` to start the TUI with birth-time texture or to select it for stdout, text files, and PNG exports. The legend identifies the active source.

`zdirstat --tui [PATH]` opens a local snapshot without a daemon. Omit the path to open the working directory. Add `--no-mouse` for keyboard-only input. Invalid roots and foreground permission denials fail before the terminal session opens. [Integration #27](https://github.com/zfogg/zdirstat/issues/27)

The backend spike tracks the supported terminal matrix and terminal reply handling. Live revisions have a separate implementation lane. [Terminal spike #22](https://github.com/zfogg/zdirstat/issues/22) [Live sessions #14](https://github.com/zfogg/zdirstat/issues/14)
