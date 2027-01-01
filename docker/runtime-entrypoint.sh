#!/bin/sh
set -eu

# Determine container runtime socket path.
# Priority: CONTAINER_HOST env > DOCKER_HOST env > well-known paths.
SOCK_PATH=""
# Under set -u an unset CONTAINER_HOST or DOCKER_HOST must expand to empty,
# not abort the entrypoint ("CONTAINER_HOST: parameter not set").
for candidate in \
    "${CONTAINER_HOST:-}" \
    "${DOCKER_HOST:-}" \
    "/run/podman/podman.sock" \
    "/var/run/docker.sock"; do
  candidate="${candidate#unix://}"
  [ -n "$candidate" ] || continue
  if [ -S "$candidate" ] 2>/dev/null; then
    SOCK_PATH="$candidate"
    break
  fi
done

if [ -n "$SOCK_PATH" ]; then
  if stat -c '%g' /dev/null >/dev/null 2>&1; then
    SOCK_GID="$(stat -c '%g' "$SOCK_PATH" 2>/dev/null || true)"
  elif stat -f '%g' /dev/null >/dev/null 2>&1; then
    SOCK_GID="$(stat -f '%g' "$SOCK_PATH" 2>/dev/null || true)"
  else
    SOCK_GID=""
  fi
else
  SOCK_GID=""
fi
if [ -n "$SOCK_GID" ]; then
  if ! getent group "$SOCK_GID" >/dev/null 2>&1; then
    if ! groupadd -f -g "$SOCK_GID" hostdocker >/dev/null 2>&1; then
      # If group creation failed, re-check whether a group with this GID now exists.
      if ! getent group "$SOCK_GID" >/dev/null 2>&1; then
        echo "Failed to create group with GID $SOCK_GID for Docker socket access" >&2
        exit 1
      fi
    fi
  fi
  if ! usermod -aG "$SOCK_GID" aegis >/dev/null 2>&1; then
    echo "Warning: failed to add user 'aegis' to group GID ${SOCK_GID}; Docker socket access may not work." >&2
  fi
fi

if [ "$#" -eq 0 ]; then
  set -- /usr/local/bin/aegis-runtime --daemon
fi

# Ensure FUSE mount directory is writable by aegis user
chown aegis:aegis /tmp/aegis-fuse-mounts 2>/dev/null || true

# Give folder $1 to aegis. One that is aegis's already is left as it is, and a
# link is not followed. $2 says what comes of it when that cannot be done.
give_to_aegis() {
  if [ -L "$1" ] || [ ! -d "$1" ]; then
    return 0
  fi
  aegis_owner="$(id -u aegis):$(id -g aegis)"
  owner="$(stat -c '%u:%g' "$1" 2>/dev/null || echo unknown)"
  if [ "$owner" = "$aegis_owner" ]; then
    return 0
  fi
  if [ "$(id -u)" -ne 0 ]; then
    echo "runtime-entrypoint: not started as root, so $1 (owner $owner) cannot be given to aegis ($aegis_owner): $2" >&2
  elif chown -h "$aegis_owner" "$1"; then
    echo "runtime-entrypoint: $1 (owner $owner) now belongs to aegis ($aegis_owner)" >&2
  else
    echo "runtime-entrypoint: could not give $1 (owner $owner) to aegis ($aegis_owner): $2" >&2
  fi
}

# Each folder of /app/platform is one platform service's volume, where the
# runtime writes that service's certificate as aegis (AEGIS ADR-171 U3). A
# volume another image's container mounted first, as the temporal worker's
# does, belongs to root, and the runtime could write nothing there. Such a
# folder is given to aegis; one that is aegis's is left as it is. The files in
# it are left too, since the runtime replaces each one whole. No link is
# followed: /app is aegis's, so a link there could lead root anywhere.
give_platform_volumes() {
  if [ -L /app/platform ]; then
    echo "runtime-entrypoint: /app/platform is a link, so no platform volume is given to aegis" >&2
    return 0
  fi
  for volume in /app/platform/*; do
    give_to_aegis "$volume" "its service gets no certificate"
  done
}
give_platform_volumes

# The local stack mounts the host's folder for the runs' sockets here, at the
# same path (spec.network_layer.attach.sidecar.run_root). The container engine
# makes it as root, and again after a restart of the machine, which empties
# /run; the runtime makes each run's folder in it as aegis.
give_to_aegis /run/aegis/nal "no agent and no container step can start"

# Run the runtime in the foreground as aegis, as tini's own child: tini's
# signals reach it directly, and it has the whole stop time to end in.
#
# It listens on ports below 1024 in its container's network, which Linux keeps
# for root: 53, and the ports a run's network rules name. So of root's
# capabilities it keeps that one, NET_BIND_SERVICE, and no other. A container
# that was not given it starts the runtime without it.
kept=-all,+net_bind_service
if ! setpriv --inh-caps="$kept" --ambient-caps="$kept" true 2>/dev/null; then
  echo "runtime-entrypoint: this container has no NET_BIND_SERVICE, so the runtime cannot listen on ports below 1024 unless net.ipv4.ip_unprivileged_port_start allows it" >&2
  kept=-all
fi
# setpriv leaves the environment as it is.
export HOME=/home/aegis SHELL=/bin/sh USER=aegis LOGNAME=aegis
exec setpriv --reuid=aegis --regid=aegis --init-groups \
  --inh-caps="$kept" --ambient-caps="$kept" -- "$@"
