#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Start SeaweedFS as the deployment runs it, for the write-back queue's live
# tests (ADR-036 Updates, storage step 4): one master, one volume server and
# two filers, not peered, on one PostgreSQL store (postgres2), all on the
# host network. Usage:
#
#   scripts/ci/start-seaweedfs.sh <docker|podman> <pg-host> <pg-port> [name-prefix]
#
# Filers answer at http://127.0.0.1:8888 and http://127.0.0.1:8889 (gRPC at
# +10000). The store is the database `postgres` as user `postgres` with
# trust authentication, as the CI service runs it. Each filer holds at most ten
# connections: unbounded, the two kept 71 of the server's 100 after the
# write-back test, and the tests after it could not connect (run 51376212388).
set -euo pipefail

engine=$1
pg_host=$2
pg_port=$3
prefix=${4:-aegis-test-seaweedfs}
image=docker.io/chrislusf/seaweedfs:4.55@sha256:7ca46aeae2f223b37e5d91593c17ab37738eec6df6ab69b48a0487f7643342b9

store=(
  -e WEED_LEVELDB2_ENABLED=false
  -e WEED_POSTGRES2_ENABLED=true
  -e WEED_POSTGRES2_CREATETABLE=true
  -e "WEED_POSTGRES2_HOSTNAME=$pg_host"
  -e "WEED_POSTGRES2_PORT=$pg_port"
  -e WEED_POSTGRES2_USERNAME=postgres
  -e WEED_POSTGRES2_DATABASE=postgres
  -e WEED_POSTGRES2_SSLMODE=disable
  -e WEED_POSTGRES2_CONNECTION_MAX_IDLE=2
  -e WEED_POSTGRES2_CONNECTION_MAX_OPEN=10
)

"$engine" run -d --name "$prefix-master" --network host "$image" \
  master -ip=127.0.0.1 -ip.bind=127.0.0.1 -port=9333 -volumeSizeLimitMB=64 >/dev/null
"$engine" run -d --name "$prefix-volume" --network host "$image" \
  volume -ip=127.0.0.1 -ip.bind=127.0.0.1 -port=8081 -mserver=127.0.0.1:9333 -max=20 >/dev/null
# One at a time: each filer creates the store's table when there is none, and
# two that do so at once fail one of them (tests/ci/start_seaweedfs.bats).
for port in 8888 8889; do
  "$engine" run -d --name "$prefix-filer-$port" --network host "${store[@]}" "$image" \
    filer -ip=127.0.0.1 -ip.bind=127.0.0.1 -port="$port" -master=127.0.0.1:9333 >/dev/null
  for _ in $(seq 1 60); do
    if curl -sf -m 5 "http://127.0.0.1:$port/?pretty=y" >/dev/null; then
      continue 2
    fi
    sleep 1
  done
  "$engine" logs --tail 40 "$prefix-filer-$port"
  exit 1
done
# A volume to write to: the first assign grows one.
for _ in $(seq 1 60); do
  if curl -sf -m 5 "http://127.0.0.1:9333/dir/assign" | grep -q '"fid"'; then
    exit 0
  fi
  sleep 1
done
"$engine" logs --tail 40 "$prefix-volume"
exit 1
