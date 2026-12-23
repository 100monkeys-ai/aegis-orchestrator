#!/usr/bin/env bats
# Copyright (c) 2026 100monkeys.ai
# SPDX-License-Identifier: AGPL-3.0
#
# scripts/ci/start-seaweedfs.sh with a container engine and a curl that only
# record their calls.

setup() {
  # Not $BATS_TEST_TMPDIR, which the bats of CI's ubuntu-22.04 (1.2.1) lacks.
  dir="$(mktemp -d)"
  export CALLS="$dir/calls"
  mkdir "$dir/bin"
  cat >"$dir/bin/engine" <<'SH'
#!/usr/bin/env bash
[ "$1" = run ] && echo "run $4" >>"$CALLS"
exit 0
SH
  cat >"$dir/bin/curl" <<'SH'
#!/usr/bin/env bash
echo "ask ${*: -1}" >>"$CALLS"
echo '{"fid":"1,01"}'
SH
  chmod +x "$dir"/bin/*
  export PATH="$dir/bin:$PATH"
}

teardown() {
  rm -rf "$dir"
}

# Pipeline run 51312711811: both filers were started at once, both found no
# `filemeta` table and created it, and PostgreSQL refused the second ("duplicate
# key value violates unique constraint pg_type_typname_nsp_index"), so no test
# ran.
@test "the second filer is started only once the first one answers" {
  run "$BATS_TEST_DIRNAME/../../scripts/ci/start-seaweedfs.sh" engine 127.0.0.1 5432 t
  [ "$status" -eq 0 ]
  run cat "$CALLS"
  [ "${lines[2]}" = "run t-filer-8888" ]
  [ "${lines[3]}" = "ask http://127.0.0.1:8888/?pretty=y" ]
  [ "${lines[4]}" = "run t-filer-8889" ]
  [ "${lines[5]}" = "ask http://127.0.0.1:8889/?pretty=y" ]
}
