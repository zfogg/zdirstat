"""Opt-in focused Windows ConPTY smoke test. Pass the built zdirstat.exe path."""

import ctypes as C
from ctypes import wintypes as W
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time


class Key(C.Structure):
    _fields_ = [
        ("down", W.BOOL),
        ("repeat", W.WORD),
        ("vk", W.WORD),
        ("scan", W.WORD),
        ("char", W.WCHAR),
        ("state", W.DWORD),
    ]


class Input(C.Structure):
    _fields_ = [("type", W.WORD), ("key", Key)]


kernel = C.WinDLL("kernel32", use_last_error=True)
kernel.CreateFileW.restype = W.HANDLE
console = kernel.CreateFileW("CONIN$", 0xC0000000, 3, None, 3, 0, None)
assert console != W.HANDLE(-1).value
kernel.WriteConsoleInputW.argtypes = [
    W.HANDLE,
    C.POINTER(Input),
    W.DWORD,
    C.POINTER(W.DWORD),
]
kernel.GetConsoleMode.argtypes = [W.HANDLE, C.POINTER(W.DWORD)]


def mode():
    result = W.DWORD()
    assert kernel.GetConsoleMode(console, C.byref(result)), C.get_last_error()
    return result.value


def press(vk, character="\0", state=0):
    records = (Input * 2)(
        Input(1, Key(True, 1, vk, 0, character, state)),
        Input(1, Key(False, 1, vk, 0, character, state)),
    )
    count = W.DWORD()
    assert kernel.WriteConsoleInputW(console, records, 2, C.byref(count)), (
        C.get_last_error()
    )
    assert count.value == 2


def type_text(chars):
    for c in chars:
        press(ord(c.upper()) if c.isascii() and c.isalnum() else 0, c)


binary = pathlib.Path(sys.argv[1])
nvim = shutil.which("nvim")
assert nvim
before = mode()
with tempfile.TemporaryDirectory(prefix="zdirstat-windows-pty-") as temp:
    root = pathlib.Path(temp) / "root"
    root.mkdir()
    file = root / "- café file.txt"
    file.write_bytes(b"abcd\n")
    editor = subprocess.list2cmdline([nvim, "-u", "NONE", "-i", "NONE"])
    config = pathlib.Path(temp) / "config.toml"
    config.write_text("vimBindings=false\n")
    child = subprocess.Popen(
        [
            str(binary),
            "--tui",
            "--metric",
            "apparent",
            "--config",
            str(config),
            str(root),
        ],
        env={**os.environ, "EDITOR": editor},
    )
    try:
        time.sleep(0.8)
        assert child.poll() is None
        press(0x27)  # Right
        time.sleep(0.15)
        press(0x0D, "\n", 8)  # Ctrl+Enter, native key record
        time.sleep(1.4)
        type_text("GoWindows native edit")
        press(0x1B, "\x1b")
        type_text(":wq")
        press(0x0D, "\r")
        end = time.monotonic() + 10
        while b"Windows native edit" not in file.read_bytes():
            assert time.monotonic() < end
            time.sleep(0.1)
        time.sleep(0.4)
        press(0x2E)  # Delete
        time.sleep(0.3)
        press(0x0D, "\r")  # No
        time.sleep(0.3)
        assert file.exists()
        press(0x2E, "\0", 8)  # Ctrl+Delete
        time.sleep(0.3)
        press(0x25)  # Yes
        press(0x0D, "\r")
        end = time.monotonic() + 10
        while file.exists():
            assert time.monotonic() < end
            time.sleep(0.1)
        time.sleep(0.4)
        press(0x1B, "\x1b")
        press(0x51, "q")
        assert child.wait(timeout=6) == 0
        assert mode() == before, (before, mode())
        print(
            "\nPASS native Windows console keyboard and Neovim, default No, permanent Yes, original console input mode restored"
        )
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
