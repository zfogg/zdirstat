"""Check that invalid user state paths do not create an index in the cwd."""

import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import time


def main():
    if not sys.platform.startswith("linux") or os.geteuid() == 0:
        raise SystemExit("Run this check as an unelevated Linux user")
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-invalid-state-") as temporary:
        root = pathlib.Path(temporary)
        scan = root / "scan"
        scan.mkdir()
        environment = dict(os.environ)
        environment.update(
            HOME="relative-home",
            XDG_STATE_HOME="relative-state",
            XDG_CONFIG_HOME=str(root / "config"),
            XDG_CACHE_HOME=str(root / "cache"),
            TMPDIR=str(root),
        )
        result = subprocess.run(
            [str(binary), "index", "--scan-method", "walk", "--root", str(scan)],
            cwd=root,
            env=environment,
            capture_output=True,
            text=True,
            timeout=10,
        )
        if (
            result.returncode == 0
            or "absolute user state directory" not in result.stderr
        ):
            raise RuntimeError(
                f"invalid state paths were not rejected: {result.stderr}"
            )
        if (root / "relative-state").exists() or (root / "relative-home").exists():
            raise RuntimeError(
                "the process created state relative to its working directory"
            )
        custom = root / "custom" / "index.sqlite3"
        default = root / "valid-state" / "zdirstat" / "zdirstat" / "index.sqlite3"
        for database, arguments, state in [
            (custom, ["--index-file", str(custom)], "relative-state"),
            (default, [], str(root / "valid-state")),
        ]:
            environment["XDG_STATE_HOME"] = state
            process = subprocess.Popen(
                [
                    str(binary),
                    "index",
                    "--scan-method",
                    "walk",
                    "--root",
                    str(scan),
                    *arguments,
                ],
                cwd=root,
                env=environment,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
            )
            try:
                deadline = time.monotonic() + 10
                while (
                    not database.is_file()
                    and process.poll() is None
                    and time.monotonic() < deadline
                ):
                    time.sleep(0.05)
                if not database.is_file():
                    raise RuntimeError(f"indexer did not create {database}")
            finally:
                if process.poll() is None:
                    process.send_signal(signal.SIGINT)
                try:
                    process.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
                    raise RuntimeError("indexer did not stop after SIGINT")
            if process.returncode:
                raise RuntimeError(
                    f"indexer failed: {process.stderr.read().decode(errors='replace')}"
                )
    print("PASS: invalid default state fails; explicit and XDG databases work")


if __name__ == "__main__":
    main()
