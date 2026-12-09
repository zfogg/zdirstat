# Docker inventory provider

The [Docker inventory issue](https://github.com/zfogg/zdirstat/issues/10) is implemented as the public `zdirstat::docker` provider. The cleanup CLI and TUI can consume the same inventory and selection tokens when [cleanup review](https://github.com/zfogg/zdirstat/issues/12) is wired.

```rust
use zdirstat::docker::DockerEngine;

let docker = DockerEngine::default();
let inventory = docker.inventory(Some("desktop-linux"))?;
for candidate in inventory.candidates() {
    println!("{:?} {} {:?}", candidate.object_ref.kind(), candidate.object_ref.id(), candidate.reclaim);
}
```

Pass `None` to resolve the effective Docker context from `DOCKER_CONTEXT`, `DOCKER_HOST`, the active context in Docker's configuration, or the platform default. A supplied context name wins. The provider reads named contexts from the Docker configuration directory, including Docker Desktop and rootless contexts. It uses Bollard for Engine API responses with in-process Unix socket, Windows named pipe, TCP/TLS, and SSH transports. The Engine API version negotiates between 1.40 and 1.49 to preserve per-object disk usage on the supported Docker releases. [Docker contexts](https://docs.docker.com/engine/manage-resources/contexts/) · [Bollard client](https://docs.rs/bollard/0.19.4/bollard/)

For an SSH context, the provider resolves the host alias and verifies the server's public key against known hosts. It uses the configured private key files or local SSH agent and opens the Docker Unix socket through SSH stream-local forwarding. The SSH server must permit that forwarding. The socket defaults to `/var/run/docker.sock`. Include the socket path in the SSH endpoint for a rootless remote Engine, for example `ssh://engine.example.test/run/user/1000/docker.sock`. SSH proxy commands, jump hosts, and host certificates are currently unsupported.

The provider checks the endpoint and Engine ID on both sides of collection. Diagnostic errors distinguish unavailable contexts and Engines, denied access, malformed responses, unsupported transports, and timeouts. Engine availability is independent of whether the Docker CLI is installed. Diagnostics omit endpoint addresses, credentials, and response bodies.

Each HTTP response has a 64 MiB limit, including headers and chunk framing. An oversized object list fails inventory before deserialization. If the separate disk-usage request exceeds the limit, the inventory exposes the error with the measurements it could verify independently.

## Candidate evidence

| Kind      | Candidate evidence                                                                                                                        | Size and reclaim estimate                                                                                                                |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Container | Created, exited or dead. Running, paused, restarting and stopped Swarm tasks are held.                                                    | Writable layer bytes.                                                                                                                    |
| Image     | No container or child image references, with a reason for dangling or tagged but unused. Manifest references cover multi-platform images. | Docker reports total and shared bytes. Estimated standalone reclaim is total minus shared when both values are available and consistent. |
| Volume    | Plain local driver and local scope, known creation time, zero daemon references and no container references.                              | Docker's volume usage. The estimate describes bytes on the Docker Engine's storage.                                                      |

Rows also expose in-use objects and objects with unknown eligibility. Both running and stopped containers keep image and volume references. Known zero and unavailable measurements have separate representations. A failed disk-usage request leaves the listing available with an error and whatever independent evidence the Engine supplied. Driver-backed or externally mounted volumes with insufficient reference or identity evidence stay unverified. Observations span multiple requests, so list warnings and unavailable accounting limit what can be concluded.

Image estimates exclude shared bytes, even if a whole selection would release some of them. A grouped cleanup total must retain that limitation. Docker bytes and host filesystem reclaim answer different questions. The [volume inspection provider](https://github.com/zfogg/zdirstat/issues/11) owns backing-file and compaction evidence.

## Cleanup handoff

- Build the candidate list from `DockerInventory::candidates()` and use `DockerInventory::objects` for inspection of held and unverified rows. Show the disposition, container references and their activity, dependent image IDs, and the estimate state. A flag keeps the reviewed `DockerObjectRef`, which retains the context and Engine identity, the object kind and full ID or volume name, and image aliases or volume creation evidence.
- Call `DockerEngine::revalidate` immediately before each explicitly confirmed operation. It targets the saved context, refreshes dependencies independently of the index, and returns `Eligible`, `Blocked`, `Gone`, `ObjectChanged` or `ContextChanged`. Only an eligible result permits the cleanup lane to attempt the operation. Treat transport or discovery errors as a failed check.
- A selection from Docker's `default` context retains its resolved endpoint. If `DOCKER_HOST` redirects `default`, revalidation returns `ContextChanged` before sending an Engine API request to the new endpoint. The context label and transport scheme are safe to show alongside that result.
- Use Docker's single-object Engine API with the validated context and full reference. Use ordinary container removal without removing volumes, ordinary volume removal, and image removal with pruning of parent images disabled. Keep Docker's dependency checks enabled and surface conflicts, including images with aliases that need explicit review. Treat an object that vanishes between check and execution as gone and report each outcome.
- Docker volume identity evidence combines the name with the creation timestamp and driver metadata. Docker can report creation time at second precision and does not expose a local volume generation token. A same-name recreation with identical metadata within that precision can be indistinguishable. Docker's check and removal are separate operations. Keep this limitation in review and refresh the affected inventory after any attempted removal.

## Verification

`cargo test --locked --lib docker` runs the fake Engine tests. The extensive test uses the Docker CLI to create and clean up uniquely named disposable containers, images and volumes in an explicitly selected Engine. The provider itself connects directly to the Engine. Set `ZDIRSTAT_TEST_DOCKER_CLI` to an absolute CLI path to run the fixture with Docker absent from `PATH`. Use a Linux Docker Engine and an image that already exists in that Engine with `/bin/sh` and `sleep`. The default test image is `busybox:1.37`.

```sh
ZDIRSTAT_TEST_DOCKER_CONTEXT=desktop-linux ZDIRSTAT_TEST_DOCKER_IMAGE=busybox:1.37 \
  cargo test --locked --test docker_inventory disposable_docker_inventory_and_revalidation -- --ignored
```
