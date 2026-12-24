# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0"]
# ///
"""Check live versus read-only TUI refresh admission for an indexed subdirectory."""

import pathlib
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
import json

from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-live-subdir-") as temporary:
        base = pathlib.Path(temporary)
        root = base / "root"
        child = root / "selected"
        child.mkdir(parents=True)
        (child / "example.txt").write_text("example")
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
        terminal = None
        proxy = None
        try:
            lines = queue.Queue()
            threading.Thread(
                target=lambda: [lines.put(line) for line in server.stdout], daemon=True
            ).start()
            deadline = time.monotonic() + 15
            endpoint = None
            while time.monotonic() < deadline:
                try:
                    line = lines.get(timeout=0.2)
                except queue.Empty:
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
                    break
            if not endpoint:
                raise TimeoutError("server did not start")
            while time.monotonic() < deadline:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    if any(
                        item["phase"] == "complete"
                        for item in json.load(response)["progress"]
                    ):
                        break
                time.sleep(0.1)
            else:
                raise TimeoutError("index did not finish")

            observed = queue.Queue()
            port = int(endpoint.rsplit(":", 1)[1])

            class Proxy(socketserver.BaseRequestHandler):
                def handle(self):
                    with socket.create_connection(
                        ("127.0.0.1", port), timeout=5
                    ) as upstream:
                        upstream.settimeout(None)
                        first = self.request.recv(65536)
                        observed.put(first.split(b"\r\n", 1)[0])
                        upstream.sendall(first)
                        peers = (self.request, upstream)
                        while True:
                            readable, _, _ = select.select(peers, [], [], 10)
                            if not readable:
                                continue
                            for source in readable:
                                try:
                                    data = source.recv(65536)
                                except OSError:
                                    return
                                if not data:
                                    return
                                (
                                    upstream if source is self.request else self.request
                                ).sendall(data)

            class Server(socketserver.ThreadingTCPServer):
                allow_reuse_address = True
                daemon_threads = True

            proxy = Server(("127.0.0.1", 0), Proxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            address = f"http://127.0.0.1:{proxy.server_address[1]}"
            for indexed in (True, False):
                args = [
                    str(binary),
                    "--tui",
                    *(["--indexed"] if indexed else []),
                    "--server",
                    address,
                    str(child),
                ]
                terminal = PtyProcess.spawn(
                    subprocess.list2cmdline(args),
                    dimensions=(35, 100),
                    backend=Backend.ConPTY,
                )
                threading.Thread(
                    target=lambda p: _drain(p), args=(terminal,), daemon=True
                ).start()
                found = False
                subscribed = False
                end = time.monotonic() + (4 if indexed else 12)
                while time.monotonic() < end:
                    if not terminal.isalive():
                        raise RuntimeError("TUI exited before refresh check")
                    try:
                        line = observed.get(timeout=0.1)
                    except queue.Empty:
                        continue
                    if line.startswith(b"GET /v1/stream?"):
                        subscribed = True
                    if line.startswith(b"POST /v1/refresh "):
                        found = True
                        break
                terminal.terminate(force=True)
                terminal = None
                if not subscribed:
                    raise AssertionError(
                        f"indexed={indexed}: TUI never subscribed to the stream"
                    )
                if found == indexed:
                    raise AssertionError(
                        f"indexed={indexed}: unexpected refresh admission {found}"
                    )
                print(
                    f"PASS: {'read-only' if indexed else 'live'} subdirectory refresh admission"
                )
        finally:
            if terminal:
                terminal.terminate(force=True)
            if proxy:
                proxy.shutdown()
                proxy.server_close()
            server.terminate()
            server.wait(timeout=10)


def _drain(process):
    try:
        while process.read(65536):
            pass
    except (EOFError, OSError):
        pass


if __name__ == "__main__":
    main()
