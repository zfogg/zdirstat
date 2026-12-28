# Managed indexing

The managed service watches configured directories and keeps a last-known map in
SQLite. Normal scans and `--indexed` use a live configured service when it covers the requested path. Normal scans otherwise run in process; `--indexed` falls back to an existing local index. Use `--server HOST` to select a service explicitly and `--index-file` to select a local index. During the first scan there may
be no committed snapshot yet. Status reports progress and the last committed
revision while a scan runs. Initial and reconciliation scan status includes the issue count and
up to three affected paths and error kinds as they are encountered; if the scan
cannot finish, its final status reports the examples and retry state.
After an interrupted initial walk resumes, it performs a catch-up pass over
previously visited directories before reporting completion. CLI loading and
the TUI label this phase “Rechecking,” and status reports it in the message field. File
progress counts restart for that pass; the cumulative observation count can
therefore exceed the number of files. Both passes obey the configured scan
pacing, so a restart can take longer than a single traversal.
During a managed initial walk, exact file changes can be refreshed before the
root scan finishes when their indexed ancestors can be verified. For a known
hard-linked file, the fast path requires the same object and link count and
verifies up to eight known aliases before updating them together. Ambiguous
changes, directory changes, hard-link topology changes, more than eight known
aliases, and hints beyond the bounded fast-path queue remain queued for
reconciliation. A live view can lag those changes during a long scan.
The fast-path queue releases processed hints; notifications that arrive while a
hint is being checked remain eligible for another pass.
After an incomplete initial scan, exact hints can also be processed while a
root-level retry is pending. The root retry remains necessary to reconcile
ambiguous changes and unreadable directories. A failed branch is backed off
independently so it does not delay hints for unrelated readable paths.
On Linux, if recursive watcher setup fails, the service keeps nonrecursive
watches on up to 1,024 reachable directories, inspecting at most 16,384
entries, and retries full watcher setup every five minutes. New or unwatched
directories discovered through an existing watch are added to the bounded set;
each new subtree inspection is limited to 1,024 entries. Registration can race
with changes, and directories beyond its limits can still lag until
reconciliation. The partial watcher is not evidence of complete change coverage.
If a directory changes while it is being enumerated, the initial walk marks it
unobserved and can retry it once after other pending directories, with at most
64 such retries in one pass. Repeated changes or unreadable directories remain
incomplete and follow the normal retry policy.
On Windows, a resumable initial walk retries a denied directory enumeration
using the effective token's backup privilege when available. Failures that
remain after that retry are reported and retained as incomplete coverage.
On Unix, a directory must also be searchable; an empty directory that can be
listed but not searched is reported as incomplete.
Before the first complete scan report exists, snapshots describe committed
stale directories as unverified without guessing the original error. Consult
service status for the detailed error; a successful retry clears that gap.

For a directory beneath an indexed root, the local reader and server can return
a scoped snapshot without materializing the rest of the root. A scoped snapshot is
limited to 100,000 entries and 64 MiB of encoded entry data. Older servers
fall back to a full root snapshot, which has its own entry limit.
When the CLI reads a local or compatible remote index, its loading total is the
scoped count of indexed file paths, including hard-link aliases. Remote reads
check the index revision and retry if it changes; after repeated changes they
fall back to an unpinned read with an unknown loading total. The count does not
imply that a partial index contains every file on the filesystem.
For `--indexed --tui` with a large local index, the TUI opens a socket-free
paged reader instead of materializing the entire scoped snapshot. Smaller
indexes continue to show incremental loading progress.
While a server sends a scoped or full-root snapshot, the CLI switches to
received-byte progress, using the response length when available. This also
applies to live server reads and older servers using the full-root fallback.
For an interactive existing-index read of a root or indexed directory on a
compatible persistent-index server, the CLI first displays bounded,
revision-checked paged map previews. It restores the normal screen before
printing the final result. An interactive `--server HOST --indexed` read from a
direct-MFT source also displays provisional previews while its directory pages
load. Local `--indexed` reads likewise display provisional previews from either
the selected index file or direct MFT. Direct-MFT previews use temporary disk
staging and the CLI's existing snapshot memory limits. Redirected output and
older-server fallbacks still buffer the snapshot before rendering.
Interactive local filesystem scans also show provisional root pages as files
are discovered. The page is bounded and labeled if the root has more children
than fit; the final result still comes from the completed scan. If temporary
staging would be inside the scanned root, the preview uses a bounded in-memory
projection instead. It attributes each identified object to its
lexicographically smallest observed path and adjusts that attribution if an
earlier hard link appears.
Provisional totals omit unknown identities and objects beyond the 250,000-object
or 64 MiB path budgets; affected frames are labeled partial. If more than 64
unavailable paths or 1 MiB of their paths need to be tracked, the provisional
map clears while the scan and progress display continue.
For an interactive local scan or indexed read, Ctrl+C restores the terminal and
cooperatively cancels the work, allowing private preview state to close before
exit. Cancellation can wait for a filesystem operation already in progress.
Forced process termination can still leave temporary files behind.
Interactive remote indexed reads also close pending client requests on Ctrl+C.
If a forced refresh was already admitted, the service may continue that scan
after the client exits.
Interactive server `--refresh-index` reads show only the new scan's provisional
results, including bounded directory-page previews for large scans. A refresh
whose final result exceeds the CLI snapshot limit still needs the TUI's paged
view; the one-shot CLI reports that limit rather than printing an incomplete
final result.

## Install and configure

`zdirstat service` runs the indexer and API together in the foreground. If its
default config does not exist, it scans the filesystem root when elevated or
the current user's home otherwise. An explicitly selected config and an
installed service's config must exist; missing files are reported as errors.

`zdirstat service install` installs the combined indexer and API and starts it.
Use `--start=false` to install without starting, and `--root PATH` to choose a
root. Use `--port PORT` to select the API port when another instance already
uses the default 8118. On reinstall, an explicitly supplied port must match the
existing configuration; an omitted port preserves it. The default system scope
runs elevated and scans `C:\` on Windows or `/`
on Unix; `--user` selects a user service and defaults to the user's home.
Manage either scope with `service start`, `stop`, `restart`, and `uninstall`,
using `--user` or `--system` consistently. System operations require an
Administrator terminal on Windows or `sudo` on Unix. On Windows press
Windows+X, then A, and approve the prompt to open an Administrator terminal.
Windows root preflight uses the same backup-privilege enumeration retry as the
scanner when the effective token has that privilege.
Stop and uninstall preserve configuration and index data.
Stopping during an index transaction cancels and rolls back that uncommitted
transaction; already committed revisions still finish publication. The next
start reconciles any scan work that did not commit.
If the installed executable is missing, `service stop` and `service uninstall`
use the invoking executable to verify the writer lease before completing. Start
and restart require the installed executable.
Reinstalling can restore a missing executable after stopping the registered
instance and checking its writer lease; existing config and data are retained.
Use `--name NAME` on each lifecycle command to manage a separate named instance;
the default name is `zdirstat`.

On Windows the system executable defaults to
`%ProgramFiles%\zdirstat\bin\zdirstat.exe`; `service install
--system-install-dir PATH` chooses another protected directory. The installer
checks its ownership and write permissions before copying the executable.
On reinstall, pass `--system-install-dir` again to retain a custom directory;
omitting it selects the default and relocates the existing installation. The
previous executable is retained.
System state is under the protected LocalSystem profile at
`%WINDIR%\System32\config\systemprofile\AppData\Local\zdirstat`.
When reinstalling an older Windows system service, the installer checks the
previous ProgramData, user-profile, and legacy service locations for an index.
The unscoped user-profile location applies only to the default instance, and
is copied only when its indexed roots match the effective system config; a
different user index stays in place while the system creates its own index.
If the destination has no index, it holds the writer leases and copies a
consistent SQLite snapshot, including committed WAL data; the original stays
in place. An interactive terminal shows the copy's SQLite page progress;
redirected output does not contain animation controls. An existing destination
is never overwritten and is reported along
with the retained old index. A custom `index_file` requires explicit migration.
System service logs are under its `logs` subdirectory; user-service logs remain
under `%TEMP%\zdirstat`. Service logs record process CPU use every five seconds,
rotate at 4 MiB with one previous copy, and prune old service logs when their
directory exceeds 128 files or 64 MiB. Active process logs are retained.
User configuration is selected in order from `%APPDATA%\zdirstat`,
`%USERPROFILE%\.config\zdirstat`, and `%USERPROFILE%\.zdirstat`.
An existing top-level or scope-specific configuration takes precedence over
an empty directory; when no configuration exists, the AppData location is used.

Build with `make build DEBUG=0`. The service scripts copy a built executable
into the chosen scope's installation directory and make it the persistent
entry point. Use an absolute `--binary=PATH` or `-Binary PATH` if the built
executable is outside PATH. Supply a seed TOML file with `--config=PATH` or
`-Config PATH`, or edit the config path printed at installation. Subsequent
installs preserve that config. The generated configuration contains the selected
root, including the scope-dependent default when `--root` is omitted.

```toml
[daemon]
roots = ["/absolute/path/to/scan"]
# Optional; relative paths are resolved against this config file's directory.
index_file = "/absolute/path/to/index.sqlite3"
reconcile_seconds = 900
observations_per_second = 1000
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

For an initial managed walk of a Windows drive root, when no observation rate
is configured, the service attempts to estimate a 90-minute pace from that
volume's MFT record capacity. This is an estimate: unused or extension records,
hard links, filesystem speed, competing work, and the service CPU limit can
change the actual duration. During the initial walk, the shared observation
budget can rise to the estimate; it returns to the normal rate afterward. If the MFT cannot be read, the
service keeps the default rate. An
explicit `observations_per_second` or `ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND`
always takes precedence. Subsequent walk updates retain the ordinary rate and
batching policy. The direct MFT backend uses the same estimate for its
initial background traversal, without persisting a duplicate per-file index.
Foreground `index` and `server --index` also honor
`ZDIRSTAT_DAEMON_OBSERVATIONS_PER_SECOND` from the process environment or the
launch directory's `.env`, in that order.
After that traversal completes, later traversals in the same service process
use the normal rate. Its live results remain provisional. After the initial
traversal, a bounded batch of known single-link file changes can be re-read
and streamed with updated directory totals. The service checks the observed
watcher generation throughout the pass; this detects reported changes but
does not prove that no notification was missed. Unknown identities, hard
links, ambiguous or oversized events, watcher failure, and changes during
the pass invalidate the generation and require another traversal. Restarts
are batched at a 500 ms minimum interval and do not overlap for the same root.
The previous generation remains invalid until replacement data is available;
an explicit refresh can request a new one immediately. Large roots can take
longer to traverse, and existing scan pacing limits their resource use.
After a direct traversal finishes, the service also schedules a full
reconciliation at the configured `reconcile_seconds`, even if no watcher
event arrives. The timer starts after completion, so periodic work does not
interrupt or overlap the initial traversal. This provides another opportunity
to discover missed changes; it does not make interim results authoritative.
When bounded watcher hints are available, the replacement traversal visits
affected directory branches first. Ambiguous, out-of-scope, or oversized
change sets fall back to the normal traversal order. Reported change paths are
kept in memory only; the protected temporary frontier stores directory
priorities. After a completed traversal, a replacement can reuse that temporary
directory-only frontier to revalidate changed parent identities on its newly
opened source before prioritizing them. Old entry IDs are never published by the
replacement; failed identity checks discard the priorities. For supervised direct sources, a change watcher remains active
while replacement workers stop and start; if its notifications are lost,
the service reopens it and uses a full traversal. These notifications do not
establish filesystem continuity.

Use absolute scan roots and grant the service identity directory listing,
traversal, and metadata access. On Windows TOML single quotes work for roots
such as `'C:\Scan Fixture'`. Roots can overlap and each receives its own
accounting and revision. An unavailable root with an existing snapshot retains
its last-known entries. During an initial walk, incomplete child observations
also retain existing metadata as stale until a complete retry succeeds.
Repeated failed initial walks retry with exponential backoff, beginning at the
smaller of the reconciliation interval or 30 seconds and capped at ten minutes.
An explicit refresh can start sooner.
Configuration, index state, and service identity are
specific to the selected scope and instance.

The service identity must be able to create and write the selected index file and its parent directory. The parent directory is locked to prevent another cooperative writer from using a database there concurrently.

Windows managed services run at below-normal priority and use a job object to
cap the entire service at 5% of total processor capacity, including the API.
Foreground commands do not use this cap.

`ntfs_mft` defaults to true on Windows and false on Linux and macOS. It can
also be overridden with `zdirstat daemon --scan-method walk|mft`,
`zdirstat server --index --scan-method walk|mft`, or
`zdirstat index --scan-method walk|mft`. The foreground indexer starts
watching and scanning its roots immediately. Initial walk and persistent
`ntfs_mft` scans share the resumable initial scan lifecycle: both commit
bounded incremental batches, persist checkpoints under the service checkpoint
directory (excluded from indexing and preserved across shutdown/restart),
resume from their last committed cursor on restart instead of starting over,
and remove checkpoints only after finalization commits. If raw MFT access is
unavailable or unsupported for a root, the persistent indexer records the
fallback reason and falls back to the resumable initial walk without losing
checkpointing. On restart after completion, the service reconciles previously
indexed roots to catch offline changes.

For a managed daemon, foreground `server --index`, or separate `index` process,
an MFT request probes each root separately. A supported,
accessible root without overlapping legacy index data uses the provisional
direct-MFT source; unavailable or unsupported roots use the walk indexer.
The combined service, `server --index`, and separate `index` process start one
shared direct traversal in the background; live clients join it and late
clients load the current view. A forced refresh reserves its new traversal
until the requesting client is subscribed.
Slow probes remain pending rather than triggering a second indexer. Direct
results use best-effort notifications, which can be delayed or missed. For an
exact indexed root, the daemon retains its existing walk index while a direct
traversal runs. The daemon retires that root's duplicate entries and removes its
records from the replay journal only after a complete direct generation has
established a continuity fence. The currently available live direct source
does not establish that fence, so an existing walk index remains in place.
Retirement also requires complete, verified metadata for the root and its
entries. The direct traversal does not yet provide that root proof, so even a
fenced source cannot currently retire an existing walk index. MFT-derived
directory sizes are unknown unless separately measured natively; reparse and
other special-file preservation also remains unproven.
Files with unknown identity, link count, modification time, apparent size, or
allocated size also prevent retirement until a later complete generation.
Other
roots and their journal records are retained; live clients resnapshot across
the transition. Ambiguous or overlapping indexed roots remain on walk.
The direct traversal reserves its active directory continuation. If all
bounded directory streams are in use, a concurrent client receives a busy
response without interrupting the scan. The bundled directory pager retries
that response at half-second intervals, and its wait can be cancelled.
Retirement rewrites retained history in one transaction, during which other
index writes wait. Stopping the daemon cancels and rolls back an unfinished
retirement. The service also checks the direct source during retirement and
cancels the transaction if it observes a failure. The source's change signal
is checked during database work and immediately before commit. Those checks
supplement the required continuity fence; notifications alone do not qualify.

The separate `zdirstat index` process and a read-only `zdirstat server` can use
the same `--index-file PATH`. The server discovers the indexer's verified direct
sources through an authenticated local bridge. The bridge transfers bounded
pages and fresh scan batches; a lost connection invalidates its active source,
and a new connection starts a new generation before streaming again. The two
processes must use matching local bridge protocol versions. Update the
server and indexer from the same build and verify that they reconnect; protocol
version 2 adds a distinct follow request and cannot communicate with version 1.
Walk previews retain the latest state independently for up to 64 roots; if
their estimated retained size exceeds the bridge's 63 MiB budget, the affected
preview reports a memory-limit error while indexing continues. A preview that
exceeds the 16 MiB bridge message limit reports an error without disconnecting
the indexer and server. Initial scans and full-root walk refreshes use
disk-backed paged previews from their first root observation when temporary
storage is available, avoiding a large in-memory snapshot frame and exposing
only newly scanned results. The committed index remains available until the
refresh commits; incomplete or inaccessible paths retain their previous
coverage and staleness in the final committed result.
For a live paged-index TUI, the current committed map remains interactive
beside a separately labeled, read-only scan preview. The preview follows the
displayed directory as it is discovered; it does not supply cleanup identities.
It fetches up to 2,048 entries in pages of at most 512, with a short time budget
for additional pages. A preview that does not include the whole directory is
labeled accordingly.
While a direct-MFT source starts, CLI loading reports the number of root entries
checked; it switches to directory-entry counts once the source is ready. The
root-entry total is unknown until the service can establish the scope.
Direct results remain provisional, including after reconnect: notifications alone do
not prove that every filesystem change was observed. On Windows, an accessible
USN journal supplies additional best-effort change hints; if it cannot be opened,
the notification watcher remains in use. Journal hint readers are limited to
64 per process; a stalled volume operation does not block service shutdown, and
holds its worker slot until it exits. A journal read failure invalidates the
provisional generation. A reader polls sooner when its bounded batch leaves
journal pages pending; this does not raise the client rendering rate. A matching Windows USN
journal position by itself also cannot prove an unchanged live snapshot,
because repeated writes through an open handle may be coalesced. If the root
or its backing device cannot be accessed, the indexer reports the reason and
uses walk. A running direct source retries transient failures; if recovery
continues to fail for at least 15 seconds, it detaches the direct source and
returns the root to the walk indexer.
When a direct view is invalidated, the TUI retains its last displayed page as
stale while reconnecting to that source, until a replacement page or walk
fallback takes over. The retained entries cannot provide cleanup
authority; existing marks are quarantined until they are verified again.
The direct-MFT traversal frontier, session link identities, and provisional
directory aggregates use protected temporary disk storage. Link identities keep
names and file references stable for the current query generation without
retaining file sizes or other per-file MFT metadata. Storage or scan failures invalidate the provisional
view and are recorded in the service log. Temporary writes check for at least
256 MiB of reserve plus 16 MiB of write headroom; concurrent disk use can still
cause a write to fail between checks.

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
New named Windows instances install their executables under
`zdirstat\instances\NAME\bin`; the default instance remains in `zdirstat\bin`.
Existing registrations continue to use their recorded executable paths.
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

User installs use a LaunchAgent in the user's `user/<uid>` background domain
when it is available, including in an SSH session. Existing GUI-domain agents
retain their `gui/<uid>` domain; they require that graphical session to be
available. The selected domain must exist before installation or startup.
The background domain's lifetime depends on macOS user-session management;
use system scope when the service must run independently of user sessions.
System scope uses a LaunchDaemon in the system domain, installed with explicit
sudo. The `service`
command runs system scope as root; the lower-level script also accepts
`--run-as=USER`. The program, config and instance state
live below the scope's `Library/Application Support/zdirstat` directory.
Follow the printed `logs/service.<pid>.log` path for both stdout and stderr.
The default system plist is `/Library/LaunchDaemons/gg.zfo.zdirstat.plist`.

LaunchAgents load in their applicable user session; enabled LaunchDaemons load
at boot. Stop disables and unloads a job. Start enables and loads it again.
User Agents inherit the account's filesystem access and macOS privacy restrictions.
An unloaded GUI agent can be removed while its GUI domain is absent, provided
the service has released its index; a standalone stop still requires the domain
so the job can be disabled.

## Windows

User scope registers a Task Scheduler background task with an at-logon
trigger, interactive logon type and limited privileges. Manage it from the
same account. A new default instance stores its index at
`%LOCALAPPDATA%\zdirstat\index.sqlite3`; existing registered state paths and
older indexes are preserved. Named instances use separate state directories
under `%LOCALAPPDATA%\zdirstat\service\user`. Logs
are under `%TEMP%\zdirstat\service.<pid>.log`. Start enables the task and waits for its
API. Stop disables the logon trigger and requests the process to stop through
its private state directory, allowing the index writer to drain.

System scope registers a real automatically started SCM service running as
LocalSystem. It handles SCM start, stop and shutdown controls. The executable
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
Managed walk-indexed roots use the native watcher. The indexing runtime also
supports the Windows USN journal when its MFT preference is enabled and the
journal is accessible; a gap, unresolvable event, or queue overflow schedules
reconciliation. The journal covers the whole volume. For outside file changes,
the watcher checks file identity, volume, and link count when possible. It
refreshes indexed aliases individually when their verified names and the
outside name account for all links; otherwise it reconciles the root. This can
increase work on a busy volume. Direct-MFT roots use the
provisional notifications described above.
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

For managed walk roots, watcher changes wait for the first initial traversal
attempt. If it remains incomplete, changes under already indexed directories
can still be processed between root retries; unindexed branches wait for the
initial traversal. The first accumulated batch runs immediately; subsequent
batches start at least 500 ms apart. Changes arriving during a batch join
the next batch. Explicit forced refreshes do not wait for this watcher schedule.
Foreground and direct-MFT sources use their own refresh behavior.

During reconciliation the scanner checks directory contents and file metadata. A requested subtree can be committed before its parent scan completes and seeded into that parent with partial coverage. A broad scan may rebase only over its own seed commits; unrelated revisions still require a retry.

Each native scan uses one metadata worker. The full, changed, and priority request traversal
slots share the observation budget. Individual filesystem operations can
block and each scanner can issue a burst of up to 32 metadata reads before
pacing. OS service settings additionally lower CPU
and I/O priority where supported. The Linux systemd units set a 20% CPU quota,
`CPUWeight=10`, `IOWeight=10`, `Nice=19`, `CPUSchedulingPolicy=idle`, and
`IOSchedulingClass=idle` so background indexing yields to active user workloads.
The index writer commits through the
shared batcher (maximum 60 commit and publication batches per second).
Cancelled scans leave the previous snapshot visible. Complete admitted
updates drain during shutdown when storage is available.
