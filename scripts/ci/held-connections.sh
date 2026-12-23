#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Say who still holds connections to the tests' PostgreSQL once the tests have
# ended, and fail when they are too many. Usage:
#
#   scripts/ci/held-connections.sh <postgres-url> [most, default 20]
#
# A test's own pools end with its process, so what is left belongs to what
# outlives the tests: SeaweedFS's filers, or PgBouncer, which keeps a server
# connection ten minutes for each database a test left behind. In run
# 51376212388 two filers kept 71 of the server's 100, and the tests that failed
# said only that they could not connect.
#
# Each line: connections, database, client, state, seconds in that state for
# the longest, and the start of one of their statements.
set -euo pipefail

url="$1"
most="${2:-20}"

held="$(psql "$url" -X -A -t -F ' | ' -v ON_ERROR_STOP=1 -c "
  SELECT count(*), coalesce(datname, '-'),
         coalesce(client_addr::text, 'local') || ' ' || application_name,
         coalesce(state, '-'),
         coalesce(max(extract(epoch FROM now() - state_change))::int, 0),
         left(regexp_replace(max(query), '\s+', ' ', 'g'), 80)
  FROM pg_stat_activity
  WHERE backend_type = 'client backend' AND pid <> pg_backend_pid()
  GROUP BY 2, 3, 4 ORDER BY 1 DESC")" || {
  echo "::error::the tests' PostgreSQL did not say who holds its connections"
  exit 1
}

total=0
while IFS= read -r row; do
  [ -n "$row" ] || continue
  echo "$row"
  total=$((total + ${row%% *}))
done <<<"$held"

echo "$total connections are held after the tests; at most $most are expected"
if [ "$total" -gt "$most" ]; then
  echo "::error::$total connections are held after the tests, most of them: ${held%%$'\n'*}"
  exit 1
fi
