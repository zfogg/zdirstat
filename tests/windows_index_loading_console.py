# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Exercise existing-index TUI loading through a delayed loopback proxy."""

import http.server
import json
import pathlib
import queue
import re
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
        (root / "sample.txt").write_bytes(b"x" * 32)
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

            class SlowProxy(http.server.BaseHTTPRequestHandler):
                def log_message(self, *_args):
                    pass

                def forward(self):
                    body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    time.sleep(0.4)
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
                        self.send_response(response.status)
                        self.send_header(
                            "Content-Type",
                            response.headers.get("Content-Type", "application/json"),
                        )
                        self.send_header("Content-Length", str(len(data)))
                        self.end_headers()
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
                        str(root),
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
                        str(root),
                    ]
                ),
                dimensions=(35, 100),
                backend=Backend.ConPTY,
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
            if (
                terminal.isalive()
                or terminal.exitstatus != 0
                or len(frames) < 2
                or "32 B" not in output
            ):
                raise RuntimeError(
                    f"remote CLI loading failed: exit={terminal.exitstatus}, frames={frames}, output={output!r}"
                )
            print("PASS: remote CLI loading animates before its indexed output")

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
                        if "32 B" in display:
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
