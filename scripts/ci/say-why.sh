#!/usr/bin/env bash
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# Run a command and, when it fails, write its errors as annotations of the job,
# which can be read without opening the step's log. Usage:
#
#   scripts/ci/say-why.sh compiler|formatter|tests <title> <command> [argument...]
#
#   compiler   each `error` line of rustc, clippy, rustdoc or cargo, with the
#              file and line it names and the source lines shown there
#   formatter  each place rustfmt would change, with the lines it would change,
#              and what it could not read
#   tests      the names of the failed tests, the file and line each panicked
#              at, how a test program ended that was cut off and in which
#              test, and compile errors; nothing that a test printed
#
# The command's output passes through unchanged, and its exit code is this
# script's own. An error without a place in the source gives only its first
# line: what follows a linker's error is its command and its environment.
#
# GitHub shows ten error annotations of a step at most, one of them its own on
# the exit code, and cuts off a long one. These limits are from memory, nothing
# in this repository states them. So several errors share an annotation, there
# are eight at most, and each says how many errors were left out. A later step
# that runs the same command with SAY_WHY_SKIP=8 tells the next eight.
set -euo pipefail

kind="${1:-}"
title="${2:-}"
case "$kind" in
  compiler | formatter | tests) ;;
  *)
    echo "usage: $0 compiler|formatter|tests <title> <command> [argument...]" >&2
    exit 2
    ;;
esac
if [ "$#" -lt 3 ]; then
  echo "$0: no command to run" >&2
  exit 2
fi
shift 2

log="$(mktemp)"
trap 'rm -f "$log"' EXIT

# The errors in $log, as annotations. Colours are taken out first.
annotate() {
  sed -E 's/\x1b\[[0-9;]*m//g; s/\r$//' "$log" |
    awk -v kind="$kind" -v title="$title" -v code="$code" -v root="$PWD/" \
      -v skip="${SAY_WHY_SKIP:-0}" '
      BEGIN {
        most_parts = skip + 8
        part_size = 3500
        entry_size = 1000
        source_lines = 12
        part = 1
      }

      function escaped(s) {
        gsub(/%/, "%25", s)
        gsub(/\r/, "%0D", s)
        gsub(/\n/, "%0A", s)
        return s
      }

      function add(line) {
        if (entry == "") {
          entry = substr(line, 1, entry_size)
        } else if (!cut && length(entry) + length(line) > entry_size) {
          entry = entry "\n  (cut)"
          cut = 1
        } else if (!cut) {
          entry = entry "\n" line
        }
      }

      function finish() {
        if (entry != "" && !(entry in seen)) {
          seen[entry] = 1
          found++
          if (!full && length(text[part]) + length(entry) > part_size) {
            if (part == most_parts) full = 1
            else part++
          }
          if (full) left++
          else text[part] = text[part] "\n" entry
        }
        entry = ""
        cut = placed = hunk = 0
      }

      # What scripts/ci/run-tests.sh puts before a line.
      kind == "tests" { sub(/^ *[a-z]+ \| /, "") }

      kind == "tests" && /^test .* \.\.\. FAILED$/ {
        finish()
        sub(/^test /, "")
        sub(/ \.\.\. FAILED$/, "")
        add($0)
        finish()
        next
      }

      # What the panic says stands on the lines after it, and is not told.
      kind == "tests" && /^thread .* panicked at [^ ]+:[0-9]+:[0-9]+:$/ {
        finish()
        sub(/^thread .* panicked at /, "panicked at ")
        sub(/:$/, "")
        add($0)
        finish()
        next
      }

      # A program that was cut off: the test, as the runtime names it or as
      # scripts/ci/run-tests.sh found it, and how cargo saw it end.
      kind == "tests" && /^(thread .* has overflowed its stack|cut off in [^ ]+ (by signal [A-Z0-9]+|with exit code [0-9]+|after [0-9]+ s))$/ {
        finish()
        sub(/ \([0-9]+\) has overflowed/, " has overflowed")
        add($0)
        finish()
        next
      }
      kind == "tests" && /^ *process didn.t exit successfully: .*\((signal: [0-9]+, SIG[A-Z0-9]+: [A-Za-z ]+|exit status: [0-9]+)\)$/ {
        finish()
        sub(/^.*\//, "")
        gsub(/`/, "")
        add($0)
        finish()
        next
      }

      /^error(\[E[0-9]+\])?: / {
        finish()
        if ($0 ~ /^error: aborting due to /) next
        if (kind == "tests" && $0 !~ /^error(\[E|: could not compile |: test failed, to rerun )/) next
        add($0)
        next
      }

      kind == "formatter" && /^Diff in / {
        finish()
        if (index($0, "Diff in " root) == 1) $0 = "Diff in " substr($0, length("Diff in " root) + 1)
        add($0)
        hunk = 1
        next
      }
      hunk {
        if ($0 ~ /^[-+]/) add($0)
        next
      }

      /^$/ { finish() }
      entry != "" && !placed && /^ *--> / {
        add($0)
        placed = 1
        next
      }
      entry != "" && placed && placed <= source_lines {
        add($0)
        placed++
      }

      END {
        finish()
        name = escaped(title)
        gsub(/:/, "%3A", name)
        gsub(/,/, "%2C", name)
        head = title " ended with exit code " code
        if (found) head = head ": " found " found"
        else text[1] = "\nNo line of its output says why; the log of the step has all of it."
        if (left) head = head ", " left " left out here"
        for (i = skip + 1; i <= part; i++) {
          of = part > 1 ? ", part " i " of " part : ""
          print "::error title=" name "::" escaped(head of "." text[i])
        }
      }'
}

code=0
"$@" 2>&1 | tee "$log" || code="${PIPESTATUS[0]}"
if [ "$code" -ne 0 ]; then
  # On a line of its own, also when the output ended in the middle of one.
  echo
  annotate || echo "::error::$title failed, and its errors could not be read; the step's log has them"
fi
exit "$code"
