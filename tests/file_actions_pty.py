#!/usr/bin/env python3
"""Opt-in Linux tmux smoke test. Run with the path to a built zdirstat binary."""

import json
import pathlib
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import uuid

BIN = str(pathlib.Path(sys.argv[1]).resolve())
NVIM = shutil.which("nvim")
VIM = shutil.which("vim")
assert NVIM and VIM, "the smoke test requires Neovim and Vim"
session = ""


def tmux(*args):
    return subprocess.run(
        ["tmux", "-L", session, "-f", "/dev/null", *args],
        check=True,
        capture_output=True,
        text=True,
    ).stdout


def screen():
    return tmux("capture-pane", "-p", "-t", "check").rstrip()


def expect(needle):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        captured = screen()
        if needle in captured:
            return captured
        time.sleep(0.07)
    raise AssertionError(f"Missing {needle!r}:\n{screen()}")


def key(*keys):
    tmux("send-keys", "-t", "check", *keys)


def raw(contents):
    key("-H", *(f"{byte:02x}" for byte in contents))


def start(root, *args, **env):
    global session
    session = "keyboard-" + uuid.uuid4().hex[:8]
    conf = root.parent / "config"
    conf.mkdir(exist_ok=True)
    executable = ["env", f"XDG_CONFIG_HOME={conf}", f"XDG_DATA_HOME={conf}/data"]
    executable += [f"{key}={value}" for key, value in env.items()]
    executable += [
        BIN,
        "--tui",
        "--metric",
        "apparent",
        "--glyphs",
        "ascii",
        *args,
        str(root),
    ]
    tmux(
        "new-session",
        "-d",
        "-x",
        "132",
        "-y",
        "42",
        "-s",
        "check",
        shlex.join(executable),
    )


with tempfile.TemporaryDirectory(prefix="zdirstat-pty-") as temp:
    p = pathlib.Path(temp).resolve()
    root = p / "root"
    root.mkdir()
    target = root / "- café file.txt"
    target.write_text("abcd\n")
    try:
        start(root, EDITOR=shlex.join([NVIM, "-u", "NONE", "-i", "NONE"]))
        expect("5 B")
        key("Right")
        expect("caf")
        raw(b"\x1b[13;5u")
        expect("~")
        key("-l", "Go0123456789")
        key("Escape")
        key("-l", ":wq")
        key("Enter")
        expect("Editor closed")
        expect("16 B")
        assert target.read_text() == "abcd\n0123456789\n"
        key("Delete")
        expect("[No]")
        key("Enter")
        expect("Root ")
        assert target.exists()
        raw(b"\x1b[3;5~")
        expect("Permanent deletion")
        expect("[No]")
        key("Escape")
        expect("Root ")
        assert target.exists()
        raw(b"\x1b[3;5~")
        expect("[No]")
        key("Left", "Enter")
        expect("Removed")
        assert not target.exists()
        key("Escape", "q")
        print(
            "PASS tmux PTY Neovim modified key, editor save and resume, Delete default No, Ctrl+Delete cancellation and permanent Yes"
        )
    finally:
        try:
            tmux("kill-server")
        except subprocess.CalledProcessError:
            pass


def rpc(endpoint, route, payload=None):
    msg = None if payload is None else json.dumps(payload).encode()
    req = urllib.request.Request(
        endpoint + route, msg, headers={"Content-Type": "application/json"}
    )
    with urllib.request.urlopen(req, timeout=4) as response:
        return json.load(response)


with tempfile.TemporaryDirectory(prefix="zdirstat-indexed-pty-") as temp:
    p = pathlib.Path(temp).resolve()
    root = p / "root"
    data = root / "watcher-excluded"
    data.mkdir(parents=True)
    target = data / "- edited file.txt"
    target.write_text("abcd\n")
    dealer = socket.socket()
    dealer.bind(("127.0.0.1", 0))
    port = dealer.getsockname()[1]
    dealer.close()
    endpoint = f"http://127.0.0.1:{port}"
    config = p / "daemon.toml"
    config.write_text(
        f"[daemon]\nroots=[{json.dumps(str(root))}]\nreconcile_seconds=3600\n[api]\nport={port}\n"
    )
    log_path = p / "daemon.log"
    with log_path.open("w") as log:
        child = subprocess.Popen(
            [
                BIN,
                "daemon",
                "--config",
                str(config),
                "--data-dir",
                str(data),
                "--service-name",
                session,
            ],
            stdout=log,
            stderr=log,
        )
    try:
        deadline = time.monotonic() + 10
        while True:
            try:
                status = rpc(endpoint, "/v1/status")
                if status["watermark"] >= 1:
                    break
            except OSError:
                pass
            assert time.monotonic() < deadline, log_path.read_text()
            time.sleep(0.05)
        start(root, "--indexed", "--endpoint", endpoint, "--no-mouse")
        expect("revision 1")
        key("e")
        expect("watcher-excluded")
        key("Enter", "e", "Home")
        expect("- edited file.txt")
        raw(b"\x1b[13;5u")
        expect("Editing requires a local scan")
        assert target.read_text() == "abcd\n"
        tmux("kill-server")
        start(
            root,
            "--indexed",
            "--local-file-actions",
            "--endpoint",
            endpoint,
            "--no-mouse",
            EDITOR=shlex.join([NVIM, "-u", "NONE", "-i", "NONE"]),
        )
        expect("revision 1")
        key("e")
        expect("watcher-excluded")
        key("Enter", "e", "Home")
        expect("- edited file.txt")
        raw(b"\x1b[13;5u")
        expect("~")
        key("-l", "GoNEW EDITED LINE")
        key("Escape")
        key("-l", ":w")
        key("Enter")
        while not target.read_text().endswith("NEW EDITED LINE\n"):
            assert time.monotonic() < deadline + 10, screen()
            time.sleep(0.05)
        time.sleep(0.7)
        stale = rpc(endpoint, "/v1/status")["watermark"]
        assert stale == status["watermark"], (status, stale, log_path.read_text())
        key("-l", ":q")
        key("Enter")
        expect("index reconciled")
        current = rpc(endpoint, "/v1/status")["watermark"]
        assert current > stale, (stale, current)
        key("Enter")
        expect("21 B")
        key("q")
        print(
            f"PASS managed daemon + TUI: watcher suppressed at revision {stale}; source edit and WebSocket update show 21 B at revision {current}"
        )
    finally:
        try:
            tmux("kill-server")
        except subprocess.CalledProcessError:
            pass
        child.terminate()
        child.wait(timeout=10)


def close():
    try:
        tmux("kill-server")
    except subprocess.CalledProcessError:
        pass


with tempfile.TemporaryDirectory(prefix="zdirstat-keyboard-more-") as temp:
    p = pathlib.Path(temp).resolve()
    root = p / "root"
    root.mkdir()
    target = root / "- edited file.txt"
    target.write_text("abc\n")
    fake_bin = p / "bin"
    fake_bin.mkdir()
    vim = fake_bin / "vim"
    vim.write_text(f'#!/bin/sh\nexec {shlex.quote(VIM)} -Nu NONE -i NONE "$@"\n')
    vim.chmod(0o755)
    try:
        start(root, "--no-mouse", EDITOR="unavailable-editor", PATH=str(fake_bin))
        expect("4 B")
        key("Right")
        raw(b"\x1b[13;5u")
        expect("~")
        key("-l", "GoVim-fallback")
        key("Escape")
        key("-l", ":wq")
        key("Enter")
        expect("Editor closed")
        assert target.read_text() == "abc\nVim-fallback\n"
        key("q")
        print("PASS unavailable EDITOR and nvim fall through to real Vim")
    finally:
        close()

    inaccessible = p / "not executable"
    inaccessible.write_text("fixture")
    try:
        start(root, "--no-mouse", EDITOR=str(inaccessible))
        expect("Root ")
        key("Right")
        raw(b"\x1b[13;5u")
        expect("Editor launch failed")
        key("Delete")
        expect("[No]")
        key("Left", "Enter")
        expect("Trashed")
        assert not target.exists()
        assert (
            p / "config/data/Trash/files" / target.name
        ).read_text() == "abc\nVim-fallback\n"
        key("Escape", "q")
        print(
            "PASS failed editor launch restored TUI; Delete then deliberate Yes moved the file to isolated Trash"
        )
    finally:
        close()

    # Exercise the real key decoder with a launcher double. The working
    # directory and XDG setup never change the host's file associations.
    opener = fake_bin / "xdg-open"
    opener.write_text('#!/bin/sh\nprintf "%s\\n" "$#" "$1" > "$OPENED"\n')
    opener.chmod(0o755)
    opened = p / "opened"
    directory = root / "- café folder"
    directory.mkdir()
    nested = directory / "λ file.txt"
    nested.write_text("abc\n")
    try:
        start(
            root,
            "--no-mouse",
            PATH=str(fake_bin),
            DISPLAY=":fixture",
            OPENED=str(opened),
        )
        expect("Root ")
        key("F2", "Home", "Down")
        expect("> - caf")
        raw(b"\x1b[13;6u")
        expect("Opened selected path")
        assert opened.read_text().splitlines() == ["1", str(directory)]
        key("Enter", "Down")
        expect("file.txt")
        raw(b"\x1b[13;6u")
        expect("Opened selected path")
        assert opened.read_text().splitlines() == ["1", str(nested)]
        assert screen().splitlines()[0] == f"Root {root}"
        key("q")
        print(
            "PASS Ctrl+Shift+Enter routed actual focused tree directory/file with Unicode and one native argument; root unchanged"
        )
    finally:
        close()

    for vim in ("false", "true"):
        entries = [root / f"f{i:02d}.txt" for i in range(30)]
        for i, path in enumerate(entries):
            path.write_bytes(b"x" * (1 + i))
        nested.write_bytes(b"x" * 55)
        try:
            start(root, "--no-mouse", f"--vim-bindings={vim}")
            expect("Root ")
            key("F2")
            expect("> Tree")

            def cursor(path):
                return expect("> " + str(path.relative_to(root)))

            def visible_file_numbers(capture):
                return [
                    int(match[1])
                    for line in capture.splitlines()
                    if (match := re.match(r"\s*(?:>\s*)?f(\d{2})\.txt\s+", line))
                ]

            key("Home")
            first_page = visible_file_numbers(cursor(root))
            assert first_page[0] == 29 and first_page[-1] > 0
            key("PageDown")
            cursor(entries[first_page[-1] - 1])
            key("PageUp")
            cursor(root)
            key("End")
            cursor(root / "f00.txt")
            key("PageDown")
            cursor(root / "f00.txt")
            key("BSpace")
            cursor(root)
            key("BSpace")
            cursor(root)
            assert "> Tree" in screen()
            key("Down", "Enter", "Down", "BSpace")
            expect("café folder" if "café folder" in screen() else "folder")
            assert "> Tree" in screen()
            assert screen().splitlines()[0] == f"Root {root}"
            tmux("resize-window", "-t", "check", "-x", "80", "-y", "24")
            expect("d Dates")
            key("End")
            last_page = visible_file_numbers(cursor(root / "f00.txt"))
            assert last_page[-1] == 0 and len(last_page) < len(first_page)
            key("PageUp")
            cursor(entries[len(last_page)])
            key("Home", "End", "Delete")
            expect("[No]")
            key("Enter")
            cursor(root / "f00.txt")
            assert entries[0].exists()
            raw(b"\x1b[3;5~")
            expect("[No]")
            key("Left", "Enter")
            expect("Removed")
            assert not entries[0].exists()
            key("Escape", "q")
            print(
                f"PASS physical Home/End/PageUp/PageDown/Backspace/Delete/Ctrl+Delete in tree with vim={vim}; root and focus preserved, resize and default No verified"
            )
        finally:
            close()


def pick(name):
    label = "|" + name
    for y, line in enumerate(expect(label).splitlines(), 1):
        i = line.find(label)
        if i >= 0:
            x = i + 2
            raw(f"\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m".encode())
            return
    raise AssertionError(f"Map tile {name!r} is not visible:\n{screen()}")


with tempfile.TemporaryDirectory(prefix="zdirstat-marked-pty-") as temp:
    p = pathlib.Path(temp).resolve()
    root = p / "root"
    root.mkdir()
    directory = root / "folder-marked"
    directory.mkdir()
    child = directory / "child-marked.txt"
    child.write_bytes(b"x" * 1000)
    for i, size in enumerate([1500, 1200, 900]):
        (root / f"file-{i}.txt").write_bytes(b"x" * size)
    try:
        start(root)
        expect("Tab: Mark")
        pick("file-0.txt")
        expect("> file-0.txt")
        key("Tab")
        expect("1 file")
        pick("file-2.txt")
        expect("> file-2.txt")
        key("Tab")
        expect("2 files")
        pick("folder-marked")
        expect("> " + str(directory.relative_to(root)))
        key("Tab")
        expect("1 directory")
        key("Enter")
        expect("root   folder-marked")
        pick("child-marked.txt")
        expect("> " + str(child.relative_to(root)))
        key("Tab")
        expect("3 files")
        expect("Apparent 3.3 KiB")
        key("Tab")
        expect("2 files")
        key("Tab")
        expect("3 files")
        key("BSpace")
        expect("Root " + str(root))
        pick("file-1.txt")
        expect("> file-1.txt")
        key("Delete")
        review = expect("[No]")
        assert "3 targets" in review and "3 files" in review
        assert review.count(child.name) == 1
        key("Enter")
        expect("Tab: Mark")
        assert len(list(root.rglob("*.txt"))) == 4
        raw(b"\x1b[3;5~")
        expect("[No]")
        key("Left", "Enter")
        expect("Removed")
        assert [f.name for f in root.iterdir()] == ["file-1.txt"]
        key("Escape", "q")
        print(
            "PASS map Tab marks two nonadjacent files, directory and overlapping child; summary remains 3400 B, frozen review deduplicates 3 targets; No and selective Yes verified"
        )
    finally:
        tmux("kill-server")
