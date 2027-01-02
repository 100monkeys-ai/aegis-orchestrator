#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# scripts/ci/record-deploy.sh with a curl that answers by address from files,
# and keeps its arguments apart from what it read on standard input, so that a
# test sees whether a token stood on a command line.

RECORD="$BATS_TEST_DIRNAME/../../scripts/ci/record-deploy.sh"

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export dir
  mkdir -p "$dir/bin"
  : >"$dir/log"
  : >"$dir/stdin"
  echo '{"value":"identity-value-1"}' >"$dir/identity"
  echo '{"access_token":"report-value-2"}' >"$dir/token"
  echo '{"deploy":{"key":"DEP-9"}}' >"$dir/record"
  cat >"$dir/bin/curl" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$dir/log"
{ cat; echo; } >>"$dir/stdin"
case "$*" in
  *id-token.test*) cat "$dir/identity" ;;
  */api/oauth/token*) cat "$dir/token" ;;
  */api/deploys/record*) cat "$dir/record" ;;
  *) exit 6 ;;
esac
SH
  chmod +x "$dir/bin/curl"
  export PATH="$dir/bin:$PATH"
  export ENVIRONMENT=production RESULT=success CARBON_WORKSPACE=ws-1
  export SHA=96ccafd4bdb341d585f2ee0a273402981108d431
  export GITHUB_RUN_ID=7 GITHUB_RUN_ATTEMPT=2
  export ACTIONS_ID_TOKEN_REQUEST_URL='https://id-token.test/x?api-version=2'
  export ACTIONS_ID_TOKEN_REQUEST_TOKEN=request-value-3
  unset CARBON_ORIGIN
}

teardown() {
  rm -rf "$dir"
}

record() {
  run bash "$RECORD"
  echo "$output"
}

# The deploy is not recorded: a warning that says why, and no failure.
warned() {
  record
  [ "$status" -eq 0 ]
  [[ "$output" == *"::warning::the production deploy is not on record"*"$1"* ]]
}

@test "a deploy is recorded with its environment, its end and its commit, as this run" {
  record
  [ "$status" -eq 0 ]
  [[ "$output" == *"DEP-9: production succeeded, commit $SHA"* ]]
  grep -qF 'audience=https://carbonforge.dev' "$dir/log"
  grep -qF 'workspace_id=ws-1' "$dir/log"
  grep -qF '{"workspace":"ws-1","environment":"production","outcome":"succeeded","commit":"96ccafd4bdb341d585f2ee0a273402981108d431","idempotency_key":"deploy:7:2:production"}' "$dir/log"
}

@test "a deploy whose job failed is recorded as failed" {
  export RESULT=failure
  record
  [ "$status" -eq 0 ]
  [[ "$output" == *"production failed"* ]]
  grep -qF '"outcome":"failed"' "$dir/log"
}

@test "no token stands on a command line, and none is printed unmasked" {
  record
  printed="$(grep -v '^::add-mask::' <<<"$output")"
  for value in identity-value-1 report-value-2 request-value-3; do
    grep -qF "$value" "$dir/stdin"
    [ "$(grep -cF "$value" "$dir/log")" -eq 0 ]
    [[ "$printed" != *"$value"* ]]
  done
}

@test "a job that ended otherwise, or names no commit, records nothing" {
  RESULT=cancelled warned 'the deploy job ended cancelled'
  SHA='' warned 'no deployed commit in SHA'
  [ ! -s "$dir/log" ]
}

@test "a job without its own identity warns" {
  ACTIONS_ID_TOKEN_REQUEST_URL='' warned 'this job has no id-token permission'
  ACTIONS_ID_TOKEN_REQUEST_URL=https://elsewhere.test warned 'GitHub gave no identity token'
}

@test "a refusal is a warning with its sentence, never a failure" {
  echo '{"error":{"code":"forbidden","message":"Not yours."}}' >"$dir/record"
  warned 'deploys.record refused it: Not yours.'
  echo '{"error":"invalid_grant","error_description":"No such push."}' >"$dir/token"
  warned 'the exchange was refused: No such push.'
  echo '<html>down</html>' >"$dir/token"
  warned 'the exchange was refused'
}
