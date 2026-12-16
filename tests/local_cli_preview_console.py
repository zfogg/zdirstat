# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Exercise local CLI scan previews and terminal restoration on a real process."""

import os
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-cli-scan-") as temporary:
        root = pathlib.Path(temporary) / "root"
        root.mkdir()
        for number in range(200):
            (root / f"file-{number:04}.txt").write_bytes(b"content")
        command = [str(binary), "--indexed=false", "--scan-method", "walk", str(root)]
        environment = os.environ.copy()
        environment["TERM"] = "xterm-256color"
        terminal = spawn_terminal(command, environment)
        events = queue.Queue()

        def read():
            try:
                while chunk := terminal.read(65536):
                    events.put(chunk)
            except (EOFError, OSError):
                pass
            finally:
                events.put(None)

        threading.Thread(target=read, daemon=True).start()
        output = ""
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                chunk = events.get(timeout=0.2)
            except queue.Empty:
                continue
            if chunk is None:
                break
            output += chunk
        if terminal.isalive():
            terminal.terminate(force=True)
            raise TimeoutError("local CLI scan did not finish")
        if (
            terminal.exitstatus != 0
            or "\x1b[?1049h" not in output
            or "\x1b[?1049l" not in output
            or "Scanning" not in output
        ):
            raise RuntimeError(f"preview or terminal restoration failed: {output!r}")
        redirected = subprocess.run(command, capture_output=True, text=True, timeout=30)
        if redirected.returncode != 0 or "\x1b" in redirected.stdout:
            raise RuntimeError(f"redirected scan changed: {redirected!r}")
        contained_environment = environment.copy()
        contained_environment["LOCALAPPDATA" if os.name == "nt" else "TMPDIR"] = str(
            root
        )
        contained = spawn_terminal(command, contained_environment)
        contained_events = queue.Queue()

        def read_contained():
            try:
                while chunk := contained.read(65536):
                    contained_events.put(chunk)
            except (EOFError, OSError):
                pass
            finally:
                contained_events.put(None)

        threading.Thread(target=read_contained, daemon=True).start()
        contained_output = ""
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                chunk = contained_events.get(timeout=0.2)
            except queue.Empty:
                continue
            if chunk is None:
                break
            contained_output += chunk
        if contained.isalive():
            contained.terminate(force=True)
            raise TimeoutError("contained-staging scan did not finish")
        if (
            contained.exitstatus != 0
            or "\x1b[?1049h" not in contained_output
            or "\x1b[?1049l" not in contained_output
            or "zdirstat-preview" in contained_output
        ):
            raise RuntimeError(
                f"contained staging preview failed: {contained_output!r}"
            )
        if any("zdirstat-preview" in entry.name for entry in root.iterdir()):
            raise RuntimeError(
                "temporary preview directory remained inside the scanned root"
            )
        print(
            "PASS: local CLI previews, terminal restoration, redirected output and memory staging"
        )


if __name__ == "__main__":
    main()
