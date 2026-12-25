"""Compare the native scanner, pinned Dust, and ripgrep on a disposable tree."""

import argparse
import ctypes
import json
import os
import platform
import re
import shlex
import statistics
import subprocess
import tempfile
import time
from pathlib import Path


DUST_REVISION = "09f8f43d21d5706baa62375c966fbe33c29a38f1"
WINDOWS = os.name == "nt"
SPARSE_LENGTH = 8 * 1024 * 1024
DENSE_LENGTH = 8192


def run(argv, *, env=None, timeout=120, capture=True):
    args = [os.fspath(arg) for arg in argv]
    command = subprocess.list2cmdline(args) if WINDOWS else shlex.join(args)
    try:
        result = subprocess.run(args, env=env, capture_output=capture, timeout=timeout)
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(f"timed out after {timeout}s: {command}") from error
    if result.returncode:
        message = (
            (result.stderr or result.stdout or b"").decode(errors="replace").strip()
        )
        raise RuntimeError(f"exit {result.returncode}: {command}\n{message}")
    return result


def build_dust(source):
    git = ["git", "-C", source]
    assert run([*git, "rev-parse", "HEAD"]).stdout.decode().strip() == DUST_REVISION
    assert not run([*git, "status", "--porcelain", "--untracked-files=no"]).stdout
    target = source / "target"
    env = os.environ.copy()
    env.setdefault("RUSTC_WRAPPER", "sccache")
    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "--manifest-path",
            source / "Cargo.toml",
            "--target-dir",
            target,
            "--config",
            "build.incremental=false",
        ],
        env=env,
        check=True,
    )
    return target / "release" / ("dust.exe" if WINDOWS else "dust")


def create_common(root, groups, files_per_group):
    files = set()
    for group in range(groups):
        folder = root / f"group-{group:05}" / "nested"
        folder.mkdir(parents=True)
        for index in range(files_per_group):
            path = folder / f"entry-{index:05}"
            path.write_bytes(b"x" * DENSE_LENGTH)
            files.add(path.relative_to(root).as_posix())
    return files


def create_features(root):
    for directory in ("left/deep", "right", "blocked"):
        (root / directory).mkdir(parents=True)
    files = {
        "left/payload": DENSE_LENGTH,
        "blocked/secret": 5,
        "left/deep/sparse": SPARSE_LENGTH,
    }
    (root / "left/payload").write_bytes(b"x" * DENSE_LENGTH)
    (root / "blocked/secret").write_bytes(b"hello")
    sparse = root / "left/deep/sparse"
    sparse.touch()
    sparse_flag = (
        not WINDOWS
        or subprocess.run(
            ["fsutil", "sparse", "setflag", sparse], capture_output=True
        ).returncode
        == 0
    )
    if sparse_flag:
        with sparse.open("r+b") as stream:
            stream.seek(SPARSE_LENGTH - 1)
            stream.write(b"x")
            stream.flush()
            os.fsync(stream.fileno())
    else:
        files["left/deep/sparse"] = 0
        print("GATE: fsutil could not enable sparse allocation on this volume")

    try:
        os.link(root / "left/payload", root.parent / "outside-link")
        os.link(root / "left/payload", root / "right/alias")
    except OSError as error:
        (root.parent / "outside-link").unlink(missing_ok=True)
        print(f"GATE: hard-link creation unavailable: {error}")
    else:
        files["right/alias"] = DENSE_LENGTH
    return files, sparse_flag


def allocated(path):
    if not WINDOWS:
        return path.stat().st_blocks * 512

    import msvcrt
    from ctypes import wintypes

    class FileStandardInfo(ctypes.Structure):
        _fields_ = [
            ("allocation", ctypes.c_longlong),
            ("length", ctypes.c_longlong),
            ("links", wintypes.DWORD),
            ("delete_pending", ctypes.c_ubyte),
            ("directory", ctypes.c_ubyte),
        ]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    if path.stat().st_file_attributes & 0xA00:  # compressed or sparse
        compressed_size = kernel.GetCompressedFileSizeW
        compressed_size.argtypes = [wintypes.LPCWSTR, ctypes.POINTER(wintypes.DWORD)]
        compressed_size.restype = wintypes.DWORD
        high = wintypes.DWORD()
        ctypes.set_last_error(0)
        low = compressed_size(str(path), ctypes.byref(high))
        if low == 0xFFFFFFFF and ctypes.get_last_error():
            raise ctypes.WinError(ctypes.get_last_error())
        return (high.value << 32) | low

    standard_info = kernel.GetFileInformationByHandleEx
    standard_info.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        ctypes.c_void_p,
        wintypes.DWORD,
    ]
    standard_info.restype = wintypes.BOOL
    info = FileStandardInfo()
    with path.open("rb") as stream:
        if not standard_info(
            msvcrt.get_osfhandle(stream.fileno()),
            1,
            ctypes.byref(info),
            ctypes.sizeof(info),
        ):
            raise ctypes.WinError(ctypes.get_last_error())
    return info.allocation


def native_rows(output):
    root, *rows = output.decode().splitlines()
    header = root.split("\t")
    entries, issues = {}, []
    for row in rows:
        kind, name, *values = row.split("\t")
        name = Path(name).as_posix()
        if kind == "entry":
            assert name not in entries
            entries[name] = values
        else:
            assert kind == "issue"
            issues.append((name, *values))
    return header[1:], entries, issues


def dust_rows(output, root):
    rows = {}

    def visit(node):
        path = Path(node["name"]).relative_to(root).as_posix()
        assert path not in rows
        rows[path] = int(node["size"].removesuffix("B").strip())
        for child in node["children"]:
            visit(child)

    visit(json.loads(output))
    return rows


def compare_features(native, dust, root):
    files, sparse_flag = create_features(root)
    directories = {".", "left", "left/deep", "right", "blocked"}
    has_alias = "right/alias" in files
    allocations = {name: allocated(root / name) for name in files}
    unique = files.keys() - {"right/alias"}
    all_apparent = sum(files.values())
    unique_apparent = sum(files[name] for name in unique)
    unique_allocated = sum(allocations[name] for name in unique)
    header, entries, issues = native_rows(run([native, "entries", root]).stdout)
    assert set(entries) == files.keys() | directories
    assert header[:6] == [
        str(len(files)),
        "4",
        str(unique_apparent),
        str(unique_allocated),
        "complete",
        "0",
    ], header
    assert not issues
    for name, size in files.items():
        (
            kind,
            identity,
            links,
            apparent,
            allocation,
            rolled_size,
            rolled_allocation,
            mtime,
            _,
        ) = entries[name]
        assert (kind, apparent, allocation, mtime) == (
            "File",
            str(size),
            str(allocations[name]),
            "true",
        ), name
        assert (rolled_size, rolled_allocation) == (
            ("0", "0") if name == "right/alias" else (apparent, allocation)
        ), name
        if has_alias and name in {"left/payload", "right/alias"}:
            assert (
                links == "3"
                and identity != "-"
                and identity == entries["left/payload"][1]
            )
    for name in directories:
        assert entries[name][0] == "Directory" and entries[name][-2] == "true", name
        prefix = "" if name == "." else name + "/"
        attributed = [file for file in unique if file.startswith(prefix)]
        assert entries[name][5:7] == [
            str(sum(files[file] for file in attributed)),
            str(sum(allocations[file] for file in attributed)),
        ], name
    print(f"native features: {header[:6]}, directory birth time={entries['.'][-1]}")
    sparse_allocation = allocations["left/deep/sparse"]
    if sparse_flag and sparse_allocation >= SPARSE_LENGTH:
        print("GATE: filesystem did not create a sparse extent")
    print(f"sparse apparent/allocated: {files['left/deep/sparse']}/{sparse_allocation}")

    apparent = dust_rows(run([*dust, "-s", root]).stdout, root)
    usage = dust_rows(run([*dust, root]).stdout, root)
    counts = dust_rows(run([*dust, "-fs", root]).stdout, root)
    assert set(apparent) == set(counts) == files.keys() | directories
    assert counts["."] == len(files)
    common_leaves = files.keys() - {"left/deep/sparse"}
    assert all(apparent[name] == files[name] for name in common_leaves)
    if not WINDOWS:
        assert apparent["left/deep/sparse"] == files["left/deep/sparse"]
        assert (
            apparent["."] - sum((root / name).stat().st_size for name in directories)
            == all_apparent
        )
        charged_leaves = files.keys() & usage.keys()
        assert len(charged_leaves) == len(unique)
        assert all(usage[name] == allocations[name] for name in charged_leaves)
        assert (
            usage["."] - sum(allocated(root / name) for name in directories)
            == unique_allocated
        )
        assert usage["left/deep/sparse"] == sparse_allocation
    else:
        # The ordinary-file fast path returns lengths under both flags and has no ID.
        assert common_leaves <= usage.keys()
        assert all(usage[name] == files[name] for name in common_leaves)
        if sparse_flag:
            assert apparent["left/deep/sparse"] == sparse_allocation
            assert usage["left/deep/sparse"] == files["left/deep/sparse"]
    print(
        f"Dust features: apparent={apparent['.']}, allocated={usage['.']}, count={counts['.']}"
    )
    print(
        f"Dust sparse apparent/allocated: {apparent['left/deep/sparse']}/{usage['left/deep/sparse']}"
    )

    if has_alias:
        print(
            f"reclaim estimate: payload object has {allocations['left/payload']} allocated bytes"
        )
        print(
            "  remove one name or both in-tree names: 0 file-data bytes (external link survives)"
        )
        print(
            f"  remove all three names: at most {allocations['left/payload']} accounted file-data bytes"
        )


def compare_partial(native, dust, root):
    blocked = root / "blocked"
    if WINDOWS:
        who = run(["whoami", "/user", "/fo", "csv", "/nh"]).stdout
        sid = "*" + re.search(rb"S-1-[\d-]+", who)[0].decode("ascii")
        deny = subprocess.run(
            ["icacls", blocked, "/deny", f"{sid}:(RD)"], capture_output=True
        )
        if deny.returncode:
            print("GATE: cannot deny directory listing on this Windows volume")
            return
    else:
        blocked.chmod(0)
    try:
        try:
            list(blocked.iterdir())
        except PermissionError:
            pass
        else:
            print(
                "GATE: effective credentials can still enumerate the blocked directory"
            )
            return
        header, entries, issues = native_rows(run([native, "entries", root]).stdout)
        assert (
            header[2].endswith("+?")
            and header[3].endswith("+?")
            and header[4] == "partial"
        )
        assert (
            "blocked",
            "PermissionDenied",
        ) in issues and "blocked/secret" not in entries
        result = run([*dust, "--print-errors", "-s", root])
        display = dust_rows(result.stdout, root)
        assert (
            "blocked/secret" not in display
            and os.fsencode(str(blocked)) in result.stderr
        )
        print(f"partial: native {header[:6]}, issues={issues}")
        print(
            f"partial: Dust exit={result.returncode}, apparent={display['.']}, stderr={result.stderr.decode().strip()}"
        )
    finally:
        if WINDOWS:
            run(["icacls", blocked, "/remove:d", sid])
        else:
            blocked.chmod(0o700)


def benchmark(args, dust, common, files, rg_env):
    root = common
    rg = [
        args.rg,
        "--files",
        "--hidden",
        "--no-ignore",
        "--color",
        "never",
        "-0",
        "--threads",
        str(args.threads),
        root,
    ]
    native = [args.native, "summary", root]
    count = [*dust, "-fs", "-n", "0", root]
    usage = [*dust, "-n", "0", root]
    commands = {
        "native snapshot": native,
        "Dust file count": count,
        "Dust allocation": usage,
        "rg path list": rg,
    }
    expected_dirs = 2 * args.groups

    def check(name, output):
        if name == "native snapshot":
            header, _, _ = native_rows(output)
            assert header[:3] == [
                str(len(files)),
                str(expected_dirs),
                str(len(files) * DENSE_LENGTH),
            ]
            assert header[3:6] == [str(native_allocated), "complete", "0"], header
            return int(header[6]) / 1e6
        if name == "rg path list":
            paths = output.rstrip(b"\0").split(b"\0")
            assert len(paths) == len(files), (name, len(paths), len(files))
            observed = {
                Path(os.fsdecode(path)).relative_to(root).as_posix() for path in paths
            }
            assert observed == files, (name, sorted(observed ^ files)[:4])
        else:
            expected = len(files) if name == "Dust file count" else dust_allocation
            rows = dust_rows(output, root)
            assert rows == {".": expected}, (name, rows, expected)
        return None

    native_allocated = sum(allocated(root / file) for file in files)
    directories = [Path(directory) for directory, _, _ in os.walk(root)]
    if WINDOWS:
        dust_allocation = len(files) * DENSE_LENGTH + sum(
            directory.stat().st_size for directory in directories
        )
    else:
        dust_allocation = native_allocated + sum(map(allocated, directories))
    print(
        f"common: {len(files)} files, {expected_dirs} directories, {DENSE_LENGTH} bytes/file"
    )
    print(
        f"common allocation: native={native_allocated}, Dust={dust_allocation} expected"
    )
    samples = {name: [] for name in commands}
    scan_ms = []
    order = list(commands)
    for trial in range(args.trials):
        for name in order[trial % len(order) :] + order[: trial % len(order)]:
            if args.prepare:
                run([*args.prepare, root], timeout=args.timeout, capture=False)
            before = time.perf_counter_ns()
            output = run(
                commands[name],
                env=rg_env if name == "rg path list" else None,
                timeout=args.timeout,
            ).stdout
            samples[name].append((time.perf_counter_ns() - before) / 1e6)
            measured = check(name, output)
            if measured is not None:
                scan_ms.append(measured)
    for name, values in [*samples.items(), ("native in-process snapshot", scan_ms)]:
        print(
            f"{name}: median {statistics.median(values):.2f} ms, samples {', '.join(f'{n:.2f}' for n in values)}"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--native", required=True, type=Path, help="release scan_probe executable"
    )
    parser.add_argument(
        "--dust-source", required=True, type=Path, help="clean checkout of Dust v1.2.8"
    )
    parser.add_argument("--rg", default="rg")
    parser.add_argument(
        "--fixture-parent",
        type=Path,
        help="existing directory or dedicated mount point",
    )
    parser.add_argument("--groups", type=int, default=16)
    parser.add_argument("--files-per-group", type=int, default=64)
    parser.add_argument("--threads", type=int, default=min(8, os.cpu_count() or 1))
    parser.add_argument("--trials", type=int, default=4)
    parser.add_argument(
        "--timeout",
        type=int,
        default=120,
        help="seconds per timed command or cache preparation",
    )
    parser.add_argument(
        "--cache-state",
        required=True,
        help="describe filesystem, storage and cache condition",
    )
    parser.add_argument(
        "--prepare",
        nargs=argparse.REMAINDER,
        help="last option; run this command before every trial, appending the common root",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("assertions must be enabled")
    if (
        min(args.groups, args.files_per_group, args.threads, args.trials, args.timeout)
        < 1
    ):
        parser.error(
            "groups, files per group, threads, trials and timeout must be positive"
        )
    if args.prepare == []:
        parser.error("--prepare requires a command")
    args.native = args.native.resolve(strict=True)
    dust = build_dust(args.dust_source.resolve(strict=True))
    rg_env = os.environ.copy()
    rg_env.pop("RIPGREP_CONFIG_PATH", None)
    print(platform.platform())
    print(f"Cache/storage: {args.cache_state}; prepare={args.prepare!r}")
    print(f"Dust {DUST_REVISION}, Dust/rg worker limit={args.threads}")
    print(run([args.rg, "--version"], env=rg_env).stdout.decode().splitlines()[0])
    with (
        tempfile.TemporaryDirectory() as settings,
        tempfile.TemporaryDirectory(dir=args.fixture_parent) as working,
    ):
        fixture = Path(working).resolve()
        config = Path(settings) / "empty.toml"
        config.write_text("", encoding="utf-8")
        dust = [dust, "--config", config, "-jP", "-o", "b", "-T", str(args.threads)]
        compare_features(args.native, dust, fixture / "features")
        compare_partial(args.native, dust, fixture / "features")
        common = fixture / "common"
        files = create_common(common, args.groups, args.files_per_group)
        benchmark(args, dust, common, files, rg_env)


if __name__ == "__main__":
    main()
