#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# An image build downloads a tool to a file, checks it against a pinned
# sha256 and only then runs it, as the grpc_health_probe and pgbouncer
# downloads do.

ROOT="$BATS_TEST_DIRNAME/../.."

@test "no Dockerfile pipes a curl or wget download into a shell" {
    run grep -nE '(curl|wget)[^|#]*\|[[:space:]]*(sudo[[:space:]]+)?(ba|z|da)?sh\b' "$ROOT"/docker/Dockerfile*
    echo "$output"
    [ "$status" -eq 1 ]
}
