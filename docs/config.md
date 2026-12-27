# Configuration

Use the top-level Config commands to inspect settings or manage the selected TOML file. In the interactive map, press **F2** to open Config. All writes are explicit. Scanning a directory never creates a config file.

## Targets and precedence

| Selector            | Location                                                                                                                                        |
| ------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------- |
| `user`              | `$XDG_CONFIG_HOME/zdirstat/config.toml` when that variable is absolute, otherwise `~/.config/zdirstat/config.toml` on Linux, macOS, and Windows |
| `system` on Linux   | `/etc/zdirstat/config.toml`                                                                                                                     |
| `system` on macOS   | `/Library/Application Support/zdirstat/config.toml`                                                                                             |
| `system` on Windows | `%PROGRAMDATA%\zdirstat\config.toml`, defaulting to `C:\ProgramData\zdirstat\config.toml`                                                       |
| `repo`              | `.zdirstat.toml` in the nearest ancestor of the launch directory with a Git `.git` file or directory                                            |
| `PATH`              | An absolute path or a path relative to the launch directory. Prefix a file named `user`, `system`, or `repo` with `./` to select it literally.  |

The default target is `user`. Settings layer from built-in defaults through system, user, trusted repository and an explicitly selected file. Tables merge by key, and a scalar or an array replaces the value and any lower-layer members at that path. Unknown settings remain in the document and are available for inspection. The current typed setting is the root boolean `vimBindings`, with standard default `false`.

Repository settings are opt-in. Choose Repo in Config, pass `--config repo` to use that target, or pass `--trust-repo-config` to include the launch repository while targeting a different file. The scanned path plays no part in settings discovery. Stored repo keys are configuration data. The local scan only uses its explicit arguments to choose its root, and config cannot grant system privileges.

For `vimBindings`, an explicit `--vim-bindings[=true|false]` or `--vim-keys` wins, followed by `ZDIRSTAT_VIM_KEYS` from the process, the same key from `.env` in the launch directory, and the merged TOML value. Accepted environment values are `true/false`, `yes/no`, `on/off`, and `1/0`, with surrounding whitespace and case ignored. A missing `.env` is allowed. Resolution reports malformed input with its source. Transient values are shown alongside saved values and stay out of the file. The read alias `tui.vim_keys` is accepted. When both spellings are present in one file, their boolean values must agree. Editing this setting writes `vimBindings`.

### Application settings and environment variables

All presentation, scan, TUI, and `tree` flags follow the same precedence (`CLI flag` > process environment > `.env` > merged TOML layers > built-in default):

| TOML key            | Environment variable          | Allowed values                                                                                            | Default       |
| ------------------- | ----------------------------- | --------------------------------------------------------------------------------------------------------- | ------------- |
| `output`            | `ZDIRSTAT_OUTPUT`             | `"text"`, `"json"` (`--text` / `--json`)                                                                  | `"text"`      |
| `color`             | `ZDIRSTAT_COLOR`              | `"auto"`, `"always"`, `"never"` (`--color`)                                                               | `"auto"`      |
| `colorscheme`       | `ZDIRSTAT_COLORSCHEME`        | `"auto"`, `"dark"`, `"light"` (`--colorscheme`)                                                           | `"auto"`      |
| `glyphs`            | `ZDIRSTAT_GLYPHS`             | `"auto"`, `"utf8"`, `"ascii"` (`--utf8` / `--ascii` / `--glyphs`)                                         | `"auto"`      |
| `metric`            | `ZDIRSTAT_METRIC`             | `"allocated"`, `"apparent"` (`--metric`)                                                                  | `"allocated"` |
| `age`               | `ZDIRSTAT_AGE`                | `"mtime"`, `"birth"` (`--age`)                                                                            | `"mtime"`     |
| `scanMethod`        | `ZDIRSTAT_SCAN_METHOD`        | `"auto"`, `"walk"`, `"mft"` (`--scan-method`)                                                             | `"auto"`      |
| `icons`             | `ZDIRSTAT_ICONS`              | `"auto"`, `"nerd"`, `"emoji"`, `"ascii"`, `"always"`, `"never"` (`--icons`)                               | `"auto"`      |
| `mouse`             | `ZDIRSTAT_MOUSE`              | boolean (`--no-mouse`)                                                                                    | `true`        |
| `readOnly`          | `ZDIRSTAT_READ_ONLY`          | boolean (`--read-only`)                                                                                   | `false`       |
| `fps`               | `ZDIRSTAT_FPS`                | integer `1..=65535` (`--fps`)                                                                             | `20`          |
| `vimBindings`       | `ZDIRSTAT_VIM_KEYS`           | boolean (`--vim-bindings`)                                                                                | `false`       |
| `tree.depth`        | `ZDIRSTAT_TREE_DEPTH`         | integer `1..=64` (`--depth`)                                                                              | unset         |
| `tree.displayDepth` | `ZDIRSTAT_TREE_DISPLAY_DEPTH` | integer `0..=64` (`--display-depth`)                                                                      | `4`           |
| `tree.summarize`    | `ZDIRSTAT_TREE_SUMMARIZE`     | boolean (`--summarize`)                                                                                   | `false`       |
| `tree.limit`        | `ZDIRSTAT_TREE_LIMIT`         | integer `1..=10000` (`--limit`)                                                                           | `20`          |
| `tree.sort`         | `ZDIRSTAT_TREE_SORT`          | `"size"`, `"size-asc"`, `"name"`, `"modified"`, `"modified-asc"`, `"created"`, `"created-asc"` (`--sort`) | `"size-asc"`  |
| `tree.bars`         | `ZDIRSTAT_TREE_BARS`          | boolean (`--no-bars`)                                                                                     | `true`        |

If only `zwindirstat/config.toml` exists in the configuration home, user scope continues to use it and displays its path. If both files exist, the application reports the conflict. Select each by explicit path to inspect the settings before moving or merging them.

## Commands

```text
zdirstat config create [KEY --value TOML]
zdirstat config edit KEY --value TOML
zdirstat config list
zdirstat config get KEY
zdirstat config delete KEY
zdirstat config delete --file --yes
```

`create` with no key initializes a missing file. With a key, it adds a missing local setting or an override. `edit` requires an existing local setting. `delete KEY` removes a local setting and displays the inherited result. Use `--config user|system|repo|PATH` on any of these commands. For writes, `--dry-run` shows the resolved target, values and result without creating directories, lock files, or documents. Use `--dry-run` without `--yes` to preview deletion of a whole file.

Values use TOML syntax, including the inner quotes around string values. Arrays are single values, including arrays of tables. Keys with spaces or punctuation use TOML-style double quotes. An unquoted dot delimits segments. In a bare segment use `\.` for a literal dot. `"cache.ci"` and `cache\.ci` refer to the same segment. Printed keys use escaped bare dots where possible and otherwise use double quotes.

### POSIX shells

```sh
zdirstat config create 'profiles."build cache".roots' --value '["/srv/build"]' --config repo
zdirstat config get 'profiles.cache\.ci.enabled' --config user
zdirstat config edit 'profiles."build cache".roots' --value '["/mnt/build"]' --config repo --dry-run
```

### PowerShell

On PowerShell 7.3 or later, use standard native argument passing so that inner quotes reach the executable.

```powershell
$PSNativeCommandArgumentPassing = 'Standard'
zdirstat config create 'profiles."build cache".roots' --value '["C:/build"]' --config repo
zdirstat config get 'profiles.cache\.ci.enabled' --config user
```

Use `--format json` or `--json` for machine-readable output. Each setting contains the canonical `key` and raw `segments`, with `local`, `saved`, `effective`, `default`, and `shadowed` value records when available. A record contains `type`, a lossless `toml` expression, and `origin`. TOML types such as dates, non-finite floats, and mixed arrays retain their meaning. The write target and errors go to stderr.

## Config in the TUI

- Use the arrows to move and **Enter** to inspect. Press **/** to filter keys, values, or origins. **O** opens the scope picker and reloads the selected file. If there are changes, choose whether to review and save, discard and load, or cancel.
- Press **C** to create an entry. For a missing file, submit the empty form to stage file creation. Press **E** to edit a selected local value. **D** stages deletion of the selected override. **Ctrl+D** opens review for removing the whole file.
- **Tab** moves between key and value, **Enter** stages the form, and **Esc** returns to the list. Standard cursor movement, word movement, deletion, and supported bracketed paste work in fields. With Vim enabled, **i** enters Insert mode and **Esc** returns to Normal mode before closing the form. To enter a literal question mark, paste it or use **Ctrl+Q** then **?**.
- On Windows, macOS, and Linux use **Ctrl+V** or **Ctrl+Y** to paste from the desktop clipboard. Use **Ctrl+Y** if the terminal handles **Ctrl+V** itself. On Linux the shortcuts work with X11 and Wayland compositors that expose a clipboard data-control protocol. On SSH, headless machines, or Wayland sessions without desktop clipboard access, paste with your terminal's own command to send the text from your local clipboard.
- Press **S** to review changes and **Enter** to save. In review, **O** chooses another destination or reloads the write target for a fresh review after a conflict. Confirm the new target and projected effective values before saving. Escape returns to the draft.
- **?** opens shortcut help. **Esc** closes help and returns to the current editor and caret. Previewing and browsing leave the running Vim preference in place. A successful save refreshes it.

## File writes and recovery

Writes preserve unrelated keys and comments where TOML formatting permits. The application stages the result next to the destination and replaces the destination atomically. It preserves Unix ownership and mode, Linux POSIX ACLs on filesystems that expose them, macOS extended ACLs, and Windows discretionary ACLs. Linux filesystems that expose other ACL models, such as server-side NFSv4 ACLs, are outside the POSIX ACL guarantee. Saving through a file symlink edits its destination. Confirmed file deletion removes the selected link itself when one is present.

A sibling `.NAME.zdirstat.lock` serializes cooperating writers across atomic replacements. A save compares the current bytes and resolved path with what was loaded, then checks again immediately before replacement. Editors that ignore the lock can change the file in the interval between the final check and replacement. Coordinate simultaneous edits with those editors. A failed save keeps the TUI draft, and choosing the same target in review reloads and reapplies the changes for inspection.

[TOML key and value syntax](https://toml.io/en/v1.0.0) · [TOML document editing](https://docs.rs/toml_edit/latest/toml_edit/)
