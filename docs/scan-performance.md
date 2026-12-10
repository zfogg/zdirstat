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
