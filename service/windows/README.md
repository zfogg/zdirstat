Windows system installations use SCM and run the combined service as LocalSystem. User installations use a limited at-logon scheduled task. The lifecycle implementation is in `service/windows/service.ps1`; the `zdirstat service` command embeds and invokes it. `scripts/service.ps1` remains a compatibility entry point.

New default user instances store their index at `%LOCALAPPDATA%\zdirstat\index.sqlite3`. Existing registered state paths and older indexes remain in use. Named instances keep separate state directories.

When migrating legacy user state, an existing destination index is retained and a nonempty destination without an index is rejected. The SQLite index is copied with writer leases and a SQLite backup, including committed WAL data; the original state remains in place.

The system executable directory, executable and their ancestors must have trusted owners and must prevent ordinary users from replacing the service binary. The installer checks the ACLs and rejects reparse points before registration. Use an administrator-protected `--system-install-dir` when overriding the default.

On reinstall, the executable is copied to the requested `--system-install-dir`, or to `Program Files\zdirstat\bin` when the flag is omitted. The installer checks permissions, stops the existing service and updates its registration. The old executable is retained. Pass the flag again to keep a custom installation directory.

If relocation fails after stopping an instance that was running, the installer requests a restart only if the original registration still matches. It reports restart failures and does not restart a registration that changed during the operation.
