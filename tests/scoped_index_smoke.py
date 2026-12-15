"""Opt-in cross-platform scoped index smoke test: python tests/scoped_index_smoke.py BINARY."""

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


def wire(path):
    if os.name == "nt":
        return "utf16le:" + str(path).encode("utf-16-le").hex()
    return "unix:" + os.fsencode(path).hex()


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-scoped-index-") as temp:
        alias_temp = pathlib.Path(temp)
        temp = alias_temp.resolve()
        root = temp / "root"
        # Linux filesystems generally allow arbitrary filename bytes; APFS
        # rejects invalid UTF-8 names.
        nested = root / (
            os.fsdecode(b"nested-\xff")
            if sys.platform.startswith("linux")
            else "nested"
        )
        nested.mkdir(parents=True)
        (nested / "inside.txt").write_bytes(b"x" * 32)
        (root / "outside.txt").write_bytes(b"y" * 97)
        database = temp / "state" / "index.sqlite3"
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
                str(database.parent),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        try:
            lines = queue.Queue()

            def read_output():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_output, daemon=True).start()
            deadline = time.monotonic() + 20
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
            if endpoint is None:
                raise TimeoutError("server did not announce an endpoint")
            while time.monotonic() < deadline:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    status = json.load(response)
                if any(item["phase"] == "complete" for item in status["progress"]):
                    break
                time.sleep(0.05)
            else:
                raise TimeoutError("initial indexing did not complete")
            request = urllib.request.Request(
                endpoint + "/v1/scoped-snapshot",
                data=json.dumps({"root": wire(root), "scope": wire(nested)}).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(request, timeout=5) as response:
                snapshot = json.load(response)["snapshot"]
            paths = {entry["path"] for entry in snapshot["entries"]}
            if paths != {wire(nested), wire(nested / "inside.txt")}:
                raise RuntimeError(f"wrong scoped entries: {paths}")
            requested = alias_temp / "root" / nested.name
            if "--case-alias" in sys.argv[2:]:
                if os.name != "nt":
                    raise RuntimeError("--case-alias requires Windows")
                requested = pathlib.Path(str(requested).upper())
            for options in (["--server", endpoint], ["--index-file", str(database)]):
                result = subprocess.run(
                    [
                        str(binary),
                        "--indexed",
                        *options,
                        "--metric",
                        "apparent",
                        str(requested),
                    ],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    timeout=20,
                )
                if (
                    result.returncode
                    or "32 B" not in result.stdout
                    or "outside.txt" in result.stdout
                ):
                    raise RuntimeError(
                        f"scoped client failed: {result.stdout}\n{result.stderr}"
                    )
            print("PASS: scoped API and local and remote indexed CLI")
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    main()
