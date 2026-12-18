#!/bin/sh
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# Writes /etc/pgbouncer/pgbouncer.ini and userlist.txt from the environment,
# then runs the command (pgbouncer). It reads the variables the deployment's
# database pod and CI's Test job set, named and defaulted as the
# edoburu/pgbouncer image this image replaces names and defaults them, so
# neither changes:
#
#   DATABASE_URLS  comma-separated postgresql://user:password@host:port/db,
#                  one [databases] entry each; or DATABASE_URL, one; or
#                  DB_HOST, DB_PORT, DB_USER, DB_PASSWORD, DB_NAME (name *)
#   AUTH_TYPE      md5 (default), scram-sha-256, plain or trust; for
#                  scram-sha-256 and plain the userlist holds the password,
#                  for md5 its md5 hash
#   LISTEN_ADDR (0.0.0.0), LISTEN_PORT (5432), POOL_MODE, MAX_CLIENT_CONN,
#   DEFAULT_POOL_SIZE, SERVER_RESET_QUERY (omitted when empty),
#   IGNORE_STARTUP_PARAMETERS (extra_float_digits), ADMIN_USERS (postgres)
#
# A password is written only to userlist.txt, never printed.
set -eu

conf=/etc/pgbouncer/pgbouncer.ini
users=/etc/pgbouncer/userlist.txt
: >"$users"

# parse URL: sets user, password, host, port, name.
parse() {
    rest="${1#*://}"
    user="" password="" host="" port="" name=""
    case "$rest" in
        *@*)
            cred="${rest%@*}"
            rest="${rest##*@}"
            case "$cred" in
                *:*) user="${cred%%:*}" password="${cred#*:}" ;;
                *) user="$cred" ;;
            esac
            ;;
    esac
    hostport="${rest%%/*}"
    case "$rest" in */*) name="${rest#*/}" ;; esac
    case "$hostport" in
        *:*) host="${hostport%%:*}" port="${hostport#*:}" ;;
        *) host="$hostport" ;;
    esac
}

# The userlist line for user and password, once per user.
add_user() {
    [ -n "$user" ] && [ -n "$password" ] || return 0
    grep -q "^\"$user\" " "$users" && return 0
    case "${AUTH_TYPE:-md5}" in
        plain | scram-sha-256) secret="$password" ;;
        *) secret="md5$(printf '%s%s' "$password" "$user" | md5sum | cut -d' ' -f1)" ;;
    esac
    printf '"%s" "%s"\n' "$user" "$secret" >>"$users"
}

entries=""
add_entry() {
    : "${host:?pgbouncer: no database host (DATABASE_URLS, DATABASE_URL or DB_HOST)}"
    entries="${entries}${name:-*} = host=${host} port=${port:-5432} auth_user=${user:-postgres}
"
}

urls="${DATABASE_URLS:-${DATABASE_URL:-}}"
if [ -n "$urls" ]; then
    for url in $(printf '%s' "$urls" | tr ',' ' '); do
        parse "$url"
        add_user
        add_entry
    done
else
    user="${DB_USER:-}" password="${DB_PASSWORD:-}" host="${DB_HOST:-}" port="${DB_PORT:-}" name="${DB_NAME:-}"
    add_user
    add_entry
fi

{
    echo "[databases]"
    printf '%s' "$entries"
    echo
    echo "[pgbouncer]"
    echo "listen_addr = ${LISTEN_ADDR:-0.0.0.0}"
    echo "listen_port = ${LISTEN_PORT:-5432}"
    echo "unix_socket_dir ="
    echo "auth_file = $users"
    echo "auth_type = ${AUTH_TYPE:-md5}"
    [ -n "${POOL_MODE:-}" ] && echo "pool_mode = $POOL_MODE"
    [ -n "${MAX_CLIENT_CONN:-}" ] && echo "max_client_conn = $MAX_CLIENT_CONN"
    [ -n "${DEFAULT_POOL_SIZE:-}" ] && echo "default_pool_size = $DEFAULT_POOL_SIZE"
    echo "ignore_startup_parameters = ${IGNORE_STARTUP_PARAMETERS:-extra_float_digits}"
    echo "admin_users = ${ADMIN_USERS:-postgres}"
    [ -n "${SERVER_RESET_QUERY:-}" ] && echo "server_reset_query = $SERVER_RESET_QUERY"
    true
} >"$conf"

exec "$@"
