# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Check a real local TUI opens and updates while a scan is in progress."""

import pathlib
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time

import pyte
from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-local-loading-") as temp:
        root = pathlib.Path(temp)
        (root / "a-leader.bin").write_bytes(b"x" * (1024 * 1024))
        for number in range(1200):
            (root / f"file-{number:04}.txt").write_bytes(b"x")
        started = time.monotonic()
        terminal = PtyProcess.spawn(
            subprocess.list2cmdline(
                [
                    str(binary),
                    "--tui",
                    "--indexed=false",
                    "--scan-method",
                    "walk",
                    "--glyphs",
                    "utf8",
                    str(root),
                ]
            ),
            dimensions=(35, 100),
            backend=Backend.ConPTY,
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
        saw_loading = False
        saw_partial_map = False
        animation_frames = set()
        deadline = time.monotonic() + 20
        try:
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError("TUI exited while the local scan was running")
                stream.feed(chunk)
                text = "\n".join(screen.display)
                progress = re.search(r"Scanning files\s+(\d+)/(\d+)", text)
                scanning = progress is not None
                if scanning and not saw_loading and time.monotonic() - started > 5:
                    raise TimeoutError("TUI did not display its loading view promptly")
                saw_loading |= scanning
                if scanning:
                    animation = re.search(r"sized/found  ([·►◄● ]{4})", text)
                    if animation:
                        animation_frames.add(animation.group(1))
                saw_partial_map |= bool(
                    progress and int(progress.group(1)) > 0 and "a-leader" in text
                )
                if saw_partial_map and len(animation_frames) >= 2 and not scanning:
                    print(
                        "PASS: local TUI animates and displays a growing map during its scan"
                    )
                    return
            raise TimeoutError(
                f"local scan loading={saw_loading}, partial_map={saw_partial_map}, animation={animation_frames}:\n"
                + "\n".join(screen.display)
            )
        finally:
            if terminal.isalive():
                terminal.terminate(force=True)


if __name__ == "__main__":
    main()
