// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge enroll` reads its token from standard input. The tests run the
//! command itself with `--dry-run`, which decodes the token and contacts
//! nobody.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use base64::Engine;

const ENDPOINT: &str = "relay.example.com:443";

/// A token with the claims the command reads, signed by nobody.
fn token() -> String {
    let part = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let claims = format!(
        r#"{{"sub":"host-1","tid":"tenant-a","cep":"{ENDPOINT}","aud":"edge-enrollment","iss":"test","jti":"6f1c1f0e-6c0e-4c50-9b0e-0d8f7f3a1b11","exp":9999999999,"nbf":0}}"#
    );
    format!(
        "{}.{}.{}",
        part(b"{\"alg\":\"none\"}"),
        part(claims.as_bytes()),
        part(b"sig")
    )
}

/// Run `aegis edge enroll --dry-run` with `extra` arguments and `input` on
/// standard input.
fn enroll(home: &Path, extra: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aegis"))
        .args(["edge", "enroll", "--dry-run", "--state-dir"])
        .arg(home.join("state"))
        .args(extra)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start aegis");
    // The command may refuse its arguments and end before it reads.
    let _ = child
        .stdin
        .take()
        .expect("piped input")
        .write_all(input.as_bytes());
    child.wait_with_output().expect("aegis ends")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn the_token_is_read_from_standard_input() {
    let home = tempfile::tempdir().unwrap();
    let out = enroll(home.path(), &[], &format!("{}\n", token()));
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains(ENDPOINT),
        "the plan names the token's endpoint: {}",
        text(&out.stdout)
    );
}

#[test]
fn a_token_among_the_arguments_is_refused() {
    let home = tempfile::tempdir().unwrap();
    // A good token on the input too, so only the argument can be the reason.
    let out = enroll(home.path(), &[&token()], &token());
    assert!(
        !out.status.success(),
        "a process list shows arguments, so the token must not be one"
    );
}

/// A whole command line pasted where the token belongs has a token's three
/// parts, so without a check of its own it would be taken for one.
#[test]
fn a_pasted_command_line_is_refused_and_says_what_to_paste() {
    let home = tempfile::tempdir().unwrap();
    let out = enroll(
        home.path(),
        &[],
        &format!("aegis edge enroll {}\n", token()),
    );
    assert!(!out.status.success());
    let refusal = text(&out.stderr);
    assert!(refusal.contains("only the token"), "{refusal}");
    assert!(!refusal.contains(&token()), "the refusal repeats the token");
}

#[test]
fn an_empty_input_is_refused_and_says_what_to_do() {
    let home = tempfile::tempdir().unwrap();
    let out = enroll(home.path(), &["--non-interactive"], "\n");
    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("standard input"),
        "{}",
        text(&out.stderr)
    );
}
