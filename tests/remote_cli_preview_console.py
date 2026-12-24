# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Exercise a paged CLI preview and terminal restoration with real processes."""

import http.server
import json
import os
from pathlib import Path
import queue
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def read_terminal(terminal, output):
    try:
        while chunk := terminal.read(65536):
            output.put(chunk)
    except (EOFError, OSError):
        pass
    finally:
        output.put(None)


def read_until(events, text, needle, deadline):
    while needle not in text and time.monotonic() < deadline:
        try:
            chunk = events.get(timeout=0.1)
        except queue.Empty:
            continue
        if chunk is None:
            break
        text += chunk
    return text


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    scoped = "--scoped" in sys.argv[2:]
    with tempfile.TemporaryDirectory(prefix="zdirstat-cli-preview-") as temporary:
        base = Path(temporary)
        root = base / "root"
        root.mkdir()
        (root / "sample.txt").write_bytes(b"x" * 32)
        (root / "nested").mkdir()
        (root / "nested" / "late.txt").write_bytes(b"z")
        if scoped:
            (root / "outside-only.bin").write_bytes(b"outside")
            (root / "nested" / "sample.txt").write_bytes(b"x" * 32)
            (root / "nested" / "inner").mkdir()
            (root / "nested" / "inner" / "leaf.txt").write_bytes(b"z")
        selected = root / "nested" if scoped else root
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
        )
        proxy = None
        terminal = None
        change_on_snapshot = threading.Event()
        snapshot_pending = threading.Event()
        try:
            lines = queue.Queue()

            def read_server():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_server, daemon=True).start()
            endpoint = None
            deadline = time.monotonic() + 15
            while endpoint is None and time.monotonic() < deadline:
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    if server.poll() is not None:
                        raise RuntimeError(f"server exited: {server.returncode}")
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
                    if any(
                        p["phase"] == "complete"
                        for p in json.load(response)["progress"]
                    ):
                        break
                time.sleep(0.05)
            else:
                raise TimeoutError("fixture index did not complete")

            class Proxy(http.server.BaseHTTPRequestHandler):
                def log_message(self, *_args):
                    pass

                def handle(self):
                    try:
                        super().handle()
                    except (
                        ConnectionResetError,
                        ConnectionAbortedError,
                        BrokenPipeError,
                    ):
                        pass  # The interruption case can close an idle keep-alive socket.

                def forward(self):
                    body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    if self.path in ("/v1/snapshot", "/v1/scoped-snapshot"):
                        snapshot_pending.set()
                        time.sleep(1)
                        if change_on_snapshot.is_set() and self.path == (
                            "/v1/scoped-snapshot" if scoped else "/v1/snapshot"
                        ):
                            change_on_snapshot.clear()
                            with urllib.request.urlopen(
                                endpoint + "/v1/status", timeout=2
                            ) as response:
                                before = json.load(response)["watermark"]
                            (selected / "sample.txt").write_bytes(b"y" * 64)
                            deadline = time.monotonic() + 10
                            while time.monotonic() < deadline:
                                with urllib.request.urlopen(
                                    endpoint + "/v1/status", timeout=2
                                ) as response:
                                    if json.load(response)["watermark"] > before:
                                        break
                                time.sleep(0.05)
                            else:
                                raise TimeoutError("fixture change did not commit")
                    request = urllib.request.Request(
                        endpoint + self.path,
                        data=body if self.command == "POST" else None,
                        headers={"Content-Type": "application/json"},
                        method=self.command,
                    )
                    try:
                        response = urllib.request.urlopen(request, timeout=5)
                    except urllib.error.HTTPError as error:
                        response = error
                    with response:
                        data = response.read()
                        try:
                            self.send_response(response.status)
                            self.send_header("Content-Type", "application/json")
                            self.send_header("Content-Length", str(len(data)))
                            self.end_headers()
                            self.wfile.write(data)
                        except (
                            BrokenPipeError,
                            ConnectionResetError,
                            ConnectionAbortedError,
                        ):
                            pass

                do_GET = forward
                do_POST = forward

            proxy = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Proxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            address = f"http://127.0.0.1:{proxy.server_port}"
            command = [
                str(binary),
                "--server",
                address,
                "--indexed",
                "--color",
                "never",
                "--metric",
                "apparent",
                "--glyphs",
                "utf8",
                str(selected),
            ]
            environment = {**os.environ, "TERM": "xterm-256color"}
            for interrupt in (False, True):
                snapshot_pending.clear()
                terminal = spawn_terminal(command, environment)
                events = queue.Queue()
                threading.Thread(
                    target=read_terminal, args=(terminal, events), daemon=True
                ).start()
                output = read_until(events, "", "\x1b[?1049h", time.monotonic() + 10)
                if "\x1b[?1049h" not in output:
                    raise RuntimeError(f"preview did not open: {output!r}")
                if interrupt:
                    if not snapshot_pending.wait(timeout=10):
                        raise RuntimeError(
                            "no snapshot request was pending at interruption"
                        )
                    if os.name == "nt":
                        terminal.sendintr()
                    else:
                        terminal.write("\x03")
                output = read_until(
                    events, output, "\x1b[?1049l", time.monotonic() + 10
                )
                if "\x1b[?1049l" not in output:
                    raise RuntimeError(
                        f"preview did not restore the screen: {output!r}"
                    )
                deadline = time.monotonic() + 5
                while terminal.isalive() and time.monotonic() < deadline:
                    time.sleep(0.05)
                if terminal.isalive() or terminal.exitstatus != (
                    130 if interrupt else 0
                ):
                    raise RuntimeError(f"unexpected CLI exit: {terminal.exitstatus}")
                if not interrupt and (
                    "sample" not in output or output.count("\x1b[2J") < 2
                ):
                    raise RuntimeError(
                        f"the partial map did not show multiple pages: {output!r}"
                    )
                if scoped and "outside-only" in output:
                    raise RuntimeError(
                        "scoped preview included an entry outside the selected directory"
                    )
                terminal = None
            change_on_snapshot.set()
            terminal = spawn_terminal(command, environment)
            events = queue.Queue()
            threading.Thread(
                target=read_terminal, args=(terminal, events), daemon=True
            ).start()
            output = read_until(events, "", "\x1b[?1049l", time.monotonic() + 15)
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    if not terminal.isalive():
                        break
                    continue
                if chunk is None:
                    break
                output += chunk
            if scoped:
                if (
                    terminal.isalive()
                    or terminal.exitstatus != 0
                    or "66 B" not in output
                    or output.count("\x1b[2J") < 3
                    or "\x1b[?1049l" not in output
                ):
                    raise RuntimeError(
                        f"changed scoped revision was not retried cleanly: {output!r}"
                    )
            elif (
                terminal.isalive()
                or terminal.exitstatus == 0
                or "\x1b[?1049h" not in output
                or "\x1b[?1049l" not in output
                or "remote index changed while loading" not in output
            ):
                raise RuntimeError(
                    f"changed revision was not rejected cleanly: {output!r}"
                )
            terminal = None
            redirected = subprocess.run(
                command, capture_output=True, text=True, timeout=15
            )
            if (
                redirected.returncode != 0
                or ("66 B" if scoped else "65 B") not in redirected.stdout
                or "\x1b" in redirected.stdout
            ):
                raise RuntimeError(f"redirected output changed: {redirected!r}")
            print(
                "PASS: paged CLI preview restores the terminal and preserves redirected output"
            )
        finally:
            if terminal and terminal.isalive():
                terminal.terminate(force=True)
            if proxy:
                proxy.shutdown()
                proxy.server_close()
            server.terminate()
            server.wait(timeout=5)


if __name__ == "__main__":
    main()
