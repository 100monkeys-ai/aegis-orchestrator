#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# scripts/ci/download-checks.sh FILE...: every curl or wget that writes a
# download to a file is followed by a SHA-256 check of that file. Lines
# continued with a backslash are read as one command. A download is the `-o`,
# `-O`, `--output` or `--output-document` of a curl or wget, up to the first
# `|`, `;` or `&` after it. A check is a statement (split at `&&`, `;` and
# newlines) that names the downloaded file and runs `sha256sum -c`,
# `shasum -a 256 -c` or a `verify_*` function, later in the same command or in
# one of the next four. A checksum file itself (`*.sha256`, `SHA256SUMS*`,
# `*checksums.txt`) is the reference the check reads and needs none.
#
# Prints `file=<path>,line=<n>::<command>` for each download without a check
# and exits 1 when there is one.
set -euo pipefail

if [[ $# -eq 0 ]]; then
    echo "usage: download-checks.sh FILE..." >&2
    exit 2
fi

status=0
for file in "$@"; do
    awk -v file="$file" -v q="'" '
        function flush() {
            if (cur != "") { n++; cmd[n] = cur; at[n] = start; cur = "" }
        }
        BEGIN {
            out = "(^|[ \t])(-o|-O|--output|--output-document)([ \t]+|=)(\"[^\"]*\"|" q "[^" q "]*" q "|[^ \t;&|)]+)"
        }
        {
            line = $0
            if (cur == "") start = NR
            if (line ~ /\\[ \t]*$/) {
                sub(/\\[ \t]*$/, "", line)
                cur = cur line " "
                next
            }
            cur = cur line
            flush()
        }
        END {
            flush()
            bad = 0
            for (i = 1; i <= n; i++) {
                c = cmd[i]
                if (c ~ /^[ \t]*#/) continue
                rest = c
                while (match(rest, /(^|[^A-Za-z0-9_.-])(curl|wget)[ \t]/)) {
                    rest = substr(rest, RSTART + RLENGTH)
                    cut = length(rest) + 1
                    p = index(rest, "|"); if (p && p < cut) cut = p
                    p = index(rest, ";"); if (p && p < cut) cut = p
                    p = index(rest, "&"); if (p && p < cut) cut = p
                    seg = substr(rest, 1, cut - 1)
                    after = substr(rest, cut)
                    if (!match(seg, out)) continue
                    tok = substr(seg, RSTART, RLENGTH)
                    sub(/^[ \t]*(-o|-O|--output|--output-document)([ \t]+|=)/, "", tok)
                    gsub(/"/, "", tok)
                    gsub(q, "", tok)
                    if (tok == "-" || tok == "/dev/null") continue
                    if (tok ~ /\.sha256$/ || tok ~ /SHA256SUMS/ || tok ~ /checksums\.txt$/) continue
                    text = after
                    for (j = i + 1; j <= n && j <= i + 4; j++) text = text "\n" cmd[j]
                    gsub(/&&/, "\n", text)
                    gsub(/;/, "\n", text)
                    m = split(text, part, "\n")
                    ok = 0
                    for (k = 1; k <= m; k++) {
                        s = part[k]
                        if (index(s, tok) == 0) continue
                        if (s ~ /sha256sum[ \t]+(-[a-z-]+[ \t]+)*-c/ || s ~ /shasum[ \t]+-a[ \t]*256[ \t]+(-[a-z-]+[ \t]+)*-c/ || s ~ /verify_[a-z0-9_]+/) {
                            ok = 1
                            break
                        }
                    }
                    if (!ok) {
                        printf "file=%s,line=%d::%s\n", file, at[i], c
                        bad = 1
                    }
                }
            }
            exit bad
        }
    ' "$file" || status=1
done
exit "$status"
