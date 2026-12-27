# Disposable GitHub-hosted Windows runner only. The environment checks below
# prevent accidents; they are not a security boundary against spoofed variables.
# Never run this on a machine with valuable disks or concurrent disk operations.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or
    $env:RUNNER_OS -ne 'Windows' -or [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
    throw 'NTFS clone fixture requires a disposable GitHub-hosted Windows runner.'
}
$runnerTemp = [IO.Path]::GetFullPath($env:RUNNER_TEMP)
$workspace = [IO.Path]::GetFullPath((Join-Path $runnerTemp ('zdirstat-ntfs-clone-' + [guid]::NewGuid().ToString())))
if (!$workspace.StartsWith($runnerTemp.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Fixture path is outside the runner temporary directory.'
}
$null = New-Item -ItemType Directory -Path $workspace -ErrorAction Stop
$first = Join-Path $workspace 'first.vhd'
$second = Join-Path $workspace 'second.vhd'
$diskpartFile = Join-Path $workspace 'create.txt'

function Get-VerifiedFixtureDisk([string] $Image, [bool] $Raw) {
    $imageObject = Get-DiskImage -ImagePath $Image -ErrorAction Stop
    if (!$imageObject.Attached) { throw "Fixture image is not attached: $Image" }
    $disks = @($imageObject | Get-Disk -ErrorAction Stop)
    if ($disks.Count -ne 1) { throw "Expected exactly one disk for $Image." }
    $disk = $disks[0]
    if ($disk.IsBoot -or $disk.IsSystem -or $disk.Size -ne 128MB -or
        [string] $disk.BusType -ne 'File Backed Virtual' -or
        ($Raw -and [string] $disk.PartitionStyle -ne 'RAW')) {
        throw "Refusing to modify an unexpected disk for $Image."
    }
    return $disk
}

function Get-FixtureRoot([string] $Image) {
    $disk = Get-VerifiedFixtureDisk $Image $false
    $partitions = @($disk | Get-Partition | Where-Object { $_.DriveLetter })
    if ($partitions.Count -ne 1) { throw "Expected one mounted fixture partition for $Image." }
    $partition = $partitions[0]
    $volume = $partition | Get-Volume -ErrorAction Stop
    if ($volume.FileSystem -ne 'NTFS') { throw "Fixture is not NTFS: $Image" }
    return (Join-Path ($partition.DriveLetter + ':\') 'fixture')
}

$fixtureError = $null
try {
    # DiskPart creates the image file only. It is not given a disk-selection or
    # formatting command; subsequent operations use the verified image object.
    [IO.File]::WriteAllText($diskpartFile, "create vdisk file=`"$first`" maximum=128 type=fixed`r`nexit`r`n")
    & diskpart.exe /s $diskpartFile
    if ($LASTEXITCODE -ne 0 -or !(Test-Path -LiteralPath $first -PathType Leaf)) {
        throw 'Could not create the disposable fixed VHD.'
    }
    if ((Get-Item -LiteralPath $first).Length -ne 128MB + 512) {
        throw 'Unexpected fixed VHD length.'
    }
    Mount-DiskImage -ImagePath $first -StorageType VHD -Access ReadWrite | Out-Null
    $disk = Get-VerifiedFixtureDisk $first $true
    if ($disk.IsOffline) {
        Set-Disk -InputObject $disk -IsOffline $false
        $disk = Get-VerifiedFixtureDisk $first $true
    }
    $initialized = Initialize-Disk -InputObject $disk -PartitionStyle MBR -PassThru
    $disk = Get-VerifiedFixtureDisk $first $false
    if ($initialized.UniqueId -ne $disk.UniqueId -or [string] $disk.PartitionStyle -ne 'MBR') {
        throw 'The initialized disk no longer matches the fixture image.'
    }
    $partition = New-Partition -InputObject $disk -UseMaximumSize -AssignDriveLetter -MbrType IFS
    $disk = Get-VerifiedFixtureDisk $first $false
    if ($partition.DiskNumber -ne $disk.Number -or !$partition.DriveLetter) {
        throw 'The new partition no longer matches the fixture image.'
    }
    $partition | Format-Volume -FileSystem NTFS -Force -Confirm:$false | Out-Null
    $root = Get-FixtureRoot $first
    $null = New-Item -ItemType Directory -Path $root -ErrorAction Stop
    [IO.File]::WriteAllText((Join-Path $root 'file.txt'), 'clone fixture')
    $null = New-Item -ItemType HardLink -Path (Join-Path $root 'alias.txt') -Target (Join-Path $root 'file.txt') -ErrorAction Stop
    # Keep accounting cases separate from the clone identity fixture so both
    # can be compared against a native scan of their exact scope.
    $accounting = Join-Path (Split-Path -Parent $root) 'accounting'
    $null = New-Item -ItemType Directory -Path $accounting -ErrorAction Stop
    $sparse = Join-Path $accounting 'sparse.bin'
    [IO.File]::WriteAllBytes($sparse, [byte[]]::new(0))
    & fsutil.exe sparse setflag $sparse
    if ($LASTEXITCODE -ne 0) { throw 'Could not mark the fixture file sparse.' }
    if (!((Get-Item -LiteralPath $sparse).Attributes -band [IO.FileAttributes]::SparseFile)) {
        throw 'The sparse fixture attribute was not set.'
    }
    $sparseStream = [IO.File]::OpenWrite($sparse)
    try {
        $sparseStream.SetLength(4MB)
        $null = $sparseStream.Seek(2MB, [IO.SeekOrigin]::Begin)
        $sparseStream.WriteByte(42)
    } finally { $sparseStream.Dispose() }
    $null = New-Item -ItemType HardLink -Path (Join-Path $accounting 'sparse-alias.bin') -Target $sparse -ErrorAction Stop
    # Force FILE_NAME attributes into extension records for the compact pass.
    $manyLinks = Join-Path $accounting 'many-links'
    $null = New-Item -ItemType Directory -Path $manyLinks -ErrorAction Stop
    $linkSource = Join-Path $manyLinks 'original.txt'
    [IO.File]::WriteAllText($linkSource, 'many hard links')
    for ($i = 0; $i -lt 20; $i++) {
        $null = New-Item -ItemType HardLink -Path (Join-Path $manyLinks ('link-{0:D2}.txt' -f $i)) -Target $linkSource -ErrorAction Stop
    }
    # Distinct sparse records exercise cancellation between costly allocation
    # verification reads, rather than only the ordinary record-progress poll.
    for ($i = 0; $i -lt 17; $i++) {
        $pollFile = Join-Path $accounting ('sparse-poll-{0:D2}.bin' -f $i)
        [IO.File]::WriteAllBytes($pollFile, [byte[]]::new(0))
        & fsutil.exe sparse setflag $pollFile
        if ($LASTEXITCODE -ne 0) { throw 'Could not mark a cancellation fixture sparse.' }
    }
    $compressed = Join-Path $accounting 'compressed.bin'
    [IO.File]::WriteAllBytes($compressed, [byte[]]::new(128KB))
    & compact.exe /c /i $compressed
    if ($LASTEXITCODE -ne 0) { throw 'Could not compress the fixture file.' }
    if (!((Get-Item -LiteralPath $compressed).Attributes -band [IO.FileAttributes]::Compressed)) {
        throw 'The compressed fixture attribute was not set.'
    }
    $withStream = Join-Path $accounting 'streams.txt'
    [IO.File]::WriteAllText($withStream, 'primary')
    [IO.File]::WriteAllText(($withStream + ':extra'), 'alternate stream')
    if ([IO.File]::ReadAllText(($withStream + ':extra')) -ne 'alternate stream') {
        throw 'The alternate stream fixture was not written.'
    }
    Dismount-DiskImage -ImagePath $first | Out-Null

    [IO.File]::Copy($first, $second)
    # A fixed VHD contains raw disk sectors followed by its footer. Change the
    # clone's MBR disk signature and VHD identifier so Windows can mount both;
    # the NTFS filesystem, serial, records and file references remain identical.
    $stream = [IO.File]::Open($second, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None)
    try {
        if ($stream.Length -ne 128MB + 512) { throw 'Unexpected clone length.' }
        $footer = [byte[]]::new(512)
        [void] $stream.Seek(-512, [IO.SeekOrigin]::End)
        if ($stream.Read($footer, 0, $footer.Length) -ne $footer.Length -or
            [Text.Encoding]::ASCII.GetString($footer, 0, 8) -ne 'conectix' -or
            $footer[60] -ne 0 -or $footer[61] -ne 0 -or $footer[62] -ne 0 -or $footer[63] -ne 2) {
            throw 'Clone is not a fixed VHD.'
        }
        [void] $stream.Seek(510, [IO.SeekOrigin]::Begin)
        if ($stream.ReadByte() -ne 0x55 -or $stream.ReadByte() -ne 0xaa) { throw 'Clone has no MBR signature.' }
        [void] $stream.Seek(440, [IO.SeekOrigin]::Begin)
        $signatureByte = $stream.ReadByte()
        if ($signatureByte -lt 0) { throw 'Missing MBR disk signature.' }
        [void] $stream.Seek(440, [IO.SeekOrigin]::Begin)
        $stream.WriteByte([byte] ($signatureByte -bxor 0x80))
        [Array]::Copy([guid]::NewGuid().ToByteArray(), 0, $footer, 68, 16)
        [Array]::Clear($footer, 64, 4)
        [uint64] $sum = 0
        foreach ($byte in $footer) { $sum += $byte }
        [uint32] $checksum = [uint32]::MaxValue - [uint32] ($sum -band 0xffffffff)
        $checksumBytes = [BitConverter]::GetBytes($checksum)
        if ([BitConverter]::IsLittleEndian) { [Array]::Reverse($checksumBytes) }
        [Array]::Copy($checksumBytes, 0, $footer, 64, 4)
        [void] $stream.Seek(-512, [IO.SeekOrigin]::End)
        $stream.Write($footer, 0, $footer.Length)
        $stream.Flush()
    } finally { $stream.Dispose() }

    Mount-DiskImage -ImagePath $first -StorageType VHD -Access ReadWrite | Out-Null
    Mount-DiskImage -ImagePath $second -StorageType VHD -Access ReadWrite | Out-Null
    $diskA = Get-VerifiedFixtureDisk $first $false
    $diskB = Get-VerifiedFixtureDisk $second $false
    if ($diskA.Number -eq $diskB.Number -or $diskA.UniqueId -eq $diskB.UniqueId) {
        throw 'Cloned images did not mount as distinct disks.'
    }
    $env:ZDIRSTAT_NTFS_CLONE_A = Get-FixtureRoot $first
    $env:ZDIRSTAT_NTFS_CLONE_B = Get-FixtureRoot $second
    if (!(Test-Path -LiteralPath $env:ZDIRSTAT_NTFS_CLONE_A -PathType Container) -or
        !(Test-Path -LiteralPath $env:ZDIRSTAT_NTFS_CLONE_B -PathType Container)) {
        throw 'Cloned fixture directories are unavailable.'
    }
    $env:CARGO_TERM_COLOR = 'never'
    $proofOutput = & cargo test --locked --features ntfs-root-proof-tests --test ntfs_root_volume_binding cloned_ntfs_root_binding_rejects_cross_volume -- --exact --ignored --nocapture 2>&1
    $proofExit = $LASTEXITCODE
    $proofOutput | ForEach-Object { Write-Host "$_" }
    $proofPassed = @($proofOutput | Where-Object {
        "$_" -like '*test cloned_ntfs_root_binding_rejects_cross_volume ... ok*'
    }).Count -eq 1
    $proofSummary = @($proofOutput | Where-Object {
        "$_" -match '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;'
    }).Count -eq 1
    if ($proofExit -ne 0 -or !$proofPassed -or !$proofSummary) { throw 'Focused cloned-volume proof did not pass exactly once.' }
    $testOutput = & cargo test --locked --lib scan::ntfs::provider::tests::tests::live_root_device_proof_rejects_cloned_volume -- --exact --ignored --nocapture 2>&1
    $testExit = $LASTEXITCODE
    $testOutput | ForEach-Object { Write-Host "$_" }
    $passed = @($testOutput | Where-Object {
        "$_" -like '*test scan::ntfs::provider::tests::tests::live_root_device_proof_rejects_cloned_volume ... ok*'
    }).Count -eq 1
    $summary = @($testOutput | Where-Object {
        "$_" -match '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;'
    }).Count -eq 1
    if ($testExit -ne 0 -or !$passed -or !$summary) { throw 'Cloned-volume identity test did not pass exactly once.' }
    $accountingOutput = & cargo test --locked --lib scan::ntfs::provider::tests::tests::live_ntfs_scan_accounting_and_changed_sparse_evidence -- --exact --ignored --nocapture 2>&1
    $accountingExit = $LASTEXITCODE
    $accountingOutput | ForEach-Object { Write-Host "$_" }
    $accountingPassed = @($accountingOutput | Where-Object {
        "$_" -like '*test scan::ntfs::provider::tests::tests::live_ntfs_scan_accounting_and_changed_sparse_evidence ... ok*'
    }).Count -eq 1
    $accountingSummary = @($accountingOutput | Where-Object {
        "$_" -match '^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;'
    }).Count -eq 1
    if ($accountingExit -ne 0 -or !$accountingPassed -or !$accountingSummary) { throw 'NTFS accounting and changed-sparse-record test did not pass exactly once.' }
} catch {
    $fixtureError = $_
} finally {
    $cleanupErrors = [Collections.Generic.List[string]]::new()
    foreach ($image in @($second, $first)) {
        try {
            if (Test-Path -LiteralPath $image -PathType Leaf) {
                $imageObject = Get-DiskImage -ImagePath $image -ErrorAction Stop
                if ($imageObject.Attached) {
                    Dismount-DiskImage -ImagePath $image | Out-Null
                    if ((Get-DiskImage -ImagePath $image -ErrorAction Stop).Attached) {
                        throw "Fixture image remains attached: $image"
                    }
                }
                [IO.File]::Delete($image)
            }
        } catch { $cleanupErrors.Add("$image`: $($_.Exception.Message)") }
    }
    try { [IO.File]::Delete($diskpartFile) } catch { $cleanupErrors.Add($_.Exception.Message) }
    try { [IO.Directory]::Delete($workspace) } catch { $cleanupErrors.Add($_.Exception.Message) }
    if ($cleanupErrors.Count) {
        $message = "Fixture cleanup failed: $($cleanupErrors -join '; ')"
        if ($null -eq $fixtureError) { throw $message }
        [Console]::Error.WriteLine($message)
    }
}
if ($null -ne $fixtureError) { throw $fixtureError }
