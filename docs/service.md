# Managed indexing

The managed service watches configured directories and keeps a last-known map in
SQLite. Normal scans use a live configured service when it covers the requested root, and otherwise scan in process. Use `--server HOST` to select a service explicitly. Adding `--indexed` uses its existing committed snapshot without requesting a refresh. `--indexed` without `--server` reads a local index, optionally selected with `--index-file`. During the first scan there may
be no committed snapshot yet. Status reports progress and the last committed
revision while a scan runs.

## Install and configure

`zdirstat service install` installs the combined indexer and API and starts it.
Use `--start=false` to install without starting, and `--root PATH` to choose a
root. The default system scope runs elevated and scans `C:\` on Windows or `/`
on Unix; `--user` selects a user service and defaults to the user's home.
Manage either scope with `service start`, `stop`, `restart`, and `uninstall`,
using `--user` or `--system` consistently. System operations require an
Administrator terminal on Windows or `sudo` on Unix. On Windows press
Windows+X, then A, and approve the prompt to open an Administrator terminal.
Stop and uninstall preserve configuration and index data.

The first full traversal of each root runs at up to 1,200 observations per
second when launched by a service manager (or at the configured lower rate).
This fixed ceiling was ballparked from a volume with about 5.45 million NTFS
records and includes extra directory visits; it does not guarantee a scan
duration, and different drives and workloads can be substantially slower.
Progress is saved in the index and resumes after a restart; the service also
checks for changes made while it was stopped before marking the first scan
complete. Unreadable directories remain pending and are retried. Once the
initial traversal is complete, watcher-driven updates and reconciliation run
without the initial pacing. The service processes queued changes immediately
after that traversal and then starts change batches no more often than once
per ten minutes. A restart reconciles changes made while the watcher was down.
Use `service install --fast-initial-scan` for a new
installation, `service --fast-initial-scan` for a service invocation, or set
`fast_initial_scan = true` in the installed `[daemon]` configuration to opt out.
Foreground scans are not subject to the service-only initial limit.

On Windows the system executable defaults to
`%ProgramFiles%\zdirstat\bin\zdirstat.exe`; `service install
--system-install-dir PATH` chooses another protected directory. The installer
checks its ownership and write permissions before copying the executable.
System configuration and state are under the administrator-protected
`%ProgramData%\zdirstat\service\zdirstat` directory.
User configuration is selected in order from `%APPDATA%\zdirstat`,
`%USERPROFILE%\.config\zdirstat`, and `%USERPROFILE%\.zdirstat`.

Build with `make build DEBUG=0`. The service scripts copy a built executable
into the chosen scope's installation directory and make it the persistent
entry point. Use an absolute `--binary=PATH` or `-Binary PATH` if the built
executable is outside PATH. Supply a seed TOML file with `--config=PATH` or
`-Config PATH`, or edit the config path printed at installation. Subsequent
installs preserve that config. The default configuration has no scan roots.

```toml
[daemon]
roots = ["/absolute/path/to/scan"]
# Optional; relative paths are resolved against this config file's directory.
index_file = "/absolute/path/to/index.sqlite3"
reconcile_seconds = 600
observations_per_second = 1200
# fast_initial_scan = true
# ntfs_mft = true

[api]
port = 8118
# endpoint = "http://127.0.0.1:8118"
# address = "127.0.0.1"
# address6 = "::1"
# token_file = "/path/to/api-token"
# ca_file = "/path/to/ca.pem"
# tls_cert = "/path/to/cert.pem"
# tls_key = "/path/to/key.pem"
# tls_key_password_file = "/path/to/password-file"
```

Use absolute scan roots and grant the service identity directory listing,
traversal, and metadata access. On Windows TOML single quotes work for roots
such as `'C:\Scan Fixture'`. Roots can overlap and each receives its own
accounting and revision. An unavailable root with an existing snapshot retains
its last-known entries. Configuration, index state, and service identity are
specific to the selected scope and instance.

The service identity must be able to create and write the selected index file and its parent directory. The parent directory is locked to prevent another cooperative writer from using a database there concurrently.

`ntfs_mft` defaults to true on Windows and false on Linux and macOS. It can
also be overridden with `zdirstat daemon --scan-method walk|mft` or
`zdirstat server --index --scan-method walk|mft`. The foreground indexer starts
watching its roots and performs its first scan when a client requests one.
On restart it reconciles any previously indexed roots to catch offline changes.
Managed Windows services use the native filesystem watcher so NTFS journal
path resolution does not perform unpaced disk work during a fresh traversal.
Windows managed services run at below-normal priority and use a Windows job
object to cap the whole service at 5% of total CPU capacity. This limit includes
the API as well as indexing; foreground commands do not use it.

The default listener uses IPv4 and IPv6 loopback on port 8118. Set different
ports for simultaneously running user and system scopes. The helper reports
the selected service, configuration and logs, and checks that the API responds
with the expected process ID. An occupied port appears in the service logs and
startup fails. Set `api.endpoint` when the probe needs a specific IPv6 address
or certificate hostname. API certificate, key, CA, credential paths and TLS
password file paths can be absolute or relative to the installed config.
Store the key, token and TLS password in files readable by the intended
identity. Use the shared API endpoint, trust and token settings on clients.
See [API configuration and access](api.md).

The worker uses the installed TOML and optional sibling `.env`. The optional
`ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND` setting takes the process environment
value first, then the sibling dotenv value and then the TOML value. A scanned
directory does not supply launch configuration.

```sh
./scripts/service.sh --install=user --binary="/absolute/path/to/zdirstat"
./scripts/service.sh --start
zdirstat --server http://127.0.0.1:8118 /absolute/path/to/scan
zdirstat --tui --server http://127.0.0.1:8118 /absolute/path/to/scan
./scripts/service.sh --status
./scripts/service.sh --restart
./scripts/service.sh --stop
./scripts/service.sh --remove
```

```powershell
.\scripts\service.ps1 -Install user -Binary 'C:\path with spaces\zdirstat.exe'
.\scripts\service.ps1 -Start
zdirstat --server http://127.0.0.1:8118 'C:\Scan Fixture'
.\scripts\service.ps1 -Status
.\scripts\service.ps1 -Restart
.\scripts\service.ps1 -Stop
.\scripts\service.ps1 -Remove
```

Use `--name=NAME` or `-Name NAME` on every operation for a named instance.
`--stage=DIR` or `-Stage DIR` renders an inspectable install in an absolute
directory without registering a system job or requesting elevation. Stop keeps
the installation and data. Restart waits for shutdown and the index lease to
be released before starting the process and probing the API again. Remove
unregisters the job and retains the config, binary and data for later reuse.

## Linux systemd

Run user operations as the intended user with an active systemd user manager.
The script uses `systemctl --user` and enables the service in the user's
`default.target`. User data defaults to
`${XDG_STATE_HOME:-$HOME/.local/state}/zdirstat/<name>`. On headless Raspberry
Pi and BeaglePlay systems, `loginctl enable-linger USER` lets the user manager
start at boot and stay active after logout. Follow the system's privilege
policy for enabling linger. Read logs with `journalctl --user -u NAME.service`.

For a system unit, use
`sudo ./scripts/service.sh --install=system --run-as=USER --binary=/absolute/path/to/zdirstat`.
The system executable and configuration are under `/usr/local/lib/zdirstat`
and `/etc/zdirstat`. The state directory under `/var/lib/zdirstat` belongs to
the selected non-root identity. Without `--run-as` it uses `nobody`, which
can only scan paths that account can access. Use an account dedicated to this
service for private roots. Pass `--scope=system` to lifecycle commands and
read logs with `journalctl -u NAME.service`. The script leaves authentication
and any console or askpass prompt to your explicitly invoked sudo.

## macOS launchd

User installs use a LaunchAgent in the user's `gui/<uid>` domain.
Install and start from that user's signed-in session. System scope uses a
LaunchDaemon in the system domain, installed with explicit sudo. The `service`
command runs system scope as root; the lower-level script also accepts
`--run-as=USER`. The program, config and instance state
live below the scope's `Library/Application Support/zdirstat` directory.
Follow the printed `logs/<pid>.log` path for both stdout and stderr.
The default system plist is `/Library/LaunchDaemons/gg.zfo.zdirstat.plist`.

LaunchAgents start at login and enabled LaunchDaemons load at boot. Stop
disables and unloads a job. Start enables and loads it again. User Agents
inherit the account's filesystem access and macOS privacy restrictions.

## Windows

User scope registers a Task Scheduler background task with an at-logon
trigger, interactive logon type and limited privileges. Manage it from the
same account. State is under `%LOCALAPPDATA%\zdirstat\service\user` and logs
are under `%LOCALAPPDATA%\zdirstat\logs\<pid>.log`. Start enables the task and waits for its
API. Stop disables the logon trigger and requests the process to stop through
its private state directory, allowing the index writer to drain.

System scope registers an automatically started SCM service named `zdirstat` running as
LocalSystem. Its logs are in `%ProgramData%\zdirstat\logs\<pid>.log` under an
administrator- and SYSTEM-only directory. Service output and five-second CPU
samples share this file. CPU percentage is relative to one logical CPU, so it
can exceed 100%. Each log rotates at 4 MiB, keeping one previous copy; oldest
log files are removed when the directory exceeds 128 files or 64 MiB. Writes
are flushed after each sample, although a hard reset can still lose recent data.
Logs held open by other running zdirstat processes are skipped during cleanup,
so the limits can temporarily be exceeded if active logs alone exceed them.
The service handles SCM start, stop and shutdown controls. The executable
and state use the paths described above. Give the service identity access to
the chosen roots and any TLS and API credential files. Use an
already elevated PowerShell for system install and changes. For example,
`.\scripts\service.ps1 -Install system` and
`.\scripts\service.ps1 -Restart -Scope system`.

Windows 11 24H2 and newer include optional Microsoft Sudo for Windows.
If it is already enabled, one launcher example is
`sudo.exe --new-window pwsh -NoProfile -File C:\path\to\zdirstat\scripts\service.ps1 -Install system`.
Use an absolute script and binary path. Force New Window displays output and
errors in the elevated window. Inline mode depends on Windows settings and
policy. The script leaves sudo settings to the user.
[Microsoft Sudo for Windows](https://learn.microsoft.com/en-us/windows/advanced-settings/sudo/)

## Resource and freshness behavior

A coordinator collects watcher hints into bounded queues and
coalesces them for 200 ms. A changed branch on one root can refresh while
a full reconciliation is in progress on another. Events on the same root
wait for its active traversal to finish. File additions, changes and deletions
can refresh without scanning siblings when their indexed ancestry is stable.
On Windows, a readable NTFS volume with an active USN journal uses the journal;
other volumes and unelevated processes use the native watcher. A journal gap,
unresolvable event, or queue overflow schedules reconciliation.
Move notifications reconcile both affected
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
