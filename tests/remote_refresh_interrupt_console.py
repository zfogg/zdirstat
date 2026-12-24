# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Interrupt an indexed refresh while the server's scope lookup is pending."""

import http.server
import os
from pathlib import Path
import queue
import sys
import tempfile
import threading
import time
import urllib.request

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal
from remote_cli_preview_console import read_terminal


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    waiting = threading.Event()
    release = threading.Event()

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_GET(self):
            if self.path == "/v1/status":
                waiting.set()
                release.wait(10)
                body = b"{}"
            elif self.path == "/v2/mft/roots":
                body = b"[]"
            else:
                self.send_error(404)
                return
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    terminal = None
    try:
        with tempfile.TemporaryDirectory(prefix="zdirstat-refresh-interrupt-") as root:
            endpoint = f"http://127.0.0.1:{server.server_port}"
            command = [
                str(binary),
                "--indexed",
                "--refresh-index",
                "--server",
                endpoint,
                root,
            ]
            terminal = spawn_terminal(command, {**os.environ, "TERM": "xterm-256color"})
            events = queue.Queue()
            threading.Thread(
                target=read_terminal, args=(terminal, events), daemon=True
            ).start()
            if not waiting.wait(10):
                raise TimeoutError("refresh scope lookup did not reach the server")
            if os.name == "nt":
                terminal.sendintr()
            else:
                terminal.write("\x03")
            deadline = time.monotonic() + 5
            while terminal.isalive() and time.monotonic() < deadline:
                time.sleep(0.05)
            if terminal.isalive() or terminal.exitstatus != 130:
                raise RuntimeError(
                    f"interrupted refresh did not exit 130: {terminal.exitstatus}"
                )
            if release.is_set():
                raise RuntimeError("scope lookup was released before the client exited")
            release.set()
            with urllib.request.urlopen(
                endpoint + "/v2/mft/roots", timeout=2
            ) as response:
                if response.read() != b"[]":
                    raise RuntimeError("server failed after client interruption")
            print(
                "PASS: pending refresh lookup cancels and the server remains responsive"
            )
    finally:
        release.set()
        if terminal is not None and terminal.isalive():
            terminal.terminate(force=True)
        server.shutdown()
        server.server_close()


if __name__ == "__main__":
    main()
