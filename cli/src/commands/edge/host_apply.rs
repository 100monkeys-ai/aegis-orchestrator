// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge host-apply`: apply a host state read from standard input and
//! print `host.apply`'s report (ADR-157 D10).
//!
//! This is how a hub applies a state on a spoke: it ships its own executable
//! to the spoke for the apply and runs this command there, so the spoke runs
//! the same resource implementations as an edge daemon's `host.apply`. The
//! state arrives on standard input, never in arguments a process list shows.

use anyhow::{Context, Result};
use clap::Args;
use serde_json::Value;
use tokio::io::AsyncReadExt;

#[derive(Debug, Args)]
pub struct HostApplyArgs {
    /// Report what would change, and change nothing.
    #[arg(long)]
    pub check: bool,
}

/// The report of applying the state in `input` (JSON).
pub async fn apply_input(input: &[u8], check: bool) -> Result<Value> {
    let state: Value = serde_json::from_slice(input).context("the state is not JSON")?;
    Ok(crate::daemon::edge_apply_lock::apply(&state, check).await)
}

pub async fn run(args: HostApplyArgs) -> Result<()> {
    let mut input = Vec::new();
    tokio::io::stdin()
        .read_to_end(&mut input)
        .await
        .context("read the state from standard input")?;
    let report = apply_input(&input, args.check).await?;
    println!("{report}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_state_on_standard_input_is_applied_by_the_same_resources_as_host_apply() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("motd");
        let input = serde_json::json!({ "resources": [
            { "id": "motd", "kind": "file", "path": path, "content": "hi\n" },
        ]})
        .to_string();

        let planned = apply_input(input.as_bytes(), true).await.unwrap();
        assert_eq!(planned["changed"], 1, "{planned}");
        assert!(!path.exists(), "check mode changed nothing");

        let applied = apply_input(input.as_bytes(), false).await.unwrap();
        assert_eq!(applied["changed"], 1);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hi\n");
        let again = apply_input(input.as_bytes(), false).await.unwrap();
        assert_eq!(again["changed"], 0, "a second apply changes nothing");
    }
}
