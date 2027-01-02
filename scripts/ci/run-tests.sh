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
#
# A test binary tells what its failed tests said, and its result, at its end.
# One that is cut off (a stack that overflows, a signal) takes that with it,
# and every test it had not come to. What is lost is then run again, one test
# at a time, to name the test it ends in, and once more without that one,
# until the rest tell their result. That only says why: the run stays failed.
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

# Each binary of the log $1 that failed and told no result: its package and
# its file.
cut_off() {
  awk '
    /^ *Running .* \(.*\)$/ {
      program = $0
      sub(/^.* \(/, "", program)
      sub(/\)$/, "", program)
      told = 0
    }
    /^test result: / { told = 1 }
    /^error: test failed, to rerun pass `-p / && !told {
      package = $0
      sub(/^[^`]*`-p /, "", package)
      sub(/[ `].*$/, "", package)
      print package, program
    }' "$1"
}

# The tests of the binary $2 that the log $1 says went well or were left out.
went_well() {
  awk -v program="$2" '
    /^ *Running / { here = index($0, "(" program ")") > 0 }
    here && /^test .* \.\.\. (ok|ignored)/ { print $2 }' "$1"
}

# Run the binary $2 of the package in the directory $1, as cargo does.
run_binary() {
  local directory="$1" program="$2"
  shift 2
  [[ "$program" == /* ]] || program="$PWD/$program"
  (cd "$directory" && CARGO_MANIFEST_DIR="$PWD" exec timeout 1800 "$program" "$@")
}

# What the binary $3 of the package $2 lost when it was cut off in the line $1.
run_again() {
  local line="$1" package="$2" program="$3" directory code how last
  local names=()
  directory="$(grep -lsx "name = \"$package\"" Cargo.toml ./*/Cargo.toml ./*/*/Cargo.toml | sed -n 1p)"
  if [ -z "$directory" ]; then
    echo "$line | no Cargo.toml names the package $package"
    return 0
  fi
  directory="$(dirname "$directory")"
  went_well "$logs/$line.log" "$program" | sort -u >"$logs/past"
  run_binary "$directory" "$program" --list | sed -n 's/: test$//p' | sort -u >"$logs/all"
  # Each round leaves out the test the one before ended in.
  for _ in {1..20}; do
    mapfile -t names < <(comm -23 "$logs/all" "$logs/past")
    [ "${#names[@]}" -gt 0 ] || return 0
    code=0
    {
      echo "     Running ${#names[@]} tests again, one at a time ($program)"
      run_binary "$directory" "$program" --test-threads=1 --exact "${names[@]}" 2>&1
    } | tee "$logs/round" | sed -u "s/^/$line | /" || code=$?
    echo
    cat "$logs/round" >>"$logs/$line.again"
    echo >>"$logs/$line.again"
    if grep -q '^test result: ' "$logs/round"; then
      return 0
    fi
    how="with exit code $code"
    if [ "$code" -eq 124 ]; then
      how="after 1800 s"
    elif [ "$code" -gt 128 ]; then
      how="by signal $(kill -l $((code - 128)))"
    fi
    last="$(awk '/^test [^ ]+ .*\.\.\./ { name = $2 } END { print name }' "$logs/round")"
    echo "cut off in ${last:-no test} $how" | tee -a "$logs/$line.again" | sed "s/^/$line | /"
    [ -n "$last" ] || return 0
    {
      cat "$logs/past"
      went_well "$logs/round" "$program"
      echo "$last"
    } | sort -u >"$logs/next"
    mv "$logs/next" "$logs/past"
  done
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

for line in "${lines[@]}"; do
  : >"$logs/$line.again"
  cut_off "$logs/$line.log" >"$logs/cut_off"
  while read -r package program <&3; do
    run_again "$line" "$package" "$program" || echo "$line | $program could not be run again"
  done 3<"$logs/cut_off"
done

# What a failed line says of itself: its failed tests, where each panicked, and
# how a binary ended that was cut off.
says='^test .* FAILED$|^test result: FAILED|^error|^cut off in '
says+='|^thread .* (panicked at |has overflowed its stack)'
says+='|^ *process didn.t exit successfully: '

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
    cat "$logs/$line.log" "$logs/$line.again" | grep -aE "$says" | sed "s/^/  $line | /" || true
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
