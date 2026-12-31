// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge token refresh` — degenerate same-key rotation per ADR-117
//! §"Key & token rotation". Reuses the `RotateEdgeKey` RPC with
//! `new_public_key == current_public_key` to obtain a fresh
//! `NodeSecurityToken` without rolling the underlying Ed25519 identity.
//!
//! The orchestrator-side application service explicitly permits same-key
//! rotations (see `application/edge/rotate_edge_key.rs`); the dual-signature
//! requirement is satisfied trivially by signing the challenge with the same
//! key that signs the outer envelope.

use anyhow::Result;
use chrono::Utc;
use clap::Subcommand;

use super::{grpc, keys};

#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Re-attest with the controller using the same Ed25519 keypair to get a
    /// fresh `NodeSecurityToken`. Reuses the `RotateEdgeKey` RPC with
    /// `new_public_key == old_public_key`.
    Refresh {
        /// Override the local edge state directory (default: `~/.aegis/edge`).
        #[arg(long)]
        state_dir: Option<std::path::PathBuf>,
    },
}

pub async fn run(cmd: TokenCommand) -> Result<()> {
    match cmd {
        TokenCommand::Refresh { state_dir } => {
            let state_dir = state_dir.unwrap_or_else(grpc::default_state_dir);
            let exp = refresh_in(&state_dir).await?;
            println!("Token refreshed. Expires at {exp}.");
            Ok(())
        }
    }
}

/// Fetch a fresh node security token and write it to `state_dir`, answering
/// its expiry. The daemon calls this on its own schedule (ADR-157 D1), and
/// a running daemon's next reconnect reads the new token.
pub async fn refresh_in(state_dir: &std::path::Path) -> Result<String> {
    // A host that is not enrolled is told so, and nothing is written.
    grpc::load_node_security_token(state_dir)?;
    let _held = keys::hold(state_dir).await?;
    refresh_held(state_dir).await
}

/// [`refresh_in`] for a caller that has the [`keys::hold`] on `state_dir`.
pub(super) async fn refresh_held(state_dir: &std::path::Path) -> Result<String> {
    let state_dir = state_dir.to_path_buf();
    let token = grpc::load_node_security_token(&state_dir)?;
    let node_id = grpc::node_id_from_token(&token)?;
    let endpoint = grpc::load_controller_endpoint(&state_dir)?;

    // Same-key: pass the same SigningKey as both old and new — the orchestrator
    // accepts this as a token-only refresh.
    let mut answer = match grpc::load_signing_key(&state_dir) {
        Ok(key) => keys::ask(&endpoint, &key, &key, &node_id, &token).await,
        Err(e) => Err(e),
    };
    // A rotation may not be confirmed yet: then the controller may know this
    // host by the other key.
    let mut confirmed = false;
    if answer.is_err() {
        if let Ok(Some(next)) = keys::next_key(&state_dir) {
            if let Ok(taken) = keys::ask(&endpoint, &next, &next, &node_id, &token).await {
                keys::keep(&state_dir, &next)?;
                confirmed = true;
                answer = Ok(taken);
            }
        }
    }
    let (resp, offered) = answer?;

    grpc::atomic_write_secret(
        &state_dir.join("node.token"),
        resp.node_security_token.as_bytes(),
    )?;
    // Otherwise the file stays for the next rotation, which removes it.
    if confirmed {
        keys::forget_next_key(&state_dir);
    }
    super::pinned_keys::take_at_renewal(&state_dir, offered.as_deref());
    keys::prune_archive(&state_dir);

    Ok(resp
        .expires_at
        .and_then(|ts| chrono::DateTime::<Utc>::from_timestamp(ts.seconds, 0))
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "unknown".to_string()))
}
