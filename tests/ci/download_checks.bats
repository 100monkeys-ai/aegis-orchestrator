#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# scripts/ci/download-checks.sh: every curl or wget that writes a file is
# followed by a SHA-256 check of that file, in the installer and the images.

GUARD="$BATS_TEST_DIRNAME/../../scripts/ci/download-checks.sh"
ROOT="$BATS_TEST_DIRNAME/../.."

setup() {
    DIR="$(mktemp -d)"
}

teardown() {
    rm -rf "$DIR"
}

script() {
    printf '%s\n' "$@" >"$DIR/file"
}

@test "a download with no check is refused, naming the file and line" {
    script "#!/bin/sh" 'curl -fsSL -o /usr/local/bin/tool "https://example.test/tool"' "chmod +x /usr/local/bin/tool"
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 1 ]
    [[ "$output" == *"file=$DIR/file,line=2::"* ]]
}

@test "a continued RUN with no check is refused at its first line" {
    script 'RUN ARCH=amd64 \' '    && curl -fsSL -o /usr/local/bin/tool \' '        "https://example.test/tool-${ARCH}" \' '    && chmod +x /usr/local/bin/tool'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 1 ]
    [[ "$output" == *"file=$DIR/file,line=1::"* ]]
}

@test "a check of another file does not count" {
    script 'curl -fsSL -o /tmp/a "https://example.test/a"' 'echo "$SUM  /tmp/b" | sha256sum -c -'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 1 ]
}

@test "wget -O with no check is refused" {
    script 'wget -q -O /tmp/pkg.deb "https://example.test/pkg.deb"' 'dpkg -i /tmp/pkg.deb'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 1 ]
}

@test "a download checked in the same RUN passes" {
    script 'RUN curl -fsSL -o /tool "https://example.test/tool" \' '    && echo "${TOOL_SHA256}  /tool" | sha256sum -c - \' '    && chmod +x /tool'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 0 ]
}

@test "a download checked on the next line passes, and so does a verify_ function" {
    script 'curl -fsSL -o "$DEB" "$URL"' 'echo "$DEB_SHA256  $DEB" | sha256sum -c - >/dev/null || die "mismatch"' \
        'curl -fsSL "$url" -o "$tmp/$asset"' 'curl -fsSL "$url.sha256" -o "$tmp/$asset.sha256"' 'verify_release_asset "$tmp/$asset" "$tmp/$asset.sha256"'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 0 ]
}

@test "the -o of a command the download is piped into is not the download" {
    script 'curl -fsSL "https://example.test/gpg" \' '    | gpg --dearmor -o /etc/apt/keyrings/x.gpg'
    run bash "$GUARD" "$DIR/file"
    [ "$status" -eq 0 ]
}

@test "the installer and every image check each file they download" {
    run bash "$GUARD" "$ROOT/install.sh" "$ROOT"/docker/Dockerfile*
    if [ "$status" -ne 0 ]; then
        echo "$output" >&2
    fi
    [ "$status" -eq 0 ]
}
