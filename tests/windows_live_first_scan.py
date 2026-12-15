# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Exercise TUI previews during a real service's first, paced scan."""

import json
import os
import pathlib
import queue
import re
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

import pyte
from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-live-first-") as temporary:
        base = pathlib.Path(temporary)
        root = base / "root"
        root.mkdir()
        selected = root / "selected" if "--subdirectory" in sys.argv[2:] else root
        selected.mkdir(exist_ok=True)
        if selected != root:
            (root / "outside-only.bin").write_bytes(b"x" * (2 * 1024 * 1024))
        (selected / "a-leader.bin").write_bytes(b"x" * (1024 * 1024))
        for number in range(250):
            (selected / f"file-{number:04}.txt").write_bytes(b"x")
        environment = os.environ.copy()
        environment["ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND"] = "30"
        server = subprocess.Popen(
            [
                str(binary),
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--root",
                str(root),
                "--data-dir",
                str(base / "state"),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=environment,
        )
        terminal = None
        try:
            lines = queue.Queue()
            threading.Thread(
                target=lambda: [lines.put(line) for line in server.stdout], daemon=True
            ).start()
            deadline = time.monotonic() + 30
            endpoint = None
            while time.monotonic() < deadline:
                if server.poll() is not None:
                    raise RuntimeError(f"server exited: {server.returncode}")
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
                    break
            if not endpoint:
                raise TimeoutError("server did not announce an endpoint")
            terminal = PtyProcess.spawn(
                subprocess.list2cmdline(
                    [
                        str(binary),
                        "--tui",
                        "--server",
                        endpoint,
                        "--glyphs",
                        "utf8",
                        str(selected),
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
            saw_progress = False
            saw_partial = False
            handed_off = False
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError("TUI exited during first scan")
                stream.feed(chunk)
                text = "\n".join(screen.display)
                saw_progress |= bool(re.search(r"Scanning files\s+\d+/\d+", text))
                if "a-leader" in text:
                    with urllib.request.urlopen(
                        endpoint + "/v1/status", timeout=2
                    ) as response:
                        status = json.load(response)
                    if any(
                        item["phase"] in ("queued", "scanning", "committing")
                        for item in status["progress"]
                    ):
                        saw_partial = True
                if saw_progress and saw_partial and not handed_off:
                    if selected != root and "outside-only" in text:
                        raise AssertionError(
                            "subdirectory preview included an outside sibling"
                        )
                    if (
                        not re.search(r"Scanning files\s+\d+/\d+", text)
                        and "a-leader" in text
                    ):
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=2
                        ) as response:
                            status = json.load(response)
                        if any(
                            item["phase"] == "complete" for item in status["progress"]
                        ):
                            print(
                                "PASS: partial map hands off to the committed directory"
                            )
                            handed_off = True
                            (selected / "new-after-commit.bin").write_bytes(
                                b"x" * (4 * 1024 * 1024)
                            )
                            deadline = time.monotonic() + 15
                if handed_off and "new-after-commit" in text:
                    print(
                        "PASS: committed view updates after a subsequent file creation"
                    )
                    return
            raise TimeoutError(
                f"progress={saw_progress}, partial={saw_partial}, handoff={handed_off}:\n"
                + "\n".join(screen.display)
            )
        finally:
            if terminal and terminal.isalive():
                terminal.terminate(force=True)
            server.terminate()
            server.wait(timeout=10)


if __name__ == "__main__":
    main()
