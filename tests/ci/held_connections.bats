#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/held-connections.sh with a psql that answers what $dir/rows holds.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export dir
  root="$BATS_TEST_DIRNAME/../.."
  mkdir "$dir/bin"
  cat >"$dir/bin/psql" <<'SH'
#!/usr/bin/env bash
[ -f "$dir/rows" ] || { echo 'FATAL:  sorry, too many clients already' >&2; exit 2; }
cat "$dir/rows"
SH
  chmod +x "$dir/bin/psql"
  export PATH="$dir/bin:$PATH"
}

teardown() {
  rm -rf "$dir"
}

held() {
  run "$root/scripts/ci/held-connections.sh" postgres://postgres@localhost:5432/postgres "$@"
  echo "$output"
}

@test "a few held connections are listed and pass" {
  echo '4 | postgres | 172.18.0.1 | idle | 12 | SELECT meta FROM filemeta' >"$dir/rows"
  held
  [ "$status" -eq 0 ]
  [[ "$output" == *"SELECT meta FROM filemeta"* ]]
  [[ "$output" == *"4 connections are held after the tests"* ]]
}

@test "none held passes" {
  : >"$dir/rows"
  held
  [ "$status" -eq 0 ]
  [[ "$output" == *"0 connections are held"* ]]
}

# Pipeline run 51376212388.
@test "too many fail, and the error names who holds most" {
  cat >"$dir/rows" <<'TXT'
71 | postgres | 172.18.0.1 | idle | 240 | SELECT meta FROM filemeta
2 | aegis_test_0a1b | 172.18.0.1 | idle | 30 | SELECT 1
TXT
  held
  [ "$status" -ne 0 ]
  [[ "$output" == *"::error::73 connections are held"* ]]
  [[ "$output" == *"most of them: 71 | postgres"* ]]
}

@test "the most that is expected can be given" {
  echo '4 | postgres | local | idle | 1 | SELECT 1' >"$dir/rows"
  held 3
  [ "$status" -ne 0 ]
}

@test "a server that does not answer fails" {
  held
  [ "$status" -ne 0 ]
  [[ "$output" == *"did not say who holds its connections"* ]]
}

@test "the pipeline asks after the tests, whether they passed or not" {
  grep -A2 -- '- name: Connections left after the tests' "$root/.github/workflows/pipeline.yml" |
    grep -q 'if: always()'
}
