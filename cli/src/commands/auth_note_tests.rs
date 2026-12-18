// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A browser sign-in says what it is for (security-audits/018): `aegis auth
//! login --note`, by default "aegis CLI on <host>, <date>". After signing
//! in, the CLI records its session with that note, so it is listed in Zaru
//! under Connected clients and can be revoked there.

use clap::Parser;

use super::*;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: AuthCommand,
}

#[test]
fn login_takes_a_note() {
    let parsed = Cli::try_parse_from(["aegis", "login", "--note", "release laptop"]).unwrap();
    match parsed.command {
        AuthCommand::Login { note, .. } => assert_eq!(note.as_deref(), Some("release laptop")),
        _ => panic!("a login"),
    }
    let parsed = Cli::try_parse_from(["aegis", "login"]).unwrap();
    assert!(matches!(
        parsed.command,
        AuthCommand::Login { note: None, .. }
    ));
    assert!(
        Cli::try_parse_from(["aegis", "login", "--api-key", "--note", "x"]).is_err(),
        "an API key has its own name in Zaru"
    );
}

#[test]
fn a_sign_in_with_no_note_says_which_host_and_when() {
    let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
    assert_eq!(
        session_note(None, "build-01", day).unwrap(),
        "aegis CLI on build-01, 2026-12-16"
    );
    assert_eq!(
        session_note(Some("  release laptop "), "build-01", day).unwrap(),
        "release laptop"
    );
    assert!(
        session_note(Some("   "), "build-01", day).is_err(),
        "a blank note is refused before the browser opens"
    );
}

#[tokio::test]
async fn after_signing_in_the_cli_records_its_session_with_the_note() {
    let mut server = mockito::Server::new_async().await;
    let recorded = server
        .mock("POST", "/v1/mcp-connections/cli-sessions")
        .match_header("authorization", "Bearer access-token-example")
        .match_body(mockito::Matcher::Json(
            serde_json::json!({"note": "aegis CLI on build-01, 2026-12-16"}),
        ))
        .with_status(200)
        .with_body(r#"{"id":"00000000-0000-4000-8000-000000000001","kind":"cli"}"#)
        .create_async()
        .await;
    record_session(
        &server.url(),
        "access-token-example",
        "aegis CLI on build-01, 2026-12-16",
    )
    .await
    .expect("recorded");
    recorded.assert_async().await;
}

#[tokio::test]
async fn a_refused_record_is_an_error_that_says_so() {
    let mut server = mockito::Server::new_async().await;
    let _refused = server
        .mock("POST", "/v1/mcp-connections/cli-sessions")
        .with_status(403)
        .with_body(r#"{"error":"not_a_cli_session"}"#)
        .create_async()
        .await;
    let err = record_session(&server.url(), "access-token-example", "a note")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("403"), "{err}");
}
