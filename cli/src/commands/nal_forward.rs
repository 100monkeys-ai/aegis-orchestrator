// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis nal-forward`: the network layer's sidecar on a host-process node
//! (AEGIS ADR-169 D8, Amended 2026-12-19). The orchestrator starts it in its
//! own published image on a run's networks; it forwards each connection to
//! the orchestrator's core over the run directory's Unix sockets and exits
//! when the core closes its control socket at the run's end.

use std::path::PathBuf;

use anyhow::Context;
use clap::Args;

/// Arguments of `aegis nal-forward`.
#[derive(Debug, Args)]
pub struct NalForwardArgs {
    /// The run directory holding the core's `control` and `conn` sockets.
    #[arg(default_value = aegis_orchestrator_core::infrastructure::network_layer::forwarder::SIDECAR_RUN_DIR)]
    pub run_dir: PathBuf,
}

pub async fn run(args: NalForwardArgs) -> anyhow::Result<()> {
    aegis_orchestrator_core::infrastructure::network_layer::forwarder::run(&args.run_dir)
        .await
        .with_context(|| format!("nal-forward on {}", args.run_dir.display()))
}
