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

## NTFS MFT comparison

On WSL2 Linux 6.18, an AMD Ryzen 7 5800X with 16 visible CPUs and 31 GiB RAM scanned a warm, disposable 64 MiB NTFS image mounted through ntfs-3g 2021.8.22. The test root held 20 directories and 5,000 files of 1,024 bytes each; it had no sparse or compressed files. Four interleaved optimized runs of `scan_compare` measured the snapshot provider only, without rendering:

| Provider         | Seconds                        | Median |
| ---------------- | ------------------------------ | ------ |
| Parallel MFT     | 0.0307, 0.0302, 0.0273, 0.0245 | 0.0288 |
| Native traversal | 0.2044, 0.1419, 0.1390, 0.1248 | 0.1405 |

Both produced 5,021 entries, 5,120,000 apparent bytes, and 20,480,000 allocated bytes. At the time both reported complete coverage; live MFT scans are now marked partial because journal continuity is not established. Four warm end-to-end CLI runs including map rendering had medians of 1.0991 seconds for MFT and 1.2898 seconds for native traversal. Dust 1.2.7 with `--apparent-size --depth 0` took a median 0.2733 seconds, but outputs a ranked summary and counts directory bytes, so its time and total are a traversal reference, not an equivalent map comparison. These are warm small-image measurements, not cold or full-volume results. Reproduce the scan-only comparison with `cargo run --release --locked --example scan_compare -- PATH` and a readable NTFS backing device.

A later scoped-directory-index implementation, before eliminating a duplicate target-record read, measured MFT at 2.5842, 1.9076, 2.2667, and 3.2943 seconds versus walk at 2.6443, 0.4955, 0.4258, and 0.4111 seconds on the same 5,021-entry root under concurrent load. Both reported 5,120,000 apparent and 20,480,000 allocated bytes; the MFT figures were partial and walk figures known. These are not equivalent coverage guarantees, cold-cache measurements, or a Windows comparison. A separate `strace` over four paired runs recorded 21,313 reads and 21,244 seeks across both providers and introduced substantial overhead. The scoped reader was subsequently changed to avoid a duplicate record lookup and needs a fresh comparison.

After removing the duplicate target lookup, a separate four-round run on a fresh copy of that WSL fixture measured scoped MFT at 0.7184, 0.2853, 0.4039, and 0.2891 seconds (median 0.3465), versus walk at 1.5145, 0.4358, 0.3265, and 0.3724 seconds (median 0.4041). Both returned 5,021 entries and the same available byte totals. MFT coverage remained partial, while walk coverage was complete. These runs were under concurrent system load, use different coverage guarantees, and do not establish cold-cache, full-drive, Windows, or WinDirStat performance.

On the same WSL host, an ntfs-3g mount made directly from an image file appeared as `fuse` rather than a verified block-backed mount. The scoped MFT request correctly fell back to native traversal and returned the sample file; this does not establish raw-MFT support for that mount type. The ignored fallback regression takes this mounted fixture from `ZDIRSTAT_FILE_BACKED_NTFS_MOUNT`.

The ignored Linux stale-retention test uses a private copy of an unmounted baseline image, selected by `ZDIRSTAT_NTFS_BASE_IMAGE`, and mounts it through ntfs-3g. This prevents its file deletion from changing the shared mounted fixture used by the whole-MFT checks. It requires permission to mount and unmount that disposable copy. A previously reused, mutated ntfs-3g fixture produced an allocated-but-unreadable record even after a sync; the direct query correctly reported the gap, while a fresh copy passed.

On the same disposable WSL volume, `ntfs_phases` examined 5,047 MFT records. After the first run, three warm samples took 0.0060, 0.0050, and 0.0036 seconds to collect records and 0.0061, 0.0087, and 0.0072 seconds to verify their attributes; no records were reported unreadable. Verification is a separate serial reread and is worth profiling on larger volumes, but this small, warm fixture does not establish the bottleneck for a full Windows drive. Run `cargo run --release --locked --example ntfs_phases -- MOUNT_ROOT` with permission to read the backing volume. No matched WinDirStat measurement has been obtained yet.

Adding 20,000 empty files to that disposable volume raised the observed record count to 25,048. Four warm collection samples were 0.0198, 0.0128, 0.0098, and 0.0095 seconds; verification samples were 0.0210, 0.0316, 0.0380, and 0.0311 seconds, with no unreadable records. This identifies the serial verification pass as a candidate for optimization on this WSL fixture. It does not establish full-drive or Windows performance, and cannot be compared directly with WinDirStat's end-to-end results.

An elevated Windows release comparison on a small repository subdirectory was stopped before its first result when the scanner's working set exceeded 2 GiB. The MFT pass reads records from the whole volume even for a small subtree, and the current 1 GiB accounting limit does not bound process memory to 1 GiB. This is an unresolved scaling problem; the stopped run provides no timing or equivalent WinDirStat comparison.

A later elevated Windows release run, after limiting in-flight record batches but before reducing record-vector over-allocation, completed one comparison on `C:\Users\zachf\src\zdirstat\tests`. MFT took 258.3526 seconds and native traversal took 0.0060 seconds. Both produced 68 entries, 998,570 apparent bytes, 1,094,736 allocated bytes, and complete coverage. Other builds were active, and this is one sample; the monitor did not write its final summary, so peak memory is unknown. The result demonstrates the cost of reading the whole volume for a small subtree; it is not a full-drive or WinDirStat comparison.

On the disposable WSL image, experimental `$I30` directory-index walkers using `ntfs` 0.4.0 and `fast_ntfs` 1.1.1 found the same 5,000 files and 20 directories and verified their file-reference sequences. Three warm samples took approximately 0.69–0.77 seconds for `ntfs` and 0.73–0.78 seconds for `fast_ntfs`, excluding the first sample. For the three-entry `sample` subtree both took approximately 0.8–7.8 ms across four samples. These prototypes used directory-index file kinds followed by MFT reference checks; they did not produce validated byte totals, handle all reparse or mutation cases, or constitute production scanners. The samples were collected under concurrent load and do not establish which library is fastest.
On the same Windows host, a later warm-cache 20,000-file run compared the snapshot bulk-index change with a 256-result foreground batch, using nine alternating scanner-only samples per build. The median in-process snapshot time was 1.117 seconds with 32-result batches and 0.835 seconds with 256-result batches. An interleaved full-CLI run during concurrent activity had medians of 1.316 seconds for Dust, 2.283 seconds for the snapshot-only CLI, and 2.107 seconds with the larger batch. These loaded, variable samples do not establish Dust parity; both zdirstat versions retain file identity, link, and allocation observations.

The ID-assignment change orders a valid parent-first tree by sorted sibling names instead of repeatedly comparing full paths. It retains the original full-path sort for unexpected tree shapes and for refreshes with few new entries. On the same fixture, a later warm-cache comparison used release builds of `main` at `d76ca156` with and without this change, randomized the order each round, and redirected output. Eleven of twelve planned rounds completed; the run stopped when the candidate exceeded four seconds during concurrent builds:

| Program                          | Seconds                                                                     | Median |
| -------------------------------- | --------------------------------------------------------------------------- | ------ |
| Dust 1.2.8, `-P -s -n 1`         | 0.885, 1.360, 0.572, 0.416, 0.993, 0.725, 0.378, 0.289, 0.696, 0.746, 0.890 | 0.725  |
| Previous `main`, apparent bytes  | 2.969, 2.284, 2.151, 2.308, 2.323, 2.450, 3.960, 3.133, 3.464, 3.670, 3.302 | 2.969  |
| Tree-ordered IDs, apparent bytes | 1.880, 1.834, 1.837, 1.998, 1.156, 3.610, 2.932, 2.985, 2.238, 2.196, 4.053 | 2.196  |

The paired median candidate-to-baseline ratio was 0.803. These samples show a useful improvement under this load, but their variation and the remaining difference from Dust do not establish parity or cold-cache performance.
