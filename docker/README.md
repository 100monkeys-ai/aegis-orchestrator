# AEGIS Docker Infrastructure

This directory contains the **build tooling** (Dockerfiles) for the AEGIS runtime images.

> **Looking for the Docker Compose stack to run AEGIS locally?**
> It has moved to [aegis-examples/deploy/](https://github.com/100monkeys-ai/aegis-examples/tree/main/deploy).
> Clone `aegis-examples` and follow the [Getting Started guide](https://docs.aegis.ai/docs/getting-started).

## Dockerfiles

| File | Purpose |
| --- | --- |
| **Dockerfile.runtime** | Self-contained multi-stage build. Compiles Rust inside Docker using BuildKit layer caching. Slower, but requires no local toolchain — good fallback when a local build environment is unavailable. |
| **Dockerfile.runtime-slim** | Copy-only runtime image. Expects a pre-built `aegis` binary at the build context root. Used by CI and the `scripts/docker-build-local.sh` helper for fast image packaging. |

Both produce `ghcr.io/100monkeys-ai/aegis-runtime`.

| File | Image | Purpose |
| --- | --- | --- |
| **Dockerfile.pgbouncer** | `ghcr.io/100monkeys-ai/aegis-pgbouncer` | PgBouncer built from its release source, with `pgbouncer-entrypoint.sh` reading edoburu/pgbouncer's environment. The deployment's database pod and CI's Test job run it. |
| **Dockerfile.git** | `ghcr.io/100monkeys-ai/aegis-git` | Alpine with git, ssh and the CA certificates: the container a repository binding's git steps run in. |

### No base from Docker Hub

Every image is built on, and every image the core pulls is, under `ghcr.io/100monkeys-ai/`: our own images, or the mirror of a third-party one at `ghcr.io/100monkeys-ai/mirror/<registry-host>/<path>@sha256:<digest>` (`100monkeys-ai/image-mirror`), which holds the upstream digest unchanged and serves it anonymously. Docker Hub rate limits anonymous pulls, and `public.ecr.aws` answers them with 429. `scripts/ci/base-images.sh` (CI's Shell job) refuses any other registry, or a short name, in a Dockerfile, a workflow, a `cli/templates` YAML (the local stack's `docker-compose.yml` included) or a Rust `const` naming an image. An image not yet mirrored is added to the mirror's `images.yaml` first.

### glibc Compatibility

The `Dockerfile.runtime-slim` image is based on Ubuntu 24.04 (glibc 2.39). Any binary copied in **must** be built on a system with glibc <= 2.39 to avoid runtime linker errors. CI enforces this by building on Ubuntu 24.04 runners.

### Other Files

- **CORTEX_SERVICES.md** - Notes on the Cortex embedding and Neo4j services

> **Temporal Worker image** moved to its own repo: [aegis-temporal-worker](https://github.com/100monkeys-ai/aegis-temporal-worker).
> Its Docker image (`ghcr.io/100monkeys-ai/aegis-temporal-worker`) is built and published there via GitHub Actions.

These Dockerfiles are used by CI/CD to build and publish images to the GitHub Container Registry. End-users consume the published images via the compose stack in `aegis-examples`.

## CI/CD

Both platform images are automatically built and pushed to `ghcr.io` via GitHub Actions:

| Image | Repo | Workflow | Triggers |
| --- | --- | --- | --- |
| `ghcr.io/100monkeys-ai/aegis-runtime` | `aegis-orchestrator` | `.github/workflows/docker-publish.yml` | Push to `main` (`:latest`, `:sha-<short>`) Semver tags `*.*.*` |
| `ghcr.io/100monkeys-ai/aegis-temporal-worker` | `aegis-temporal-worker` | `.github/workflows/docker-publish.yml` | Push to `main` (`:latest`, `:sha-<short>`) Semver tags `*.*.*` |

CI now builds the `aegis` binary **natively** on the runner (for better cargo/sccache caching), then packages it via `Dockerfile.runtime-slim`. This separates compilation from image assembly, making builds faster and more cacheable.

### Tagging Strategy

- **`:latest`** — updated on every push to `main`
- **`:sha-abc1234`** — short commit SHA for traceability on `main` pushes
- **`:0.1.0`**, **`:0.1`**, **`:0`** — semver tags when `v0.1.0` git tag is pushed

## Building Images Locally

### Recommended: `scripts/docker-build-local.sh`

The helper script builds the binary and packages the image in one step:

```bash
# Auto-detect: uses native cargo if available, falls back to Docker multi-stage
scripts/docker-build-local.sh

# Force native build (fastest — requires local Rust toolchain)
scripts/docker-build-local.sh native

# Force Docker multi-stage build (no local toolchain needed)
scripts/docker-build-local.sh docker
```

**Modes:**

| Mode | What it does |
| --- | --- |
| `native` | Runs `cargo build --release` locally, then packages via `Dockerfile.runtime-slim`. Fastest option. |
| `docker` | Uses `Dockerfile.runtime` to compile Rust inside Docker. No local toolchain required. |
| `auto` (default) | Uses `native` if `cargo` is on `$PATH`, otherwise falls back to `docker`. |

### Manual builds

The build context is the folder that holds the `aegis-orchestrator` clone, not the clone itself. Run these there:

```bash
# Multi-stage (self-contained, no local toolchain)
docker build -f aegis-orchestrator/docker/Dockerfile.runtime -t aegis-runtime:local .

# Slim (pre-built binary — must exist in this folder as ./aegis)
(cd aegis-orchestrator && cargo build --release --bin aegis --locked)
cp aegis-orchestrator/target/release/aegis .
docker build -f aegis-orchestrator/docker/Dockerfile.runtime-slim -t aegis-runtime:local .
```

`Dockerfile.runtime` copies the manifest of each crate by itself. A new workspace member, or a new crate named by path, is added there too; `tests/ci/image_crates.bats` fails until it is.

To build the Temporal Worker image locally, clone [aegis-temporal-worker](https://github.com/100monkeys-ai/aegis-temporal-worker) and run `docker build -t aegis-temporal-worker:local .` from that repo root.

## Ports

- **5432** - PostgreSQL
- **7233** - Temporal gRPC (primary endpoint)
- **8233** - Temporal Web UI (<http://localhost:8233>)
- **3000** - Temporal Worker HTTP API
- **8088** - AEGIS Runtime orchestrator API
- **50051** - AEGIS Runtime gRPC (for worker activities)

## Environment Variables

### AEGIS Runtime Service

- **AEGIS_DATABASE_URL**: PostgreSQL connection string (required)
- **RUST_LOG**: Log filter, such as `info,aegis_orchestrator=debug`. Unset by default: the level is the configuration's `spec.observability.logging.level`, which a filter here goes before.
- **AEGIS_LOG_FORMAT**: `text` or `json`. Goes before `spec.observability.logging.format`.
- **TEMPORAL_ADDRESS**: Temporal server address (default: `temporal:7233`)
- **TEMPORAL_WORKER_URL**: Temporal worker HTTP API URL (default: `http://temporal-worker:3000`)
- **AEGIS_AGENT_DEFAULT_MEMORY_BYTES**: memory cap, in bytes, for an agent container whose manifest sets none (for example `2147483648` for 2 GiB). A manifest's own `memory` wins. Unset or empty: no default, and such a container has no memory cap. Anything other than a positive integer stops the orchestrator at startup.
- **AEGIS_AGENT_DEFAULT_CPU_MILLIS**: CPU cap, in millicores (`1000` is one core), for an agent container whose manifest sets none. A manifest's own `cpu` wins. Unset or empty: no default, and such a container has no CPU cap. Anything other than a positive integer stops the orchestrator at startup.
- **AEGIS_AGENT_MAX_STDOUT_BYTES**: the most bytes an agent may print to stdout in one try (default `2097152`, 2 MiB). A try that prints more is stopped and fails, and its error says so. Anything other than a positive integer stops the orchestrator at startup.
- **AEGIS_AGENT_KEPT_STDERR_BYTES**: the most bytes kept of what an agent writes to stderr in one try (default `262144`, 256 KiB). A longer one keeps its beginning and its end; a try that writes 256 times as much there is stopped and fails. Anything other than a positive integer stops the orchestrator at startup.

## Development

For development with hot-reload:

- The worker source is mounted from the [aegis-temporal-worker](https://github.com/100monkeys-ai/aegis-temporal-worker) repo (clone it as a sibling directory)
- Changes to TypeScript files will require rebuilding: `docker compose build temporal-worker`

For Rust development:

- Rebuild the runtime: `docker compose build aegis-runtime`

## Health Checks

All services have health checks configured. Check status:

```bash
docker compose ps
```

## Troubleshooting

**Temporal fails to start:**

- Ensure PostgreSQL is healthy first
- Check logs: `docker compose logs temporal`

**Worker can't connect:**

- Verify Temporal is healthy: `docker compose ps temporal`
- Check network connectivity: `docker compose exec temporal-worker ping temporal`

**gRPC connection issues:**

- Ensure aegis-runtime is running: `docker compose ps aegis-runtime`
- Check gRPC port 50051 is accessible from worker

### Docker Socket Permission Issues

**Problem:** Agent execution fails with "Error in the hyper legacy client: client error (Connect)"

**Cause:** Host Docker socket ownership/group can vary across Linux systems.

**Solution:**

The runtime image entrypoint now resolves Docker socket access dynamically:

- Starts container entrypoint as root
- Detects `/var/run/docker.sock` group ID at runtime
- Adds `aegis` user to that detected group
- Drops privileges and execs `aegis-runtime --daemon` as user `aegis`
- Uses `tini` as PID 1 for signal forwarding and process reaping

No manual `DOCKER_GID` export, compose edits, or image rebuild is required.

**Verify:**

```bash
docker compose logs aegis-runtime | tail -n 50
docker compose exec aegis-runtime id
```

**Embedding service unhealthy:**

- Check if the gRPC server is responding: `docker compose logs embedding-service`
- The healthcheck uses the custom `HealthCheck` RPC defined in the service
- May take up to 90 seconds (30s interval × 3 retries) to become healthy on first start

## Testing

Verify the setup using the Testing Guide at `../DEV_TESTING_GUIDE.md`.
