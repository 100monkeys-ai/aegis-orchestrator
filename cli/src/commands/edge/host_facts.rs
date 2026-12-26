// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge host-facts`: read this host's facts and print them (ADR-157
//! D10). What is asked, `groups` and `units` as `host.facts` takes them,
//! arrives on standard input.
//!
//! This is how a hub reads a spoke: it ships its own executable for the
//! read, as for an apply, so a spoke answers what an edge daemon answers.

use anyhow::{Context, Result};
use clap::Args;
use serde_json::Value;
use tokio::io::AsyncReadExt;

#[derive(Debug, Args)]
pub struct HostFactsArgs {}

/// The facts the request in `input` (JSON) asks for.
pub async fn read_input(input: &[u8]) -> Result<Value> {
    let asked: Value = serde_json::from_slice(input).context("the request is not JSON")?;
    crate::daemon::edge_facts::read(&asked)
        .await
        .map_err(anyhow::Error::msg)
}

pub async fn run(_: HostFactsArgs) -> Result<()> {
    let mut input = Vec::new();
    tokio::io::stdin()
        .read_to_end(&mut input)
        .await
        .context("read the request from standard input")?;
    println!("{}", read_input(&input).await?);
    Ok(())
}
