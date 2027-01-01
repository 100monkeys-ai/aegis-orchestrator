#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# install.sh with AEGIS_COMMIT: the program is taken from the runtime image CI
# published for that commit, in place of a release's download. The functions
# are cut out of install.sh by their own text and run under bash -euo pipefail
# against a registry that is a folder: a fake curl answers the token, the
# manifest and the blobs from files. No network, no real sudo.

load install_helpers

setup() {
    harness_setup
    REG="$WORK/registry"
    INSTALLED="$WORK/installed"
    mkdir -p "$REG/manifests" "$REG/blobs" "$INSTALLED"
    for tool in awk tar gzip sha256sum mktemp rm mkdir cat cp; do
        ln -s "$(command -v "$tool")" "$SHIM/$tool"
    done
    cat > "$SHIM/uname" <<EOF
#!$BASH_BIN
if [[ "\${1:-}" == "-m" ]]; then echo x86_64; else echo Linux; fi
EOF
    # sudo: every call is recorded; `install -m 0755 SRC DST` copies SRC into
    # $INSTALLED under DST's name, and nothing is written outside $WORK.
    cat > "$SHIM/sudo" <<EOF
#!$BASH_BIN
printf '%s\n' "\$*" >> "$SUDO_LOG"
if [[ "\${1:-}" == "install" && "\${2:-}" == "-m" ]]; then
    cp "\$4" "$INSTALLED/\${5##*/}"
fi
EOF
    # curl: the registry's three kinds of answer, from files; exit 22 (curl -f
    # on a 404) for anything that is not there.
    {
        printf '#!%s\n' "$BASH_BIN"
        printf 'REG=%q\nCURL_LOG=%q\n' "$REG" "$CURL_LOG"
        cat <<'EOF'
printf '%s\n' "$*" >> "$CURL_LOG"
out=""
url=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        -o) out="$2"; shift 2 ;;
        -H) shift 2 ;;
        -*) shift ;;
        *) url="$1"; shift ;;
    esac
done
case "$url" in
    */token\?*) file="$REG/token" ;;
    */manifests/*) file="$REG/manifests/${url##*/}" ;;
    */blobs/sha256:*) file="$REG/blobs/${url##*/sha256:}" ;;
    *) exit 22 ;;
esac
[[ -f "$file" ]] || exit 22
if [[ -n "$out" ]]; then cat "$file" > "$out"; else cat "$file"; fi
EOF
    } > "$SHIM/curl"
    chmod +x "$SHIM/uname" "$SHIM/sudo" "$SHIM/curl"
    printf '{"token":"anonymous-test-token"}' > "$REG/token"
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

# Puts a blob into the registry and prints its digest.
blob() {
    local hex
    hex="$(sha256sum "$1" | awk '{ print $1 }')"
    cp "$1" "$REG/blobs/$hex"
    printf 'sha256:%s\n' "$hex"
}

# A layer: a gzip tar of one file at PATH holding TEXT. Prints its digest.
#   layer <name> <path> <text>
layer() {
    local name="$1" path="$2" text="$3" root="$WORK/layer.$1"
    mkdir -p "$root/$(dirname "$path")"
    printf '%s\n' "$text" > "$root/$path"
    tar -czf "$WORK/$name.tar.gz" -C "$root" "$path"
    blob "$WORK/$name.tar.gz"
}

# An image manifest under TAG with the given layers, in order.
#   publish <tag> <layer digest>...
publish() {
    local tag="$1" config d sep=""
    shift
    printf '{"architecture":"amd64","os":"linux"}' > "$WORK/config.json"
    config="$(blob "$WORK/config.json")"
    {
        printf '{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",'
        printf '"config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"%s","size":1},' "$config"
        printf '"layers":['
        for d in "$@"; do
            printf '%s{"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":"%s","size":1}' "$sep" "$d"
            sep=","
        done
        printf ']}'
    } > "$REG/manifests/$tag"
}

# Writes a script defining install.sh's helpers and the commit-build
# functions, then installing the build tagged sha-abc1234.
build_script() {
    local script="$WORK/build.sh"
    {
        echo 'RED=""; GREEN=""; CYAN=""; BOLD=""; RESET=""'
        installer_line 'info()'
        installer_line 'success()'
        installer_line 'die()'
        installer_line 'REGISTRY_HOST="'
        installer_line 'RUNTIME_IMAGE="'
        echo 'PLATFORM=linux'
        installer_function normalize_arch
        installer_function sha256_of
        installer_function verify_registry_blob
        installer_function install_aegis_binary
        installer_function install_aegis_from_commit_build
        echo 'install_aegis_from_commit_build sha-abc1234'
        # shellcheck disable=SC2016 # written into the script, expanded when it runs
        echo 'echo "AEGIS_BIN_PATH=$AEGIS_BIN_PATH"'
    } > "$script" || return 1
    printf '%s\n' "$script"
}

# Writes a script printing the image tag of $COMMIT.
tag_script() {
    local script="$WORK/tag.sh"
    {
        echo 'RED=""; BOLD=""; RESET=""'
        installer_line 'die()'
        installer_function commit_image_tag
        # shellcheck disable=SC2016 # written into the script, expanded when it runs
        echo 'tag="$(commit_image_tag "$COMMIT")"'
        # shellcheck disable=SC2016
        echo 'echo "TAG=$tag"'
    } > "$script" || return 1
    printf '%s\n' "$script"
}

@test "the program is taken from the layer of the commit's image that holds it" {
    base="$(layer base etc/os-release 'NAME=test')"
    program="$(layer program usr/local/bin/aegis-runtime 'the build of that commit')"
    assets="$(layer assets app/assets/bootstrap.py 'pass')"
    publish sha-abc1234 "$base" "$program" "$assets"
    script="$(build_script)"
    run run_isolated "$script"
    assert_status 0
    assert_output_has "sha-abc1234"
    assert_output_has "AEGIS_BIN_PATH=/usr/local/bin/aegis"
    [[ "$(< "$INSTALLED/aegis")" == "the build of that commit" ]]
    # Read from the last layer: the one below the program is never fetched.
    if grep -q "$base" "$CURL_LOG"; then
        echo "the base layer was downloaded: $(< "$CURL_LOG")" >&2
        return 1
    fi
}

@test "a layer whose bytes differ from its digest is refused and nothing is installed" {
    program="$(layer program usr/local/bin/aegis-runtime 'the build of that commit')"
    other="$(layer other usr/local/bin/aegis-runtime 'something else')"
    publish sha-abc1234 "$program"
    cp "$REG/blobs/${other#sha256:}" "$REG/blobs/${program#sha256:}"
    script="$(build_script)"
    run run_isolated "$script"
    assert_status 1
    assert_stderr_has "does not match its digest"
    [[ ! -e "$INSTALLED/aegis" ]]
}

@test "a commit with no published image stops the installer and nothing is installed" {
    script="$(build_script)"
    run run_isolated "$script"
    assert_status 1
    assert_stderr_has "sha-abc1234"
    [[ ! -e "$INSTALLED/aegis" ]]
}

@test "an image that does not hold the program is refused" {
    base="$(layer base etc/os-release 'NAME=test')"
    assets="$(layer assets app/assets/bootstrap.py 'pass')"
    publish sha-abc1234 "$base" "$assets"
    script="$(build_script)"
    run run_isolated "$script"
    assert_status 1
    assert_stderr_has "holds no /usr/local/bin/aegis-runtime"
    [[ ! -e "$INSTALLED/aegis" ]]
}

@test "a token answer that is no token is refused" {
    printf '<html>denied</html>' > "$REG/token"
    script="$(build_script)"
    run run_isolated "$script"
    assert_status 1
    [[ ! -e "$INSTALLED/aegis" ]]
}

@test "a whole commit and its first seven digits name the same image tag" {
    script="$(tag_script)"
    run run_isolated "$script" COMMIT=5cf9e101938b94ae63316aa7839570da7affe444
    assert_status 0
    assert_output_has "TAG=sha-5cf9e10"
    run run_isolated "$script" COMMIT=5cf9e10
    assert_status 0
    assert_output_has "TAG=sha-5cf9e10"
}

@test "what is not a commit is refused" {
    script="$(tag_script)"
    for given in 1.2.0-beta sha-5cf9e10 5cf9e 5CF9E10 latest; do
        run run_isolated "$script" COMMIT="$given"
        assert_status 1
        assert_stderr_has "AEGIS_COMMIT"
    done
}

@test "AEGIS_COMMIT without AEGIS_CLI_ONLY=1 stops before anything is installed" {
    run run_isolated "$INSTALL_SH" AEGIS_COMMIT=5cf9e10
    assert_status 1
    assert_stderr_has "AEGIS_CLI_ONLY=1"
    if [[ -e "$SUDO_LOG" || -e "$CURL_LOG" ]]; then
        echo "sudo or curl was called" >&2
        return 1
    fi
}

@test "AEGIS_COMMIT and AEGIS_VERSION together are refused" {
    run run_isolated "$INSTALL_SH" AEGIS_COMMIT=5cf9e10 AEGIS_VERSION=9.9.9-test AEGIS_CLI_ONLY=1
    assert_status 1
    assert_stderr_has "AEGIS_COMMIT and AEGIS_VERSION"
}

@test "without AEGIS_COMMIT the release is installed, with it the commit's build" {
    script="$WORK/choice.sh"
    {
        echo 'install_aegis_from_release() { echo "release"; }'
        # shellcheck disable=SC2016 # written into the script, expanded when it runs
        echo 'install_aegis_from_commit_build() { echo "build $1"; }'
        # The choice at step 3: from its `if` to the first `fi` at column 1.
        awk '
            $0 == "if [[ -n \"$COMMIT_BUILD_TAG\" ]]; then" { on = 1 }
            on { print }
            on && $0 == "fi" { done = 1; exit }
            END { if (!done) exit 1 }
        ' "$INSTALL_SH"
    } > "$script"
    run run_isolated "$script" COMMIT_BUILD_TAG=
    assert_status 0
    [[ "$output" == "release" ]]
    run run_isolated "$script" COMMIT_BUILD_TAG=sha-5cf9e10
    assert_status 0
    [[ "$output" == "build sha-5cf9e10" ]]
}
