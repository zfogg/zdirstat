# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0; sys_platform == 'win32'", "pyte>=0.8.2"]
# ///
"""Check a managed service's live TUI with a disposable, already indexed root.

Run: uv run tests/managed_live_console.py BINARY ENDPOINT ROOT [--cleanup]
ROOT must be disposable, already indexed, and contain sample.txt. The default
check creates, renames and removes its own files. --cleanup creates a unique
fixture below ROOT and moves its reviewed targets to the OS Trash/Recycle Bin.
"""

import json
import os
import pathlib
import queue
import re
import sys
import tempfile
import threading
import time
import uuid
import urllib.error
import urllib.request

import pyte

sys.dont_write_bytecode = True
from live_first_scan_console import spawn_terminal


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    endpoint = sys.argv[2]
    root = pathlib.Path(sys.argv[3]).resolve(strict=True)
    if not (root / "sample.txt").is_file():
        raise ValueError("fixture root must already contain sample.txt")
    if "--cleanup" in sys.argv[4:]:
        return cleanup_review(binary, endpoint, root)
    update = root / "managed-live-update.bin"
    renamed = root / "managed-live-renamed.bin"
    for path in (update, renamed):
        if path.exists():
            raise FileExistsError(f"refusing to overwrite {path}")
    terminal = spawn_terminal(
        [
            str(binary),
            "--tui",
            "--server",
            endpoint,
            "--indexed",
            "--glyphs",
            "utf8",
            str(root),
        ]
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
    created = False
    renamed_created = False
    phase = "initial"
    captured = ""
    try:
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            try:
                chunk = events.get(timeout=0.1)
            except queue.Empty:
                continue
            if chunk is None:
                raise RuntimeError(
                    "TUI exited before live update:\n" + captured[-12000:]
                )
            captured = (captured + chunk)[-12000:]
            stream.feed(chunk)
            visible = "\n".join(screen.display)
            if phase == "initial" and "sample.txt" in visible:
                with update.open("xb") as file:
                    created = True
                    file.write(b"x" * (4 * 1024 * 1024))
                phase = "created"
                deadline = time.monotonic() + 20
            elif phase == "created" and "managed-live-update" in visible:
                with update.open("ab") as file:
                    file.write(b"x" * (4 * 1024 * 1024))
                phase = "resized"
                deadline = time.monotonic() + 20
            elif phase == "resized" and "8.0 MiB" in visible:
                update.rename(renamed)
                created = False
                renamed_created = True
                phase = "renamed"
                deadline = time.monotonic() + 20
            elif (
                phase == "renamed"
                and "managed-live-renamed" in visible
                and "managed-live-update" not in visible
            ):
                renamed.unlink()
                renamed_created = False
                phase = "deleted"
                deadline = time.monotonic() + 20
            elif (
                phase == "deleted"
                and "sample.txt" in visible
                and "managed-live-renamed" not in visible
            ):
                print(
                    "PASS: managed indexed TUI rendered file creation, resize, rename, and deletion"
                )
                return
        raise TimeoutError(
            f"managed TUI did not complete live update phase {phase}:\n"
            + "\n".join(screen.display)
        )
    finally:
        try:
            if terminal.isalive():
                terminal.terminate(force=True)
        finally:
            if created:
                update.unlink(missing_ok=True)
            if renamed_created:
                renamed.unlink(missing_ok=True)


def cleanup_review(binary, endpoint, root):
    """Exercise a frozen mixed tree/Types Trash plan against a live index.

    Every possible target lives in a unique disposable directory. The random
    extensions ensure no unrelated files in the service root join a cohort.
    """
    token = uuid.uuid4().hex[:6]
    ext_a, ext_b, ext_c = (prefix + token for prefix in ("za", "zb", "zc"))
    with tempfile.TemporaryDirectory(prefix="zdirstat-review-", dir=root) as temp:
        fixture = pathlib.Path(temp)
        folder = fixture / ("review-" + token)
        folder.mkdir()
        nested = folder / ("nested." + ext_a)
        nested.write_bytes(b"folder" * 128)
        left, right = fixture / "left", fixture / "right"
        left.mkdir()
        right.mkdir()
        first = fixture / ("first." + ext_a)
        second = left / ("second." + ext_b)
        third = right / ("third." + ext_c)
        solo = fixture / ("solo-" + token + ".single")
        late = fixture / ("late." + ext_a)
        control = fixture / "control.keep"
        first.write_bytes(b"a" * 512)
        second.write_bytes(b"b" * 256)
        third.write_bytes(b"c" * 128)
        solo.write_bytes(b"solo")
        control.write_bytes(b"control")

        def decode_path(value):
            encoding, data = value.split(":", 1)
            raw = bytes.fromhex(data)
            if encoding == "utf16le":
                return pathlib.Path(raw.decode("utf-16-le", errors="surrogatepass"))
            if encoding == "unix":
                return pathlib.Path(os.fsdecode(raw))
            raise ValueError(f"unknown indexed path encoding: {encoding}")

        def configured_source(status):
            matches = []
            for entry in status["roots"]:
                if entry.get("configured") is not True:
                    continue
                try:
                    if os.path.samefile(decode_path(entry["root"]), root):
                        matches.append(entry["root"])
                except OSError:
                    continue
            if len(matches) != 1:
                raise ValueError(
                    "fixture ROOT must match exactly one configured indexed source"
                )
            return matches[0]

        def wait_indexed(paths, label, absent=()):
            wanted = {path.resolve() for path in paths}
            unwanted = {path.resolve() for path in absent}
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                try:
                    with urllib.request.urlopen(
                        endpoint + "/v1/status", timeout=2
                    ) as response:
                        status = json.load(response)
                    source = configured_source(status)
                    request = urllib.request.Request(
                        endpoint + "/v1/scoped-snapshot",
                        data=json.dumps({"root": source, "scope": source}).encode(),
                        headers={"Content-Type": "application/json"},
                        method="POST",
                    )
                    with urllib.request.urlopen(request, timeout=2) as response:
                        page = json.load(response)
                    snapshot = page.get("snapshot")
                    if snapshot:
                        actual = {
                            decode_path(entry["path"]).resolve()
                            for entry in snapshot["entries"]
                        }
                        if wanted <= actual and not (unwanted & actual):
                            return page["watermark"]
                except (OSError, urllib.error.HTTPError):
                    pass
                time.sleep(0.1)
            raise TimeoutError(
                f"service did not index {label}: {sorted(map(str, wanted))}"
            )

        # The supplied root may already have been indexed before the fixture
        # existed. Request catch-up once for setup; the late-file check below
        # relies on the running service's live watcher instead.
        with urllib.request.urlopen(endpoint + "/v1/status", timeout=2) as response:
            status = json.load(response)
        source = configured_source(status)
        refresh = urllib.request.Request(
            endpoint + "/v1/refresh",
            data=json.dumps({"root": source}).encode(),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(refresh, timeout=5) as response:
            response.read()
        wait_indexed(
            (folder, nested, first, second, third, solo, control), "review fixtures"
        )
        terminal = spawn_terminal(
            [
                str(binary),
                "--tui",
                "--server",
                endpoint,
                "--indexed",
                "--trust-local-cleanup-index",
                "--glyphs",
                "ascii",
                str(root),
            ]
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
        captured = ""

        def wait_for(label, predicate, timeout=30):
            nonlocal captured
            deadline = time.monotonic() + timeout
            while time.monotonic() < deadline:
                try:
                    chunk = events.get(timeout=0.1)
                except queue.Empty:
                    continue
                if chunk is None:
                    raise RuntimeError(
                        f"TUI exited during {label}:\n{captured[-12000:]}"
                    )
                captured = (captured + chunk)[-20000:]
                stream.feed(chunk)
                visible = "\n".join(screen.display)
                if predicate(visible):
                    return visible
            raise TimeoutError(f"{label}:\n" + "\n".join(screen.display))

        def send(keys):
            terminal.write(keys)

        try:
            wait_for("initial indexed map", lambda text: fixture.name in text)
            send("\x1bOQ")  # F2: Tree
            wait_for("Tree panel", lambda text: "Tree" in text)
            send("/" + folder.name + "\r")
            wait_for(
                "folder selected in Tree",
                lambda text: any(
                    line.lstrip().startswith(">") and folder.name in line
                    for line in text.splitlines()
                ),
            )
            send(" ")  # mark the directory
            wait_for(
                "folder marked in Tree",
                lambda text: any(
                    line.lstrip().startswith(">*") and folder.name in line
                    for line in text.splitlines()
                ),
            )
            send("c/" + solo.name + "\r")
            wait_for(
                "separate file selected in Tree",
                lambda text: any(
                    line.lstrip().startswith(">") and solo.name in line
                    for line in text.splitlines()
                ),
            )
            send(" ")
            wait_for(
                "separate file marked in Tree",
                lambda text: any(
                    line.lstrip().startswith(">*") and solo.name in line
                    for line in text.splitlines()
                ),
            )
            send("\x1bOQ")  # Hide Tree so the Types labels have room.
            send("\x1bOR")  # F3: Types
            wait_for("Types panel", lambda text: "File types" in text)
            for extension in (ext_a, ext_b, ext_c):
                send("/" + extension + "\r")
                wait_for(
                    "type selected " + extension,
                    lambda text: any(
                        line.lstrip().startswith(">") and extension in line
                        for line in text.splitlines()
                    ),
                )
                for attempt in range(3):
                    send(" ")
                    try:
                        wait_for(
                            "type marked " + extension,
                            lambda text: any(
                                line.lstrip().startswith(">*") and extension in line
                                for line in text.splitlines()
                            ),
                            timeout=3,
                        )
                        break
                    except TimeoutError:
                        visible = "\n".join(screen.display)
                        if attempt == 2 or not any(
                            line.lstrip().startswith("> ") and extension in line
                            for line in visible.splitlines()
                        ):
                            raise
                send("c")  # clear the type search and wait for all rows
                wait_for(
                    "unfiltered Types rows",
                    lambda text: all(
                        extension in text for extension in (ext_a, ext_b, ext_c)
                    ),
                )
            wait_for("all type marks", lambda text: "3 marked" in text)
            send("\x1b[3~")  # Delete: Trash review
            review = wait_for(
                "Trash review",
                lambda text: (
                    ("Trash" in text or "Recycle Bin" in text)
                    and "targets" in text
                    and "Loading reviewed evidence" not in text
                ),
            )
            if "Blocked:" in review:
                raise AssertionError(
                    "the reviewed selection is not executable:\n" + review
                )
            if "5 targets" not in review:
                raise AssertionError(
                    "expected exactly five reviewed targets:\n" + review
                )
            for expected in (folder.name, "first.", "second.", "third.", solo.name):
                if expected not in review:
                    raise AssertionError(
                        f"missing reviewed target {expected}:\n{review}"
                    )
            late.write_bytes(b"late file created after review")
            # Require the service to publish this change while the review is
            # open, rather than racing a delayed filesystem watcher.
            late_revision = wait_indexed((late,), "late matching file")
            wait_for(
                "review observes late revision",
                lambda text: any(
                    (match := re.search(r"revision (\d+)", line))
                    and int(match.group(1)) >= late_revision
                    for line in text.splitlines()
                ),
            )
            send("\r")
            choice = wait_for(
                "confirmation choice",
                lambda text: (
                    "[No]" in text
                    or "Index changed; this review remains frozen" in text
                ),
            )
            if "Index changed; this review remains frozen" in choice:
                if "--expect-frozen-block" in sys.argv[4:]:
                    if (
                        not folder.is_dir()
                        or nested.read_bytes() != b"folder" * 128
                        or first.read_bytes() != b"a" * 512
                        or second.read_bytes() != b"b" * 256
                        or third.read_bytes() != b"c" * 128
                        or solo.read_bytes() != b"solo"
                        or late.read_bytes() != b"late file created after review"
                        or control.read_bytes() != b"control"
                    ):
                        raise AssertionError(
                            "a file changed while the frozen review was blocked"
                        )
                    print(
                        "PASS: the current revision fence blocked the stale review without mutation"
                    )
                    return
                raise AssertionError(
                    "the live update blocked the frozen review instead of allowing the "
                    "originally reviewed targets to be confirmed:\n" + choice
                )
            if "--expect-frozen-block" in sys.argv[4:]:
                raise AssertionError("the indexed revision did not block the review")
            send("y\r")
            wait_for("Trash confirmation phrase", lambda text: "TRASH" in text)
            send("TRASH\r")
            results = wait_for(
                "cleanup results", lambda text: "Trashed" in text, timeout=45
            )
            remaining = [
                str(path)
                for path in (folder, first, second, third, solo)
                if path.exists()
            ]
            if remaining:
                raise AssertionError(
                    f"reviewed targets remained: {remaining}\n{results}"
                )
            if not late.is_file() or not control.is_file():
                raise AssertionError("an unreviewed file was removed")
            wait_indexed(
                (late, control),
                "cleanup refresh",
                absent=(folder, first, second, third, solo),
            )
            send("\x1b")
            wait_for("review closed", lambda text: "File types" in text)
            send("\x1bOQ")  # reopen Tree and focus it
            wait_for("refreshed Tree", lambda text: "> Tree" in text)
            send("c")  # clear the earlier tree filter
            send("/" + late.name + "\r")
            wait_for(
                "late file in refreshed Tree",
                lambda text: any(
                    line.lstrip().startswith(">") and late.name in line
                    for line in text.splitlines()
                ),
            )
            send("\x1bOQ")  # hide Tree; Types can now show full columns
            wait_for("Types expanded", lambda text: "File types" in text)
            send("\t")  # hiding the focused Tree returns focus to Map
            wait_for("refreshed Types", lambda text: "> File types" in text)
            send("c/" + ext_b + "\r")
            wait_for(
                "removed type absent", lambda text: "No matching file types" in text
            )
            send("c/" + ext_a + "\r")
            wait_for(
                "late type count refreshed",
                lambda text: any(
                    extension_line.lstrip().startswith(">")
                    and ext_a in extension_line
                    and "1 /" in extension_line
                    for extension_line in text.splitlines()
                ),
            )
            print(
                "PASS: Tree and multiple Types shared a frozen Trash review; "
                "late file survived and both panels refreshed"
            )
        finally:
            if terminal.isalive():
                terminal.terminate(force=True)


if __name__ == "__main__":
    main()
