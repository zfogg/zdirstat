# Filesystem cleanup candidates

```text
zdirstat cleanup --candidates ~/src
zdirstat cleanup --candidates ~/src --expand-candidates --candidate-exclude project/.cache/keep
zdirstat cleanup --candidates ~/src --flag-candidate project/target --flag-candidate project/build/output.o
zdirstat cleanup --candidates /absolute/indexed/root --candidate-index /path/to/index.sqlite
```

The report uses a foreground scan by default. `--candidate-index` opens an existing database as a pinned reader. Use the registered root path with its recorded native spelling. An unavailable root can still have a committed snapshot. The indexed report prints the root revision and uses the same coverage, observation time, and age reference as the map.

`--candidate-min-bytes BYTES` sets the inclusive apparent-size threshold for regular files, with a 1 GiB default. `--candidate-temp-age SECONDS` sets the inclusive minimum mtime age for temporary-file matches, with a seven-day default. A temporary-file name with missing or future mtime remains visible with unknown age and prevents whole-directory grouping. `--candidate-exclude PATH` accepts repeatable literal root-relative or absolute paths using native spelling. It excludes the path and all descendants. Version-control metadata directories are excluded by default.

| Category    | Examples of evidence                                                                                                                                                                           |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `large`     | A regular file with known apparent bytes at or above the configured threshold                                                                                                                  |
| `temporary` | Temporary names such as `.tmp`, editor swap files and partial downloads, or a log in a temporary directory                                                                                     |
| `cache`     | Cache suffixes and Python bytecode, plus recognized content inside cache directories such as `.cache`, macOS `Caches`, and Windows `INetCache`                                                 |
| `build`     | Object files and compiler intermediates, Cargo `target` with supporting metadata or a manifest, recognized CMake/.NET build output, generated JavaScript dependencies, and Xcode `DerivedData` |

A proposed whole directory has a recognized name and any required project markers, at least one file, complete fresh coverage, and cleanup evidence for every file. Each proposal shows the directory rule that matched and the marker path when the rule used one. Normal content, incomplete observations, exclusions, symlinks, and unsupported entries prevent collapsing the containing directory. A large-file match alone cannot justify the directory. A blocked parent still exposes qualifying files and complete nested groups. Empty branches conservatively block grouping. The requested root can supply context for its children and is never a proposed whole directory.

`--expand-candidates` shows all grouped paths. `--flag-candidate PATH` marks a proposed directory or individual file for the current report and reveals the flagged path inside its groups. Change or remove flags to compare selections. Path labels use quoted, escaped native spelling for report display. Every action is read-only.

The displayed apparent and allocated sizes retain snapshot attribution. Files also show their observed sizes when these differ. Reclaim estimates count allocated file bytes once per known filesystem object and only when the selected paths account for all its native links. A known surviving link contributes zero. Incomplete observations, missing identity or allocation, and conflicting link evidence yield unknown or partial estimates. The combined estimate treats nested flags as a union. Actual free-space changes can differ due to open files, shared extents, filesystem snapshots, and allocation metadata.

## Query and plan handoff

Use `candidates::Report::from_index_cancellable` with the same pinned `index::Read` as the search. The root and report revision identify the candidate view. Each row uses the index's `EntryId` and carries native path and object identity, observed and attributed sizes, timestamps, coverage, staleness, native link count, and category reasons. Query adapters filter `Report::candidates()` by `Reason::as_str()` and use `Reason::description()` as match evidence. That slice includes collapsed paths, so a category filter does not hide a matching file inside a group. Keep the query cursor on the read's global watermark. Cancellation discards the analysis and returns an interrupted error.

For #12 review, use `group` and `Report::members` to expand proposals, and read `grouping` for the qualifying rule and marker. Call `Report::estimate` with the selected IDs from the same root and revision. Treat the stored path and object as observation evidence for later revalidation. Scope checks, identity revalidation, execution, refresh, and cross-provider selection belong to the cleanup plan.
