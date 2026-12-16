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
foreach ($name in @('Get-UserStateDirectory', 'Test-LegacyStateMigration')) {
    $definition = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq $name }, $true)
    if (!$definition) { throw "function $name missing" }
    . ([scriptblock]::Create($definition.Extent.Text))
}
if ($env:ZDIRSTAT_ACTION -eq 'migration') {
    Test-LegacyStateMigration $env:ZDIRSTAT_LEGACY $env:ZDIRSTAT_PROFILE
} else {
    Get-UserStateDirectory $env:ZDIRSTAT_PROFILE $env:ZDIRSTAT_NAME $env:ZDIRSTAT_LEGACY
}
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

        old = root / "old-state"
        destination = root / "new-state"
        environment["ZDIRSTAT_ACTION"] = "migration"
        environment["ZDIRSTAT_LEGACY"] = str(old)
        environment["ZDIRSTAT_PROFILE"] = str(destination)

        def migration(expected):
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
            assert result.stdout.strip() == str(expected), result.stdout

        migration(False)
        old.mkdir()
        (old / "index.sqlite3").write_bytes(b"old")
        migration(True)
        destination.mkdir()
        migration(True)
        (destination / "unrelated").write_bytes(b"keep")
        conflict = subprocess.run(
            ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", HARNESS],
            env=environment,
            capture_output=True,
            text=True,
        )
        assert conflict.returncode != 0 and "preserving both" in conflict.stderr
        assert (destination / "unrelated").read_bytes() == b"keep"
        (destination / "unrelated").unlink()
        (destination / "index.sqlite3").write_bytes(b"new")
        migration(False)
        assert (old / "index.sqlite3").read_bytes() == b"old"


if __name__ == "__main__":
    main()
