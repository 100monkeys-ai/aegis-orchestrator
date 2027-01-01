#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# The step "Build the tests" of pipeline.yml. Its runner was lost twice while
# it compiled, each time without a compiler error (runs 51880481155 and
# 53196448848). It compiles one crate at a time, and says while it runs how
# much memory is left, so that a third loss shows whether memory was the cause.

setup() {
  pipeline="$BATS_TEST_DIRNAME/../../.github/workflows/pipeline.yml"
  step="$(awk '
    /^      - name: / { inside = ($0 == "      - name: Build the tests") }
    inside
  ' "$pipeline")"
  # What stands under the step's `run: |`.
  script="$(awk 'on { sub(/^          /, ""); print } /^        run: \|$/ { on = 1 }' <<<"$step")"
}

@test "the tests are compiled one crate at a time" {
  echo "$step"
  grep -q "^          CARGO_BUILD_JOBS: '1'\$" <<<"$step"
}

@test "the build says how much memory is left, and ends as the compiler did" {
  [ -n "$script" ]
  work="$(mktemp -d)"
  mkdir -p "$work/scripts/ci"
  printf '%s\n' '#!/usr/bin/env bash' 'sleep 1' 'exit 7' >"$work/scripts/ci/say-why.sh"
  chmod +x "$work/scripts/ci/say-why.sh"
  cd "$work"
  run bash -e -c "$script"
  cd /
  rm -rf "$work"
  echo "$output"
  [ "$status" -eq 7 ]
  grep -qE '^memory left: [0-9]+ MiB of [0-9]+, swap left: [0-9]+ MiB$' <<<"$output"
}
