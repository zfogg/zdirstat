#!/usr/bin/env python3
"""Exercise live file changes after an incomplete initial service scan."""

import json
import os
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request


def main():
    if os.geteuid() == 0:
        raise RuntimeError("run as an unprivileged user to exercise permission denial")
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-retry-") as directory:
        temp = pathlib.Path(directory)
        root = temp / "root"
        blocked = root / "blocked"
        healthy = root / "healthy"
        blocked.mkdir(parents=True)
        healthy.mkdir()
        (blocked / "retained").write_bytes(b"blocked")
        target = healthy / "file"
        target.write_bytes(b"old")
        blocked.chmod(0)
        log = (temp / "server.log").open("w+")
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
                str(temp / "state"),
            ],
            stdout=subprocess.PIPE,
            stderr=log,
            text=True,
            env=dict(os.environ, ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND="1000"),
        )
        try:
            lines = queue.Queue()

            def read_server():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_server, daemon=True).start()
            deadline = time.monotonic() + 15
            endpoint = None
            while time.monotonic() < deadline and endpoint is None:
                if server.poll() is not None:
                    raise RuntimeError(f"server exited: {server.returncode}")
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
            if endpoint is None:
                raise TimeoutError("server did not announce its endpoint")

            def request(path, body=None):
                data = None if body is None else json.dumps(body).encode()
                headers = {} if body is None else {"Content-Type": "application/json"}
                with urllib.request.urlopen(
                    urllib.request.Request(endpoint + path, data=data, headers=headers),
                    timeout=2,
                ) as response:
                    return json.load(response)

            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                status = request("/v1/status")
                if any(item["phase"] == "failed" for item in status["progress"]):
                    break
                time.sleep(0.1)
            else:
                raise TimeoutError("incomplete initial scan was not reported")

            # A root metadata event is ambiguous and must remain queued for a
            # root retry. The subsequent file event must still be processed.
            os.utime(root, None)
            time.sleep(0.5)
            target.write_bytes(b"updated data")
            wire = lambda path: "unix:" + os.fsencode(path).hex()
            body = {"root": wire(root), "scope": wire(root)}
            deadline = time.monotonic() + 8
            while time.monotonic() < deadline:
                snapshot = request("/v1/scoped-snapshot", body).get("snapshot") or {}
                if any(
                    entry["path"] == wire(target)
                    and entry["observed_bytes"]["apparent"] == {"Known": 12}
                    for entry in snapshot.get("entries", [])
                ):
                    print(
                        "PASS: exact file update while incomplete root retry is pending"
                    )
                    return
                time.sleep(0.1)
            log.flush()
            log.seek(0)
            raise TimeoutError(
                f"file update remained hidden behind the root retry; status={request('/v1/status')}; log={log.read()}"
            )
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
            blocked.chmod(0o700)
            log.close()


if __name__ == "__main__":
    main()
