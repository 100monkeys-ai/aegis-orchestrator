#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# scripts/ci/base-images.sh: no image is built on a base pulled from Docker
# Hub, whose anonymous pulls are rate limited (2026-12-16: the runtime
# image's `FROM ubuntu:24.04` was refused twice and main was not deployed).

GUARD="$BATS_TEST_DIRNAME/../../scripts/ci/base-images.sh"

setup() {
    DIR="$(mktemp -d)"
}

teardown() {
    rm -rf "$DIR"
}

dockerfile() {
    printf '%s\n' "$@" >"$DIR/Dockerfile"
}

@test "a short name is refused, naming the file and line" {
    dockerfile "# base" "FROM ubuntu:24.04"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 1 ]
    [[ "$output" == *"file=$DIR/Dockerfile,line=2::FROM ubuntu:24.04"* ]]
}

@test "docker.io named in full is refused" {
    dockerfile "FROM docker.io/library/debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 1 ]
}

@test "a user image on Docker Hub is refused" {
    dockerfile "FROM someone/tool:1.0"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 1 ]
}

@test "a base ARG defaulting to docker.io is refused" {
    dockerfile "ARG PYTHON_IMAGE=docker.io/library/python:3.11-slim" "FROM \${PYTHON_IMAGE}"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 1 ]
    [[ "$output" == *"ARG PYTHON_IMAGE"* ]]
}

@test "a FROM naming an undeclared ARG is refused" {
    dockerfile "FROM \${BASE_IMAGE}"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 1 ]
}

@test "ECR public, a later stage, scratch, --platform and a declared ARG pass" {
    dockerfile \
        "ARG BASE_IMAGE=public.ecr.aws/docker/library/debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e" \
        "FROM --platform=linux/amd64 public.ecr.aws/docker/library/rust:1.98.1 AS builder" \
        "FROM \${BASE_IMAGE} AS runtime" \
        "FROM builder" \
        "FROM scratch" \
        "FROM ghcr.io/100monkeys-ai/aegis-runtime:latest"
    run bash "$GUARD" "$DIR/Dockerfile"
    [ "$status" -eq 0 ]
    [ -z "$output" ]
}

@test "with no arguments every Dockerfile under the directory is checked" {
    mkdir -p "$DIR/docker" "$DIR/target"
    echo "FROM ubuntu:24.04" >"$DIR/docker/Dockerfile.runtime"
    echo "FROM ubuntu:24.04" >"$DIR/target/Dockerfile"
    run bash -c "cd '$DIR' && bash '$GUARD'"
    [ "$status" -eq 1 ]
    [[ "$output" == *"docker/Dockerfile.runtime"* ]]
    [[ "$output" != *"target/Dockerfile"* ]]
}

@test "a workflow's service image on docker.io is refused, naming the line" {
    printf '%s\n' "jobs:" "  test:" "    services:" "      postgres:" \
        "        image: postgres:15-alpine@sha256:f7d23353e1b15400d22ebe31189f4d314b87a4c129cc400c8c2d8d4ca127bf81" >"$DIR/ci.yml"
    run bash "$GUARD" "$DIR/ci.yml"
    [ "$status" -eq 1 ]
    [[ "$output" == *"file=$DIR/ci.yml,line=5::image: postgres:15-alpine"* ]]
}

@test "a workflow's qualified image, or one from an expression, passes" {
    printf '%s\n' "jobs:" "  test:" "    container:" \
        "      image: \"public.ecr.aws/docker/library/postgres:16@sha256:a58e0deb74f7f4e9241cabc21dc18b9ba9d1e6d311fe099edbfd52fc8692c811\"" \
        "    services:" "      x:" "        image: \${{ matrix.image }}" >"$DIR/ci.yaml"
    run bash "$GUARD" "$DIR/ci.yaml"
    [ "$status" -eq 0 ]
    [ -z "$output" ]
}

@test "with no arguments the workflows are checked too" {
    mkdir -p "$DIR/.github/workflows"
    printf '%s\n' "      postgres:" "        image: postgres:16" >"$DIR/.github/workflows/ci.yml"
    run bash -c "cd '$DIR' && bash '$GUARD'"
    [ "$status" -eq 1 ]
    [[ "$output" == *".github/workflows/ci.yml,line=2"* ]]
}
