"""Check Windows user index path selection without managing a service."""

import os
from pathlib import Path
import subprocess
import tempfile


SCRIPT = Path(__file__).resolve().parents[1] / "service/windows/service.ps1"
HARNESS = r"""
$tokens = $null; $errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile($env:ZDIRSTAT_SCRIPT, [ref]$tokens, [ref]$errors)
if ($errors.Count) { throw $errors[0] }
$definition = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Get-UserStateDirectory' }, $true)
if (!$definition) { throw 'path selector missing' }
. ([scriptblock]::Create($definition.Extent.Text))
Get-UserStateDirectory $env:ZDIRSTAT_PROFILE $env:ZDIRSTAT_NAME $env:ZDIRSTAT_LEGACY
"""


def main():
    with tempfile.TemporaryDirectory(prefix="zdirstat-user-path-") as temporary:
        root = Path(temporary)
        profile = root / "zdirstat"
        nested = profile / "service/user/zdirstat/state"
        legacy = root / "zdirstat-service/zdirstat/state"
        environment = os.environ | {
            "ZDIRSTAT_SCRIPT": str(SCRIPT),
            "ZDIRSTAT_PROFILE": str(profile),
            "ZDIRSTAT_NAME": "zdirstat",
            "ZDIRSTAT_LEGACY": str(legacy),
        }

        def select(expected):
            result = subprocess.run(
                [
                    "powershell.exe",
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    HARNESS,
                ],
                env=environment,
                capture_output=True,
                text=True,
                check=True,
            )
            assert Path(result.stdout.strip()) == expected, result.stdout

        select(profile)
        legacy.mkdir(parents=True)
        select(nested)  # Preserve legacy state even before its index exists.
        (legacy / "index.sqlite3").write_bytes(b"legacy")
        select(nested)  # Installer migrates this legacy state to the nested path.
        profile.mkdir(parents=True, exist_ok=True)
        (profile / "index.sqlite3").write_bytes(b"current")
        select(profile)
        nested.mkdir(parents=True)
        (nested / "index.sqlite3").write_bytes(b"nested")
        select(nested)  # Preserve the path used by existing user services.
        (nested / "index.sqlite3").unlink()
        (nested / "index.sqlite3").mkdir()
        invalid = subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", HARNESS],
            env=environment,
            capture_output=True,
            text=True,
        )
        assert invalid.returncode != 0 and "not a regular file" in invalid.stderr
        environment["ZDIRSTAT_NAME"] = "other"
        select(profile / "service/user/other/state")


if __name__ == "__main__":
    main()
