"""Check a partial first index scan on a non-root Unix account.

Run with `python tests/partial_index_probe.py path/to/zdirstat`.
On Linux, add `--automatic` to exercise watcher-driven recovery without a
forced refresh.
"""

import json
import os
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
if os.name == "nt" or os.geteuid() == 0:
    raise RuntimeError("requires non-root Unix")
with tempfile.TemporaryDirectory(prefix="zdirstat-partial-probe-") as tmp:
    tmp = pathlib.Path(tmp).resolve()
    root = tmp / "root"
    blocked = root / "blocked"
    blocked.mkdir(parents=True)
    (root / "visible.txt").write_bytes(b"hello")
    blocked.chmod(0)
    server = None
    try:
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
                str(tmp / "state"),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        lines = queue.Queue()

        def read():
            for line in server.stdout:
                lines.put(line)

        threading.Thread(target=read, daemon=True).start()
        prefix = "zdirstat API listening at "
        deadline = time.monotonic() + 8
        endpoint = None
        while time.monotonic() < deadline:
            try:
                line = lines.get(timeout=0.1)
            except queue.Empty:
                continue
            if line.startswith(prefix) and "127.0.0.1" in line:
                endpoint = line[len(prefix) :].strip()
                break
        if endpoint is None:
            raise TimeoutError("server endpoint")
        scope = "unix:" + os.fsencode(root).hex()
        request = urllib.request.Request(
            endpoint + "/v1/snapshot",
            data=json.dumps({"root": scope}).encode(),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        for _ in range(16):
            with urllib.request.urlopen(endpoint + "/v1/status", timeout=2) as response:
                status = json.load(response)
            try:
                with urllib.request.urlopen(request, timeout=2) as response:
                    snapshot = json.load(response).get("snapshot")
            except urllib.error.HTTPError as error:
                snapshot = f"HTTP {error.code}"
            failed = next(
                (item for item in status["progress"] if item["phase"] == "failed"), None
            )
            if isinstance(snapshot, dict) and failed:
                entries = {entry["path"]: entry for entry in snapshot["entries"]}
                blocked_key = "unix:" + os.fsencode(blocked).hex()
                if entries[scope]["coverage"] != "Partial":
                    raise AssertionError("root did not retain partial coverage")
                if (
                    entries[blocked_key]["coverage"] != "Unobserved"
                    or not entries[blocked_key]["stale"]
                ):
                    raise AssertionError(
                        "denied directory was not marked stale and unobserved"
                    )
                if failed["issues"] < 1 or "PermissionDenied" not in failed["message"]:
                    raise AssertionError("status omitted the permission failure")
                matching = [
                    issue
                    for issue in snapshot["issues"]
                    if issue["path"] == blocked_key
                ]
                if (
                    len(matching) != 1
                    or "detailed scan error is unavailable"
                    not in matching[0]["message"]
                ):
                    raise AssertionError(
                        f"snapshot omitted the unobserved-directory explanation: {matching}"
                    )
                for options in (
                    ["--index-file", str(tmp / "state" / "index.sqlite3")],
                    ["--server", endpoint],
                ):
                    result = subprocess.run(
                        [
                            str(binary),
                            "--indexed",
                            *options,
                            "--metric",
                            "apparent",
                            str(root),
                        ],
                        capture_output=True,
                        text=True,
                        encoding="utf-8",
                        timeout=5,
                    )
                    if (
                        result.returncode
                        or "partial" not in result.stdout.lower()
                        or "visible.txt" not in result.stdout
                    ):
                        raise AssertionError(
                            f"partial index view failed: {result.stdout}\n{result.stderr}"
                        )
                print(
                    "PASS: initial scan publishes partial data and reports the denied directory"
                )
                blocked.chmod(0o700)
                recovered = blocked / "recovered.txt"
                recovered.write_bytes(b"recovered")
                if "--automatic" not in sys.argv[2:]:
                    refresh = urllib.request.Request(
                        endpoint + "/v1/refresh/force",
                        data=json.dumps({"root": scope}).encode(),
                        headers={"Content-Type": "application/json"},
                        method="POST",
                    )
                    with urllib.request.urlopen(refresh, timeout=5):
                        pass
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    with urllib.request.urlopen(request, timeout=2) as response:
                        latest = json.load(response).get("snapshot")
                    if latest:
                        entries = {entry["path"]: entry for entry in latest["entries"]}
                        recovered_key = "unix:" + os.fsencode(recovered).hex()
                        if (
                            recovered_key in entries
                            and not entries[blocked_key]["stale"]
                            and entries[blocked_key]["coverage"] == "Complete"
                        ):
                            if any(
                                issue["path"] == blocked_key
                                for issue in latest["issues"]
                            ):
                                raise AssertionError(
                                    "recovered directory retained its initial gap issue"
                                )
                            mode = (
                                "automatic recovery"
                                if "--automatic" in sys.argv[2:]
                                else "a forced refresh"
                            )
                            print(
                                f"PASS: {mode} clears the stale directory after access returns"
                            )
                            if "--automatic" in sys.argv[2:]:
                                recovered.write_bytes(b"changed after access returns")
                                deadline = time.monotonic() + 8
                                while time.monotonic() < deadline:
                                    with urllib.request.urlopen(
                                        request, timeout=2
                                    ) as response:
                                        latest = (
                                            json.load(response).get("snapshot") or {}
                                        )
                                    entries = {
                                        entry["path"]: entry
                                        for entry in latest.get("entries", [])
                                    }
                                    if entries.get(recovered_key, {}).get(
                                        "observed_bytes", {}
                                    ).get("apparent") == {"Known": 28}:
                                        print(
                                            "PASS: later changes in the recovered directory stay live"
                                        )
                                        break
                                    time.sleep(0.1)
                                else:
                                    raise TimeoutError(
                                        "later recovered-directory change was not indexed"
                                    )
                            break
                    time.sleep(0.1)
                else:
                    raise TimeoutError("recovered directory did not become complete")
                break
            time.sleep(0.5)
        else:
            raise TimeoutError("partial snapshot and failure status did not arrive")
    finally:
        if server is not None:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
        blocked.chmod(0o700)
