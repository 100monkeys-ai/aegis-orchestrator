#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Run a step beside the steps after it, and wait for it where it is needed:
# a service the tests use starts while they compile (zaru ITEM-1893). Usage:
#
#   scripts/ci/in-background.sh start <name> <script>
#   scripts/ci/in-background.sh wait <name>...
#
# `start` is a workflow step's shell (`shell: bash …/in-background.sh start
# <name> {0}`): it returns at once, and the script runs on as `bash -e` runs
# it. `wait` prints each named script's output once it has ended, and fails if
# one failed, was never started, or has not ended after
# IN_BACKGROUND_WAIT_SECONDS (300).
set -euo pipefail

dir="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/in-background"

start() {
  local name=$1 script=$2
  mkdir -p "$dir"
  rm -f "$dir/$name.status"
  # The runner may remove its own copy once the step has ended.
  cp "$script" "$dir/$name.sh"
  # No descriptor of the step's is kept, or the step would not end.
  # shellcheck disable=SC2016
  nohup bash -c '
    status=0
    bash -e "$1.sh" >"$1.log" 2>&1 || status=$?
    echo "$status" >"$1.status.part"
    mv "$1.status.part" "$1.status"
  ' in-background "$dir/$name" </dev/null >/dev/null 2>&1 &
}

wait_for() {
  local name failed=0 deadline=$((SECONDS + ${IN_BACKGROUND_WAIT_SECONDS:-300}))
  for name in "$@"; do
    if [ ! -f "$dir/$name.sh" ]; then
      echo "::error::$name was never started"
      failed=1
      continue
    fi
    while [ ! -f "$dir/$name.status" ] && [ "$SECONDS" -lt "$deadline" ]; do
      sleep 1
    done
    echo "--- $name"
    cat "$dir/$name.log" 2>/dev/null || true
    if [ ! -f "$dir/$name.status" ]; then
      echo "::error::$name has not ended"
      failed=1
    elif [ "$(cat "$dir/$name.status")" != 0 ]; then
      echo "::error::$name failed with exit code $(cat "$dir/$name.status")"
      failed=1
    fi
  done
  return "$failed"
}

case "${1:-}" in
  start) start "$2" "$3" ;;
  wait) shift && wait_for "$@" ;;
  *)
    echo "usage: in-background.sh start <name> <script> | wait <name>..." >&2
    exit 2
    ;;
esac
