# /// script
# requires-python = ">=3.10,<3.16"
# dependencies = ["pywinpty>=3.0", "pyte>=0.8.2"]
# ///
"""Exercise a real live TUI during a throttled first server scan on Windows."""

import json
import os
import pathlib
import queue
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

import pyte
from winpty import Backend, PtyProcess


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="zdirstat-first-scan-") as temp:
        temp = pathlib.Path(temp)
        root = temp / "root"
        root.mkdir()
        sample = root / "000-sample.txt"
        sample.write_bytes(b"x" * 32)
        hint_recycling = "--hint-recycling" in sys.argv[2:]
        hint_files = []
        if hint_recycling:
            for number in range(80):
                path = root / f"001-hint-{number:03}.txt"
                path.write_bytes(b"x" * 32)
                hint_files.append(path)
            for number in range(1000):
                (root / f"zzz-filler-{number:04}.txt").touch()
        replace_alias = "--hardlink-replace" in sys.argv[2:]
        overflow = "--hardlink-overflow" in sys.argv[2:]
        hardlinks = "--hardlinks" in sys.argv[2:] or replace_alias or overflow
        alias = root / "001-alias.txt"
        aliases = [alias]
        if hardlinks:
            os.link(sample, alias)
            if overflow:
                for number in range(8):
                    extra = root / f"002-alias-{number}.txt"
                    os.link(sample, extra)
                    aliases.append(extra)
        for number in range(32):
            (root / f"empty-{number:02}").touch()
        env = dict(
            os.environ,
            ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND="64" if hint_recycling else "4",
        )
        server = subprocess.Popen(
            [
                str(binary),
                "server",
                "--index",
                "--scan-method",
                "walk",
                "--port",
                "0",
                "--root",
                str(root),
                "--data-dir",
                str(temp / "state"),
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            env=env,
        )
        terminal = None
        try:
            lines = queue.Queue()

            def read_server():
                for line in server.stdout:
                    lines.put(line)

            threading.Thread(target=read_server, daemon=True).start()
            endpoint = None
            deadline = time.monotonic() + 15
            while endpoint is None and time.monotonic() < deadline:
                if server.poll() is not None:
                    raise RuntimeError(f"server exited: {server.returncode}")
                try:
                    line = lines.get(timeout=0.1)
                except queue.Empty:
                    continue
                prefix = "zdirstat API listening at "
                if line.startswith(prefix) and "127.0.0.1" in line:
                    endpoint = line[len(prefix) :].strip()
            if endpoint is None:
                raise TimeoutError("server did not announce its endpoint")
            terminal = PtyProcess.spawn(
                subprocess.list2cmdline(
                    [
                        str(binary),
                        "--tui",
                        "--server",
                        endpoint,
                        "--metric",
                        "apparent",
                        str(root),
                    ]
                ),
                dimensions=(35, 100),
                backend=Backend.ConPTY,
            )
            events = queue.Queue()

            def read_terminal():
                try:
                    while text := terminal.read(65536):
                        events.put(text)
                except (EOFError, OSError):
                    pass
                finally:
                    events.put(None)

            threading.Thread(target=read_terminal, daemon=True).start()
            screen = pyte.Screen(100, 35)
            stream = pyte.Stream(screen)
            deadline = time.monotonic() + 30
            preview_seen = False
            changed_during_scan = False
            update_seen_during_scan = False
            removed = False
            removal_seen = False
            recreated_seen = False
            committed = False
            mutations = "--mutations" in sys.argv[2:]
            if mutations and hardlinks:
                raise ValueError("--mutations and --hardlinks test different scenarios")

            def wire(path):
                return "utf16le:" + str(path).encode("utf-16-le").hex()

            def indexed_entries():
                request = urllib.request.Request(
                    endpoint + "/v1/scoped-snapshot",
                    data=json.dumps({"root": wire(root), "scope": wire(root)}).encode(),
                    headers={"Content-Type": "application/json"},
                    method="POST",
                )
                try:
                    with urllib.request.urlopen(request, timeout=1) as response:
                        snapshot = json.load(response)["snapshot"]
                except (OSError, urllib.error.HTTPError):
                    return {}
                if snapshot is None:
                    return {}
                return {entry["path"]: entry for entry in snapshot["entries"]}

            def aliases_are(size):
                entries = indexed_entries()
                if not all(wire(path) in entries for path in (root, sample, *aliases)):
                    return False
                if not all(
                    entries[wire(path)]["observed_bytes"]["apparent"] == {"Known": size}
                    for path in (sample, *aliases)
                ):
                    return False
                total = entries[wire(root)]["subtree_bytes"]["apparent"]
                return total in ({"Known": size}, {"Partial": size})

            if hint_recycling:

                def wait_for_sizes(paths, size):
                    deadline = time.monotonic() + 12
                    while time.monotonic() < deadline:
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=1
                        ) as response:
                            if not any(
                                item["phase"] == "scanning"
                                for item in json.load(response)["progress"]
                            ):
                                raise RuntimeError(
                                    "initial scan ended before hint verification"
                                )
                        entries = indexed_entries()
                        if all(
                            wire(path) in entries
                            and entries[wire(path)]["observed_bytes"]["apparent"]
                            == {"Known": size}
                            for path in paths
                        ):
                            return
                        time.sleep(0.1)
                    raise TimeoutError(f"{len(paths)} hints did not reach size {size}")

                wait_for_sizes(hint_files, 32)
                for wave in (hint_files[:40], hint_files[40:]):
                    for path in wave:
                        path.write_bytes(b"y" * 128)
                    wait_for_sizes(wave, 128)
                print("PASS: more than 64 distinct hints update during the first scan")
                return

            while time.monotonic() < deadline and not (
                recreated_seen and committed
                if mutations
                else update_seen_during_scan and committed
            ):
                try:
                    chunk = events.get(timeout=0.1)
                    if chunk is None:
                        raise RuntimeError("TUI exited during first scan")
                    stream.feed(chunk)
                except queue.Empty:
                    pass
                try:
                    with urllib.request.urlopen(
                        endpoint + "/v1/status", timeout=1
                    ) as response:
                        status = json.load(response)
                except OSError:
                    continue
                revision = max(
                    (item["revision"] for item in status["roots"]), default=0
                )
                text = "\n".join(screen.display)
                phases = {item["phase"] for item in status["progress"]}
                if (
                    "scanning" in phases
                    and "sample.txt" in text
                    and not changed_during_scan
                    and (not hardlinks or aliases_are(32))
                ):
                    preview_seen = True
                    if overflow:
                        sample.write_bytes(b"x" * 128)
                        verify_until = time.monotonic() + 1.5
                        while time.monotonic() < verify_until:
                            if not aliases_are(32):
                                raise RuntimeError(
                                    "oversized alias set was partially updated"
                                )
                            time.sleep(0.05)
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=1
                        ) as response:
                            if not any(
                                item["phase"] == "scanning"
                                for item in json.load(response)["progress"]
                            ):
                                raise RuntimeError(
                                    "initial scan ended before the alias limit check"
                                )
                        print("PASS: oversized alias sets are left for reconciliation")
                        return
                    if replace_alias:
                        alias.unlink()
                        # Preserve the original object's link count while
                        # replacing one previously indexed path with a new object.
                        os.link(sample, root / "002-new-alias.txt")
                        alias.write_bytes(b"other")
                        sample.write_bytes(b"x" * 128)
                        verify_until = time.monotonic() + 1.5
                        while time.monotonic() < verify_until:
                            entries = indexed_entries()
                            item = entries.get(wire(alias))
                            if item and item["observed_bytes"]["apparent"] == {
                                "Known": 128
                            }:
                                raise RuntimeError(
                                    "replacement alias received the old object's metadata"
                                )
                            time.sleep(0.05)
                        with urllib.request.urlopen(
                            endpoint + "/v1/status", timeout=1
                        ) as response:
                            if not any(
                                item["phase"] == "scanning"
                                for item in json.load(response)["progress"]
                            ):
                                raise RuntimeError(
                                    "initial scan ended before the alias check"
                                )
                        print(
                            "PASS: changed hard-link topology is not treated as a verified alias"
                        )
                        return
                    sample.write_bytes(b"x" * 128)
                    changed_during_scan = True
                elif (
                    changed_during_scan
                    and not removed
                    and "scanning" in phases
                    and "128 B" in text
                    and (not hardlinks or aliases_are(128))
                ):
                    update_seen_during_scan = True
                    if mutations:
                        sample.unlink()
                        removed = True
                elif (
                    removed
                    and not removal_seen
                    and "scanning" in phases
                    and "sample.txt" not in text
                    and "128 B" not in text
                ):
                    removal_seen = True
                    sample.write_bytes(b"x" * 64)
                elif removal_seen and "scanning" in phases and "64 B" in text:
                    recreated_seen = True
                if (
                    "complete" in phases
                    and revision > 0
                    and ("64 B" if mutations else "128 B") in text
                ):
                    committed = True
            if (
                not preview_seen
                or not update_seen_during_scan
                or (
                    mutations
                    and (not removal_seen or not recreated_seen or not committed)
                )
                or (not mutations and not committed)
            ):
                raise TimeoutError(
                    f"first scan preview={preview_seen} live_update={update_seen_during_scan} removed={removal_seen} recreated={recreated_seen} committed={committed}:\n"
                    + "\n".join(screen.display)
                )
            if mutations:
                print(
                    "PASS: mutations rendered during the first scan, which then completed"
                )
                return
            sample.write_bytes(b"x" * 256)
            deadline = time.monotonic() + 12
            while "256 B" not in "\n".join(screen.display):
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(
                        "live update did not render:\n" + "\n".join(screen.display)
                    )
                try:
                    chunk = events.get(timeout=remaining)
                except queue.Empty as error:
                    raise TimeoutError("live update did not render") from error
                if chunk is None:
                    raise RuntimeError("TUI exited before the update")
                stream.feed(chunk)
            print(
                "PASS: hard-link aliases update without double-counting during the first scan"
                if hardlinks
                else "PASS: changes rendered during the first scan and after completion"
            )
        finally:
            if terminal and terminal.isalive():
                terminal.terminate(force=True)
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()


if __name__ == "__main__":
    main()
