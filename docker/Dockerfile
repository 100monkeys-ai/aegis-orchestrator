# Unified multi-stage Dockerfile for aegis-orchestrator.
# Stage 1: Build the release binary in Ubuntu 22.04 (glibc 2.35).
# Stage 2: Slim runtime image with only the binary + runtime deps.

# ---------------------------------------------------------------------------
# Stage 1 — Builder
# ---------------------------------------------------------------------------
FROM ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18 AS builder

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y \
    curl build-essential pkg-config \
    libfuse3-dev protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

# rustup-init at a pinned version, checked against the sha256 published
# beside it (static.rust-lang.org/rustup/archive/<version>/<target>/
# rustup-init.sha256) before it runs. It installs no toolchain:
# rust-toolchain.toml names the compiler below.
ARG RUSTUP_VERSION=1.29.4
RUN set -eu; \
    case "$(dpkg --print-architecture)" in \
        amd64) target=x86_64-unknown-linux-gnu; sha=dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13 ;; \
        arm64) target=aarch64-unknown-linux-gnu; sha=62688ed6e38d7331725d3d7d6029811188350be85d74f07f6edf22929a8a9125 ;; \
        *) echo "no pinned rustup-init for $(dpkg --print-architecture)" >&2; exit 1 ;; \
    esac; \
    curl --proto "=https" --tlsv1.2 -sSfo /tmp/rustup-init \
        "https://static.rust-lang.org/rustup/archive/${RUSTUP_VERSION}/${target}/rustup-init"; \
    echo "${sha}  /tmp/rustup-init" | sha256sum -c -; \
    chmod +x /tmp/rustup-init; \
    /tmp/rustup-init -y --default-toolchain none; \
    rm -f /tmp/rustup-init
ENV PATH="/root/.cargo/bin:${PATH}"

WORKDIR /build

# The compiler is the one rust-toolchain.toml pins, the same one CI tests with
# and builds the published image with. rustup installs it from the file.
COPY aegis-orchestrator/rust-toolchain.toml ./aegis-orchestrator/
RUN cd aegis-orchestrator && rustup toolchain install && rustc --version

# Copy manifests first for dependency caching
COPY aegis-orchestrator/Cargo.toml aegis-orchestrator/Cargo.lock ./aegis-orchestrator/
COPY aegis-orchestrator/cli/Cargo.toml ./aegis-orchestrator/cli/
COPY aegis-orchestrator/orchestrator/core/Cargo.toml ./aegis-orchestrator/orchestrator/core/
COPY aegis-orchestrator/orchestrator/swarm/Cargo.toml ./aegis-orchestrator/orchestrator/swarm/
COPY aegis-orchestrator/sdks/Cargo.toml ./aegis-orchestrator/sdks/
COPY aegis-orchestrator/vendor/aegis-proto ./aegis-orchestrator/vendor/aegis-proto

# Create stub source files so cargo can resolve the workspace manifests.
# These are throwaway — the real source is copied after cargo fetch.
RUN mkdir -p aegis-orchestrator/cli/src && echo "fn main() {}" > aegis-orchestrator/cli/src/main.rs \
    && mkdir -p aegis-orchestrator/orchestrator/core/src && touch aegis-orchestrator/orchestrator/core/src/lib.rs \
    && mkdir -p aegis-orchestrator/orchestrator/swarm/src && touch aegis-orchestrator/orchestrator/swarm/src/lib.rs \
    && mkdir -p aegis-orchestrator/sdks/src && touch aegis-orchestrator/sdks/src/lib.rs

# Download all crates (cached if Cargo.lock is unchanged)
RUN cd aegis-orchestrator && cargo fetch --locked

# Now copy the full source tree
COPY aegis-orchestrator ./aegis-orchestrator

# Build for real
RUN cd aegis-orchestrator && cargo build --release --bin aegis --locked

# ---------------------------------------------------------------------------
# Stage 2 — Runtime
# ---------------------------------------------------------------------------
FROM ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18 AS runtime

# Install runtime dependencies (rustls -- no libssl needed)
RUN apt-get update && apt-get install -y \
    ca-certificates \
    libfuse3-3 \
    fuse3 \
    curl \
    tini \
    && rm -rf /var/lib/apt/lists/* \
    && echo "user_allow_other" >> /etc/fuse.conf

# Install grpc_health_probe for Kubernetes/Podman exec gRPC health probes
# (replaces the tcpSocket fallback in pod-relay-coordinator.yaml — ADR-117).
# Pinned version; multi-arch (amd64/arm64) via runtime uname -m detection.
ARG GRPC_HEALTH_PROBE_VERSION=v0.4.24
# The probe's own checksums.txt for that version, per architecture. Change
# them with the version: the build stops when the download differs.
ARG GRPC_HEALTH_PROBE_SHA256_AMD64=7e564681110ee4563637457b91e42f62f96b79618a835bb05ae2305acdcc3db0
ARG GRPC_HEALTH_PROBE_SHA256_ARM64=3759148e22a494149a4abae269adee0d20c428b966683426e2319f9047da521d
RUN ARCH="$(uname -m)" \
    && case "$ARCH" in \
        x86_64) ARCH=amd64; PROBE_SHA256="${GRPC_HEALTH_PROBE_SHA256_AMD64}" ;; \
        aarch64) ARCH=arm64; PROBE_SHA256="${GRPC_HEALTH_PROBE_SHA256_ARM64}" ;; \
        *) echo "unsupported arch: $ARCH" >&2; exit 1 ;; \
    esac \
    && curl -fsSL -o /usr/local/bin/grpc_health_probe \
        "https://github.com/grpc-ecosystem/grpc-health-probe/releases/download/${GRPC_HEALTH_PROBE_VERSION}/grpc_health_probe-linux-${ARCH}" \
    && echo "${PROBE_SHA256}  /usr/local/bin/grpc_health_probe" | sha256sum -c - \
    && chmod +x /usr/local/bin/grpc_health_probe

WORKDIR /app

# Copy the release binary from the builder stage
COPY --from=builder /build/aegis-orchestrator/target/release/aegis /usr/local/bin/aegis-runtime
COPY aegis-orchestrator/docker/runtime-entrypoint.sh /usr/local/bin/runtime-entrypoint.sh

# Copy bootstrap script for mounting into agent containers
COPY aegis-orchestrator/assets ./assets

# Expose gRPC ports
EXPOSE 8088 50051

# Run as non-root user with container runtime socket access
# Create container-runtime group (use build arg for custom GID) and add aegis user to it
# Default 989 matches the docker/podman group GID on many Linux distros; override at build time
# (CONTAINER_RUNTIME_GID=<host-gid>) so the container's group aligns with the host's.
ARG CONTAINER_RUNTIME_GID=989
# /app/data and /app/platform/temporal-worker are where the compose stack's
# named volumes mount; an empty volume takes its owner from the image's
# directory, so the runtime (uid 10000) can write the platform CA key and
# each platform service's certificate there.
RUN groupadd -g ${CONTAINER_RUNTIME_GID} container-runtime || true && \
    useradd -m -u 10000 -G container-runtime aegis && \
    mkdir -p /app/data /app/platform/temporal-worker && \
    chown -R aegis:aegis /app && \
    chmod +x /usr/local/bin/runtime-entrypoint.sh

# Use tini for proper signal forwarding/reaping and run startup glue from
# entrypoint, then exec runtime as unprivileged user in foreground.
ENTRYPOINT ["tini", "--", "/usr/local/bin/runtime-entrypoint.sh"]
CMD ["/usr/local/bin/aegis-runtime", "--daemon"]
