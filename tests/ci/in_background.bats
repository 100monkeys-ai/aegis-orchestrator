#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/in-background.sh: the Test job's services start while the tests
# compile, and a service that did not start still fails the job, with its
# output, before a test runs (zaru ITEM-1893).

# bats waits for its own descriptor 3: `3>&-` keeps it from a script left running.
setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export RUNNER_TEMP="$dir"
  run_it="$BATS_TEST_DIRNAME/../../scripts/ci/in-background.sh"
}

teardown() {
  rm -rf "$dir"
}

@test "start returns before the script ends, and wait returns after" {
  echo "while [ ! -f '$dir/go' ]; do sleep 0.1; done; touch '$dir/ended'" >"$dir/step"
  bash "$run_it" start slow "$dir/step" 3>&-
  [ ! -f "$dir/ended" ]
  touch "$dir/go"
  bash "$run_it" wait slow
  [ -f "$dir/ended" ]
}

@test "a script that failed fails the wait, with its output and its exit code" {
  printf 'echo no such image\nexit 7\n' >"$dir/bad"
  echo 'echo up' >"$dir/good"
  bash "$run_it" start bad "$dir/bad" 3>&-
  bash "$run_it" start good "$dir/good" 3>&-
  run bash "$run_it" wait bad good
  [ "$status" -ne 0 ]
  [[ "$output" == *"no such image"* ]]
  [[ "$output" == *"bad failed with exit code 7"* ]]
  [[ "$output" == *"up"* ]]
}

@test "a script stops at its first failing command, as a step's shell does" {
  printf 'false\necho went on\n' >"$dir/step"
  bash "$run_it" start step "$dir/step" 3>&-
  run bash "$run_it" wait step
  [ "$status" -ne 0 ]
  [[ "$output" != *"went on"* ]]
}

@test "waiting for a name nothing started fails, naming it" {
  run bash "$run_it" wait keycloak
  [ "$status" -ne 0 ]
  [[ "$output" == *"keycloak was never started"* ]]
}

@test "a script that never ends fails the wait at its limit" {
  echo 'sleep 30' >"$dir/step"
  bash "$run_it" start stuck "$dir/step" 3>&-
  run env IN_BACKGROUND_WAIT_SECONDS=1 bash "$run_it" wait stuck
  [ "$status" -ne 0 ]
  [[ "$output" == *"stuck has not ended"* ]]
}
