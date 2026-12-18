#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# No image is pulled from Docker Hub. An anonymous pull from docker.io is
# rate limited, and on 2026-12-16 it refused the runtime image's
# `FROM ubuntu:24.04` twice ("too many requests", then "unable to retrieve
# auth token"), so main's image was neither built nor deployed; the same
# outage refused CI's postgres service containers. Every image names its
# registry in full: public.ecr.aws/docker/library/<image> serves the Docker
# Official Images anonymously, with the same digests.
#
# An image reference passes when it is `scratch`, an earlier stage, an
# `${ARG}` its Dockerfile declares, or names a registry host (its first path
# component holds a `.` or a `:`, or is `localhost`) other than docker.io. A
# short name such as `ubuntu:24.04` resolves to docker.io and is refused.
#
# Checked:
# - every Dockerfile `FROM`, and the default of every `ARG` whose name holds
#   IMAGE or BASE;
# - every `image:` in a YAML file (a workflow's service or job container, the
#   stack's runtime registry, a built-in workflow's step), where a template
#   (`${{ }}`, `{{ }}`) is checked only for the literal it falls back to
#   (`{{{default input.x "REF"}}}`), and the `default:` of every input whose
#   name ends in `image`;
# - every Rust `const` whose name ends in IMAGE: the images the core pulls
#   on its own (the git step's, EXECUTE_CODE's, the CLI's).
#
# In:  the files to check as arguments (a `.yml`/`.yaml` read as YAML, an
#      `.rs` as Rust, any other as a Dockerfile); none checks every
#      Dockerfile* and Containerfile* under the current directory (target/,
#      worktrees/, node_modules/ and .git/ excluded), every
#      .github/workflows/*.yml, every cli/templates/**/*.yaml and every .rs
#      under orchestrator/ and cli/. cli/templates/stack/docker-compose.yml,
#      the local stack `aegis init` writes, is not checked yet: its Ollama
#      has no registry but Docker Hub, and its move is its own change.
# Out: one ::error:: line per refused reference, naming file and line; exit
#      1 if there is any, 0 otherwise.
set -euo pipefail

# Whether REF names a registry other than Docker Hub.
qualified() {
    local ref="$1" host
    [[ "$ref" == */* ]] || return 1
    host="${ref%%/*}"
    [[ "$host" == *.* || "$host" == *:* || "$host" == localhost ]] || return 1
    case "$host" in
        docker.io | index.docker.io | registry-1.docker.io | registry.hub.docker.com) return 1 ;;
    esac
    return 0
}

refused=0

# check FILE LINE WHAT REF: refuse REF unless qualified.
check() {
    qualified "$4" && return 0
    local ref="${4#docker.io/}"
    echo "::error file=$1,line=$2::$3 $4 is not a fully qualified image off docker.io; name its registry, e.g. public.ecr.aws/docker/library/${ref#library/}"
    refused=1
}

check_yaml() {
    local file="$1" label="$1" n=0 line image indent key_indent=-1
    while IFS= read -r line || [[ -n "$line" ]]; do
        n=$((n + 1))
        line="${line%$'\r'}"
        [[ "$line" =~ ^([[:space:]]*) ]] && indent=${#BASH_REMATCH[1]}
        if [[ "$line" =~ ^[[:space:]]*(-[[:space:]]+)?image:[[:space:]]*[\"\']?([^\"\'[:space:]#][^\"\'#]*[^\"\'[:space:]#]|[^\"\'[:space:]#]) ]]; then
            image="${BASH_REMATCH[2]}"
            # A template names its image elsewhere, or falls back to a literal.
            # shellcheck disable=SC2016
            if [[ "$image" == *'${{'* || "$image" == *'{{'* ]]; then
                if [[ "$line" =~ default[[:space:]]+[^[:space:]]+[[:space:]]+\"([^\"]+)\" ]]; then
                    check "$label" "$n" "image: falls back to" "${BASH_REMATCH[1]}"
                fi
                continue
            fi
            check "$label" "$n" "image:" "$image"
            continue
        fi
        # An input whose name ends in image, and its default.
        if [[ "$line" =~ ^[[:space:]]*[A-Za-z0-9_]*image:[[:space:]]*$ ]]; then
            key_indent=$indent
            continue
        fi
        if ((key_indent >= 0)); then
            if [[ -n "${line//[[:space:]]/}" ]] && ((indent <= key_indent)); then
                key_indent=-1
            elif [[ "$line" =~ ^[[:space:]]*default:[[:space:]]*[\"\']?([^\"\'[:space:]#]+) ]]; then
                check "$label" "$n" "the default image" "${BASH_REMATCH[1]}"
            fi
        fi
    done <"$file"
}

check_rust() {
    local file="$1" label="$1" n=0 line
    while IFS= read -r line || [[ -n "$line" ]]; do
        n=$((n + 1))
        if [[ "$line" =~ const[[:space:]]+([A-Z0-9_]*IMAGE):[[:space:]]*\&(\'static[[:space:]]+)?str[[:space:]]*=[[:space:]]*\"([^\"]*)\" ]]; then
            check "$label" "$n" "const ${BASH_REMATCH[1]} =" "${BASH_REMATCH[3]}"
        fi
    done <"$file"
}

check_dockerfile() {
    local file="$1" label="$1" n=0 line keyword name value image i
    local -A args=() stages=()
    while IFS= read -r line || [[ -n "$line" ]]; do
        n=$((n + 1))
        line="${line%$'\r'}"
        read -r -a word <<<"$line"
        [[ ${#word[@]} -ge 2 ]] || continue
        keyword="${word[0]^^}"
        if [[ "$keyword" == ARG ]]; then
            name="${word[1]%%=*}"
            args[$name]=1
            if [[ "${word[1]}" == *=* && ("${name^^}" == *IMAGE* || "${name^^}" == *BASE*) ]]; then
                value="${word[1]#*=}"
                value="${value//\"/}"
                if ! qualified "$value"; then
                    echo "::error file=$label,line=$n::ARG $name defaults to '$value', which is not a fully qualified image off docker.io"
                    refused=1
                fi
            fi
        elif [[ "$keyword" == FROM ]]; then
            i=1
            while [[ "${word[$i]:-}" == --* ]]; do i=$((i + 1)); done
            image="${word[$i]:-}"
            if [[ "${word[$((i + 1))]:-}" =~ ^[Aa][Ss]$ && -n "${word[$((i + 2))]:-}" ]]; then
                stages[${word[$((i + 2))],,}]=1
            fi
            [[ "$image" == scratch || -n "${stages[${image,,}]:-}" ]] && continue
            if [[ "$image" =~ ^\$\{?([A-Za-z_][A-Za-z0-9_]*)\}?$ ]]; then
                if [[ -z "${args[${BASH_REMATCH[1]}]:-}" ]]; then
                    echo "::error file=$label,line=$n::FROM $image names an ARG this file does not declare"
                    refused=1
                fi
                continue
            fi
            check "$label" "$n" "FROM" "$image"
        fi
    done <"$file"
}

files=("$@")
if [[ ${#files[@]} -eq 0 ]]; then
    mapfile -t files < <(find . \( -path ./target -o -path ./worktrees -o -path ./.git -o -path '*/node_modules' \) -prune -o \
        -type f \( -name 'Dockerfile*' -o -name 'Containerfile*' \) -print | sort)
    for dir in .github/workflows cli/templates; do
        [[ -d "$dir" ]] || continue
        mapfile -t -O "${#files[@]}" files < <(find "$dir" -path cli/templates/stack/docker-compose.yml -prune -o -type f \( -name '*.yml' -o -name '*.yaml' \) -print | sort)
    done
    for dir in orchestrator cli; do
        [[ -d "$dir" ]] || continue
        mapfile -t -O "${#files[@]}" files < <(find "$dir" -path '*/target' -prune -o -type f -name '*.rs' -print | sort)
    done
fi

for file in "${files[@]}"; do
    case "$file" in
        *.yml | *.yaml) check_yaml "$file" ;;
        *.rs) check_rust "$file" ;;
        *) check_dockerfile "$file" ;;
    esac
done

exit "$refused"
