# Run the opt-in root/volume binding integration test against two disposable
# clones. Build first:
# cargo test --locked --features ntfs-root-proof-tests --test ntfs_root_volume_binding --no-run
# Then run this script as Administrator with the emitted test executable path.
param([Parameter(Mandatory = $true)][string] $TestBinary)

$ErrorActionPreference = 'Stop'
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'The NTFS clone fixture requires an Administrator process.'
}
$TestBinary = (Resolve-Path -LiteralPath $TestBinary).Path
$fixture = Join-Path $env:TEMP ('zdirstat-ntfs-clones-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $fixture | Out-Null
$first = Join-Path $fixture 'first.vhdx'
$second = Join-Path $fixture 'second.vhdx'
$mounted = [System.Collections.Generic.List[string]]::new()

function Open-FixtureImage([string] $path) {
    if ((Get-DiskImage -ImagePath $path).Attached) { throw "Fixture image already attached: $path" }
    $image = Mount-DiskImage -ImagePath $path -StorageType VHDX -PassThru
    $mounted.Add($path)
    $disk = $image | Get-Disk
    if (@($disk).Count -ne 1 -or $disk.Size -ne 268435456 -or $disk.BusType -notin @('File Backed Virtual', 'Virtual')) {
        throw "Refusing unexpected disk for $path"
    }
    return $disk
}

function Get-FixtureRoot($disk) {
    $parts = @(Get-Partition -DiskNumber $disk.Number | Where-Object Type -eq 'IFS')
    if ($parts.Count -ne 1) { throw 'Expected one NTFS partition on the fixture disk.' }
    $part = $parts[0]
    if (-not $part.DriveLetter) {
        $part | Add-PartitionAccessPath -AssignDriveLetter
        $part = Get-Partition -DiskNumber $disk.Number -PartitionNumber $part.PartitionNumber
    }
    if (-not $part.DriveLetter) { throw 'Fixture did not receive a drive letter.' }
    return "$($part.DriveLetter):\"
}

try {
    $diskpartFile = Join-Path $fixture 'create.txt'
    Set-Content -LiteralPath $diskpartFile -Value "create vdisk file=`"$first`" maximum=256 type=expandable" -Encoding Ascii
    $output = & diskpart.exe /s $diskpartFile 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0 -or -not (Test-Path -LiteralPath $first)) { throw "VHD creation failed: $output" }
    $disk = Open-FixtureImage $first
    if ($disk.PartitionStyle -ne 'RAW') { throw 'Refusing to initialize a non-raw disk.' }
    $disk | Initialize-Disk -PartitionStyle MBR
    $disk = Get-Disk -Number $disk.Number
    $partition = $disk | New-Partition -UseMaximumSize -AssignDriveLetter
    $partition | Format-Volume -FileSystem NTFS -NewFileSystemLabel 'zdirstat-test' -Confirm:$false | Out-Null
    $root = "$($partition.DriveLetter):\"
    New-Item -ItemType Directory -Path (Join-Path $root 'fixture') | Out-Null
    [IO.File]::WriteAllText((Join-Path $root 'fixture\file.txt'), 'fixture')
    Dismount-DiskImage -ImagePath $first | Out-Null
    $mounted.Remove($first) | Out-Null
    Copy-Item -LiteralPath $first -Destination $second

    $diskA = Open-FixtureImage $first
    if ($diskA.IsOffline) { $diskA | Set-Disk -IsOffline $false }
    $rootA = Get-FixtureRoot $diskA
    $diskB = Open-FixtureImage $second
    if ($diskA.Number -eq $diskB.Number -or $diskB.PartitionStyle -ne 'MBR') { throw 'Unexpected clone disk identity.' }
    # Give only the copied virtual disk a distinct MBR signature. The NTFS
    # filesystem serial and file references remain those of the clone.
    $used = @(Get-Disk | ForEach-Object Signature)
    do { $signature = Get-Random -Minimum 1 -Maximum ([int]::MaxValue) } while ($used -contains $signature)
    $diskB | Set-Disk -Signature $signature
    $diskB = Get-Disk -Number $diskB.Number
    if ($diskB.IsOffline) { $diskB | Set-Disk -IsOffline $false }
    $rootB = Get-FixtureRoot $diskB
    if ($rootA -eq $rootB) { throw 'The fixture roots unexpectedly match.' }

    $env:ZDIRSTAT_NTFS_CLONE_A = Join-Path $rootA 'fixture'
    $env:ZDIRSTAT_NTFS_CLONE_B = Join-Path $rootB 'fixture'
    $output = & $TestBinary --ignored --exact cloned_ntfs_root_binding_rejects_cross_volume --nocapture 2>&1 | Out-String
    $status = $LASTEXITCODE
    Write-Host $output
    if ($status -ne 0 -or $output -notmatch '(?m)^test cloned_ntfs_root_binding_rejects_cross_volume \.\.\. ok\r?$') {
        throw "Root/volume binding test did not pass: $status"
    }
} finally {
    $detachErrors = @()
    foreach ($path in @($mounted)) {
        try {
            Dismount-DiskImage -ImagePath $path -ErrorAction Stop | Out-Null
        } catch {
            $detachErrors += "$path`: $($_.Exception.Message)"
        }
    }
    Write-Host "Fixture images retained at $fixture"
    if ($detachErrors.Count -ne 0) {
        throw ("Failed to detach fixture images: " + ($detachErrors -join '; '))
    }
}
