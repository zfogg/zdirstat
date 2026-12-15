# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["websockets>=12,<16"]
# ///
"""Opt-in real-process smoke test: uv run tests/separate_index_server_smoke.py BINARY.

Use --expect-mft-fallback only where the fixture volume cannot use raw MFT.
"""

import asyncio
import contextlib
import json
import os
import pathlib
import queue
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
import urllib.error

import websockets


def stop(process):
    if process is None:
        return
    process.terminate()
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()


def wire(path):
    return (
        "utf16le:" + str(path).encode("utf-16-le").hex()
        if os.name == "nt"
        else "unix:" + os.fsencode(path).hex()
    )


def post(endpoint, route, body):
    request = urllib.request.Request(
        endpoint + route,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=5) as response:
        return json.load(response)


async def watch_forced_preview(endpoint, after, root, old_path, sample, database):
    url = (
        endpoint.replace("http://", "ws://", 1)
        + f"/v1/stream?after={after}&preview=true"
    )
    async with websockets.connect(url, open_timeout=5) as stream:
        ready = json.loads(await asyncio.wait_for(stream.recv(), timeout=5))
        if ready.get("type") != "ready":
            raise RuntimeError(f"unexpected initial websocket event: {ready}")
        ticket = post(endpoint, "/v1/refresh/force", {"root": wire(root)})
        deadline = time.monotonic() + 12
        seen = []
        while time.monotonic() < deadline:
            try:
                event = json.loads(
                    await asyncio.wait_for(
                        stream.recv(), timeout=max(0.1, deadline - time.monotonic())
                    )
                )
            except TimeoutError as error:
                raise TimeoutError(
                    f"forced refresh preview timed out; ticket={ticket}; events={seen}"
                ) from error
            if len(seen) < 24:
                seen.append(
                    {
                        key: event.get(key)
                        for key in (
                            "type",
                            "generation",
                            "instance",
                            "paged",
                            "problem",
                        )
                    }
                )
            if event.get("type") == "commit":
                await stream.send(json.dumps({"ack": event["commit"]["revision"]}))
            elif event.get("type") == "commit_paged":
                await stream.send(json.dumps({"ack": event["revision"]}))
            if (
                event.get("type") != "preview"
                or event.get("generation") != ticket["generation"]
                or event.get("instance") != ticket["instance"]
                or event.get("paged") is None
            ):
                continue
            page_request = {
                "instance": ticket["instance"],
                "root": wire(root),
                "generation": ticket["generation"],
                "epoch": event["paged"]["epoch"],
                "revision": event["paged"]["revision"],
                "directory": None,
                "after": None,
                "before": None,
                "limit": 50,
            }
            try:
                page = post(endpoint, "/v2/preview/directory", page_request)["page"]
            except urllib.error.HTTPError as error:
                if error.code in (404, 409):
                    seen.append({"page_error": error.code})
                    continue
                raise
            if page["directory"]["entry"]["path"] != wire(root):
                raise RuntimeError("preview returned a different indexed root")
            if any(
                entry["entry"]["stale"] or entry["entry"]["path"] == wire(old_path)
                for entry in page["children"]
            ):
                raise RuntimeError("refresh preview included stale or removed data")
            if database.parent == root and any(
                entry["entry"]["path"]
                in {wire(database), wire(root / ".zdirstat-state")}
                for entry in page["children"]
            ):
                raise RuntimeError("refresh preview included its own database or state")
            if not any(
                entry["entry"]["path"] == wire(sample)
                and entry["entry"]["observed_bytes"]["apparent"] == {"Known": 256}
                for entry in page["children"]
            ):
                continue
            state = post(endpoint, "/v1/refresh/force-status", ticket)
            if state["state"] != "pending":
                raise RuntimeError(
                    f"preview was only verified after refresh completed: {state}"
                )
            return
        raise TimeoutError("forced refresh did not expose a paged preview")


async def watch_update(endpoint, after, sample):
    url = endpoint.replace("http://", "ws://", 1) + f"/v1/stream?after={after}"
    encoded_path = (
        "utf16le:" + str(sample).encode("utf-16-le").hex()
        if os.name == "nt"
        else "unix:" + os.fsencode(sample).hex()
    )
    async with websockets.connect(url, open_timeout=5) as stream:
        ready = json.loads(await asyncio.wait_for(stream.recv(), timeout=5))
        if ready.get("type") != "ready":
            raise RuntimeError(f"unexpected initial websocket event: {ready}")
        sample.write_bytes(b"x" * 128)
        deadline = time.monotonic() + 12
        seen = []
        while time.monotonic() < deadline:
            try:
                event = json.loads(
                    await asyncio.wait_for(
                        stream.recv(), timeout=max(0.1, deadline - time.monotonic())
                    )
                )
            except TimeoutError as error:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    status = json.load(response)
                raise TimeoutError(
                    f"update missing; events={seen}; status={status}; file_size={sample.stat().st_size}"
                ) from error
            if len(seen) < 20:
                seen.append(event.get("type"))
            if event.get("type") != "commit":
                continue
            commit = event["commit"]
            for root in commit["roots"]:
                for delta in root["entries"]:
                    entry = delta.get("Upsert", {}).get("entry", {})
                    if entry.get("path") == encoded_path and entry.get(
                        "observed_bytes", {}
                    ).get("apparent") == {"Known": 128}:
                        return commit["revision"]
        raise TimeoutError("websocket did not deliver the updated file")


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-separated-") as temp:
        temp = pathlib.Path(temp).resolve()
        root = temp / "root"
        root.mkdir()
        sample = root / "sample.txt"
        sample.write_bytes(b"x" * 32)
        old_path = root / "removed-before-refresh.txt"
        old_path.touch()
        database = (
            root if "--database-under-root" in sys.argv[2:] else temp / "custom"
        ) / "index.sqlite3"
        indexer_command = [
            str(binary),
            "index",
            "--scan-method",
            "mft" if "--expect-mft-fallback" in sys.argv[2:] else "walk",
            "--root",
            str(root),
            "--index-file",
            str(database),
        ]
        if (
            "--database-parent" not in sys.argv[2:]
            and "--database-under-root" not in sys.argv[2:]
        ):
            indexer_command.extend(["--data-dir", str(temp / "state")])
        indexer_log = (temp / "indexer.stderr.log").open("w+", encoding="utf-8")
        server_log = (temp / "server.stderr.log").open("w+", encoding="utf-8")
        indexer_environment = os.environ.copy()
        if "--preview" in sys.argv[2:]:
            # Keep the preview observable with a small fixture on slow hosts.
            indexer_environment["ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND"] = "40"
        indexer = subprocess.Popen(
            indexer_command,
            stdout=subprocess.DEVNULL,
            stderr=indexer_log,
            env=indexer_environment,
        )
        server = None
        try:
            path = (
                str(sample).encode("utf-16-le")
                if os.name == "nt"
                else os.fsencode(sample)
            )
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                if indexer.poll() is not None:
                    raise RuntimeError(f"indexer exited: {indexer.returncode}")
                try:
                    with contextlib.closing(
                        sqlite3.connect(f"file:{database.as_posix()}?mode=ro", uri=True)
                    ) as db:
                        found = db.execute(
                            "SELECT 1 FROM entries WHERE path=?", (path,)
                        ).fetchone()
                    if found:
                        break
                except sqlite3.Error:
                    pass
                time.sleep(0.05)
            else:
                raise TimeoutError("indexer did not commit the initial file")
            if "--expect-mft-fallback" in sys.argv[2:]:
                indexer_log.flush()
                diagnostics = pathlib.Path(indexer_log.name).read_text(encoding="utf-8")
                if (
                    "direct MFT unavailable" not in diagnostics
                    or "using walk" not in diagnostics
                ):
                    raise AssertionError(
                        f"expected MFT fallback diagnostic: {diagnostics}"
                    )
                print("PASS: separate indexer fell back from MFT to walk")
            server = subprocess.Popen(
                [str(binary), "server", "--port", "0", "--index-file", str(database)],
                stdout=subprocess.PIPE,
                stderr=server_log,
                text=True,
            )
            lines = queue.Queue()

            def read_output():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_output, daemon=True).start()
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

            def read_cli():
                return subprocess.run(
                    [
                        str(binary),
                        "--indexed",
                        "--server",
                        endpoint,
                        "--metric",
                        "apparent",
                        str(root),
                    ],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    timeout=5,
                )

            initial = read_cli()
            if initial.returncode or "32 B" not in initial.stdout:
                raise RuntimeError(f"initial server read failed: {initial.stderr}")
            with urllib.request.urlopen(endpoint + "/v1/status", timeout=2) as response:
                before = json.load(response)["watermark"]
            revision = asyncio.run(watch_update(endpoint, before, sample))
            deadline = time.monotonic() + 12
            while time.monotonic() < deadline:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    after = json.load(response)["watermark"]
                if after >= revision:
                    result = read_cli()
                    if result.returncode == 0 and "128 B" in result.stdout:
                        break
                time.sleep(0.1)
            else:
                raise TimeoutError("server did not expose the indexer's file update")
            print(
                "PASS: separate indexer and server stream and expose the live file update"
            )
            sample.write_bytes(b"x" * 256)
            if "--preview" in sys.argv[2:]:
                old_path.unlink()
                bulk = root / "bulk"
                bulk.mkdir()
                # Exceed one 500 ms preview interval at the configured rate.
                for number in range(80):
                    (bulk / f"item-{number:03}").touch()
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    base = json.load(response)["watermark"]
                asyncio.run(
                    watch_forced_preview(
                        endpoint, base, root, old_path, sample, database
                    )
                )
                print(
                    "PASS: forced refresh streams a fresh paged preview across processes"
                )
            refreshed = subprocess.run(
                [
                    str(binary),
                    "--indexed",
                    "--refresh-index",
                    "--server",
                    endpoint,
                    "--metric",
                    "apparent",
                    str(root),
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=15,
            )
            if refreshed.returncode or "256 B" not in refreshed.stdout:
                raise RuntimeError(
                    f"separate forced refresh failed: {refreshed.stdout}\n{refreshed.stderr}"
                )
            print("PASS: forced indexed refresh crosses the process boundary")
            if "--reconnect" in sys.argv[2:]:
                command = indexer.args
                stop(indexer)
                indexer = None

                def wait_configured(expected):
                    deadline = time.monotonic() + 12
                    while time.monotonic() < deadline:
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=2
                        ) as response:
                            status = json.load(response)
                        if any(
                            item["root"] == wire(root)
                            and item.get("configured") is expected
                            for item in status["roots"]
                        ):
                            return status
                        time.sleep(0.05)
                    raise TimeoutError(
                        f"indexer configured={expected} was not observed"
                    )

                wait_configured(False)
                retained = read_cli()
                if retained.returncode or "256 B" not in retained.stdout:
                    raise RuntimeError(
                        "server did not retain the committed view after indexer exit"
                    )
                indexer = subprocess.Popen(
                    command,
                    stdout=subprocess.DEVNULL,
                    stderr=indexer_log,
                    env=indexer_environment,
                )
                reconnected = wait_configured(True)
                asyncio.run(watch_update(endpoint, reconnected["watermark"], sample))
                print(
                    "PASS: server retains the index and reconnects to the restarted indexer"
                )
        except Exception:
            for label, log in (("indexer", indexer_log), ("server", server_log)):
                log.flush()
                log.seek(0)
                print(f"{label} diagnostics:\n{log.read()}", file=sys.stderr)
            raise
        finally:
            stop(server)
            stop(indexer)
            indexer_log.close()
            server_log.close()


if __name__ == "__main__":
    main()
