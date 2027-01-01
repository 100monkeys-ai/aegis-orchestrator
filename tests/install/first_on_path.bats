#!/usr/bin/env bats
# SPDX-License-Identifier: AGPL-3.0-only
# Copyright 2026 100monkeys.ai
#
# install.sh says when the aegis a shell finds first is not the one it has
# just installed: an older one would be run in its place. The function is cut
# out of install.sh by its own text.

load install_helpers

setup() {
    harness_setup
    INSTALLED="$WORK/installed/aegis"
    mkdir -p "$WORK/installed"
    printf '#!%s\n' "$BASH_BIN" > "$INSTALLED"
    chmod +x "$INSTALLED"
}

teardown() {
    harness_teardown
}

saying_script() {
    local script="$WORK/saying.sh"
    {
        echo 'CYAN=""; BOLD=""; RESET=""'
        installer_line 'info()'
        awk '
            $0 == "say_which_aegis_runs() {" { on = 1 }
            on { print }
            on && $0 == "}" { done = 1; exit }
            END { if (!done) exit 1 }
        ' "$INSTALL_SH" || return 1
        echo "AEGIS_BIN_PATH=\"$INSTALLED\""
        echo 'say_which_aegis_runs'
        echo 'echo "said"'
    } > "$script" || return 1
    printf '%s\n' "$script"
}

@test "another aegis that the shell finds first is named" {
    printf '#!%s\n' "$BASH_BIN" > "$SHIM/aegis"
    chmod +x "$SHIM/aegis"
    script="$(saying_script)"
    run run_isolated "$script"
    assert_status 0
    assert_output_has "$SHIM/aegis"
    assert_output_has "$INSTALLED"
}

@test "nothing is said when the shell finds the installed aegis" {
    ln -s "$INSTALLED" "$SHIM/aegis"
    script="$(saying_script)"
    run run_isolated "$script"
    assert_status 0
    [[ "$output" == "said" ]]
}

@test "an installed aegis that is not on PATH is given by its whole path" {
    script="$(saying_script)"
    run run_isolated "$script"
    assert_status 0
    assert_output_has "$INSTALLED"
    assert_output_has "PATH"
}

@test "the installer says it once the program is installed" {
    after="$(awk '$0 == "    install_aegis_from_release" { on = 1; next } on' "$INSTALL_SH")"
    [[ "$after" == "fi"$'\n'"say_which_aegis_runs"* ]]
}
