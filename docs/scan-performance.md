# Foreground scan pipeline

The foreground scanner uses the copied Dust walker, then collects native metadata and verifies directory identity and contents before producing a snapshot. When the Dust result cannot be reconciled, it falls back to the native scanner. Cleanup observations and indexed staging retain the native traversal, including its bounded discovery and metadata queues and directory replacement checks.

The Dust snapshot integration test also passes on Linux, including native metadata, hard-link accounting, and non-UTF-8 filenames. This is a correctness check, not a Linux performance measurement.

After merging current main, a three-round warm-cache Windows run forced local walking with `--indexed=false --scan-method walk --metric apparent` and disabled telemetry for the comparison. Dust 1.2.8 (`-P -s -n 1`) took 1.019, 0.898 and 0.749 seconds (median 0.898); zdirstat took 1.323, 1.246 and 1.405 seconds (median 1.323). The zdirstat median was 47% higher. The displayed totals differed: Dust reported 3.9 MiB and zdirstat reported 136.7 KiB. For example, one fixture directory has a native size of 49,152 bytes and contains 1,750 bytes of files; Dust includes the directory's own size while zdirstat accounts for files. This run does not establish cold-scan performance.

An experiment disabling Dust's Windows filesystem filter while retaining native boundary checks passed the Windows access-denial and Dust snapshot tests. Five interleaved warm-cache rounds had a 1.962-second baseline median and a 2.114-second candidate median; the median paired candidate-to-baseline ratio was 1.335. Host load varied sharply, so this does not establish a precise cost. The experiment was reverted because it did not demonstrate a speed improvement.

The optional metadata and cancellation hooks were also checked with both hooks disabled, using standalone probes of the original extraction and the updated walker. Five interleaved Windows warm-cache runs had medians of 1.625 seconds original and 1.557 seconds updated, with a median paired ratio of 0.999; each reported 4,084,448 apparent bytes. Individual times varied from 0.714 to 7.639 seconds under concurrent load, so this does not establish a precise overhead or cold-scan result. End-to-end timing with metadata hooks enabled remains a separate measurement.

Collecting file observations during Dust's traversal and reusing Windows directory-entry metadata improved the accurate apparent-size scan in a later seven-pair warm-cache run with telemetry disabled: the previous scanner took 1.828, 1.493, 1.670, 1.586, 1.323, 1.511 and 1.510 seconds (median 1.511), and the updated scanner took 1.359, 0.972, 1.228, 1.124, 1.006, 1.079 and 1.076 seconds (median 1.124). All seven pairs favored the update; the median paired ratio was 0.714. A separate seven-pair run measured Dust at 1.406, 1.583, 1.610, 1.185, 1.209, 1.522 and 1.408 seconds (median 1.408) and zdirstat at 1.010, 0.915, 1.177, 1.232, 0.823, 0.895 and 0.948 seconds (median 0.948). Dust includes directory sizes while zdirstat counts files, as described above; these are warm-cache, loaded-host results, not cold-scan parity evidence.

With normal telemetry settings and a local collector reachable on port 29462, five further pairs measured Dust at 2.028, 3.071, 2.273, 1.618 and 2.069 seconds (median 2.069) and the updated zdirstat at 3.402, 3.234, 3.378, 3.298 and 3.380 seconds (median 3.378). This remains slower end to end; disabling telemetry was only a diagnostic control, not a change to the application default.

On December 13, after integrating the Dust walk into progressive local scans, five paired warm-cache runs on the same fixture with normal telemetry settings measured Dust at 1.716, 5.194, 2.776, 3.717 and 2.043 seconds (median 2.776), and zdirstat at 15.425, 13.288, 13.471, 29.699 and 8.942 seconds (median 13.471). Other builds were active, and the local gRPC collector port was reachable while the HTTP port was closed. A single `zdirstat --help` took 11.942 seconds with normal telemetry and 2.989 seconds with telemetry disabled; one telemetry-disabled scan took 4.300 seconds. These loaded-host measurements expose a substantial end-to-end slowdown, but do not isolate its cause or establish scanner parity.

After correcting the default telemetry probe to use the HTTP port, five warm-cache pairs used normal telemetry settings and `RAYON_NUM_THREADS=1` at below-normal process priority. Dust took 4.967, 1.627, 1.809, 1.691 and 1.749 seconds (median 1.749); zdirstat took 3.455, 1.945, 1.962, 1.805 and 2.047 seconds (median 1.962), about 12% slower. The machine was loaded, especially during the first pair, and the programs count directory bytes differently. This single-worker comparison does not establish default parallel or cold-cache performance.

With default Rayon parallelism, normal telemetry settings and below-normal process priority, three subsequent warm-cache pairs on the same fixture took 0.597, 0.733 and 0.459 seconds for Dust (median 0.597), and 0.639, 0.660 and 0.671 seconds for zdirstat (median 0.660). The zdirstat median was about 11% higher. Both commands exited successfully; zdirstat reported complete coverage and 136.7 KiB apparent file bytes, while Dust reported 3.9 MiB including directory sizes. These results do not establish cold-cache performance.

With the local HTTP telemetry collector active on a 16-logical-processor Windows host, five more rounds compared Dust, the default zdirstat walk, and zdirstat with `RAYON_NUM_THREADS=8`. Their medians were 0.586, 0.729 and 0.560 seconds respectively; eight workers beat the default in all five pairs. A bounded-pool implementation then produced medians of 0.475 seconds for Dust, 0.646 for the previous zdirstat binary and 0.583 for the candidate over five pairs. The candidate was faster than the previous binary in four pairs, but its median was about 23% above Dust, so this does not establish parity across loads. Its first run was a 1.354-second outlier. The commands count directory bytes differently, as described above.

The Windows Dust adapter now uses the existing eight-worker native scanner cap by default when more processors are available. Explicit `RAYON_NUM_THREADS` settings and an existing caller Rayon pool take precedence. A small local-collector check confirmed delivery of traces, metrics and logs with complete scan coverage. An experiment sharing Gotel's HTTP clients did not produce a meaningful improvement in 30 paired startup checks and was discarded.

The committed bounded-pool build was then compared with the previous release binary and Dust with the local HTTP collector active, default Rayon settings and below-normal process priority. Five paired warm-cache runs took 0.983, 0.484, 0.552, 0.508 and 0.534 seconds for Dust (median 0.534), 1.724, 0.629, 0.627, 0.702 and 0.676 seconds for the previous zdirstat (median 0.676), and 0.551, 0.522, 0.543, 0.562 and 0.587 seconds for the bounded-pool build (median 0.551). Its median was about 3% above Dust and 18% below the previous zdirstat; it was faster than the previous binary in every pair. The first Dust and previous-zdirstat runs were outliers. This is a warm-cache measurement on the fixture above, not a cold-scan or cross-platform claim. A separate local-collector smoke test received nonempty trace, metric and log requests from the committed build.

Foreground progress indicates that scanning and metadata checks are underway. The native streaming scan reports files sized over files found so far; its denominator can grow while directories are searched. Failed observations remain visible as scan issues and incomplete coverage. Redirected stderr does not receive progress control characters.

## Dust comparison

[Dust v1.2.8](https://github.com/bootandy/dust/tree/v1.2.8) is a binary rather than a reusable scanner library. Its walker uses parallel `std::fs::read_dir` tasks and its Windows fast path avoids opening normal files. Dust's source documents that the shortcut does not retain real file IDs and can count hard links more than once. zdirstat copies the walker and obtains the native identity, timestamps, access and allocation information required by its snapshot separately. Apparent-only noninteractive output skips the separate Windows allocation query and records that allocation as unknown. See [issue #2](https://github.com/zfogg/zdirstat/issues/2).

On Windows, Dust's expensive path can report allocated rather than apparent bytes for sparse files. The adapter uses the native apparent measurement for those files and otherwise compares Dust's file size to the native observation, falling back when they differ. A disposable NTFS sparse-file check retains the Dust traversal and observes 1 MiB apparent and zero allocated bytes.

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

After integrating the copied Dust walker and native metadata adapter, a five-round randomized warm-cache run of the actual release CLI on the same 20,000-file NTFS fixture produced these elapsed seconds:

| Program                                   | Seconds                           | Median |
| ----------------------------------------- | --------------------------------- | ------ |
| Dust 1.2.8, `-P -s -n 1`                  | 3.876, 3.534, 1.783, 2.001, 2.205 | 2.205  |
| Dust-backed zdirstat, `--metric apparent` | 8.160, 6.556, 1.974, 1.948, 1.828 | 1.974  |

Concurrent builds caused substantial variation, so this result does not establish parity or cold-cache performance. In a separate five-round scanner-only comparison, the apparent-size adapter median was 0.893 seconds and Dust's CLI median was 0.577 seconds; those measurements include different work and the adapter still exceeded the 20% threshold. Windows apparent-only scans retain file access checks, identity and timestamps, while allocation is explicitly unknown. Full snapshots collect allocation as well.

A later seven-round randomized run after stopping the workspace test suite measured Dust at 0.498, 0.409, 0.487, 0.535, 0.856, 0.783 and 0.728 seconds (median 0.535), and the zdirstat CLI at 2.424, 2.007, 2.232, 3.391, 4.129, 3.778 and 3.496 seconds (median 3.391). The native scanner-only probe medians were 0.550 seconds. The CLI remains substantially slower in this run, and the scanner-only and CLI figures include different work. The host was still under variable background load.

Profiling the earlier full-metadata adapter on this fixture showed the native per-file metadata phase dominating: five loaded runs spent 2.953–6.886 seconds there, versus 0.467–0.570 seconds in the copied Dust walk. Batching the file observations across the tree reduced the adapter median from 2.836 to 1.249 seconds in a separate five-round comparison. These are warm-cache, loaded-host measurements, not independent cold traversals; the adapter also performs work Dust does not, including access and hard-link identity checks.

Temporary instrumentation of the later CLI measured five scan phases at 1.382–1.979 seconds and the subsequent render phases at 0.024–0.123 seconds; rendering was not the dominant cost in those runs. A separate `--help` check also exposed variable process overhead: zdirstat took 1.103–1.252 seconds versus Dust's 0.066–0.095 seconds in four samples, while setting `OTEL_SDK_DISABLED=true` produced 0.039 and 0.105 seconds in a brief follow-up. These startup samples are confounded by host load and do not isolate a specific telemetry operation.

With a local OpenTelemetry collector listening, five instrumented `--help` runs spent 0.005–0.014 seconds initializing telemetry and 1.040–1.273 seconds shutting it down. This delay is independent of filesystem traversal; the benchmark above includes it in the full CLI time. The instrumentation was removed after measurement.

Switching the local collector transport from its default HTTP/protobuf to gRPC did not remove the delay: five randomized `--help` pairs had medians of 1.596 and 1.521 seconds respectively. No telemetry transport or delivery defaults were changed.

The Dust-backed provider retains the existing scan span and metrics when telemetry is enabled. In a live collector check, the scan and render spans were children of the same CLI command span. Telemetry-disabled scans bypass that reporting work.

As a diagnostic control, seven further randomized runs with `OTEL_SDK_DISABLED=true` gave medians of 1.691 seconds for the zdirstat CLI, 1.869 seconds for the no-fallback apparent-snapshot probe, and 1.052 seconds for Dust. The full CLI still exceeded Dust by 61% in that variable warm-cache run. Disabling telemetry was limited to this comparison; normal application behavior was not changed.

After correcting the Windows volume serial and sparse-file handling, five randomized runs with telemetry disabled had medians of 1.119 seconds for the CLI, 1.367 seconds for the no-fallback adapter probe, and 0.759 seconds for Dust. The CLI was 47% slower than Dust in this warm-cache run; the varying order and host load mean the differing CLI and probe medians should not be treated as a precise rendering-cost measurement.

After restoring scan telemetry, another five-round randomized warm-cache CLI run recorded these seconds on the same fixture:

| Program                          | Seconds                           | Median |
| -------------------------------- | --------------------------------- | ------ |
| Dust 1.2.8                       | 1.724, 1.944, 1.688, 1.698, 1.382 | 1.698  |
| zdirstat, telemetry disabled     | 2.431, 2.048, 2.433, 1.625, 1.971 | 2.048  |
| zdirstat, local collector active | 4.549, 4.563, 6.283, 3.463, 3.454 | 4.549  |

The disabled-telemetry medians differ by 21%; the median of the five paired ratios is 1.410. The local collector adds a material shutdown cost, and host activity varied during the run, so neither this comparison nor the earlier results establishes parity or cold-cache performance.

After compacting the metadata jobs and updating to main at `14678bc6`, five more randomized rounds produced medians of 1.536 seconds for Dust, 2.194 seconds for zdirstat with telemetry disabled, and 3.510 seconds with the local collector active. The individual runs were 1.536/1.287/1.220/3.646/2.600, 2.362/2.194/2.092/2.013/4.456, and 3.398/3.142/3.510/3.686/5.845 seconds respectively. This loaded-host comparison remains substantially above Dust and does not establish the performance goal.

Changing only Dust's Rayon global thread count did not reveal a clear better setting on this loaded host. Three randomized apparent-adapter samples had medians of 2.980, 2.274, 1.471, 0.951 and 1.426 seconds with 1, 2, 4, 8 and 16 threads respectively; round-to-round variation was large, and 16 threads narrowly beat 8 in two of three paired rounds. The separate native metadata pool remained capped at eight workers throughout.

A separate five-round randomized experiment varied only the native metadata pool. Its apparent-adapter medians were 1.661, 1.187, 1.149 and 1.217 seconds with 2, 4, 8 and 16 workers respectively. The temporary override was removed; the adapter retains its eight-worker cap. This experiment does not establish an optimum for other storage or workloads.

For full-metadata scans on verified NTFS volumes, the adapter now uses the file index already returned by the open file's metadata and still performs the allocation query. It retains the full identity query on other filesystems and reparse points. Seven randomized loaded-host pairs of the no-fallback full-snapshot probe measured medians of 3.185 seconds before and 2.855 seconds after, with a 0.826 median paired ratio. A hard-link test compared identity, link count, both byte measures and timestamps against the original native observation; the host variation prevents treating this as a cold-scan result.

Windows also offers [a by-name metadata query](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-getfileinformationbyname) that can return identity and timestamps without opening a handle. It is not a substitute for the current access check: on a disposable NTFS fixture, the query succeeded while an attribute-only open was denied. Its reported access mask also omitted read-attributes in a separate case where the open succeeded. The scanner therefore retains the handle-based observation.

An experiment reusing the eight-worker metadata pool for Dust's traversal passed the scanner tests, but did not show a reliable speed improvement under heavy host contention. Its median paired time ratio to the earlier separate-pool probe was 0.779 in seven rounds and 1.069 in nine later rounds; the earlier probe was built before the latest unrelated main update. The shared-pool experiment was reverted so it cannot restrict Dust's traversal parallelism without stronger evidence.

Removing the redundant name clone from the adapter's directory-membership map produced a 0.990 median paired time ratio in seven loaded-host rounds (2.746 seconds before, 2.719 after). This avoids one allocation per entry, but the timings do not establish a material speedup. Both probes required the Dust path without fallback; the earlier probe was built before an unrelated main update.

Moving each Dust path into its native observation instead of allocating another path produced a 0.904 median paired time ratio in seven additional randomized loaded-host rounds (2.528 seconds before, 2.411 after). Five of seven pairs favored the owned-path version. Both probes used the same source revision and required the Dust path without fallback; the run was variable and does not establish a cold-scan speedup.

Streaming metadata results through a bounded channel while constructing snapshot entries was slower in another seven-pair loaded-host run: 2.866 seconds median versus 2.334 seconds for the existing batch, with a 1.156 median paired ratio. The streaming experiment was reverted.

Keeping only each file's path and size from its Dust node in the metadata batch yielded a 0.826 median paired time ratio over seven randomized loaded-host rounds (4.763 seconds before, 3.010 after). The samples varied substantially, so this does not establish the benefit on an idle host; it also reduces the amount of per-file data retained while metadata is collected.
