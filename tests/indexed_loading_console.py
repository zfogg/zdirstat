# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Check that a slow existing-index lookup displays the TUI before completing."""

import http.server
import json
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time

import pyte
from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-loading-console-") as temporary:
        root = pathlib.Path(temporary).resolve()
        path = "utf16le:" + str(root).encode("utf-16-le").hex()
        release = threading.Event()
        requested = threading.Event()
        refresh_requested = threading.Event()
        posts = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_GET(self):
                if self.path == "/v2/mft/roots":
                    if "--block-probe" in sys.argv[2:] or "--direct" in sys.argv[2:]:
                        requested.set()
                        if not release.wait(10):
                            return
                    body = (
                        [
                            {
                                "root": path,
                                "instance": "a" * 32,
                                "provisional": True,
                                "startup": {
                                    "phase": "starting",
                                    "entries_inspected": 0,
                                },
                            }
                        ]
                        if "--direct" in sys.argv[2:]
                        else []
                    )
                elif self.path == "/v1/status":
                    requested.set()
                    if not release.wait(10):
                        return
                    body = {
                        "pid": 1,
                        "watermark": 0,
                        "roots": [
                            {
                                "root": path,
                                "configured": True,
                                "revision": 0,
                                "reference_at": None,
                            }
                        ],
                        "progress": [],
                    }
                else:
                    self.send_error(404)
                    return
                data = json.dumps(body).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                try:
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                    pass  # The TUI may cancel the intentionally blocked lookup.

            def do_POST(self):
                if "--on-demand" in sys.argv[2:]:
                    self.rfile.read(int(self.headers.get("Content-Length", "0")))
                    if self.path == "/v1/directory":
                        status, body = (
                            503,
                            {"code": "first_scan", "message": "first scan pending"},
                        )
                    elif self.path == "/v1/snapshot":
                        status, body = 200, {"watermark": 0, "snapshot": None}
                    elif self.path == "/v1/refresh":
                        posts.append(self.path)
                        refresh_requested.set()
                        status, body = 200, "queued"
                    else:
                        self.send_error(404)
                        return
                    data = json.dumps(body).encode()
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                    return
                posts.append(self.path)
                self.send_error(500)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        terminal = None
        try:
            endpoint = f"http://127.0.0.1:{server.server_port}"
            command = [
                str(binary),
                "--tui",
                "--indexed",
                "--server",
                endpoint,
                str(root),
            ]
            if "--live" in sys.argv[2:]:
                command.remove("--indexed")
            if "--refresh" in sys.argv[2:]:
                command.append("--refresh-index")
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
            deadline = time.monotonic() + 5
            while "Loading index from server 0/?" not in "\n".join(screen.display):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        "loading screen did not appear before the lookup completed"
                    )
                try:
                    text = events.get(timeout=remaining)
                except queue.Empty as error:
                    raise TimeoutError(
                        "loading screen did not appear:\n" + "\n".join(screen.display)
                    ) from error
                if text is None:
                    raise RuntimeError("TUI exited before the loading screen appeared")
                stream.feed(text)
            if not requested.wait(2) or release.is_set():
                raise RuntimeError(
                    "loading screen was not displayed during the blocked lookup"
                )
            initial_line = next(
                line
                for line in screen.display
                if "Loading index from server 0/?" in line
            )
            deadline = time.monotonic() + 2
            while True:
                current_line = next(
                    (
                        line
                        for line in screen.display
                        if "Loading index from server 0/?" in line
                    ),
                    None,
                )
                if current_line is not None and current_line != initial_line:
                    break
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        "loading animation did not advance during the blocked lookup"
                    )
                try:
                    text = events.get(timeout=remaining)
                except queue.Empty as error:
                    raise TimeoutError("loading animation did not advance") from error
                if text is None:
                    raise RuntimeError("TUI exited while the lookup was blocked")
                stream.feed(text)
            cancelling = "--cancel" in sys.argv[2:]
            if "--on-demand" in sys.argv[2:]:
                if "--live" not in sys.argv[2:]:
                    raise RuntimeError("--on-demand requires --live")
                release.set()
                if not refresh_requested.wait(5):
                    raise TimeoutError(
                        "live TUI did not request an on-demand first scan"
                    )
                cancelling = True
            if "--direct" in sys.argv[2:]:
                release.set()
                deadline = time.monotonic() + 5
                while "Checking server MFT root entries" not in "\n".join(
                    screen.display
                ):
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise TimeoutError("direct MFT loading view did not appear")
                    try:
                        text = events.get(timeout=remaining)
                    except queue.Empty as error:
                        raise TimeoutError(
                            "direct view missing:\n" + "\n".join(screen.display)
                        ) from error
                    if text is None:
                        raise RuntimeError(
                            "TUI exited before the direct MFT loading view"
                        )
                    stream.feed(text)
                cancelling = True
            if cancelling:
                terminal.write("q")
            else:
                release.set()
            deadline = time.monotonic() + 5
            while terminal.isalive() and time.monotonic() < deadline:
                time.sleep(0.05)
            if terminal.isalive() or terminal.exitstatus is None:
                raise RuntimeError("TUI did not exit while the lookup was pending")
            if cancelling and terminal.exitstatus != 0:
                raise RuntimeError(
                    f"cancelling the lookup failed: {terminal.exitstatus}"
                )
            if not cancelling and terminal.exitstatus == 0:
                raise RuntimeError("unready index did not exit with an error")
            if posts and "--on-demand" not in sys.argv[2:]:
                raise RuntimeError(f"existing-only TUI issued write requests: {posts}")
            print(
                "PASS: TUI renders loading before the remote lookup completes"
                + (" and cancels on quit" if cancelling else "")
            )
        finally:
            release.set()
            if terminal is not None and terminal.isalive():
                terminal.terminate(force=True)
            server.shutdown()
            server.server_close()
            worker.join()


if __name__ == "__main__":
    main()
