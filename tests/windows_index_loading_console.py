# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Exercise existing-index TUI loading through a delayed loopback proxy."""

import http.server
import json
import os
import pathlib
import queue
import re
import socket
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

import pyte
from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-remote-loading-") as temporary:
        temp = pathlib.Path(temporary)
        root = temp / "root"
        root.mkdir()
        busy = "--busy-race" in sys.argv[2:]
        no_directory = "--legacy-no-directory" in sys.argv[2:]
        no_scoped = "--legacy-no-scoped" in sys.argv[2:]
        live_cli = "--live-cli" in sys.argv[2:]
        race = (
            busy or "--revision-race" in sys.argv[2:] or "--legacy-race" in sys.argv[2:]
        )
        selected = root / "selected" if race or no_scoped else root
        selected.mkdir(exist_ok=True)
        sample = selected / "sample.txt"
        sample.write_bytes(b"x" * 32)
        expected_size = "66 B" if busy else "64 B" if race else "32 B"
        race_enabled = threading.Event()
        race_done = threading.Event()
        scoped_statuses = []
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
            stderr=subprocess.DEVNULL,
            text=True,
        )
        proxy = None
        terminal = None
        try:
            lines = queue.Queue()

            def read_server():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_server, daemon=True).start()
            endpoint = None
            deadline = time.monotonic() + 15
            while endpoint is None and time.monotonic() < deadline:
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
                raise TimeoutError("server did not announce an endpoint")
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    status = json.load(response)
                if any(item["phase"] == "complete" for item in status["progress"]):
                    break
                time.sleep(0.1)
            else:
                raise TimeoutError("fixture index did not finish")

            stale = urllib.request.Request(
                endpoint + "/v1/scoped-snapshot",
                data=json.dumps(
                    {
                        "root": "utf16le:" + str(root).encode("utf-16-le").hex(),
                        "scope": "utf16le:" + str(root).encode("utf-16-le").hex(),
                        "watermark": status["watermark"] + 1,
                    }
                ).encode(),
                headers={"Content-Type": "application/json"},
                method="POST",
            )
            try:
                urllib.request.urlopen(stale, timeout=5).close()
            except urllib.error.HTTPError as error:
                if (
                    error.code != 409
                    or json.load(error).get("code") != "watermark_changed"
                ):
                    raise
            else:
                raise RuntimeError("scoped snapshot accepted a mismatched revision")

            class SlowProxy(http.server.BaseHTTPRequestHandler):
                def log_message(self, *_args):
                    pass

                def forward(self):
                    body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    time.sleep(
                        1.1
                        if self.path in ("/v1/scoped-snapshot", "/v1/snapshot")
                        else 0.4
                    )
                    if (
                        no_directory
                        and race_enabled.is_set()
                        and self.path == "/v1/directory"
                    ):
                        data = b'{"code":"not_found","message":"unsupported"}'
                        self.send_response(404)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                        return
                    if (
                        no_scoped
                        and race_enabled.is_set()
                        and self.path == "/v1/scoped-snapshot"
                    ):
                        data = b'{"code":"not_found","message":"unsupported"}'
                        self.send_response(404)
                        self.send_header("Content-Type", "application/json")
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        self.wfile.write(data)
                        return
                    if (
                        race
                        and self.path == "/v1/scoped-snapshot"
                        and race_enabled.is_set()
                    ):
                        if (busy and len(scoped_statuses) < 3) or (
                            not busy and not race_done.is_set()
                        ):
                            with urllib.request.urlopen(
                                endpoint + "/v1/status", timeout=2
                            ) as response:
                                before = json.load(response)["watermark"]
                            sample.write_bytes(
                                b"y" * (64 + len(scoped_statuses) if busy else 64)
                            )
                            deadline = time.monotonic() + 10
                            while time.monotonic() < deadline:
                                with urllib.request.urlopen(
                                    endpoint + "/v1/status", timeout=2
                                ) as response:
                                    if json.load(response)["watermark"] > before:
                                        break
                                time.sleep(0.1)
                            else:
                                raise TimeoutError("fixture update did not commit")
                            race_done.set()
                        if "--legacy-race" in sys.argv[2:]:
                            request_body = json.loads(body)
                            request_body.pop("watermark", None)
                            body = json.dumps(request_body).encode()
                    request = urllib.request.Request(
                        endpoint + self.path,
                        data=body if self.command == "POST" else None,
                        headers={
                            "Content-Type": self.headers.get(
                                "Content-Type", "application/json"
                            )
                        },
                        method=self.command,
                    )
                    try:
                        response = urllib.request.urlopen(request, timeout=5)
                    except urllib.error.HTTPError as error:
                        response = error
                    with response:
                        data = response.read()
                        if self.path == "/v1/scoped-snapshot" and race_enabled.is_set():
                            scoped_statuses.append(response.status)
                        self.send_response(response.status)
                        self.send_header(
                            "Content-Type",
                            response.headers.get("Content-Type", "application/json"),
                        )
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
                        if (
                            self.path in ("/v1/scoped-snapshot", "/v1/snapshot")
                            and response.status == 200
                        ):
                            self.connection.setsockopt(
                                socket.IPPROTO_TCP, socket.TCP_NODELAY, 1
                            )
                            step = max(1, (len(data) + 7) // 8)
                            for start in range(0, len(data), step):
                                self.wfile.write(data[start : start + step])
                                self.wfile.flush()
                                time.sleep(0.15)
                        else:
                            self.wfile.write(data)

                do_GET = forward
                do_POST = forward

            proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), SlowProxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            address = f"http://127.0.0.1:{proxy.server_port}"
            terminal = PtyProcess.spawn(
                subprocess.list2cmdline(
                    [
                        str(binary),
                        "--tui",
                        "--indexed",
                        "--server",
                        address,
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                        str(selected),
                    ]
                ),
                dimensions=(35, 100),
                backend=Backend.ConPTY,
            )
            events = queue.Queue()

            def read_terminal(process, output):
                try:
                    while text := process.read(65536):
                        output.put(text)
                except (EOFError, OSError):
                    pass
                finally:
                    output.put(None)

            threading.Thread(
                target=read_terminal, args=(terminal, events), daemon=True
            ).start()
            screen = pyte.Screen(100, 35)
            stream = pyte.Stream(screen)
            frames = set()
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                try:
                    text = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if text is None:
                    raise RuntimeError("TUI exited during remote loading")
                stream.feed(text)
                display = "\n".join(screen.display)
                match = re.search(
                    r"Loading index from server\s+\d+/\?\s+([·►◄● ]{4})", display
                )
                if match:
                    frames.add(match.group(1))
                if len(frames) >= 2 and "32 B" in display:
                    print(
                        "PASS: remote TUI loading animates before the indexed map appears"
                    )
                    break
            else:
                raise TimeoutError(
                    f"remote loading frames={frames}:\n" + "\n".join(screen.display)
                )
            terminal.terminate(force=True)
            if race or no_directory or no_scoped:
                race_enabled.set()
            terminal = PtyProcess.spawn(
                subprocess.list2cmdline(
                    [
                        str(binary),
                        *([] if live_cli else ["--indexed"]),
                        "--server",
                        address,
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                        str(selected),
                    ]
                ),
                dimensions=(35, 100),
                backend=Backend.ConPTY,
                env={**os.environ, "TERM": "xterm-256color"},
            )
            events = queue.Queue()
            threading.Thread(
                target=read_terminal, args=(terminal, events), daemon=True
            ).start()
            output = ""
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    break
                output += chunk
            frames = set(
                re.findall(r"Loading index from server\s+\d+/\?\s+([·►◄● ]{4})", output)
            )
            downloads = [
                (int(loaded), int(total))
                for loaded, total in re.findall(
                    r"Downloading index bytes\s+(\d+)/(\d+)", output
                )
            ]
            # An exact-root snapshot can start before a file count is known.
            # Its bounded download still reports intermediate byte progress.
            if (
                terminal.isalive()
                or terminal.exitstatus != 0
                or len(frames) < 2
                or expected_size not in output
                or (not any(0 < loaded < total for loaded, total in downloads))
            ):
                raise RuntimeError(
                    f"remote CLI loading failed: exit={terminal.exitstatus}, frames={frames}, "
                    f"expected_size_present={expected_size in output}, downloads={downloads}, "
                    f"scoped_statuses={scoped_statuses}, "
                    f"output_tail={output[-1200:]!r}"
                )
            print("PASS: remote CLI loading animates before its indexed output")
            print("PASS: remote CLI reports intermediate download-byte progress")
            if not race and not live_cli and not no_directory and not no_scoped:
                preview = output.find("sample")
                download = output.find("Downloading index bytes")
                if (
                    "\x1b[?1049h" not in output
                    or "\x1b[?1049l" not in output
                    or preview < 0
                    or download < 0
                    or preview >= download
                ):
                    raise RuntimeError(
                        "remote CLI did not show and restore a map preview before downloading: "
                        + repr(output)
                    )
                print(
                    "PASS: remote CLI previews the map before the final snapshot download"
                )
                terminal = PtyProcess.spawn(
                    subprocess.list2cmdline(
                        [
                            str(binary),
                            "--indexed",
                            "--server",
                            address,
                            "--metric",
                            "apparent",
                            "--glyphs",
                            "utf8",
                            str(selected),
                        ]
                    ),
                    dimensions=(35, 100),
                    backend=Backend.ConPTY,
                    env={**os.environ, "TERM": "xterm-256color"},
                )
                interrupted = queue.Queue()
                threading.Thread(
                    target=read_terminal, args=(terminal, interrupted), daemon=True
                ).start()
                captured = ""
                deadline = time.monotonic() + 10
                while "\x1b[?1049h" not in captured and time.monotonic() < deadline:
                    try:
                        chunk = interrupted.get(timeout=0.1)
                    except queue.Empty:
                        continue
                    if chunk is None:
                        raise RuntimeError(
                            "remote CLI exited before its interrupt test"
                        )
                    captured += chunk
                if "\x1b[?1049h" not in captured:
                    raise TimeoutError(
                        "remote CLI did not open its preview before interrupt"
                    )
                terminal.sendintr()
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline:
                    try:
                        chunk = interrupted.get(timeout=0.1)
                    except queue.Empty:
                        continue
                    if chunk is None:
                        break
                    captured += chunk
                if terminal.isalive() or "\x1b[?1049l" not in captured:
                    raise RuntimeError(
                        "remote CLI did not restore its screen on interrupt"
                    )
                print("PASS: interrupt restores the remote CLI preview screen")
            if no_scoped:
                if "\x1b[?1049h" not in output or "\x1b[?1049l" not in output:
                    raise RuntimeError(
                        "scoped preview did not restore the screen before legacy fallback"
                    )
                print(
                    "PASS: scoped CLI preview falls back when scoped snapshots are unavailable"
                )
            if race and (
                len(scoped_statuses) < 2
                or ("--revision-race" in sys.argv[2:] and 409 not in scoped_statuses)
                or (busy and scoped_statuses[:4] != [409, 409, 409, 200])
            ):
                raise RuntimeError(
                    f"client did not retry the changed revision: {scoped_statuses}"
                )
            if race:
                print(
                    "PASS: a changed revision is retried before presenting indexed output"
                )

            # Hold an exclusive rollback-journal lock briefly to make a real
            # local index read slow enough to observe without a large fixture.
            server.terminate()
            server.wait(timeout=5)
            server = None
            database = temp / "state" / "index.sqlite3"
            connection = sqlite3.connect(database, timeout=5, isolation_level=None)
            try:
                mode = connection.execute("PRAGMA journal_mode=DELETE").fetchone()[0]
                if mode.lower() != "delete":
                    raise RuntimeError(f"could not prepare fixture lock: {mode}")
                for tui in (True, False):
                    connection.execute("BEGIN EXCLUSIVE")
                    command = [
                        str(binary),
                        "--indexed",
                        "--index-file",
                        str(database),
                        "--metric",
                        "apparent",
                        "--glyphs",
                        "utf8",
                        str(root),
                    ]
                    if tui:
                        command.insert(1, "--tui")
                    terminal = PtyProcess.spawn(
                        subprocess.list2cmdline(command),
                        dimensions=(35, 100),
                        backend=Backend.ConPTY,
                    )
                    events = queue.Queue()
                    threading.Thread(
                        target=read_terminal, args=(terminal, events), daemon=True
                    ).start()
                    screen = pyte.Screen(100, 35)
                    stream = pyte.Stream(screen)
                    frames = set()
                    output = ""
                    deadline = time.monotonic() + 4
                    while time.monotonic() < deadline and len(frames) < 2:
                        try:
                            text = events.get(timeout=0.1)
                        except queue.Empty:
                            continue
                        if text is None:
                            raise RuntimeError(
                                "local index client exited while the index was locked"
                            )
                        output += text
                        stream.feed(text)
                        display = "\n".join(screen.display) if tui else output
                        frames.update(
                            re.findall(
                                r"Loading index\s+\d+/\?\s+([·►◄● ]{4})", display
                            )
                        )
                    connection.execute("COMMIT")
                    if len(frames) < 2:
                        raise TimeoutError(
                            f"local index loading did not animate: {frames}"
                        )
                    deadline = time.monotonic() + 15
                    while time.monotonic() < deadline:
                        display = "\n".join(screen.display) if tui else output
                        if expected_size in display:
                            break
                        try:
                            text = events.get(timeout=0.1)
                        except queue.Empty:
                            continue
                        if text is None:
                            raise RuntimeError(
                                "local index client exited before displaying data"
                            )
                        output += text
                        stream.feed(text)
                    else:
                        raise TimeoutError(
                            "local index client did not display indexed data"
                        )
                    if tui:
                        terminal.terminate(force=True)
                    else:
                        deadline = time.monotonic() + 5
                        while terminal.isalive() and time.monotonic() < deadline:
                            time.sleep(0.05)
                        if terminal.isalive() or terminal.exitstatus != 0:
                            raise RuntimeError(
                                f"local CLI failed: {terminal.exitstatus}"
                            )
                print(
                    "PASS: local TUI and CLI index loading animate before displaying data"
                )
            finally:
                connection.close()
        finally:
            if terminal and terminal.isalive():
                terminal.terminate(force=True)
            if proxy:
                proxy.shutdown()
                proxy.server_close()
            if server:
                server.terminate()
                try:
                    server.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait()


if __name__ == "__main__":
    main()
