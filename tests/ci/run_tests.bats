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
  *--lib*) touch "$dir/at/units"; running unittests ;;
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
