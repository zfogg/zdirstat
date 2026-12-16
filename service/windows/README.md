Windows system installations use SCM and run the combined service as LocalSystem. User installations use a limited at-logon scheduled task. The lifecycle implementation is in `service/windows/service.ps1`; the `zdirstat service` command embeds and invokes it. `scripts/service.ps1` remains a compatibility entry point.

The system executable directory, executable and their ancestors must have trusted owners and must prevent ordinary users from replacing the service binary. The installer checks the ACLs and rejects reparse points before registration. Use an administrator-protected `--system-install-dir` when overriding the default.

On reinstall, an explicitly supplied `--system-install-dir` copies the executable to that directory and updates the registration after checking permissions and stopping the existing service. The old executable is retained. Without the flag, reinstall keeps the existing registered directory.

If relocation fails after stopping an instance that was running, the installer requests a restart only if the original registration still matches. It reports restart failures and does not restart a registration that changed during the operation.
