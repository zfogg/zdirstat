# Foreground scan pipeline

The foreground scanner enumerates directories on a discovery pool and sends paths to a separate metadata pool. Directory work is prioritized in bounded bursts so discovery can descend while file sizing continues. The queued path storage is bounded to approximately 1 GiB and the results channel is bounded separately. Discovery pauses when the queue fills; sizing continues draining it. Directory identity is checked before observations are published and again at completion. A replaced directory discards its provisional subtree. The indexed staging scan retains its existing disk-backed traversal.

Progress shows regular files sized over regular files found so far. The denominator can grow while directories are still being searched; the bar is not an estimate of the proportion of the whole filesystem already scanned. Once traversal finishes, the label changes to preparing the map while snapshot accounting runs. Failed observations remain visible as scan issues and incomplete coverage. Redirected stderr does not receive progress control characters.

## Dust comparison

[Dust v1.2.8](https://github.com/bootandy/dust/tree/v1.2.8) is a binary rather than a reusable scanner library. Its walker uses parallel `std::fs::read_dir` tasks and its Windows fast path avoids opening normal files. Dust's source documents that the shortcut does not retain real file IDs and can count hard links more than once. zdirstat uses the same parallel traversal building blocks but retains its handle-based identity, link count, allocation, sparse/compressed-file, and partial-error observations. See [issue #2](https://github.com/zfogg/zdirstat/issues/2).

On Windows 10.0.26300, NTFS, Ryzen 7 5800X (8 cores / 16 logical processors), a disposable warm-cache tree contained 80 subdirectories and 20,000 seven-byte regular files. Three samples per scanner were interleaved; the rg samples were collected separately. Times include CLI startup and output to a redirected sink:

| Program                                            | Seconds             | Median |
| -------------------------------------------------- | ------------------- | ------ |
| Dust 1.2.8, `-P -s -n 1`                           | 0.463, 0.536, 0.435 | 0.463  |
| Previous zdirstat release, `--metric apparent`     | 2.636, 3.122, 2.164 | 2.636  |
| Parallel zdirstat release, `--metric apparent`     | 2.895, 1.931, 1.105 | 1.931  |
| `rg --files --hidden --no-ignore` (discovery only) | 2.346, 1.211, 2.094 | 2.094  |

The samples varied substantially while Windows tests and a Linux build were also running; they are not cold-cache measurements or a full-drive benchmark. An independent filesystem sum and zdirstat both reported 140,000 apparent file bytes. Dust reported 8,016,608 bytes, which includes 7,876,608 apparent bytes for the 81 directory entries. This fixture contains no hard links, sparse files, inaccessible paths, or compressed files; those semantics are verified by scanner tests rather than the timing comparison.

On the same Windows host, a later warm-cache 20,000-file run compared the snapshot bulk-index change with a 256-result foreground batch, using nine alternating scanner-only samples per build. The median in-process snapshot time was 1.117 seconds with 32-result batches and 0.835 seconds with 256-result batches. An interleaved full-CLI run during concurrent activity had medians of 1.316 seconds for Dust, 2.283 seconds for the snapshot-only CLI, and 2.107 seconds with the larger batch. These loaded, variable samples do not establish Dust parity; both zdirstat versions retain file identity, link, and allocation observations.

The ID-assignment change orders a valid parent-first tree by sorted sibling names instead of repeatedly comparing full paths. It retains the original full-path sort for unexpected tree shapes and for refreshes with few new entries. On the same fixture, a later warm-cache comparison used release builds of `main` at `d76ca156` with and without this change, randomized the order each round, and redirected output. Eleven of twelve planned rounds completed; the run stopped when the candidate exceeded four seconds during concurrent builds:

| Program                          | Seconds                                                                     | Median |
| -------------------------------- | --------------------------------------------------------------------------- | ------ |
| Dust 1.2.8, `-P -s -n 1`         | 0.885, 1.360, 0.572, 0.416, 0.993, 0.725, 0.378, 0.289, 0.696, 0.746, 0.890 | 0.725  |
| Previous `main`, apparent bytes  | 2.969, 2.284, 2.151, 2.308, 2.323, 2.450, 3.960, 3.133, 3.464, 3.670, 3.302 | 2.969  |
| Tree-ordered IDs, apparent bytes | 1.880, 1.834, 1.837, 1.998, 1.156, 3.610, 2.932, 2.985, 2.238, 2.196, 4.053 | 2.196  |

The paired median candidate-to-baseline ratio was 0.803. These samples show a useful improvement under this load, but their variation and the remaining difference from Dust do not establish parity or cold-cache performance.
