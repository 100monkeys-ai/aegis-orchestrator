#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# Cargo loads no workspace of which one crate is missing, a crate that is only
# named by its path included. An image that copies the manifests one by one to
# keep its downloads cached must therefore name every one of them, and no
# workflow builds docker/Dockerfile.runtime. So its text is read here against
# the workspace's manifests.
#
# Read are the sources of each COPY, not where it puts them.

ROOT="$BATS_TEST_DIRNAME/../.."

# The folder of every member of the workspace, and of every crate one of them
# names by its path, relative to the repository's root.
workspace_crates() {
    local known=" " folder path
    local -a todo
    mapfile -t todo < <(sed -n '/^members = \[/,/^\]/s/^ *"\([^"]*\)".*/\1/p' "$ROOT/Cargo.toml")
    while [ "${#todo[@]}" -gt 0 ]; do
        folder="${todo[0]}"
        todo=("${todo[@]:1}")
        case "$known" in *" $folder "*) continue ;; esac
        known="$known$folder "
        echo "$folder"
        # A linked tree that was not fetched has no manifest to read.
        [ -f "$ROOT/$folder/Cargo.toml" ] || continue
        while read -r path; do
            todo+=("$(realpath -m --relative-to="$ROOT" "$ROOT/$folder/$path")")
        done < <(sed -n 's/^[A-Za-z0-9_-]* *= *{.*path = "\([^"]*\)".*/\1/p' "$ROOT/$folder/Cargo.toml")
    done
}

# The instructions of Dockerfile $1, one on a line, up to the one that runs $2.
instructions_before() {
    sed -e ':a' -e '/\\$/{' -e 'N' -e 's/\\\n/ /' -e 'ba' -e '}' "$1" |
        awk -v command="$2" '/^#/ { next } index($0, command) { exit } { print }'
}

# Whether a COPY among the instructions on stdin brings path $1 of the
# repository, by itself or with a folder it is in.
copies() {
    awk -v wanted="$1/" '
        $1 == "COPY" {
            for (i = 2; i < NF; i++) {
                from = $i
                if (from !~ /^aegis-orchestrator(\/|$)/) continue
                sub(/^aegis-orchestrator\/?/, "", from)
                sub(/\/$/, "", from)
                if (from == "" || index(wanted, from "/") == 1) found = 1
            }
        }
        END { exit !found }'
}

# Whether a RUN among the instructions on stdin makes the folder $1.
makes() {
    awk -v wanted="$1" '
        $1 == "RUN" && /mkdir -p/ {
            for (i = 2; i <= NF; i++) if ($i == wanted) found = 1
        }
        END { exit !found }'
}

@test "the workspace's crates are found, the ones named only by path too" {
    run workspace_crates
    [ "$status" -eq 0 ]
    for crate in cli orchestrator/core orchestrator/swarm sdks vendor/aegis-proto vendor/seal-protocol/rust; do
        grep -qxF "$crate" <<<"$output"
    done
}

@test "an image that runs cargo first copies every crate of the workspace" {
    images=0
    missing=0
    for file in "$ROOT"/docker/Dockerfile*; do
        grep -qE '^RUN .*cargo build' "$file" || continue
        images=$((images + 1))
        fetch="$(instructions_before "$file" 'cargo fetch')"
        build="$(instructions_before "$file" 'cargo build')"
        for crate in $(workspace_crates); do
            if ! copies "$crate/Cargo.toml" <<<"$fetch"; then
                echo "${file##*/}: $crate/Cargo.toml is not copied before cargo fetch"
                missing=1
            fi
            # Cargo refuses a manifest with no source beside it.
            if ! copies "$crate/src" <<<"$fetch" && ! makes "$crate/src" <<<"$fetch"; then
                echo "${file##*/}: $crate/src is neither copied nor made before cargo fetch"
                missing=1
            fi
            if ! copies "$crate/src" <<<"$build"; then
                echo "${file##*/}: $crate/src is not copied before cargo build"
                missing=1
            fi
        done
    done
    # Dockerfile.runtime at least, or nothing was read.
    [ "$images" -gt 0 ]
    [ "$missing" -eq 0 ]
}
