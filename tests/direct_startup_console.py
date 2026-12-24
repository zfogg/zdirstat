# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Verify CLI progress against a starting direct-MFT service over HTTP."""

import json
import os
import pathlib
import queue
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pyte

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-direct-loading-") as temporary:
        root = pathlib.Path(temporary).resolve()
        if os.name == "nt":
            wire_root = (
                "utf16le:" + str(root).encode("utf-16-le", "surrogatepass").hex()
            )
        else:
            wire_root = "unix:" + os.fsencode(root).hex()
        requests = []
        state = {"phase": "starting"}

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.command, self.path))
                if self.path != "/v2/mft/roots":
                    self.send_error(404)
                    return
                data = json.dumps(
                    [
                        {
                            "root": wire_root,
                            "instance": "0123456789abcdef0123456789abcdef",
                            "provisional": True,
                            "startup": {
                                "phase": state["phase"],
                                "entries_inspected": 37,
                                "continuity": "observed",
                            },
                        }
                    ]
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_POST(self):
                requests.append((self.command, self.path))
                self.send_error(404)

            def log_message(self, *_):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        terminal = spawn_terminal(
            [
                str(binary),
                "--server",
                f"http://127.0.0.1:{server.server_port}",
                "--indexed=true",
                "--glyphs",
                "utf8",
                str(root),
            ]
        )
        events = queue.Queue()

        def read_terminal():
            try:
                while chunk := terminal.read(65536):
                    events.put(chunk)
            except (EOFError, OSError):
                pass
            finally:
                events.put(None)

        threading.Thread(target=read_terminal, daemon=True).start()
        screen = pyte.Screen(100, 35)
        stream = pyte.Stream(screen)
        deadline = time.monotonic() + 8
        saw_progress = False
        try:
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError(
                        "CLI exited before reporting direct-MFT startup failure"
                    )
                stream.feed(chunk)
                text = "\n".join(screen.display)
                if not saw_progress and "Checking server MFT root entries 37/?" in text:
                    saw_progress = True
                    state["phase"] = "failed"
                if saw_progress and "direct MFT root is unavailable" in text:
                    assert all(method == "GET" for method, _ in requests), requests
                    exit_deadline = time.monotonic() + 3
                    while terminal.isalive() and time.monotonic() < exit_deadline:
                        time.sleep(0.02)
                    assert not terminal.isalive(), (
                        "CLI did not exit after the source failed"
                    )
                    assert terminal.exitstatus not in (None, 0), terminal.exitstatus
                    print("PASS: CLI displays direct-MFT startup progress and failure")
                    return
            raise TimeoutError(
                "CLI did not show direct-MFT startup progress and failure"
            )
        finally:
            if os.name != "nt" or terminal.isalive():
                try:
                    terminal.terminate(force=True)
                except (PermissionError, ProcessLookupError):
                    if terminal.isalive():
                        raise
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)


if __name__ == "__main__":
    main()
