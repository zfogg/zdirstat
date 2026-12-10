"""Replay terminal appearance with a controlled Unix PTY and no emulator assumptions."""

import errno
import os
import pty
import select
import subprocess
import sys
import tempfile
import termios
import time
from pathlib import Path

QUERY = b"\x1b]11;?\x07"
DA1 = b"\x1b[c"
WHITE = b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"
BLACK = b"\x1b]11;rgb:0000/0000/0000\x07"
LIGHT = b"48;2;247;249;253"
DARK = b"48;2;13;20;32"
RESTORED = b"mode-restored"


class Terminal:
    def __init__(self, argv, env):
        self.pid, self.master = pty.fork()
        if self.pid == 0:
            termios.tcsetwinsize(0, (24, 80))
            mode = "stty -g < /dev/tty"
            if sys.platform == "darwin":
                # Darwin sets the transient PENDIN line-discipline bit when
                # switching from noncanonical back to canonical input.
                mode = """IFS=: read -r i o c l rest <<EOF
$(stty -g < /dev/tty)
EOF
printf '%s:%s:%s:%x:%s' "$i" "$o" "$c" "$((0x$l & ~0x20000000))" "$rest"
"""
            check = (
                "mode() {\n"
                + mode
                + '\n}; before=$(mode); "$@"; result=$?; after=$(mode); '
                '[ "$before" = "$after" ] || { echo "$before"; echo "$after"; exit 199; }; '
                "printf 'mode-restored\\n'; exit \"$result\""
            )
            os.execvpe("sh", ["sh", "-c", check, "pty", *argv], env)
        self.output = bytearray()
        self.ended = False

    def __enter__(self):
        return self

    def __exit__(self, *_):
        if not self.ended:
            try:
                os.kill(self.pid, 9)
            except ProcessLookupError:
                pass
            os.waitpid(self.pid, 0)
        os.close(self.master)

    def write(self, data):
        os.write(self.master, data)

    def read(self, timeout):
        if not select.select([self.master], [], [], timeout)[0]:
            return
        try:
            data = os.read(self.master, 65536)
        except OSError as error:
            if error.errno != errno.EIO:
                raise
            data = b""
        self.output.extend(data)
        if not data:
            self.status = os.waitpid(self.pid, 0)[1]
            self.ended = True

    def until(self, marker, count=1, timeout=3):
        deadline = time.monotonic() + timeout
        while (
            self.output.count(marker) < count
            and not self.ended
            and time.monotonic() < deadline
        ):
            self.read(max(0, deadline - time.monotonic()))
        assert self.output.count(marker) >= count, (marker, bytes(self.output[-500:]))

    def finish(self):
        deadline = time.monotonic() + 3
        while not self.ended and time.monotonic() < deadline:
            self.read(max(0, deadline - time.monotonic()))
        assert self.ended, self.output[-160:]
        assert os.waitstatus_to_exitcode(self.status) == 0, self.output[-500:]
        assert RESTORED in self.output
        return bytes(self.output)


def one_shot(exe, root, env):
    for response, color in [
        (WHITE, LIGHT),
        (BLACK, DARK),
        (b"\x1b]11;invalid\x07", DARK),
        (b"", DARK),
    ]:
        with Terminal([exe, root], env) as term:
            term.until(QUERY)
            if response:
                term.write(response + b"\x1b[?1;2c")
            output = term.finish()
            assert output.count(QUERY) == 1
            assert DA1 in output
            assert color in output


def no_query(exe, root, env):
    for args, settings in [
        (["--colorscheme", "light"], env),
        (["--colorscheme=dark"], env),
        (["--color", "never"], env),
        ([], {**env, "NO_COLOR": "1"}),
        ([], {**env, "TERM": "dumb"}),
        (["--output-file", str(root / "output.txt")], env),
        (["--output-file", str(root / "output.png")], env),
    ]:
        with Terminal([exe, root, *args], settings) as term:
            output = term.finish()
            assert QUERY not in output and DA1 not in output, (args, output[-500:])
    piped = subprocess.run([exe, root], env=env, capture_output=True, check=True)
    assert b"\x1b" not in piped.stdout


def interactive(exe, root, env):
    with Terminal([exe, "--tui", root], env) as term:
        term.until(QUERY)
        term.until(DARK)
        term.write(b"\x1b[200~q+?\x1b[201~+-+-+\x1b]11;rgb:ffff/")
        termios.tcsetwinsize(term.master, (12, 40))
        term.write(b"ffff/ffff\x1b")
        term.write(b"\\")
        term.until(LIGHT)
        assert term.output.count(QUERY) == 1
        time.sleep(0.18)
        # Opportune redraw requests cache a second reply. A malformed OSC is
        # discarded without escaping into map shortcuts or settling the probe.
        term.write(b"\x1b[I")
        term.until(QUERY, count=2)
        phase = len(term.output)
        term.write(b"\x1b]11;bad+q?\x07" + BLACK + b"?")
        term.until(b"? / Esc Close help")
        term.write(b"?q")
        output = term.finish()
        assert output.count(QUERY) == 2
        assert DARK in output[phase:] and b"rgb:" not in output

    with Terminal([exe, "--tui", root], env) as term:
        term.until(QUERY)
        time.sleep(0.18)
        term.write(WHITE + b"+-+-?")
        term.until(b"? / Esc Close help")
        term.write(b"?\x03")
        output = term.finish()
        assert output.count(QUERY) == 1 and LIGHT not in output

    with Terminal([exe, "--tui", root], env) as term:
        term.until(QUERY)
        term.write(b"q" + WHITE)
        output = term.finish()
        assert b"rgb:" not in output and LIGHT not in output

    for args, settings in [
        (["--colorscheme", "light"], env),
        (["--color", "never"], env),
        ([], {**env, "NO_COLOR": "1"}),
        ([], {**env, "TERM": "dumb"}),
    ]:
        with Terminal([exe, "--tui", root, *args], settings) as term:
            term.until(b"\x1b[?1049h")
            term.write(b"q")
            output = term.finish()
            assert QUERY not in output and DA1 not in output


def config_route(exe, root, env):
    settings = root / "config.toml"
    settings.write_text("vimBindings = false\n", encoding="utf-8")
    with Terminal([exe, "--tui", "--config", str(settings), root], env) as term:
        term.until(QUERY)
        term.write(b"\x1bOS" + WHITE)
        term.until(b"Target")
        term.until(LIGHT)
        footer_count = term.output.count(b"F4: Config")
        term.write(b"\x1b")
        term.until(b"F4: Config", count=footer_count + 1)
        term.write(b"q")
        assert term.finish().count(QUERY) == 1


def multiple_roots(exe, root, env):
    with tempfile.TemporaryDirectory(prefix="second-appearance-root-") as second:
        marker = "ZZZZZZZZ"
        (Path(second) / marker).write_text("second root", encoding="utf-8")
        with Terminal([exe, "--tui", "--root", root, "--root", second], env) as term:
            term.until(QUERY)
            term.write(WHITE)
            term.until(LIGHT)
            term.until(b"Root [2 selected]")
            term.write(b"]")
            term.until(marker.encode("ascii"))
            term.write(b"q")
            term.finish()


def main():
    executable = str(Path(sys.argv[1]).resolve())
    env = {**os.environ, "TERM": "custom-project-terminfo", "COLORTERM": "truecolor"}
    for key in (
        "NO_COLOR",
        "TMUX",
        "WT_SESSION",
        "STY",
        "TERM_PROGRAM",
        "XTERM_VERSION",
    ):
        env.pop(key, None)
    with tempfile.TemporaryDirectory(prefix="appearance-map-") as directory:
        root = Path(directory)
        (root / "sample.dat").write_bytes(b"hello")
        one_shot(executable, root, env)
        no_query(executable, root, env)
        interactive(executable, root, env)
        # iTerm2 is prequalified. Drain a late reply before allowing another
        # ordinary query, and only apply the reply to the new request.
        iterm = {**env, "TERM_PROGRAM": "iTerm.app"}
        with Terminal([executable, "--tui", root], iterm) as term:
            term.until(QUERY)
            time.sleep(0.18)
            term.write(WHITE + b"\x1b[I")
            term.until(QUERY, count=2)
            assert LIGHT not in term.output
            term.write(WHITE)
            term.until(LIGHT)
            term.write(b"q")
            assert term.finish().count(QUERY) == 2
        # The multiplexer may answer on behalf of the outer terminal. Whether
        # it does so is discovered through the same query as any other TTY.
        mux = {**env, "TERM": "tmux-256color", "TMUX": "fixture"}
        with Terminal([executable, "--tui", root], mux) as term:
            term.until(QUERY)
            term.write(WHITE)
            term.until(LIGHT)
            term.write(b"q")
            assert term.finish().count(QUERY) == 1
        config_route(executable, root, env)
        multiple_roots(executable, root, env)
    print("CLI, suppressed paths, and single-reader TUI PTY replay passed")


if __name__ == "__main__":
    main()
