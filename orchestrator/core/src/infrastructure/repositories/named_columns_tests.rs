// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Every query names the columns it reads
//!
//! PgBouncer keeps a statement prepared on its connections to PostgreSQL and
//! gives it to every client that sends the same text, the daemon of the next
//! release included. A statement that asks for every column answers
//! differently once a migration adds one, and PostgreSQL then refuses it
//! ("cached plan must not change result type") until PgBouncer closes the
//! connection. A statement that names its columns goes on.

use std::path::Path;

use sqlx::postgres::PgPoolOptions;

use super::test_db::TestDb;
use super::PostgresCredentialBindingRepository;
use crate::domain::credential::CredentialBindingRepository;
use crate::domain::shared_kernel::TenantId;

#[tokio::test]
async fn a_listing_goes_on_when_the_next_release_adds_a_column() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let tenant = TenantId::for_consumer_user("named-columns").unwrap();
    PostgresCredentialBindingRepository::new(db.pool.clone())
        .find_by_tenant(&tenant)
        .await
        .expect("the release before the migration lists");

    db.apply("ALTER TABLE credential_bindings ADD COLUMN of_the_next_release TEXT")
        .await
        .expect("the next release's migration");

    // The next release's daemon: a pool of its own, through the same PgBouncer.
    let next = PgPoolOptions::new()
        .max_connections(1)
        .connect_with((*db.pool.connect_options()).clone())
        .await
        .expect("connect as the next release");
    let listed = PostgresCredentialBindingRepository::new(next.clone())
        .find_by_tenant(&tenant)
        .await;
    next.close().await;
    db.drop().await;
    listed.expect("the next release lists");
}

#[test]
fn no_query_asks_for_every_column() {
    let every_column =
        regex::Regex::new(r"(?i)\b(SELECT|RETURNING)\s+(DISTINCT\s+)?([a-z_]\w*\.)?\*").unwrap();
    let core = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut read = 0;
    let mut found = Vec::new();
    for source in [core.join("src"), core.join("../../cli/src")] {
        for file in walkdir::WalkDir::new(source) {
            let file = file.expect("a source file").into_path();
            if file.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            read += 1;
            let text = std::fs::read_to_string(&file).expect("read a source file");
            for hit in every_column.find_iter(&text) {
                let line = text[..hit.start()].matches('\n').count() + 1;
                found.push(format!("{}:{line}", file.display()));
            }
        }
    }
    assert!(read > 500, "only {read} source files were read");
    assert!(
        found.is_empty(),
        "these queries ask for every column:\n{}",
        found.join("\n")
    );
}
