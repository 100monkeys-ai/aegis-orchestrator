#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Try the runtime image that was just built, before it is published. Usage:
#
#   scripts/ci/try-image.sh IMAGE
#
# The daemon does each check by a text pattern in a process of its own, which it
# starts from its own program (cli/src/daemon/schema_check.rs). Where that
# process cannot start, each such value is refused, so it is tried here, in the
# image itself: through its entrypoint, as the user the runtime has in
# production, and with Podman's own limits, as in production, whose pod sets no
# others (aegis-platform-deployment podman/pods/core/pod-core.yaml). It prints
# how long one check takes.
set -euo pipefail

image="${1:?usage: try-image.sh IMAGE}"
runtime_uid=10000

# Run a command in the image just built, with nothing it could reach.
there() {
  timeout --kill-after=10 120 podman run --rm --pull=never --network=none "$image" "$@"
}

if ! uid="$(there id -u)"; then
  echo "::error::the runtime image does not start; it is not published"
  exit 1
fi
if [[ "$uid" != "$runtime_uid" ]]; then
  echo "::error::the runtime image starts the runtime as user $uid, not as $runtime_uid; it is not published"
  exit 1
fi

if ! there /usr/local/bin/aegis-runtime schema-check-try; then
  echo "::error::in the runtime image the daemon cannot do its checks by a text pattern; it is not published"
  exit 1
fi
