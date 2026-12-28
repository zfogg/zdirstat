"""Generate deterministic SQLite fixture databases for zdirstat integration tests.

Run from the repository root:
    uv run --project tests python tests/fixtures/indexed/generate.py
"""

from __future__ import annotations

import gzip
import json
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

FIXTURES_DIR = Path(__file__).resolve().parent
REPO_ROOT = FIXTURES_DIR.parents[2]
if str(REPO_ROOT / "tests") not in sys.path:
    sys.path.insert(0, str(REPO_ROOT / "tests"))

from env_config import load_env, test_endpoint  # noqa: E402


def find_zdirstat_binary() -> Path:
    for candidate in (
        REPO_ROOT / "target" / "release" / "zdirstat",
        REPO_ROOT / "target" / "debug" / "zdirstat",
    ):
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        "zdirstat binary not found in target/release or target/debug; "
        "run `make build` first"
    )


def populate_tree(
    root: Path,
    *,
    num_dirs: int,
    files_per_dir: int,
    base_size: int,
) -> dict[str, Any]:
    root.mkdir(parents=True, exist_ok=True)
    total_apparent = 0
    total_files = 0
    sample_file: Path | None = None
    sample_file_size = 0

    for d_idx in range(num_dirs):
        sub = root / f"dir_{d_idx:03d}"
        sub.mkdir(parents=True, exist_ok=True)
        for f_idx in range(files_per_dir):
            size = base_size + ((d_idx * 31 + f_idx * 17) % 1024)
            file_path = sub / f"file_{f_idx:04d}.dat"
            file_path.write_bytes(b"z" * size)
            total_apparent += size
            total_files += 1
            if sample_file is None:
                sample_file = file_path
                sample_file_size = size

    assert sample_file is not None
    return {
        "root": str(root.resolve()),
        "sample_file": str(sample_file.resolve()),
        "sample_file_apparent_bytes": sample_file_size,
        "dirs": num_dirs,
        "files": total_files,
        "total_entries": 1 + num_dirs + total_files,
        "apparent_bytes": total_apparent,
    }


def index_tree(binary: Path, tree_root: Path, db_path: Path, state_dir: Path) -> None:
    if db_path.exists():
        db_path.unlink()
    env = load_env()
    env["ZDIRSTAT_ENDPOINT"] = test_endpoint()
    env["OTEL_SDK_DISABLED"] = "true"
    env["HOME"] = str(state_dir)
    env["XDG_STATE_HOME"] = str(state_dir / "state")
    env["XDG_CONFIG_HOME"] = str(state_dir / "config")
    proc = subprocess.run(
        [
            str(binary),
            "--indexed",
            "--refresh-index",
            "--scan-method",
            "walk",
            "--index-file",
            str(db_path),
            "--metric",
            "apparent",
            str(tree_root),
        ],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"zdirstat failed to build fixture {db_path}:\n"
            f"stdout: {proc.stdout}\nstderr: {proc.stderr}"
        )


def finalize_sqlite(db_path: Path) -> None:
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("PRAGMA wal_checkpoint(TRUNCATE)")
        conn.execute("PRAGMA journal_mode=DELETE")
        conn.execute("VACUUM")
        conn.commit()
    finally:
        conn.close()
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{db_path}{suffix}")
        if sidecar.exists():
            sidecar.unlink()


def create_empty_db(template_db: Path, empty_db: Path) -> None:
    shutil.copy2(template_db, empty_db)
    conn = sqlite3.connect(empty_db)
    try:
        tables = [
            row[0]
            for row in conn.execute(
                "SELECT name FROM sqlite_master "
                "WHERE type='table' AND name NOT LIKE 'sqlite_%'"
            ).fetchall()
        ]
        conn.execute("PRAGMA foreign_keys = OFF")
        for table in tables:
            if table == "state":
                conn.execute("UPDATE state SET revision = 0")
                continue
            conn.execute(f'DELETE FROM "{table}"')
        conn.commit()
        conn.execute("PRAGMA foreign_keys = ON")
        conn.execute("PRAGMA journal_mode=DELETE")
        conn.execute("VACUUM")
        conn.commit()
    finally:
        conn.close()
    for suffix in ("-wal", "-shm"):
        sidecar = Path(f"{empty_db}{suffix}")
        if sidecar.exists():
            sidecar.unlink()


def create_ntfs_fixture(tmp_path: Path, out_gz: Path) -> dict[str, Any] | None:
    """Build a compact gzip-compressed loopback NTFS fixture (25 dirs x 100 files)."""
    if shutil.which("mkfs.ntfs") is None or shutil.which("ntfs-3g") is None:
        return None
    sudo_ok = subprocess.run(["sudo", "-n", "true"], capture_output=True, check=False)
    if sudo_ok.returncode != 0:
        return None

    num_dirs = 25
    files_per_dir = 100
    file_size = 256
    img = tmp_path / "ntfs_fixture.img"
    mnt = tmp_path / "ntfs_mnt"
    mnt.mkdir(parents=True, exist_ok=True)
    subprocess.run(["truncate", "-s", "32M", str(img)], check=True)
    subprocess.run(
        ["mkfs.ntfs", "-F", "-Q", str(img)],
        check=True,
        capture_output=True,
    )
    loop = subprocess.run(
        ["sudo", "-n", "losetup", "--find", "--show", str(img)],
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    try:
        subprocess.run(
            ["sudo", "-n", "mount", "-t", "ntfs-3g", loop, str(mnt)],
            check=True,
        )
        try:
            for d_idx in range(num_dirs):
                sub = mnt / f"dir_{d_idx:03d}"
                sub.mkdir()
                for f_idx in range(files_per_dir):
                    (sub / f"file_{f_idx:03d}.bin").write_bytes(b"n" * file_size)
            subprocess.run(["sync"], check=True)
        finally:
            subprocess.run(["sudo", "-n", "umount", str(mnt)], check=False)
    finally:
        subprocess.run(["sudo", "-n", "losetup", "-d", loop], check=False)

    with img.open("rb") as src, gzip.open(out_gz, "wb", compresslevel=9) as dst:
        shutil.copyfileobj(src, dst)

    total_files = num_dirs * files_per_dir
    return {
        "image_gz": out_gz.name,
        "dirs": num_dirs,
        "files": total_files,
        "total_entries": 1 + num_dirs + total_files,
        "apparent_bytes": total_files * file_size,
    }


def main() -> None:
    binary = find_zdirstat_binary()
    FIXTURES_DIR.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="zdirstat-fixture-gen-") as tmp:
        tmp_path = Path(tmp)
        state_dir = tmp_path / "state"
        state_dir.mkdir()

        small_tree = tmp_path / "small_tree"
        small_meta = populate_tree(
            small_tree, num_dirs=12, files_per_dir=12, base_size=512
        )
        small_db = FIXTURES_DIR / "small.sqlite3"
        index_tree(binary, small_tree, small_db, state_dir)
        finalize_sqlite(small_db)

        large_tree = tmp_path / "large_tree"
        large_meta = populate_tree(
            large_tree, num_dirs=40, files_per_dir=100, base_size=256
        )
        large_db = FIXTURES_DIR / "large.sqlite3"
        index_tree(binary, large_tree, large_db, state_dir)
        finalize_sqlite(large_db)

        empty_db = FIXTURES_DIR / "empty.sqlite3"
        create_empty_db(small_db, empty_db)

        ntfs_gz = FIXTURES_DIR / "ntfs.img.gz"
        ntfs_meta = create_ntfs_fixture(tmp_path, ntfs_gz)

    manifest: dict[str, Any] = {
        "small": small_meta,
        "large": large_meta,
        "empty": {"db": "empty.sqlite3"},
    }
    if ntfs_meta is not None:
        manifest["ntfs"] = ntfs_meta
    (FIXTURES_DIR / "manifest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )
    # Remove any writer lock / staging artifacts created alongside the fixture DBs.
    for artifact in ("writer.lock", "staging"):
        target = FIXTURES_DIR / artifact
        if target.is_dir():
            shutil.rmtree(target)
        elif target.exists():
            target.unlink()
    print(f"Generated fixtures in {FIXTURES_DIR}:")
    for name in ("empty.sqlite3", "small.sqlite3", "large.sqlite3", "ntfs.img.gz"):
        path = FIXTURES_DIR / name
        if path.exists():
            print(f"  {name}: {path.stat().st_size:,} bytes")


if __name__ == "__main__":
    main()
