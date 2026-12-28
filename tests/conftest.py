"""Shared pytest fixtures and profiling harnesses for zdirstat integration tests."""

from __future__ import annotations

import gzip
import itertools
import json
import re
import shutil
import subprocess
import time
import urllib.error
import urllib.request
from collections.abc import Callable, Generator
from contextlib import AbstractContextManager, contextmanager
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest

from env_config import load_env, test_endpoint

REPO_ROOT = Path(__file__).resolve().parent.parent
FIXTURES_DIR = Path(__file__).resolve().parent / "fixtures" / "indexed"
LISTEN_RE = re.compile(r"zdirstat API listening at (https?://\S+)")


def decode_api_path(raw: str) -> str:
    """Decode `codec::path` API values (`unix:<hex>` or `windows:<utf16le-hex>`)."""
    if raw.startswith("unix:"):
        return bytes.fromhex(raw[5:]).decode("utf-8", errors="surrogateescape")
    if raw.startswith("windows:"):
        return bytes.fromhex(raw[8:]).decode("utf-16-le", errors="surrogateescape")
    return raw


@dataclass(frozen=True)
class ProfileStats:
    mode: str
    scan_method: str
    db_hit: bool
    o1_fast_path: bool
    server_fetch_ms: float
    server_entries_transferred: int
    reconcile_ms: float
    local_scan_ms: float
    render_ms: float
    total_ms: float
    dirs_stat: int
    dirs_skipped: int
    dirs_enumerated: int
    files_stat: int
    files_reused: int
    entries_added: int
    entries_updated: int
    entries_removed: int
    total_entries: int
    apparent_bytes: int | None
    allocated_bytes: int | None
    writeback_attempted: bool
    writeback_committed: bool
    writeback_entries: int
    writeback_ms: float

    @classmethod
    def from_json(cls, data: dict[str, Any]) -> ProfileStats:
        return cls(
            mode=str(data.get("mode", "")),
            scan_method=str(data.get("scan_method", "")),
            db_hit=bool(data.get("db_hit", False)),
            o1_fast_path=bool(data.get("o1_fast_path", False)),
            server_fetch_ms=float(data.get("server_fetch_ms", 0.0)),
            server_entries_transferred=int(data.get("server_entries_transferred", 0)),
            reconcile_ms=float(data.get("reconcile_ms", 0.0)),
            local_scan_ms=float(data.get("local_scan_ms", 0.0)),
            render_ms=float(data.get("render_ms", 0.0)),
            total_ms=float(data.get("total_ms", 0.0)),
            dirs_stat=int(data.get("dirs_stat", 0)),
            dirs_skipped=int(data.get("dirs_skipped", 0)),
            dirs_enumerated=int(data.get("dirs_enumerated", 0)),
            files_stat=int(data.get("files_stat", 0)),
            files_reused=int(data.get("files_reused", 0)),
            entries_added=int(data.get("entries_added", 0)),
            entries_updated=int(data.get("entries_updated", 0)),
            entries_removed=int(data.get("entries_removed", 0)),
            total_entries=int(data.get("total_entries", 0)),
            apparent_bytes=(
                int(data["apparent_bytes"])
                if data.get("apparent_bytes") is not None
                else None
            ),
            allocated_bytes=(
                int(data["allocated_bytes"])
                if data.get("allocated_bytes") is not None
                else None
            ),
            writeback_attempted=bool(data.get("writeback_attempted", False)),
            writeback_committed=bool(data.get("writeback_committed", False)),
            writeback_entries=int(data.get("writeback_entries", 0)),
            writeback_ms=float(data.get("writeback_ms", 0.0)),
        )


@dataclass(frozen=True)
class RunResult:
    returncode: int
    stdout: str
    stderr: str
    wall_ms: float
    profile: ProfileStats


@dataclass(frozen=True)
class TreeSpec:
    root: Path
    dir_paths: list[Path]
    dirs: int
    files: int
    total_entries: int
    total_apparent_bytes: int
    sample_file: Path
    sample_file_bytes: int


class ServerHandle:
    """Running `zdirstat server` subprocess bound to an ephemeral loopback port."""

    def __init__(self, proc: subprocess.Popen[str], endpoint: str) -> None:
        self.proc = proc
        self.endpoint = endpoint

    def status(self) -> dict[str, Any]:
        req = urllib.request.Request(f"{self.endpoint}/v1/status", method="GET")
        with urllib.request.urlopen(req, timeout=5.0) as resp:
            return json.loads(resp.read().decode("utf-8"))

    def wait_indexed(self, root: Path, timeout: float = 30.0) -> dict[str, Any]:
        target = str(root.resolve())
        deadline = time.monotonic() + timeout
        last_status: dict[str, Any] = {}
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                stderr = self.proc.stderr.read() if self.proc.stderr else ""
                raise RuntimeError(
                    f"zdirstat server exited early ({self.proc.returncode}): {stderr}"
                )
            try:
                status = self.status()
                last_status = status
                roots = status.get("roots", [])
                progress = status.get("progress", [])
                root_ready = any(
                    Path(decode_api_path(str(entry.get("root", "")))).resolve()
                    == Path(target)
                    and int(entry.get("revision", 0)) > 0
                    for entry in roots
                )
                active = any(
                    entry.get("phase") in {"queued", "scanning", "committing"}
                    for entry in progress
                )
                if root_ready and not active:
                    return status
            except (urllib.error.URLError, TimeoutError, OSError):
                pass
            time.sleep(0.01)
        raise TimeoutError(
            f"Timed out waiting for server to finish indexing {target}; "
            f"last status: {last_status}"
        )

    def stop(self) -> None:
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5.0)


@pytest.fixture(scope="session")
def repo_root() -> Path:
    return REPO_ROOT


@pytest.fixture(scope="session")
def zdirstat_bin(repo_root: Path) -> Path:
    for candidate in (
        repo_root / "target" / "release" / "zdirstat",
        repo_root / "target" / "debug" / "zdirstat",
    ):
        if candidate.is_file():
            return candidate
    pytest.fail(
        "zdirstat binary not found in target/release or target/debug; "
        "run `make build DEBUG=0` first"
    )


@pytest.fixture(scope="session")
def fixtures_dir() -> Path:
    return FIXTURES_DIR


@pytest.fixture(scope="session")
def fixture_manifest(fixtures_dir: Path) -> dict[str, Any]:
    manifest_path = fixtures_dir / "manifest.json"
    if not manifest_path.is_file():
        pytest.fail(
            f"Missing {manifest_path}; run `uv run --project tests "
            "python tests/fixtures/indexed/generate.py`"
        )
    return json.loads(manifest_path.read_text(encoding="utf-8"))


@pytest.fixture
def isolated_env(tmp_path: Path) -> dict[str, str]:
    home = tmp_path / "home"
    state = tmp_path / "xdg_state"
    config = tmp_path / "xdg_config"
    home.mkdir(parents=True, exist_ok=True)
    state.mkdir(parents=True, exist_ok=True)
    config.mkdir(parents=True, exist_ok=True)

    env = load_env()
    env["ZDIRSTAT_ENDPOINT"] = test_endpoint()
    env["ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS"] = "5000000"
    env["ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND"] = "100000"
    env["HOME"] = str(home)
    env["XDG_STATE_HOME"] = str(state)
    env["XDG_CONFIG_HOME"] = str(config)
    env.pop("ZDIRSTAT_PROFILE_OUTPUT", None)
    env.pop("OTEL_SDK_DISABLED", None)
    env.pop("OTEL_EXPORTER_OTLP_ENDPOINT", None)
    env.pop("GOTEL_SHUTDOWN_TIMEOUT_NS", None)
    return env


@pytest.fixture
def run_zdirstat(
    zdirstat_bin: Path,
    isolated_env: dict[str, str],
    tmp_path: Path,
) -> Callable[..., RunResult]:
    counter = itertools.count(1)

    def _run(
        args: list[str],
        *,
        env_overrides: dict[str, str] | None = None,
        env_unset: list[str] | None = None,
        use_sudo: bool = False,
        timeout: float = 120.0,
    ) -> RunResult:
        run_id = next(counter)
        profile_path = tmp_path / f"profile_{run_id:03d}.json"
        if profile_path.exists():
            profile_path.unlink()

        env = isolated_env.copy()
        env["ZDIRSTAT_PROFILE_OUTPUT"] = str(profile_path)
        if env_unset:
            for key in env_unset:
                env.pop(key, None)
        if env_overrides:
            env.update(env_overrides)

        if use_sudo:
            cmd = [
                "sudo",
                "-n",
                "ZDIRSTAT_OTEL_SHUTDOWN_TIMEOUT_NS=5000000",
                f"ZDIRSTAT_PROFILE_OUTPUT={profile_path}",
                f"ZDIRSTAT_ENDPOINT={env['ZDIRSTAT_ENDPOINT']}",
                str(zdirstat_bin),
                *args,
            ]
        else:
            cmd = [str(zdirstat_bin), *args]

        started = time.perf_counter()
        proc = subprocess.run(
            cmd,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        wall_ms = (time.perf_counter() - started) * 1000.0

        if profile_path.is_file():
            raw = json.loads(profile_path.read_text(encoding="utf-8"))
            profile = ProfileStats.from_json(raw)
        else:
            profile = ProfileStats.from_json({})

        return RunResult(
            returncode=proc.returncode,
            stdout=proc.stdout,
            stderr=proc.stderr,
            wall_ms=wall_ms,
            profile=profile,
        )

    return _run


@pytest.fixture
def make_tree(tmp_path: Path) -> Callable[..., TreeSpec]:
    def _make(
        name: str,
        *,
        num_dirs: int,
        files_per_dir: int,
        base_size: int = 512,
    ) -> TreeSpec:
        root = tmp_path / name
        root.mkdir(parents=True, exist_ok=True)
        dir_paths: list[Path] = []
        total_apparent = 0
        total_files = 0
        sample_file: Path | None = None
        sample_file_bytes = 0

        for d_idx in range(num_dirs):
            sub = root / f"dir_{d_idx:03d}"
            sub.mkdir(parents=True, exist_ok=True)
            dir_paths.append(sub)
            for f_idx in range(files_per_dir):
                size = base_size + ((d_idx * 29 + f_idx * 13) % 1024)
                file_path = sub / f"file_{f_idx:04d}.dat"
                file_path.write_bytes(b"a" * size)
                total_apparent += size
                total_files += 1
                if sample_file is None:
                    sample_file = file_path
                    sample_file_bytes = size

        assert sample_file is not None
        return TreeSpec(
            root=root.resolve(),
            dir_paths=[p.resolve() for p in dir_paths],
            dirs=num_dirs,
            files=total_files,
            total_entries=1 + num_dirs + total_files,
            total_apparent_bytes=total_apparent,
            sample_file=sample_file.resolve(),
            sample_file_bytes=sample_file_bytes,
        )

    return _make


@pytest.fixture
def start_server(
    zdirstat_bin: Path,
    isolated_env: dict[str, str],
    tmp_path: Path,
) -> Callable[..., AbstractContextManager[ServerHandle]]:
    counter = 0

    @contextmanager
    def _start(
        *,
        index_file: Path | None = None,
        roots: list[Path] | None = None,
        run_indexer: bool = False,
        scan_method: str = "walk",
    ) -> Generator[ServerHandle]:
        nonlocal counter
        counter += 1
        data_dir = tmp_path / f"server_data_{counter:03d}"
        data_dir.mkdir(parents=True, exist_ok=True)

        cmd = [
            str(zdirstat_bin),
            "server",
            "--address",
            "127.0.0.1",
            "--port",
            "0",
            "--data-dir",
            str(data_dir),
            "--scan-method",
            scan_method,
        ]
        if index_file is not None:
            cmd.extend(["--index-file", str(index_file)])
        if run_indexer:
            cmd.append("--index")
        if roots:
            for root in roots:
                cmd.extend(["--root", str(root)])

        proc = subprocess.Popen(
            cmd,
            env=isolated_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        endpoint: str | None = None
        deadline = time.monotonic() + 15.0
        assert proc.stdout is not None
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                stderr = proc.stderr.read() if proc.stderr else ""
                raise RuntimeError(
                    f"zdirstat server failed to start ({proc.returncode}): {stderr}"
                )
            line = proc.stdout.readline()
            match = LISTEN_RE.search(line)
            if match:
                endpoint = match.group(1)
                break
        if endpoint is None:
            proc.kill()
            stderr = proc.stderr.read() if proc.stderr else ""
            raise TimeoutError(f"Server did not print listening URL; stderr: {stderr}")

        handle = ServerHandle(proc, endpoint)
        try:
            yield handle
        finally:
            handle.stop()

    return _start


@dataclass(frozen=True)
class NtfsFixture:
    mount_path: Path
    expected_apparent_bytes: int | None
    expected_entries: int | None


@pytest.fixture
def ntfs_fixture(
    fixtures_dir: Path,
    fixture_manifest: dict[str, Any],
    tmp_path: Path,
) -> Generator[NtfsFixture | None]:
    """Mount the compact loopback NTFS fixture (~0.15s) or fall back to host NTFS."""
    sudo_check = subprocess.run(
        ["sudo", "-n", "true"], capture_output=True, check=False
    )
    if sudo_check.returncode != 0:
        yield None
        return

    ntfs_gz = fixtures_dir / "ntfs.img.gz"
    ntfs_meta = fixture_manifest.get("ntfs")
    if (
        ntfs_gz.is_file()
        and isinstance(ntfs_meta, dict)
        and shutil.which("ntfs-3g") is not None
        and shutil.which("losetup") is not None
    ):
        img = tmp_path / "ntfs.img"
        mnt = tmp_path / "ntfs_mnt"
        mnt.mkdir(parents=True, exist_ok=True)
        with gzip.open(ntfs_gz, "rb") as src, img.open("wb") as dst:
            shutil.copyfileobj(src, dst)
        loop_proc = subprocess.run(
            ["sudo", "-n", "losetup", "--find", "--show", str(img)],
            capture_output=True,
            text=True,
            check=False,
        )
        if loop_proc.returncode == 0:
            loop = loop_proc.stdout.strip()
            try:
                mount_proc = subprocess.run(
                    [
                        "sudo",
                        "-n",
                        "mount",
                        "-t",
                        "ntfs-3g",
                        "-o",
                        "ro",
                        loop,
                        str(mnt),
                    ],
                    capture_output=True,
                    check=False,
                )
                if mount_proc.returncode == 0:
                    try:
                        yield NtfsFixture(
                            mount_path=mnt,
                            expected_apparent_bytes=int(ntfs_meta["apparent_bytes"]),
                            expected_entries=int(ntfs_meta["total_entries"]),
                        )
                        return
                    finally:
                        subprocess.run(["sudo", "-n", "umount", str(mnt)], check=False)
            finally:
                subprocess.run(["sudo", "-n", "losetup", "-d", loop], check=False)

    for candidate in (
        Path("/mnt/windows/Windows"),
        Path("/mnt/windows/Program Files"),
    ):
        if candidate.is_dir():
            yield NtfsFixture(
                mount_path=candidate,
                expected_apparent_bytes=None,
                expected_entries=None,
            )
            return
    yield None
