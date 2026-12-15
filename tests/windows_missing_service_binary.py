"""Exercise an isolated user task after its installed executable disappears."""

import ctypes
import os
import pathlib
import secrets
import socket
import subprocess
import sys
import tempfile


def run(binary, *args):
    return subprocess.run(
        [str(binary), "service", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=60,
    )


def main():
    if os.name != "nt" or ctypes.windll.shell32.IsUserAnAdmin():
        raise SystemExit("Run from an unelevated Windows user account")
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    name = "zdirstat-missing-" + secrets.token_hex(4)
    expected = (
        pathlib.Path(os.environ["LOCALAPPDATA"])
        / "zdirstat"
        / "instances"
        / name
        / "bin"
        / "zdirstat.exe"
    )
    held = expected.with_name("zdirstat.test-held.exe")
    held_again = expected.with_name("zdirstat.test-held-again.exe")
    installed = False
    with tempfile.TemporaryDirectory(prefix="zdirstat-missing-root-") as root:
        try:
            result = run(
                binary,
                "install",
                "--user",
                "--name",
                name,
                "--root",
                root,
                "--start=false",
            )
            if result.returncode:
                raise RuntimeError(
                    f"installation failed: {result.stdout}\n{result.stderr}"
                )
            installed = True
            if not expected.is_file() or held.exists():
                raise RuntimeError(
                    f"unexpected isolated executable location: {expected}"
                )
            fields = dict(
                line.split(" ", 1)
                for line in result.stdout.splitlines()
                if line.startswith(("Config ", "Data "))
            )
            config = pathlib.Path(fields["Config"])
            data = pathlib.Path(fields["Data"])
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            contents = config.read_text(encoding="utf-8")
            if "port = 8118" not in contents:
                raise RuntimeError(f"unexpected generated configuration: {contents}")
            custom = (
                contents.replace("port = 8118", f"port = {port}")
                + "\n# retained custom setting\n"
            )
            config.write_text(custom, encoding="utf-8")
            marker = data / "reinstall-test-marker"
            marker.write_bytes(b"retained")
            result = run(binary, "start", "--user", "--name", name)
            if result.returncode:
                raise RuntimeError(f"start failed: {result.stdout}\n{result.stderr}")
            alternate = pathlib.Path(root) / "alternate"
            alternate.mkdir()
            rejected = run(
                binary,
                "install",
                "--user",
                "--name",
                name,
                "--root",
                str(alternate),
                "--start=false",
            )
            probe = subprocess.run(
                [
                    str(binary),
                    "daemon",
                    "probe",
                    "--data-dir",
                    str(data),
                    "--config",
                    str(config),
                ],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if (
                rejected.returncode == 0
                or probe.returncode
                or config.read_text(encoding="utf-8") != custom
            ):
                raise RuntimeError(
                    "a mismatched root did not leave the running instance and config intact"
                )
            result = run(
                binary,
                "install",
                "--user",
                "--name",
                name,
                "--root",
                root,
                "--start=false",
            )
            if result.returncode:
                raise RuntimeError(
                    f"running reinstall failed: {result.stdout}\n{result.stderr}"
                )
            stopped = subprocess.run(
                [str(binary), "daemon", "stopped", "--data-dir", str(data)],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if (
                stopped.returncode
                or config.read_text(encoding="utf-8") != custom
                or marker.read_bytes() != b"retained"
            ):
                raise RuntimeError(
                    "running reinstall did not stop cleanly or preserve the custom config and data"
                )
            expected.rename(held)
            result = run(binary, "start", "--user", "--name", name)
            if (
                result.returncode == 0
                or "executable is missing" not in result.stderr.lower()
            ):
                raise RuntimeError(
                    f"start did not reject the missing binary: {result.stderr}"
                )
            result = run(
                binary,
                "install",
                "--user",
                "--name",
                name,
                "--root",
                root,
                "--start=false",
            )
            if result.returncode or not expected.is_file():
                raise RuntimeError(
                    f"missing-binary reinstall failed: {result.stdout}\n{result.stderr}"
                )
            if (
                config.read_text(encoding="utf-8") != custom
                or marker.read_bytes() != b"retained"
            ):
                raise RuntimeError(
                    "missing-binary reinstall changed the config or data"
                )
            expected.rename(held_again)
            for action in ("stop", "uninstall"):
                result = run(binary, action, "--user", "--name", name)
                if result.returncode:
                    raise RuntimeError(
                        f"{action} failed: {result.stdout}\n{result.stderr}"
                    )
            installed = False
            check = subprocess.run(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    f"if (Get-ScheduledTask -TaskName '{name}-*' -ErrorAction SilentlyContinue) {{ exit 1 }}",
                ],
                capture_output=True,
                text=True,
                timeout=15,
            )
            if check.returncode:
                raise RuntimeError(f"test task was not removed: {check.stderr}")
            print(
                "PASS: running and missing-binary reinstalls preserve state; missing binary permits stop and uninstall"
            )
        finally:
            if held_again.exists() and not expected.exists():
                held_again.rename(expected)
            elif held.exists() and not expected.exists():
                held.rename(expected)
            if installed:
                result = run(binary, "uninstall", "--user", "--name", name)
                if result.returncode:
                    print(
                        f"Isolated test task {name} needs cleanup: {result.stderr}",
                        file=sys.stderr,
                    )


if __name__ == "__main__":
    main()
