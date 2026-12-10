# Reviewed cleanup

Use `zdirstat cleanup --candidates PATH` to discover filesystem cleanup candidates and `zdirstat cleanup` to review an explicit selection.

```sh
zdirstat cleanup --root ./project --path target --path logs/old.txt
zdirstat cleanup --root ./project --path target --execute
zdirstat cleanup --root ./project --path target --permanent --execute
```

Paths are native absolute or relative to the scan root. Omit `--root` to use the working directory. The plan shows native paths, candidate reasons where available, coverage, and the exact members of whole-directory targets. It removes overlapping descendant marks and keeps distinct hard-link names. The combined filesystem estimate counts allocated bytes once per object and requires all known links to be selected. Trash moves do not free those bytes until the items are emptied.

Preview is the default. With `--execute`, the CLI displays and flushes the plan before reading the confirmation phrase from stdin. Enter `TRASH` for OS Trash or Recycle Bin, or choose `--permanent` and enter `DELETE PERMANENTLY`. A blank line, EOF or a different phrase cancels. The CLI reports each target, paths removed from the source, and any refresh errors. An unresolved target makes the execution exit nonzero, including when another target succeeded.

Each affected local root is rescanned. For a root also served by the index, add `--refresh-index` to run a full reconciliation through the configured API. Reconciliation runs after any earlier scan of the root and confirms completion after committing and publishing. If the scan takes longer than the API wait limit, the CLI reports that reconciliation is still running. A live view can follow the root's progress and apply ordered commits, then verify the affected paths in the updated snapshot. A completed progress phase alone is insufficient because an earlier scan may also have finished. The executor uses local scan evidence for filesystem targets. Indexed filesystem paths with unverified host provenance can be reviewed as blocked marks by the TUI host.

## Bounded indexed review

The indexed review adapter keeps staged marks, the complete selected union, and per-name outcomes in a private temporary SQLite database. Hosts page targets and members rather than materializing a whole selected directory. The selection session must remain open through confirmation and execution so the executor can check its pinned revision again. Close the session after execution or cancellation.

For mixed path and Types selections, `IndexedMarks` accepts bounded pages at one root and revision and pages unique marks for staging. `append_type_members` consumes each page from the type-members API without collecting the cohort, and checks that entry IDs and native paths remain one-to-one across pages. The store retains different hard-link names, deduplicates identical path identities, and rejects a whole input batch if identity evidence conflicts. Each append supplies its source root and watermark; mismatches and paths outside the root are rejected.

Only a host that tracks a source as native may capture `NativeCleanupRoot` and supply it to `IndexedReview`. Indexed or remote sources without that proof remain blocked, including loopback connections whose origin is unknown. Capturing the root checks its current native identity without scanning its descendants. An empty response keeps the default No choice. The matching mode phrase authorizes only a complete local review, and execution rechecks the staged session, root, parent identities, names, and directory contents.

`IndexedCleanupResults` pages target outcomes and name states. `Changed` records a confirmed source removal. `Uncertain` records a name for which an operation was attempted but its completion could not be recorded, so a caller can refresh and inspect it. A result without an outcome was not reached. A refresh is requested after an attempted mutation, including a partial failure. Forward and reverse page methods let a worker-backed review navigate without accumulating an unbounded cursor history. Indexed byte totals are observed usage; `IndexedReview::reclaim_estimate` separately revalidates local evidence and computes a hard-link-aware allocated-byte estimate in the disk-backed store. Run that calculation on a worker.

The shared `IndexedCleanupReview` presents one bounded page and emits worker requests for pages, mode changes, and confirmation. Construct it from the frozen `IndexedReview` on the worker; this derives the pinned revision, target count, and provenance block from the plan. Each response must echo its review and request identifiers, revision, page offset, total, and boundaries. Target rows are constructed from reviewed evidence with a visible reason; result and name rows derive their status from the recorded outcome. A revision change blocks the review, and confirmation starts with No before requiring the selected mode's phrase. A mixed Docker selection is shown and blocked until the host can review and confirm the complete mixed scope. The host owns worker cancellation, closes the staged session on every exit, and waits for an execution already started to finish its refresh.

## Docker

```sh
zdirstat cleanup --docker-list --docker-context dev
zdirstat cleanup --docker-context dev --docker-object volume:unused-cache --permanent
zdirstat cleanup --docker-context dev --docker-object volume:unused-cache --permanent --execute
```

Docker operations are permanent. The plan retains the exact image or container ID or the volume name with its creation identity, scoped to the discovered context and daemon. The executor repeats inventory and dependency checks before each deletion. It uses Docker's non-force remove operation for one object at a time and leaves anonymous volumes and parent images outside container or image removal. Estimates come from Docker's inventory.

## Revalidation boundaries

Cleanup refuses scan roots, volume boundaries, archive members, symlinks, reparse points and directories with unverified identity, contents or coverage. A whole-directory review freezes the known names. Changes observed at confirmation block that target. Permanent Unix removal checks each name through no-follow parent descriptors and removes directories only when empty. Windows permanent removal acts through a verified file handle.

Native Trash accepts a pathname. It provides no atomic compare-and-move for an object or directory manifest. The executor rechecks the manifest immediately before invoking it, and reports platform failures without a permanent fallback. Concurrent edits during the OS call can affect which content moves. Unix name removal and Docker volume deletion also lack an atomic compare-and-delete for the leaf identity. Docker enforces its own current dependency checks when it receives the request.

On macOS, Trash uses NSFileManager so it also works in SSH sessions. Finder can restore an item by moving it out of Trash.

## Disposable checks

Run `cargo test --locked --test cleanup` for selection, revalidation, and CLI coverage and `cargo test --locked --test api confirmed_cleanup_refreshes_the_committed_map_for_live_subscribers` for live refresh. The native Trash smoke test is `cargo test --locked --test cleanup -- --ignored`. For Docker, set `ZDIRSTAT_TEST_DOCKER_CONTEXT` to a disposable engine and provide a local shell image via `ZDIRSTAT_TEST_DOCKER_IMAGE` if BusyBox 1.37 is unavailable. Run `cargo test --locked --test docker_inventory -- --ignored`.
