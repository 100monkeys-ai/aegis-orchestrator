#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/start-podman.sh with a sudo, a systemctl and a podman that only
# say what they were asked, and a cgroup tree under $dir.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export dir
  root="$BATS_TEST_DIRNAME/../.."
  uid="$(id -u)"
  cgroup="$dir/cgroup/user.slice/user-$uid.slice/user@$uid.service"
  mkdir -p "$dir/bin" "$cgroup"
  : >"$dir/log"
  cat >"$dir/bin/sudo" <<'SH'
#!/usr/bin/env bash
exec "$@"
SH
  cat >"$dir/bin/systemctl" <<'SH'
#!/usr/bin/env bash
echo "systemctl $*" >>"$dir/log"
SH
  cat >"$dir/bin/podman" <<'SH'
#!/usr/bin/env bash
echo 'rootless=true version=0'
SH
  chmod +x "$dir/bin/sudo" "$dir/bin/systemctl" "$dir/bin/podman"
  export PATH="$dir/bin:$PATH"
  export DELEGATE_DIR="$dir/user@.service.d" CGROUP_ROOT="$dir/cgroup"
}

teardown() {
  rm -rf "$dir"
}

start() {
  run "$root/scripts/ci/start-podman.sh"
  echo "$output"
}

@test "the user is handed the controllers before Podman's socket starts" {
  echo 'cpuset cpu io memory pids' >"$cgroup/cgroup.controllers"
  start
  [ "$status" -eq 0 ]
  [ "$(cat "$DELEGATE_DIR/delegate.conf")" = "[Service]
Delegate=cpu cpuset io memory pids" ]
  [ "$(cat "$dir/log")" = "systemctl daemon-reload
systemctl stop user@$uid.service
systemctl start user@$uid.service
systemctl --user start podman.socket" ]
}

@test "a user without the cpu controller fails here, and the error names it" {
  echo 'cpuset memory pids' >"$cgroup/cgroup.controllers"
  start
  [ "$status" -ne 0 ]
  [[ "$output" == *"::error::"*"the cgroup controller cpu is not handed to user $uid"* ]]
  [[ "$output" == *"has: cpuset memory pids"* ]]
  ! grep -q 'podman.socket' "$dir/log"
}

@test "a user whose controllers cannot be read fails too" {
  start
  [ "$status" -ne 0 ]
  [[ "$output" == *"has: nothing"* ]]
}

@test "the pipeline starts Podman with it" {
  grep -q '^          aegis-orchestrator/scripts/ci/start-podman.sh$' "$root/.github/workflows/pipeline.yml"
}
