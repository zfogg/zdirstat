# Indexed API and foreground server

```sh
zdirstat server --index --root /path/to/tree --data-dir /path/to/state
zdirstat --server 127.0.0.1 /path/to/tree --metric apparent
zdirstat --server 127.0.0.1 --tui /path/to/tree
zdirstat --server 127.0.0.1 --indexed /path/to/tree
```

Use `server --index` to run the indexer alongside the listener. Without `--index`, the server opens an existing database without acquiring a writer lease and follows committed updates from its writer. A separate `zdirstat index` process can supply scan requests, progress, and provisional frames through the local indexer bridge. Use `--index-file PATH` to select the database; both processes must select the same file.

For foreground `index` and `server`, an explicit `--index-file` selects a `.zdirstat-state` directory beside the database for process state. Pass `--data-dir` to place process state elsewhere. Without an explicit database or state directory, both commands use the scope-dependent default.

The database, state directory, and logs are excluded from scans. A scan root cannot be inside its own state or log directory: choose a separate `--data-dir` or log location so excluding internal files does not hide the requested root or its changes.

With `server --index --scan-method mft`, supported roots use the provisional
direct-MFT source. If it cannot be established, the server uses the walk
indexer on demand. A separate `index --scan-method mft` process also attempts
the direct-MFT source and makes its provisional pages and live stream available
to the server over the authenticated local bridge. For separate processes, the
server takes configured-root information from the indexer connection. On
disconnect, those roots lose refresh authority and direct-MFT views must be
reopened; any committed snapshots remain readable.

Use `--root` repeatedly to allow refreshes of several directories. The working directory is the default
refresh root. The foreground process scans on demand. A cached open renders the committed snapshot
and asks the server to catch up. An open without a cached snapshot waits for the first committed scan.
The indexed TUI opens the same committed map. Live redraw is covered by [#14](https://github.com/zfogg/zdirstat/issues/14).
Ordinary opens and `--indexed` first check the configured service for the requested path. Ordinary opens fall back to an in-process scan if it is unavailable; `--indexed` falls back to an existing local database. Add `--index-file PATH` to choose a local database explicitly. When MFT mode is selected and no explicit index file or matching default database scope exists, it reads an accessible local NTFS MFT through a socket-free, provisional query worker. It does not refresh an index or silently walk when raw access is unavailable. Without `--indexed`, `--index-file PATH` scans and updates the selected local database. With `--server`, `--indexed` opens cached data and requests catch-up. `--indexed --refresh-index` forces a full refresh before using the new committed data. Ctrl+C stops the foreground listener.

The local direct-MFT TUI opens directory pages while a separate read-only traversal calculates subtree totals. It shows provisional lower bounds at most twice per second while loading: files with multiple or unknown links count as files but do not contribute bytes until final attribution. The view validates the source and directory identity before publishing a partial update and checks visible observations against the completed traversal before applying final totals. A failed or restarted traversal immediately clears its old provisional directory totals. A protected, disposable disk stage holds traversal identities, observation digests, pending directory paths, evicted directory aggregates, and metadata for objects with multiple or unknown links; it is removed with the view. Directory aggregation and hard-link settlement use bounded memory and require sufficient temporary disk space. After a traversal finishes, directories with usable timestamp evidence carry provisional descendant age summaries; missing or future timestamps retain the partial page-based age view. The TUI does not retain a full per-file snapshot. For a local or server-backed read-only MFT view, a directory that exceeds the bounded in-memory view is re-read into a private temporary provisional index and exposed as pages, with each displayed page pinned and source-checked. Restaging requires temporary disk space and can take time; the handoff restores the nested directory when its identity can be verified and otherwise returns to the scan root. Live-following direct-MFT views also switch to this paged preview at their visible-directory limit. They subscribe before traversal, apply bounded ordered file updates after discovery, and discard and rebuild the preview on stream gaps, identity conflicts, or directory summaries that do not match the staged directory totals. Matching summaries are checked against the pinned preview and do not require a rebuild. A reconnect can return to the scan root. Direct text snapshots retain their separate entry and path limits. This does not write per-file data to a persistent index or establish an atomic live-volume snapshot.

The foreground state directory defaults to `$XDG_STATE_HOME/zdirstat/foreground` (or
`~/.local/state/zdirstat/foreground`) on Linux, `~/Library/Application Support/zdirstat/foreground`
on macOS, and `%LOCALAPPDATA%\zdirstat\foreground` on Windows. A writer holds `writer.lock`
while it owns `index.sqlite3`. Use distinct state directories for independent writers. Keep
the lock file and SQLite sidecars in place. The directory should be on a local filesystem
that supports native file locks and SQLite WAL.

The listener defaults to `127.0.0.1:8118` and `[::1]:8118`. An unavailable default IPv6 stack
leaves IPv4 serving. An explicit IPv6 bind failure or a port conflict fails startup. Use
`--address IPV4`, `--address6 IPV6`, and `--port PORT` to override the bindings.
`--port 0` assigns one available port and prints the actual listener URLs.

Connect with `--endpoint URL`, `--api-token-file PATH` and `--api-ca-file PATH`. The equivalent
process environment or launch-directory dotenv settings are `ZDIRSTAT_ENDPOINT`,
`ZDIRSTAT_API_TOKEN_FILE`, and `ZDIRSTAT_API_CA_FILE`. The `[api]` keys in the usual
system/user TOML layers are `endpoint`, `token_file`, and `ca_file`. Use
`--api-config PATH` to add a specific TOML file, such as a managed instance's settings.
Credential paths in TOML are relative to the file. Command-line and environment paths are relative
to the working directory. Precedence is CLI, process environment, dotenv, TOML, and finally the
IPv4 loopback default. Select the intended root by its absolute server path when connecting
to another host.

## Access and TLS

Loopback TCP limits access to the machine. For single-user access on a shared host, create a file
with a random bearer token and pass it as `server --token-file PATH` and as the client's
`--api-token-file PATH`. HTTP and WebSocket requests use `Authorization: Bearer …`. Restrict
the file and data directory to the service identity and intended client account. On Unix use a
private directory and mode 0600 on secret files. On Windows use a private profile directory or ACL
entries for the service account and intended client. Browser-origin requests are rejected. For
unauthenticated connections, the listener accepts only a loopback HTTP Host.

An explicit non-loopback binding requires TLS and authentication. Anyone with the bearer token
can read every committed root in that data directory, see filesystem metadata and progress, and
queue work only for configured refresh roots. Protect the token like the underlying data.
The client permits plaintext only on loopback. It validates the HTTPS/WSS server name and chain
against native trust roots or an explicitly supplied PEM CA bundle.

Supply both `--tls-cert CERT.pem` and `--tls-key KEY.pem`. The certificate file starts with the
leaf followed by its intermediate chain. HTTP and WebSocket traffic share the TLS listener.
For an encrypted PKCS#8 PEM key, use `--tls-key-password-file PATH`. An interactive launch also
accepts `--tls-key-password SECRET`. The inline value is visible to operating system process-list
and shell-history mechanisms. Prefer the file for unattended startup. One final LF or CRLF is
removed from password and token files. Keep the actual secrets in access-controlled files outside
the service definition. Managed settings store file paths in `[api]` as `tls_cert`, `tls_key`,
`tls_key_password_file`, and `token_file`. Pair validation, decryption, and token loading run
before binding either socket.

## HTTP v1

The native Rust client is `zdirstat::api::Client`. The corresponding HTTP requests and WebSocket
events use UTF-8 JSON. Paths are strings containing `unix:` followed by the hex-encoded native
bytes, or `utf16le:` followed by hex-encoded little-endian UTF-16 code units. Preserve these
strings literally when sending a root back to the service. Clients that decode to native
`PathBuf` must use a compatible path encoding. The Rust client declares its encoding in
`x-zdirstat-path-format` and receives `incompatible_paths` when the service uses the other
encoding. Generic clients can omit that header and interpret either tagged encoding. Timestamps
are decimal strings of signed nanoseconds since Unix epoch. The file component of a native
object ID is a decimal string of up to 128 bits. Entry IDs, revisions, volume IDs and byte
counts are unsigned 64-bit JSON integers.

| Method and path            | Request and committed response                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| -------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `GET /v1/status`           | Instance PID, global watermark, configured and indexed roots with per-root revision and reference time, and current provisional progress. A configured root awaiting its first scan has revision zero.                                                                                                                                                                                                                                                                     |
| `POST /v1/snapshot`        | `{"root":"<native path>"}` returns the root's map snapshot and global watermark from one SQLite read. A configured root with no committed data returns a null snapshot. An unknown root returns 404. The snapshot includes whole-root and branch scan reports for clients applying later deltas.                                                                                                                                                                           |
| `POST /v1/query`           | `QueryRequest` contains a root, optional global watermark and a tagged query. Its result contains the pinned watermark, matching `IndexedEntry` values and an optional next entry ID.                                                                                                                                                                                                                                                                                      |
| `POST /v1/directory`       | Page direct children with a recursive rollup and pinned watermark. Use `after` or `before` cursors to navigate.                                                                                                                                                                                                                                                                                                                                                            |
| `POST /v1/commit-chunk`    | Fetch a bounded journal fragment by revision and ordinal.                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `POST /v1/semantic-replay` | Page semantic events for one retained chunked journal revision.                                                                                                                                                                                                                                                                                                                                                                                                            |
| `POST /v2/semantic-replay` | Page semantic events with bounded fragments for large scan-issue messages.                                                                                                                                                                                                                                                                                                                                                                                                 |
| `POST /v1/type-summary`    | Read revision-pinned browse-scope file type cohorts and byte-age aggregates.                                                                                                                                                                                                                                                                                                                                                                                               |
| `POST /v1/type-members`    | Page complete native member identities and ancestry for selected cohorts at the pinned watermark.                                                                                                                                                                                                                                                                                                                                                                          |
| `POST /v1/search`          | `SearchRequest` contains a ranked query, page limit, optional cursor and optional catch-up flag. The result contains the revision, age reference, ranked hits and optional next cursor.                                                                                                                                                                                                                                                                                    |
| `POST /v1/refresh`         | Request a configured root using the snapshot request shape. Returns `queued` or `already_pending` (202), `fresh` (200), or `busy` (429). An out-of-scope root returns 403. Follow status or the stream for progress.                                                                                                                                                                                                                                                       |
| `POST /v1/reconcile`       | Reconcile a configured root after a mutation. The request includes the native `root` and an optional native `path` strictly below it. A path request re-observes that name or a containing branch, including deletion and atomic replacement. Omitting the path requests a full root scan. Returns `complete` after the commit and publication, `busy` if admission was unavailable, or `still_running` when the 20-second wait expires. An out-of-scope root returns 403. |
| `GET /v1/stream?after=N`   | WebSocket upgrade and global journal subscription after revision N.                                                                                                                                                                                                                                                                                                                                                                                                        |

`POST /v1/scoped-snapshot` accepts `root`, `scope`, and an optional global
`watermark`. When supplied, a different current watermark returns HTTP 409
`watermark_changed`; otherwise the response contains a same-read watermark and
the scoped snapshot. Older servers can ignore the optional field, so clients
that require a pinned result must compare the response watermark themselves.

For a single root, `POST /v1/root-query` accepts `root`, its committed `revision` from
`/v1/status`, and the same `query` as `/v1/query`. Each page checks that root revision in the
same database read and returns the global watermark observed by that read. Commits to other roots
may advance that watermark; a change to the requested root returns HTTP 409. This fence does not
provide a common snapshot across different roots. `POST /v1/root-sorted-directory` applies the
same `root` and root `revision` fence to sorted directory pagination (taking the same sort,
metric, cursor, and limit fields as `/v1/sorted-directory` and returning a `SortedDirectoryPage`
whose `watermark` is the observed global watermark). `POST /v1/index-report` accepts the same
`root` and root `revision` and returns scan times, issues, and the observed global watermark under
the same root-revision check.

The `query.op` value is `entry` with `id`, `by_path` with `path`, `ancestry` with `id`,
or `page` with `after`, `limit`, and `filter`. Ancestry starts with the hit and walks toward
the root. Pages range from 1 to 512 entries in ascending ID order. The filter is
`{"kind":"all"}`, `{"kind":"no_extension"}`, or `{"kind":"extension","suffix":"<native suffix>"}`.
Pass the prior page's `next` as the exclusive `after` and its watermark as the next request's
expected watermark. A changed watermark returns 409 with `watermark_changed`. Restart the
query across all affected roots. [The index read contract](index.md) describes data and scope.

`/v1/search` runs the same matching, sorting, candidate filtering and paging as the
read-only local index adapter. The request fields are `query`, `limit` (1 to 1000),
`cursor` (null on the first page), and optional `catch_up` (defaults to false).
The query contains `view` (`search`, `locate`, or `list`), `text` and optional
`scope` using the native path string encoding, `metric` (`allocated` or `apparent`),
and `filters`. The returned `next` binds the query to its committed revision.
Restart from the first page on `409 watermark_changed`. With `catch_up` on a first
page, the server queues eligible configured roots after reading. A configured scope
awaiting its first scan returns `503 first_scan`. Dropping the request cancels the
ranked read at the next cancellation check. [Query semantics and CLI options](indexed-search.md)

## WebSocket v1

Clients that support bounded semantic replay can subscribe with `semantic=true` (Rust:
`subscribe_semantic`). An oversized format-3 journal revision is announced as
`{"type":"commit_paged","revision":N}`. Fetch `POST /v1/semantic-replay` with
`{"revision":N,"ordinal":0,"cursor":null}` and then follow each returned `next` cursor,
incrementing `ordinal` for each page. Each response
echoes the revision and a consecutive zero-based `ordinal`, and carries root, entry, reference,
scan-begin, scan-issue, scan-end and root-end events. A page may contain no events while the
decoder locates the removal list. Only an explicit end event together with `next: null`
completes the revision. Apply all its events atomically, then acknowledge the revision.

Pages are limited to one MiB on the wire. The v1 endpoint limits a single encoded journal item
to one MiB; if a writer-valid issue exceeds that limit, it returns `422 index_limit`. The v2
endpoint accepts the same request and emits large issue messages as `scan_issue_begin` with
native `path`, `kind` and `message_bytes`, followed by `scan_issue_chunk` events containing a
zero-based byte `offset` and hexadecimal `data_hex` (at most 64 KiB decoded), then
`scan_issue_end`. Messages up to 64 KiB remain `scan_issue` events. Validate scan nesting, contiguous
offsets, exact total length and UTF-8 across chunk boundaries before applying the revision.
The writer limits the entire encoded scan report to 32 MiB (33,554,432 bytes), including all
issues and metadata, so a valid individual `message_bytes` is strictly less than that number;
v2 rejects larger declarations before reading the message. Consumers should enforce the same
bound rather than allocating from an untrusted declaration. The Rust client limits both v1 and
v2 semantic replay HTTP response bodies to one MiB before JSON decoding.
The server also validates UTF-8 incrementally and reports corrupt journal data as an error.
If replay fails, discard the unfinished revision without acknowledging it and resnapshot or
report the view unavailable. A cursor is authenticated, bound to its revision, endpoint version
and page ordinal, and can be retried
idempotently while the journal remains available. It expires when the server restarts; restart
the revision from its beginning. Journal revisions are currently retained rather than pruned.
The paged stream waits up to 120 seconds for acknowledgement; `replay_progress(revision,
ordinal)` renews that deadline for strictly increasing completed page ordinals without
acknowledging the revision. Semantic streams send at most one unacknowledged revision at a time;
legacy streams retain their existing multi-frame window.
Missing or legacy non-chunked oversized journals still require a resnapshot. The existing
writer constructs full change vectors, so bounded replay does not bound producer memory.

Load a snapshot and retain its global watermark. Subscribe with `after` equal to that watermark.
`{"type":"ready","watermark":N}` reports the database watermark on connection. Apply each
`{"type":"commit","commit":{...}}` atomically, and advance the resume watermark only after
applying it successfully. A commit for other roots still advances the global watermark.
After receiving and validating a complete commit frame, send `{"ack":N}` with its revision.
This is a cumulative receipt acknowledgment. Resume from the last **applied** revision.
For example, if a client acknowledges revision 5 and has applied through revision 4,
reconnecting with `after=4` delivers revision 5 again. The Rust `Subscription::recv` acknowledges
ordinary commits automatically; `recv_deferred` requires an explicit acknowledgement after
application. Paged commits always require explicit acknowledgement.
Each commit contains changed roots, entry post-images and removals, a reference time, and
changed scan reports. The whole-root report replaces earlier whole-root and subtree reports.
Discard branch reports whose entry is removed, moved, or replaced. Overlay the surviving
branch reports in completion order, starting with the whole-root issues.

`{"type":"progress","roots":[...]}` is a coalesced view of provisional refreshes. Progress
does not change the resume watermark or imply a write committed. A connection starts with the
current progress view. When available, a root's optional `loading` object has a `kind`,
`completed` count and nullable `total`. `files` counts sized files over files discovered
so far in the current pass; `mft` counts volume-wide records separately. A resumed managed
walk starts a new pass count. Older peers may omit `loading`.
Reconnect from your last applied revision after disconnection. A
`resnapshot` event followed by close means the resume point is ahead, a journal revision is
missing, replay is over 2,048 revisions behind, or the next commit exceeds 16 MiB in the journal
or on the wire and bounded semantic replay is unavailable. Open a fresh
snapshot in those cases. Also resnapshot if the client observes a nonconsecutive revision.

To request a new full-root scan even when the existing index is fresh, send the usual root
request to `POST /v1/refresh/force`. A successful 202 response contains a `generation` and service `instance` ticket;
429 means no forced scan could be admitted. Subscribe with `preview=true` before making the
request and show only provisional frames with that generation and instance. Each frame has a base revision;
discard it if the applied revision differs. A `snapshot: null` frame invalidates that preview,
including on fallback or failure. Poll `POST /v1/refresh/force-status` with the ticket until it
reports `complete` with a watermark or `failed` with a message. Completion means the scan
attempt and commit finished; inspect snapshot coverage and staleness before treating it as
complete filesystem evidence. Tickets are held in bounded memory, can expire after later
requests, and are invalid after service restart. Revalidate the ticket before accepting preview
frames after reconnecting; a missing ticket requires a new request.

Preview frames are optional, bounded, and provisional. They do not advance the journal or
authorize cleanup. Clients that omit `preview=true` continue to receive the original committed
stream. A preview limit or unavailable preview is reported separately from scan failure.

The SQLite journal carries replay without an in-memory payload queue per client. A stream pauses
delivery at eight unacknowledged revisions or once unacknowledged frame bytes reach 512 KiB.
The frame crossing that threshold can take the total above it, up to the per-frame limit.
The service closes a
connection after ten seconds without acknowledging its oldest outstanding frame, or after a
socket write blocks for two seconds. Streams use a ping/pong heartbeat and have bounded
connection admission. The index writer's publish callback advances a monotonic gate only for
successful commits. A commit can be read by HTTP before its scheduled WebSocket publication
and the snapshot watermark still includes that transaction. Each stream starts delivering as
soon as the commit is eligible, then spaces sends by the shared minimum interval, including
during replay. See [batching](batching.md) for write and publication scheduling.

## Runtime integration

The managed runtime and the foreground process use the same `WriterLease`, `Api`,
`ListenerConfig`, `BoundApi`, and client. Acquire the lease before opening the index, provide
canonical configured roots and nonblocking admission through `api::Refresh`, and call
`Api::publish` from the `IndexWriter` publication callback. Send provisional progress separately
with `Api::progress`. Validate listener settings and bind before reporting readiness.
`BoundApi::addresses` and `BoundApi::scheme` expose the effective listeners. Supervisors can call
`Client::status` and compare its PID to the process they started. Pass a shutdown future to
`BoundApi::serve` and drain the managed writer under the runtime's supervision.
Service install and watcher policy are covered by [#6](https://github.com/zfogg/zdirstat/issues/6).

## Staged indexed selections

A selection session covers one indexed root and a required global watermark. `POST
/v1/selection/start` takes `root`, `root_identity` and `watermark` and returns an opaque session ID.
Append frozen `{path, object, kind, created}` marks with `/v1/selection/append`, passing the expected
`offset`; each request accepts up to 512 marks and commits atomically. Batches are staged in a private
temporary SQLite file beside the index, so the total number of marks does not need to fit in server memory. Repeating
an accepted offset is rejected; clients must restart the session if they cannot determine whether an
append succeeded. Duplicate paths are rejected. Close abandoned or completed sessions with
`/v1/selection/close`; sessions expire after 30 minutes of inactivity, and the server admits at most
64 sessions. Expired staging files are removed on session creation, access to that session or server shutdown.
Restarting the server discards sessions.

`/v1/selection/finish-page` freezes the marks and resolves them incrementally. Send `session`,
`offset: 0` and `limit` (at most 512), then follow `next`. Only the final page returns `result`, which
contains counts, unresolved count, and indexed apparent and allocated totals. Retrying the most recent
request with the same offset and limit is idempotent. A failed or cancelled page does not advance the
cursor; a changed watermark returns HTTP 409. Do not publish totals or a review before the final result.
The older `/v1/selection/finish` is a synchronous convenience and can time out for large selections.
Outermost marked paths contribute once; their existing index attribution
accounts for hard links. These are indexed usage figures, not reclaim estimates. An unresolved identity
makes `identities_resolved` false and totals partial. `/v1/selection/page` accepts `session`, `offset`,
and `limit` and returns bounded pages of marks with the matching indexed entry and its ancestry to the
root, or an empty entry for an unresolved mark. Every page repeats `identities_resolved`. Do not treat
partial evidence as an actionable review: even a complete indexed result requires the cleanup workflow
to independently review and revalidate filesystem identities and scope. Each append, finish and page
checks the watermark; a changed index returns HTTP 409 and the client must start again.

`/v1/selection/inventory` streams the selected union after a successful finish. Pass `session`,
`after: null` and `limit` initially; follow each returned `next` until `complete` is true. A request
scans at most 512 index entries, so an empty page can still have a continuation. Results are ordered by
entry ID, contain the original indexed metadata, and identify the outermost selected owner for each
member. Overlapping selected directories and their children appear once. Selection identity pages
supply the selected roots and their ancestry back to the indexed root. Retrying the most recent request
with the same cursor and limit returns the same page; another cursor or a restart requires a new session.

Each inventory request checks the pinned watermark. A changed watermark returns HTTP 409; an unresolved
mark, stale or incomplete subtree, unsupported entry kind, missing object identity, cross-volume member,
or broken ancestry returns HTTP 422 with `selection_incomplete`. On any error discard the partial
inventory and do not construct a review. A terminal `complete` page certifies the indexed inventory was
traversed, not that filesystem execution is safe: retain evidence in bounded disk-backed storage and
perform the cleanup workflow's independent review and live filesystem revalidation.

`/v1/selection/measured-inventory` accepts the same request and returns the frozen `page` plus
supplemental allocation and link measurements for entries whose indexed evidence is missing. The
service measures only a configured root, verifies the native root and each measured identity, and
uses at most 15 filesystem workers. Unreadable or changed entries have no supplemental measurement.
The measurements are current preview evidence; they do not alter the pinned inventory or grant
authority to delete. The most recent inventory page can be requested with the same cursor and limit.

## Ranked file-type sessions

`/v1/type-session/start` takes `root`, `browse_id` and `watermark` and returns a session and the pinned
watermark. `/v1/type-session/build` takes `session` and an initially null `after` cursor. Follow `next`
until `complete` is true; a step reads at most 512 index entries and the most recent identical step can
be retried. No cohort result is exposed until the build completes. The final `summary` contains the
browse entry, root reference time, observed file total and both age summaries. Cohorts are aggregated in
a private SQLite file beside the index; resident memory is bounded independently of the number of files
and distinct extensions. The returned coverage and byte values retain the index's attribution rules.

`/v1/type-session/rank-start` takes `session` and `spec` containing `metric`, `sort` (`type`, `count` or
`size`), `search`, mutually exclusive `after` and `before` type-key anchors, `last`, and a `limit` of 1 to
512. It returns a rank token. The type sort is native-key ascending; count is descending; size is
descending by the selected metric, with known values before equally sized partial values and unknown
values last. All ties use native-key order. Search uses lowercase matching on the escaped UTF-8 label or
an unambiguous MIME hint from the pinned MIME database.

Call `/v1/type-session/rank` with `session`, `token` and initially `offset: 0`; follow `next_offset`
until `result` appears. Intermediate progress does not contain a partial window. The most recent step,
including its completed result, can be retried unchanged. The result has `cohorts`, `next` and `previous`
exclusive anchors; `before` and `last` return results in forward display order. Starting another rank
supersedes the prior token, keeping token state bounded. `/v1/type-session/lookup` takes up to 512 keys
and returns one `{key, cohort}` row per input key in input order, using null for a missing key. Lookup
is independent of the visible rank or filter.

All build, rank and lookup requests check the pinned watermark; a changed index returns HTTP 409. An
expired, closed or unknown session and a superseded rank token return distinct HTTP 404 codes. Sessions
expire after 30 minutes idle, are capped at 64 concurrent sessions, and are discarded on server restart.
Close a session with `/v1/type-session/close`. Keep the panel unavailable or pending until the complete
ranked result has arrived, and discard partial work when the scope or revision changes.

## Indexed candidate report sessions

`/v1/candidate-session/start` takes `root`, `watermark`, and optional `rules` with `large_bytes`,
`temporary_age_secs`, and native-path `exclusions` expressed as `[{path}]`. Discovery evaluates the
whole source root so that sibling markers, inherited context and hard-link evidence match the local
report. It stages data beside the index. Scan issues are overlaid in the same order as indexed snapshots;
missing root scan evidence or legacy issue reports exceeding the index's 32 MiB/4,096-report limits
return HTTP 422 `candidate_evidence_unavailable`. The session never substitutes an empty issue list.
Existing report blobs are decoded at session start within those limits; two starts can decode at once.
Cancellation is checked between reports, issues and ancestor checks; decoding an individual bounded
blob is not interruptible. Overlay replacement uses ancestor lookups instead of repeatedly scanning all
prior issues. Effective issue paths are spilled to disk, and ancestor resolution runs in bounded build
steps.

Call `/v1/candidate-session/build` with `session` and `step: 0`, then follow `next_step`. Each step
processes at most 512 issues or index/stage rows through issue resolution, ingest, top-down rule and
context evaluation, bottom-up grouping, and candidate emission. No candidate report is exposed before
completion. The final summary carries the global watermark, root revision, original root entry, reference
time, actual root coverage, a `has_scan_issues` flag and candidate count. A completed report can still have partial filesystem
coverage; incomplete branches do not become whole-directory proposals. The most recent identical step,
including completion, can be retried. A changed watermark returns HTTP 409 and invalidates the session's
results.

`/v1/candidate-session/rank-start` takes `session` and `spec` with `group`, optional native `scope`,
mutually exclusive `after` and `before` candidate IDs, `last`, and `limit` from 1 to 512. A null group
lists top-level candidates; a group ID lists all descendant candidate rows. Scope filters the full-root
report without changing group ownership. At the scoped top level, a candidate whose full-root group lies
outside the scope is displayed; descendants of an in-scope group remain under that group. `/v1/candidate-session/rank` takes the returned token and
`offset: 0`, then follows `next_offset` until `result` is present. Results are in native path order and
contain `candidates`, `next`, `previous`, and the complete filtered `total`. No partial window is exposed.
`/v1/candidate-session/lookup` takes up to 512 IDs and optional scope, returning one ordered row per ID
with a null candidate for a missing or out-of-scope ID. Candidate evidence includes the original indexed
entry and links, reasons, context, grouping rule and marker, age, candidate coverage and root-wide
hard-link consistency. Use the candidate coverage field rather than inferring completeness from a page.
Fetch ancestry with the existing watermark-pinned query endpoint when needed.

`/v1/candidate-session/search-start` accepts a `spec` containing the existing indexed `query`, an
optional `after` candidate/entry ID and page limit. Follow `/v1/candidate-session/search` progress using
its token and offset until the result arrives. Category filters and category sorting use the completed
report's exact candidate membership, including collapsed members; search hits include root ancestry.
The same query matching, filtering and ranking rules apply as for indexed search. A new search supersedes
the previous search token, independently from candidate ranking and estimation.

For indexed reclaim estimates, `/v1/candidate-session/estimate-start` creates an estimate token. Append
selected candidate IDs with `/estimate-append` using sequential `offset` batches of at most 512, then
call `/estimate` from `step: 0` until `result` is present. Exact repeats of the most recent append and
step are safe. The server deduplicates overlaps, stages selected hard-link objects on disk, uses all-root
link-consistency evidence, and returns the same known/partial/unknown allocated-byte semantics as the
local report. Out-of-root hard links can reduce estimated reclaim to zero. An unknown candidate ID is an
error. A new estimate supersedes the previous token. Estimates remain observations, not cleanup
permission; review must independently revalidate the live filesystem. Each estimate is scoped to its
source root; do not sum estimates across roots without deduplicating overlapping paths and objects.

Build, rank, search, lookup and estimate operations require the original watermark and do not expose
partial results as complete. Expired sessions and superseded tokens have distinct HTTP 404 codes;
invalid inputs return 400. Sessions expire after 30 minutes idle, are capped at 64 simultaneous reports,
and are removed with `/v1/candidate-session/close` or server shutdown. Page requests rescan the staged
report in bounded steps, so latency grows with report size even though memory does not.

The experimental direct-MFT API advertises configured scopes at `GET /v2/mft/roots`. Its directory
pages are provisional and carry a process-scoped instance identifier. `POST /v2/mft/verify` accepts
the root and instance and checks the worker's established root identity and continuity checkpoint;
a changed checkpoint or replaced instance is rejected. Startup status and the stream ready frame
also report `continuity`: `fenced` requires a continuity proof, `observed` means only best-effort
change detection, and `unknown` makes no claim. Older advertisements default to `unknown`. A
fenced worker requires independent proof; an observed worker uses pinned-volume and identity
checks plus a watcher, but may miss changes. Text snapshots surface that limitation as a scan issue.
The managed service and foreground indexed server attempt this backend for eligible MFT roots,
and use the walk index when it is unavailable. Observed continuity remains provisional: a watcher
can miss a change, and polling detects a reported change only after the next successful check.

`GET /v2/mft/stream` upgrades to a WebSocket using the same authentication and origin rules as the
other API routes. The first client message is the JSON body accepted by `/v2/mft/verify`. A `ready`
frame identifies the instance and requires a fresh directory snapshot. Subscribe before loading
pages, buffer subsequent events during that load, and deduplicate observations by entry ID. Each
`batch` event carries a monotonically increasing sequence, provisional entries and coalesced
provisional directory totals; the first
sequence may be greater than one for a late subscriber. A sequence gap, `resnapshot` frame,
`invalidated` event, unexpected disconnect, or instance change requires discarding the provisional
view and starting again. `finished` marks the end of initial discovery, not a durable revision or
proof that future filesystem changes will be observed. The connection remains open and the server
checks the source periodically, sending `invalidated` if its provisional view can no longer be used.
Older servers close after `finished`; the TUI falls back to periodic verification for those peers.
The server bounds each batch and disconnects lagging
clients rather than silently dropping observations. `Client::subscribe_direct_mft` validates the
instance, batch sequence, scope and provisional coverage; callers must still buffer and reconcile
the initial snapshot. The live-server TUI selects this adapter when the service advertises a
matching direct scope. It buffers ordered updates within bounded item and byte limits, coalesces
compatible observations of the same identity, and materializes the view at most twice per second.
An identity conflict, unverified change, buffer overflow, or stream failure invalidates the provisional view.
Explicit existing-index
mode reads direct directory pages without starting a background scan. A forced refresh consumes the
reserved stream into temporary, paged preview databases and does not preload earlier observations.
The TUI clears an invalidated preview and retries with a fresh source generation, with bounded
backoff. The live-server text CLI reads a bounded provisional tree through directory
pages while checking the stream. It applies bounded post-discovery file updates received while
loading; conflicting identities, excessive buffered updates, or a newer update during final
materialization require a fresh snapshot. The client retries an invalidated snapshot at most twice,
discarding the earlier attempt and resetting its loading progress. Its current limits are one million entries and 256 MiB
of native paths. Stream delivery and filesystem notifications do not prove atomic live continuity.
Aggregation runs separately from the stream reader, so invalidation can cancel an in-progress build.
Cancellation is cooperative; sorting and final snapshot construction finish their current operation first.
After the requested tree has been read, its text snapshot attributes each verified filesystem
object to one lexical hard-link path. Conflicting observations invalidate the attempt; all
resulting totals remain provisional.
The direct worker supervisor can restart a failed source with a fresh instance while retaining an
unavailable advertisement during recovery. A fenced source factory requires independent
continuity evidence; supervision and filesystem notifications do not establish that evidence.
An observed candidate distinguishes a still-running startup from a failed probe; only a ready
candidate is adopted, without reopening its pinned root. Managed startup can retire an exact legacy
root only after a complete direct traversal with complete metadata and independently fenced continuity.
The currently available observed source does not establish that fence, so the legacy index is retained;
ambiguous overlaps remain on walk. Retirement preserves other roots' journal records and inserts a
replay gap so connected clients resnapshot.
`POST /v2/mft/restart` accepts an exact root and current source instance, and returns a bounded
ticket. `/v2/mft/restart/status` reports pending, failure, or a new verified instance. Only one
restart per root is admitted at a time. A ready ticket means the source is ready; it does not
mean a scan has completed or that a committed index revision exists. Tickets expire on service
restart or bounded-history eviction.
The ready ticket reserves the restarted source's first WebSocket receiver for 30 seconds. Its
holder supplies `restart_ticket` in the stream opening message; other subscribers cannot start
that source's scan first. The reservation is single-use and expires if it is not claimed.
An already-open live direct TUI switches to the walk index if its direct candidate is withdrawn.
It clears the provisional MFT view first and resolves the selected directory path in the walk
index, without reusing an instance-scoped MFT ID. The walk live
feed switches to paged indexed reads when the root exceeds the live snapshot limit, after resolving
the requested directory against the walk index.
