"""End-to-end integration and profiling tests for zdirstat server + CLI hybrid mode.

Verifies:
1. True O(1) cached directory lookups & scaling independence from subtree size N.
2. True O(1) cached single-file lookups.
3. In-flight filesystem mutation detection for both files and directories.
4. Pre-indexed DB + minimal client-side delta reconciliation (Level 2 & live watcher).
5. Empty / missing SQLite DB fallback where the client performs full local work.
6. Committed SQLite fixture DBs (`empty.sqlite3`, `small.sqlite3`, `large.sqlite3`).
7. Scan method selection & profiling for Dust walk (`walk`) and NTFS MFT (`auto`/`mft`).
"""

from __future__ import annotations

import concurrent.futures
import json
import socket
import time
import urllib.request
from collections.abc import Callable
from contextlib import AbstractContextManager
from pathlib import Path
from typing import Any

import pytest

from conftest import NtfsFixture, RunResult, ServerHandle, TreeSpec


def test_o1_cached_directory_scaling_small_vs_large(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """O(1) cached directory queries transfer bounded tiles and skip walking N files."""
    small = make_tree("o1_small", num_dirs=10, files_per_dir=10, base_size=512)
    large = make_tree("o1_large", num_dirs=35, files_per_dir=80, base_size=256)

    with start_server(roots=[small.root, large.root], run_indexer=True) as server:
        server.wait_indexed(small.root)
        server.wait_indexed(large.root)

        res_small = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(small.root),
            ]
        )
        assert res_small.returncode == 0, res_small.stderr

        res_large = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(large.root),
            ]
        )
        assert res_large.returncode == 0, res_large.stderr

    # Cold full-walk baseline on the large tree (no DB).
    res_cold_large = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(large.root),
        ]
    )
    assert res_cold_large.returncode == 0, res_cold_large.stderr

    # 1. Exact byte accuracy across all runs.
    assert res_small.profile.apparent_bytes == small.total_apparent_bytes
    assert res_large.profile.apparent_bytes == large.total_apparent_bytes
    assert res_cold_large.profile.apparent_bytes == large.total_apparent_bytes

    # 2. Both indexed directory hits used true O(1) fast path with zero crawling.
    for res, spec in ((res_small, small), (res_large, large)):
        p = res.profile
        assert p.mode == "server_o1_dir", p
        assert p.db_hit is True
        assert p.o1_fast_path is True
        assert p.dirs_stat == 1
        assert p.dirs_skipped == 1
        assert p.dirs_enumerated == 0
        assert p.files_stat == 0
        assert p.files_reused == spec.files
        assert p.total_entries == spec.total_entries

    # 3. O(1) bounded transfer: large tree is 28x bigger, yet transfers visible tiles.
    assert res_large.profile.server_entries_transferred < large.total_entries // 10, (
        f"Expected bounded O(1) transfer, got "
        f"{res_large.profile.server_entries_transferred} / {large.total_entries}"
    )

    # 4. Cold walk did full local work vs O(1) zero-walk cached path.
    assert res_cold_large.profile.db_hit is False
    assert res_cold_large.profile.o1_fast_path is False
    assert res_cold_large.profile.files_stat == large.files
    assert res_cold_large.profile.dirs_enumerated == large.dirs + 1
    assert res_cold_large.profile.local_scan_ms > 0.0
    assert res_large.profile.reconcile_ms < res_cold_large.profile.local_scan_ms, (
        f"Expected O(1) reconcile < cold scan: "
        f"{res_large.profile} vs {res_cold_large.profile}"
    )


def test_o1_cached_single_file_lookup(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Passing a single file to `--indexed=true` returns its exact size in O(1)."""
    tree = make_tree("o1_file_tree", num_dirs=10, files_per_dir=30, base_size=1024)

    with start_server(roots=[tree.root], run_indexer=True) as server:
        server.wait_indexed(tree.root)

        res = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.sample_file),
            ]
        )
        assert res.returncode == 0, res.stderr

    p = res.profile
    assert p.mode == "server_o1_file", p
    assert p.db_hit is True
    assert p.o1_fast_path is True
    assert p.server_entries_transferred == 1
    assert p.dirs_enumerated == 0
    assert p.files_stat == 1
    assert p.files_reused == 1
    assert p.total_entries == 1
    assert p.apparent_bytes == tree.sample_file_bytes


def test_inflight_single_file_mutation_detected_accurately(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
    tmp_path: Path,
) -> None:
    """If a file changes after DB commit, 1-stat verification returns the new size."""
    tree = make_tree("inflight_file", num_dirs=4, files_per_dir=10, base_size=1024)
    db_path = tmp_path / "inflight_file.sqlite3"

    # Build a static committed DB, then serve read-only (unwatched).
    build_res = run_zdirstat(
        [
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--index-file",
            str(db_path),
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert build_res.returncode == 0, build_res.stderr

    # Mutate the target file on disk after the DB was committed.
    extra = b"X" * 8192
    with tree.sample_file.open("ab") as fh:
        fh.write(extra)
    expected_new_size = tree.sample_file_bytes + len(extra)

    with start_server(index_file=db_path, run_indexer=False) as server:
        res = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.sample_file),
            ]
        )
        assert res.returncode == 0, res.stderr

    p = res.profile
    assert p.mode == "server_o1_file_inflight_refresh", p
    assert p.db_hit is True
    assert p.o1_fast_path is False
    assert p.server_entries_transferred == 1
    assert p.files_stat == 1
    assert p.entries_updated == 1
    assert p.apparent_bytes == expected_new_size


def test_partial_stale_db_minimal_client_delta_work_and_speedup(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
    tmp_path: Path,
) -> None:
    """When 1 of 25 dirs changed, client skips clean dirs and reconciles the delta."""
    tree = make_tree("delta_tree", num_dirs=25, files_per_dir=80, base_size=512)
    db_path = tmp_path / "delta_tree.sqlite3"

    # Pre-index the full 2,000-file tree into SQLite.
    build_res = run_zdirstat(
        [
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--index-file",
            str(db_path),
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert build_res.returncode == 0, build_res.stderr

    # Mutate ONLY dir_000: add a file, grow an existing file, delete a file.
    dirty_dir = tree.dir_paths[0]
    added_bytes = 16_384
    (dirty_dir / "brand_new.bin").write_bytes(b"N" * added_bytes)

    edited_file = dirty_dir / "file_0000.dat"
    grown_bytes = 4_096
    with edited_file.open("ab") as fh:
        fh.write(b"G" * grown_bytes)

    deleted_file = dirty_dir / "file_0001.dat"
    deleted_bytes = deleted_file.stat().st_size
    deleted_file.unlink()

    expected_bytes = (
        tree.total_apparent_bytes + added_bytes + grown_bytes - deleted_bytes
    )

    # Serve pre-indexed DB read-only so client performs Level 2 incremental dir-diff.
    with start_server(index_file=db_path, run_indexer=False) as server:
        res_hybrid = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.root),
            ]
        )
        assert res_hybrid.returncode == 0, res_hybrid.stderr

    # Cold full walk without DB for comparison.
    res_cold = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res_cold.returncode == 0, res_cold.stderr

    # Both must report the exact updated byte count.
    assert res_hybrid.profile.apparent_bytes == expected_bytes
    assert res_cold.profile.apparent_bytes == expected_bytes

    # Profile assertions proving minimal client delta work!
    hp = res_hybrid.profile
    assert hp.mode == "server_delta_reconcile", hp
    assert hp.db_hit is True
    assert hp.o1_fast_path is False
    assert hp.dirs_skipped >= 23, f"Expected >=23 clean dirs skipped, got {hp}"
    assert hp.dirs_enumerated <= 2, f"Expected <=2 dirs enumerated, got {hp}"
    assert hp.files_reused >= 1900, f"Expected >=1900 clean files reused, got {hp}"
    assert hp.files_stat < 120, f"Expected <120 files stat'd in dirty dir, got {hp}"
    assert hp.entries_added >= 1
    assert hp.entries_removed >= 1

    # Cold scan had to enumerate every directory and stat every file.
    cp = res_cold.profile
    assert cp.db_hit is False
    assert cp.files_reused == 0
    assert cp.files_stat == tree.files
    assert cp.dirs_enumerated == tree.dirs + 1
    assert hp.files_stat * 10 < cp.files_stat
    assert hp.reconcile_ms < max(cp.local_scan_ms * 3.0, 50.0), (
        f"Expected bounded minimal delta reconcile ({hp.reconcile_ms:.2f}ms) "
        f"vs full cold scan ({cp.local_scan_ms:.2f}ms)"
    )


def test_watched_server_root_mutation_accuracy_and_return_to_o1(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Mutating a watched root returns accurate new size and then resumes O(1)."""
    tree = make_tree("watched_mut", num_dirs=12, files_per_dir=30, base_size=512)

    with start_server(roots=[tree.root], run_indexer=True) as server:
        server.wait_indexed(tree.root)

        # Mutate the root directory directly (changes root mtime immediately!).
        added = 12_288
        (tree.root / "inflight_root_file.bin").write_bytes(b"R" * added)
        expected_new = tree.total_apparent_bytes + added

        # Immediate query: must be accurate whether caught by 1-stat or watcher commit.
        res_immediate = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.root),
            ]
        )
        assert res_immediate.returncode == 0, res_immediate.stderr
        assert res_immediate.profile.apparent_bytes == expected_new

        # Once watcher commits the change, subsequent queries hit O(1) fast path again.
        deadline = time.monotonic() + 10.0
        settled: RunResult | None = None
        while time.monotonic() < deadline:
            attempt = run_zdirstat(
                [
                    "--indexed=true",
                    "--server",
                    server.endpoint,
                    "--metric",
                    "apparent",
                    str(tree.root),
                ]
            )
            assert attempt.returncode == 0, attempt.stderr
            assert attempt.profile.apparent_bytes == expected_new
            if attempt.profile.o1_fast_path:
                settled = attempt
                break
            time.sleep(0.02)

        assert settled is not None, "Watched server did not settle back to O(1) path"
        assert settled.profile.mode == "server_o1_dir"
        assert settled.profile.dirs_enumerated == 0
        assert settled.profile.files_stat == 0


def test_empty_sqlite_fixture_db_falls_back_to_full_local_work(
    fixtures_dir: Path,
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Serving `empty.sqlite3` makes the CLI fall back to full local scanning."""
    empty_db = fixtures_dir / "empty.sqlite3"
    assert empty_db.is_file(), f"Missing fixture {empty_db}"

    tree = make_tree("empty_db_tree", num_dirs=20, files_per_dir=60, base_size=256)

    with start_server(index_file=empty_db, run_indexer=False) as empty_server:
        res_empty = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                empty_server.endpoint,
                "--metric",
                "apparent",
                str(tree.root),
            ]
        )
        assert res_empty.returncode == 0, res_empty.stderr

    # Compare against an O(1) cached server on the same tree.
    with start_server(roots=[tree.root], run_indexer=True) as cached_server:
        cached_server.wait_indexed(tree.root)
        res_cached = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                cached_server.endpoint,
                "--metric",
                "apparent",
                str(tree.root),
            ]
        )
        assert res_cached.returncode == 0, res_cached.stderr

    assert res_empty.profile.apparent_bytes == tree.total_apparent_bytes
    assert res_cached.profile.apparent_bytes == tree.total_apparent_bytes

    # Empty DB caused 100% local fallback work with zero cache reuse and did NOT
    # mutate the read-only fixture database.
    ep = res_empty.profile
    assert ep.db_hit is False
    assert ep.o1_fast_path is False
    assert ep.mode == "local_walk_dust", ep
    assert ep.scan_method == "walk"
    assert ep.files_reused == 0
    assert ep.files_stat == tree.files
    assert ep.dirs_enumerated == tree.dirs + 1
    assert ep.local_scan_ms > 0.0
    assert ep.writeback_attempted is True
    assert ep.writeback_committed is False

    # Cached server did zero local crawling.
    cp = res_cached.profile
    assert cp.o1_fast_path is True
    assert cp.files_stat == 0
    assert cp.dirs_enumerated == 0
    assert ep.local_scan_ms > cp.reconcile_ms


def test_no_server_no_db_fallback_and_dust_walk_profiling(
    make_tree: Callable[..., TreeSpec],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Without a DB/server, `--indexed=false` and bare `--indexed=true` run walk."""
    tree = make_tree("no_db_tree", num_dirs=10, files_per_dir=40, base_size=512)

    res_walk = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res_walk.returncode == 0, res_walk.stderr

    res_bare_indexed = run_zdirstat(
        [
            "--indexed=true",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res_bare_indexed.returncode == 0, res_bare_indexed.stderr

    for res in (res_walk, res_bare_indexed):
        p = res.profile
        assert p.apparent_bytes == tree.total_apparent_bytes
        assert p.mode == "local_walk_dust", p
        assert p.scan_method == "walk"
        assert p.db_hit is False
        assert p.o1_fast_path is False
        assert p.files_reused == 0
        assert p.files_stat == tree.files
        assert p.dirs_enumerated == tree.dirs + 1
        assert p.local_scan_ms > 0.0


def test_committed_fixture_dbs_small_and_large_o1_local_index(
    fixtures_dir: Path,
    fixture_manifest: dict[str, Any],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Committed `small.sqlite3` & `large.sqlite3` fixtures serve O(1) bounded views."""
    small_meta = fixture_manifest["small"]
    large_meta = fixture_manifest["large"]

    res_small = run_zdirstat(
        [
            "--indexed=true",
            "--index-file",
            str(fixtures_dir / "small.sqlite3"),
            "--metric",
            "apparent",
            small_meta["root"],
        ]
    )
    assert res_small.returncode == 0, res_small.stderr

    res_large = run_zdirstat(
        [
            "--indexed=true",
            "--index-file",
            str(fixtures_dir / "large.sqlite3"),
            "--metric",
            "apparent",
            large_meta["root"],
        ]
    )
    assert res_large.returncode == 0, res_large.stderr

    assert res_small.profile.apparent_bytes == small_meta["apparent_bytes"]
    assert res_large.profile.apparent_bytes == large_meta["apparent_bytes"]

    for res, meta in ((res_small, small_meta), (res_large, large_meta)):
        p = res.profile
        assert p.mode == "local_index_o1", p
        assert p.db_hit is True
        assert p.o1_fast_path is True
        assert p.dirs_enumerated == 0
        assert p.files_stat == 0
        assert p.files_reused == meta["files"]
        assert p.total_entries == meta["total_entries"]

    # Bounded O(1) visible tiles retained from the 4,000+ entry fixture DB.
    assert (
        res_large.profile.server_entries_transferred < large_meta["total_entries"] // 10
    )


def test_auto_scan_method_on_non_ntfs_picks_walk_cleanly(
    make_tree: Callable[..., TreeSpec],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """On non-NTFS, `--scan-method auto` picks Dust walk with zero MFT warning."""
    tree = make_tree("auto_non_ntfs", num_dirs=6, files_per_dir=20, base_size=256)

    res = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "auto",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res.returncode == 0, res.stderr
    assert "NTFS MFT fallback" not in res.stderr
    assert res.profile.apparent_bytes == tree.total_apparent_bytes
    assert res.profile.scan_method == "walk"
    assert res.profile.mode == "local_walk_dust"
    assert res.profile.files_stat == tree.files


def test_ntfs_mft_auto_default_and_speedup_over_walk(
    ntfs_fixture: NtfsFixture | None,
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """On a real mounted NTFS partition, `auto` defaults to MFT and beats `walk`."""
    if ntfs_fixture is None:
        pytest.skip(
            "No mounted NTFS test directory with passwordless sudo on this host"
        )

    target = str(ntfs_fixture.mount_path)
    res_auto = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "auto",
            "--metric",
            "apparent",
            target,
        ],
        use_sudo=True,
        timeout=120.0,
    )
    assert res_auto.returncode == 0, res_auto.stderr

    res_mft = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "mft",
            "--metric",
            "apparent",
            target,
        ],
        use_sudo=True,
        timeout=120.0,
    )
    assert res_mft.returncode == 0, res_mft.stderr

    res_walk = run_zdirstat(
        [
            "--indexed=false",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            target,
        ],
        use_sudo=True,
        timeout=120.0,
    )
    assert res_walk.returncode == 0, res_walk.stderr

    # Verify `auto` defaulted to NTFS MFT, while `walk` used Dust walk.
    assert res_auto.profile.scan_method == "mft", res_auto.profile
    assert res_auto.profile.mode == "local_mft", res_auto.profile
    assert res_auto.profile.dirs_enumerated == 0
    assert res_auto.profile.files_stat == 0
    assert res_mft.profile.scan_method == "mft", res_mft.profile
    assert res_mft.profile.mode == "local_mft", res_mft.profile
    assert res_walk.profile.scan_method == "walk", res_walk.profile
    assert res_walk.profile.mode == "local_walk_dust", res_walk.profile
    assert res_walk.profile.files_stat > 0

    # Verify exact bytes on the fixture image (or non-zero on host NTFS mount).
    if ntfs_fixture.expected_apparent_bytes is not None:
        assert res_auto.profile.apparent_bytes == ntfs_fixture.expected_apparent_bytes
        assert res_mft.profile.apparent_bytes == ntfs_fixture.expected_apparent_bytes
        assert res_walk.profile.apparent_bytes == ntfs_fixture.expected_apparent_bytes
    else:
        assert (res_auto.profile.apparent_bytes or 0) > 0
        assert (res_mft.profile.apparent_bytes or 0) > 0
        assert (res_walk.profile.apparent_bytes or 0) > 0

    # Verify MFT is faster than filesystem walk on the NTFS partition.
    assert res_auto.profile.local_scan_ms < res_walk.profile.local_scan_ms, (
        f"Expected NTFS auto (MFT) ({res_auto.profile.local_scan_ms:.1f}ms) "
        f"< walk ({res_walk.profile.local_scan_ms:.1f}ms)"
    )
    assert res_mft.profile.local_scan_ms < res_walk.profile.local_scan_ms, (
        f"Expected NTFS MFT ({res_mft.profile.local_scan_ms:.1f}ms) "
        f"< walk ({res_walk.profile.local_scan_ms:.1f}ms)"
    )


def test_writeback_unindexed_root_to_server_makes_next_query_o1(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Scanning an unindexed dir on a writable server writes back so next is O(1)."""
    initial_root = make_tree("wb_init", num_dirs=2, files_per_dir=5, base_size=256)
    new_tree = make_tree("wb_new", num_dirs=20, files_per_dir=50, base_size=512)

    with start_server(roots=[initial_root.root], run_indexer=True) as server:
        server.wait_indexed(initial_root.root)

        # Run 1: `new_tree` is not in the server's DB yet -> client scans locally and
        # writes the verified snapshot back to the server under its single writer.
        res1 = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(new_tree.root),
            ]
        )
        assert res1.returncode == 0, res1.stderr
        assert res1.profile.apparent_bytes == new_tree.total_apparent_bytes
        assert res1.profile.db_hit is False
        assert res1.profile.o1_fast_path is False
        assert res1.profile.files_stat == new_tree.files
        assert res1.profile.writeback_attempted is True
        assert res1.profile.writeback_committed is True
        assert res1.profile.writeback_entries == new_tree.total_entries

        # Run 2: IMMEDIATELY after writeback, querying the directory hits true O(1)!
        res2 = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(new_tree.root),
            ]
        )
        assert res2.returncode == 0, res2.stderr
        p2 = res2.profile
        assert p2.apparent_bytes == new_tree.total_apparent_bytes
        assert p2.mode == "server_o1_dir", p2
        assert p2.db_hit is True
        assert p2.o1_fast_path is True
        assert p2.dirs_enumerated == 0
        assert p2.files_stat == 0
        assert p2.files_reused == new_tree.files
        assert p2.server_entries_transferred < new_tree.total_entries // 5

        # Run 3: querying a single file inside the written-back root also hits O(1)!
        res3 = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(new_tree.sample_file),
            ]
        )
        assert res3.returncode == 0, res3.stderr
        p3 = res3.profile
        assert p3.apparent_bytes == new_tree.sample_file_bytes
        assert p3.mode == "server_o1_file", p3
        assert p3.o1_fast_path is True
        assert p3.server_entries_transferred == 1

        # Run 4: mutate the written-back tree and verify the live watcher catches it.
        extra = 16_384
        (new_tree.root / "post_wb_file.bin").write_bytes(b"W" * extra)
        expected_after = new_tree.total_apparent_bytes + extra

        res4 = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(new_tree.root),
            ]
        )
        assert res4.returncode == 0, res4.stderr
        assert res4.profile.apparent_bytes == expected_after

        # And subsequent query settles back to O(1) with the updated total!
        settled = False
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            probe = run_zdirstat(
                [
                    "--indexed=true",
                    "--server",
                    server.endpoint,
                    "--metric",
                    "apparent",
                    str(new_tree.root),
                ]
            )
            assert probe.returncode == 0, probe.stderr
            assert probe.profile.apparent_bytes == expected_after
            if probe.profile.o1_fast_path:
                settled = True
                break
            time.sleep(0.05)
        assert settled, "Written-back watched root did not settle back to O(1)"


def test_writeback_offline_local_fallback_makes_next_query_o1(
    make_tree: Callable[..., TreeSpec],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Offline bare `--indexed=true` writes local scan back so next run is O(1)."""
    tree = make_tree("wb_offline", num_dirs=15, files_per_dir=40, base_size=512)

    # Run 1: no server/DB -> local scan + writeback to default local SQLite DB.
    res1 = run_zdirstat(
        [
            "--indexed=true",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res1.returncode == 0, res1.stderr
    assert res1.profile.apparent_bytes == tree.total_apparent_bytes
    assert res1.profile.mode == "local_walk_dust", res1.profile
    assert res1.profile.db_hit is False
    assert res1.profile.files_stat == tree.files
    assert res1.profile.writeback_attempted is True
    assert res1.profile.writeback_committed is True
    assert res1.profile.writeback_entries == tree.total_entries

    # Run 2: immediately reads the written-back local SQLite DB in O(1)!
    res2 = run_zdirstat(
        [
            "--indexed=true",
            "--scan-method",
            "walk",
            "--metric",
            "apparent",
            str(tree.root),
        ]
    )
    assert res2.returncode == 0, res2.stderr
    p2 = res2.profile
    assert p2.apparent_bytes == tree.total_apparent_bytes
    assert p2.mode == "local_index_o1", p2
    assert p2.db_hit is True
    assert p2.o1_fast_path is True
    assert p2.dirs_enumerated == 0
    assert p2.files_stat == 0
    assert p2.files_reused == tree.files
    assert p2.server_entries_transferred < tree.total_entries // 5


def test_writeback_concurrent_cli_and_indexer_race_safety(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """Concurrent CLI writebacks and live filesystem mutations stay race-free."""
    anchor = make_tree("race_anchor", num_dirs=2, files_per_dir=5, base_size=256)
    shared_tree = make_tree("race_shared", num_dirs=12, files_per_dir=30, base_size=512)

    with start_server(roots=[anchor.root], run_indexer=True) as server:
        server.wait_indexed(anchor.root)

        # Phase 1: 4 concurrent CLI clients scan & push the same unindexed root at once.
        def query_once() -> RunResult:
            return run_zdirstat(
                [
                    "--indexed=true",
                    "--server",
                    server.endpoint,
                    "--metric",
                    "apparent",
                    str(shared_tree.root),
                ]
            )

        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            futs = [pool.submit(query_once) for _ in range(4)]
            results = [f.result() for f in futs]

        for res in results:
            assert res.returncode == 0, res.stderr
            assert res.profile.apparent_bytes == shared_tree.total_apparent_bytes
        assert any(r.profile.writeback_committed for r in results)

        # After concurrent ingest, a follow-up query must be a clean O(1) hit.
        after_ingest = query_once()
        assert after_ingest.returncode == 0, after_ingest.stderr
        assert after_ingest.profile.o1_fast_path is True
        assert after_ingest.profile.mode == "server_o1_dir"

        # Phase 2: mutate files across dirs while firing concurrent CLI reads.
        added_total = 0
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            query_futs: list[concurrent.futures.Future[RunResult]] = []
            for idx in range(6):
                payload = b"M" * (4096 * (idx + 1))
                (shared_tree.dir_paths[idx] / f"race_{idx}.bin").write_bytes(payload)
                added_total += len(payload)
                query_futs.append(pool.submit(query_once))
                time.sleep(0.02)
            for fut in query_futs:
                res = fut.result()
                assert res.returncode == 0, res.stderr
                assert (res.profile.apparent_bytes or 0) >= (
                    shared_tree.total_apparent_bytes
                )

        # Phase 3: once mutations stop, server & CLI must agree on the EXACT final
        # live total (no stale overwrite!) and settle cleanly into O(1).
        expected_final = shared_tree.total_apparent_bytes + added_total
        settled: RunResult | None = None
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            res = query_once()
            assert res.returncode == 0, res.stderr
            assert res.profile.apparent_bytes == expected_final
            if res.profile.o1_fast_path:
                settled = res
                break
            time.sleep(0.05)

        assert settled is not None, "Did not settle to O(1) after concurrent mutations"
        assert settled.profile.mode == "server_o1_dir"
        assert settled.profile.dirs_enumerated == 0
        assert settled.profile.files_stat == 0


def test_ingest_rejects_stale_timestamp_upsert_race(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """A stale client upsert (older observed_at) must never overwrite newer DB data."""
    tree = make_tree("stale_race", num_dirs=4, files_per_dir=10, base_size=1024)

    with start_server(roots=[tree.root], run_indexer=True) as server:
        server.wait_indexed(tree.root)

        # Craft a stale POST /v1/ingest payload with an ancient timestamp (epoch + 1s)
        # trying to overwrite `sample_file` with a bogus smaller size (1 byte).
        sample_stat = tree.sample_file.stat()
        stale_payload = {
            "kind": "delta",
            "scope": "unix:" + str(tree.sample_file).encode().hex(),
            "changes": [
                {
                    "op": "put",
                    "observation": {
                        "path": "unix:" + str(tree.sample_file).encode().hex(),
                        "kind": "File",
                        "object": {
                            "volume": sample_stat.st_dev,
                            "file": str(sample_stat.st_ino),
                        },
                        "links": sample_stat.st_nlink,
                        "bytes": {
                            "apparent": {"Known": 1},
                            "allocated": {"Known": 1},
                        },
                        "observed_at": "1000000000",
                        "modified_at": "1000000000",
                        "created_at": None,
                    },
                    "coverage": "Complete",
                }
            ],
        }
        req = urllib.request.Request(
            f"{server.endpoint}/v1/ingest",
            data=json.dumps(stale_payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            ingest_reply = json.loads(resp.read().decode("utf-8"))

        # Server must accept cleanly as a no-op with 0 committed changes!
        assert ingest_reply["accepted"] is True
        assert ingest_reply["committed_changes"] == 0

        # Querying the tree & file must still return the exact real byte counts in O(1).
        res_file = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.sample_file),
            ]
        )
        assert res_file.returncode == 0, res_file.stderr
        assert res_file.profile.o1_fast_path is True
        assert res_file.profile.apparent_bytes == tree.sample_file_bytes

        res_dir = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(tree.root),
            ]
        )
        assert res_dir.returncode == 0, res_dir.stderr
        assert res_dir.profile.o1_fast_path is True
        assert res_dir.profile.apparent_bytes == tree.total_apparent_bytes


def test_full_root_writeback_nested_file_changed_before_watch_attach_not_stale(
    make_tree: Callable[..., TreeSpec],
    start_server: Callable[..., AbstractContextManager[ServerHandle]],
    run_zdirstat: Callable[..., RunResult],
    tmp_path: Path,
) -> None:
    """Nested file edit before watcher attach is never served stale as fresh."""
    anchor = make_tree("wb_race_anchor", num_dirs=1, files_per_dir=2, base_size=256)
    race_root = (tmp_path / "wb_nested_race").resolve()
    subdir = race_root / "subdir"
    nested_file = subdir / "file.bin"
    subdir.mkdir(parents=True)
    nested_file.write_bytes(b"a" * 100)

    def encode_path(path: Path) -> str:
        return "unix:" + str(path).encode("utf-8").hex()

    def make_entry(path: Path, kind: str) -> dict[str, Any]:
        st = path.stat()
        now_ns = str(time.time_ns())
        size = st.st_size if kind == "File" else 0
        return {
            "observation": {
                "path": encode_path(path),
                "kind": kind,
                "object": {"volume": st.st_dev, "file": str(st.st_ino)},
                "links": st.st_nlink,
                "bytes": {
                    "apparent": {"Known": size},
                    "allocated": {"Known": st.st_blocks * 512 if kind == "File" else 0},
                },
                "observed_at": now_ns,
                "modified_at": str(st.st_mtime_ns),
                "created_at": None,
            },
            "coverage": "Complete",
        }

    # Capture client snapshot of root/subdir/file (100 B) BEFORE watcher attachment.
    stale_entries = [
        make_entry(race_root, "Directory"),
        make_entry(subdir, "Directory"),
        make_entry(nested_file, "File"),
    ]
    root_mtime_before = race_root.stat().st_mtime_ns

    # Mutate root/subdir/file in place to 4096 B before any watcher attaches;
    # root's own directory mtime does NOT change.
    nested_file.write_bytes(b"b" * 4096)
    assert race_root.stat().st_mtime_ns == root_mtime_before

    with start_server(roots=[anchor.root], run_indexer=True) as server:
        server.wait_indexed(anchor.root)

        # Push unfenced full_root payload (watcher attaches AFTER the nested edit).
        payload = {
            "kind": "full_root",
            "root": encode_path(race_root),
            "entries": stale_entries,
        }
        req = urllib.request.Request(
            f"{server.endpoint}/v1/ingest",
            data=json.dumps(payload).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(req, timeout=10.0) as resp:
            reply = json.loads(resp.read().decode("utf-8"))
        assert reply["accepted"] is True
        assert reply["committed_changes"] == 3

        # Immediate query must NEVER return the stale 100-byte size!
        res_immediate = run_zdirstat(
            [
                "--indexed=true",
                "--server",
                server.endpoint,
                "--metric",
                "apparent",
                str(race_root),
            ]
        )
        assert res_immediate.returncode == 0, res_immediate.stderr
        assert res_immediate.profile.apparent_bytes == 4096

        # Once background reconciliation completes, queries settle to O(1) with 4096 B.
        settled: RunResult | None = None
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            attempt = run_zdirstat(
                [
                    "--indexed=true",
                    "--server",
                    server.endpoint,
                    "--metric",
                    "apparent",
                    str(race_root),
                ]
            )
            assert attempt.returncode == 0, attempt.stderr
            assert attempt.profile.apparent_bytes == 4096
            if attempt.profile.o1_fast_path:
                settled = attempt
                break
            time.sleep(0.03)

        assert settled is not None, (
            "Unfenced full-root ingest did not reconcile to O(1)"
        )
        assert settled.profile.mode == "server_o1_dir"
        assert settled.profile.apparent_bytes == 4096


@pytest.mark.parametrize("otel_mode", ["disabled", "spaniel", "dead_port"])
def test_otel_telemetry_overhead_across_configs(
    otel_mode: str,
    make_tree: Callable[..., TreeSpec],
    run_zdirstat: Callable[..., RunResult],
) -> None:
    """OTEL enabled (Spaniel or unreachable port) adds negligible CLI latency."""
    tree = make_tree(f"otel_{otel_mode}", num_dirs=4, files_per_dir=15, base_size=256)
    base_args = [
        "--indexed=false",
        "--scan-method",
        "walk",
        "--metric",
        "apparent",
        str(tree.root),
    ]

    if otel_mode == "disabled":
        res = run_zdirstat(
            base_args,
            env_overrides={"OTEL_SDK_DISABLED": "true"},
            env_unset=[
                "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS",
                "GOTEL_SHUTDOWN_TIMEOUT_NS",
            ],
        )
        assert res.returncode == 0, res.stderr
        assert res.profile.apparent_bytes == tree.total_apparent_bytes
        assert res.wall_ms < 250.0, f"disabled OTEL unexpectedly slow: {res.wall_ms}ms"
        return

    if otel_mode == "spaniel":
        try:
            with socket.create_connection(("127.0.0.1", 29462), timeout=0.5):
                pass
        except OSError:
            pytest.skip("Spaniel OTLP collector is not listening on 127.0.0.1:29462")

        # 1. With explicit nanosecond shutdown cap (5ms = 5_000_000 ns):
        res_ns = run_zdirstat(
            base_args,
            env_overrides={
                "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:29462",
                "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS": "5000000",
            },
            env_unset=["OTEL_SDK_DISABLED", "GOTEL_SHUTDOWN_TIMEOUT_NS"],
        )
        assert res_ns.returncode == 0, res_ns.stderr
        assert res_ns.profile.apparent_bytes == tree.total_apparent_bytes
        assert res_ns.wall_ms < 200.0, (
            f"Spaniel OTEL with 5ms ns cap took {res_ns.wall_ms:.1f}ms"
        )

        # 2. With default CLI shutdown cap (no env override): must not stall ~1000ms.
        res_default = run_zdirstat(
            base_args,
            env_overrides={"OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:29462"},
            env_unset=[
                "OTEL_SDK_DISABLED",
                "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS",
                "GOTEL_SHUTDOWN_TIMEOUT_NS",
            ],
        )
        assert res_default.returncode == 0, res_default.stderr
        assert res_default.profile.apparent_bytes == tree.total_apparent_bytes
        assert res_default.wall_ms < 350.0, (
            f"Spaniel OTEL with default CLI cap stalled: {res_default.wall_ms:.1f}ms"
        )
        return

    # otel_mode == "dead_port": bind an ephemeral port, close it, and verify in Python
    # that nothing is listening there before pointing OTEL at it.
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        dead_port = probe.getsockname()[1]

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as verify:
        verify.settimeout(0.5)
        err_code = verify.connect_ex(("127.0.0.1", dead_port))
        assert err_code != 0, f"Expected nothing listening on 127.0.0.1:{dead_port}"

    # 1. With explicit nanosecond shutdown cap (5ms = 5_000_000 ns):
    res_dead_ns = run_zdirstat(
        base_args,
        env_overrides={
            "OTEL_EXPORTER_OTLP_ENDPOINT": f"http://127.0.0.1:{dead_port}",
            "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS": "5000000",
        },
        env_unset=["OTEL_SDK_DISABLED", "GOTEL_SHUTDOWN_TIMEOUT_NS"],
    )
    assert res_dead_ns.returncode == 0, res_dead_ns.stderr
    assert res_dead_ns.stderr == ""
    assert res_dead_ns.profile.apparent_bytes == tree.total_apparent_bytes
    assert res_dead_ns.wall_ms < 200.0, (
        f"Dead-port OTEL with 5ms ns cap took {res_dead_ns.wall_ms:.1f}ms"
    )

    # 2. With default CLI shutdown cap (no env override): must not stall ~950ms.
    res_dead_default = run_zdirstat(
        base_args,
        env_overrides={"OTEL_EXPORTER_OTLP_ENDPOINT": f"http://127.0.0.1:{dead_port}"},
        env_unset=[
            "OTEL_SDK_DISABLED",
            "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS",
            "GOTEL_SHUTDOWN_TIMEOUT_NS",
        ],
    )
    assert res_dead_default.returncode == 0, res_dead_default.stderr
    assert res_dead_default.stderr == ""
    assert res_dead_default.profile.apparent_bytes == tree.total_apparent_bytes
    assert res_dead_default.wall_ms < 350.0, (
        f"OTEL pointing at dead port {dead_port} stalled: "
        f"{res_dead_default.wall_ms:.1f}ms"
    )
