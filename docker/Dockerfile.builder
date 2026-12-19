# Builder image for aegis-orchestrator.
# Ubuntu 22.04 for glibc 2.35 compatibility.
# Cached by docker/build-push-action with GHA cache.

FROM ghcr.io/100monkeys-ai/mirror/public.ecr.aws/docker/library/ubuntu:24.04@sha256:b70dd3c4c01054b2d52f59986b17a9b070612a0a8eee1bc8a8dde885bd120e18 AS builder

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y \
    curl build-essential pkg-config \
    libfuse3-dev protobuf-compiler \
    && rm -rf /var/lib/apt/lists/*

RUN curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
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
