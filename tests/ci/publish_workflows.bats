#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# The shape of the publishing workflows (zaru ITEM-1937), read line by line.
#
# crates-publish.yml gives the registry token to one step of each publish-*
# job, in that step's environment and never on a command line. That step
# uploads with --no-verify, so its job compiles nothing, and its job restores
# no cache. Each crate is built as it is packaged in a package-* job, which is
# given no secret, ahead of its upload. No checkout of a publishing job keeps
# credentials, and release.yml grants write access to the one job that creates
# the release.

setup() {
  root="$BATS_TEST_DIRNAME/../.."
  crates="$root/.github/workflows/crates-publish.yml"
  release="$root/.github/workflows/release.yml"
  pipeline="$root/.github/workflows/pipeline.yml"
}

# The ids of a workflow's jobs.
jobs() {
  awk '
    /^jobs:/ { on = 1; next }
    on && /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { sub(/^  /, ""); sub(/:.*$/, ""); print }
  ' "$1"
}

# The lines of one job of a workflow: from its id to the next job's.
job() {
  awk -v id="  $2:" '
    /^  [A-Za-z0-9_-]+:[[:space:]]*$/ { inside = ($0 == id) }
    inside
  ' "$1"
}

@test "the registry token is in a step's environment, never on a command line" {
  run grep -n -e '--token' "$crates"
  echo "$output"
  [ "$status" -eq 1 ]
  named="$(grep -c 'secrets\.' "$crates" || true)"
  given="$(grep -c '^          CARGO_REGISTRY_TOKEN: \${{ secrets\.CRATES_TOKEN }}$' "$crates" || true)"
  echo "secrets named on $named lines, the token given to $given steps"
  [ "$named" -eq 4 ]
  [ "$given" -eq 4 ]
}

@test "a job that is given the registry token compiles nothing and restores no cache" {
  holders=0
  for id in $(jobs "$crates"); do
    body="$(job "$crates" "$id")"
    grep -q 'secrets\.CRATES_TOKEN' <<<"$body" || continue
    holders=$((holders + 1))
    caches="$(grep -n -e 'rust-cache' -e 'actions/cache' <<<"$body" || true)"
    # Every cargo command of the job is an upload that builds nothing.
    compiles="$(grep -E '^ +(run: )?cargo ' <<<"$body" | grep -v -E 'cargo publish .*--no-verify' || true)"
    echo "$id: caches: $caches"
    echo "$id: compiles: $compiles"
    [ -z "$caches" ]
    [ -z "$compiles" ]
  done
  [ "$holders" -eq 4 ]
}

@test "each crate is built as it is packaged in a job that is given no secret, ahead of its upload" {
  for crate in core swarm sdk cli; do
    body="$(job "$crates" "package-$crate")"
    echo "package-$crate:"
    echo "$body"
    grep -q -E '^        run: cargo package -p aegis-orchestrator(-core|-swarm|-sdk)? --locked' <<<"$body"
    secrets="$(grep -n 'secrets\.' <<<"$body" || true)"
    [ -z "$secrets" ]
    job "$crates" "publish-$crate" | grep -q "^    needs: package-$crate\$"
  done
}

@test "no checkout of a publishing job keeps credentials" {
  for file in "$crates" "$release"; do
    checkouts="$(grep -c -E '^ +(- )?uses: actions/checkout@' "$file" || true)"
    without="$(grep -c -E '^ +persist-credentials: false$' "$file" || true)"
    echo "$file: $checkouts checkouts, $without of them keeping no credentials"
    [ "$checkouts" -eq "$without" ]
  done
  for id in build-deploy model-images; do
    job "$pipeline" "$id" | grep -q -E '^ +persist-credentials: false$'
  done
}

@test "the release workflow grants write access to the job that creates the release, alone" {
  writes="$(grep -c -E '^ +[a-z-]+: write$' "$release" || true)"
  echo "$writes write grants"
  [ "$writes" -eq 1 ]
  job "$release" create-release | grep -q -E '^      contents: write$'
}
