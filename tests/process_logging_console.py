# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Exercise CLI and TUI PID-specific logs using real processes."""

import os
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time

import pyte

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def wait_for_log(path, process_running):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        if path.is_file() and "started:" in path.read_text(encoding="utf-8"):
            return
        if not process_running():
            break
        time.sleep(0.05)
    raise RuntimeError(f"process did not write its expected log: {path}")


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-process-logs-") as temporary:
        temporary = pathlib.Path(temporary)
        root = temporary / "root"
        root.mkdir()
        log_home = temporary / "log-home"
        log_home.mkdir()
        environment = os.environ.copy()
        if os.name == "nt":
            environment["TEMP"] = environment["TMP"] = str(log_home)
            logs = log_home / "zdirstat"
        else:
            environment["XDG_STATE_HOME"] = str(log_home)
            logs = log_home / "zdirstat" / "logs"
        (root / "sample.txt").write_text("fixture", encoding="utf-8")
        common = ["--indexed=false", "--scan-method", "walk", str(root)]
        cli = subprocess.Popen(
            [str(binary), *common],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            env=environment,
        )
        try:
            code = cli.wait(timeout=15)
            if code:
                raise RuntimeError(
                    f"CLI failed: {cli.stderr.read().decode(errors='replace')}"
                )
            cli_log = logs / f"cli.{cli.pid}.log"
            wait_for_log(cli_log, lambda: False)
            if "completed: success" not in cli_log.read_text(encoding="utf-8"):
                raise RuntimeError(f"CLI did not record successful exit in {cli_log}")
        finally:
            if cli.poll() is None:
                cli.kill()
                cli.wait()

        terminal = spawn_terminal([str(binary), "--tui", *common], environment)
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
        try:
            tui_log = logs / f"tui.{terminal.pid}.log"
            wait_for_log(tui_log, terminal.isalive)
            screen = pyte.Screen(100, 35)
            stream = pyte.Stream(screen)
            deadline = time.monotonic() + 10
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError("TUI exited before its first frame")
                stream.feed(chunk)
                if "Root" in "\n".join(screen.display):
                    break
            else:
                raise TimeoutError("TUI did not display its first frame")
            terminal.write("q")
            deadline = time.monotonic() + 10
            while terminal.isalive() and time.monotonic() < deadline:
                time.sleep(0.05)
            if terminal.isalive() or terminal.exitstatus != 0:
                raise RuntimeError(f"TUI did not exit cleanly: {terminal.exitstatus}")
            if "completed: success" not in tui_log.read_text(encoding="utf-8"):
                raise RuntimeError(f"TUI did not record successful exit in {tui_log}")
        finally:
            if terminal.isalive():
                terminal.terminate(force=True)
    print("PASS: CLI and TUI wrote and completed their own PID-specific logs")


if __name__ == "__main__":
    main()
