"""Exercise a combined service whose database and state are inside its scan root."""

import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request


def wire(path):
    return (
        "utf16le:" + str(path).encode("utf-16-le").hex()
        if os.name == "nt"
        else "unix:" + os.fsencode(path).hex()
    )


def request(endpoint, route, body=None):
    payload = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(
        endpoint + route, data=payload, headers={"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(req, timeout=2) as response:
        return json.load(response)


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-internal-paths-") as temporary:
        temporary = pathlib.Path(temporary).resolve()
        root = temporary / "root"
        root.mkdir()
        sample = root / "sample.txt"
        sample.write_bytes(b"a" * 32)
        database, data, logs = (
            root / "index.sqlite3",
            root / ".zdirstat-state",
            root / ".zdirstat-logs",
        )
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        config = temporary / "config.toml"
        config.write_text(
            "[daemon]\nroots = ["
            + json.dumps(str(root))
            + "]\nindex_file = "
            + json.dumps(str(database))
            + "\nntfs_mft = false\n\n[api]\nport = "
            + str(port)
            + "\n",
            encoding="utf-8",
        )
        service = subprocess.Popen(
            [
                str(binary),
                "service",
                "--config",
                str(config),
                "--data-dir",
                str(data),
                "--log-dir",
                str(logs),
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        endpoint = f"http://127.0.0.1:{port}"
        try:
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                if service.poll() is not None:
                    raise RuntimeError(
                        f"service exited: {service.stderr.read().decode(errors='replace')}"
                    )
                try:
                    status = request(endpoint, "/v1/status")
                    if any(item["phase"] == "complete" for item in status["progress"]):
                        break
                except OSError:
                    pass
                time.sleep(0.05)
            else:
                raise TimeoutError("service did not complete its initial scan")

            refresh = subprocess.run(
                [
                    str(binary),
                    "--indexed",
                    "--refresh-index",
                    "--server",
                    endpoint,
                    str(root),
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=15,
            )
            if refresh.returncode:
                raise RuntimeError(f"forced refresh failed: {refresh.stderr}")
            snapshot = request(
                endpoint,
                "/v1/scoped-snapshot",
                {"root": wire(root), "scope": wire(root)},
            )["snapshot"]
            paths = {entry["path"] for entry in snapshot["entries"]}
            internal = [
                database,
                data,
                logs,
                *(
                    pathlib.Path(str(database) + suffix)
                    for suffix in ("-wal", "-shm", "-journal")
                ),
            ]
            if wire(sample) not in paths or any(
                wire(path) in paths for path in internal
            ):
                raise RuntimeError(
                    "refreshed snapshot omitted the sample or included internal files"
                )
            before = request(endpoint, "/v1/status")["watermark"]
            sample.write_bytes(b"b" * 128)
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                if request(endpoint, "/v1/status")["watermark"] > before:
                    updated = request(
                        endpoint,
                        "/v1/scoped-snapshot",
                        {"root": wire(root), "scope": wire(root)},
                    )["snapshot"]
                    if any(
                        entry["path"] == wire(sample)
                        and entry["observed_bytes"]["apparent"] == {"Known": 128}
                        for entry in updated["entries"]
                    ):
                        break
                time.sleep(0.05)
            else:
                raise TimeoutError("watcher did not publish a change after refresh")
        finally:
            subprocess.run(
                [str(binary), "daemon", "request-stop", "--data-dir", str(data)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=5,
            )
            try:
                service.wait(timeout=10)
            except subprocess.TimeoutExpired:
                service.kill()
                service.wait()
                raise RuntimeError("service did not stop cleanly")
        if service.returncode:
            raise RuntimeError(
                f"service failed: {service.stderr.read().decode(errors='replace')}"
            )
        overlap = temporary / "overlap"
        overlap.mkdir()
        rejected = subprocess.run(
            [
                str(binary),
                "index",
                "--scan-method",
                "walk",
                "--root",
                str(overlap),
                "--data-dir",
                str(overlap),
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=10,
        )
        if rejected.returncode == 0 or "contains a scan root" not in rejected.stderr:
            raise RuntimeError(f"overlapping state was not rejected: {rejected.stderr}")
    print(
        "PASS: combined service excludes internal paths and follows changes after refresh"
    )


if __name__ == "__main__":
    main()
