# /// script
# requires-python = ">=3.10,<3.15"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2", "pillow>=10"]
# ///
"""Capture a Windows ConPTY screen as PNG, including scripted TUI navigation.

Examples:
  uv run scripts/conpty-screenshot.py --output map.png -- zdirstat C:\\work
  uv run scripts/conpty-screenshot.py --output help.png --wait-for "Arrows" --key '?' --expect "Zoom" -- zdirstat --tui C:\\work

Repeat --key to send named keys (up, down, left, right, enter, backspace,
escape, tab, pageup, pagedown, space) or literal text. --expect checks the
final screen. Use --settle to control the quiet period after each input.
"""

import argparse
import os
import queue
import subprocess
import sys
import threading
import time
from pathlib import Path

import pyte
from PIL import Image, ImageDraw, ImageFont
from winpty import Backend, PtyProcess

KEYS = {
    "up": "\x1b[A",
    "down": "\x1b[B",
    "right": "\x1b[C",
    "left": "\x1b[D",
    "enter": "\r",
    "backspace": "\x7f",
    "escape": "\x1b",
    "tab": "\t",
    "pageup": "\x1b[5~",
    "pagedown": "\x1b[6~",
    "home": "\x1b[H",
    "end": "\x1b[F",
    "delete": "\x1b[3~",
    "space": " ",
    "f2": "\x1bOQ",
    "f3": "\x1bOR",
    "f4": "\x1bOS",
    "f5": "\x1b[15~",
    "f7": "\x1b[18~",
    "shift+up": "\x1b[1;2A",
    "shift+down": "\x1b[1;2B",
    "shift+right": "\x1b[1;2C",
    "shift+left": "\x1b[1;2D",
}
COLORS = {
    "black": "#181818",
    "red": "#cd5555",
    "green": "#6ecb81",
    "brown": "#d6bd75",
    "blue": "#729fcf",
    "magenta": "#c79aca",
    "cyan": "#74c6c8",
    "white": "#dddddd",
    "brightblack": "#777777",
    "brightred": "#ff7070",
    "brightgreen": "#91e89c",
    "brightbrown": "#ffdb80",
    "brightblue": "#9ccaff",
    "brightmagenta": "#eab4ed",
    "brightcyan": "#a0eff0",
    "brightwhite": "#ffffff",
}


def color(value, fallback):
    if value in ("default", ""):
        return fallback
    if value in COLORS:
        return COLORS[value]
    if len(value) == 6 and all(c in "0123456789abcdefABCDEF" for c in value):
        return "#" + value
    return fallback


def screenshot(screen, output, font_path, font_size, include_history=False):
    font = ImageFont.truetype(str(font_path), font_size)
    bbox = font.getbbox("M")
    cell_width = round(font.getlength("M"))
    cell_height = max(bbox[3] - bbox[1] + 5, font_size + 5)
    lines = list(screen.history.top) if include_history else []
    lines.extend(screen.buffer[y] for y in range(screen.lines))
    image = Image.new(
        "RGB", (screen.columns * cell_width, len(lines) * cell_height), "#101113"
    )
    draw = ImageDraw.Draw(image)
    for y, line in enumerate(lines):
        for x in range(screen.columns):
            cell = line.get(x, screen.default_char)
            fg = color(cell.fg, "#e8e8e8")
            bg = color(cell.bg, "#101113")
            if cell.reverse:
                fg, bg = bg, fg
            left, top = x * cell_width, y * cell_height
            if bg != "#101113":
                draw.rectangle(
                    (left, top, left + cell_width - 1, top + cell_height - 1), fill=bg
                )
            if cell.data and cell.data != " ":
                # Some terminal glyphs extend outside their line box. Clip each
                # glyph vertically so the following row cannot cover its neighbors.
                glyph = Image.new("RGBA", (cell_width * 2, cell_height))
                ImageDraw.Draw(glyph).text(
                    (0, 1), cell.data, font=font, fill=fg, stroke_width=0
                )
                image.paste(glyph, (left, top), glyph)
    output.parent.mkdir(parents=True, exist_ok=True)
    image.save(output)


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--columns", type=int, default=100)
    parser.add_argument("--rows", type=int, default=35)
    parser.add_argument("--wait-for", help="screen text required before sending input")
    parser.add_argument("--expect", help="screen text required after the last input")
    parser.add_argument("--key", action="append", default=[])
    parser.add_argument(
        "--settle", type=float, default=0.5, help="quiet seconds after each input"
    )
    parser.add_argument("--timeout", type=float, default=30)
    parser.add_argument(
        "--font",
        type=Path,
        default=Path(os.environ.get("WINDIR", "C:/Windows")) / "Fonts/consola.ttf",
    )
    parser.add_argument("--font-size", type=int, default=16)
    parser.add_argument("command", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ["--"] else args.command
    if (
        not command
        or args.columns < 1
        or args.rows < 1
        or args.timeout <= 0
        or args.settle <= 0
    ):
        parser.error("provide a command and positive dimensions, timeout, and settle")
    if os.name != "nt":
        parser.error("ConPTY is available only on Windows")
    screen = pyte.HistoryScreen(args.columns, args.rows, history=10000)
    stream = pyte.Stream(screen)
    process = PtyProcess.spawn(
        subprocess.list2cmdline(command),
        dimensions=(args.rows, args.columns),
        backend=Backend.ConPTY,
    )
    events = queue.Queue()

    def reader():
        try:
            while True:
                text = process.read(65536)
                if not text:
                    break
                events.put(("text", text))
        except (EOFError, OSError):
            pass
        finally:
            events.put(("eof", ""))

    threading.Thread(target=reader, daemon=True).start()
    ended = False

    def wait(marker=None, require_exit=False):
        nonlocal ended
        deadline = time.monotonic() + args.timeout
        last_change = time.monotonic()
        while True:
            now = time.monotonic()
            found = marker is None or marker in "\n".join(screen.display)
            if found and (
                ended or (not require_exit and now - last_change >= args.settle)
            ):
                return
            if ended:
                raise RuntimeError(f"process exited before screen contained {marker!r}")
            if now >= deadline:
                raise TimeoutError(
                    f"timed out waiting for {marker!r}; screen:\n"
                    + "\n".join(screen.display)
                )
            try:
                kind, text = events.get(timeout=min(0.05, deadline - now))
            except queue.Empty:
                continue
            if kind == "eof":
                ended = True
            else:
                stream.feed(text)
                last_change = time.monotonic()

    try:
        wait(args.wait_for, require_exit=not args.wait_for and not args.key)
        for key in args.key:
            if ended or not process.isalive():
                raise RuntimeError("process exited before all keys were sent")
            name = key.lower()
            if name.startswith("ctrl+") and len(name) == 6 and "a" <= name[-1] <= "z":
                value = chr(ord(name[-1]) - ord("a") + 1)
            else:
                value = KEYS.get(name, key)
            process.write(value)
            wait()
        if args.expect:
            wait(args.expect)
        if ended:
            deadline = time.monotonic() + args.timeout
            while process.isalive():
                if time.monotonic() >= deadline:
                    raise TimeoutError(
                        "process did not exit after closing its terminal"
                    )
                time.sleep(0.02)
            if process.exitstatus != 0:
                raise RuntimeError(f"command exited with status {process.exitstatus}")
        screenshot(
            screen,
            args.output,
            args.font,
            args.font_size,
            include_history=ended and not args.key and not args.wait_for,
        )
        print(f"Saved {args.output} ({args.columns}x{args.rows} cells)")
    finally:
        if process.isalive():
            process.terminate(force=True)
        process.close()


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, TimeoutError) as error:
        print(f"conpty-screenshot: {error}", file=sys.stderr)
        sys.exit(1)
