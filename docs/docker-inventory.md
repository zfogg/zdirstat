# Docker inventory provider

The [Docker inventory issue](https://github.com/zfogg/zdirstat/issues/10) is implemented as the public `zdirstat::docker` provider. The cleanup CLI and TUI can consume the same inventory and selection tokens when [cleanup review](https://github.com/zfogg/zdirstat/issues/12) is wired.

```rust
use zdirstat::docker::DockerCli;

let docker = DockerCli::default();
let inventory = docker.inventory(Some("desktop-linux"))?;
for candidate in inventory.candidates() {
    println!("{:?} {} {:?}", candidate.object_ref.kind(), candidate.object_ref.id(), candidate.reclaim);
}
```

Pass `None` to resolve the Docker CLI's effective context, including its environment overrides, once per inventory. Each request then names that context explicitly. The CLI's `system dial-stdio` transport applies the existing context's SSH, TLS, Unix socket or Windows named pipe configuration. The provider uses Docker Engine API GET operations and negotiates versions 1.40 through 1.49 for their inventory response shape. It checks the endpoint and Engine ID on both sides of collection. Missing Docker, an unavailable context or Engine, access denial, malformed responses and timeouts have distinct diagnostic kinds where Docker exposes the distinction. Raw endpoint addresses, driver options, stderr and response bodies are excluded from diagnostics. [Docker contexts](https://docs.docker.com/engine/manage-resources/contexts/) · [Engine disk usage API](https://docs.docker.com/reference/api/engine/version/v1.49/)

## Candidate evidence

| Kind      | Candidate evidence                                                                                                                        | Size and reclaim estimate                                                                                                                |
| --------- | ----------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------- |
| Container | Created, exited or dead. Running, paused, restarting and stopped Swarm tasks are held.                                                    | Writable layer bytes.                                                                                                                    |
| Image     | No container or child image references, with a reason for dangling or tagged but unused. Manifest references cover multi-platform images. | Docker reports total and shared bytes. Estimated standalone reclaim is total minus shared when both values are available and consistent. |
| Volume    | Plain local driver and local scope, known creation time, zero daemon references and no container references.                              | Docker's volume usage. The estimate describes bytes on the Docker Engine's storage.                                                      |

Rows also expose in-use objects and objects with unknown eligibility. Both running and stopped containers keep image and volume references. Known zero and unavailable measurements have separate representations. A failed disk-usage request leaves the listing available with an error and whatever independent evidence the Engine supplied. Driver-backed or externally mounted volumes with insufficient reference or identity evidence stay unverified. Observations span multiple requests, so list warnings and unavailable accounting limit what can be concluded.

Image estimates exclude shared bytes, even if a whole selection would release some of them. A grouped cleanup total must retain that limitation. Docker bytes and host filesystem reclaim answer different questions. The [volume inspection provider](https://github.com/zfogg/zdirstat/issues/11) owns backing-file and compaction evidence.

## Cleanup handoff

- Keep the `DockerObjectRef` from the reviewed row. It retains the context and Engine identity, object kind and full ID or volume name, and image aliases or volume creation evidence. The details view can show container dependencies, including their activity, associated image IDs, and the estimate state.
- Call `DockerCli::revalidate` immediately before each explicitly confirmed operation. It targets the saved context, refreshes dependencies independently of the index, and returns `Eligible`, `Blocked`, `Gone`, `ObjectChanged` or `ContextChanged`. Only an eligible result permits the cleanup lane to attempt the operation. Treat transport or discovery errors as a failed check.
- A selection from Docker's `default` context retains its resolved endpoint. If `DOCKER_HOST` redirects `default`, revalidation returns `ContextChanged` before sending an Engine API request to the new endpoint. The context label and transport scheme are safe to show alongside that result.
- Use the supported single-object Docker removal command or API with the validated context and full reference. Use ordinary container removal without removing volumes, ordinary volume removal, and image removal with pruning of parent images disabled. Keep Docker's dependency checks enabled and surface conflicts, including images with aliases that need explicit review. Treat an object that vanishes between check and execution as gone and report each outcome.
- Docker volume identity evidence combines the name with the creation timestamp and driver metadata. Docker can report creation time at second precision and does not expose a local volume generation token. A same-name recreation with identical metadata within that precision can be indistinguishable. Docker's check and removal are separate operations. Keep this limitation in review and refresh the affected inventory after any attempted removal.

## Verification

`cargo test --locked --lib docker` runs the fake Engine tests. The extensive test creates uniquely named, disposable containers, images and volumes in an explicitly selected Engine and cleans those fixtures up on exit. Use a Linux Docker Engine and an image that already exists in that Engine with `/bin/sh` and `sleep`. The default test image is `busybox:1.37`.

```sh
ZDIRSTAT_TEST_DOCKER_CONTEXT=desktop-linux ZDIRSTAT_TEST_DOCKER_IMAGE=busybox:1.37 \
  cargo test --locked --test docker_inventory disposable_docker_inventory_and_revalidation -- --ignored
```
