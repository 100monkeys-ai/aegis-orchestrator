#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# scripts/ci/deploy-gate.sh: a deploy job deploys only main's head. Deploy
# jobs share one concurrency group that queues without order, so a run of
# an older commit can reach it after a newer commit's run and overwrite the
# newer deploy (2026-12-10: 96ccafd4 deployed at 20:41, then 65276959 and
# 596e820b over it). An older commit never overwrites a newer one.

GATE="$BATS_TEST_DIRNAME/../../scripts/ci/deploy-gate.sh"

setup() {
    GITHUB_OUTPUT="$(mktemp)"
    export GITHUB_OUTPUT
}

teardown() {
    rm -f "$GITHUB_OUTPUT"
}

@test "the head of main deploys" {
    run env SOURCE_SHA=96ccafd4bdb341d585f2ee0a273402981108d431 \
        HEAD_SHA=96ccafd4bdb341d585f2ee0a273402981108d431 bash "$GATE"
    [ "$status" -eq 0 ]
    grep -qx "deploy=true" "$GITHUB_OUTPUT"
}

@test "a commit main has moved past is skipped, with a notice naming both" {
    run env SOURCE_SHA=596e820b3e2a9a554e988c767e4ae4b70c17fc5b \
        HEAD_SHA=96ccafd4bdb341d585f2ee0a273402981108d431 bash "$GATE"
    [ "$status" -eq 0 ]
    grep -qx "deploy=false" "$GITHUB_OUTPUT"
    [[ "$output" == *"::notice"* ]]
    [[ "$output" == *"596e820b3e2a9a554e988c767e4ae4b70c17fc5b"* ]]
    [[ "$output" == *"96ccafd4bdb341d585f2ee0a273402981108d431"* ]]
}

@test "an unknown head is refused, never deployed" {
    run env SOURCE_SHA=96ccafd4bdb341d585f2ee0a273402981108d431 HEAD_SHA= bash "$GATE"
    [ "$status" -ne 0 ]
    ! grep -q "deploy=true" "$GITHUB_OUTPUT"
}

@test "a malformed sha is refused" {
    run env SOURCE_SHA=main HEAD_SHA=main bash "$GATE"
    [ "$status" -ne 0 ]
    ! grep -q "deploy=true" "$GITHUB_OUTPUT"
}
