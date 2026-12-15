# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0"]
# ///
"""Exercise CLI and TUI PID-specific logs using real Windows processes."""

import pathlib
import subprocess
import sys
import tempfile
import time

from winpty import Backend, PtyProcess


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
    logs = pathlib.Path(tempfile.gettempdir()) / "zdirstat"
    with tempfile.TemporaryDirectory(prefix="zdirstat-process-logs-") as temporary:
        root = pathlib.Path(temporary)
        (root / "sample.txt").write_text("fixture", encoding="utf-8")
        common = ["--indexed=false", "--scan-method", "walk", str(root)]
        cli = subprocess.Popen(
            [str(binary), *common], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE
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

        terminal = PtyProcess.spawn(
            [str(binary), "--tui", *common],
            dimensions=(30, 100),
            backend=Backend.ConPTY,
        )
        try:
            tui_log = logs / f"tui.{terminal.pid}.log"
            wait_for_log(tui_log, terminal.isalive)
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
