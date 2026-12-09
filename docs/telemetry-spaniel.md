# Local Spaniel

Run `docker compose up -d --wait` from the checkout you use for telemetry.
The `zdirstat-telemetry` Compose project owns its Docker network and
`zdirstat-telemetry_spaniel-data` volume. Compose can recreate the container
while preserving the DuckDB file in that volume.

| Listener            | Address                      |
| ------------------- | ---------------------------- |
| UI and HTTP API     | `http://127.0.0.1:29461`     |
| Streamable HTTP MCP | `http://127.0.0.1:29461/mcp` |
| OTLP HTTP/protobuf  | `http://127.0.0.1:29462`     |
| OTLP gRPC           | `http://127.0.0.1:29463`     |

Select HTTP/protobuf with `OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf` and
`OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:29462` when setting an explicit
local exporter. For gRPC, set the protocol to `grpc` and point the endpoint at
port 29463. The project's `.codex/config.toml` registers MCP on the UI port.
Compose publishes all three listeners on IPv4 loopback.

For a mixed-transport setup, set the per-signal protocol and endpoint together
for each signal that uses a different transport. For example, use
`OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=grpc` and
`OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://127.0.0.1:29463` to send just traces
over gRPC while logs and metrics use the common HTTP/protobuf endpoint.

The Spaniel service uses Docker's `unless-stopped` policy. On Docker Desktop
for Windows, enable **Start Docker Desktop when you sign in** in Settings →
General. On Linux with Docker Engine, use the host's Docker service startup
setting. Leave the Spaniel container running when you want the engine to
bring it back after restart. To test a restart of this container and check
health in the same project, run:

```sh
docker compose restart spaniel
docker compose up -d --wait
curl --fail http://127.0.0.1:29461/api/health
```

## Build Spaniel locally

Compose defaults to `ghcr.io/zfogg/spaniel:latest`. Compare the OCI revision
with a clean Spaniel source revision when choosing an image:

```sh
docker pull ghcr.io/zfogg/spaniel:latest
docker image inspect ghcr.io/zfogg/spaniel:latest --format '{{index .Config.Labels "org.opencontainers.image.revision"}}'
```

To build from a reviewed Spaniel source revision when the registry image
lags, create a separate checkout at that revision. From the zdirstat checkout,
run the following in a POSIX shell with `spaniel_src` set to that clean
checkout.

```sh
spaniel_sha=$(git -C "$spaniel_src" rev-parse HEAD)
spaniel_image="spaniel:zdirstat-$spaniel_sha"
docker build \
  --build-arg VERSION=zdirstat-local \
  --build-arg "GIT_SHA=$spaniel_sha" \
  --label org.opencontainers.image.source=https://github.com/zfogg/spaniel \
  --label "org.opencontainers.image.revision=$spaniel_sha" \
  --tag "$spaniel_image" "$spaniel_src"
ZDIRSTAT_SPANIEL_IMAGE="$spaniel_image" docker compose up -d --wait
docker image inspect "$spaniel_image" --format '{{.Id}}'
```

Use the same `ZDIRSTAT_SPANIEL_IMAGE` override for subsequent Compose updates
if the instance should continue using the local build.

## Dashboards and alerts

The files under `.spaniel/dashboards` and `.spaniel/alerts` have stable IDs
and mount read-only. Existing dashboards retain their IDs when you update
the YAML. Spaniel formats SQL in its YAML definitions during loading. Keep
SQL in its canonical format so definitions load from the read-only mounts.
Apply YAML edits via the HTTP API or recreate the service.

```sh
curl --fail -X POST http://127.0.0.1:29461/api/dashboards/reload
curl --fail -X POST http://127.0.0.1:29461/api/alerts/reload
```

Dashboard tables use the active Spaniel session. The measurements tables show
the latest scalar value per series or the mean and sample count of its latest
histogram point. Operation
tables show observed span count, errors, and p95 duration over 30 minutes.
Rules count actual errors, slow operations, or unexpected disconnects
inside finite windows. The stalled-refresh rule requires recent evidence of
queued work and old index data. The revision-lag rule reads recent current
lag from the server. Idle CLI processes have no periodic heartbeat requirement.
The reviewed cleanup dashboard groups execution and refresh by mode and
outcome. The cleanup failure alert counts backend target and refresh failures
in the past five minutes. Cancellation, revalidation refusals, and idle
sessions leave the count at zero.

## Deployment verification

On Windows Docker Desktop, the running container used registry image
`sha256:5584ead83c9f28d84c5313e4680af184ca64d15ac16fdacdb573d719de85395d`
at Spaniel revision `43d485bf019f399130369fd4d363ab10b5ca0eb0`, matching the
clean local Spaniel source at the time of verification. The supplied Dockerfile
also built desktop image
`sha256:8c15124141f60856d2e659ef8e2cb7a3b5a4a5988ff12f3004b056f9da465013`
from that checkout with the same revision label and a binary version of
`zdirstat-local`. Docker Desktop already had logon autostart enabled and
registered. A dedicated container
restart returned HTTP 200, kept the same named data volume, and retained the
alert history. Host boot was outside this verification.

All four dashboards and six enabled alert rules loaded via their read-only
mounts. All eight panel queries ran through the HTTP query-preview endpoint.
A controlled acknowledgement-lag gauge at 150 revisions reached pending
then firing, including with a newer replay-lag gauge at zero. A follow-up
acknowledgement-lag point at zero resolved the alert. A firing event from
the initial alert test survived the container restart.
