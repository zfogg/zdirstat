# Native scanner parity with Dust v1.2.8

Keep the native adapter from [#3](https://github.com/zfogg/zdirstat/issues/3). It uses `std::fs::read_dir`, bounded batches of native lookups, and a callback for observations, path-specific issues and directory completion. The snapshot retains every observed native path, both byte measures and their availability, recursive path counts, mtime, optional birth time and coverage. The standalone probe calls this same provider. It requires neither the production CLI nor a daemon.

## Reuse decision

| Option                                           | Evidence and decision                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Pin Dust as a library                            | The tag `v1.2.8` resolves directly to `09f8f43d21d5706baa62375c966fbe33c29a38f1`. Cargo exposes the `dust` binary, with no library target. The maintainer described it as an application in the closed library request. An extraction would need a supported API for native paths, separate measurements and per-path errors and completion. There is no published scanner API to pin.                                                                                         |
| Use the CLI                                      | Dust scans into an internal node tree, applies hard-link deduplication in allocation mode where it has identity, then ranks and filters a display tree. JSON contains lossy path strings, formatted sizes and child display nodes. Permissions can appear on stderr while JSON reports a numeric total. A line limit can omit entries while leaving their bytes in an ancestor. The CLI provides a useful comparator and cannot supply complete index observations.            |
| Use common building blocks with a native adapter | Use the shared standard-library directory iterator. Dust builds its own Rayon pool and schedules directory tasks plus parallel child processing. The existing scoped worker pool meets #3's bounded observation contract without adding Rayon. Reconsider scheduling with #18 profiles if it limits throughput. Keep the current Windows handle adapter for accurate file IDs, link counts and allocation.                                                                     |
| Extract or port a minimal subset                 | Reopen the option only if the native approach has a measured limitation an extraction would solve. The pinned tree is Apache-2.0 and has no `NOTICE` file. Distributing copied or modified code would require the license, prominent change notices in modified files and retention of applicable attribution and other notices. Carry forward applicable NOTICE text if the source revision includes it. This probe builds upstream separately and incorporates no Dust code. |

The pinned lockfile uses Rayon 1.12.0 with rayon-core 1.13.0 and rustc-hash 2.1.3 for inode deduplication. Windows adds filesize 0.2.0 via winapi 0.3.9 and winapi-util 0.1.11 via windows-sys 0.61.2. The graph also includes CLI, config, progress, filtering, formatting and JSON dependencies. Reusing the full dependency graph would couple traversal to the application. [Manifest](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/Cargo.toml) · [Lockfile](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/Cargo.lock) · [Walker](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/src/dir_walker.rs) · [Display selection](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/src/filter.rs) · [JSON node](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/src/display_node.rs) · [Library discussion](https://github.com/bootandy/dust/issues/446#issuecomment-2452609247) · [License](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/LICENSE)

## Accounting contract

- **Unix.** The native scanner takes reported `st_blocks * 512`. Dust applies a heuristic cap for unusually large reported block counts. Its Unix apparent mode counts each link name and includes observed directory lengths. Its allocated mode removes repeated device/inode pairs and includes directory allocation. Compare the expected apparent size by path and subtract directory overhead from the root. Compare allocation for the same file objects, allowing the two tools to assign a shared object to different paths.
- **Windows.** Dust usually uses the logical length from directory metadata and carries no real ID on its fast path. This includes any nonzero length that NTFS reports for a directory. The fallback selected for sparse or other special attributes uses the compressed size lookup under `--apparent-size` and the logical length otherwise. It cannot establish ordinary hard-link parity. Compare ordinary apparent lengths and count paths. The native scanner uses handle-scoped identity and checks both standard and sparse/compressed allocation.
- **Incomplete metadata.** The native scanner exposes coverage independently of field availability, and reports a typed issue at the path on partial traversal. On refresh it retains previously observed entries as stale when they cannot be verified. Dust warning text and a numeric JSON total carry less information than that contract. Reparse points and directory links can be expensive or unavailable to inspect and are recorded without walking their targets by the native adapter.
- **Reclaim estimates.** A hard-link object's allocated bytes are charged to one native path for rollup. Removing both in-root names in the fixture still leaves an outside link and frees zero payload bytes. Removing the last link may release storage, but shared extents, snapshots and open handles can retain it. Directory or filesystem metadata changes are outside the estimate.

[Dust platform metadata](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/src/platform.rs) · [Dust node construction](https://github.com/bootandy/dust/blob/09f8f43d21d5706baa62375c966fbe33c29a38f1/src/node.rs) · [Native scanner contract](development.md#native-scanner-handoff)

## Reproduce

Use Python 3.10 or newer, Git, Rust, sccache and rg. Build from the repository root. Point the probe at an external Dust checkout so the build artifacts stay outside this repository. On Windows use `python` and add `.exe` to the native example path.

```sh
git clone --depth 1 --branch v1.2.8 https://github.com/bootandy/dust.git /path/to/dust
cargo build --locked --release --example scan_probe
python3 scripts/scan-parity.py --native target/release/examples/scan_probe \
  --dust-source /path/to/dust --fixture-parent /path/to/volume \
  --cache-state 'warm, filesystem and storage details'
```

The runner checks the Dust commit and tracked source, builds it with its lockfile and supplies an empty Dust config. It creates a temporary feature subtree with nested directories, a sparse file, one payload with two names under the scan root and another outside it, and a separate payload under a directory it later denies listing. The assertions cover direct lengths and allocation, path counts and identity, Dust's full JSON display where semantics align, and missing-file coverage. No cleanup action is timed or applied to user files.

The normalized [#18](https://github.com/zfogg/zdirstat/issues/18) workload has `group-NNNNN/nested/entry-NNNNN` names with 8,192 bytes per regular file and no links, ignores or mount boundaries. Defaults are 16 × 64 files. Pass `--groups 64 --files-per-group 256` for 16,384 files. Use the same group dimensions and filesystem when comparing scan-to-first-map in #18. Dust uses root-only `--filecount --apparent-size` and separately root-only allocation, while rg emits NUL-separated paths with `--files --hidden --no-ignore -0` and config disabled. The native run freezes a snapshot with both metrics and directory and file counts. Each trial verifies counts and coverage or the exact rg path set. The process times include startup and output; the separate native internal timing ends at snapshot freeze. rg traverses without needing the same metadata and gives a throughput reference.

Pass an executable and its arguments after the final `--prepare` option for cache preparation before each timed invocation. The runner appends the common root and rotates tool order. Both the preparation command and the measured subprocess have a per-invocation timeout of 120 seconds, adjustable with `--timeout`. For a filesystem-cold Linux run, mount a dedicated disposable ext4 image with its binaries and the driver outside that mount. Have the preparation command fully unmount and mount that same image before each invocation. This discards the fixture filesystem's cached directory entries and inodes. The backing device and host cache state remains unknown. A new process or fresh fixture alone provides no cold-cache evidence.

The Linux sample used a 384 MiB image with 1 KiB ext4 blocks. From outside the fixture mount, create and mount a fresh image in a scratch directory owned by the current account. Use a smaller or larger image as the workload requires.

```sh
scratch=$(mktemp -d)
image=$scratch/fixture.ext4
mountpoint=$scratch/fixture
mkdir "$mountpoint"
truncate -s 384M "$image"
mkfs.ext4 -q -b 1024 "$image"
sudo -n mount -o loop "$image" "$mountpoint"
trap 'sudo -n umount "$mountpoint"' EXIT
sudo -n chown "$(id -u):$(id -g)" "$mountpoint"
cat > "$scratch/remount.sh" <<'SH'
set -eu
image=$1
mountpoint=$2
case "$3" in "$mountpoint"/tmp*/common) ;; *) exit 2 ;; esac
findmnt --mountpoint "$mountpoint" >/dev/null
sudo -n umount "$mountpoint"
exec sudo -n mount -o loop "$image" "$mountpoint"
SH
python3 scripts/scan-parity.py --native target/release/examples/scan_probe \
  --dust-source /path/to/dust --fixture-parent "$mountpoint" \
  --groups 64 --files-per-group 256 --cache-state 'ext4 remounted per invocation' \
  --prepare sh "$scratch/remount.sh" "$image" "$mountpoint"
```

## Observations on NTFS and ext4

Both runs found four regular-file paths and four descendant directories in the feature tree. The two in-root payload names shared one object, with three links reported by the native observation. The native apparent rollup was 8,396,805 bytes on both filesystems. It charged the 8,192-byte payload only once, while retaining both paths and their observed sizes. The third name was outside the root. Its continued existence makes the two-name in-root removal estimate zero file-data bytes.

| Feature measurement                             |            WSL2 ext4 |         Windows NTFS |
| ----------------------------------------------- | -------------------: | -------------------: |
| Native file-data allocation                     |             10,240 B |             73,736 B |
| Native sparse file apparent / allocated         |  8,388,608 / 1,024 B | 8,388,608 / 65,536 B |
| Dust sparse file under apparent / default flags |  8,388,608 / 1,024 B | 65,536 / 8,388,608 B |
| Dust root apparent / default                    | 8,410,117 / 15,360 B | 81,925 / 8,404,997 B |

On ext4, subtracting 5,120 bytes of directory allocation reconciled the Dust and native allocated roots. Dust's apparent leaves matched the direct file lengths, including both link names. Dust's apparent root also included the directories and the extra 8,192-byte link name. On NTFS, ordinary apparent leaves matched, but Dust treated both payload names independently and reported logical lengths for ordinary entries in default mode. The sparse file's apparent and allocated values differed under the two tools' respective flags as shown above. The Dust aggregate values remain as observed.

Both denial checks produced a native `PermissionDenied` issue on `blocked`, three observed file paths, and partial apparent and allocated totals. The partial native allocation was 9,216 bytes on ext4 and 73,728 on NTFS. Dust exited successfully and printed an error on stderr alongside the JSON total. Separate locked native tests exercised Unix permission refresh with stale rows, Windows NTFS compression, unevaluable allocation for file symlinks, and directory replacement and disappearance on both platforms.

### Normalized traversal sample

The timings below use 16,384 regular files and 128 descendant directories. All 16,384 rg paths matched the generated manifest in every invocation. The observed native allocation was 134,217,728 bytes on both filesystems. Dust reported 134,810,624 bytes on ext4 and 140,529,664 bytes on NTFS after including directory overhead. The accounted file-data allocation matched on this dense, single-link workload.

The tools used release builds on an AMD Ryzen 7 5800X workstation with a Samsung 970 EVO Plus NVMe SSD. The Windows 11 NTFS run was warm from fixture generation and the direct allocation checks. The Arch Linux run used kernel 6.18.58.1 under WSL2 and a dedicated ext4 image. Each timed Linux invocation followed a full unmount and mount of the image. Host and backing device cache state was unknown. Dust and rg were configured for eight workers, and the native scanner's worker pool is capped at eight. rg was 15.2.0 on Arch and 16.0.0 on Windows.

| Command                   | ext4 remounted, median ms | NTFS warm, median ms |
| ------------------------- | ------------------------: | -------------------: |
| Native snapshot, process  |                    397.62 |             1,175.85 |
| Native snapshot, internal |                    393.04 |             1,156.73 |
| Dust root file count      |                     17.39 |               291.31 |
| Dust root allocation      |                     41.92 |               238.97 |
| rg path list              |                     14.96 |                60.58 |

Four samples per command capture a local baseline with distinct output and metadata costs. The Windows native process samples ranged from 728 to 1,715 ms on the shared workstation. Dust file-count mode on Unix can reuse directory entry inode numbers without a per-file stat. rg enumerates paths without collecting byte metrics. The native snapshot includes timestamps, identity, partial-evidence tracking and both byte measures in one pass. The larger native cost is a profiling target for #18. These runs establish filesystem-level cold evidence on WSL2 and warm evidence on Windows. Native Windows cold runs, macOS and ARM measurements, and scan-to-first-map remain for #18.
