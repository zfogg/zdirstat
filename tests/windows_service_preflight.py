"""Verify unelevated service preflight without registering a task or service."""

import ctypes
import os
import pathlib
import secrets
import subprocess
import sys


def run(binary, *arguments):
    return subprocess.run(
        [str(binary), "service", "install", *arguments],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=15,
    )


def main():
    if os.name != "nt" or ctypes.windll.shell32.IsUserAnAdmin():
        raise SystemExit("Run this check from an unelevated Windows user account")
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    name = "zdirstat-check-" + secrets.token_hex(5)
    common = ("--name", name, "--start=false")
    conflicts = run(binary, "--user", "--system", *common)
    if conflicts.returncode == 0 or "cannot be used with" not in conflicts.stderr:
        raise RuntimeError(f"conflicting scopes were not rejected: {conflicts.stderr}")

    protected = pathlib.Path(os.environ["WINDIR"]) / "System32" / "config"
    denied = run(binary, "--user", "--root", str(protected), *common)
    if denied.returncode == 0 or "permission denied" not in denied.stderr.lower():
        raise RuntimeError(f"protected root was not rejected: {denied.stderr}")
    if "Windows+X" not in denied.stderr or "Backend " in denied.stdout:
        raise RuntimeError(
            "root validation did not fail before installation with elevation guidance"
        )
    profile = pathlib.Path(os.environ["USERPROFILE"])
    candidates = [
        pathlib.Path(os.environ["APPDATA"]) / "zdirstat" / "service" / "user" / name,
        profile / ".config" / "zdirstat" / "service" / "user" / name,
        profile / ".zdirstat" / "service" / "user" / name,
        pathlib.Path(os.environ["LOCALAPPDATA"])
        / "zdirstat"
        / "service"
        / "user"
        / name,
        pathlib.Path(os.environ["LOCALAPPDATA"]) / "zdirstat" / "instances" / name,
    ]
    for candidate in candidates:
        if candidate.exists():
            raise RuntimeError(
                "preflight created instance files for a rejected install"
            )
    task = subprocess.run(
        [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            f"if (-not (Get-Command Get-ScheduledTask -ErrorAction SilentlyContinue)) {{ exit 2 }}; if (Get-ScheduledTask -TaskName '{name}-*' -ErrorAction SilentlyContinue) {{ exit 1 }}",
        ],
        capture_output=True,
        timeout=15,
    )
    if task.returncode == 1:
        raise RuntimeError("preflight registered a task for a rejected install")
    if task.returncode:
        raise RuntimeError("could not check Task Scheduler for the rejected install")
    print("PASS: conflicting scopes and a protected root fail before installation")


if __name__ == "__main__":
    main()
