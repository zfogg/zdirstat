# Terminal backend probe

Use Ratatui 0.30.2 with Crossterm 0.29.0 for the M1 map. Ratatui supplies the cell buffer, diff and stock text widgets. The map uses the production quantized cells for drawing and picking. The application owns focus, help/details isolation, resize, and the redraw policy. The shared semantic palette supplies Ratatui styles and CLI anstyle values. Cargo locks Ratatui Core and the Crossterm adapter to 0.1.2.

## Reproduce

Build the standalone example from the repository root with `cargo build --locked --example terminal_probe --release`. Use `target/release/examples/terminal_probe` on Unix and add `.exe` on Windows.

- Run `map --crowded`. Resize from 120×40 through 80×24 and 40×12. Use arrows and Enter to open a group or directory, Backspace to return, and Tab to reach entries. Use `+`, Shift+Arrow, and `-`, then repeat with click, wheel and drag. Open help with `?`, check that pan/zoom keys stay out of the map, and close it with Escape. Repeat with `--keyboard` for the keyboard-only path.
- Use `--light --ascii` or `--mono` to check the same fixture with independent appearance options. Without `--crowded` the example uses the shared mixed fixture. On Unix, paste a string containing `q+?` and check that it does not control the read-only map. Run separate sessions for `q` and Ctrl+C and check that the original screen, cursor and normal shell input return.
- Run `fault` and press `+` after the initial map. The second layout request returns an injected error through the production terminal lifecycle. Check that the error is visible after restoration and the shell accepts and echoes input.
- Run `input` and try keys, paste, resize, click, wheel and drag. It prints the tagged, escaped Crossterm events after Ctrl+C or a ten-second deadline. `osc` adds one OSC 11 query for the isolated input experiment.
- Run `bench --crowded` at a fixed size. As soon as `bench ready` appears, alternate `+` and `-` during the burst. Repeat at 120×40, 80×24 and 40×12. Keep fixture, color depth, glyph mode, binary profile and input sequence the same when comparing transports.

## Theme and inline graphics

Use explicit light/dark themes and the existing dark fallback. The production map sends zero background queries. Crossterm owns the input stream through one `poll` / `read` loop. The OSC experiment must succeed with both keys and paste before a theme detector can share this stream. A second reader could consume another reader's input.

For [#16](https://github.com/zfogg/zdirstat/issues/16), keep reply ownership with terminal input, with a bounded deadline and handling of late or fragmented replies. For [#23](https://github.com/zfogg/zdirstat/issues/23), the standalone PNG stays independent. Future interactive graphics capability replies need the same input owner, plus placement/cleanup tests and text fallback in unsupported terminals or transports.
