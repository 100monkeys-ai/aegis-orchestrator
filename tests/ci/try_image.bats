#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/try-image.sh with a podman that only says what it was asked: the
# user is $uid_there, and the checks end with $checks_end.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export dir
  root="$BATS_TEST_DIRNAME/../.."
  mkdir -p "$dir/bin"
  : >"$dir/log"
  cat >"$dir/bin/podman" <<'SH'
#!/usr/bin/env bash
echo "podman $*" >>"$dir/log"
if [[ "$*" == *" id -u" ]]; then
  echo "$uid_there"
  exit 0
fi
echo 'one check: median 9.0 ms'
exit "$checks_end"
SH
  chmod +x "$dir/bin/podman"
  export PATH="$dir/bin:$PATH"
  export uid_there=10000 checks_end=0
}

teardown() {
  rm -rf "$dir"
}

try() {
  run "$root/scripts/ci/try-image.sh" ghcr.io/100monkeys-ai/aegis-runtime:latest
  echo "$output"
}

@test "an image whose checks work passes, and says how long one took" {
  try
  [ "$status" -eq 0 ]
  [[ "$output" == *"one check: median 9.0 ms"* ]]
  grep -q 'aegis-runtime:latest /usr/local/bin/aegis-runtime schema-check-try$' "$dir/log"
  # The image just built, never one of the registry.
  [ "$(grep -c -- '--pull=never' "$dir/log")" -eq "$(wc -l <"$dir/log")" ]
}

@test "an image whose checks do not work fails" {
  export checks_end=1
  try
  [ "$status" -ne 0 ]
  [[ "$output" == *"::error::"* ]]
}

@test "an image that starts the runtime as another user fails" {
  export uid_there=0
  try
  [ "$status" -ne 0 ]
  [[ "$output" == *"::error::"*"user 0"* ]]
}

@test "the pipeline tries the image after it is built and before anything is pushed" {
  file="$root/.github/workflows/pipeline.yml"
  built="$(grep -n -- '- name: Build runtime image' "$file" | cut -d: -f1)"
  tried="$(grep -n 'scripts/ci/try-image.sh' "$file" | cut -d: -f1)"
  pushed="$(grep -n 'podman push' "$file" | head -1 | cut -d: -f1)"
  [ "$built" -lt "$tried" ]
  [ "$tried" -lt "$pushed" ]
}
