# The service runs as LocalSystem. Check both the executable location and its
# ancestors: replacing a protected directory through a writable parent would
# otherwise let an unprivileged account replace the service executable.
function Assert-AdminOnlyInstallAcl($Acl, [string] $Path, [bool] $Target) {
    $trustedOwners = @(
        'S-1-5-18', # LocalSystem
        'S-1-5-32-544', # Administrators
        'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464' # TrustedInstaller
    )
    # FileSystemRights has signed generic bits; compare their unsigned bit pattern.
    $targetMask = [uint32] 1343029590 # write, delete/delete child (0x40), change ACL/owner, generic write/all
    $ancestorMask = [uint32] 269287488 # delete child/self, change ACL/owner, generic all
    $owner = $Acl.GetOwner([Security.Principal.SecurityIdentifier]).Value
    if ($owner -notin $trustedOwners) {
        throw "System service install path '$Path' has an untrusted owner ($owner). Choose an administrator-protected directory."
    }
    $mask = if ($Target) { $targetMask } else { $ancestorMask }
    $rules = $Acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])
    foreach ($rule in $rules) {
        if ($rule.AccessControlType -ne [Security.AccessControl.AccessControlType]::Allow) { continue }
        $sid = $rule.IdentityReference.Value
        $inheritOnly = [bool] ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly)
        if ($sid -in $trustedOwners -or ($sid -eq 'S-1-3-0' -and $inheritOnly)) { continue }
        if (!$Target -and $inheritOnly) { continue }
        if ($Target -and $inheritOnly -and !($rule.InheritanceFlags -band ([Security.AccessControl.InheritanceFlags]::ObjectInherit -bor [Security.AccessControl.InheritanceFlags]::ContainerInherit))) { continue }
        $rights = [BitConverter]::ToUInt32([BitConverter]::GetBytes([int] $rule.FileSystemRights), 0)
        if ($rights -band $mask) {
            throw "System service install path '$Path' grants write or replacement access to $sid. Choose an administrator-protected directory."
        }
    }
}

function Assert-AdminOnlyInstallPath([string] $Path, [bool] $File = $false) {
    $item = Get-Item -LiteralPath $Path -Force
    $first = $true
    while ($null -ne $item) {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw "System service install path '$($item.FullName)' is a reparse point. Choose an administrator-protected directory."
        }
        # Avoid module autoload: Windows PowerShell and PowerShell 7 use
        # different .NET ACL entry points and may inherit different module paths.
        if ($PSVersionTable.PSVersion.Major -ge 6) {
            $acl = [IO.FileSystemAclExtensions]::GetAccessControl($item)
        } elseif ($item -is [IO.DirectoryInfo]) {
            $acl = [IO.Directory]::GetAccessControl($item.FullName)
        } else {
            $acl = [IO.File]::GetAccessControl($item.FullName)
        }
        Assert-AdminOnlyInstallAcl $acl $item.FullName $first
        if ($first -and $File) { $item = $item.Directory } else { $item = $item.Parent }
        $first = $false
    }
}

# Create new objects with a trusted owner from the outset. Never change the
# owner of an existing object, which could have been placed by another user.
function New-AdminOnlySecurity([bool] $Directory) {
    $security = if ($Directory) { [Security.AccessControl.DirectorySecurity]::new() } else { [Security.AccessControl.FileSecurity]::new() }
    $security.SetOwner([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    $security.SetAccessRuleProtection($true, $false)
    $inheritance = if ($Directory) { [Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit' } else { [Security.AccessControl.InheritanceFlags]::None }
    foreach ($entry in @(
        @('S-1-5-18', [Security.AccessControl.FileSystemRights]::FullControl),
        @('S-1-5-32-544', [Security.AccessControl.FileSystemRights]::FullControl),
        @('S-1-5-32-545', [Security.AccessControl.FileSystemRights]::ReadAndExecute)
    )) {
        $security.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
            [Security.Principal.SecurityIdentifier]::new($entry[0]), $entry[1], $inheritance,
            [Security.AccessControl.PropagationFlags]::None, [Security.AccessControl.AccessControlType]::Allow))
    }
    return $security
}

function Ensure-AdminOnlyDirectory([string] $Path) {
    if (Test-Path -LiteralPath $Path) { Assert-AdminOnlyInstallPath $Path; return }
    $parent = [IO.Directory]::GetParent($Path)
    if ($null -eq $parent) { throw "Cannot create protected directory '$Path'." }
    Ensure-AdminOnlyDirectory $parent.FullName
    $security = New-AdminOnlySecurity $true
    if ($PSVersionTable.PSVersion.Major -ge 6) {
        [void] [IO.FileSystemAclExtensions]::CreateDirectory($security, $Path)
    } else {
        [void] [IO.Directory]::CreateDirectory($Path, $security)
    }
    # A pre-existing or raced-in object is never repaired or accepted unchecked.
    Assert-AdminOnlyInstallPath $Path
}

function New-AdminOnlyFile([string] $Path) {
    $security = New-AdminOnlySecurity $false
    $rights = [Security.AccessControl.FileSystemRights]::Write
    if ($PSVersionTable.PSVersion.Major -ge 6) {
        return [IO.FileSystemAclExtensions]::Create([IO.FileInfo]::new($Path), [IO.FileMode]::CreateNew,
            $rights, [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $security)
    }
    return [IO.FileStream]::new($Path, [IO.FileMode]::CreateNew, $rights,
        [IO.FileShare]::None, 4096, [IO.FileOptions]::None, $security)
}
