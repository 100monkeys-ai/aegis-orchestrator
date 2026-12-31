#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# install.sh: the release archive is compared with the `<asset>.sha256` the
# release publishes beside it before it is extracted. The functions are cut
# out of install.sh by their own text and run under bash -euo pipefail with
# only the tools they name on PATH.

load install_helpers

setup() {
    harness_setup
    ln -s "$(command -v awk)" "$SHIM/awk"
}

teardown() {
    harness_teardown
}

# A function of install.sh, from its `NAME() {` line to the first `}` at
# column 1 after it.
installer_function() {
    awk -v head="$1() {" '
        $0 == head { on = 1 }
        on { print }
        on && $0 == "}" { done = 1; exit }
        END { if (!done) exit 1 }
    ' "$INSTALL_SH" || {
        echo "install.sh: $1() { ... } was not found whole" >&2
        return 1
    }
}

# Writes a script defining install.sh's helpers and the checksum functions,
# then checking $WORK/aegis.tar.gz against $WORK/aegis.tar.gz.sha256.
verify_script() {
    local script="$WORK/verify.sh"
    {
        echo 'RED=""; GREEN=""; CYAN=""; BOLD=""; RESET=""'
        installer_line 'info()'
        installer_line 'die()'
        installer_function sha256_of
        installer_function verify_release_asset
        echo "verify_release_asset \"$WORK/aegis.tar.gz\" \"$WORK/aegis.tar.gz.sha256\""
        echo 'echo "verified"'
    } > "$script" || return 1
    printf '%s\n' "$script"
}

archive() {
    printf 'release bytes\n' > "$WORK/aegis.tar.gz"
}

digest() {
    sha256sum "$WORK/aegis.tar.gz" | awk '{ print $1 }'
}

with_sha256sum() {
    ln -s "$(command -v sha256sum)" "$SHIM/sha256sum"
}

@test "an archive matching its published sha256 passes (the release's own line format)" {
    archive
    with_sha256sum
    echo "$(digest)  artifacts/aegis-linux-x86_64.tar.gz" > "$WORK/aegis.tar.gz.sha256"
    script="$(verify_script)"
    run run_isolated "$script"
    assert_status 0
    assert_output_has "verified"
}

@test "an archive whose bytes differ from its published sha256 is refused" {
    archive
    with_sha256sum
    echo "$(digest)  artifacts/aegis-linux-x86_64.tar.gz" > "$WORK/aegis.tar.gz.sha256"
    printf 'replaced bytes\n' > "$WORK/aegis.tar.gz"
    script="$(verify_script)"
    run run_isolated "$script"
    assert_status 1
    assert_stderr_has "does not match the release's published sha256"
    [[ "$output" != *"verified"* ]]
}

@test "a checksum file that holds no sha256 is refused" {
    archive
    with_sha256sum
    echo "<html>Not Found</html>" > "$WORK/aegis.tar.gz.sha256"
    script="$(verify_script)"
    run run_isolated "$script"
    assert_status 1
    [[ "$output" != *"verified"* ]]
}

@test "with no sha256 tool on PATH nothing is verified" {
    archive
    echo "$(digest)  aegis.tar.gz" > "$WORK/aegis.tar.gz.sha256"
    script="$(verify_script)"
    run run_isolated "$script"
    assert_status 1
    [[ "$output" != *"verified"* ]]
}

@test "the release download is checked before it is extracted, and only the archive's own aegis is installed" {
    body="$(installer_function install_aegis_from_release)"
    [[ "$body" == *'-o "$tmpdir/$asset.sha256"'* ]]
    before_tar="${body%%tar -xzf*}"
    [[ "$before_tar" == *'verify_release_asset "$tmpdir/$asset" "$tmpdir/$asset.sha256"'* ]]
    [[ "$body" != *"find \"\$extract_dir\""* ]]
}
