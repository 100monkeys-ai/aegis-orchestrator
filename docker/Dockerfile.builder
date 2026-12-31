# Builder image for aegis-orchestrator.
# Ubuntu 22.04 for glibc 2.35 compatibility.
# Cached by docker/build-push-action with GHA cache.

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

# Download all crates (cached if Cargo.lock is unchanged)
RUN cd aegis-orchestrator && cargo fetch --locked

# Now copy the full source tree
COPY aegis-orchestrator ./aegis-orchestrator

# Build for real
RUN cd aegis-orchestrator && cargo build --release --bin aegis --locked

# Output: /build/aegis-orchestrator/target/release/aegis
