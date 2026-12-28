"""Exercise the Windows installer with an in-memory SCM, never a real service."""

import os
from pathlib import Path
import subprocess
import tempfile


SCRIPT = Path(__file__).resolve().parents[1] / "service/windows/service.ps1"
INJECT = r"""
function Test-Elevated { return $true }
function Assert-AdminOnlyInstallPath { param($Path, $File) if ($Path -eq $env:TEST_DENY_DIR) { throw 'injected destination ACL denial' } }
function Ensure-AdminOnlyDirectory {
    param([string] $Path)
    if (Test-Path -LiteralPath $Path) { Assert-AdminOnlyInstallPath $Path; return }
    [void] [IO.Directory]::CreateDirectory($Path)
    Assert-AdminOnlyInstallPath $Path
}
function New-AdminOnlyFile {
    param([string] $Path)
    [IO.File]::Open($Path, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
}
function Find-Service { return $script:fakeService }
function Get-CimInstance { return $null }
function Get-ProgramDirectory { param($Base, $Name) return $env:TEST_DEFAULT_DIR }
function Get-BinaryHash {
    param($Path)
    if ($env:TEST_TAMPER -eq '1' -and (Split-Path -Parent $Path) -eq $env:TEST_DEFAULT_DIR -and (Split-Path -Leaf $Path) -ne 'zdirstat.exe') { return 'mismatched-copy' }
    $file = [IO.File]::OpenRead($Path)
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try { return [Convert]::ToBase64String($algorithm.ComputeHash($file)) }
    finally { $algorithm.Dispose(); $file.Dispose() }
}
function Get-Service { param($Name) return [pscustomobject]@{ Status = $script:fakeStatus } }
function Start-Service {
    param($Name)
    if ($script:fakeService.PathName -cne $oldLine) { throw 'Refused to start a changed registration' }
    [IO.File]::WriteAllText($env:TEST_RESTARTED, 'restarted')
    $script:fakeStatus = 'Running'
}
function Stop-Instance {
    if ($executable -cne $env:TEST_OLD_EXE -or $commandLine -cne $script:fakeService.PathName) { throw 'Old registration was not retained until stop' }
    [IO.File]::WriteAllText($env:TEST_STOPPED, 'stopped')
    $script:fakeStatus = 'Stopped'
}
function Run-Control { return $true }
function Invoke-CimMethod {
    param($InputObject, $MethodName, $Arguments)
    if ($MethodName -ne 'Change' -or !(Test-Path -LiteralPath $env:TEST_STOPPED)) { throw 'Unexpected SCM operation' }
    if ($env:TEST_FAIL_CHANGE -eq '1') {
        if ($env:TEST_RACE -eq '1') { $script:fakeService.PathName = 'changed elsewhere' }
        return [pscustomobject]@{ ReturnValue = 5 }
    }
    $script:fakeService.PathName = $Arguments.PathName
    [IO.File]::WriteAllText($env:TEST_REGISTRATION, $Arguments.PathName)
    return [pscustomobject]@{ ReturnValue = 0 }
}
$oldArgs = @('service', '--service-manager', 'windows', '--service-scope', 'system', '--service-name', 'zdirstat', '--config', $env:TEST_CONFIG, '--data-dir', $env:TEST_DATA, '--log-dir', $env:TEST_LOG)
$oldLine = (Quote-Argument $env:TEST_OLD_EXE) + ' ' + (($oldArgs | ForEach-Object { Quote-Argument $_ }) -join ' ')
$script:fakeService = [pscustomobject]@{ PathName = $oldLine; StartName = 'LocalSystem' }
$script:fakeStatus = $env:TEST_INITIAL_STATUS
"""


def run_case(
    base: Path,
    fail: bool,
    deny: bool = False,
    initially_running: bool = True,
    race: bool = False,
    use_default: bool = False,
    tamper: bool = False,
):
    base.mkdir()
    old_dir, new_dir, data, logs = (
        base / name for name in ("old", "new", "data", "logs")
    )
    for directory in (old_dir, data, logs):
        directory.mkdir()
    if tamper:
        new_dir.mkdir()
        (new_dir / "zdirstat.exe").write_bytes(b"previous target")
    old = old_dir / "zdirstat.exe"
    old.write_bytes(b"old binary")
    source = base / "source.exe"
    source.write_bytes(b"replacement binary")
    config = base / "config.toml"
    config.write_text("[daemon]\nroots = []\n", encoding="utf-8")
    env = os.environ.copy()
    env.update(
        TEST_OLD_EXE=str(old),
        TEST_CONFIG=str(config),
        TEST_DATA=str(data),
        TEST_LOG=str(logs),
        TEST_STOPPED=str(base / "stopped"),
        TEST_REGISTRATION=str(base / "registration"),
        TEST_RESTARTED=str(base / "restarted"),
        TEST_INITIAL_STATUS="Running" if initially_running else "Stopped",
        TEST_RACE="1" if race else "0",
        TEST_FAIL_CHANGE="1" if fail else "0",
        TEST_DENY_DIR=str(new_dir) if deny else "",
        TEST_DEFAULT_DIR=str(new_dir),
        TEST_TAMPER="1" if tamper else "0",
    )
    text = SCRIPT.read_text(encoding="utf-8")
    marker = "try {\n    $options = @{}"
    assert text.count(marker) == 1
    text = (
        "function Assert-AdminOnlyInstallPath { param($Path, $File) }\n"
        + text.replace(marker, INJECT + "\n" + marker)
    )
    harness = base / "installer.ps1"
    harness.write_text(text, encoding="utf-8")
    command = [
        "powershell.exe",
        "-NoProfile",
        "-NonInteractive",
        "-File",
        str(harness),
        "-Install=system",
        "-Binary",
        str(source),
    ]
    if not use_default:
        command.extend(["-InstallDir", str(new_dir)])
    result = subprocess.run(
        command,
        env=env,
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert old.read_bytes() == b"old binary"
    assert config.read_text(encoding="utf-8") == "[daemon]\nroots = []\n"
    if deny:
        assert (
            result.returncode != 0
            and "injected destination ACL denial" in result.stderr
        )
        assert not (base / "stopped").exists()
        assert not (base / "registration").exists()
        assert not (new_dir / "zdirstat.exe").exists()
        return
    assert (base / "stopped").read_text() == "stopped", result.stderr
    if tamper:
        assert result.returncode != 0 and "did not match the source" in result.stderr
        assert (new_dir / "zdirstat.exe").read_bytes() == b"previous target"
        assert not (base / "registration").exists()
        assert (base / "restarted").exists()
        assert sorted(p.name for p in new_dir.iterdir()) == ["zdirstat.exe"]
        return
    assert (new_dir / "zdirstat.exe").read_bytes() == b"replacement binary"
    if fail:
        assert result.returncode != 0 and "failed with code 5" in result.stderr, (
            result.stderr
        )
        assert not (base / "registration").exists()
        assert (base / "restarted").exists() == (initially_running and not race)
        if race:
            assert "registration changed" in result.stderr
    else:
        assert result.returncode == 0, result.stderr
        assert str(new_dir / "zdirstat.exe") in (base / "registration").read_text()
        assert not (base / "restarted").exists()


if __name__ == "__main__":
    if os.name != "nt":
        raise SystemExit("Windows only")
    with tempfile.TemporaryDirectory(prefix="zdirstat-relocation-") as temp:
        run_case(Path(temp) / "success", False)
        run_case(Path(temp) / "default", False, use_default=True)
        run_case(Path(temp) / "failure", True)
        run_case(Path(temp) / "failure-stopped", True, initially_running=False)
        run_case(Path(temp) / "failure-race", True, race=True)
        run_case(Path(temp) / "default-failure", True, use_default=True)
        run_case(Path(temp) / "mismatch", False, tamper=True)
        run_case(Path(temp) / "denied", False, True)
    print("PASS: explicit relocation preserves the old binary and fences SCM changes")
