# Terminal disk map

Details appear beside the map in a wide pane and below it in a split pane. A smaller pane keeps the root and active path visible. **d** opens scrollable details and **e** lists entries, including paths with no measurable area. **F4** opens Config when launch settings are available.

Details show a compact byte and coverage summary, followed by individual fields. Sizes use IEC units. Timestamps show local calendar time to the second and a relative age. **d** exposes fields that do not fit in the smaller pane.

To inspect several local roots in one terminal, run `zdirstat --tui --root PATH --root OTHER_PATH`. **[** and **]** switch roots and restore each root’s selection and viewport. The active path is relative to its owning root, shown as **.** when the root itself is selected. The owner is displayed separately when several roots are open.

If an indexed directory loses the identity evidence needed to follow it safely, the map opens a fresh read-only view. Existing path and file-type marks stay unavailable until explicitly removed; they are never reauthorized just because a path looks the same. Navigate directories and pages normally, use **[** and **]** for fresh views of other roots, and use **Tab** to remove a visible path mark. **F3** lists unavailable marks, including paths that no longer exist: select a row and press **Space** or click **Unmark**. Editing, desktop opening, and cleanup remain disabled for the unverified view. Once identity evidence is available again, restart the indexed view and select the marks again.

In an indexed or local workspace, **Ctrl+F3** opens the mark management view from the map, including path marks whose files are no longer visible and unavailable file-type marks. Select a row and press **Space** or click **Unmark**; other marks remain selected.

| Action                    | Keyboard                                            | Mouse                                   |
| ------------------------- | --------------------------------------------------- | --------------------------------------- |
| Select a tile             | Arrows                                              | Click a tile                            |
| Zoom                      | **+** and **-** around the selection, or the center | Wheel around the pointer                |
| Pan                       | **Shift** + arrows                                  | Drag two or more cells before releasing |
| Open a directory or group | **Enter**                                           | Select it, then click **Open**          |
| Promote a directory       | **Shift+Enter** on a map tile or tree row           |                                         |
| Inspect a file in a list  | **Enter** on the focused row                        | Click the row                           |
| Previous map page         | **Backspace** or **Ctrl+[**                         | Click a breadcrumb ancestor             |
| Toggle a path mark        | **Space** on the focused map tile                   |                                         |
| Next map page             | **Ctrl+]**                                          |                                         |
| Switch tile age texture   | **a**                                               |                                         |
| Toggle shortcuts          | **?**                                               |                                         |
| Quit                      | **q**, **Ctrl+C**, or **Esc** at the scan root      |                                         |

Use **?** or **Esc** to close shortcut help and return to the same pane. Use arrows and Page Up/Page Down to scroll the shortcuts. The modal captures keyboard and mouse input while open.

Use **Ctrl+]** to move forward in map history. With repeatable `--root PATH`, **[** and **]** switch scans while restoring each scan’s map and tree state.

Some terminals send **Ctrl+[** as **Esc**. In the focused map, **Esc** returns to the parent until you reach the scan root.

Use `zdirstat --tui --vim-bindings [PATH]` to add **h/j/k/l** for direction, **gg/G** for the first or last item in lists, and **Ctrl+B/Ctrl+F** to page up or down. The flag defaults to off and accepts an explicit `=true` or `=false`. `--vim-keys` is an alias.

The TUI map shows one level at a time. Enter on an aggregate opens its members as a new map, and **e** lists those members including entries without measurable area. Backspace returns from a group to the previous map. Page history restores selection and viewport. Terminals that send Ctrl+[ as Escape also go back from the map when there is history. Escape still closes overlays first. Visible selections have a `>` marker in every theme.

Viewport scales are 1×, 1.5×, 2×, 3×, 4×, 6×, and 8×. At 1× the current directory fits the pane. Zoom preserves the anchor wherever the map bounds allow it. The terminal draws on demand at up to 20 FPS by default. Use `--fps FPS` to lower the draw ceiling; higher values remain capped at 20 FPS.

## Indexed sessions

`zdirstat --tui [PATH]` automatically uses a live configured index service, or scans in process when it is unavailable. Use `--indexed` to read an existing local index without requesting a refresh, or `--server HOST --indexed` to read an existing service index. Use `--index-file PATH --indexed` to read a specific local index without refreshing, or `--indexed=false` to force an in-process scan. `--server HOST` selects a service explicitly. The status line reports the displayed revision, first scan, refreshing, partial scan, or stale and disconnected data. While disconnected the map retains the last displayed snapshot and reconnects from the last successfully applied revision. A stream gap triggers a fresh snapshot. Each batch applies in order, including updates received with help, Config, or cleanup review open. The FPS ceiling affects drawing independently of daemon commits and WebSocket publication.

Press **/** to open search for the indexed root. Press **Enter** on a result to return to the map at that path. Scope, filters, pagination, and map viewport remain available when you return. Press **F5** for cleanup candidates, **F6** within candidates to switch filesystem and Docker inventory, **F7** for volumes, and **F4** for Config.

**Space** flags the focused path in the map or tree. Use **Space** in search and cleanup candidates. **Delete** opens a frozen review of the flagged paths and marked file-type cohorts. Indexed filesystem cleanup requires the explicit local-index assertion and identity checks described below; otherwise the review remains read-only. Use `--indexed --refresh-index` to request a full refresh instead of displaying the previously committed snapshot.

The map's Selection section counts explicit path marks across directories and shows their combined bytes in the map's current metric. Marked directories contribute their subtree totals. Nested marks add no extra bytes, and hard links use the same attributed bytes as the treemap. A partial total has a `+` suffix in the narrow layout. Marks with no usable size evidence report unavailable.

## Filesystem tree

Press **F2** to show or hide the tree above the map and details. At wide sizes the details stay to the right of the map, and File Types can share the upper row. Use **Tab** and **Shift+Tab** to cycle forward and backward through the visible panes. In Vim mode, **Ctrl+W** followed by **h/j/k/l** moves focus in that direction. Each browse root keeps its tree cursor, expansion, sort, search, and scroll position.

Use **Enter** to toggle a directory, **Left/Right** to collapse or expand and navigate the hierarchy, **Backspace** to select the parent, and **\*** or **_** to expand or collapse recursively. **s** cycles size, name, modification, and creation sort. **/** searches names and paths through collapsed branches. Add `glob:` to use the shared wildcard matcher. **n/N** cycle matches and **c** clears the search and restores the prior cursor and expansion.

Tree navigation preserves the active browse root. Use **Shift+Enter** on a directory in the tree or map to set a new browse root. The Root header, tree, file types, and relative selection follow that root as you move around the map. At the promoted root, **Backspace** or **Ctrl+[** restores the prior root and viewport. Modified Enter requires a terminal that reports the modifiers.

The tree shows recursive bytes in the map's active metric, with `+` marking an incomplete total. Directories have a folder icon or `[D]` in ASCII mode. The timestamp columns show local time and relative age when they fit. **d** shows both byte metrics, coverage, and the entry's modification and creation timestamps at any width. **Space** toggles a path mark independently of the cursor. Reverse video and `*` indicate a marked row. The cursor retains its own `>` marker.

The map and tree share path marks. The map marks individual entries with **Space** and displays them with `*`. Open a map group with **Enter** to access its members. **Delete** or Vim **D** opens a Trash review. **Ctrl+Delete** opens a permanent deletion review. Review uses marked paths when present and the focused path otherwise. Both choices default to **No**. The preview lists exact targets, coverage, estimates, and reviewed descendants. Choose **Yes** and press **Enter** to execute, or press **Esc** to cancel. A local scan refreshes after an attempted operation and the result for each target stays visible. Marks for paths whose identity has changed appear as blocked in review. Indexed snapshots can preview marks, and archive members are read-only.

Press **F3** to show file types. The tree and types share the upper row when both are visible. On wide terminals the lower map keeps its details pane on the right. On narrow terminals the active upper panel uses the full width and details move below the map. **Space** on a type marks its current cohort. The review resolves those marks and the tree's explicit marks to exact paths in the displayed snapshot.

## File actions

- **Ctrl+Enter** edits the focused local regular file. `EDITOR` accepts an
  executable and quoted arguments. zdirstat tries `nvim` and then `vim` when
  the configured command is absent. A terminal that sends plain Enter for
  Ctrl+Enter retains the ordinary Enter binding.
- **Ctrl+Shift+Enter** opens the focused native file or directory through its
  desktop association. Archive entries and aggregate tiles have no native target.
- **Delete** reviews Trash or Recycle Bin. **Ctrl+Delete** reviews permanent
  deletion. Marks take precedence over focus. Check the frozen target list,
  select Yes with Left or Tab, and press Enter. Enter on No or Escape cancels.

Indexed maps allow native edit and desktop opening only with
`--local-file-actions`, a loopback endpoint and native identity verification
within the explicitly opened local root. `--trust-local-cleanup-index` separately
asserts that the selected indexed root was scanned on this machine; use it only
when that provenance is known. With this assertion, reviewed indexed cleanup
also requires a loopback endpoint and matching native root identity. To authorize
additional indexed source roots, pass `--trust-local-cleanup-root PATH` for each
root only when it was scanned on this machine. Without an explicit assertion
for every selected source, combined indexed filesystem cleanup remains preview-only.

Run the opt-in Linux terminal smoke test with Neovim, Vim and tmux installed.

```sh
python3 tests/file_actions_pty.py target/debug/zdirstat
```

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

The backend spike tracks the supported terminal matrix and terminal reply handling. [Terminal spike #22](https://github.com/zfogg/zdirstat/issues/22)
