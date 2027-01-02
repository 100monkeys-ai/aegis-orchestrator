#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/run-tests.sh with a cargo that builds and runs nothing: it names
# four test binaries and records what it is asked to run.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  root="$BATS_TEST_DIRNAME/../.."
  export dir
  mkdir -p "$dir/bin" "$dir/at" "$dir/ws/cli/tests" "$dir/ws/orchestrator/core/tests"
  echo 'const URL: &str = "AEGIS_TEST_POSTGRES_URL";' >"$dir/ws/cli/tests/store.rs"
  echo '#[path = "../src/infrastructure/repositories/test_db.rs"]' \
    >"$dir/ws/orchestrator/core/tests/contract.rs"
  echo '// no service' >"$dir/ws/orchestrator/core/tests/plain.rs"
  cat >"$dir/built" <<'TXT'
  Executable unittests src/lib.rs (target/debug/deps/core-0000000000000001)
  Executable tests/store.rs (target/debug/deps/store-0000000000000002)
  Executable tests/contract.rs (target/debug/deps/contract-0000000000000003)
  Executable tests/plain.rs (target/debug/deps/plain-0000000000000004)
TXT
  cat >"$dir/bin/cargo" <<'SH'
#!/usr/bin/env bash
echo "$*" >>"$dir/calls"
running() { [ "$1" = "${LEFT_OUT:-}" ] || sed -n "s|^ *Executable \(.*$1.*\)|     Running \1|p" "$dir/built" >&2; }
case "$*" in
  *--no-run*) cat "$dir/built" >&2; exit 0 ;;
  *--lib*)
    touch "$dir/at/units"
    running unittests
    [ -z "${CUT_OFF:-}" ] || { cat "$dir/cut_off"; exit 101; }
    ;;
  *--doc*) echo '   Doc-tests core' >&2; exit 0 ;;
  *) touch "$dir/at/${*: -1}" ;;
esac
if [ -n "${TOGETHER:-}" ]; then
  # Ends well only once all three lines have started.
  for _ in $(seq 1 100); do
    [ "$(ls "$dir/at" | wc -l)" -ge 3 ] && break
    sleep 0.1
  done
  [ "$(ls "$dir/at" | wc -l)" -ge 3 ] || exit 1
fi
code=0
while [ "$#" -gt 0 ]; do
  if [ "$1" = --test ]; then
    running "tests/$2"
    [ "$2" = "${FAILS:-}" ] && { echo "test $2::it ... FAILED"; code=101; }
    shift
  fi
  shift
done
exit "$code"
SH
  chmod +x "$dir/bin/cargo"
  export PATH="$dir/bin:$PATH"
  cd "$dir/ws" || return 1
}

teardown() {
  rm -rf "$dir"
}

@test "every binary runs once: units, those that use a service, the rest, the docs" {
  run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -eq 0 ]
  [ "$(wc -l <"$dir/calls")" -eq 5 ]
  grep -qx 'test --workspace --locked --no-fail-fast --lib --bins' "$dir/calls"
  grep -qx 'test --workspace --locked --no-fail-fast --test store --test contract' "$dir/calls"
  grep -qx 'test --workspace --locked --no-fail-fast --test plain' "$dir/calls"
  grep -qx 'test --workspace --locked --no-fail-fast --doc' "$dir/calls"
}

@test "the three lines run side by side" {
  TOGETHER=1 run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -eq 0 ]
}

@test "a failed test fails the run, is named at the end, and stops no other line" {
  FAILS=store run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -ne 0 ]
  [[ "$output" == *"services: exit 101"* ]]
  [[ "$output" == *"  services | test store::it ... FAILED"* ]]
  [[ "$output" == *"rest: exit 0"* ]]
  [[ "$output" == *"docs: exit 0"* ]]
}

# The unit tests' program: it dies in `c::overflows`, and tells what a failed
# test said only at its end, as a real one does.
a_program_that_is_cut_off() {
  mkdir -p "$dir/ws/target/debug/deps"
  printf '[package]\nname = "core"\n' >"$dir/ws/orchestrator/core/Cargo.toml"
  cat >"$dir/cut_off" <<'TXT'

running 4 tests
test a::ends ... ok
test b::fails ... FAILED

thread 'c::overflows' (7) has overflowed its stack
fatal runtime error: stack overflow, aborting
error: test failed, to rerun pass `-p core --lib`

Caused by:
  process didn't exit successfully: `/ws/target/debug/deps/core-0000000000000001` (signal: 6, SIGABRT: process abort signal)
TXT
  cat >"$dir/ws/target/debug/deps/core-0000000000000001" <<'SH'
#!/usr/bin/env bash
echo "${PWD##*/} $*" >>"$dir/again"
if [ "$1" = --list ]; then
  printf '%s: test\n' a::ends b::fails c::overflows d::later
  exit 0
fi
shift 2
for name in "$@"; do
  printf 'test %s ... ' "$name"
  case "$name" in
    c::*)
      printf "\nthread '%s' (7) has overflowed its stack\n" "$name"
      kill -ABRT $$
      ;;
    b::*) echo FAILED ;;
    *) echo ok ;;
  esac
done
printf "\nthread 'b::fails' (8) panicked at core/src/b.rs:3:5:\nit was so\n\n"
echo 'test result: FAILED. 1 passed; 1 failed'
exit 101
SH
  chmod +x "$dir/ws/target/debug/deps/core-0000000000000001"
}

@test "of a program that is cut off the test it ended in is named, and the others tell their result" {
  a_program_that_is_cut_off
  CUT_OFF=1 run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -ne 0 ]
  # In its package, without the test that went well, then without the one it ended in.
  [ "$(wc -l <"$dir/again")" -eq 3 ]
  grep -qx 'core --list' "$dir/again"
  grep -qx 'core --test-threads=1 --exact b::fails c::overflows d::later' "$dir/again"
  grep -qx 'core --test-threads=1 --exact b::fails d::later' "$dir/again"
  [[ "$output" == *"  units | cut off in c::overflows by signal ABRT"* ]]
  [[ "$output" == *"  units | test b::fails ... FAILED"* ]]
  [[ "$output" == *"  units | thread 'b::fails' (8) panicked at core/src/b.rs:3:5:"* ]]
  [[ "$output" == *"  units | "*"(signal: 6, SIGABRT: process abort signal)"* ]]
  [[ "$output" == *"rest: exit 0"* ]]
}

@test "a program that told its result is not run again" {
  a_program_that_is_cut_off
  cat >"$dir/cut_off" <<'TXT'
test result: FAILED. 1 passed; 1 failed
error: test failed, to rerun pass `-p core --lib`
TXT
  CUT_OFF=1 run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -ne 0 ]
  [ ! -e "$dir/again" ]
}

@test "a binary that was built and not run fails the run" {
  LEFT_OUT=tests/plain run "$root/scripts/ci/run-tests.sh"
  echo "$output"
  [ "$status" -ne 0 ]
  [[ "$output" == *"not every test binary ran exactly once"* ]]
  [[ "$output" == *"tests/plain.rs"* ]]
}

@test "the pipeline runs its tests with it" {
  grep -q '^        run: scripts/ci/say-why.sh tests "Run tests" scripts/ci/run-tests.sh$' \
    "$root/.github/workflows/pipeline.yml"
}
