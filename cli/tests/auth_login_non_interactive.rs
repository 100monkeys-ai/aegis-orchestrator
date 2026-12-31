// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis auth login --non-interactive` never waits for a person: with no
//! session it exits non-zero and says how to sign in (ADR-093 SD4).

use std::process::{Command, Stdio};

#[test]
fn a_non_interactive_sign_in_with_no_session_exits_non_zero() {
    let home = tempfile::tempdir().expect("a home with no session");
    let out = Command::new(env!("CARGO_BIN_EXE_aegis"))
        .args(["auth", "login", "--non-interactive"])
        .env("HOME", home.path())
        .env_remove("AEGIS_KEY")
        .env_remove("AEGIS_ENV")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .expect("aegis runs");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("Run 'aegis auth login'"), "{said}");
    assert!(
        !said.contains("Authenticating with"),
        "the browser sign-in was started: {said}"
    );
}
