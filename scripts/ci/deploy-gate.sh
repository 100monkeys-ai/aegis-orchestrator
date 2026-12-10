#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# A deploy job deploys only main's head: an older commit never overwrites a
# newer one. Deploy jobs share one concurrency group, which queues without
# order, so a run of an older commit can reach the group after a newer
# commit's run has deployed. That run is skipped with a notice; the newer
# commit's run deploys (or has deployed) the head.
#
# In:  SOURCE_SHA (this run's commit), HEAD_SHA (main's head as this
#      workflow knows it: the commit of its newest push run on main, read
#      inside the concurrency group; that run deploys it in turn, so a
#      commit the workflow never runs for, such as one its path filters
#      skip, is never waited on).
# Out: deploy=true|false in $GITHUB_OUTPUT. An unknown or malformed sha is
#      an error, never a deploy.
set -euo pipefail

sha_re='^[0-9a-f]{40}$'
if [[ ! "${SOURCE_SHA:-}" =~ $sha_re ]]; then
    echo "::error::SOURCE_SHA '${SOURCE_SHA:-}' is not a commit sha; nothing deployed"
    exit 1
fi
if [[ ! "${HEAD_SHA:-}" =~ $sha_re ]]; then
    echo "::error::main's head could not be read ('${HEAD_SHA:-}'); ${SOURCE_SHA} not deployed"
    exit 1
fi

if [[ "$SOURCE_SHA" == "$HEAD_SHA" ]]; then
    echo "deploy=true" >>"$GITHUB_OUTPUT"
    echo "${SOURCE_SHA} is main's head: deploying"
else
    echo "deploy=false" >>"$GITHUB_OUTPUT"
    echo "::notice title=Deploy skipped::${SOURCE_SHA} is no longer main's head (${HEAD_SHA}); the head's own run deploys it, so this older commit is not deployed over it"
fi
