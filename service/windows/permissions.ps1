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
