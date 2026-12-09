# Indexed search

Select the root report with `--view search`, `--view locate`, or `--view list`. Add
`--tui` to work with the same query interactively. The positional path scopes a report to a
committed root, directory, or file. Omit it to search every indexed root. A scope beneath
overlapping roots uses the most specific root known to the selected source. The API also
knows configured roots awaiting their first commit. Whole-index results keep each
observation's root and ID, so overlapping roots can yield more than one hit for a path.

```sh
zdirstat --view search --query report --filter type=file --filter sort=size
zdirstat --view locate --query 'src/main.rs' --filter field=path --results json
zdirstat --tui --view search /home/me/src
zdirstat --view list --index-file ./index.sqlite --filter category=cache --filter hidden=true
```

Indexed views use the configured API endpoint and ask the server to catch up after reading
the first committed page. A configured scope with no committed scan returns a first-scan
status. Retry after the scan commits. The `--index-file` option reads an existing
local SQLite index with its WAL, opens no writer, and works with the daemon stopped. Use the
native indexed spelling for scopes. Relative scopes resolve against the process working
directory. Querying a snapshot works even when its original directory no longer exists.

## Match and filter

- Search uses substring matching and ranks exact matches first. Locate matches whole
  names or whole paths. List applies filters to all eligible entries.
- The default field searches the basename and both the full path and the path relative to
  its indexed root. Use `field=name`, `field=path`, or `field=either` to choose.
- `pattern=true` enables a whole-field glob. `*` matches zero or more characters and can
  span separators. `?` matches one character, or one byte of an invalid native encoding.
  Backslash escapes the next pattern character. On Windows use `/` as the separator in
  a path glob. Literal Windows path searches accept either separator.
- The default `case=platform` uses Unicode lowercase comparison on Windows and exact
  case on Unix, including macOS. Override it with `case=sensitive` or `case=insensitive`.
  Matching preserves the original spelling and performs no Unicode normalization.
- Set `hidden=true` to include entries with a dot-prefixed component below the indexed
  root. This is a name rule. The index does not record Windows hidden attributes. A root
  selected for indexing is visible independently of its own name.
- `type=file|directory|symlink|other`, inclusive `min-bytes` and `max-bytes`, and
  inclusive `min-age` and `max-age` combine with AND. Ages accept whole seconds or
  the suffixes `s`, `m`, `h`, or `d`. The newest committed reference among selected
  roots anchors a page chain. Directories use their newest known descendant file mtime.
  Future and unknown mtimes sort last and do not satisfy an age bound.
- `--metric allocated|apparent` selects the size used by the filters and `sort=size`.
  Directory sizes use attributed subtree totals and file rows show observed sizes.
  Both figures are displayed. Partial numeric estimates are eligible for size comparisons
  and are labeled. Unknown sizes sort last and do not satisfy a size bound.
- `category=large|temporary|cache|build` uses the same default classification as the
  filesystem candidate report, including independently flaggable members of a proposed group.
  The category reason is evidence to inspect.
- `sort=match|path|size|newest|oldest|type|category` chooses the order. Type sorts by
  its label. Category uses the first matching category alphabetically, with uncategorized
  entries last. Ties use native database path order, root, and stable entry ID.
  Result freshness reports observation time, coverage,
  explicit stale observations and the committed revision.

## Page and open results

The report prints 50 rows by default. Set `--limit` to 1 through 1000 and pass the
returned `--cursor` with the same query and source to continue. The cursor is opaque
and belongs to one committed revision. If the revision changes, restart at page one.
Path ordering seeks in the SQLite root/path index. Scoped reports use an exact lookup and
a bounded path range for descendants. Arbitrary substrings, patterns and size or age
ranking can inspect every entry in the selected range. Ranking keeps one bounded page
of results in memory. A cleanup category also evaluates the indexed candidate evidence
for its root.

The default table escapes terminal controls and native names. `--results json` includes
the cursor, both byte figures and their availability, and a path object with either
`text` or a lossless `encoding` and `hex` pair. Native encodings are Unix bytes or
little-endian UTF-16. `--results paths0` emits NUL-delimited native Unix bytes or UTF-8
Windows paths. Use JSON for Windows paths with unpaired UTF-16 units. The table and
NUL formats report a continuation on stderr. Literal CLI query text can be native;
pattern text and interactive text use Unicode.

In the TUI press `/` to edit, `Tab` to switch fields, and `Enter` to submit. Write
the same `key=value` filters separated by spaces. `PgUp` and `PgDn` page from the
results. Select a hit and press `Enter` to open the committed map. For a file the map
opens its containing directory and selects the file. `Esc` returns to results with
the selection and page intact. `Esc` cancels a running search. `?` opens shortcut
help. The map jump checks the revision and root/entry identity before opening it.

## Reopen baseline

Run `cargo test --locked --release --test indexed_query indexed_reopen_search_baseline -- --ignored --nocapture`.
The fixture commits 65,536 generated files, a 32-file subtree, and the small seed entries.
The generated trees are removed before measurements. Each timed sample opens a new
read-only SQLite connection. The OS page cache is uncontrolled. The harness counts entry
rows delivered by the SQLite cursor, including the boundary and directory rows inspected
by the filter. The separate exact scope point lookup can also decode the scope row.

On Windows 11 with NTFS, a Ryzen 7 5800X and NVMe storage, one optimized run recorded:

| Query                                       | Rows decoded | Wall time |
| ------------------------------------------- | -----------: | --------: |
| First page ranked by size                   |       65,573 |    539 ms |
| Second page ranked by size                  |       65,573 |    468 ms |
| Ranked query limited to the 32-file subtree |           33 |    2.3 ms |
| First page ordered by path                  |           53 |    2.6 ms |
| Page ordered by path after 60,000 hits      |           52 |    8.9 ms |

The HTTP server uses the same SQLite plan and transfers just the selected page. Runtime
search cancellation checks take place between decoded rows and during candidate evaluation.
