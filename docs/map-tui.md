# Read-only disk map

Details appear beside the map in a wide pane and below it in a split pane. A smaller pane keeps the root and active path visible. **D** opens scrollable details and **Tab** lists entries, including paths with no measurable area.

| Action                    | Keyboard                                            | Mouse                                   |
| ------------------------- | --------------------------------------------------- | --------------------------------------- |
| Select a tile             | Arrows                                              | Click a tile                            |
| Zoom                      | **+** and **-** around the selection, or the center | Wheel around the pointer                |
| Pan                       | **Shift** + arrows                                  | Drag two or more cells before releasing |
| Open a directory or group | **Enter**                                           | Select it, then click **Open**          |
| Inspect a file in a list  | **Enter** on the focused row                        | Click the row                           |
| Return to an ancestor     | **Backspace**                                       | Click a breadcrumb ancestor             |
| Show shortcuts            | **?**                                               |                                         |
| Quit                      | **Q**, **Esc**, or **Ctrl+C**                       |                                         |

An aggregate opens an entry list. Backspace closes file details, then returns from the list to the map with the file still selected. Breadcrumbs also work from details. The map remembers each directory's selection and viewport. Visible selections have a `>` marker in every theme. Offscreen selections retain their path and details.

Viewport scales are 1×, 1.5×, 2×, 3×, 4×, 6×, and 8×. At 1× the current directory fits the pane. Zoom preserves the anchor wherever the map bounds allow it. The terminal draws on demand, with at least 33 ms between frame starts. It processes input in order and waits for input while idle.

## Development fixture

The fixture runs the Ratatui 0.30.2 and Crossterm 0.29.0 session over the shared test snapshot. Run it inside an interactive terminal.

```sh
cargo test --locked --test tui_widgets -- --ignored --exact interactive_fixture --nocapture
```

Set `ZDIRSTAT_FIXTURE_NO_MOUSE=1` for the keyboard-only path or `ZDIRSTAT_FIXTURE_FAIL=1` to inject an error after terminal setup. On Unix the session enables bracketed paste and consumes input through one Crossterm reader. Cell metrics use the local pixel report when usable and fall back to cells twice as tall as they are wide. Themes are explicit.

## Renderer and command handoff

`tui::run` accepts a snapshot, options, and a `FrameSource`. The fixture source implements the interface with the shared seed and sample geometry. Production uses the shared treemap and terminal painter. [Layout and terminal text #13](https://github.com/zfogg/zdirstat/issues/13)

1. Request the selected directory and metric with the physical `FrameRequest::layout_bounds()`. Use the same cell aspect in the treemap footprint and terminal quantizer.
2. Use `FrameRequest::origin_in_cells()` and the absolute pane rectangle for `TerminalViewport`. Quantize once with `TerminalFrame::quantize`. Pan changes only the clipping origin, so the physical layout remains cacheable across pans.
3. Pass that frame to `TerminalText::paint`. Put its map-local symbols and age legend into `MapFrame` alongside the exact quantized frame and its source layout. The widget uses those rectangles for style, directional focus, and picking. Empty symbols mark wide-grapheme continuation cells.
4. Implement `FrameSource::escape_label` with the shared native filename escape function. Implement `FrameSource::style` with `TerminalPalette::ratatui`. [Palette #15](https://github.com/zfogg/zdirstat/issues/15)

The integration lane wires this source and the scanner into `zdirstat tui --scan PATH`, reports invalid roots, combines dependency declarations and refreshes the lockfile, and runs acceptance on a real tree. [Integration #27](https://github.com/zfogg/zdirstat/issues/27)

The backend spike tracks the supported terminal matrix and terminal reply handling. Live revisions have a separate implementation lane. [Terminal spike #22](https://github.com/zfogg/zdirstat/issues/22) [Live sessions #14](https://github.com/zfogg/zdirstat/issues/14)
