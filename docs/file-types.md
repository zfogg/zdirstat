# File types

The File types pane groups regular file paths in the active browse root. It includes files in closed tree branches and excludes directory overhead. Paths with multiple hard links are counted individually. Each path contributes the bytes attributed to it by the snapshot, so an alias can contribute zero bytes and the charged path can belong to another group or lie outside the browse root.

The pane uses the map's active byte metric. A size with `+` is a partial total. An unknown size has no usable byte count. Archive rows report uncompressed sizes and are read-only.

## Filename rules

The version 1 rules in `src/file_type/mod.rs` are shared with the persistent extension index. An ASCII-case-insensitive exact basename rule takes precedence over suffix lookup. For example, `Makefile` and `.env` stay in No extension and can have a distinct basename icon. Otherwise the longest registered compound suffix wins when it starts at a dot boundary and has a stem. `backup.TAR.GZ` matches `.tar.gz`, `.tar.gz` matches `.gz`, and `backup.notar.gz` matches `.gz`.

The pinned SQLite adapter reads the snapshot and suffix keys in one transaction. For a nested browse, it loads the whole snapshot to preserve the map's existing attribution and limits suffix-key decoding to the native descendant range. A version 1 database uses the shared classifier against its pinned snapshot. The pane paints cached rows and does no database work.

Ranked remote sessions page completed cohorts in the selected global sort and search order. Cohort marks stay scoped to the verified browse directory as the window changes. Cleanup review checks every marked cohort against the same revision before resolving its members. The legacy remote summary adapter supports browse scopes of up to 1,024 groups and reports File Types as unavailable above that limit.

The final suffix is used for other names, including unfamiliar extensions such as `.custom`. A lone leading dot, a trailing dot, and a wholly numeric ASCII suffix leave a path in No extension. For example, `.profile`, `log.`, and `report.v1.2` have no extension. `.config.toml` belongs to `.toml`. Extension keys preserve native spelling apart from ASCII case folding. Escaping a label for display never changes group membership.

Add a registered compound rule to `COMPOUND_SUFFIXES` and cover the added rule, a shorter overlapping suffix, and a false match in the classifier tests. Changes to cohort boundaries require a rule version change and an index migration to rebuild existing keys.

## Hints and icons

`mime_guess2` 2.3.1 provides a checked-in extension mapping through its explicit extension lookup. A single distinct result is shown as a hint. Unmapped or ambiguous extensions keep the same cohort and show no hint. The initial version does no MIME magic, payload reads, or host MIME database queries. Shared MIME-info illustrates why filename globs and content magic are separate. `xdg_mime` reads installed data, and `infer` detects byte signatures. [mime_guess2](https://docs.rs/mime_guess2/2.3.1/mime_guess2/) · [Shared MIME-info](https://specifications.freedesktop.org/shared-mime-info/latest/ar01s02.html) · [xdg_mime](https://docs.rs/xdg-mime/latest/xdg_mime/) · [infer](https://docs.rs/infer/latest/infer/)

The pane uses its own small icon table so the host can opt into Nerd Font glyphs and otherwise display plain ASCII icons. Both modes display the group label independently of the icon and color policy. The table can use the classified suffix and its cached hint without calling a path-based icon resolver. [devicons](https://docs.rs/devicons/latest/devicons/struct.FileIcon.html)

## Shared review

The type pane stores cohort marks for the current source and browse directory. It resolves them against the latest supplied snapshot when the host opens review and returns exact entry IDs together with their scope. The shared planner combines those IDs with tree marks, checks overlapping directories and file identities, and handles confirmation, Trash or permanent mode, results and refresh. Later revisions can change the pane's rows while the open plan continues to refer to the same reviewed targets.

If a history gap leaves recovered type marks unresolved, review remains blocked until they can be verified or explicitly discarded. Focus File types and press `U` to clear unresolved recovered marks. Independently live marks remain selected.
