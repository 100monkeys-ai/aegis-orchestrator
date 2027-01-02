#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/say-why.sh with a command that prints a prepared text and ends
# with a prepared exit code.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  root="$BATS_TEST_DIRNAME/../.."
  why="$root/scripts/ci/say-why.sh"
  export dir
  cat >"$dir/command" <<'SH'
#!/usr/bin/env bash
cat "$dir/text" >&2
exit "${CODE:-0}"
SH
  chmod +x "$dir/command"
}

teardown() {
  rm -rf "$dir"
}

# What the last run wrote as annotations.
annotations() {
  grep '^::error' <<<"$output" || true
}

@test "a command that ends well is only passed through" {
  echo 'error: a word in a log' >"$dir/text"
  run "$why" compiler Clippy "$dir/command"
  echo "$output"
  [ "$status" -eq 0 ]
  [ "$output" = 'error: a word in a log' ]
}

@test "the exit code is the command's own, and its output is still all there" {
  printf 'one\ntwo\n' >"$dir/text"
  CODE=101 run "$why" compiler Clippy "$dir/command"
  echo "$output"
  [ "$status" -eq 101 ]
  [ "${lines[0]}" = one ]
  [ "${lines[1]}" = two ]
  [[ "$(annotations)" == '::error title=Clippy::'*'exit code 101'*'No line of its output says why'* ]]
}

@test "a kind it does not know is refused before the command runs" {
  echo ran >"$dir/text"
  run "$why" something Clippy "$dir/command"
  echo "$output"
  [ "$status" -eq 2 ]
  [[ "$output" != *ran* ]]
}

@test "the compiler's errors come with file and line, once each and in one annotation" {
  esc=$'\033'
  cat >"$dir/text" <<TXT
    Checking core v0.1.0
${esc}[0m${esc}[1m${esc}[33mwarning${esc}[0m${esc}[1m: unused import${esc}[0m
${esc}[0m ${esc}[1m--> ${esc}[0mcli/src/quiet.rs:3:5

${esc}[0m${esc}[1m${esc}[38;5;9merror[E0308]${esc}[0m${esc}[1m: mismatched types${esc}[0m
${esc}[0m   ${esc}[1m${esc}[38;5;12m--> ${esc}[0mcli/src/main.rs:12:9
   |
12 |     let n: u32 = "100%";
   |                  ^^^^^^ expected u32, found &str

error[E0308]: mismatched types
   --> cli/src/main.rs:12:9
   |
12 |     let n: u32 = "100%";
   |                  ^^^^^^ expected u32, found &str

error: this function has too many arguments
  --> cli/src/other.rs:7:1

error: aborting due to 2 previous errors

error: could not compile \`aegis\` (bin "aegis") due to 2 previous errors
TXT
  CODE=101 run "$why" compiler Clippy "$dir/command"
  echo "$output"
  [ "$status" -eq 101 ]
  said="$(annotations)"
  [ "$(wc -l <<<"$said")" -eq 1 ]
  [[ "$said" == *'3 found'* ]]
  [[ "$said" == *'error[E0308]: mismatched types%0A   --> cli/src/main.rs:12:9'* ]]
  [[ "$said" == *'"100%25"'* ]]
  [[ "$said" == *'expected u32, found &str'* ]]
  [[ "$said" == *'error: this function has too many arguments%0A  --> cli/src/other.rs:7:1'* ]]
  [[ "$said" == *'could not compile `aegis`'* ]]
  [[ "$said" != *quiet.rs* ]]
  [[ "$said" != *aborting* ]]
  [[ "$said" != *"$esc"* ]]
}

@test "of a linker's error only its first line is told, not the command and its environment" {
  cat >"$dir/text" <<'TXT'
error: linking with `cc` failed: exit status: 1
  |
  = note: LC_ALL="C" PATH="/a/place" "cc" "-m64"
  = note: ld: no space left on device

TXT
  CODE=1 run "$why" compiler 'Build the tests' "$dir/command"
  echo "$output"
  [ "$status" -eq 1 ]
  [[ "$(annotations)" == *'linking with `cc` failed: exit status: 1'* ]]
  [[ "$(annotations)" != */a/place* ]]
}

@test "the formatter's places are told from the workspace's root, with the lines it would change" {
  cd "$dir" || return 1
  cat >"$dir/text" <<TXT
Diff in $PWD/cli/src/main.rs:41:
 fn main() {
-    let a=1;
+    let a = 1;
 }
Diff in $PWD/cli/src/other.rs:7:
-use b;
 use a;
+use b;
TXT
  CODE=1 run "$BATS_TEST_DIRNAME/../../scripts/ci/say-why.sh" formatter 'Check formatting' "$dir/command"
  echo "$output"
  [ "$status" -eq 1 ]
  said="$(annotations)"
  [ "$(wc -l <<<"$said")" -eq 1 ]
  [[ "$said" == *'2 found'* ]]
  [[ "$said" == *'Diff in cli/src/main.rs:41:%0A-    let a=1;%0A+    let a = 1;%0A'* ]]
  [[ "$said" == *'Diff in cli/src/other.rs:7:%0A-use b;%0A+use b;'* ]]
}

@test "of failed tests the names and places are told, once each, and nothing they printed" {
  cat >"$dir/text" <<'TXT'
units | test store::keeps ... ok
units | test store::loses ... FAILED
units | ---- store::loses stdout ----
units | 
units | thread 'store::loses' (4711) panicked at core/src/store.rs:12:9:
units | the key was somewhere
units | error: reached postgres://somebody@somewhere
units | error: test failed, to rerun pass `-p core --lib`
services | test goals::ends - should panic ... FAILED

units: exit 101 after 3 s
  units | test store::loses ... FAILED
TXT
  CODE=1 run "$why" tests 'Run tests' "$dir/command"
  echo "$output"
  [ "$status" -eq 1 ]
  said="$(annotations)"
  [[ "$said" == *'4 found'* ]]
  [[ "$said" == *'panicked at core/src/store.rs:12:9%0A'* ]]
  [ "$(grep -o 'store::loses' <<<"$said" | wc -l)" -eq 1 ]
  [[ "$said" == *'goals::ends - should panic'* ]]
  [[ "$said" == *'to rerun pass `-p core --lib`'* ]]
  [[ "$said" != *store::keeps* ]]
  [[ "$said" != *somewhere* ]]
}

@test "of a test program that was cut off it is told how it ended and in which test" {
  cat >"$dir/text" <<'TXT'
units | test store::keeps ... ok
units | 
units | thread 'store::deep' (4711) has overflowed its stack
units | fatal runtime error: stack overflow, aborting
units | error: test failed, to rerun pass `-p core --lib`
units | 
units | Caused by:
units |   process didn't exit successfully: `/a/place/core-0123456789abcdef` (signal: 6, SIGABRT: process abort signal)
units | cut off in store::deep by signal ABRT

units: exit 101 after 3 s
  units | cut off in store::deep by signal ABRT
TXT
  CODE=1 run "$why" tests 'Run tests' "$dir/command"
  echo "$output"
  [ "$status" -eq 1 ]
  said="$(annotations)"
  [[ "$said" == *'4 found'* ]]
  [[ "$said" == *"thread 'store::deep' has overflowed its stack%0A"* ]]
  [[ "$said" == *'to rerun pass `-p core --lib`%0A'* ]]
  [[ "$said" == *'%0Acore-0123456789abcdef (signal: 6, SIGABRT: process abort signal)%0A'* ]]
  [[ "$said" == *'%0Acut off in store::deep by signal ABRT'* ]]
  [[ "$said" != */a/place* ]]
}

@test "more errors than fit are counted, in eight annotations at most" {
  for n in $(seq 1 900); do
    printf 'error[E0308]: mismatched types, number %s\n  --> cli/src/main.rs:%s:9\n\n' "$n" "$n"
  done >"$dir/text"
  CODE=101 run "$why" compiler Clippy "$dir/command"
  [ "$status" -eq 101 ]
  said="$(annotations)"
  cut -c1-120 <<<"$said"
  [ "$(wc -l <<<"$said")" -eq 8 ]
  [ "$(wc -L <<<"$said")" -le 5000 ]
  [[ "$said" == *'900 found'* ]]
  left="$(sed -nE '1s/.* ([0-9]+) left out.*/\1/p' <<<"$said")"
  shown="$(grep -o 'error\[E0308\]' <<<"$said" | wc -l)"
  [ $((shown + left)) -eq 900 ]
}

@test "a later step tells what the first had no room for" {
  line="$(printf 'x%.0s' {1..500})"
  for i in {1..80}; do
    printf 'Diff in src/file%s.rs:1:\n-%s\n+y\n' "$i" "$line"
  done >"$dir/text"

  CODE=1 run "$why" formatter 'Check formatting' "$dir/command"
  said="$(grep '^::error' <<<"$output")"
  [ "$(wc -l <<<"$said")" -eq 8 ]
  grep -q 'src/file1\.rs' <<<"$said"
  grep -q 'left out here' <<<"$said"
  ! grep -q 'src/file80\.rs' <<<"$said" || false

  SAY_WHY_SKIP=8 CODE=1 run "$why" formatter 'Check formatting' "$dir/command"
  [ "$status" -eq 1 ]
  said="$(grep '^::error' <<<"$output")"
  grep -q 'src/file80\.rs' <<<"$said"
  ! grep -q 'src/file1\.rs' <<<"$said" || false
  ! grep -q 'left out here' <<<"$said" || false
}

@test "the pipeline runs with it what a red run has to explain" {
  file="$root/.github/workflows/pipeline.yml"
  grep -qF 'say-why.sh formatter "Check formatting" cargo fmt --all -- --check' "$file"
  grep -qF 'say-why.sh compiler "Clippy" cargo clippy --workspace' "$file"
  grep -qF 'say-why.sh compiler "Build the tests" cargo build --workspace --tests' "$file"
  grep -qF 'say-why.sh compiler "Build documentation" cargo doc' "$file"
  grep -qF 'say-why.sh compiler "Build release binary" cargo build --release' "$file"
  grep -qF 'say-why.sh tests "Run tests" scripts/ci/run-tests.sh' "$file"
}
