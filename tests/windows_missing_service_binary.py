"""Exercise an isolated user task after its installed executable disappears."""

import ctypes
import os
import pathlib
import secrets
import subprocess
import sys
import tempfile


def run(binary, *args):
    return subprocess.run(
        [str(binary), "service", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )


def main():
    if os.name != "nt" or ctypes.windll.shell32.IsUserAnAdmin():
        raise SystemExit("Run from an unelevated Windows user account")
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    name = "zdirstat-missing-" + secrets.token_hex(4)
    expected = (
        pathlib.Path(os.environ["LOCALAPPDATA"])
        / "zdirstat"
        / "instances"
        / name
        / "bin"
        / "zdirstat.exe"
    )
    held = expected.with_name("zdirstat.test-held.exe")
    installed = False
    with tempfile.TemporaryDirectory(prefix="zdirstat-missing-root-") as root:
        try:
            result = run(
                binary,
                "install",
                "--user",
                "--name",
                name,
                "--root",
                root,
                "--start=false",
            )
            if result.returncode:
                raise RuntimeError(
                    f"installation failed: {result.stdout}\n{result.stderr}"
                )
            installed = True
            if not expected.is_file() or held.exists():
                raise RuntimeError(
                    f"unexpected isolated executable location: {expected}"
                )
            expected.rename(held)
            result = run(binary, "start", "--user", "--name", name)
            if (
                result.returncode == 0
                or "executable is missing" not in result.stderr.lower()
            ):
                raise RuntimeError(
                    f"start did not reject the missing binary: {result.stderr}"
                )
            for action in ("stop", "uninstall"):
                result = run(binary, action, "--user", "--name", name)
                if result.returncode:
                    raise RuntimeError(
                        f"{action} failed: {result.stdout}\n{result.stderr}"
                    )
            installed = False
            check = subprocess.run(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    f"if (Get-ScheduledTask -TaskName '{name}-*' -ErrorAction SilentlyContinue) {{ exit 1 }}",
                ],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if check.returncode:
                raise RuntimeError(f"test task was not removed: {check.stderr}")
            print(
                "PASS: missing user-service binary blocks start but permits stop and uninstall"
            )
        finally:
            if held.exists():
                held.rename(expected)
            if installed:
                result = run(binary, "uninstall", "--user", "--name", name)
                if result.returncode:
                    print(
                        f"Isolated test task {name} needs cleanup: {result.stderr}",
                        file=sys.stderr,
                    )


if __name__ == "__main__":
    main()
