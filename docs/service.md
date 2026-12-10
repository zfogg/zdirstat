# Managed indexing

The managed service watches configured directories and keeps a last-known map in
SQLite. Use the local commands without a service, or select an indexed endpoint
explicitly with `--indexed` and `--endpoint`. Both stdout and TUI open the
committed snapshot and submit a catch-up hint. During the first scan there may
be no committed snapshot yet. Status reports progress and the last committed
revision while a scan runs.

## Install and configure

The managed process combines the indexer and the API. Build with `make build DEBUG=0`, then run `zdirstat service install`. It copies the running executable to the installation directory, registers the OS job and starts it. `--start=false` installs without starting. `--root PATH` selects the scan root. System scope is the default and requires an elevated terminal: its default root is `C:\` on Windows and `/` on Unix. User scope uses the current user's home by default and runs with that user's ordinary privileges. Use `--user` to choose it; `--system` explicitly selects the default. The flags are mutually exclusive and may also be spelled `--user=true` or `--system=true`.

```sh
# Linux or macOS: user scope
zdirstat service install --user --root "$HOME"
zdirstat service restart --user
zdirstat service stop --user
zdirstat service start --user
zdirstat service uninstall --user

# System scope: use sudo for every lifecycle operation.
sudo zdirstat service install --root /
sudo zdirstat service restart
sudo zdirstat service stop
sudo zdirstat service start
sudo zdirstat service uninstall
```

```powershell
# From an Administrator terminal:
zdirstat service install --root 'C:\'
zdirstat service restart
zdirstat service stop
zdirstat service start
zdirstat service uninstall

# From the ordinary intended user account:
zdirstat service install --user
```

On Windows, press Windows+X then A and approve the prompt to open an Administrator terminal. If [Sudo for Windows](https://learn.microsoft.com/en-us/windows/advanced-settings/sudo/) is enabled, `sudo.exe --new-window C:\absolute\path\zdirstat.exe service install` can launch the elevated command. New-window mode displays output in the elevated window. On Unix, run system operations with sudo; use the ordinary account for user scope. The installer checks that the selected directory exists and can be opened and rejects a filesystem root for user scope. Filesystem permissions can change, and subdirectories can still be inaccessible: inspect scan coverage and progress after installation.

Configuration and index data remain after uninstall. An existing configuration is preserved; if it differs from the requested initial root, installation fails rather than silently changing it. The installer prints the effective paths. Edit the installed TOML to adjust roots, API port and other settings. For example:

```toml
[daemon]
roots = ["/absolute/path/to/scan"]
# Optional; relative paths are resolved against this config file's directory.
index_file = "/absolute/path/to/index.sqlite3"
reconcile_seconds = 900
observations_per_second = 1000

[api]
port = 8118
```

The service identity must be able to create and write the selected index file and its parent directory. The parent directory is locked to prevent another cooperative writer from using a database there concurrently.

The optional `ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND` process environment value takes precedence over the sibling `.env` and TOML settings. See [API configuration and access](api.md) for endpoint, TLS and credential settings. The default listener binds loopback on port 8118 without a token, so other local processes can query the privileged service index. Configure an API token when that access is not appropriate. User and system services need different configured ports to run simultaneously. `zdirstat --indexed PATH` and `zdirstat --tui --indexed PATH` consume their committed snapshot. During the first scan, the API status shows progress before a snapshot is committed.

## Platform managers and logs

Linux uses systemd user units or system units. User units require an active user manager; `loginctl enable-linger USER` can keep that manager running after logout. System units installed through `zdirstat service` run as root so the default root can be traversed. macOS uses a LaunchAgent in `gui/<uid>` or a root LaunchDaemon. macOS privacy controls and filesystem permissions can still limit visibility, even for root. Reference definitions are in `service/systemd` and `service/launchctl`; the installer generates the actual definitions with scope-specific paths.

Windows user scope is a limited at-logon scheduled task, not an SCM service. System scope is an automatically started SCM service running as LocalSystem. It handles SCM start, stop and shutdown controls and can access protected local paths subject to their ACLs. The default system executable is `%ProgramFiles%\zdirstat\bin\zdirstat.exe`; `service install --system-install-dir PATH` chooses another executable directory. The system index is under the protected LocalSystem profile at `%WINDIR%\System32\config\systemprofile\AppData\Local\zdirstat\index.sqlite3`; user-scope state is separate under `%LOCALAPPDATA%\zdirstat\service`. Service configuration is under the selected user config directory in `service\system\zdirstat` or `service\user\zdirstat`. On Windows the application selects the first existing `config.toml` in `%APPDATA%\zdirstat`, `%USERPROFILE%\.config\zdirstat`, and `%USERPROFILE%\.zdirstat`, in that order; if none exists it uses `%APPDATA%\zdirstat`. Existing files are preserved. The system service verifies its config against an installation-time hash held in the SCM service registration, so editing the service config requires reinstalling it from an elevated terminal. The service log is `%TEMP%\zdirstat\service.PID.log` using the installer's temp directory. CLI and TUI logs are `%TEMP%\zdirstat\cli.PID.log` and `tui.PID.log`. On Unix, service logs are under the installed state directory's `logs`, and CLI/TUI logs are under the user's state directory. Each process has its own log file.

The lower-level `scripts/service.sh` and `service/windows/service.ps1` interfaces remain available for staged definitions, named instances, status and custom service identities. The Windows `scripts/service.ps1` compatibility entry point delegates to the latter. See their help before using them. A system identity must be able to read its config and scan roots and write its state directory.

## Resource and freshness behavior

A coordinator collects native watcher hints into bounded queues and
coalesces them for 200 ms. A changed branch on one root can refresh while
a full reconciliation is in progress on another. Events on the same root
wait for its active traversal to finish. An existing file with the same filesystem object can refresh
without scanning its siblings. Move notifications reconcile both affected
branches in one update when possible.
Top-level changes, full queues or watcher gaps can require a full
reconciliation. A full pass after startup catches offline changes. A
periodic full pass catches silent losses and changes the native backend
cannot report. The worker retries paths with incomplete coverage and
deduplicates refresh requests against active, pending and recently refreshed
roots. It compares the native volume identity with the committed root, so
an unmounted volume leaves a stale snapshot even when an underlying mount
directory is still visible. It reconciles when the expected volume returns.
Use a separate instance or data directory to index a replacement volume at
the same path.

Each native scan uses one metadata worker. The full and changed traversal
slots share the observation budget. Individual filesystem operations can
block and each scanner can issue a burst of up to 32 metadata reads before
pacing. OS service settings additionally lower CPU
and I/O priority where supported. The Linux system unit also sets a 50%
CPU quota and reduced I/O weight. The index writer commits through the
shared batcher (maximum 60 commit and publication batches per second).
Cancelled scans leave the previous snapshot visible. Complete admitted
updates drain during shutdown when storage is available.
