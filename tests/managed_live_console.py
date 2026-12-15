# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Check a managed service's live TUI with a disposable, already indexed root.

Run: uv run tests/managed_live_console.py BINARY ENDPOINT ROOT
ROOT must contain sample.txt and must not contain managed-live-update.bin.
The named update is created and removed by this test.
"""

import pathlib
import queue
import sys
import threading
import time

import pyte

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    endpoint = sys.argv[2]
    root = pathlib.Path(sys.argv[3]).resolve(strict=True)
    if not (root / "sample.txt").is_file():
        raise ValueError("fixture root must already contain sample.txt")
    update = root / "managed-live-update.bin"
    if update.exists():
        raise FileExistsError(f"refusing to overwrite {update}")
    terminal = spawn_terminal(
        [
            str(binary),
            "--tui",
            "--server",
            endpoint,
            "--indexed",
            "--glyphs",
            "utf8",
            str(root),
        ]
    )
    events = queue.Queue()

    def read_terminal():
        try:
            while chunk := terminal.read(65536):
                events.put(chunk)
        except (EOFError, OSError):
            pass
        finally:
            events.put(None)

    threading.Thread(target=read_terminal, daemon=True).start()
    screen = pyte.Screen(100, 35)
    stream = pyte.Stream(screen)
    created = False
    phase = "initial"
    captured = ""
    try:
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            try:
                chunk = events.get(timeout=0.1)
            except queue.Empty:
                continue
            if chunk is None:
                raise RuntimeError(
                    "TUI exited before live update:\n" + captured[-12000:]
                )
            captured = (captured + chunk)[-12000:]
            stream.feed(chunk)
            visible = "\n".join(screen.display)
            if phase == "initial" and "sample.txt" in visible:
                with update.open("xb") as file:
                    created = True
                    file.write(b"x" * (4 * 1024 * 1024))
                phase = "created"
                deadline = time.monotonic() + 20
            elif phase == "created" and "managed-live-update" in visible:
                with update.open("ab") as file:
                    file.write(b"x" * (4 * 1024 * 1024))
                phase = "resized"
                deadline = time.monotonic() + 20
            elif phase == "resized" and "8.0 MiB" in visible:
                update.unlink()
                created = False
                phase = "deleted"
                deadline = time.monotonic() + 20
            elif (
                phase == "deleted"
                and "sample.txt" in visible
                and "managed-live-update" not in visible
            ):
                print(
                    "PASS: managed indexed TUI rendered file creation, resize, and deletion"
                )
                return
        raise TimeoutError(
            f"managed TUI did not complete live update phase {phase}:\n"
            + "\n".join(screen.display)
        )
    finally:
        try:
            if terminal.isalive():
                terminal.terminate(force=True)
        finally:
            if created:
                update.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
