# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Interrupt a real local scan and check that its private preview is removed."""

import os
import hashlib
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal
from remote_cli_preview_console import read_terminal, read_until


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    parent = os.environ.get("LOCALAPPDATA") if os.name == "nt" else None
    with tempfile.TemporaryDirectory(
        prefix="zdirstat-interrupt-", dir=parent
    ) as temporary:
        base = pathlib.Path(temporary)
        root = base / "root"
        root.mkdir()
        for number in range(1200):
            (root / f"file-{number:04}.txt").write_bytes(b"content")
        environment = os.environ.copy()
        environment["TERM"] = "xterm-256color"
        environment["LOCALAPPDATA" if os.name == "nt" else "TMPDIR"] = str(base)
        command = [str(binary), "--indexed=false", "--scan-method", "walk", str(root)]
        terminal = spawn_terminal(command, environment)
        events = queue.Queue()
        threading.Thread(
            target=read_terminal, args=(terminal, events), daemon=True
        ).start()
        try:
            output = read_until(events, "", "\x1b[?1049h", time.monotonic() + 15)
            if "\x1b[?1049h" not in output or not terminal.isalive():
                raise RuntimeError(f"scan did not open a live preview: {output!r}")
            if not list(base.glob("*zdirstat-preview-*")):
                raise RuntimeError("expected private disk staging before interruption")
            if os.name == "nt":
                terminal.sendintr()
            else:
                terminal.write("\x03")
            output = read_until(events, output, "\x1b[?1049l", time.monotonic() + 15)
            deadline = time.monotonic() + 15
            while terminal.isalive() and time.monotonic() < deadline:
                time.sleep(0.05)
            if (
                terminal.isalive()
                or terminal.exitstatus != 130
                or "\x1b[?1049l" not in output
            ):
                raise RuntimeError(
                    f"interrupt did not restore and exit: {terminal.exitstatus}, {output!r}"
                )
            if list(base.glob("*zdirstat-preview-*")):
                raise RuntimeError("interrupted scan left its private preview behind")
        finally:
            if terminal.isalive():
                terminal.terminate(force=True)

        database = base / "index.sqlite3"
        created = subprocess.run(
            [
                str(binary),
                "--indexed=false",
                "--index-file",
                str(database),
                "--scan-method",
                "walk",
                str(root),
            ],
            capture_output=True,
            text=True,
            timeout=30,
            env=environment,
        )
        if created.returncode != 0:
            raise RuntimeError(
                f"could not create the disposable index: {created.stderr}"
            )
        before = hashlib.sha256(database.read_bytes()).digest()
        indexed_command = [
            str(binary),
            "--indexed",
            "--index-file",
            str(database),
            str(root),
        ]
        terminal = spawn_terminal(indexed_command, environment)
        events = queue.Queue()
        threading.Thread(
            target=read_terminal, args=(terminal, events), daemon=True
        ).start()
        try:
            output = read_until(events, "", "\x1b[?1049h", time.monotonic() + 15)
            if "\x1b[?1049h" not in output or not terminal.isalive():
                raise RuntimeError(
                    f"indexed read did not open a live preview: {output!r}"
                )
            if os.name == "nt":
                terminal.sendintr()
            else:
                terminal.write("\x03")
            output = read_until(events, output, "\x1b[?1049l", time.monotonic() + 15)
            deadline = time.monotonic() + 15
            while terminal.isalive() and time.monotonic() < deadline:
                time.sleep(0.05)
            if (
                terminal.isalive()
                or terminal.exitstatus != 130
                or "\x1b[?1049l" not in output
            ):
                raise RuntimeError(
                    f"indexed interruption did not restore and exit: {terminal.exitstatus}, {output!r}"
                )
            if hashlib.sha256(database.read_bytes()).digest() != before:
                raise RuntimeError("interrupted indexed read modified its database")
            print(
                "PASS: local scan and indexed-read interrupts restore the terminal and preserve state"
            )
        finally:
            if terminal.isalive():
                terminal.terminate(force=True)


if __name__ == "__main__":
    main()
