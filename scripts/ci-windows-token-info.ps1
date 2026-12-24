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

    public static string Describe() {
        IntPtr token;
        if (!OpenProcessToken(GetCurrentProcess(), 0x0008, out token))
            throw new Win32Exception(Marshal.GetLastWin32Error());
        try {
            uint type, returned;
            if (!GetTokenInformation(token, 18, out type, sizeof(uint), out returned))
                throw new Win32Exception(Marshal.GetLastWin32Error());
            if (type == 1) return "default token; no linked token";
            if (type != 2 && type != 3) return "unknown elevation type: " + type;
            IntPtr linked;
            if (!GetLinkedToken(token, 19, out linked, (uint)IntPtr.Size, out returned))
                return "elevation type " + type + "; linked-token query failed: " + Marshal.GetLastWin32Error();
            try {
                uint linkedType;
                if (!GetTokenInformation(linked, 18, out linkedType, sizeof(uint), out returned))
                    return "elevation type " + type + "; linked-token type query failed: " + Marshal.GetLastWin32Error();
                return "elevation type " + type + "; linked elevation type " + linkedType;
            } finally { CloseHandle(linked); }
        } finally { CloseHandle(token); }
    }
}
'@

Write-Host "Hosted Windows token diagnostic: $([ZdirstatTokenInfo]::Describe())"
$policy = Get-ItemProperty -LiteralPath 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$enableLua = if ($null -eq $policy.EnableLUA) { 'unset' } else { $policy.EnableLUA }
$filterAdministrator = if ($null -eq $policy.FilterAdministratorToken) { 'unset' } else { $policy.FilterAdministratorToken }
Write-Host "Hosted Windows UAC policy: EnableLUA=$enableLua, FilterAdministratorToken=$filterAdministrator"
