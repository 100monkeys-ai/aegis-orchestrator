#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# install.sh with AEGIS_CLI_ONLY=1, run whole as on a Mac whose Docker is
# stopped and whose aegis is already the pinned version, so that nothing is
# downloaded.

load install_helpers

setup() {
    harness_setup
    AEGIS_LOG="$WORK/aegis.calls"
    ln -s "$(command -v mktemp)" "$SHIM/mktemp"
    ln -s "$(command -v rm)" "$SHIM/rm"
    cat > "$SHIM/uname" <<EOF
#!$BASH_BIN
if [[ "\${1:-}" == "-m" ]]; then echo arm64; else echo Darwin; fi
EOF
    cat > "$SHIM/aegis" <<EOF
#!$BASH_BIN
if [[ "\${1:-}" == "--version" ]]; then echo "aegis $(pinned_version)"; exit 0; fi
printf '%s\n' "\$*" >> "$AEGIS_LOG"
EOF
    chmod +x "$SHIM/uname" "$SHIM/aegis"
    fake_docker_down
    fake_sudo
}

teardown() {
    harness_teardown
}

@test "AEGIS_CLI_ONLY=1 needs no Docker and starts no stack" {
    run run_isolated "$INSTALL_SH" AEGIS_CLI_ONLY=1
    assert_status 0
    assert_output_has "aegis edge enroll"
    if [[ -e "$AEGIS_LOG" ]]; then
        echo "aegis was called: $(< "$AEGIS_LOG")" >&2
        return 1
    fi
}

@test "without AEGIS_CLI_ONLY the installer still needs Docker" {
    run run_isolated "$INSTALL_SH"
    assert_status 1
    assert_stderr_has "Docker Desktop is installed but not running."
}
