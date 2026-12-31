// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge host-run`: run one command or one checkout on this host and
//! print its answer (ADR-157 clause 29). What is asked arrives on standard
//! input, in one line; nothing of it is an argument, so a command's secrets
//! are in no process list.
//!
//! This is how a hub runs a command on a spoke whose own edge is away: it
//! ships its own executable for it, as for an apply. The hub holds standard
//! input open while the command runs; its end stops the command.

use anyhow::{Context, Result};
use clap::Args;
use serde_json::Value;
use tokio::sync::oneshot;

#[derive(Debug, Args)]
pub struct HostRunArgs {}

pub async fn run(_: HostRunArgs) -> Result<()> {
    let (asked_tx, asked_rx) = oneshot::channel::<std::io::Result<String>>();
    let (gone_tx, gone_rx) = oneshot::channel::<()>();
    // A thread of its own reads standard input: a read that waits there
    // would hold the runtime back when this command is done.
    std::thread::spawn(move || {
        use std::io::{BufRead, Read};
        let mut input = std::io::stdin().lock();
        let mut line = String::new();
        let read = input.read_line(&mut line).map(|_| line);
        let _ = asked_tx.send(read);
        let mut rest = [0u8; 1024];
        while matches!(input.read(&mut rest), Ok(more) if more > 0) {}
        drop(gone_tx);
    });
    let line = asked_rx
        .await
        .context("standard input was not read")?
        .context("read the request from standard input")?;
    let asked: Value = serde_json::from_str(&line).context("the request is not JSON")?;
    let gone = async move {
        let _ = gone_rx.await;
    };
    let ran = crate::daemon::edge_host_run::run(&asked, gone)
        .await
        .map_err(anyhow::Error::msg)?;
    println!("{}", serde_json::to_string(&ran)?);
    Ok(())
}
