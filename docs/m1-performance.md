# M1 scan and terminal baseline

[#18](https://github.com/zfogg/zdirstat/issues/18) starts with the foreground, read-only path. The probe calls `NativeSnapshotProvider` to walk the native tree and freeze a snapshot. It then draws through `MapApp`, `TerminalMapSource`, and Ratatui's Crossterm backend. The fixture is the mixed snapshot shared with the [#22 terminal probe](https://github.com/zfogg/zdirstat/pull/36).

## Workloads and commands

Run these from a checkout that has the probe. Set `volume` to an existing directory on the filesystem you want to measure. The default temporary directory may be on a different filesystem. Build before collecting samples and write results outside the checkout.

```sh
cargo build --locked --release --example m1_baseline
probe="$PWD/target/release/examples/m1_baseline"
volume=$HOME
scratch=$(mktemp -d "$volume/zdirstat-m1.XXXXXXXX")
"$probe" prepare-disposable "$scratch/disposable"
"$probe" prepare-controlled "$scratch/controlled" 64 256

for tree in "$scratch/disposable/tree" "$scratch/controlled"; do
    for sample in 1 2 3 4 5 6 7; do "$probe" scan "$tree"; done
    for sample in 1 2 3 4 5 6 7; do "$probe" first-map "$tree" 80 24; done
done
"$probe" fixture-draw 80 24 20
"$probe" fixture-draw 40 12 20
```

On Windows the probe executable is `target/release/examples/m1_baseline.exe`. Supply a fresh path to either `prepare` command. Those commands preserve their generated trees for separate processes, caches, and the production CLI. Remove the scratch directory after collecting results.

| Workload       | Composition                                                                                                                                                                                                                                                                                                              |
| -------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Disposable     | #19's shared real tree. Two descendant directories, dense files, a Unicode name, an 8 MiB sparse candidate, a hard-link candidate, and a control-character name on Unix. The setup reports sparse and hard-link support separately.                                                                                      |
| Controlled     | #2's common tree. `G` groups each have one `nested` directory with `F` independent 8 KiB files. There are `G × F` file paths and `2G` descendant directories. `64 256` produces 16,384 files, 128 directories and 128 MiB of file data. `16 64` produces 1,024 files, 32 directories and 8 MiB of data for small boards. |
| Mixed snapshot | #19/#22's fixed-clock, eleven-entry mix of age bands, missing metadata, partial coverage, an attributed hard link and a sparse file. Use 80×24 and 40×12 cells with UTF-8, dark truecolor and a 1:2 cell aspect ratio.                                                                                                   |

`scan_us` covers traversal, metadata, accounting, and creating the immutable snapshot. `scan_to_map_us` ends after the first encoded buffer flush. The first-map `elapsed_us` is the draw interval within that sample. It includes geometry, painting, buffer diff and VT encoding. The writer counts all bytes accepted by Crossterm for that draw and discards them. The measured path has no terminal emulator or transport and excludes process launch. The fixture probe alternates `+` and `-` on an already painted map. Its two timing rows share the same per-draw byte count. The draw row starts after action dispatch. The input row starts just before dispatch. These are elapsed times from a synchronous probe with no event-loop pacing.

After preparation, even the first scan may have warm metadata. Record it as **after-create**. Run the later samples back to back for **warm**, while retaining the full range and any sign of contention. Use independent cache preparation before each path measured as cold. Record filesystem and storage, CPU and OS, Rust/compiler profile, path counts and byte coverage, trial order, background load, dimensions, terminal and transport. Do not drop shared caches or restart a target host for the benchmark.

### Linux filesystem-cold run

Use a disposable loop image and a private mount namespace. The example needs `mke2fs`, `losetup`, `unshare`, and permission to manage a loop device and mount inside the namespace. The two workload trees are already in `$scratch`. Binaries and logs must stay outside the image. The direct-I/O loop setting bypasses the backing file's Linux page cache. A new read-only mount before each sample clears the fixture's filesystem metadata cache. The hypervisor and physical device cache state remains unknown.

```sh
mkdir "$scratch/image-root" "$scratch/isolated-mount"
cp -a --sparse=always "$scratch/disposable" "$scratch/controlled" "$scratch/image-root/"
mke2fs -q -t ext4 -b 1024 -N 24000 -d "$scratch/image-root" "$scratch/cold.ext4" 256M
sudo unshare --mount --propagation private bash -s -- "$scratch" "$probe" <<'SH'
set -euo pipefail
scratch=$1
probe=$2
mountpoint=$scratch/isolated-mount
loop=
cleanup() {
    if mountpoint -q "$mountpoint"; then umount "$mountpoint"; fi
    if [ -n "$loop" ]; then losetup -d "$loop"; fi
    loop=
}
trap cleanup EXIT
for relative in disposable/tree controlled; do
    for mode in scan first-map; do
        for sample in 1 2 3 4 5 6 7; do
            printf 'cache=filesystem-cold root=%s mode=%s sample=%s\n' "$relative" "$mode" "$sample"
            loop=$(losetup --find --show --read-only --direct-io=on "$scratch/cold.ext4")
            test "$(losetup -ln -O DIO "$loop" | xargs)" = 1
            mount -t ext4 -o ro,noload "$loop" "$mountpoint"
            if [ "$mode" = scan ]; then
                "$probe" scan "$mountpoint/$relative"
            else
                "$probe" first-map "$mountpoint/$relative" 80 24
            fi
            cleanup
        done
    done
done
SH
```

For a warm control on the same image, keep the filesystem mounted and repeat each command after one untimed scan of that tree. Do not enumerate or stat the tree between a cold mount and the timed invocation. Compare allocation after regenerating or copying the disposable tree since the block size can change its measured allocation.

For the cold CLI measurement, run the PTY driver with the absolute path to the positional CLI and `--tui "$mountpoint/$relative"` inside the private namespace. Take one PTY sample per mount so each scan sees freshly mounted filesystem metadata.

For a controlled slow-storage scan, use the same image and private namespace. Load Linux's `dm-delay` target. After attaching the direct-I/O loop, use `sectors=$(blockdev --getsz "$loop")` and `dmsetup create --readonly "$mapping" --table "0 $sectors delay $loop 0 $delay_ms"` with a unique mapping name. Mount `/dev/mapper/$mapping` read-only and scan `controlled` once per mount. Repeat with `delay_ms=0` as the control and `delay_ms=8` for the delayed runs. After each run unmount the image, remove the mapping with `dmsetup remove "$mapping"`, then detach the loop. Include the mapping in the namespace's cleanup trap. The delay is per block request and applies to the disposable image only.

## Actual terminal and transport

Use Python 3.9+ on a POSIX terminal client. The driver uses a sized PTY with `TERM=xterm-256color` and no pixel size. With an 80×24 viewport, it measures from just before process launch until the `Arrows Select` map footer arrives. It lets the first draw settle for 100 ms and drains outstanding output, sends `?`, and measures until the `Zoom around selection` help text arrives. It then sends `q` and checks for a clean exit. The byte fields count raw bytes read through the read containing each marker. They include any control or transport output in those reads. A marker can precede part of a draw. Use the counted Crossterm probe for complete per-draw bytes. These times stop at the PTY reader and do not include an emulator's paint time or network packet headers. The client-side launch measurement over SSH includes connection and remote shell startup unless the client reuses a connection.

For executable measurements, put a release build of the positional CLI on `PATH`. `zdirstat PATH` writes the map to stdout and `zdirstat --tui PATH` opens the interactive map. Both use the launch working directory when you omit `PATH`. [CLI integration #27](https://github.com/zfogg/zdirstat/issues/27)

```sh
python3 scripts/measure-m1-pty.py --samples 7 -- "$probe" fixture-interactive
python3 scripts/measure-m1-pty.py --samples 7 -- "$probe" interactive "$scratch/controlled"
zdirstat "$scratch/controlled"
python3 scripts/measure-m1-pty.py --samples 7 -- zdirstat --tui "$scratch/controlled"

# Use the same remote binary and fixture over both paths. Reserve a new tmux socket name.
python3 scripts/measure-m1-pty.py --samples 7 -- \
    ssh -tt -o BatchMode=yes HOST '/absolute/terminal_probe map'
python3 scripts/measure-m1-pty.py --samples 7 -- \
    ssh -tt -o BatchMode=yes HOST 'tmux -L zdirstat-m1 -f /absolute/tmux-baseline.conf new-session /absolute/terminal_probe map'
```

The last two examples use #22's example binary with the same mixed fixture. To preserve the same inner viewport, use a separate tmux config with `set -g status off`. The current driver matches contiguous printable text, allowing style changes and read boundaries inside a marker. Cursor movements, erases, line breaks and other terminal controls end the run. The matcher preserves spaces and skips control strings such as window titles. A terminal mux may redraw only changed cells. If the expected marker is absent, use an identifiable contiguous part of the same screen region with `--first-marker` or `--help-marker`. Keep the marker choice fixed within a comparison.

Run `python3 scripts/test_measure_m1_pty.py` for marker regression checks. The PTY driver can be smoke-tested with a child that enters raw mode, emits `Arrows Select`, waits for `?`, emits `Zoom around selection`, then exits on `q`. A child that exits before either marker or stays silent must fail. A child that closes its three terminal descriptors after receiving `q` and continues running must also fail within the configured final deadline.

## Measurements on December 8, 2026

All scans completed with zero reported issues. The disposable tree had six file paths on Windows and seven on Unix, plus two descendant directories. Every setup retained the hard link. The sparse setup was effective on NTFS and Linux. This macOS APFS run allocated the full 8 MiB. The dense controlled trees had equal known apparent and file-data allocation, with 134,217,728 bytes for 64×256 and 8,388,608 bytes for 16×64.

| Target              | OS, storage and run conditions                                                                                                                                                                 |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Windows workstation | Windows 11 build 26300, Ryzen 7 5800X, 4 KiB NTFS on an NVMe SSD. Rust `1.102.0-nightly` (`0d885462f`).                                                                                        |
| Arch WSL2           | Same workstation, x86-64 Linux `6.18.58.1-microsoft-standard-WSL2`. The native guest volume has 4 KiB ext4 blocks. The read-only direct-I/O loop image has 1 KiB ext4 blocks. Rust `1.99.1`.   |
| Intel MacBook Pro   | macOS 26.7.2 (`25G332`), i7-9750H, 16 GiB RAM, 4 KiB APFS on a PCIe SSD. Rust `1.100.1`.                                                                                                       |
| Raspberry Pi 5      | AArch64 Linux `6.18.66-1-rpi`, ext4 on SD, Rust `1.100.1`. Shared host at load average 12.22 at the start.                                                                                     |
| BeaglePlay          | AArch64 Linux `6.12.57-ti-arm64-r65`, ext4 on SD, ~2 GiB RAM. Used the Pi's release binary after checking its ELF requirements against the board's glibc 2.41. Load average 1.47 at the start. |

The ARM boards used 16×64, foreground nice level 10 for the scans, and one trial process at a time. The Pi build used one compiler job at nice level 15. No shared cache or service was restarted. Windows, macOS and the ARM boards have after-create and warm measurements. Only the WSL2 loop image has verified filesystem-cold preparation.

### Scan and first map

Times are milliseconds. Each after-create value is the first scan of a prepared tree. Warm scan medians use the next six invocations. First-map and cold medians use seven invocations each. Each first-map row includes its own traversal. The draw P95 uses nearest rank and is the maximum of seven samples. All draws here use the fixed 80×24 writer.

| Host and tree         | After-create scan | Warm scan | Warm scan to map | Warm draw P95 | First draw bytes |
| --------------------- | ----------------: | --------: | ---------------: | ------------: | ---------------: |
| Windows disposable    |             13.50 |     13.66 |             8.80 |          1.38 |            3,399 |
| Windows 64×256        |          1,186.89 |  1,081.62 |         1,288.50 |         48.75 |            4,407 |
| WSL2 disposable       |              1.16 |      1.11 |             1.46 |          0.28 |            5,836 |
| WSL2 64×256           |            154.11 |    155.99 |           170.67 |         11.59 |            9,805 |
| macOS disposable      |              1.74 |      1.21 |             1.90 |          0.74 |            5,032 |
| macOS 64×256          |            258.14 |    272.88 |           339.13 |         36.05 |            9,805 |
| Pi 5 disposable       |              4.37 |      1.17 |             4.67 |          0.49 |            5,836 |
| Pi 5 16×64            |             11.51 |      9.16 |            11.14 |          1.41 |            7,262 |
| BeaglePlay disposable |             11.24 |      8.31 |            11.77 |          4.82 |            5,836 |
| BeaglePlay 16×64      |             84.36 |     79.21 |            92.87 |          9.84 |            7,262 |

These small sample sets show background contention. For example, the Windows disposable warm scan ranged from 5.09 to 47.54 ms, and the controlled warm scan from 1,008.42 to 1,528.87 ms. The warm scan and first-map commands are independent samples. The first-map totals can be lower than a separately measured scan median. The Windows and macOS controlled first draws exceeded 16.67 ms at P95. Pi and BeaglePlay used the smaller workload, and their times describe those boards' sampled load conditions.

| Direct-I/O loop image, filesystem-cold |  Scan median (range), ms | Scan to map median (range), ms | Draw P95, ms | First draw bytes |
| -------------------------------------- | -----------------------: | -----------------------------: | -----------: | ---------------: |
| Disposable                             |         2.54 (2.29–3.02) |               2.67 (2.47–2.86) |         0.27 |            6,019 |
| 64×256                                 | 472.70 (425.77–2,965.03) |         708.88 (583.76–851.46) |        23.91 |            9,805 |

With the same loop image held mounted and primed, warm medians were 1.47 / 2.23 ms for disposable scan / scan to map, and 387.58 / 202.67 ms for 64×256. The controlled warm scan varied substantially across its separate invocations. A separately profiled filesystem-cold 64×256 scan increased the guest loop counters by 838 read requests and 11,236 sectors (5.49 MiB at 512 bytes per sector). These counters measure Linux guest reads at the disposable loop device.

A separate warm 64×256 process sample on the native WSL2 ext4 volume had 14,584 KiB peak RSS, 0.133 s user CPU, 0.424 s system CPU and zero task-accounted block inputs. A separate `strace -f -c` run counted 17,996 `statx`, 258 `getdents64`, and 33,289 `futex` calls. These are aggregate calls across scanner threads. The traced syscall durations include instrumentation and thread waits. The Mac 64×256 sample reported 18,808,832 bytes maximum RSS, 0.14 s user CPU and 0.31 s system CPU via `/usr/bin/time -l`.

The 256×4096 workload exercised 1,048,576 files, 512 directories and 8 GiB of data on the native WSL2 ext4 volume. The after-create scan took 15.06 s with 763,792 KiB peak RSS. The next scan took 10.92 s. The separate scan-to-map sample took 13.18 s, including 1.35 s and 5,693 encoded bytes for the draw. Creation and scans used low CPU and I/O scheduling priorities. Both byte rollups agreed at 8,589,934,592 bytes with complete coverage. This is one scale point. The ARM boards used the small workload.

### Interactive fixture and #27 CLI

The counted mixed fixture uses 40 draws per size. Each cell reports draw P95, input-to-frame P95, and the encoded byte range. The slowest narrow macOS draw was 16.77 ms.

| Host       | 80×24 (ms / ms / bytes)   | 40×12 (ms / ms / bytes) |
| ---------- | ------------------------- | ----------------------- |
| Windows    | 0.20 / 0.20 / 1,405–1,415 | 0.08 / 0.09 / 383–384   |
| macOS      | 0.52 / 0.52 / 2,448–2,455 | 0.22 / 0.22 / 734–764   |
| Pi 5       | 0.39 / 0.39 / 2,448–2,455 | 0.13 / 0.13 / 734–764   |
| BeaglePlay | 2.39 / 2.40 / 2,448–2,455 | 1.08 / 1.13 / 734–764   |

The #22 replay at `a864e639` on WSL2 applied all 240 simulated revisions in order. In each viewport it presented them in 15 revision-bearing draws, with up to 17 revisions per draw, zero idle draws, and eight zoom actions during the burst. At 80×24, draw P95 was 0.46 ms, input-to-draw P95 was 30.84 ms and encoded draw bytes were 2,490 at P50 and 2,498 at P95. At 40×12 those values were 0.29 ms, 31.86 ms, and 776 / 806 bytes. Input was timed from delivery to the application through draw completion under its 33 ms cadence. The revision groups were simulated in-process. [#22 implementation](https://github.com/zfogg/zdirstat/pull/36)

The following seven-sample rows use the same mixed fixture at 80×24. The SSH client ran in Arch WSL2 with OpenSSH 10.6p1. The Pi server used OpenSSH 10.6p2. The tmux 3.8 session used a dedicated socket, `status off`, and inner `TERM=screen-256color`. Remote launch totals include connection and shell setup. The PTY is the terminal consumer in these rows.

| Transport                      | Launch to map marker P50 (range), ms | Input to help marker P50 (range), ms | Raw bytes through map / help reads, P50 |
| ------------------------------ | -----------------------------------: | -----------------------------------: | --------------------------------------: |
| WSL2 local PTY                 |                     4.56 (4.20–4.83) |                     0.39 (0.33–0.42) |                           6,116 / 1,024 |
| macOS local PTY                |                  16.08 (10.50–29.89) |                     0.60 (0.38–0.80) |                           6,116 / 1,024 |
| Pi 5 local PTY                 |                    4.90 (3.59–19.92) |                     1.18 (0.41–2.96) |                           6,116 / 1,024 |
| BeaglePlay local PTY           |                  21.61 (21.44–22.12) |                     1.67 (1.58–1.72) |                           6,116 / 1,024 |
| WSL2 → Pi 5 over SSH           |               230.46 (209.92–352.38) |                    4.85 (3.28–40.58) |                           6,277 / 2,248 |
| WSL2 → Pi 5 over SSH plus tmux |             540.91 (338.04–1,114.70) |                   16.51 (9.01–66.06) |                           6,755 / 1,921 |

The historical CLI samples below used `zdirstat tui --scan PATH` with the exact source revisions shown. All samples reached the map, opened help and exited through `q`. The Windows observations used `pywinpty` 3.1.2, `Backend.ConPTY`, and an 80×24 headless console. They end when the markers reach the ConPTY reader. The Windows Terminal GUI and macOS Terminal GUI were outside the measurement endpoint. A separate WSL2 run of `zdirstat render --scan PATH --glyphs ascii` at `84ea2faa` succeeded on the disposable tree. [CLI integration PR](https://github.com/zfogg/zdirstat/pull/38)

| Actual CLI, warm   | Release source | Launch to map marker P50 (range), ms | Input to help marker P50, ms |
| ------------------ | -------------- | -----------------------------------: | ---------------------------: |
| WSL2 disposable    | `84ea2faa`     |                     6.20 (5.71–7.14) |                         0.41 |
| WSL2 64×256        | `84ea2faa`     |               287.91 (270.81–460.16) |                         0.42 |
| Windows disposable | `cffef9e0`     |                  60.12 (55.93–73.05) |                         1.03 |
| Windows 64×256     | `cffef9e0`     |             893.10 (785.98–1,153.04) |                         0.91 |

Seven additional CLI samples at `54cacc0e` on the filesystem-cold WSL2 loop image reached the map marker in 7.21 ms median (6.52–9.18 ms) for disposable and 559.68 ms median (506.54–1,195.21 ms) for 64×256. Median input latency after the scan was 0.36 and 0.33 ms respectively.

The positional CLI at `59338f53` passed a separate WSL2 smoke on the disposable tree. `zdirstat PATH` and `zdirstat` from the tree both reported complete coverage and 8,392,777 apparent bytes. `zdirstat --tui PATH`, `zdirstat PATH --tui`, and `zdirstat --tui` from the tree each reached the map footer, opened help and exited with `q`. Three warm 64×256 runs of `zdirstat --tui PATH` at 80×24 reached the map marker in 145.05 ms median (141.05–148.87 ms), with 0.27 ms median input-to-help latency. [Positional CLI source](https://github.com/zfogg/zdirstat/commit/59338f5345fc466672d77f620f4b3a479fd1da0e)

The PTY readings above used the original comparison that ignored cursor controls and spaces. The refresh below uses the printable-run matcher. Both sets report bytes through the read containing the marker. Full encoded frame bytes come from the counted writer.

### Current positional CLI on filesystem-cold ext4

The #38 release build at `8a8c3724` used the same disposable and 64×256 trees on the 1 KiB WSL2 ext4 loop image. The counted probe was built against that revision's scanner and renderer. Scan-only, scan-to-counted-draw, and `zdirstat --tui PATH` each had five samples per tree. Every sample started with a fresh read-only mount and verified direct I/O. The counted probe reports the full encoded draw at 80×24. The real CLI runs report process launch to the map footer and the PTY bytes read through that marker. Each command does its own scan. [Measured CLI source](https://github.com/zfogg/zdirstat/commit/8a8c37248520b7b41b5f134f9a50847e1f1a243d)

| Tree       | Scan median (range), ms | Scan to counted map median (range), ms | Full encoded draw bytes | CLI launch to map marker median (range), ms | CLI bytes through marker read, median |
| ---------- | ----------------------: | -------------------------------------: | ----------------------: | ------------------------------------------: | ------------------------------------: |
| Disposable |        2.87 (2.58–3.23) |                       3.72 (3.09–4.28) |                   6,019 |                            8.71 (6.14–8.97) |                                 5,054 |
| 64×256     |  520.80 (502.95–734.53) |                 447.38 (441.63–514.05) |                   9,805 |                      481.38 (465.88–519.61) |                                 7,436 |

Both instrumented paths completed with full coverage and zero issues. Each separately remounted CLI sample reached the footer, opened help and exited with `q`. Independent cold invocations experience variable I/O and scheduling, so the scan-only median can exceed a separate scan-to-map median.

### Foreground scan with delayed storage

On the same image and source revision, `dm-delay` applied 0 ms or 8 ms to each block request. The device-mapped ext4 filesystem was remounted independently for each sample. All six 64×256 scanner runs covered 16,384 files and 128 descendant directories, with complete coverage, zero issues and 11,370 guest loop sectors read per run.

| Added delay per request | Samples | Cold scan median (range), ms |
| ----------------------- | ------: | ---------------------------: |
| 0 ms                    |       3 |       441.47 (440.90–455.71) |
| 8 ms                    |       3 | 4,740.12 (4,703.20–5,735.93) |

### Current positional CLI on Windows

The #38 release build at `8a8c3724` passed `zdirstat PATH` and `zdirstat` from the disposable tree on Windows NTFS, with complete coverage and 8,392,769 apparent bytes. `zdirstat --tui PATH`, `zdirstat PATH --tui` and `zdirstat --tui` from the tree reached the footer, opened help and exited cleanly in 80×24 ConPTY. The warm timings use `pywinpty` 3.1.2 with `Backend.ConPTY`, `Shift+Arrows` in the footer and `selection` in the help overlay. [Measured CLI source](https://github.com/zfogg/zdirstat/commit/8a8c37248520b7b41b5f134f9a50847e1f1a243d)

| Windows NTFS, warm positional CLI | Samples | Launch to map marker median (range), ms | Input to help marker median, ms | Bytes through map / help marker reads, median |
| --------------------------------- | ------: | --------------------------------------: | ------------------------------: | --------------------------------------------: |
| Disposable                        |       5 |                     58.19 (56.00–65.41) |                            0.92 |                                 3,162 / 1,024 |
| 64×256                            |       5 |                  839.50 (759.62–915.32) |                            0.77 |                                 3,675 / 1,024 |

## Comparators and follow-up

Build or identify the [#2 Dust reference](https://github.com/zfogg/zdirstat/issues/2) at `09f8f43d21d5706baa62375c966fbe33c29a38f1` (v1.2.8). Use its empty config, root-only JSON, separate file-count and allocated runs, and a matched worker budget. The common tree has no links, mounts, filters, ignore files or unreadable entries. Dust counts the same files in file-count mode. On Unix, account for its additional directory allocation, including the root, before comparing file bytes. File allocation is filesystem accounting and does not establish space reclaimable after deletion. For rg, clear `RIPGREP_CONFIG_PATH`, use `rg --files --hidden --no-ignore --color never -0` and verify the actual normalized path set. rg emits file paths without building a snapshot or collecting complete metadata. Compare command wall time across the tools and report the scanner's internal duration separately. The [#2 parity runner](https://github.com/zfogg/zdirstat/pull/39) implements these checks.

The #2 lane measured the same 64×256 shape on the workstation. With four trials per tool, process medians for native / Dust file count / Dust allocation / rg were 397.62 / 17.39 / 41.92 / 14.96 ms on a remounted WSL2 image and 1,175.85 / 291.31 / 238.97 / 60.58 ms on warm NTFS. rg reported the same 16,384 paths in every trial. Dust's root allocation report included 592,896 extra directory bytes on ext4 and 6,311,936 extra bytes on NTFS. On NTFS its ordinary-file fast path reports logical lengths. The dense file-data count agreed for this workload. Sparse files and hard-link objects require separate checks. [#2 measured parity and timings](https://github.com/zfogg/zdirstat/blob/5f96d3251cbfaadd264404de90df2e2b953febb8/docs/scan-parity.md#normalized-traversal-sample)

The 60 FPS comparison ceiling gives a 16.67 ms frame budget. At the time of these measurements, the read-only TUI paced scheduled redraws at 33 ms. The current TUI caps redraws at 20 FPS; see [map-tui.md](map-tui.md). Individual input-to-marker measurements on an idle map are latency samples. The #22 simulated revision burst can verify coalescing and idle behavior without establishing live indexing throughput.

After [#4–#7](https://github.com/zfogg/zdirstat/issues/4) and [#14](https://github.com/zfogg/zdirstat/issues/14), measure indexed reopen to first cached map and catch-up to the observed committed revision. Include aged-on-disk files, warm/cold queries, millions of paths, slow storage, controlled bulk moves/additions/deletions, daemon idle and active CPU, memory, and search latency. Track draw CPU and elapsed time percentiles, revision-to-application and revision-to-frame lag, and reconnect or backpressure recovery. Count database commit batches/s, stream batches/s, and client draws/s separately and check revision coverage over the burst and reconnect.
