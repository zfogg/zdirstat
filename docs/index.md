# Persistent filesystem index

The index consumes native scanner observations and exposes the same immutable `Snapshot` used by the local map. The service owns the path to one SQLite file in its data directory. The database uses WAL with full transaction synchronization and a versioned schema. Keep the database and its SQLite sidecar files together while it is open. Readers and writers use independent connections. The first database read pins the WAL snapshot, so a reader can fetch multiple pages while another connection commits. Drop the read transaction after the request to allow SQLite to checkpoint.

## Roots and observations

Pass resolved absolute native paths. Path lookups retain native spelling and distinguish path entries from filesystem objects. The index compares exact native components, including case, and stores Unix name bytes or Windows UTF-16 units. An entry ID stays with a surviving path or explicit move inside a root. A deleted path that is later rediscovered gets a new ID. Every root has its own enumeration coverage, freshness, and hard-link attribution. Overlapping roots can contain observations of the same native path, with independent entry IDs. Consumers select one root per result tree. A watcher can update several affected roots in the same transaction.

`Index::scan` captures the root revision and last committed snapshot, releases the read transaction, and runs the native scanner. Its event callback surfaces provisional observations, progress, and typed errors. An active or cancelled scan leaves the last committed snapshot visible. A completed partial scan uses the scanner's retained stale entries and direct directory enumeration coverage. The caller submits the returned update to make the reconciled tree and completed scan metadata visible together.

`Index::scan_subtree(root, entry, progress)` refreshes an indexed directory under an existing root. Pass the indexed directory's entry ID. The scan reads the prior branch and its enclosing directory identities, then matches fresh observations against the prior branch by native path before opening the write transaction. The original root's volume and cycle rules still apply. If the branch root is temporarily unavailable, the update retains its last-known nodes. If an enclosing directory changes during the scan, the operation returns an error and publishes no update.

The path comparison takes expected linear work in the two branch views. The writer updates the branch, the affected ancestors, and any affected hard-link aliases in the root. Reevaluating a very wide ancestor still reads its immediate children's rollups. Disjoint branch refreshes prepared at the same root revision can commit together. Submit overlapping refreshes and refreshes following incremental edits after reading the next root revision. The writer checks the revision again before committing.

Incremental producers submit an ordered list of `Change` values with the root revision against which they were prepared. Submit parent directories before new children. A `Put` includes direct coverage. An authoritative reconciliation can delete missing paths explicitly. Use `MarkStale` for paths whose latest state could not be verified. It keeps the subtree and its prior observation times with unobserved coverage. A move carries the subtree IDs, replaces an existing destination tree, and updates both ancestor chains. Renames discovered only by a later scan use ordinary path reconciliation.

The expected root revision detects concurrent writers and an older scan finishing after a watcher commit. After a conflict, read the current root revision and reconcile the affected paths again. Per-path observation clocks include tombstones and reject older observations even when a producer has read a newer root revision. Removal, move, and known directory replacement also record a boundary for descendant observations, including paths the index has never seen. Recreating a retired directory advances that boundary. A metadata refresh for the same directory keeps its boundary, so a child can be observed before that refresh and committed afterward. Clock comparisons use observation and event times, distinct from file mtime and birth time. A repeated observation that leaves the tree unchanged does not publish a revision.

## Read and query contract for #8 and #9

Open one `Read` per consistent query or map request. `roots` and `root_revision` identify available scopes and their last change. `by_path` and `entry` provide metadata and constant-result-size rollup lookup. `children`, `subtree`, `ancestry`, and `entries_after` expose hierarchical and bounded page reads without opening filesystem paths. Subtree results include the selected entry and sort by ID. Ancestry starts at the selected entry and walks toward the root. The ID cursor in `entries_after` is scoped to the root and pinned read. Inspect `completed_scan` for the last completed traversal and its issues, and check per-entry freshness and coverage for later incremental changes.

`entries_by_extension(root, extension, after, limit)` pages regular files through the SQLite index on root, extension, and entry ID. Pass the suffix without a leading dot, or `None` for No extension. The shared `file_type::extension` classifier follows #42's filename rules. Exact basename rules precede the longest registered compound suffix and the single-suffix fallback. It folds ASCII case and retains non-ASCII native spelling. `.profile`, `Makefile`, trailing dots, and an unregistered numeric ending such as `report.v1.2` have no extension. `.config.toml` has `toml`, and `backup.TAR.GZ` has `tar.gz`. Renames update the key in the same transaction as the path. Schema version 2 backfills extension keys in bounded pages from existing records and retains version 1 replay data.

The index stores apparent and allocated measures with their availability and recursive file/directory counts. For the root's byte totals, each file object with known identity contributes once, to the first fresh alias in native path order. If all aliases are stale, the first stale alias owns the contribution. Incremental file observations share the newest known object metadata among indexed aliases and retain each path's own observation time and coverage. Object metadata and a native link count can help a cleanup consumer reason about reclaimability. The stored subtree total measures attributed size.

The index stores the newest known file mtime and earliest known file birth under a directory, alongside the directory's own timestamps. Check coverage when presenting the aggregate, and use the snapshot reference time for age bands and future-time handling. Recomputing affected ancestor chains after a move, metadata change, or deletion allows either time extremum to move backward or forward.

### Memory and query limits

| Operation                                                  |                                                                                  Limit |
| ---------------------------------------------------------- | -------------------------------------------------------------------------------------: |
| Materialized root, subtree, child, or hard-link alias read |                                                                        100,000 entries |
| Indexed refresh                                            |                       100,000 observations or resulting entries, and 4,096 scan issues |
| Root list, branch report list, or ancestor walk            |                                                                             4,096 rows |
| Direct entries, extension, or commit page                  |                                                                   4,096 requested rows |
| Materialized SQL rows and indexed refresh paths/issues     | 64 MiB of text and blob values per read, or 64 MiB of paths and issue text per refresh |
| Encoded scan reports and journal                           |        32 MiB per new scan report and per branch-report or complete-commit replay page |

A materialized read requests one extra row to distinguish a full result from an
overflow. These limits return an error instead of publishing a partial tree or
rollup. An oversized write rolls back and the scheduler rejects its tickets so later
updates can proceed. The indexed scanner stops when its observation or issue budget runs out
and preserves the last committed revision. An oversized result can be read using
a smaller scope or an entry page, and replay consumers can request fewer commits
when a page exceeds the byte budget. Existing commits that individually exceed
the replay budget require a fresh snapshot. HTTP index reads return
`422 index_limit` on overflow.

Full snapshots and refreshes still need memory proportional to the selected
tree. The limits bound row counts and encoded payloads. Decoded records,
reconciliation maps, SQLite temporary data, and concurrent readers also use
memory. Ordinary indexed search streams scoped rows, ranks results
in a bounded heap, and can examine a large root to find the correct matches.

## Commit, revision, and watermark contract for #5, #6, and #7

Use one `IndexWriter` per service data directory. Submit work with a caller-assigned ticket and monotonic arrival time. Drive the shared #5 pipeline at its next deadline and on arrivals, and close and drain at shutdown. A successful writer callback commits accepted updates as one transaction and hands the resulting `Commit` to the publication stage. A no-op produces no revision. If a database operation fails, the entire transaction rolls back and the pipeline can retry the original input prefix. Publication failure retains committed records for delivery retry.

A terminal conflict, stale observation, or invalid update rolls back to that producer's savepoint. Accepted neighbors still commit in submission order. The driver returns the rejected tickets after the transaction succeeds. A coordinator can then reconcile and resubmit the rejected paths. `Index::commit` is the synchronous all-or-nothing entry point and returns the first error for the whole submitted group.

The global watermark starts at zero and advances once per meaningful transaction. Each commit contains the changed roots, each root's age reference time, and final post-images and removals by ID. A completed scan record is present when the transaction changes it. Apply the full revision atomically. If several updates in one commit touch a path, the delta represents its final committed state. A consumer can open a snapshot and read its watermark from the same `Read`, then replay `commits_after` from a later read. Replay is global and ordered. Each page includes only revisions visible to its read transaction. Consumers filtering by root still advance the global watermark across other roots' commits. A watermark from ahead of the database requires a new snapshot.

Branch refreshes publish `RootDelta::subtree_scans`. Retrieve an individual report through `completed_subtree_scan`. A whole-root refresh clears branch reports and replaces the full-scan report. Consumers discard a branch report when its entry is removed, moves, or is replaced. Snapshots overlay the branch reports on the issues from the last whole-root scan.

The journal and tombstones currently retain their history. The service can build a retention policy alongside its replay-gap and refresh policy.

## SQL and storage spans

Index SQL uses the same pinned gotel version and process runtime as the rest of zdirstat.

Edit [`sql/queries.sql`](../sql/queries.sql) to change an index query.
Choose a stable `-- name:` label and write binds as `:parameter`. The generated
Rust builder has one typed setter for each named parameter. The connection binds
those names directly in SQLite and reuses its prepared statement cache.

Run `python scripts/generate-index-queries.py` with sqlc v1.31.1 and the repository's
Rust toolchain. The script runs the pinned sqlc-gen-rust plugin and emits
`src/index/generated.rs`. Run the same command with `--check` to check for drift.
`sql` also contains the SQLite-specific setup, migration, and savepoint SQL.

Set `OTEL_EXPORTER_OTLP_ENDPOINT` to Spaniel's OTLP/HTTP origin, or set
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` to its full traces URL. Query spans appear
under the process service name (`zdirstat-cli`, `zdirstat-tui`, or `zdirstat-server`).
Statement labels come from the checked-in queries. Bind values and SQL text stay out of telemetry.

## Staged traversal and replay storage

Managed scans stage observed nodes and the pending directory queue in a
temporary SQLite file beside the index. The staging writer flushes every 1,024
observations. The compatibility reconciler opens the prior tree after traversal
and releases its read transaction before preparing the write. Native identity and directory-boundary checks still determine
which observations can be reconciled. The staging file is disposable. A failed
scan leaves the last committed index visible.

Schema version 3 stores new journal payloads in ordered chunks of up to 256 KiB.
The header and chunks are written by the same transaction as the revision.
Older journal rows retain their original encoding. The chunk endpoint can read
a revision larger than the complete-replay page budget one fragment at a time.
Rolling up a directory
streams its child records through the parent index.

The current reconciliation bridge converts staged nodes into the existing
in-memory snapshot, and the compatibility WebSocket reads complete revisions.
Those paths still have the limits listed above. The indexed TUI loads directory
pages and stored rollups through the API. Larger roots need a disk-backed
reconciler and a publication path that avoids rebuilding a complete revision.
