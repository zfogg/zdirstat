# Run with powershell.exe or pwsh.exe -NoProfile -File.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if (!(Get-Command Assert-AdminOnlyInstallPath -ErrorAction SilentlyContinue)) {
    . (Join-Path $PSScriptRoot 'permissions.ps1')
}

function Show-Help {
    @'
Usage: service.ps1 -Install system|user [-Binary PATH] [-Config PATH]
       service.ps1 -Install=system|user [-Stage DIR] [install options]
       service.ps1 -Start|-Stop|-Restart|-Status|-Remove [-Scope system|user] [-ControlBinary PATH]

User scope is the default. User installations use an interactive logon task
with limited privileges. System installations use the Windows Service Control
Manager with LocalSystem and require an elevated PowerShell.
Use -Name NAME for a separate instance (default: zdirstat).
-Stage generates an inspectable definition without registration or elevation.
-Remove unregisters the service and preserves its config and index.
-ControlBinary supplies zdirstat for a writer-lease check if the installed executable is missing.
'@
}

function Quote-Argument([string] $Value) {
    # CommandLineToArgvW rules, including sequences before a closing quote.
    '"' + ($Value -replace '(\\*)"', '$1$1\"' -replace '(\\+)$', '$1$1') + '"'
}

function Absolute-Path([string] $Value) {
    if ($Value -notmatch '^(?:[A-Za-z]:[\\/]|\\\\[^\\]+\\[^\\]+)' -or $Value -match '[\x00-\x1f"]') {
        throw "Expected an absolute Windows path, got '$Value'."
    }
    [IO.Path]::GetFullPath($Value)
}

function Get-UserStateDirectory([string] $ProfileData, [string] $Name, [string] $LegacyData) {
    $nested = Join-Path (Join-Path (Join-Path $ProfileData 'service') 'user') "$Name\state"
    if ($Name -ne 'zdirstat') { return $nested }
    $currentIndex = Join-Path $ProfileData 'index.sqlite3'
    $nestedIndex = Join-Path $nested 'index.sqlite3'
    $legacyIndex = Join-Path $LegacyData 'index.sqlite3'
    foreach ($directory in @($nested, $LegacyData)) {
        if ((Test-Path -LiteralPath $directory) -and !(Test-Path -LiteralPath $directory -PathType Container)) {
            throw "Index state path is not a directory: $directory"
        }
    }
    foreach ($candidateIndex in @($nestedIndex, $currentIndex, $legacyIndex)) {
        if ((Test-Path -LiteralPath $candidateIndex) -and !(Test-Path -LiteralPath $candidateIndex -PathType Leaf)) {
            throw "Index path is not a regular file: $candidateIndex"
        }
    }
    if (Test-Path -LiteralPath $nestedIndex -PathType Leaf) { return $nested }
    if (Test-Path -LiteralPath $currentIndex -PathType Leaf) { return $ProfileData }
    if ((Test-Path -LiteralPath $legacyIndex -PathType Leaf) -or
        (Test-Path -LiteralPath $nested -PathType Container) -or
        (Test-Path -LiteralPath $LegacyData -PathType Container)) { return $nested }
    return $ProfileData
}

function Test-LegacyStateMigration([string] $LegacyData, [string] $Data) {
    if (!(Test-Path -LiteralPath $LegacyData -PathType Container)) { return $false }
    if (Test-Path -LiteralPath (Join-Path $Data 'index.sqlite3') -PathType Leaf) { return $false }
    if (Test-Path -LiteralPath $Data) {
        if (!(Test-Path -LiteralPath $Data -PathType Container) -or
            (Get-ChildItem -LiteralPath $Data -Force | Select-Object -First 1)) {
            throw "The new state directory '$Data' is not empty; preserving both locations."
        }
    }
    return $true
}

function Copy-LegacyUserState([string] $Binary, [string] $LegacyData, [string] $Data, [string] $LegacyConfig) {
    $database = Join-Path $LegacyData 'index.sqlite3'
    if (Test-Path -LiteralPath $database) { Assert-RegularFile $database }
    if (!(Test-Path -LiteralPath $database -PathType Leaf) -and
        (Test-Path -LiteralPath "$database-wal")) {
        throw "The legacy index has a WAL but no database; preserving '$LegacyData' for recovery."
    }
    Ensure-Directory $Data
    $sqliteFiles = @('index.sqlite3', 'index.sqlite3-wal', 'index.sqlite3-shm', 'index.sqlite3-journal', 'writer.lock')
    Get-ChildItem -LiteralPath $LegacyData -Force | Where-Object { $sqliteFiles -notcontains $_.Name } | ForEach-Object {
        if (Test-Path -LiteralPath (Join-Path $Data $_.Name)) {
            throw "The destination already contains '$($_.Name)'; preserving both locations."
        }
        Copy-Item -LiteralPath $_.FullName -Destination $Data -Recurse -Force
    }
    if (Test-Path -LiteralPath $database -PathType Leaf) {
        Assert-RegularFile $database
        $migration = @('service', '__migrate-index', '--source-data', $LegacyData, '--target-data', $Data)
        if (Test-Path -LiteralPath $LegacyConfig -PathType Leaf) { $migration += @('--source-config', $LegacyConfig) }
        & $Binary @migration
        if ($LASTEXITCODE -ne 0) { throw "Could not migrate the legacy index at '$LegacyData'; the original was retained." }
    }
}

function Test-Elevated {
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Ensure-Directory([string] $Path) {
    [void] [IO.Directory]::CreateDirectory($Path)
    if ((Get-Item -LiteralPath $Path -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Service directory '$Path' is a reparse point."
    }
}

function Find-ConfigRoot([string[]] $Candidates, [string] $Scope, [string] $Name) {
    # Prefer a location with real configuration over an empty directory, while
    # honoring the requested priority when several configurations exist.
    foreach ($candidate in $Candidates) {
        $serviceConfig = Join-Path (Join-Path (Join-Path (Join-Path $candidate 'service') $Scope) $Name) 'config.toml'
        if ((Test-Path -LiteralPath (Join-Path $candidate 'config.toml') -PathType Leaf) -or
            (Test-Path -LiteralPath $serviceConfig -PathType Leaf)) { return $candidate }
    }
    # Empty legacy directories are not configuration and must not override
    # the preferred AppData location for a new service.
    return $Candidates[0]
}

function Get-ProgramDirectory([string] $Base, [string] $Name) {
    if ($Name -eq 'zdirstat') { return Join-Path $Base 'bin' }
    return Join-Path (Join-Path (Join-Path $Base 'instances') $Name) 'bin'
}

function Test-SameServicePath([string] $Left, [string] $Right) {
    [StringComparer]::OrdinalIgnoreCase.Equals(
        ([IO.Path]::GetFullPath($Left)).TrimEnd('\'),
        ([IO.Path]::GetFullPath($Right)).TrimEnd('\'))
}

function Replace-InstalledExecutable([string] $Temporary, [string] $Destination, [string] $Backup) {
    [IO.File]::Replace($Temporary, $Destination, $Backup)
}

# A name collision must not delete a file this invocation did not create.
# As with the rest of installation, the destination directory must be trusted.
function Install-ExecutableAtomically([string] $Source, [string] $Destination, [string] $Temporary, [string] $Backup, [string] $ExpectedHash, [bool] $Protected = $false) {
    if (!$ExpectedHash) { $ExpectedHash = Get-BinaryHash $Source }
    $temporaryCreated = $false
    $backupCreated = $false
    $replacementAttempted = $false
    $replacementCompleted = $false
    try {
        $sourceStream = [IO.File]::Open($Source, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::Read)
        try {
            $temporaryStream = if ($Protected) { New-AdminOnlyFile $Temporary } else { [IO.File]::Open($Temporary, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None) }
            $temporaryCreated = $true
            try { $sourceStream.CopyTo($temporaryStream) } finally { $temporaryStream.Dispose() }
        } finally { $sourceStream.Dispose() }
        if ((Get-BinaryHash $Temporary) -cne $ExpectedHash) {
            throw 'The copied service executable did not match the source; the previous executable was retained.'
        }
        if (Test-Path -LiteralPath $Destination) {
            $backupStream = if ($Protected) { New-AdminOnlyFile $Backup } else { [IO.File]::Open($Backup, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None) }
            $backupCreated = $true
            $backupStream.Dispose()
            $replacementAttempted = $true
            try {
                Replace-InstalledExecutable $Temporary $Destination $Backup
            } catch {
                throw "Executable replacement failed; preserve '$Temporary' and '$Backup' for recovery: $($_.Exception.Message)"
            }
            $replacementCompleted = $true
            $temporaryCreated = $false
        } else {
            [IO.File]::Move($Temporary, $Destination)
            $temporaryCreated = $false
        }
    } finally {
        # ReplaceFile can fail after moving the old destination to Backup.
        # Preserve both names when replacement was attempted but failed.
        if (!$replacementAttempted -or $replacementCompleted) {
            if ($temporaryCreated -and (Test-Path -LiteralPath $Temporary)) { Remove-Item -LiteralPath $Temporary }
            if ($backupCreated -and (Test-Path -LiteralPath $Backup)) { Remove-Item -LiteralPath $Backup }
        }
    }
}

function Assert-RegularFile([string] $Path) {
    if ((Test-Path -LiteralPath $Path) -and
        ((Get-Item -LiteralPath $Path -Force).Attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory))) {
        throw "Service file '$Path' must be a regular file."
    }
}

function Copy-SystemIndexIfNeeded([string] $Binary, [string] $Target, [string] $ProgramDataState, [string] $ProgramDataConfig, [string] $ProfileData, [string] $Config, [string] $LegacyData, [string] $LegacyConfig) {
    $candidates = @(
        @{ Data = $ProgramDataState; Config = $ProgramDataConfig; Protected = $true; Profile = $false },
        @{ Data = $LegacyData; Config = $LegacyConfig; Protected = $true; Profile = $false }
    )
    if ($ProfileData) { $candidates += @{ Data = $ProfileData; Config = $Config; Protected = $false; Profile = $true } }
    foreach ($candidate in $candidates) {
        $oldIndex = Join-Path $candidate.Data 'index.sqlite3'
        if (!(Test-Path -LiteralPath $oldIndex -PathType Leaf)) { continue }
        Assert-RegularFile $oldIndex
        if ($candidate.Protected) {
            Assert-AdminOnlyInstallPath $candidate.Data
            Assert-AdminOnlyInstallPath $oldIndex $true
        }
        if (Test-Path -LiteralPath (Join-Path $Target 'index.sqlite3')) {
            Write-Warning "An existing index remains at '$($candidate.Data)'; the destination index was not overwritten."
            return
        }
        $migration = @('service', '__migrate-index', '--source-data', $candidate.Data, '--target-data', $Target)
        if (Test-Path -LiteralPath $candidate.Config -PathType Leaf) {
            Assert-RegularFile $candidate.Config
            if ($candidate.Protected) { Assert-AdminOnlyInstallPath $candidate.Config $true }
            $migration += @('--source-config', $candidate.Config)
        }
        if ($candidate.Profile) {
            $expectedConfig = if (Test-Path -LiteralPath $Config -PathType Leaf) { $Config }
                elseif (Test-Path -LiteralPath $ProgramDataConfig -PathType Leaf) { $ProgramDataConfig }
                elseif (Test-Path -LiteralPath $LegacyConfig -PathType Leaf) { $LegacyConfig }
                elseif ($options -and $options.ContainsKey('Config')) { $options['Config'] }
                else { '' }
            if (!$expectedConfig -or !(Test-Path -LiteralPath $expectedConfig -PathType Leaf)) {
                Write-Warning "The profile index at '$($candidate.Data)' was retained; its roots cannot be matched to a system configuration."
                return
            }
            $migration += @('--expected-config', $expectedConfig)
        }
        & $Binary @migration
        if ($LASTEXITCODE -ne 0) { throw "Could not migrate the existing index at '$($candidate.Data)'; the original was retained." }
        return
    }
}

function Get-BinaryHash([string] $Path) {
    $file = [IO.File]::OpenRead($Path)
    $algorithm = [Security.Cryptography.SHA256]::Create()
    try {
        [Convert]::ToBase64String($algorithm.ComputeHash($file))
    } finally {
        $algorithm.Dispose()
        $file.Dispose()
    }
}

function Copy-VerifiedConfig([string] $Source, [string] $Directory, [string] $ExpectedDigest, [bool] $Protected = $false) {
    if ($ExpectedDigest -and $ExpectedDigest -notmatch '^[0-9a-fA-F]{64}$') { throw 'Invalid generated configuration digest.' }
    $destination = Join-Path $Directory ([IO.Path]::GetRandomFileName())
    $created = $false
    try {
        $output = if ($Protected) { New-AdminOnlyFile $destination } else { [IO.File]::Open($destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None) }
        $created = $true
        try {
            $inputFile = [IO.File]::OpenRead($Source)
            try {
                $buffer = New-Object byte[] 65536
                $total = 0
                while (($count = $inputFile.Read($buffer, 0, $buffer.Length)) -gt 0) {
                    $total += $count
                    if ($total -gt 1048576) { throw 'Generated service configuration exceeds its size limit.' }
                    $output.Write($buffer, 0, $count)
                }
                $output.Flush($true)
            } finally { $inputFile.Dispose() }
        } finally { $output.Dispose() }
        $actual = [BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $destination))).Replace('-', '')
        if ($ExpectedDigest -and $actual -ine $ExpectedDigest) { throw 'Generated service configuration changed before installation.' }
        return $destination
    } catch {
        if ($created) { Remove-Item -LiteralPath $destination -Force -ErrorAction SilentlyContinue }
        throw
    }
}

function Assert-ConfigMatchesSnapshot([string] $Config, [string] $Snapshot) {
    if ((Get-BinaryHash $Config) -cne (Get-BinaryHash $Snapshot)) {
        throw "Service configuration at '$Config' changed during installation; retry."
    }
}

function Copy-VerifiedExecutable([string] $Source, [string] $Directory, [string] $ExpectedDigest, [string] $ExpectedBytes, [bool] $Protected = $false) {
    if ($ExpectedDigest -notmatch '^[0-9a-fA-F]{64}$') { throw 'Invalid running executable digest.' }
    [long] $expectedSize = 0
    if (![long]::TryParse($ExpectedBytes, [ref] $expectedSize) -or $expectedSize -le 0 -or $expectedSize -gt 1073741824) {
        throw 'Invalid running executable size.'
    }
    $destination = Join-Path $Directory (([IO.Path]::GetRandomFileName()) + '.exe')
    $created = $false
    try {
        $output = if ($Protected) { New-AdminOnlyFile $destination } else { [IO.File]::Open($destination, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None) }
        $created = $true
        try {
            $inputFile = [IO.File]::OpenRead($Source)
            try {
                $buffer = New-Object byte[] 65536
                [long] $total = 0
                while (($count = $inputFile.Read($buffer, 0, $buffer.Length)) -gt 0) {
                    $total += $count
                    if ($total -gt $expectedSize) { throw 'Running executable changed before installation.' }
                    $output.Write($buffer, 0, $count)
                }
                if ($total -ne $expectedSize) { throw 'Running executable changed before installation.' }
                $output.Flush($true)
            } finally { $inputFile.Dispose() }
        } finally { $output.Dispose() }
        $actual = [BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $destination))).Replace('-', '')
        if ($actual -ine $ExpectedDigest) { throw 'Running executable changed before installation.' }
        return $destination
    } catch {
        if ($created) { Remove-Item -LiteralPath $destination -Force -ErrorAction SilentlyContinue }
        throw
    }
}

function Find-Service {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$backendName'"
}

function Split-CommandLine([string] $Line) {
    if (!('Zdirstat.NativeArguments' -as [type])) {
        Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
namespace Zdirstat {
  public static class NativeArguments {
    [DllImport("shell32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
    public static extern IntPtr CommandLineToArgvW(string commandLine, out int count);
    [DllImport("kernel32.dll")] public static extern IntPtr LocalFree(IntPtr pointer);
  }
}
"@
    }
    $count = 0
    $pointer = [Zdirstat.NativeArguments]::CommandLineToArgvW($Line, [ref] $count)
    if ($pointer -eq [IntPtr]::Zero) { throw 'Could not parse the installed service command line.' }
    try {
        $result = for ($i = 0; $i -lt $count; $i++) {
            [Runtime.InteropServices.Marshal]::PtrToStringUni([Runtime.InteropServices.Marshal]::ReadIntPtr($pointer, $i * [IntPtr]::Size))
        }
        return ,$result
    } finally { [void] [Zdirstat.NativeArguments]::LocalFree($pointer) }
}

function Assert-WritableDirectory([string] $Path) {
    $probe = $null
    try {
        Ensure-Directory $Path
        $probe = Join-Path $Path ([IO.Path]::GetRandomFileName())
        $handle = [IO.File]::Open($probe, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        $handle.Dispose()
    } catch { throw "Cannot install to '$Path': $($_.Exception.Message). Check elevation and filesystem permissions." }
    finally { if ($probe -and (Test-Path -LiteralPath $probe)) { Remove-Item -LiteralPath $probe -Force } }
}

function Find-Task {
    Get-ScheduledTask -TaskPath '\' -TaskName $backendName -ErrorAction SilentlyContinue
}

function Test-TaskRunning {
    $scheduler = New-Object -ComObject 'Schedule.Service'
    $scheduler.Connect()
    $scheduler.GetFolder('\').GetTask($backendName).GetInstances(0).Count -gt 0
}

function Get-ControlExecutable {
    if (Test-Path -LiteralPath $executable -PathType Leaf) {
        if ($scope -eq 'system') { Assert-AdminOnlyInstallPath $executable $true }
        return $executable
    }
    if ($verifiedBinary) { return $verifiedBinary }
    $fallback = $null
    if ($options.ContainsKey('ControlBinary')) {
        $fallback = Absolute-Path $options['ControlBinary']
    } elseif ($action -eq 'Install' -and $options.ContainsKey('Binary')) {
        $fallback = Absolute-Path $options['Binary']
    }
    if ($fallback -and (Test-Path -LiteralPath $fallback -PathType Leaf)) {
        if ($scope -ne 'system') { return $fallback }
        if (!$options.ContainsKey('BinaryDigest')) {
            Assert-AdminOnlyInstallPath $fallback $true
            return $fallback
        }
        # The caller holds the verified image open while this protected copy is
        # created. Never run a user-writable fallback from an elevated shell.
        Assert-AdminOnlyInstallPath $systemProfile
        $script:verifiedBinary = Copy-VerifiedExecutable $fallback $systemProfile $options['BinaryDigest'] $options['BinaryBytes'] $true
        Assert-AdminOnlyInstallPath $script:verifiedBinary $true
        return $script:verifiedBinary
    }
    throw "The installed executable is missing at '$executable'; provide a zdirstat executable to check the writer lease."
}

function Run-Control([string] $Verb, [switch] $Quiet) {
    $arguments = @('daemon', $Verb, '--data-dir', $data)
    if ($Verb -eq 'probe') { $arguments += @('--config', $config) }
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = Get-ControlExecutable
    $info.Arguments = ($arguments | ForEach-Object { Quote-Argument $_ }) -join ' '
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $process = [Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (!$process.WaitForExit(4000)) {
            $process.Kill()
            return $false
        }
        $script:lastDiagnostic = ($stderr.GetAwaiter().GetResult()).Trim()
        $report = ($stdout.GetAwaiter().GetResult()).Trim()
        if (!$Quiet -and $report) { Write-Host $report }
        return $process.ExitCode -eq 0
    } finally {
        $process.Dispose()
    }
}

function Wait-State([string] $Description, [scriptblock] $Check, [int] $Seconds) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        if (& $Check) { return }
        Start-Sleep -Milliseconds 300
    } while ($clock.Elapsed.TotalSeconds -lt $Seconds)
    throw "Timed out waiting for $Description for $scope instance $name. $lastDiagnostic See '$log'."
}

function Get-AccountSid([string] $Account) {
    if ($Account -match '^S-1-') { return $Account }
    ([Security.Principal.NTAccount]::new($Account)).Translate([Security.Principal.SecurityIdentifier]).Value
}

function Assert-Installed([switch] $RequireExecutable) {
    if ($RequireExecutable -and !(Test-Path -LiteralPath $executable -PathType Leaf)) { throw "Installed executable is missing at '$executable'." }
    if ($scope -eq 'system') {
        $service = Find-Service
        if (!$service -or $service.PathName -cne $commandLine -or $service.StartName -notmatch '^(LocalSystem|\.\\LocalSystem)$') {
            throw "No matching SCM registration for $backendName."
        }
    } else {
        $task = Find-Task
        if (!$task -or $task.Actions.Count -ne 1 -or $task.Actions[0].Execute -cne $executable -or
            $task.Actions[0].Arguments -cne $daemonArguments -or $task.Principal.RunLevel -ne 'Limited' -or
            $task.Principal.LogonType -ne 'Interactive' -or (Get-AccountSid $task.Principal.UserId) -ne $sid) {
            throw "No matching Scheduled Task registration for $backendName."
        }
    }
}

function Update-SystemRegistration([object] $Existing, [string] $Desired) {
    if ($Existing.PathName -ceq $Desired) { return }
    $current = Find-Service
    if (!$current -or $current.PathName -cne $Existing.PathName -or $current.StartName -notmatch '^(LocalSystem|\.\\LocalSystem)$') {
        throw 'The SCM registration changed during reinstall; retry after inspecting it.'
    }
    $result = Invoke-CimMethod -InputObject $current -MethodName Change -Arguments @{ PathName = $Desired }
    if ($result.ReturnValue -ne 0) { throw "SCM registration update failed with code $($result.ReturnValue)." }
}

function Start-Instance {
    if ($scope -eq 'system') {
        Start-Service -Name $backendName
    } else {
        Enable-ScheduledTask -TaskName $backendName | Out-Null
        if (!(Test-TaskRunning)) { Start-ScheduledTask -TaskName $backendName }
    }
    Wait-State "the API on the configured port (check [api].port for a scope collision)" {
        Run-Control 'probe'
    } 30
}

function Stop-Instance {
    if ($scope -eq 'system') {
        $service = Get-Service -Name $backendName
        if ($service.Status -notin @('Stopped', 'StopPending')) { $service.Stop() }
        $service.WaitForStatus([ServiceProcess.ServiceControllerStatus]::Stopped, [TimeSpan]::FromSeconds(45))
    } else {
        # Disable first to prevent a concurrent logon trigger from starting a
        # second process during stop. Remove only after graceful shutdown.
        Disable-ScheduledTask -TaskName $backendName | Out-Null
        Wait-State 'the task to stop cleanly' {
            if (!(Test-TaskRunning) -and (Run-Control 'stopped' -Quiet)) { return $true }
            [void] (Run-Control 'request-stop' -Quiet)
            return $false
        } 45
    }
    Wait-State 'the writer lease to be released' { Run-Control 'stopped' -Quiet } 45
}

$restoreServiceOnError = $false
$verifiedConfig = $null
$existingConfigSnapshot = $null
$verifiedBinary = $null
try {
    $options = @{}
    for ($index = 0; $index -lt $args.Count; $index++) {
        $argument = [string] $args[$index]
        if ($argument -notmatch '^-(Help|Install|Start|Stop|Restart|Status|Remove|Scope|Name|Binary|BinaryDigest|BinaryBytes|ControlBinary|Config|ConfigDigest|Stage|InstallDir|ValidateConfig|CheckRoot|CheckMethod|CheckPort)(?:=(.*))?$') {
            throw "Unknown option '$argument'. See -Help."
        }
        $key = $Matches[1]
        if ($options.ContainsKey($key)) { throw "Option '-$key' was given twice." }
        if ($key -in @('Install', 'Scope', 'Name', 'Binary', 'BinaryDigest', 'BinaryBytes', 'ControlBinary', 'Config', 'ConfigDigest', 'Stage', 'InstallDir')) {
            if ($Matches.ContainsKey(2)) {
                $value = $Matches[2]
            } else {
                $index++
                if ($index -ge $args.Count -or $args[$index] -like '-*') { throw "Option '-$key' requires a value." }
                $value = [string] $args[$index]
            }
            if (!$value) { throw "Option '-$key' requires a value." }
            $options[$key] = $value
        } else {
            if ($Matches.ContainsKey(2)) { throw "Option '-$key' does not accept a value." }
            $options[$key] = $true
        }
    }
    if ($options.ContainsKey('Help')) { Show-Help; exit 0 }
    $actions = @(@('Install', 'Start', 'Stop', 'Restart', 'Status', 'Remove') | Where-Object { $options.ContainsKey($_) })
    if ($actions.Count -ne 1) { throw 'Choose one lifecycle operation. See -Help.' }
    $action = $actions[0]
    $scope = 'user'
    $name = 'zdirstat'
    if ($options.ContainsKey('Name')) { $name = $options['Name'] }
    if ($name -cnotmatch '^[a-z0-9](?:[a-z0-9-]{0,38}[a-z0-9])?$') { throw "Invalid instance name '$name'." }
    if ($options.ContainsKey('Scope')) { $scope = $options['Scope'] }
    if ($action -eq 'Install') {
        if ($options.ContainsKey('Scope') -and $scope -ne $options['Install']) { throw '-Scope disagrees with -Install.' }
        $scope = $options['Install']
    } elseif ($options.ContainsKey('Binary') -or $options.ContainsKey('Config') -or $options.ContainsKey('ConfigDigest') -or $options.ContainsKey('Stage') -or $options.ContainsKey('InstallDir') -or $options.ContainsKey('ValidateConfig') -or $options.ContainsKey('CheckRoot') -or $options.ContainsKey('CheckMethod') -or $options.ContainsKey('CheckPort')) {
        throw 'Install options require -Install.'
    }
    if ($scope -notin @('system', 'user')) { throw "Invalid service scope '$scope'." }
    if (($options.ContainsKey('CheckRoot') -or $options.ContainsKey('CheckMethod') -or $options.ContainsKey('CheckPort')) -and !$options.ContainsKey('ValidateConfig')) { throw 'Config checks require -ValidateConfig.' }
    if ($options.ContainsKey('ValidateConfig') -and !$options.ContainsKey('Config')) { throw 'Config validation requires -Config.' }
    if ($options.ContainsKey('ConfigDigest') -and !$options.ContainsKey('Config')) { throw 'Config digest requires -Config.' }
    if ($options.ContainsKey('BinaryDigest') -ne $options.ContainsKey('BinaryBytes') -or
        ($options.ContainsKey('BinaryDigest') -and !(($action -eq 'Install' -and $options.ContainsKey('Binary')) -or
            ($action -ne 'Install' -and $options.ContainsKey('ControlBinary'))))) {
        throw 'Binary digest and size must be supplied together with the appropriate executable.'
    }
    $scope = $scope.ToLowerInvariant()
    $stage = $options['Stage']
    if ($scope -eq 'system' -and !$stage -and $action -ne 'Status' -and !(Test-Elevated)) {
        throw "System scope requires an elevated PowerShell. Rerun in one, for example: & '$PSCommandPath' -Install system"
    }

    $windowsIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $sid = $windowsIdentity.User.Value
    if ($scope -eq 'system') {
        $backend = 'Windows Service Control Manager'
        $backendName = $name
        $identity = 'LocalSystem'
        $base = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'zdirstat'
        $legacyBase = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'zdirstat-service'
    } else {
        $backend = 'Windows Task Scheduler'
        $backendName = "$name-$sid"
        $identity = $windowsIdentity.Name
        $base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'zdirstat'
        $legacyBase = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'zdirstat-service'
    }
    $legacyHome = Join-Path $legacyBase $name
    $legacyExecutable = Join-Path (Join-Path $legacyHome 'bin') 'zdirstat.exe'
    $legacyConfigDirectory = Join-Path $legacyHome 'config'
    $legacyData = Join-Path $legacyHome 'state'
    $programDataHome = Join-Path (Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'zdirstat') 'service'
    if ($name -ne 'zdirstat') { $programDataHome = Join-Path $programDataHome $name }
    $programDataState = Join-Path $programDataHome 'state'
    $programDataConfig = Join-Path (Join-Path $programDataHome 'config') 'config.toml'
    $legacyProgramDataHome = Join-Path (Join-Path (Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) 'zdirstat') 'service') $name
    $legacyProgramDataState = Join-Path $legacyProgramDataHome 'state'
    $legacyProgramDataConfig = Join-Path (Join-Path $legacyProgramDataHome 'config') 'config.toml'
    $program = if ($stage) { Join-Path (Absolute-Path $stage) 'bin' } else { Get-ProgramDirectory $base $name }
    if ($options.ContainsKey('InstallDir')) {
        if ($scope -ne 'system') { throw '-InstallDir applies only to system scope.' }
        $program = Absolute-Path $options['InstallDir']
    }
    $requestedProgram = $program
    $executable = Join-Path $program 'zdirstat.exe'
    $configDirectory = if ($stage) { Join-Path (Absolute-Path $stage) 'config' } else { '' }
    $data = if ($stage) { Join-Path (Absolute-Path $stage) 'state' } else { '' }
    $profileData = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'zdirstat'
    $logDirectory = Join-Path ([IO.Path]::GetTempPath()) 'zdirstat'
    if (!$stage) {
        $appConfig = Join-Path ([Environment]::GetFolderPath('ApplicationData')) 'zdirstat'
        $profile = [Environment]::GetFolderPath('UserProfile')
        $candidates = @($appConfig, (Join-Path $profile '.config\zdirstat'), (Join-Path $profile '.zdirstat'))
        $configRoot = Find-ConfigRoot $candidates $scope $name
        $configDirectory = Join-Path (Join-Path (Join-Path $configRoot 'service') $scope) $name
        if ($scope -eq 'system') {
            $systemProfile = Join-Path $env:WINDIR 'System32\config\systemprofile\AppData\Local'
            $data = Join-Path $systemProfile 'zdirstat'
            if ($name -ne 'zdirstat') { $data = Join-Path $data $name }
            $logDirectory = Join-Path $data 'logs'
        } else {
            $data = Get-UserStateDirectory $profileData $name $legacyData
        }
    }
    $config = Join-Path $configDirectory 'config.toml'
    $requestedConfig = $config
    $requestedData = $data
    $requestedLogDirectory = $logDirectory
    $approvedHash = ''
    $registeredHash = ''
    # Preserve the registered state paths and approved config hash.
    $registration = if (!$stage -and $scope -eq 'system') { Find-Service } else { $null }
    $task = if (!$stage -and $scope -eq 'user') { Find-Task } else { $null }
    $relocateProgram = $null
    $relocateLegacyState = $false
    if ($registration -or $task) {
        $registeredLine = if ($registration) { $registration.PathName } else { (Quote-Argument $task.Actions[0].Execute) + ' ' + $task.Actions[0].Arguments }
        $parts = Split-CommandLine $registeredLine
        if ($parts.Count -lt 4 -or $parts[1] -ne 'service') { throw "Unexpected existing registration for $backendName." }
        $values = @{}
        for ($i = 2; $i + 1 -lt $parts.Count; $i += 2) { $values[$parts[$i]] = $parts[$i + 1] }
        if ($values['--service-manager'] -ne 'windows' -or $values['--service-scope'] -ne $scope -or $values['--service-name'] -ne $backendName) { throw "Existing registration does not match $backendName." }
        $executable = Absolute-Path $parts[0]
        $program = Split-Path -Parent $executable
        if ($action -eq 'Install' -and $scope -eq 'system') {
            if (!( [StringComparer]::OrdinalIgnoreCase.Equals($requestedProgram.TrimEnd('\'), $program.TrimEnd('\')) )) {
                $relocateProgram = $requestedProgram
            }
        }
        $config = Absolute-Path $values['--config']
        $configDirectory = Split-Path -Parent $config
        $data = Absolute-Path $values['--data-dir']
        $logDirectory = Absolute-Path $values['--log-dir']
        if ($values.ContainsKey('--config-sha256')) { $approvedHash = $values['--config-sha256']; $registeredHash = $approvedHash }
        if ($action -eq 'Install' -and $scope -eq 'system' -and (
            ((Test-SameServicePath $data $programDataState) -and (Test-SameServicePath $config $programDataConfig)) -or
            ((Test-SameServicePath $data $legacyProgramDataState) -and (Test-SameServicePath $config $legacyProgramDataConfig))
        )) {
            $relocateLegacyState = $true
        }
    }
    $log = if ($registration -or $task) {
        "$logDirectory (existing registration; filename depends on installed version)"
    } else {
        Join-Path $logDirectory 'service.<pid>.log'
    }
    function Set-CommandLine {
        $arguments = @('service', '--service-manager', 'windows', '--service-scope', $scope,
            '--service-name', $backendName, '--config', $config, '--data-dir', $data, '--log-dir', $logDirectory)
        if ($scope -eq 'system' -and $approvedHash) { $arguments += @('--config-sha256', $approvedHash) }
        $script:daemonArguments = ($arguments | ForEach-Object { Quote-Argument $_ }) -join ' '
        $script:commandLine = (Quote-Argument $executable) + " $script:daemonArguments"
    }
    Set-CommandLine
    $lastDiagnostic = ''
    if ($action -in @('Install', 'Status')) {
        Write-Host "Backend $backend | scope $scope | instance $backendName"
        Write-Host "Identity $identity`nConfig $config`nData $data`nLogs $log"
    }

    switch ($action) {
        Install {
            if (!$options.ContainsKey('Binary')) {
                $options['Binary'] = (Get-Command 'zdirstat.exe' -CommandType Application).Source
            }
            $source = Absolute-Path $options['Binary']
            if (!(Test-Path -LiteralPath $source -PathType Leaf)) { throw "Executable unavailable at '$source'." }
            if ($registration -or $task) { Assert-Installed }
            if ($scope -eq 'system' -and !$stage -and
                (Get-CimInstance -ClassName Win32_Service -Filter "Name='$name-system'")) {
                throw "The legacy $name-system service is still registered. Stop and remove it before installing $name; preserve its configuration and index."
            }
            if ($scope -eq 'system' -and !$stage) {
                Assert-AdminOnlyInstallPath $systemProfile
                if (Test-Path -LiteralPath $data) { Assert-AdminOnlyInstallPath $data }
            }
            $protectedInstall = $scope -eq 'system' -and (!$stage -or $options.ContainsKey('InstallDir'))
            if ($protectedInstall) { Ensure-AdminOnlyDirectory $program }
            Assert-WritableDirectory $program
            if ($relocateProgram) {
                Ensure-AdminOnlyDirectory $relocateProgram
                Assert-WritableDirectory $relocateProgram
                Assert-AdminOnlyInstallPath $relocateProgram
                $relocatedExecutable = Join-Path $relocateProgram 'zdirstat.exe'
                Assert-RegularFile $relocatedExecutable
                if (Test-Path -LiteralPath $relocatedExecutable -PathType Leaf) { Assert-AdminOnlyInstallPath $relocatedExecutable $true }
            }
            if ($scope -eq 'system' -and (!$stage -or $options.ContainsKey('InstallDir'))) {
                Assert-AdminOnlyInstallPath $program
                if (Test-Path -LiteralPath $executable -PathType Leaf) { Assert-AdminOnlyInstallPath $executable $true }
            }
            if ($options.ContainsKey('BinaryDigest')) {
                $verifiedBinary = Copy-VerifiedExecutable $source $program $options['BinaryDigest'] $options['BinaryBytes'] $protectedInstall
                if ($scope -eq 'system' -and !$stage) { Assert-AdminOnlyInstallPath $verifiedBinary $true }
                $source = $verifiedBinary
                $options['Binary'] = $verifiedBinary
            } elseif ($scope -eq 'system' -and !$stage) {
                # Direct script invocations must supply an already protected
                # source; the CLI supplies a digest of its held process image.
                Assert-AdminOnlyInstallPath $source $true
            }
            if ($options.ContainsKey('ConfigDigest')) {
                $verifiedConfig = Copy-VerifiedConfig (Absolute-Path $options['Config']) $program $options['ConfigDigest'] $protectedInstall
                if ($scope -eq 'system' -and !$stage) { Assert-AdminOnlyInstallPath $verifiedConfig $true }
                $options['Config'] = $verifiedConfig
            }
            Ensure-Directory $configDirectory
            if (!$stage -and $scope -eq 'system') {
                Ensure-AdminOnlyDirectory $data
                Assert-AdminOnlyInstallPath $data
            } elseif (!$stage -and !$registration -and !$task -and (Test-LegacyStateMigration $legacyData $data)) {
                if (($scope -eq 'system' -and (Find-Service)) -or ($scope -eq 'user' -and (Find-Task))) {
                    throw 'Uninstall the existing service before migrating its state to the new locations.'
                }
                $control = if (Test-Path -LiteralPath $legacyExecutable -PathType Leaf) { $legacyExecutable } else { $source }
                & $control daemon stopped --data-dir $legacyData 2>$null | Out-Null
                if ($LASTEXITCODE -ne 0) { throw "The old state directory '$legacyData' is still in use." }
                Copy-LegacyUserState $source $legacyData $data (Join-Path $legacyConfigDirectory 'config.toml')
            } else { Ensure-Directory $data }
            # Creating the log directory also creates its state-directory
            # parent. Do it only after checking for old state to migrate.
            if ($scope -eq 'system' -and !$stage) {
                Assert-AdminOnlyInstallPath $data
                Ensure-AdminOnlyDirectory $logDirectory
                Assert-AdminOnlyInstallPath $logDirectory
            }
            $seedConfigHash = $null
            if (!$stage -and !(Test-Path -LiteralPath $config)) {
                if ($scope -eq 'system' -and (Test-Path -LiteralPath $programDataConfig -PathType Leaf)) {
                    Assert-RegularFile $programDataConfig
                    Assert-AdminOnlyInstallPath $programDataConfig $true
                    $seedConfigHash = Get-BinaryHash $programDataConfig
                    [IO.File]::Copy($programDataConfig, $config)
                } elseif (Test-Path -LiteralPath (Join-Path $legacyConfigDirectory 'config.toml') -PathType Leaf) {
                    $legacyConfig = Join-Path $legacyConfigDirectory 'config.toml'
                    $seedConfigHash = Get-BinaryHash $legacyConfig
                    [IO.File]::Copy($legacyConfig, $config)
                }
            }
            Assert-RegularFile $config
            Assert-RegularFile $executable
            if ($relocateLegacyState) { Assert-AdminOnlyInstallPath $config $true }
            $configForValidation = $config
            if ($scope -eq 'system' -and (Test-Path -LiteralPath $config -PathType Leaf)) {
                $existingConfigSnapshot = Copy-VerifiedConfig $config $program '' $protectedInstall
                if (!$stage) { Assert-AdminOnlyInstallPath $existingConfigSnapshot $true }
                if ($seedConfigHash -and (Get-BinaryHash $existingConfigSnapshot) -cne $seedConfigHash) {
                    throw "Service configuration at '$config' changed during installation; retry."
                }
                $configForValidation = $existingConfigSnapshot
            }
            if ((Test-Path -LiteralPath $config) -and $options.ContainsKey('Config')) {
                if ($options.ContainsKey('ValidateConfig')) {
                    $validationArgs = @('service', '__validate-install-config', '--existing', $configForValidation, '--candidate', (Absolute-Path $options['Config']), '--scope', $scope)
                    if ($options.ContainsKey('CheckRoot')) { $validationArgs += '--check-root' }
                    if ($options.ContainsKey('CheckMethod')) { $validationArgs += '--check-method' }
                    if ($options.ContainsKey('CheckPort')) { $validationArgs += '--check-port' }
                    & $source @validationArgs
                    if ($LASTEXITCODE -ne 0) { throw "Existing configuration at '$config' cannot be used for this install." }
                } elseif ((Get-BinaryHash (Absolute-Path $options['Config'])) -cne (Get-BinaryHash $configForValidation)) {
                    throw "Existing configuration at '$config' differs from the requested root. Preserve it and update it explicitly before reinstalling."
                }
            }
            if (!(Test-Path -LiteralPath $config)) {
                if ($options.ContainsKey('Config')) {
                    $seedConfigHash = Get-BinaryHash (Absolute-Path $options['Config'])
                    [IO.File]::Copy((Absolute-Path $options['Config']), $config)
                } else {
                    $defaultConfig = "[daemon]`nroots = []`n`n[api]`nport = 8118`n"
                    $algorithm = [Security.Cryptography.SHA256]::Create()
                    try { $seedConfigHash = [Convert]::ToBase64String($algorithm.ComputeHash([Text.Encoding]::UTF8.GetBytes($defaultConfig))) }
                    finally { $algorithm.Dispose() }
                    [IO.File]::WriteAllText($config, $defaultConfig)
                }
            }
            if ($scope -eq 'system') {
                if (!$existingConfigSnapshot) {
                    Assert-RegularFile $config
                    $existingConfigSnapshot = Copy-VerifiedConfig $config $program '' $protectedInstall
                    if (!$stage) { Assert-AdminOnlyInstallPath $existingConfigSnapshot $true }
                    if ($seedConfigHash -and (Get-BinaryHash $existingConfigSnapshot) -cne $seedConfigHash) {
                        throw "Service configuration at '$config' changed during installation; retry."
                    }
                }
                Assert-ConfigMatchesSnapshot $config $existingConfigSnapshot
                $approvedHash = [BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $existingConfigSnapshot))).Replace('-', '')
            }
            if (!$stage -and $scope -eq 'system' -and !$registration) {
                # Match any profile index against the same validated snapshot
                # whose digest will be registered with the system service.
                $profileCandidate = if ($name -eq 'zdirstat') { $profileData } else { '' }
                Copy-SystemIndexIfNeeded $source $data $programDataState $programDataConfig $profileCandidate $existingConfigSnapshot $legacyData (Join-Path $legacyConfigDirectory 'config.toml')
                Assert-ConfigMatchesSnapshot $config $existingConfigSnapshot
            }
            if ($relocateLegacyState) {
                if (Test-Path -LiteralPath (Join-Path $configDirectory '.env')) {
                    throw 'The registered configuration has an adjacent .env file; migrate its settings explicitly before moving the service.'
                }
                if (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $requestedConfig) '.env')) {
                    throw 'The destination configuration has an adjacent .env file; review its settings before moving the service.'
                }
                if ($registeredHash -and $registeredHash -ine
                    ([BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $existingConfigSnapshot))).Replace('-', ''))) {
                    throw 'The registered legacy configuration changed; reinstall only after reviewing it.'
                }
                & $source service __validate-install-config --existing $existingConfigSnapshot --candidate $existingConfigSnapshot --scope system --check-relocation
                if ($LASTEXITCODE -ne 0) { throw 'The registered configuration cannot be moved without changing its meaning.' }
                if (Test-Path -LiteralPath $requestedConfig) {
                    Assert-RegularFile $requestedConfig
                    Assert-ConfigMatchesSnapshot $requestedConfig $existingConfigSnapshot
                }
                if (Test-Path -LiteralPath (Join-Path $requestedData 'index.sqlite3')) {
                    throw "The new state directory '$requestedData' already has an index; both indexes were retained."
                }
            }
            if (($relocateProgram -or $relocateLegacyState) -and $registration) {
                $previousState = (Get-Service -Name $backendName).Status
                $restoreServiceOnError = $previousState -in @('Running', 'StartPending')
            }
            if ($registration -or $task) { Stop-Instance }
            if ($relocateLegacyState) {
                # The old service is stopped and its writer lease is released.
                # Keep the original files and registration until the new copy
                # and executable are ready and the SCM update succeeds.
                Assert-ConfigMatchesSnapshot $config $existingConfigSnapshot
                if ($registeredHash -and $registeredHash -ine
                    ([BitConverter]::ToString([Convert]::FromBase64String((Get-BinaryHash $existingConfigSnapshot))).Replace('-', ''))) {
                    throw 'The registered legacy configuration changed; reinstall only after reviewing it.'
                }
                Ensure-Directory (Split-Path -Parent $requestedConfig)
                if (Test-Path -LiteralPath $requestedConfig) {
                    Assert-RegularFile $requestedConfig
                    Assert-ConfigMatchesSnapshot $requestedConfig $existingConfigSnapshot
                } else {
                    [IO.File]::Copy($existingConfigSnapshot, $requestedConfig, $false)
                    Assert-ConfigMatchesSnapshot $requestedConfig $existingConfigSnapshot
                }
                Ensure-AdminOnlyDirectory $requestedData
                Ensure-AdminOnlyDirectory $requestedLogDirectory
                if (Test-Path -LiteralPath (Join-Path $requestedData 'index.sqlite3')) {
                    throw "The new state directory '$requestedData' already has an index; both indexes were retained."
                }
                if (Test-Path -LiteralPath (Join-Path $data 'index.sqlite3') -PathType Leaf) {
                    & $source service __migrate-index --source-data $data --target-data $requestedData --source-config $existingConfigSnapshot --expected-config $existingConfigSnapshot
                    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath (Join-Path $requestedData 'index.sqlite3') -PathType Leaf)) {
                        throw 'Could not migrate the registered system index; the original was retained.'
                    }
                }
                Assert-ConfigMatchesSnapshot $config $existingConfigSnapshot
                Assert-ConfigMatchesSnapshot $requestedConfig $existingConfigSnapshot
                $config = $requestedConfig
                $configDirectory = Split-Path -Parent $config
                $data = $requestedData
                $logDirectory = $requestedLogDirectory
            }
            if ($relocateProgram) {
                # Keep the original executable and registration intact until
                # the replacement is copied and the SCM update is fenced.
                $program = $relocateProgram
                $executable = Join-Path $program 'zdirstat.exe'
            }
            if ($scope -eq 'system') {
                Set-CommandLine
            }
            $sourceHash = Get-BinaryHash $source
            if (!(Test-Path -LiteralPath $executable) -or
                $sourceHash -cne (Get-BinaryHash $executable)) {
                if (!$stage -and (Test-Path -LiteralPath $executable) -and !(Run-Control 'stopped' -Quiet)) {
                    throw 'Stop the installed instance before replacing its executable.'
                }
                $temporary = Join-Path $program ([IO.Path]::GetRandomFileName())
                $backup = Join-Path $program ([IO.Path]::GetRandomFileName())
                Install-ExecutableAtomically $source $executable $temporary $backup $sourceHash $protectedInstall
            }
            if ($scope -eq 'system' -and (!$stage -or $options.ContainsKey('InstallDir'))) {
                Assert-AdminOnlyInstallPath $executable $true
            }
            if ($stage) {
                $definition = [ordered] @{
                    Backend = $backend; Scope = $scope; Name = $backendName; Identity = $identity
                    Executable = $executable; Arguments = $daemonArguments; WorkingDirectory = $data
                    Trigger = $(if ($scope -eq 'system') { 'Automatic' } else { 'AtLogOn' })
                    RunLevel = $(if ($scope -eq 'system') { 'LocalSystem' } else { 'Limited' })
                }
                $definition | ConvertTo-Json | Set-Content -LiteralPath (Join-Path (Absolute-Path $stage) 'service.json') -Encoding UTF8
                Write-Host 'State staged'
                break
            }
            if ($scope -eq 'system') {
                if (!(Find-Service)) {
                    $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments @{
                        Name = $backendName; DisplayName = $(if ($name -eq 'zdirstat') { 'zdirstat' } else { "zdirstat ($name)" }); PathName = $commandLine
                        ServiceType = [byte] 16; ErrorControl = [byte] 1; StartMode = 'Automatic'
                        StartName = $identity; StartPassword = ''; DesktopInteract = $false
                    }
                    if ($result.ReturnValue -ne 0) { throw "SCM registration failed with code $($result.ReturnValue)." }
                } else {
                    Update-SystemRegistration $registration $commandLine
                }
            } elseif (!(Find-Task)) {
                $taskAction = New-ScheduledTaskAction -Execute $executable -Argument $daemonArguments -WorkingDirectory $data
                $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity
                $principal = New-ScheduledTaskPrincipal -UserId $identity -LogonType Interactive -RunLevel Limited
                $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
                Register-ScheduledTask -TaskName $backendName -Action $taskAction -Trigger $trigger -Principal $principal -Settings $settings | Out-Null
            } else {
                Enable-ScheduledTask -TaskName $backendName | Out-Null
            }
            Assert-Installed -RequireExecutable
            Write-Host 'State installed'
        }
        Start { Assert-Installed -RequireExecutable; Start-Instance }
        Stop { Assert-Installed; Stop-Instance; Write-Host 'State stopped' }
        Restart { Assert-Installed -RequireExecutable; Stop-Instance; Start-Instance }
        Status {
            Assert-Installed
            if ($scope -eq 'system') {
                Find-Service | Select-Object State, StartMode, StartName, ProcessId, ExitCode | Format-List
            } else {
                Find-Task | Select-Object State, TaskName
                Get-ScheduledTaskInfo -TaskName $backendName | Select-Object LastRunTime, LastTaskResult
            }
        }
        Remove {
            Assert-Installed
            Stop-Instance
            if ($scope -eq 'system') {
                $result = Invoke-CimMethod -InputObject (Find-Service) -MethodName Delete
                if ($result.ReturnValue -ne 0) { throw "SCM removal failed with code $($result.ReturnValue)." }
            } else {
                Unregister-ScheduledTask -TaskName $backendName -Confirm:$false
            }
            Write-Host 'State removed. Config and data retained.'
        }
    }
    exit 0
} catch {
    $failure = $_.Exception.Message
    if ($restoreServiceOnError) {
        try {
            $current = Find-Service
            if ($current -and $current.PathName -ceq $registeredLine -and
                $current.StartName -match '^(LocalSystem|\.\\LocalSystem)$') {
                $state = (Get-Service -Name $backendName).Status
                if ($state -notin @('Running', 'StartPending')) { Start-Service -Name $backendName }
                [Console]::Error.WriteLine('The original service registration was retained; restart was requested if needed.')
            } else {
                [Console]::Error.WriteLine('The service registration changed; the installer did not restart it automatically.')
            }
        } catch {
            [Console]::Error.WriteLine("Could not restart the original service: $($_.Exception.Message)")
        }
    }
    [Console]::Error.WriteLine($failure)
    exit 1
} finally {
    if ($verifiedBinary) {
        Remove-Item -LiteralPath $verifiedBinary -Force -ErrorAction SilentlyContinue
    }
    if ($existingConfigSnapshot) {
        Remove-Item -LiteralPath $existingConfigSnapshot -Force -ErrorAction SilentlyContinue
    }
    if ($verifiedConfig) {
        Remove-Item -LiteralPath $verifiedConfig -Force -ErrorAction SilentlyContinue
    }
}
