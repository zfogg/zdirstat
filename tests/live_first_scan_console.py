# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Exercise TUI previews during a real service's first, paced scan."""

import codecs
import contextlib
import json
import os
import pathlib
import queue
import re
import select
import socket
import socketserver
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

import pyte

if os.name == "nt":
    from winpty import Backend, PtyProcess
else:
    import fcntl
    import pty
    import struct
    import termios


def spawn_terminal(args, environment=None):
    if os.name == "nt":
        return PtyProcess.spawn(
            subprocess.list2cmdline(args),
            env=environment,
            dimensions=(35, 100),
            backend=Backend.ConPTY,
        )
    return UnixTerminal(args, environment)


class UnixTerminal:
    def __init__(self, args, environment=None):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 35, 100, 0, 0))

        environment = os.environ.copy() if environment is None else environment.copy()
        environment["TERM"] = "xterm-256color"
        launcher = (
            "import fcntl,os,sys,termios; "
            "fcntl.ioctl(0,termios.TIOCSCTTY,0); "
            "os.execvpe(sys.argv[1],sys.argv[1:],os.environ)"
        )
        try:
            self.process = subprocess.Popen(
                [sys.executable, "-c", launcher, *args],
                stdin=slave,
                stdout=slave,
                stderr=slave,
                start_new_session=True,
                env=environment,
            )
        finally:
            os.close(slave)
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")

    def read(self, size):
        while True:
            data = os.read(self.master, size)
            text = self.decoder.decode(data, final=not data)
            if text or not data:
                return text

    def isalive(self):
        return self.process.poll() is None

    @property
    def pid(self):
        return self.process.pid

    @property
    def exitstatus(self):
        return self.process.poll()

    def write(self, text):
        os.write(self.master, text.encode("utf-8"))

    def terminate(self, force=False):
        if self.isalive():
            self.process.kill() if force else self.process.terminate()
        self.process.wait(timeout=10)
        os.close(self.master)


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-live-first-") as temporary:
        base = pathlib.Path(temporary)
        root = base / "root"
        root.mkdir()
        selected = root / "selected" if "--subdirectory" in sys.argv[2:] else root
        selected.mkdir(exist_ok=True)
        if selected != root:
            (root / "outside-only.bin").write_bytes(b"x" * (2 * 1024 * 1024))
        (selected / "a-leader.bin").write_bytes(b"x" * (1024 * 1024))
        small = "--small" in sys.argv[2:]
        scan_method = "mft" if "--mft-fallback" in sys.argv[2:] else "walk"
        for number in range(96 if small else 250):
            size = 64 * 1024 if number < 16 else 1
            (selected / f"file-{number:04}.txt").write_bytes(b"x" * size)
        environment = os.environ.copy()
        environment["ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND"] = "12" if small else "30"
        separate = "--separate" in sys.argv[2:]
        restart_indexer = "--restart-indexer" in sys.argv[2:]
        cli_catch_up = "--cli-catch-up" in sys.argv[2:]
        hold_preview = "--hold-preview-until-catch-up" in sys.argv[2:]
        if restart_indexer and not separate:
            raise ValueError("--restart-indexer requires --separate")
        if hold_preview and not restart_indexer:
            raise ValueError("--hold-preview-until-catch-up requires --restart-indexer")
        if cli_catch_up and not restart_indexer:
            raise ValueError("--cli-catch-up requires --restart-indexer")
        database = base / "index.sqlite3"
        indexer = None
        server = None
        indexer_args = [
            str(binary),
            "index",
            "--scan-method",
            scan_method,
            "--root",
            str(root),
            "--index-file",
            str(database),
            "--data-dir",
            str(base / "state"),
        ]
        if separate:
            indexer = subprocess.Popen(
                indexer_args,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env=environment,
            )
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                try:
                    with contextlib.closing(
                        sqlite3.connect(f"file:{database.as_posix()}?mode=ro", uri=True)
                    ) as connection:
                        if connection.execute(
                            "SELECT 1 FROM sqlite_master WHERE name='entries'"
                        ).fetchone():
                            break
                except sqlite3.Error:
                    pass
                if indexer.poll() is not None:
                    raise RuntimeError(f"indexer exited: {indexer.returncode}")
                time.sleep(0.05)
            else:
                indexer.terminate()
                indexer.wait(timeout=10)
                raise TimeoutError("index database was not initialized")
        server_args = (
            [str(binary), "server", "--port", "0", "--index-file", str(database)]
            if separate
            else [
                str(binary),
                "server",
                "--index",
                "--scan-method",
                scan_method,
                "--port",
                "0",
                "--root",
                str(root),
                "--data-dir",
                str(base / "state"),
            ]
        )
        server = subprocess.Popen(
            server_args,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=environment,
        )
        terminal = None
        cli_terminal = None
        proxy = None
        try:
            lines = queue.Queue()
            threading.Thread(
                target=lambda: [lines.put(line) for line in server.stdout], daemon=True
            ).start()
            deadline = time.monotonic() + 30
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
            if not endpoint:
                raise TimeoutError("server did not announce an endpoint")
            requests = queue.Queue()
            inject_conflict = "--inject-conflict" in sys.argv[2:]
            injected = threading.Event()
            disconnect_stream = "--disconnect-stream" in sys.argv[2:]
            disconnected = threading.Event()
            preview_reconnected = threading.Event()
            indexer_restarted = threading.Event()
            release_preview = threading.Event()
            hide_snapshot = threading.Event()
            cli_saw_catch_up = threading.Event()
            cli_finished = threading.Event()
            cli_capture = [""]
            injection_lock = threading.Lock()
            port = int(endpoint.rsplit(":", 1)[1])

            class Proxy(socketserver.BaseRequestHandler):
                def handle(self):
                    try:
                        with socket.create_connection(
                            ("127.0.0.1", port), timeout=5
                        ) as upstream:
                            upstream.settimeout(None)
                            first = self.request.recv(65536)
                            line = first.split(b"\r\n", 1)[0]
                            requests.put(line)
                            if hide_snapshot.is_set() and line.startswith(
                                b"POST /v1/snapshot "
                            ):
                                with urllib.request.urlopen(
                                    endpoint + "/v1/status", timeout=2
                                ) as response:
                                    status = json.load(response)
                                body = json.dumps(
                                    {"watermark": status["watermark"], "snapshot": None}
                                ).encode()
                                self.request.sendall(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: "
                                    + str(len(body)).encode()
                                    + b"\r\n\r\n"
                                    + body
                                )
                                return
                            with injection_lock:
                                should_inject = (
                                    (inject_conflict and not injected.is_set())
                                    or (
                                        disconnect_stream
                                        and not preview_reconnected.is_set()
                                    )
                                    or (
                                        restart_indexer
                                        and not indexer_restarted.is_set()
                                    )
                                    or (hold_preview and not release_preview.is_set())
                                ) and line.startswith(b"POST /v1/directory ")
                                if should_inject:
                                    injected.set()
                            if should_inject:
                                body = b'{"code":"watermark_changed","message":"fixture revision changed"}'
                                self.request.sendall(
                                    b"HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: "
                                    + str(len(body)).encode()
                                    + b"\r\n\r\n"
                                    + body
                                )
                                return
                            upstream.sendall(first)
                            with injection_lock:
                                should_disconnect = (
                                    disconnect_stream
                                    and not disconnected.is_set()
                                    and line.startswith(b"GET /v1/stream?")
                                    and b"preview=true" in line
                                )
                                if should_disconnect:
                                    disconnected.set()
                                elif (
                                    disconnect_stream
                                    and disconnected.is_set()
                                    and line.startswith(b"GET /v1/stream?")
                                    and b"preview=true" in line
                                ):
                                    preview_reconnected.set()
                            peers = (self.request, upstream)
                            while True:
                                readable, _, _ = select.select(peers, [], [], 10)
                                for source in readable:
                                    data = source.recv(65536)
                                    if not data:
                                        return
                                    (
                                        upstream
                                        if source is self.request
                                        else self.request
                                    ).sendall(data)
                                    if should_disconnect and source is upstream:
                                        return
                    except OSError:
                        return

            class ProxyServer(socketserver.ThreadingTCPServer):
                allow_reuse_address = True
                daemon_threads = True

            proxy = ProxyServer(("127.0.0.1", 0), Proxy)
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            client_endpoint = f"http://127.0.0.1:{proxy.server_address[1]}"
            terminal = spawn_terminal(
                [
                    str(binary),
                    "--tui",
                    "--server",
                    client_endpoint,
                    "--glyphs",
                    "utf8",
                    str(selected),
                ],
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
            saw_progress = False
            saw_partial = False
            handed_off = False
            restarted = False
            saw_catch_up = False
            captured = ""
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError(
                        "TUI exited during first scan:\n" + captured[-12000:]
                    )
                captured = (captured + chunk)[-12000:]
                stream.feed(chunk)
                text = "\n".join(screen.display)
                if hold_preview:
                    catch_up = re.search(r"Rechecking files\s+(\d+)/(\d+)", text)
                    if catch_up:
                        completed, found = map(int, catch_up.groups())
                        if completed > found or (
                            small and not saw_catch_up and completed >= 96
                        ):
                            raise AssertionError(
                                f"invalid catch-up counts {completed}/{found}; screen:\n{text}"
                            )
                        saw_catch_up = True
                else:
                    saw_catch_up |= "Rechecking" in text
                if saw_catch_up:
                    release_preview.set()
                saw_progress |= bool(re.search(r"Scanning files\s+\d+/\d+", text))
                if "a-leader" in text or re.search(r"file-\d{4}", text):
                    with urllib.request.urlopen(
                        endpoint + "/v1/status", timeout=2
                    ) as response:
                        status = json.load(response)
                    if any(
                        item["phase"] in ("queued", "scanning", "committing")
                        for item in status["progress"]
                    ):
                        saw_partial = True
                if restart_indexer and saw_progress and not restarted:
                    indexer.terminate()
                    indexer.wait(timeout=10)
                    detach_deadline = time.monotonic() + 8
                    while time.monotonic() < detach_deadline:
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=2
                        ) as response:
                            state = json.load(response)
                        if not any(item.get("configured") for item in state["roots"]):
                            break
                        time.sleep(0.1)
                    else:
                        raise TimeoutError(
                            "server did not detect indexer disconnection"
                        )
                    indexer = subprocess.Popen(
                        indexer_args,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        env=environment,
                    )
                    restarted = True
                    indexer_restarted.set()
                    if cli_catch_up:
                        bridge_deadline = time.monotonic() + 8
                        cli_root = None
                        while time.monotonic() < bridge_deadline:
                            with urllib.request.urlopen(
                                endpoint + "/v1/status", timeout=2
                            ) as response:
                                state = json.load(response)
                            configured = next(
                                (
                                    item
                                    for item in state["roots"]
                                    if item.get("configured")
                                ),
                                None,
                            )
                            if configured:
                                encoding, data = configured["root"].split(":", 1)
                                raw = bytes.fromhex(data)
                                cli_root = (
                                    raw.decode("utf-16-le")
                                    if encoding == "utf16le"
                                    else os.fsdecode(raw)
                                )
                                break
                            time.sleep(0.1)
                        if cli_root is None:
                            raise TimeoutError(
                                "indexer root was not advertised after restart"
                            )
                        hide_snapshot.set()
                        cli_terminal = spawn_terminal(
                            [
                                str(binary),
                                "--server",
                                client_endpoint,
                                "--glyphs",
                                "utf8",
                                cli_root,
                            ]
                        )

                        def read_cli(process):
                            output = ""
                            try:
                                while chunk := process.read(65536):
                                    output = (output + chunk)[-12000:]
                                    cli_capture[0] = output
                                    frames = set(
                                        re.findall(
                                            r"Rechecking files\s+\d+/\d+[^\r\n]*?\s{2}([·►◄● ]{4})",
                                            output,
                                        )
                                    )
                                    if len(frames) >= 2:
                                        cli_saw_catch_up.set()
                                        hide_snapshot.clear()
                            except (EOFError, OSError):
                                pass
                            finally:
                                cli_finished.set()

                        threading.Thread(
                            target=read_cli, args=(cli_terminal,), daemon=True
                        ).start()
                    deadline = time.monotonic() + 30
                if saw_progress and saw_partial and not handed_off:
                    if selected != root and "outside-only" in text:
                        raise AssertionError(
                            "subdirectory preview included an outside sibling"
                        )
                    if (
                        not re.search(r"Scanning files\s+\d+/\d+", text)
                        and "a-leader" in text
                    ):
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=2
                        ) as response:
                            status = json.load(response)
                        if any(
                            item["phase"] == "complete" for item in status["progress"]
                        ):
                            print(
                                "PASS: partial map hands off to the committed directory"
                            )
                            handed_off = True
                            (selected / "new-after-commit.bin").write_bytes(
                                b"x" * (4 * 1024 * 1024)
                            )
                            deadline = time.monotonic() + 15
                if handed_off and "new-after-commit" in text:
                    if cli_catch_up and not cli_saw_catch_up.wait(5):
                        raise AssertionError(
                            "CLI did not animate catch-up progress: " + cli_capture[0]
                        )
                    if cli_catch_up:
                        if not cli_finished.wait(5):
                            raise AssertionError(
                                "CLI did not finish after the snapshot was released"
                            )
                        code = (
                            cli_terminal.exitstatus
                            if os.name == "nt"
                            else cli_terminal.process.poll()
                        )
                        if (
                            code != 0
                            or "Area: " not in cli_capture[0]
                            or "file" not in cli_capture[0]
                        ):
                            raise AssertionError(
                                f"CLI did not render the indexed result (exit={code}): "
                                + cli_capture[0]
                            )
                    if "--expect-catch-up" in sys.argv[2:] and not saw_catch_up:
                        raise AssertionError(
                            "resumed scan never displayed its catch-up phase"
                        )
                    if hold_preview and not release_preview.is_set():
                        raise AssertionError("initial preview did not display catch-up")
                    if inject_conflict and not injected.is_set():
                        raise AssertionError(
                            "no directory request received the fixture conflict"
                        )
                    if restart_indexer and not restarted:
                        raise AssertionError("indexer was not restarted")
                    observed = []
                    while not requests.empty():
                        observed.append(requests.get_nowait())
                    if any(
                        line.startswith(b"POST /v1/refresh/force ") for line in observed
                    ):
                        raise AssertionError(
                            "initial view requested an extra forced scan"
                        )
                    if scan_method == "mft":
                        with urllib.request.urlopen(
                            endpoint + "/v2/mft/roots", timeout=2
                        ) as response:
                            direct_roots = json.load(response)
                        if direct_roots:
                            raise AssertionError(
                                f"expected walk fallback, but direct MFT roots remain: {direct_roots}"
                            )
                        print("PASS: requested MFT mode fell back to the walk indexer")
                    if disconnect_stream and (
                        not disconnected.is_set()
                        or sum(
                            line.startswith(b"GET /v1/stream?")
                            and b"preview=true" in line
                            for line in observed
                        )
                        < 2
                    ):
                        raise AssertionError(
                            f"preview stream did not reconnect after the injected disconnect: dropped={disconnected.is_set()} streams={[line for line in observed if b'/v1/stream?' in line]}"
                        )
                    print(
                        "PASS: committed view updates after a subsequent file creation"
                    )
                    print("PASS: initial view did not request a forced refresh")
                    if restarted:
                        print("PASS: first-scan view recovered after indexer restart")
                    if cli_catch_up:
                        print("PASS: CLI animated catch-up progress")
                    return
            try:
                with urllib.request.urlopen(
                    endpoint + "/v1/status", timeout=2
                ) as response:
                    final_status = json.load(response)
            except (OSError, ValueError) as error:
                final_status = str(error)
            raise TimeoutError(
                f"progress={saw_progress}, partial={saw_partial}, handoff={handed_off}, catch_up={saw_catch_up}, "
                f"indexer_exit={indexer.poll() if indexer else None}, status={final_status}:\n"
                + "\n".join(screen.display)
            )
        finally:
            if terminal and terminal.isalive():
                terminal.terminate(force=True)
            if cli_terminal and cli_terminal.isalive():
                cli_terminal.terminate(force=True)
            if proxy:
                proxy.shutdown()
                proxy.server_close()
            server.terminate()
            server.wait(timeout=10)
            if indexer:
                indexer.terminate()
                indexer.wait(timeout=10)


if __name__ == "__main__":
    main()
