# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Run the managed Trash console fixture against a disposable local service.

Usage: uv run tests/managed_cleanup_local_smoke.py BINARY
"""

import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-managed-cleanup-") as temporary:
        base = Path(temporary)
        root = base / "root"
        root.mkdir()
        (root / "sample.txt").write_text("sample", encoding="utf-8")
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
            stderr=subprocess.DEVNULL,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        try:
            lines = queue.Queue()
            threading.Thread(
                target=lambda: [lines.put(line) for line in server.stdout], daemon=True
            ).start()
            deadline = time.monotonic() + 30
            endpoint = None
            while time.monotonic() < deadline and endpoint is None:
                try:
                    line = lines.get(timeout=0.2)
                except queue.Empty:
                    if server.poll() is not None:
                        raise RuntimeError("fixture server exited")
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
            if endpoint is None:
                raise TimeoutError("fixture server did not start")
            with urllib.request.urlopen(endpoint + "/v1/status", timeout=2) as response:
                status = json.load(response)
            request = urllib.request.Request(
                endpoint + "/v1/refresh",
                data=json.dumps({"root": status["roots"][0]["root"]}).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(request, timeout=5) as response:
                response.read()
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    status = json.load(response)
                if status["roots"] and status["roots"][0]["revision"] > 0:
                    break
                time.sleep(0.1)
            else:
                raise TimeoutError(f"fixture did not index: {status}")
            environment = os.environ.copy()
            environment["PYTHONIOENCODING"] = "utf-8"
            result = subprocess.run(
                [
                    sys.executable,
                    "tests/managed_live_console.py",
                    str(binary),
                    endpoint,
                    str(root),
                    "--cleanup",
                    *sys.argv[2:],
                ],
                env=environment,
                timeout=180,
                check=False,
            )
            if result.returncode:
                raise RuntimeError(
                    f"cleanup console fixture failed: {result.returncode}"
                )
        finally:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    main()
