"""Check lifecycle argument rejection without contacting a service manager."""

import pathlib
import subprocess
import sys


def rejected(binary, args, text):
    result = subprocess.run(
        [str(binary), "service", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        timeout=5,
    )
    if result.returncode == 0 or text not in result.stderr:
        raise AssertionError(
            f"{args}: unexpected parser result: {result.stdout}\n{result.stderr}"
        )


def main():
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    for verb in ("install", "start", "stop", "restart", "uninstall"):
        rejected(binary, [verb, "--user", "--system"], "cannot be used with")
        rejected(
            binary, [verb, "--user=false", "--system=false"], "cannot be used with"
        )
    rejected(binary, ["install", "--user", "--start=maybe"], "invalid value")
    print("PASS: lifecycle scope conflicts and invalid start values are rejected")


if __name__ == "__main__":
    main()
