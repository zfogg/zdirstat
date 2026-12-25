---
name: deploy-service
description: Deploy and verify the zdirstat managed index and API on Windows, Linux, or macOS.
---

# Deploy zdirstat service

Read `docs/service.md` and inspect existing installations, configs, roots, ports and identities before making changes. Build the target-host executable. The service runs the indexer and API in one process. Preserve existing configuration and index data.

Use `zdirstat service install [--user|--system] [--root PATH] [--port PORT] [--start=false]`. System is the default and starts after installation. Use distinct ports to run user and system services together; the default is 8118. On reinstall, an omitted port preserves the configured value and an explicit different port is rejected. Manage the same scope with `service start`, `stop`, `restart` and `uninstall`; pass `--user` for user scope. Uninstall retains data and configuration. A different existing configuration is not overwritten. Inspect the API on the configured port, process identity, scan progress, committed revision and the printed log path; an active supervisor alone does not establish successful indexing.

When running `zdirstat index` and `zdirstat server` as separate processes, update both from the same build: their authenticated local bridge requires matching protocol versions. Verify that the server reconnects to the indexer after the update.

- Windows: user scope uses a limited at-logon scheduled task. A new default user instance stores its index at `%LOCALAPPDATA%\zdirstat\index.sqlite3`; existing registered state paths and older indexes are retained. System scope uses SCM and LocalSystem. The default executable is `%ProgramFiles%\zdirstat\bin\zdirstat.exe`; `--system-install-dir` selects a different directory. Pass that flag again on reinstall to retain a custom directory; omitting it selects the default and relocates an existing custom installation. The system index and logs are under `%WINDIR%\System32\config\systemprofile\AppData\Local\zdirstat`; its config is under the selected user config directory. Prefer `%APPDATA%\zdirstat`, then `%USERPROFILE%\.config\zdirstat`, then `%USERPROFILE%\.zdirstat`, based on existing `config.toml` files. Open an Administrator terminal via Windows+X then A and approve UAC, or use Sudo for Windows (`sudo.exe`) when enabled (e.g. `sudo.exe <abs-binary> ...`, or `sudo.exe --new-window` when inline mode is disabled). Managed Windows services use below-normal priority and a job-object cap of 5% of total CPU capacity, including the API. User-service logs are in `%TEMP%\zdirstat` as `service.PID.log`; CLI and TUI use their own PID files. Service logs rotate at 4 MiB, retain one previous copy, and prune old files above 128 files or 64 MiB.
- Linux: user and system scope use their respective systemd managers. Run system operations with sudo, user operations as the intended user. Verify `systemctl --user` or `systemctl`; consider lingering when a user service must survive logout.
- macOS: user scope uses a LaunchAgent in the user's background launchd domain when available, including over SSH; existing GUI-domain agents retain their domain. System scope uses a root LaunchDaemon. Run system operations with sudo. Inspect the selected `launchctl` domain and account for macOS privacy restrictions and user-session lifetime.

If privileges, GUI sessions, or ports prevent a requested deployment, report the exact failure and preserve the existing installation. Do not claim a complete index solely from a successful start.
