#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Run every test of the workspace, in lines that run side by side. Usage, from
# the workspace's root:
#
#   scripts/ci/run-tests.sh
#
# `cargo test` runs one test binary after another, about 190 of them, and many
# spend their time waiting: for a database, a container or a clock. Here:
#
#   units      every crate's unit tests
#   services   the integration tests that use a database or a container engine
#   rest       the other integration tests
#   docs       the documentation's tests, after `rest`
#
# Within a line cargo still runs one binary after another, so at most two
# binaries use the database at a time: the server takes 100 connections.
# Every line runs to its end when another fails. The run fails if a test
# fails, or if a binary cargo built was not run exactly once.
set -euo pipefail

# What an integration test that belongs to `services` names in its source.
uses_a_service='AEGIS_TEST_(POSTGRES|PGBOUNCER|DOCKER|PODMAN|KEYCLOAK)|AEGIS_SEAWEEDFS|test_db\.rs'

# The lines are told apart by a prefix, and cargo's words are read below.
export CARGO_TERM_COLOR=never
all=(cargo test --workspace --locked --no-fail-fast)

logs="$(mktemp -d)"
trap 'rm -rf "$logs"' EXIT

# Builds what is not built yet, examples too, and names every test binary:
#   Executable tests/goal_store.rs (target/debug/deps/goal_store-0123456789abcdef)
"${all[@]}" --no-run 2>&1 | tee "$logs/built"

services=()
rest=()
declare -A placed=()
while read -r source; do
  name="${source##*/}"
  name="${name%.rs}"
  if [ "$name" = main ]; then
    name="${source%/main.rs}"
    name="${name##*/}"
  fi
  # `--test <name>` runs that name in every crate that has it.
  [ -z "${placed[$name]:-}" ] || continue
  placed[$name]=1
  if grep -qsE "$uses_a_service" ./*/"$source" ./*/*/"$source"; then
    services+=(--test "$name")
  else
    rest+=(--test "$name")
  fi
done < <(sed -nE 's/^ *Executable (tests\/[^ ]+) \(.*/\1/p' "$logs/built")

run_line() {
  local line="$1" began="$SECONDS" code=0
  shift
  "$@" 2>&1 | tee "$logs/$line.log" | sed -u "s/^/$line | /" || code=$?
  echo "$code $((SECONDS - began))" >"$logs/$line.end"
}

lines=(units docs)
run_line units "${all[@]}" --lib --bins &
if [ "${#services[@]}" -gt 0 ]; then
  lines+=(services)
  run_line services "${all[@]}" "${services[@]}" &
fi
if [ "${#rest[@]}" -gt 0 ]; then
  lines+=(rest)
fi
{
  if [ "${#rest[@]}" -gt 0 ]; then
    run_line rest "${all[@]}" "${rest[@]}"
  fi
  run_line docs "${all[@]}" --doc
} &
wait

failed=0
echo
for line in "${lines[@]}"; do
  code=1 took='?'
  if [ -f "$logs/$line.end" ]; then
    read -r code took <"$logs/$line.end"
  fi
  echo "$line: exit $code after $took s"
  if [ "$code" -ne 0 ]; then
    failed=1
    grep -E '^test .* FAILED$|^test result: FAILED|^error' "$logs/$line.log" | sed "s/^/  $line | /" || true
  fi
done

sed -nE 's/^ *Executable (.* \(.*\))$/\1/p' "$logs/built" | sort >"$logs/want"
for line in "${lines[@]}"; do
  sed -nE 's/^ *Running (.* \(.*-[0-9a-f]{16}\))$/\1/p' "$logs/$line.log"
done | sort >"$logs/ran"
if [ ! -s "$logs/want" ]; then
  echo "::error::cargo named no test binary"
  failed=1
elif ! diff "$logs/want" "$logs/ran"; then
  echo "::error::not every test binary ran exactly once (<: built, >: run)"
  failed=1
fi
exit "$failed"
