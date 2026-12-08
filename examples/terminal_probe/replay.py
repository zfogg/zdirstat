"""Replay the OSC or timing experiment from a Unix PTY."""

import argparse
import errno
import os
import pty
import re
import select
import signal
import sys
import termios
import time


def read_ready(master, marker, output, deadline):
    while marker not in output:
        if not read_available(master, output, deadline):
            raise RuntimeError(f"probe ended before {marker!r}")


def read_available(master, output, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
        raise TimeoutError("probe did not finish")
    try:
        chunk = os.read(master, 65536)
    except OSError as error:
        if error.errno != errno.EIO:
            raise
        return False
    output.extend(chunk)
    return bool(chunk)


def wait_until(pid, deadline):
    while True:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            return status
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("probe child did not exit")
        time.sleep(min(0.02, remaining))


def stop_child(pid):
    for sig, grace in [(signal.SIGTERM, 0.25), (signal.SIGKILL, 1.0)]:
        try:
            os.kill(pid, sig)
        except ProcessLookupError:
            pass
        try:
            wait_until(pid, time.monotonic() + grace)
            return
        except TimeoutError:
            continue
    raise TimeoutError("probe child could not be reaped after SIGKILL")


def replay(mode, columns, rows, command, *, timeout=15):
    pid, master = pty.fork()
    if pid == 0:
        termios.tcsetwinsize(0, (rows, columns))
        os.environ["TERM"] = "xterm-256color"
        os.execvp(command[0], command)
    output = bytearray()
    deadline = time.monotonic() + timeout
    try:
        if mode == "osc":
            read_ready(master, b"input ready", output, deadline)
            inputs = [
                b"K",
                b"\x1b[200~q+?\x1b[201~",
                b"\x1b]11;rgb:1234/",
                b"5678/9abc\x1b\\",
                b"Z",
                b"\x03",
            ]
        else:
            read_ready(master, b"bench ready", output, deadline)
            os.write(master, b"\r")
            inputs = [bytes([key]) for key in b"+-+-+-+-"]
        for data in inputs:
            due = time.monotonic() + 0.055
            while select.select([master], [], [], max(0, due - time.monotonic()))[0]:
                if not read_available(master, output, deadline):
                    raise RuntimeError("probe ended during input replay")
                if time.monotonic() >= due:
                    break
            os.write(master, data)
        while read_available(master, output, deadline):
            pass
        status = wait_until(pid, deadline)
    except BaseException as error:
        try:
            stop_child(pid)
        except (OSError, TimeoutError) as cleanup_error:
            error.add_note(str(cleanup_error))
        raise
    finally:
        os.close(master)
    if status != 0:
        sys.stdout.buffer.write(output)
        raise RuntimeError(f"probe wait status {status}")
    return bytes(output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("osc", "bench"))
    parser.add_argument("columns", type=int)
    parser.add_argument("rows", type=int)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if not args.command:
        parser.error("supply the complete probe command after the dimensions")
    output = replay(args.mode, args.columns, args.rows, args.command)
    if args.mode == "osc":
        reply = b"\x1b]11;rgb:1234/5678/9abc\x1b\\"
        start = 0
        for marker in [b"\x1b]11;?", b"Char('K')", b'Paste("q+?")', b"Char('Z')"]:
            at = output.find(marker, start)
            if at < 0:
                raise RuntimeError(
                    f"missing or out-of-order query, key or paste: {marker!r}"
                )
            start = at + len(marker)
        if reply in output:
            raise RuntimeError("terminal echoed the reply bytes")
        for line in re.findall(rb"(?:Key\(|Paste\().*?\r?\n", output):
            print(line.decode("utf-8").strip())
    else:
        # Bench diagnostics are ordinary text after the alternate screen closes.
        report = re.findall(
            rb"(?:os=|revisions=|(?:draw|input)_us n=|bytes n=).*?\r?\n", output
        )
        if len(report) != 5:
            raise RuntimeError("missing benchmark diagnostics")
        if not any(line.startswith(b"input_us n=8 ") for line in report):
            raise RuntimeError("expected all eight replayed zoom keys to reach a frame")
        for line in report:
            print(line.decode("utf-8").strip())


if __name__ == "__main__":
    main()
