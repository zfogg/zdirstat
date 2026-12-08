#!/usr/bin/env python3
"""Measure when identifiable zdirstat screen content arrives at a POSIX PTY."""

import argparse
import errno
import fcntl
import math
import os
import pty
import re
import select
import signal
import struct
import termios
import time


# Strip ANSI cursor/style commands for marker matching only. Count the raw stream.
CSI = re.compile(rb"\x1b\[[0-?]*[ -/]*[@-~]")


def read_terminal(fd, deadline):
    remaining = deadline - time.monotonic()
    if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
        raise TimeoutError(
            "terminal probe did not reach the expected screen before the timeout"
        )
    try:
        return os.read(fd, 65536)
    except OSError as error:
        # Linux PTY masters report EIO after their final slave closes.
        if error.errno == errno.EIO:
            return b""
        raise


def measure_marker(fd, marker, started, timeout):
    deadline = started + timeout
    seen = b""
    size = 0
    marker = marker.replace(b" ", b"")
    try:
        while chunk := read_terminal(fd, deadline):
            arrived = time.monotonic()
            size += len(chunk)
            seen += chunk
            # Muxes may express horizontal whitespace as cursor movement.
            if marker in CSI.sub(b"", seen).replace(b" ", b""):
                return round((arrived - started) * 1_000_000), size
            # Retain a tail for markers and control sequences split across reads.
            seen = seen[-65536:]
    except TimeoutError as error:
        raise TimeoutError(
            f"timed out waiting for {marker!r} after reading {size} bytes"
        ) from error
    raise RuntimeError(f"terminal exited before marker {marker!r}")


def wait_for_exit(pid, deadline):
    while True:
        finished, status = os.waitpid(pid, os.WNOHANG)
        if finished:
            return status
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(
                "terminal command did not exit after closing its terminal"
            )
        time.sleep(min(0.01, remaining))


def measure(args):
    started = time.monotonic()
    pid, fd = pty.fork()
    if pid == 0:
        try:
            size = struct.pack("HHHH", args.rows, args.columns, 0, 0)
            fcntl.ioctl(0, termios.TIOCSWINSZ, size)
            env = dict(os.environ, TERM=args.term)
            os.execvpe(args.command[0], args.command, env)
        except OSError as error:
            os.write(2, f"{error}\n".encode())
            os._exit(127)

    status = None
    try:
        first, first_bytes = measure_marker(
            fd, args.first_marker.encode(), started, args.timeout
        )
        # The first marker may arrive before the frame's final writes. Let the
        # initial draw finish so the input sample starts from an idle screen.
        time.sleep(0.1)
        drain_deadline = time.monotonic() + args.timeout
        while select.select([fd], [], [], 0)[0]:
            if not read_terminal(fd, drain_deadline):
                raise RuntimeError("terminal exited before input")
        input_started = time.monotonic()
        os.write(fd, b"?")
        help_time, help_bytes = measure_marker(
            fd, args.help_marker.encode(), input_started, args.timeout
        )
        os.write(fd, b"q")
        deadline = time.monotonic() + args.timeout
        while read_terminal(fd, deadline):
            pass
        status = wait_for_exit(pid, deadline)
        code = os.waitstatus_to_exitcode(status)
        if code != 0:
            raise RuntimeError(f"terminal command exited with code {code}")
    finally:
        os.close(fd)
        if status is None:
            try:
                # pty.fork gave this child its own terminal session and process group.
                os.killpg(pid, signal.SIGKILL)
            except ProcessLookupError:
                # A very short deadline can expire before the child creates its group.
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            os.waitpid(pid, 0)

    return first, first_bytes, help_time, help_bytes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--columns", type=int, default=80)
    parser.add_argument("--rows", type=int, default=24)
    parser.add_argument("--term", default="xterm-256color")
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument("--samples", type=int, default=1)
    parser.add_argument("--first-marker", default="Arrows Select")
    parser.add_argument("--help-marker", default="Zoom around selection")
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    if args.command[:1] == ["--"]:
        args.command = args.command[1:]
    if not args.command:
        parser.error("pass an interactive command after --")
    if not args.first_marker.strip() or not args.help_marker.strip():
        parser.error("screen markers must contain visible text")
    if not (
        0 < args.columns <= 65535
        and 0 < args.rows <= 65535
        and args.samples > 0
        and math.isfinite(args.timeout)
        and args.timeout > 0
    ):
        parser.error(
            "dimensions, sample count and timeout must be positive, with dimensions at most 65535"
        )
    for index in range(args.samples):
        first, first_bytes, help_time, help_bytes = measure(args)
        print(
            f"sample={index + 1} columns={args.columns} rows={args.rows} term={args.term} "
            f"launch_to_map_marker_us={first} bytes_through_map_marker_read={first_bytes} "
            f"input_to_help_marker_us={help_time} bytes_through_help_marker_read={help_bytes}",
            flush=True,
        )


if __name__ == "__main__":
    main()
