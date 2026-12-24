$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted' -or $env:RUNNER_OS -ne 'Windows') {
    throw 'This diagnostic is restricted to disposable GitHub-hosted Windows runners.'
}

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class ZdirstatTokenInfo {
    [DllImport("kernel32.dll")]
    private static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool CloseHandle(IntPtr handle);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool OpenProcessToken(IntPtr process, uint access, out IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetTokenInformation(IntPtr token, int kind, out uint value, uint size, out uint returned);
    [DllImport("advapi32.dll", SetLastError = true, EntryPoint = "GetTokenInformation")]
    private static extern bool GetLinkedToken(IntPtr token, int kind, out IntPtr value, uint size, out uint returned);
    [DllImport("advapi32.dll", SetLastError = true, EntryPoint = "GetTokenInformation")]
    private static extern bool GetTokenBuffer(IntPtr token, int kind, IntPtr value, uint size, out uint returned);
    [DllImport("advapi32.dll")]
    private static extern bool IsValidSid(IntPtr sid);
    [DllImport("advapi32.dll")]
    private static extern bool EqualSid(IntPtr left, IntPtr right);
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool LogonUserW(string user, string domain, IntPtr password, int logonType, int provider, out IntPtr token);

    [StructLayout(LayoutKind.Sequential)]
    private struct SecurityAttributes {
        public int Length;
        public IntPtr Descriptor;
        public int Inherit;
    }
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool ImpersonateLoggedOnUser(IntPtr token);
    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool RevertToSelf();
    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ConvertStringSecurityDescriptorToSecurityDescriptorW(string text, uint revision, out IntPtr descriptor, IntPtr size);
    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr memory);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CreateDirectoryW(string path, ref SecurityAttributes attributes);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true, EntryPoint = "CreateDirectoryW")]
    private static extern bool CreateDirectoryInherited(string path, IntPtr attributes);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool RemoveDirectoryW(string path);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool DeleteFileW(string path);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern IntPtr CreateFileW(string path, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);

    private static uint TokenValue(IntPtr token, int kind) {
        uint value, returned;
        if (!GetTokenInformation(token, kind, out value, sizeof(uint), out returned))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return value;
    }
    private static string AccessResult(string path, uint access) {
        IntPtr handle = CreateFileW(path, access, 7, IntPtr.Zero, 3, 0x02000000, IntPtr.Zero);
        if (handle == new IntPtr(-1)) {
            int error = Marshal.GetLastWin32Error();
            if (error == 5) return "denied (5)";
            throw new Win32Exception(error, "unexpected fixture access failure");
        }
        CloseHandle(handle);
        throw new InvalidOperationException("limited token unexpectedly obtained fixture access");
    }
    // A uniquely named, empty fixture only. Both logons are for the same
    // disposable account; never change group policy or use the caller token
    // for the test observations.
    public static string ProbePreviewAcl(string user, IntPtr password) {
        IntPtr full, limited;
        if (!LogonUserW(user, ".", password, 4, 0, out full))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        try {
            if (!LogonUserW(user, ".", password, 2, 0, out limited))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            try {
                if (!SameUser(full, limited) || TokenValue(full, 20) == 0 || TokenValue(limited, 20) != 0)
                    throw new InvalidOperationException("fixture did not obtain same-user elevated and limited tokens");
                string root = System.IO.Path.Combine(System.IO.Path.GetPathRoot(Environment.SystemDirectory), "zdirstat-acl-" + Guid.NewGuid().ToString("N"));
                string inherited = System.IO.Path.Combine(root, "inherited");
                string explicitChild = System.IO.Path.Combine(root, "explicit");
                string file = System.IO.Path.Combine(inherited, "probe");
                string explicitFile = System.IO.Path.Combine(explicitChild, "probe");
                IntPtr descriptor;
                if (!ConvertStringSecurityDescriptorToSecurityDescriptorW("O:BAD:P(D;OICIIO;WDWO;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)", 1, out descriptor, IntPtr.Zero))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                bool rootCreated = false, inheritedCreated = false, explicitCreated = false, fileCreated = false, explicitFileCreated = false;
                bool impersonating = false;
                string result = null;
                var failures = new System.Collections.Generic.List<Exception>();
                try {
                    SecurityAttributes attributes = new SecurityAttributes { Length = Marshal.SizeOf(typeof(SecurityAttributes)), Descriptor = descriptor };
                    if (!ImpersonateLoggedOnUser(full)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    impersonating = true;
                    if (!CreateDirectoryW(root, ref attributes)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    rootCreated = true;
                    explicitCreated = CreateDirectoryW(explicitChild, ref attributes);
                    int explicitError = explicitCreated ? 0 : Marshal.GetLastWin32Error();
                    if (!explicitCreated) throw new Win32Exception(explicitError, "explicit child creation failed");
                    if (!CreateDirectoryInherited(inherited, IntPtr.Zero)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    inheritedCreated = true;
                    IntPtr fileHandle = CreateFileW(file, 0x40000000, 7, IntPtr.Zero, 1, 0x80, IntPtr.Zero);
                    if (fileHandle == new IntPtr(-1)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    fileCreated = true;
                    CloseHandle(fileHandle);
                    fileHandle = CreateFileW(explicitFile, 0x40000000, 7, IntPtr.Zero, 1, 0x80, IntPtr.Zero);
                    if (fileHandle == new IntPtr(-1)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    explicitFileCreated = true;
                    CloseHandle(fileHandle);
                    if (!RevertToSelf()) Environment.FailFast("Could not restore hosted fixture thread identity");
                    impersonating = false;
                    if (!ImpersonateLoggedOnUser(limited)) throw new Win32Exception(Marshal.GetLastWin32Error());
                    impersonating = true;
                    result = "full elevation type " + TokenValue(full, 18) + " (" + TokenShape(full) + "); limited elevation type " + TokenValue(limited, 18) + " (" + TokenShape(limited) + "); same user True; explicit child error " + explicitError + "; limited root READ_CONTROL " + AccessResult(root, 0x00020000)
                        + "; root list " + AccessResult(root, 0x00000001)
                        + "; root add-file " + AccessResult(root, 0x00000002)
                        + "; root delete-child " + AccessResult(root, 0x00000040)
                        + "; root write-dac " + AccessResult(root, 0x00040000)
                        + "; root write-owner " + AccessResult(root, 0x00080000)
                        + "; root delete " + AccessResult(root, 0x00010000)
                        + "; explicit READ_CONTROL " + AccessResult(explicitChild, 0x00020000)
                        + "; explicit list " + AccessResult(explicitChild, 0x00000001)
                        + "; explicit add-file " + AccessResult(explicitChild, 0x00000002)
                        + "; explicit delete-child " + AccessResult(explicitChild, 0x00000040)
                        + "; explicit write-dac " + AccessResult(explicitChild, 0x00040000)
                        + "; explicit write-owner " + AccessResult(explicitChild, 0x00080000)
                        + "; explicit delete " + AccessResult(explicitChild, 0x00010000)
                        + "; explicit file read " + AccessResult(explicitFile, 0x00000001)
                        + "; explicit file write " + AccessResult(explicitFile, 0x00000002)
                        + "; explicit file write-dac " + AccessResult(explicitFile, 0x00040000)
                        + "; explicit file delete " + AccessResult(explicitFile, 0x00010000)
                        + "; inherited READ_CONTROL " + AccessResult(inherited, 0x00020000)
                        + "; inherited list " + AccessResult(inherited, 0x00000001)
                        + "; inherited file read " + AccessResult(file, 0x00000001)
                        + "; inherited file write " + AccessResult(file, 0x00000002)
                        + "; inherited file write-dac " + AccessResult(file, 0x00040000)
                        + "; inherited file delete " + AccessResult(file, 0x00010000)
                        + "; inherited add-file " + AccessResult(inherited, 0x00000002)
                        + "; inherited write-dac " + AccessResult(inherited, 0x00040000)
                        + "; inherited write-owner " + AccessResult(inherited, 0x00080000)
                        + "; inherited delete " + AccessResult(inherited, 0x00010000);
                } catch (Exception error) {
                    failures.Add(error);
                } finally {
                    // An unknown impersonation state must not continue into account cleanup.
                    // This is restricted to a disposable hosted runner; FailFast can leave
                    // its temporary account and directories for VM teardown.
                    if (impersonating && !RevertToSelf()) Environment.FailFast("Could not restore hosted fixture thread identity");
                    LocalFree(descriptor);
                    // Clean up exactly the names this fixture created; no recursive deletion.
                    if (fileCreated && !DeleteFileW(file)) failures.Add(new Win32Exception(Marshal.GetLastWin32Error()));
                    if (explicitFileCreated && !DeleteFileW(explicitFile)) failures.Add(new Win32Exception(Marshal.GetLastWin32Error()));
                    if (explicitCreated && !RemoveDirectoryW(explicitChild)) failures.Add(new Win32Exception(Marshal.GetLastWin32Error()));
                    if (inheritedCreated && !RemoveDirectoryW(inherited)) failures.Add(new Win32Exception(Marshal.GetLastWin32Error()));
                    if (rootCreated && !RemoveDirectoryW(root)) failures.Add(new Win32Exception(Marshal.GetLastWin32Error()));
                }
                if (failures.Count != 0) throw new AggregateException("preview ACL fixture failed", failures);
                return result;
            } finally { CloseHandle(limited); }
        } finally { CloseHandle(full); }
    }

    private static IntPtr UserInformation(IntPtr token) {
        uint size;
        bool query = GetTokenBuffer(token, 1, IntPtr.Zero, 0, out size);
        int error = Marshal.GetLastWin32Error();
        if (query || error != 122 || size < (uint)IntPtr.Size || size > 1024 * 1024)
            throw new Win32Exception(error);
        IntPtr buffer = Marshal.AllocHGlobal((int)size);
        if (!GetTokenBuffer(token, 1, buffer, size, out size)) {
            error = Marshal.GetLastWin32Error();
            Marshal.FreeHGlobal(buffer);
            throw new Win32Exception(error);
        }
        return buffer;
    }

    private static bool SameUser(IntPtr token, IntPtr linked) {
        IntPtr first = UserInformation(token);
        try {
            IntPtr second = UserInformation(linked);
            try {
                IntPtr left = Marshal.ReadIntPtr(first);
                IntPtr right = Marshal.ReadIntPtr(second);
                if (!IsValidSid(left) || !IsValidSid(right))
                    throw new InvalidOperationException("invalid token-user SID");
                return EqualSid(left, right);
            } finally { Marshal.FreeHGlobal(second); }
        } finally { Marshal.FreeHGlobal(first); }
    }

    private static string TokenShape(IntPtr token) {
        uint type, returned;
        if (!GetTokenInformation(token, 8, out type, sizeof(uint), out returned))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        if (type != 2) return "token type " + type;
        uint level;
        if (!GetTokenInformation(token, 9, out level, sizeof(uint), out returned))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        return "token type " + type + ", impersonation level " + level;
    }

    private static string DescribeToken(IntPtr token) {
            uint type, returned;
            if (!GetTokenInformation(token, 18, out type, sizeof(uint), out returned))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (type == 1) {
                uint elevated;
                if (!GetTokenInformation(token, 20, out elevated, sizeof(uint), out returned))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                return "default token (" + TokenShape(token) + "); elevated " + (elevated != 0) + "; no linked token";
            }
            if (type != 2 && type != 3) return "unknown elevation type: " + type;
            IntPtr linked;
            if (!GetLinkedToken(token, 19, out linked, (uint)IntPtr.Size, out returned))
                return "elevation type " + type + "; linked-token query failed: " + Marshal.GetLastWin32Error();
            try {
                uint linkedType;
                if (!GetTokenInformation(linked, 18, out linkedType, sizeof(uint), out returned))
                    return "elevation type " + type + "; linked-token type query failed: " + Marshal.GetLastWin32Error();
                return "elevation type " + type + " (" + TokenShape(token) + "); linked elevation type " + linkedType + " (" + TokenShape(linked) + "); same user " + SameUser(token, linked);
            } finally { CloseHandle(linked); }
    }

    public static string Describe() {
        IntPtr token;
        if (!OpenProcessToken(GetCurrentProcess(), 0x0008, out token))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        try { return DescribeToken(token); }
        finally { CloseHandle(token); }
    }

    public static string DescribeLogon(string user, IntPtr password, int logonType) {
        IntPtr token;
        if (!LogonUserW(user, ".", password, logonType, 0, out token))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        try { return DescribeToken(token); }
        finally { CloseHandle(token); }
    }
}
'@

Write-Host "Hosted Windows token diagnostic: $([ZdirstatTokenInfo]::Describe())"
$policy = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$enableLua = if ($null -eq $policy.EnableLUA) { 'unset' } else { $policy.EnableLUA }
$filterAdministrator = if ($null -eq $policy.FilterAdministratorToken) { 'unset' } else { $policy.FilterAdministratorToken }
Write-Host "Hosted Windows UAC policy: EnableLUA=$enableLua, FilterAdministratorToken=$filterAdministrator"

function Find-FixtureUserByName([string] $name) {
    try { Get-LocalUser -Name $name -ErrorAction Stop }
    catch {
        if ($_.FullyQualifiedErrorId -like 'UserNotFound,*' -and $_.CategoryInfo.Category -eq 'ObjectNotFound') { return $null }
        throw
    }
}

function Find-FixtureUserBySid([Security.Principal.SecurityIdentifier] $identity) {
    try { Get-LocalUser -SID $identity -ErrorAction Stop }
    catch {
        if ($_.FullyQualifiedErrorId -like 'UserNotFound,*' -and $_.CategoryInfo.Category -eq 'ObjectNotFound') { return $null }
        throw
    }
}

function Find-FixtureMembers($group, [Security.Principal.SecurityIdentifier] $identity) {
    foreach ($member in @(Get-LocalGroupMember -Group $group -ErrorAction Stop)) {
        if ($null -eq $member.SID) { throw 'Cannot verify administrator group member SID' }
        if ($member.SID.Value -ceq $identity.Value) { $member }
    }
}

# The VM is disposable: termination can bypass finally. Do not run this
# fixture on a persistent host, and never place the password in arguments,
# environment variables, transcripts, or output.
$user = 'zds' + [Convert]::ToHexString([Security.Cryptography.RandomNumberGenerator]::GetBytes(8)).ToLowerInvariant()
$random = [Security.Cryptography.RandomNumberGenerator]::GetBytes(24)
$password = [Security.SecureString]::new()
foreach ($character in 'aA1!'.ToCharArray()) { $password.AppendChar($character) }
$digits = '0123456789ABCDEF'
foreach ($value in $random) {
    $password.AppendChar($digits[[int] ($value -shr 4)])
    $password.AppendChar($digits[[int] ($value -band 15)])
}
[Array]::Clear($random, 0, $random.Length)
$password.MakeReadOnly()
$administrators = $null
$sid = $null
$creationStarted = $false
$primaryFailure = $null
$cleanupFailures = [Collections.Generic.List[Exception]]::new()
$passwordPointer = [IntPtr]::Zero
try {
    $administrators = Get-LocalGroup -SID ([Security.Principal.SecurityIdentifier]::new('S-1-5-32-544'))
    if (Find-FixtureUserByName $user) { throw 'Generated fixture account already exists' }
    $creationStarted = $true
    $account = New-LocalUser -Name $user -Password $password -AccountNeverExpires
    $sid = $account.SID
    if ($null -eq $sid) { throw 'Created fixture account has no SID' }
    $verified = Find-FixtureUserBySid $sid
    if ($null -eq $verified) { throw 'Created fixture account is unavailable' }
    if ($verified.Name -cne $user -or $verified.SID.Value -cne $sid.Value) { throw 'Fixture account identity changed' }
    Add-LocalGroupMember -Group $administrators -Member $verified -ErrorAction Stop
    if (@(Find-FixtureMembers $administrators $sid).Count -ne 1) { throw 'Fixture administrator membership was not verified' }
    $passwordPointer = [Runtime.InteropServices.Marshal]::SecureStringToGlobalAllocUnicode($password)
    Write-Host "Disposable administrator interactive token: $([ZdirstatTokenInfo]::DescribeLogon($user, $passwordPointer, 2))"
    Write-Host "Disposable same-user preview ACL probe: $([ZdirstatTokenInfo]::ProbePreviewAcl($user, $passwordPointer))"
    # Batch and service logons can be subject to different local user-rights
    # policies. Report a denial without granting rights or changing policy.
    foreach ($probe in @(@('batch', 4), @('service', 5))) {
        try {
            $shape = [ZdirstatTokenInfo]::DescribeLogon($user, $passwordPointer, $probe[1])
            Write-Host "Disposable administrator $($probe[0]) token: $shape"
        } catch {
            Write-Host "Disposable administrator $($probe[0]) logon unavailable: $($_.Exception.GetBaseException().Message)"
        }
    }
} catch {
    $primaryFailure = $_.Exception
} finally {
    if ($passwordPointer -ne [IntPtr]::Zero) {
        [Runtime.InteropServices.Marshal]::ZeroFreeGlobalAllocUnicode($passwordPointer)
    }
    $password.Dispose()
    if ($null -ne $sid) {
        $identityVerified = $false
        $current = $null
        try {
            $current = Find-FixtureUserBySid $sid
            if ($null -ne $current -and ($current.Name -cne $user -or $current.SID.Value -cne $sid.Value)) {
                throw 'Fixture account identity changed before cleanup'
            }
            $identityVerified = $true
        } catch { $cleanupFailures.Add($_.Exception) }
        if ($identityVerified) {
            try {
                $members = @(Find-FixtureMembers $administrators $sid)
                if ($members.Count -gt 1) { throw 'Fixture administrator membership is ambiguous' }
                if ($members.Count -eq 1) { Remove-LocalGroupMember -Group $administrators -Member $members[0] -ErrorAction Stop }
            } catch { $cleanupFailures.Add($_.Exception) }
            try {
                if ($null -ne $current) { Remove-LocalUser -SID $sid -ErrorAction Stop }
            } catch { $cleanupFailures.Add($_.Exception) }
        }
        try {
            if (Find-FixtureUserBySid $sid) { throw 'Fixture account cleanup failed' }
        } catch { $cleanupFailures.Add($_.Exception) }
        try {
            if (@(Find-FixtureMembers $administrators $sid).Count -ne 0) { throw 'Fixture administrator membership cleanup failed' }
        } catch { $cleanupFailures.Add($_.Exception) }
    } elseif ($creationStarted) {
        $cleanupFailures.Add([InvalidOperationException]::new('Fixture creation outcome could not be verified by SID'))
    }
}
if ($null -ne $primaryFailure -or $cleanupFailures.Count -gt 0) {
    $failures = [Collections.Generic.List[Exception]]::new()
    if ($null -ne $primaryFailure) { $failures.Add($primaryFailure) }
    $failures.AddRange($cleanupFailures)
    throw [AggregateException]::new('Hosted token fixture failed', [Exception[]] $failures.ToArray())
}
