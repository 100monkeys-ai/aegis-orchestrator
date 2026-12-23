#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# docker/runtime-entrypoint.sh gives each platform service's volume, a folder
# of /app/platform, to aegis, who writes the service's certificate there
# (AEGIS ADR-171 U3). A volume the worker's container mounted first belongs to
# root: the runtime could not write to it, and the worker, finding no
# certificate, never stayed up (zaru ITEM-1866).
#
# The entrypoint runs whole, with /app/platform moved to a scratch folder and
# the commands that need root replaced by ones that record their calls.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  docker="$BATS_TEST_DIRNAME/../../docker"
  platform="$dir/platform"
  volume="$platform/temporal-worker"
  export CALLS="$dir/calls"
  : >"$CALLS"
  mkdir -p "$dir/bin" "$volume"
  sed "s|/app/platform|$platform|g" "$docker/runtime-entrypoint.sh" >"$dir/entrypoint.sh"
  # aegis is AEGIS_UID:AEGIS_GID, and the entrypoint runs as RUN_UID.
  export AEGIS_UID=54321 AEGIS_GID=54321 RUN_UID=0
  cat >"$dir/bin/id" <<'SH'
#!/bin/sh
case "$*" in
  "-u aegis") echo "$AEGIS_UID" ;;
  "-g aegis") echo "$AEGIS_GID" ;;
  -u) echo "$RUN_UID" ;;
  *) exit 1 ;;
esac
SH
  cat >"$dir/bin/chown" <<'SH'
#!/bin/sh
echo "chown $*" >>"$CALLS"
case "$*" in *temporal-worker*) exit "${CHOWN_STATUS:-0}" ;; esac
SH
  # Asked to run `true`, it answers whether the container has the right.
  cat >"$dir/bin/setpriv" <<'SH'
#!/bin/sh
case "$*" in *" true") exit "${SETPRIV_STATUS:-0}" ;; esac
echo "$HOME $USER $LOGNAME $SHELL: setpriv $*" >>"$CALLS"
SH
  for name in getent groupadd usermod; do
    printf '#!/bin/sh\nexit 0\n' >"$dir/bin/$name"
  done
  chmod +x "$dir"/bin/*
  export PATH="$dir/bin:$PATH"
}

teardown() {
  rm -rf "$dir"
}

# The recorded owner changes under the scratch platform folder.
platform_chowns() {
  grep "^chown .*$dir" "$CALLS" || true
}

@test "a volume of another owner is given to aegis before the runtime starts" {
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [ "$(platform_chowns)" = "chown -h 54321:54321 $volume" ]
  [[ "$(tail -n 1 "$CALLS")" == *" setpriv "* ]]
  [[ "$output" == *"$volume"*"now belongs to aegis"* ]]
}

@test "a volume that is aegis's already is left as it is" {
  AEGIS_UID="$(stat -c %u "$volume")"
  AEGIS_GID="$(stat -c %g "$volume")"
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [ -z "$(platform_chowns)" ]
  [[ "$output" != *"$volume"* ]]
}

@test "no link is followed, in the platform folder or in its place" {
  mkdir "$dir/outside" "$dir/outside/inner"
  ln -s "$dir/outside" "$platform/linked"
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [ "$(platform_chowns)" = "chown -h 54321:54321 $volume" ]

  : >"$CALLS"
  rm -r "$platform"
  ln -s "$dir/outside" "$platform"
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [ -z "$(platform_chowns)" ]
  [[ "$output" == *"is a link"* ]]
}

@test "started without root, it names the volume it cannot give" {
  RUN_UID=1000
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [ -z "$(platform_chowns)" ]
  [[ "$output" == *"not started as root"*"$volume"* ]]
}

@test "an owner that cannot be changed is named, and the runtime still starts" {
  export CHOWN_STATUS=1
  run sh "$dir/entrypoint.sh"
  [ "$status" -eq 0 ]
  [[ "$output" == *"could not give $volume"* ]]
  [[ "$(tail -n 1 "$CALLS")" == *" setpriv "* ]]
}

# The runtime listens on 53 and on the ports a run's network rules name, in
# its container's own network, where ports below 1024 are root's.
@test "the runtime is aegis, with the right to listen below 1024 and no other" {
  run sh "$dir/entrypoint.sh" /usr/local/bin/aegis-runtime --daemon
  [ "$status" -eq 0 ]
  [ "$(tail -n 1 "$CALLS")" = "/home/aegis aegis aegis /bin/sh: setpriv --reuid=aegis --regid=aegis --init-groups --inh-caps=-all,+net_bind_service --ambient-caps=-all,+net_bind_service -- /usr/local/bin/aegis-runtime --daemon" ]
  [[ "$output" != *"NET_BIND_SERVICE"* ]]
}

@test "in a container without that right the runtime still starts, with none, and says so" {
  export SETPRIV_STATUS=1
  run sh "$dir/entrypoint.sh" /usr/local/bin/aegis-runtime --daemon
  [ "$status" -eq 0 ]
  [ "$(tail -n 1 "$CALLS")" = "/home/aegis aegis aegis /bin/sh: setpriv --reuid=aegis --regid=aegis --init-groups --inh-caps=-all --ambient-caps=-all -- /usr/local/bin/aegis-runtime --daemon" ]
  [[ "$output" == *"this container has no NET_BIND_SERVICE"* ]]
}

@test "every runtime image has the worker's volume folder, made before /app is given to aegis" {
  for file in Dockerfile Dockerfile.runtime Dockerfile.runtime-slim; do
    made="$(grep -n 'mkdir -p .*/app/platform/temporal-worker' "$docker/$file" | cut -d: -f1)"
    given="$(grep -n 'chown -R aegis:aegis /app ' "$docker/$file" | cut -d: -f1)"
    [ -n "$made" ]
    [ -n "$given" ]
    [ "$made" -lt "$given" ]
  done
}
