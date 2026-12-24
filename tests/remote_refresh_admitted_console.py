# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Interrupt a client after a real service has admitted its forced refresh."""

import json
import os
from pathlib import Path
import queue
import select
import socket
import socketserver
import subprocess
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
    with tempfile.TemporaryDirectory(prefix="zdirstat-refresh-admitted-") as temporary:
        base = Path(temporary)
        root = base / "root"
        root.mkdir()
        (root / "sample.txt").write_text("fixture")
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
        release = threading.Event()
        admitted = threading.Event()
        try:
            lines = queue.Queue()
            threading.Thread(
                target=lambda: [lines.put(line) for line in server.stdout], daemon=True
            ).start()
            endpoint = None
            deadline = time.monotonic() + 15
            while endpoint is None and time.monotonic() < deadline:
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    if server.poll() is not None:
                        raise RuntimeError("fixture server exited")
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
            if endpoint is None:
                raise TimeoutError("fixture server did not start")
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
                raise TimeoutError("initial fixture scan did not complete")

            port = int(endpoint.rsplit(":", 1)[1])

            class Proxy(socketserver.BaseRequestHandler):
                def handle(self):
                    try:
                        with socket.create_connection(
                            ("127.0.0.1", port), timeout=5
                        ) as upstream:
                            upstream.settimeout(None)
                            peers = (self.request, upstream)
                            request_tail = b""
                            force_pending = False
                            response_header = b""
                            while True:
                                readable, _, _ = select.select(peers, [], [], 10)
                                if not readable:
                                    return
                                for source in readable:
                                    data = source.recv(65536)
                                    if not data:
                                        return
                                    if source is self.request:
                                        request_tail = (request_tail + data)[-8192:]
                                        if (
                                            b"POST /v1/refresh/force HTTP/1.1\r\n"
                                            in request_tail
                                        ):
                                            force_pending = True
                                            request_tail = b""
                                        upstream.sendall(data)
                                    elif force_pending:
                                        response_header += data
                                        if b"\r\n\r\n" not in response_header:
                                            continue
                                        if not response_header.startswith(
                                            (b"HTTP/1.1 200", b"HTTP/1.1 202")
                                        ):
                                            raise RuntimeError(
                                                f"refresh admission failed: {response_header[:200]!r}"
                                            )
                                        admitted.set()
                                        release.wait(10)
                                        return
                                    else:
                                        self.request.sendall(data)
                    except (OSError, ConnectionError):
                        return

            class ProxyServer(socketserver.ThreadingTCPServer):
                allow_reuse_address = True
                daemon_threads = True

            proxy = ProxyServer(("127.0.0.1", 0), Proxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            address = f"http://127.0.0.1:{proxy.server_address[1]}"
            terminal = spawn_terminal(
                [
                    str(binary),
                    "--indexed",
                    "--refresh-index",
                    "--server",
                    address,
                    str(root),
                ],
                {**os.environ, "TERM": "xterm-256color"},
            )
            events = queue.Queue()
            threading.Thread(
                target=read_terminal, args=(terminal, events), daemon=True
            ).start()
            if not admitted.wait(15):
                raise TimeoutError("service did not admit the forced refresh")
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
            with urllib.request.urlopen(endpoint + "/v1/status", timeout=2) as response:
                if "watermark" not in json.load(response):
                    raise RuntimeError(
                        "service status unavailable after client interruption"
                    )
            print(
                "PASS: client interruption after refresh admission leaves service responsive"
            )
        finally:
            release.set()
            if terminal is not None and terminal.isalive():
                terminal.terminate(force=True)
            if proxy is not None:
                proxy.shutdown()
                proxy.server_close()
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)


if __name__ == "__main__":
    main()
