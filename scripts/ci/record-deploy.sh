#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# Record a deploy on Carbon Forge, where this repository's code is kept, with
# this run's own OpenID Connect token and no stored secret.
#
# GitHub signs a token that names this repository and run. Carbon Forge
# exchanges it (RFC 8693) for a token that makes one report, and
# deploys.record writes the deploy: its environment, its outcome and the
# commit it shipped.
#
# A job of its own runs it: `id-token: write` gives every step of a job the
# means to speak as this repository.
#
# A deploy that cannot be recorded is a warning and exit 0: the deploy itself
# is done, and nothing here may fail it. No token is printed or put on a
# command line.
#
# Env: ENVIRONMENT (such as production), RESULT (the deploy job's result),
# SHA (the commit deployed), CARBON_WORKSPACE (the workspace's UUID),
# CARBON_ORIGIN (default https://carbonforge.dev); from GitHub,
# ACTIONS_ID_TOKEN_REQUEST_URL, ACTIONS_ID_TOKEN_REQUEST_TOKEN, GITHUB_RUN_ID
# and GITHUB_RUN_ATTEMPT.
set -euo pipefail

ORIGIN="${CARBON_ORIGIN:-https://carbonforge.dev}"

not_recorded() {
    echo "::warning::the ${ENVIRONMENT:-} deploy is not on record: $1"
    exit 0
}

# The sentence an answer refuses with, never the whole answer.
refusal() {
    jq -r '.error_description // .error.message? // .error // empty' <<<"$1" 2>/dev/null |
        head -c 500 || true
}

case "${RESULT:-}" in
    success) outcome=succeeded ;;
    failure) outcome=failed ;;
    *) not_recorded "the deploy job ended ${RESULT:-with no result}" ;;
esac
[[ "${SHA:-}" =~ ^[0-9a-f]{40}$ ]] || not_recorded "no deployed commit in SHA"
[[ -n "${ACTIONS_ID_TOKEN_REQUEST_URL:-}" && -n "${ACTIONS_ID_TOKEN_REQUEST_TOKEN:-}" ]] ||
    not_recorded "this job has no id-token permission"

answer="$(printf 'Authorization: Bearer %s\n' "$ACTIONS_ID_TOKEN_REQUEST_TOKEN" |
    curl -sS --max-time 30 -G -H @- --data-urlencode "audience=${ORIGIN}" \
        "$ACTIONS_ID_TOKEN_REQUEST_URL")" || not_recorded "GitHub gave no identity token"
identity="$(jq -r '.value // empty' <<<"$answer" 2>/dev/null || true)"
[[ -n "$identity" ]] || not_recorded "GitHub gave no identity token"
echo "::add-mask::${identity}"

answer="$(printf '%s' "$identity" |
    curl -sS --max-time 30 -X POST "${ORIGIN}/api/oauth/token" \
        --data-urlencode 'grant_type=urn:ietf:params:oauth:grant-type:token-exchange' \
        --data-urlencode 'subject_token_type=urn:ietf:params:oauth:token-type:jwt' \
        --data-urlencode "workspace_id=${CARBON_WORKSPACE:-}" \
        --data-urlencode 'subject_token@-')" || not_recorded "${ORIGIN} did not answer the exchange"
token="$(jq -r '.access_token // empty' <<<"$answer" 2>/dev/null || true)"
[[ -n "$token" ]] || not_recorded "the exchange was refused: $(refusal "$answer")"
echo "::add-mask::${token}"

report="$(jq -nc --arg workspace "${CARBON_WORKSPACE:-}" --arg environment "$ENVIRONMENT" \
    --arg outcome "$outcome" --arg commit "$SHA" \
    --arg key "deploy:${GITHUB_RUN_ID:-}:${GITHUB_RUN_ATTEMPT:-}:${ENVIRONMENT}" \
    '{workspace: $workspace, environment: $environment, outcome: $outcome, commit: $commit,
    idempotency_key: $key}')"
answer="$(printf 'Authorization: Bearer %s\n' "$token" |
    curl -sS --max-time 30 -X POST -H @- -H 'Content-Type: application/json' \
        --data "$report" "${ORIGIN}/api/deploys/record")" ||
    not_recorded "${ORIGIN} did not answer deploys.record"
key="$(jq -r '.deploy.key // empty' <<<"$answer" 2>/dev/null || true)"
[[ -n "$key" ]] || not_recorded "deploys.record refused it: $(refusal "$answer")"
echo "${key}: ${ENVIRONMENT} ${outcome}, commit ${SHA}"
