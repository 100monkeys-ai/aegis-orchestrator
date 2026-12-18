// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis db query --file Q.sql`: run a read-only SQL file in the team
//! workspace the CLI acts in, against the database whose read-only URL the
//! team's store holds at `planetscale/pgq-reader`, field `url`
//! (`POST /v1/db/query`).
//!
//! The query runs inside the orchestrator. The CLI sends the file and
//! prints the rows it is answered with; it never holds the URL.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Subcommand;
use serde::Deserialize;

use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum DbCommand {
    /// Run a read-only SQL file in the team workspace you act in, and print
    /// its rows. The file is one statement; it runs in a read-only
    /// transaction with a 30-second timeout, and at most 5000 rows are
    /// answered.
    Query {
        /// The SQL file.
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct ResultSet {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

#[derive(Debug, Deserialize, serde::Serialize)]
struct Answer {
    results: Vec<ResultSet>,
    truncated: bool,
}

/// The lines a query's rows print as: each row's values joined by `|`, a
/// NULL as nothing, as `psql -At` prints them.
fn render_rows(answer: &Answer) -> Vec<String> {
    answer
        .results
        .iter()
        .flat_map(|set| set.rows.iter())
        .map(|row| {
            row.iter()
                .map(|v| v.as_deref().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

pub async fn handle_command(
    command: DbCommand,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        DbCommand::Query { file } => {
            let sql = std::fs::read_to_string(&file)
                .with_context(|| format!("Failed to read {}", file.display()))?;
            let client = crate::auth::api_client(host, port).await?;
            let response = client
                .request(
                    reqwest::Method::POST,
                    format!("{}/v1/db/query", client.base_url()),
                )
                .json(&serde_json::json!({ "sql": sql }))
                .send()
                .await
                .context("Failed to send the query")?;
            let status = response.status();
            let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
            if !status.is_success() {
                let sentence = body
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| crate::daemon::seal_client::refusal_sentence(&body));
                anyhow::bail!("The query was refused ({status}): {sentence}");
            }
            let answer: Answer =
                serde_json::from_value(body).context("Failed to read the query's answer")?;
            if output_format.is_structured() {
                return render_serialized(output_format, &answer);
            }
            for line in render_rows(&answer) {
                println!("{line}");
            }
            if answer.truncated {
                eprintln!("(cut at 5000 rows)");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_print_as_psql_unaligned_with_null_as_nothing() {
        let answer: Answer = serde_json::from_value(serde_json::json!({
            "results": [
                { "columns": ["a", "b", "c"], "rows": [["1", null, "x"]] },
                { "columns": ["n"], "rows": [["1"], ["2"]] }
            ],
            "truncated": false
        }))
        .unwrap();
        assert_eq!(render_rows(&answer), ["1||x", "1", "2"]);
    }
}
