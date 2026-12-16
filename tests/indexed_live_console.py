# /// script
# requires-python = ">=3.10,<3.15"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Opt-in Windows ConPTY regression for a live, existing indexed TUI view.

Run with `uv run tests/indexed_live_console.py path/to/zdirstat.exe`.
Add `--large-parent` to test a small scoped read against a synthetic
100,000-plus-entry parent index without scanning a large filesystem tree.
"""

import json
import contextlib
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

import pyte
from winpty import Backend, PtyProcess


def wait_for_status(endpoint, predicate, server):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if server.poll() is not None:
            raise RuntimeError(f"server exited with {server.returncode}")
        try:
            with urllib.request.urlopen(endpoint + "/v1/status", timeout=1) as response:
                status = json.load(response)
            if predicate(status):
                return status
        except OSError:
            pass
        time.sleep(0.05)
    raise TimeoutError("server did not reach the expected status")


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-live-console-") as temp:
        temp = pathlib.Path(temp)
        database = (
            temp
            / ("custom" if "--database-parent" in sys.argv[2:] else "state")
            / "index.sqlite3"
        )
        root = temp / "root"
        root.mkdir()
        if "--database-under-root" in sys.argv[2:]:
            database = root / "index.sqlite3"
        requested = root if "--root-view" in sys.argv[2:] else root / "nested"
        requested.mkdir(exist_ok=True)
        view_path = (
            pathlib.Path(str(requested).upper())
            if "--case-alias" in sys.argv[2:]
            else requested
        )
        if "--outside" in sys.argv[2:]:
            view_path = temp / "outside-index"
            view_path.mkdir()
        if requested != root:
            (root / "outside-sibling.txt").write_bytes(b"y" * 97)
        sample = requested / "sample.txt"
        sample.write_bytes(b"x" * 32)
        server_command = [
            str(binary),
            "server",
            "--index",
            "--scan-method",
            "mft" if "--mft-fallback" in sys.argv[2:] else "walk",
            "--port",
            "0",
            "--root",
            str(root),
        ]
        if (
            "--database-parent" in sys.argv[2:]
            or "--database-under-root" in sys.argv[2:]
        ):
            server_command.extend(["--index-file", str(database)])
        else:
            server_command.extend(["--data-dir", str(temp / "state")])
        server = subprocess.Popen(
            server_command,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        try:
            lines = queue.Queue()

            def read_server():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_server, daemon=True).start()
            deadline = time.monotonic() + 20
            endpoint = None
            while time.monotonic() < deadline and endpoint is None:
                if server.poll() is not None:
                    raise RuntimeError(f"server exited with {server.returncode}")
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
            if endpoint is None:
                raise TimeoutError("server did not announce its IPv4 endpoint")
            wait_for_status(
                endpoint,
                lambda status: any(
                    item["phase"] == "complete" for item in status["progress"]
                ),
                server,
            )

            if "--large-parent" in sys.argv[2:]:
                if requested == root:
                    raise ValueError("--large-parent requires a nested view")
                server.terminate()
                server.wait(timeout=5)
                with contextlib.closing(sqlite3.connect(database)) as db:
                    root_key = str(root).encode("utf-16-le")
                    source_key = str(root / "outside-sibling.txt").encode("utf-16-le")
                    row = db.execute(
                        "SELECT parent, data, extension FROM entries WHERE root = ? AND path = ?",
                        (root_key, source_key),
                    ).fetchone()
                    if row is None:
                        raise RuntimeError("missing fixture entry")
                    parent, data, extension = row
                    db.executemany(
                        "INSERT INTO entries(root, path, parent, object, data, extension) VALUES (?, ?, ?, NULL, ?, ?)",
                        (
                            (
                                root_key,
                                str(root / f"bulk-{n:06}").encode("utf-16-le"),
                                parent,
                                data,
                                extension,
                            )
                            for n in range(100_001)
                        ),
                    )
                    db.commit()
                server = subprocess.Popen(
                    [
                        str(binary),
                        "server",
                        "--port",
                        "0",
                        "--index-file",
                        str(database),
                    ],
                    stdout=subprocess.PIPE,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                lines = queue.Queue()
                threading.Thread(target=read_server, daemon=True).start()
                deadline = time.monotonic() + 20
                endpoint = None
                while time.monotonic() < deadline and endpoint is None:
                    if server.poll() is not None:
                        raise RuntimeError(
                            f"read-only server exited with {server.returncode}"
                        )
                    try:
                        line = lines.get(timeout=0.1)
                    except queue.Empty:
                        continue
                    prefix = "zdirstat API listening at "
                    if line.startswith(prefix) and "127.0.0.1" in line:
                        endpoint = line[len(prefix) :].strip()
                if endpoint is None:
                    raise TimeoutError("read-only server did not announce its endpoint")

            def wire_path(path):
                return "utf16le:" + str(path).encode("utf-16-le").hex()

            scope_request = urllib.request.Request(
                endpoint + "/v1/scoped-snapshot",
                data=json.dumps(
                    {"root": wire_path(root), "scope": wire_path(requested)}
                ).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            with urllib.request.urlopen(scope_request, timeout=5) as response:
                scoped = json.load(response)["snapshot"]
            paths = {entry["path"] for entry in scoped["entries"]}
            if (
                wire_path(sample) not in paths
                or wire_path(root / "outside-sibling.txt") in paths
            ):
                raise RuntimeError("scoped snapshot included the wrong entries")
            outside_request = urllib.request.Request(
                endpoint + "/v1/scoped-snapshot",
                data=json.dumps(
                    {"root": wire_path(root), "scope": wire_path(temp)}
                ).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            try:
                urllib.request.urlopen(outside_request, timeout=5).close()
            except urllib.error.HTTPError as error:
                if error.code != 400:
                    raise
            else:
                raise RuntimeError("server accepted a snapshot scope outside its root")

            cli = subprocess.run(
                [
                    str(binary),
                    "--indexed",
                    "--server",
                    endpoint,
                    "--metric",
                    "apparent",
                    str(view_path),
                ],
                capture_output=True,
                text=True,
                encoding="utf-8",
                timeout=20,
            )
            if "--outside" in sys.argv[2:]:
                if (
                    cli.returncode == 0
                    or "outside the service's indexed roots" not in cli.stderr
                ):
                    raise RuntimeError(
                        f"indexed CLI did not reject the outside path: {cli.stderr}"
                    )
            elif cli.returncode or "32 B" not in cli.stdout:
                raise RuntimeError(
                    f"indexed CLI could not open requested directory: {cli.stdout}\n{cli.stderr}"
                )
            if requested != root and "outside-sibling.txt" in cli.stdout:
                raise RuntimeError(
                    "indexed CLI included an entry outside the requested directory"
                )
            if "--large-parent" in sys.argv[2:]:
                local_cli = subprocess.run(
                    [
                        str(binary),
                        "--indexed",
                        "--index-file",
                        str(database),
                        "--metric",
                        "apparent",
                        str(view_path),
                    ],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    timeout=20,
                )
                if (
                    local_cli.returncode
                    or "32 B" not in local_cli.stdout
                    or "outside-sibling.txt" in local_cli.stdout
                ):
                    raise RuntimeError(
                        f"local scoped read failed: {local_cli.stdout}\n{local_cli.stderr}"
                    )
                root_cli = subprocess.run(
                    [str(binary), "--indexed", "--server", endpoint, str(root)],
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    timeout=20,
                )
                if root_cli.returncode == 0:
                    raise RuntimeError("full root unexpectedly fit the snapshot limit")
                if "limit" not in root_cli.stderr.lower():
                    raise RuntimeError(
                        f"full-root failure was not a limit: {root_cli.stderr}"
                    )
                print(
                    "PASS: local and remote scoped CLI opened a small subtree of a 100,000-plus-entry parent"
                )

            command = [
                str(binary),
                "--tui",
                "--indexed",
                "--server",
                endpoint,
                "--metric",
                "apparent",
                str(view_path),
            ]
            if "--live" in sys.argv[2:]:
                command.remove("--indexed")
            if "--refresh" in sys.argv[2:]:
                command.append("--refresh-index")
            if "--local-view" in sys.argv[2:]:
                index = command.index("--server")
                command[index : index + 2] = [
                    "--index-file",
                    str(database),
                ]
                if "--local-access" in sys.argv[2:]:
                    command.extend(
                        [
                            "--local-file-actions",
                            "--trust-local-cleanup-index",
                            "--trust-local-cleanup-root",
                            str(requested),
                        ]
                    )
            terminal = PtyProcess.spawn(
                subprocess.list2cmdline(command),
                dimensions=(35, 100),
                backend=Backend.ConPTY,
            )
            events = queue.Queue()

            def read_terminal():
                try:
                    while text := terminal.read(65536):
                        events.put(text)
                except (EOFError, OSError):
                    pass
                finally:
                    events.put(None)

            threading.Thread(target=read_terminal, daemon=True).start()
            screen = pyte.Screen(100, 35)
            stream = pyte.Stream(screen)

            def wait_for_text(marker):
                deadline = time.monotonic() + 20
                while marker not in "\n".join(screen.display):
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError(
                            f"missing {marker!r}:\n" + "\n".join(screen.display)
                        )
                    try:
                        text = events.get(timeout=remaining)
                    except queue.Empty as error:
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=1
                        ) as response:
                            status = json.load(response)
                        raise TimeoutError(
                            f"missing {marker!r}; status={status}:\n"
                            + "\n".join(screen.display)
                        ) from error
                    if text is None:
                        raise RuntimeError(
                            f"TUI exited before displaying {marker!r}:\n"
                            + "\n".join(screen.display)
                        )
                    stream.feed(text)

            try:
                if "--outside" in sys.argv[2:]:
                    wait_for_text(
                        "path is not present in the local index"
                        if "--local-view" in sys.argv[2:]
                        else "the service's indexed roots"
                    )
                    deadline = time.monotonic() + 5
                    while terminal.isalive() and time.monotonic() < deadline:
                        time.sleep(0.05)
                    if terminal.isalive() or terminal.exitstatus in (None, 0):
                        raise RuntimeError(
                            f"out-of-scope TUI did not exit with an error: {terminal.exitstatus}"
                        )
                    print("PASS: indexed TUI reports an out-of-scope path")
                else:
                    wait_for_text("32 B")
                    if "--refresh" in sys.argv[2:]:
                        wait_for_text("Live - revision")
                    if "--database-under-root" in sys.argv[2:]:
                        root_request = urllib.request.Request(
                            endpoint + "/v1/scoped-snapshot",
                            data=json.dumps(
                                {"root": wire_path(root), "scope": wire_path(root)}
                            ).encode(),
                            headers={"Content-Type": "application/json"},
                            method="POST",
                        )
                        with urllib.request.urlopen(
                            root_request, timeout=5
                        ) as response:
                            paths = {
                                entry["path"]
                                for entry in json.load(response)["snapshot"]["entries"]
                            }
                        if (
                            wire_path(database) in paths
                            or wire_path(root / ".zdirstat-state") in paths
                        ):
                            raise RuntimeError(
                                "indexed its own database or state directory"
                            )
                if (
                    "--outside" not in sys.argv[2:]
                    and "--large-parent" not in sys.argv[2:]
                ):
                    sample.write_bytes(b"x" * 128)
                    wait_for_text("128 B")
                    if "--refresh" in sys.argv[2:]:
                        sample.write_bytes(b"x" * 256)
                        wait_for_text("256 B")
                        sample.unlink()
                        wait_for_text("Empty directory")
                        sample.write_bytes(b"x" * 64)
                        wait_for_text("64 B")
            finally:
                if terminal.isalive():
                    terminal.terminate(force=True)
            if "--outside" not in sys.argv[2:]:
                print("PASS: indexed TUI displayed its requested data")
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    main()
