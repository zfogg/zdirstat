# Run with powershell.exe or pwsh.exe -NoProfile -File.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Show-Help {
    @'
Usage: service.ps1 -Install system|user [-Binary PATH] [-Config PATH]
       service.ps1 -Install=system|user [-Stage DIR] [install options]
       service.ps1 -Start|-Stop|-Restart|-Status|-Remove [-Scope system|user]

User scope is the default. User installations use an interactive logon task
with limited privileges. System installations use the Windows Service Control
Manager with LocalService and require an elevated PowerShell.
Use -Name NAME for a separate instance (default: zdirstat).
-Stage generates an inspectable definition without registration or elevation.
-Remove unregisters the service and preserves its config and index.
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

function Assert-RegularFile([string] $Path) {
    if ((Test-Path -LiteralPath $Path) -and
        ((Get-Item -LiteralPath $Path -Force).Attributes -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory))) {
        throw "Service file '$Path' must be a regular file."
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

function Find-Service {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$backendName'"
}

function Find-Task {
    Get-ScheduledTask -TaskPath '\' -TaskName $backendName -ErrorAction SilentlyContinue
}

function Test-TaskRunning {
    $scheduler = New-Object -ComObject 'Schedule.Service'
    $scheduler.Connect()
    $scheduler.GetFolder('\').GetTask($backendName).GetInstances(0).Count -gt 0
}

function Run-Control([string] $Verb, [switch] $Quiet) {
    $arguments = @('daemon', $Verb, '--data-dir', $data)
    if ($Verb -eq 'probe') { $arguments += @('--config', $config) }
    $info = [Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $executable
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

function Assert-Installed {
    if (!(Test-Path -LiteralPath $executable -PathType Leaf)) { throw "No $scope installation for $name." }
    if ($scope -eq 'system') {
        $service = Find-Service
        if (!$service -or $service.PathName -cne $commandLine -or $service.StartName -notmatch '^(NT AUTHORITY\\)?LocalService$') {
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

try {
    $options = @{}
    for ($index = 0; $index -lt $args.Count; $index++) {
        $argument = [string] $args[$index]
        if ($argument -notmatch '^-(Help|Install|Start|Stop|Restart|Status|Remove|Scope|Name|Binary|Config|Stage)(?:=(.*))?$') {
            throw "Unknown option '$argument'. See -Help."
        }
        $key = $Matches[1]
        if ($options.ContainsKey($key)) { throw "Option '-$key' was given twice." }
        if ($key -in @('Install', 'Scope', 'Name', 'Binary', 'Config', 'Stage')) {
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
    } elseif ($options.ContainsKey('Binary') -or $options.ContainsKey('Config') -or $options.ContainsKey('Stage')) {
        throw 'Install options require -Install.'
    }
    if ($scope -notin @('system', 'user')) { throw "Invalid service scope '$scope'." }
    $scope = $scope.ToLowerInvariant()
    $stage = $options['Stage']
    if ($scope -eq 'system' -and !$stage -and $action -ne 'Status' -and !(Test-Elevated)) {
        throw "System scope requires an elevated PowerShell. Rerun in one, for example: & '$PSCommandPath' -Install system"
    }

    $windowsIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $sid = $windowsIdentity.User.Value
    if ($scope -eq 'system') {
        $backend = 'Windows Service Control Manager'
        $backendName = "$name-system"
        $identity = 'NT AUTHORITY\LocalService'
        $base = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'zdirstat-service'
    } else {
        $backend = 'Windows Task Scheduler'
        $backendName = "$name-$sid"
        $identity = $windowsIdentity.Name
        $base = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'zdirstat-service'
    }
    $homeDirectory = Join-Path $base $name
    if ($stage) { $homeDirectory = Absolute-Path $stage }
    $program = Join-Path $homeDirectory 'bin'
    $configDirectory = Join-Path $homeDirectory 'config'
    $data = Join-Path $homeDirectory 'state'
    $config = Join-Path $configDirectory 'config.toml'
    $log = Join-Path $data 'daemon.log'
    $executable = Join-Path $program 'zdirstat.exe'
    $daemonArguments = (@('daemon', '--service-manager', 'windows', '--service-scope', $scope,
        '--service-name', $backendName, '--config', $config, '--data-dir', $data) |
        ForEach-Object { Quote-Argument $_ }) -join ' '
    $commandLine = (Quote-Argument $executable) + " $daemonArguments"
    $lastDiagnostic = ''
    Write-Host "Backend $backend | scope $scope | instance $backendName"
    Write-Host "Identity $identity`nConfig $config`nData $data`nLogs $log"

    switch ($action) {
        Install {
            if (!$options.ContainsKey('Binary')) {
                $options['Binary'] = (Get-Command 'zdirstat.exe' -CommandType Application).Source
            }
            $source = Absolute-Path $options['Binary']
            if (!(Test-Path -LiteralPath $source -PathType Leaf)) { throw "Executable unavailable at '$source'." }
            if (!$stage) { Ensure-Directory $base }
            Ensure-Directory $homeDirectory
            Ensure-Directory $program
            Ensure-Directory $configDirectory
            Ensure-Directory $data
            Assert-RegularFile $config
            Assert-RegularFile $executable
            if ($scope -eq 'system' -and !$stage) {
                # Program Files protects the executable and config. Grant
                # only LocalService write access to this instance's state.
                $acl = Get-Acl -LiteralPath $data
                $rule = [Security.AccessControl.FileSystemAccessRule]::new(
                    [Security.Principal.SecurityIdentifier]::new('S-1-5-19'),
                    'Modify', 'ContainerInherit,ObjectInherit', 'None', 'Allow')
                $acl.SetAccessRule($rule)
                Set-Acl -LiteralPath $data -AclObject $acl
            }
            if (!(Test-Path -LiteralPath $config)) {
                if ($options.ContainsKey('Config')) {
                    [IO.File]::Copy((Absolute-Path $options['Config']), $config)
                } else {
                    [IO.File]::WriteAllText($config, "[daemon]`nroots = []`n`n[api]`nport = 8118`n")
                }
            }
            if (!(Test-Path -LiteralPath $executable) -or
                (Get-BinaryHash $source) -cne (Get-BinaryHash $executable)) {
                if (!$stage -and (Test-Path -LiteralPath $executable) -and !(Run-Control 'stopped' -Quiet)) {
                    throw 'Stop the installed instance before replacing its executable.'
                }
                $temporary = Join-Path $program ([IO.Path]::GetRandomFileName())
                try {
                    [IO.File]::Copy($source, $temporary)
                    if (Test-Path -LiteralPath $executable) {
                        [IO.File]::Replace($temporary, $executable, $null)
                    } else {
                        [IO.File]::Move($temporary, $executable)
                    }
                } finally {
                    if (Test-Path -LiteralPath $temporary) { Remove-Item -LiteralPath $temporary }
                }
            }
            if ($stage) {
                $definition = [ordered] @{
                    Backend = $backend; Scope = $scope; Name = $backendName; Identity = $identity
                    Executable = $executable; Arguments = $daemonArguments; WorkingDirectory = $data
                    Trigger = $(if ($scope -eq 'system') { 'Automatic' } else { 'AtLogOn' })
                    RunLevel = $(if ($scope -eq 'system') { 'LocalService' } else { 'Limited' })
                }
                $definition | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $homeDirectory 'service.json') -Encoding UTF8
                Write-Host 'State staged'
                break
            }
            if ($scope -eq 'system') {
                if (!(Find-Service)) {
                    $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments @{
                        Name = $backendName; DisplayName = "zdirstat ($name)"; PathName = $commandLine
                        ServiceType = [byte] 16; ErrorControl = [byte] 1; StartMode = 'Automatic'
                        StartName = $identity; StartPassword = ''; DesktopInteract = $false
                    }
                    if ($result.ReturnValue -ne 0) { throw "SCM registration failed with code $($result.ReturnValue)." }
                }
            } elseif (!(Find-Task)) {
                $taskAction = New-ScheduledTaskAction -Execute $executable -Argument $daemonArguments -WorkingDirectory $data
                $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity
                $principal = New-ScheduledTaskPrincipal -UserId $identity -LogonType Interactive -RunLevel Limited
                $settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -MultipleInstances IgnoreNew -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
                Register-ScheduledTask -TaskName $backendName -Action $taskAction -Trigger $trigger -Principal $principal -Settings $settings | Out-Null
            }
            Assert-Installed
            Write-Host 'State installed'
        }
        Start { Assert-Installed; Start-Instance }
        Stop { Assert-Installed; Stop-Instance; Write-Host 'State stopped' }
        Restart { Assert-Installed; Stop-Instance; Start-Instance }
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
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
