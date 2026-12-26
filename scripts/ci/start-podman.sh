#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Start rootless Podman's API socket for the tests, able to limit a
# container's CPU as on our servers. Usage:
#
#   scripts/ci/start-podman.sh
#
# A rootless container gets only the cgroup controllers systemd hands to its
# user, and by default `cpu` is not one of them: a container with a CPU limit
# then does not start. This hands over the same controllers as our servers do
# and restarts the user's systemd, which reads them when it starts. That ends
# whatever runs under it, so it is for a CI runner. It fails here when `cpu`
# is still missing, so that no test has to find out (run 51936500387).
set -euo pipefail

uid="$(id -u)"
drop_in="${DELEGATE_DIR:-/etc/systemd/system/user@.service.d}/delegate.conf"
controllers="${CGROUP_ROOT:-/sys/fs/cgroup}/user.slice/user-$uid.slice/user@$uid.service/cgroup.controllers"

sudo mkdir -p "$(dirname "$drop_in")"
printf '[Service]\nDelegate=cpu cpuset io memory pids\n' | sudo tee "$drop_in" >/dev/null
sudo systemctl daemon-reload
# Not `restart`: systemd 249 (Ubuntu 22.04) starts it before its old cgroup is gone, and fails.
sudo systemctl stop "user@$uid.service"
sudo systemctl start "user@$uid.service"

have="$(cat "$controllers" 2>/dev/null || true)"
if [[ " $have " != *" cpu "* ]]; then
  echo "::error::rootless Podman cannot limit a container's CPU here: the cgroup controller cpu is not handed to user $uid ($controllers has: ${have:-nothing})"
  exit 1
fi
echo "cgroup controllers of user $uid: $have"

systemctl --user start podman.socket
podman info --format 'rootless={{.Host.Security.Rootless}} version={{.Version.Version}}'
