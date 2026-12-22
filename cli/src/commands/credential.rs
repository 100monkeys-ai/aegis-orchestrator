// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Credential management commands for the AEGIS CLI
//!
//! Manages provider credential bindings (API keys and OAuth tokens) through the
//! daemon API.
//!
//! A stored key is read from `--from-file` or piped standard input only:
//! never from an argument, where the shell history and the process list
//! would hold it, and never from a terminal, where it would be echoed
//! (ITEM-100; the same rule as `aegis secret write`).
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements `aegis credential` subcommands

use anyhow::Result;
use clap::Subcommand;
use colored::Colorize;
use serde::Serialize;
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use aegis_orchestrator_core::domain::secrets::SensitiveString;

use crate::daemon::DaemonClient;
use crate::output::{render_serialized, OutputFormat};

/// Top-level `aegis credential` subcommands.
#[derive(Subcommand)]
pub enum CredentialCommand {
    /// Store a provider API key as a credential binding. The key is read
    /// from --from-file, or from standard input when it is piped; never
    /// from an argument or a terminal.
    Store {
        /// Provider name (e.g. openai, anthropic)
        #[arg(long, value_name = "NAME")]
        provider: String,

        /// Human-readable label for this binding
        #[arg(long, value_name = "LABEL")]
        label: String,

        /// Scope: "personal" or "team:&lt;uuid&gt;"
        #[arg(long, value_name = "SCOPE", default_value = "personal")]
        scope: String,

        /// A file holding the API key (one trailing newline is dropped).
        #[arg(long, value_name = "FILE")]
        from_file: Option<PathBuf>,
    },

    /// Initiate an OAuth authorization flow for a provider
    Connect {
        /// Provider name (e.g. github, google)
        #[arg(long, value_name = "NAME")]
        provider: String,

        /// OAuth redirect URI (must be registered with the provider)
        #[arg(long, value_name = "URI")]
        redirect_uri: String,
    },

    /// List all credential bindings accessible to the current identity
    List,

    /// Show details for a specific credential binding
    Get {
        /// Credential binding ID
        #[arg(value_name = "ID")]
        id: String,
    },

    /// Remove an OAuth credential binding (alias for delete with OAuth context)
    Disconnect {
        /// Credential binding ID
        #[arg(value_name = "ID")]
        id: String,
    },

    /// Delete a credential binding permanently
    Delete {
        /// Credential binding ID
        #[arg(value_name = "ID")]
        id: String,
    },

    /// Manage access grants on a credential binding
    Grant {
        #[command(subcommand)]
        command: GrantCommand,
    },
}

/// Subcommands for `aegis credential grant`.
#[derive(Subcommand)]
pub enum GrantCommand {
    /// Grant a credential binding to an agent, workflow, or all agents
    Add {
        /// Credential binding ID to grant access on
        #[arg(value_name = "BINDING_ID")]
        binding_id: String,

        /// Grant target type: "agent", "workflow", or "all_agents"
        #[arg(long, value_name = "TYPE")]
        target_type: String,

        /// Target UUID (required for agent/workflow target types)
        #[arg(long, value_name = "UUID")]
        target_id: Option<String>,

        /// Human identifier for the granting principal (for audit purposes)
        #[arg(long, value_name = "STRING")]
        granted_by: Option<String>,
    },

    /// List grants on a credential binding
    List {
        /// Credential binding ID
        #[arg(value_name = "BINDING_ID")]
        binding_id: String,
    },

    /// Revoke a specific grant from a credential binding
    Revoke {
        /// Credential binding ID
        #[arg(value_name = "BINDING_ID")]
        binding_id: String,

        /// Grant ID to revoke
        #[arg(value_name = "GRANT_ID")]
        grant_id: String,
    },
}

pub async fn handle_command(
    command: CredentialCommand,
    _config_path: Option<PathBuf>,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let client = crate::auth::api_client(host, port).await?;

    match command {
        CredentialCommand::Store {
            provider,
            label,
            scope,
            from_file,
        } => {
            let stdin = std::io::stdin();
            let terminal = stdin.is_terminal();
            let value = read_key(from_file.as_deref(), &mut stdin.lock(), terminal)?;
            store_credential(&provider, &label, &scope, &value, &client, output_format).await
        }

        CredentialCommand::Connect {
            provider,
            redirect_uri,
        } => connect_oauth(&provider, &redirect_uri, &client, output_format).await,

        CredentialCommand::List => list_credentials(&client, output_format).await,

        CredentialCommand::Get { id } => get_credential(&id, &client, output_format).await,

        CredentialCommand::Disconnect { id } | CredentialCommand::Delete { id } => {
            delete_credential(&id, &client, output_format).await
        }

        CredentialCommand::Grant { command } => match command {
            GrantCommand::Add {
                binding_id,
                target_type,
                target_id,
                granted_by,
            } => {
                add_grant(
                    &binding_id,
                    &target_type,
                    target_id.as_deref(),
                    granted_by.as_deref(),
                    &client,
                    output_format,
                )
                .await
            }
            GrantCommand::List { binding_id } => {
                list_grants(&binding_id, &client, output_format).await
            }
            GrantCommand::Revoke {
                binding_id,
                grant_id,
            } => revoke_grant(&binding_id, &grant_id, &client, output_format).await,
        },
    }
}

// ── Output structs ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct CredentialMutationOutput {
    id: String,
    status: &'static str,
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// The key `aegis credential store` stores: the file's contents (one trailing
/// newline dropped), else standard input when it is not a terminal. Never an
/// argument; a terminal is refused, since what is typed there is echoed.
pub(crate) fn read_key(
    from_file: Option<&Path>,
    stdin: &mut dyn Read,
    stdin_is_terminal: bool,
) -> Result<SensitiveString> {
    if from_file.is_none() && stdin_is_terminal {
        anyhow::bail!(
            "Give the key on standard input (e.g. `aegis credential store --provider P --label L < key.txt`) or with --from-file; it is never read from an argument or typed at a terminal, where it would be echoed."
        );
    }
    crate::commands::secret::read_value(from_file, stdin, stdin_is_terminal)
}

async fn store_credential(
    provider: &str,
    label: &str,
    scope: &str,
    value: &SensitiveString,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    let body = client
        .store_api_key(provider, label, Some(scope), value.expose())
        .await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    let id = body
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("<unknown>");
    println!(
        "{}",
        format!("✓ Credential stored for provider '{provider}' (id: {id})").green()
    );
    Ok(())
}

async fn connect_oauth(
    provider: &str,
    redirect_uri: &str,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    let body = client.initiate_oauth(provider, redirect_uri).await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    let auth_url = body
        .get("authorization_url")
        .and_then(|v| v.as_str())
        .unwrap_or("<url not returned by server>");
    let state = body
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("<state not returned by server>");

    println!("{}", "OAuth flow initiated.".cyan());
    println!("{:16} {}", "Authorization URL:".dimmed(), auth_url.bold());
    println!("{:16} {}", "State:".dimmed(), state);
    println!();
    println!(
        "{}",
        "Visit the URL above to authorize access. The callback is handled by the web UI.".dimmed()
    );
    Ok(())
}

async fn list_credentials(client: &DaemonClient, output_format: OutputFormat) -> Result<()> {
    let body = client.list_credentials().await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
    Ok(())
}

async fn get_credential(
    id: &str,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    let body = client.get_credential(id).await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
    Ok(())
}

async fn delete_credential(
    id: &str,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    client.delete_credential(id).await?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &CredentialMutationOutput {
                id: id.to_string(),
                status: "deleted",
            },
        );
    }

    println!("{}", format!("✓ Credential '{id}' deleted").green());
    Ok(())
}

async fn add_grant(
    binding_id: &str,
    target_type: &str,
    target_id: Option<&str>,
    granted_by: Option<&str>,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    let body = client
        .add_credential_grant(binding_id, target_type, target_id, granted_by)
        .await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    let grant_id = body
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or("<unknown>");
    println!(
        "{}",
        format!("✓ Grant '{grant_id}' added to credential '{binding_id}'").green()
    );
    Ok(())
}

async fn list_grants(
    binding_id: &str,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    let body = client.list_credential_grants(binding_id).await?;

    if output_format.is_structured() {
        return render_serialized(output_format, &body);
    }

    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
    Ok(())
}

async fn revoke_grant(
    binding_id: &str,
    grant_id: &str,
    client: &DaemonClient,
    output_format: OutputFormat,
) -> Result<()> {
    client.revoke_credential_grant(binding_id, grant_id).await?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &serde_json::json!({
                "binding_id": binding_id,
                "grant_id": grant_id,
                "status": "revoked"
            }),
        );
    }

    println!(
        "{}",
        format!("✓ Grant '{grant_id}' revoked from credential '{binding_id}'").green()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: CredentialCommand,
    }

    /// A stored key is never an argument, where the shell history and the
    /// process list would keep it (ITEM-100; `aegis secret write` already
    /// refuses one, DEC-78 D6).
    #[test]
    fn a_stored_key_is_never_an_argument() {
        for args in [
            vec![
                "x",
                "store",
                "--provider",
                "openai",
                "--label",
                "l",
                "--value",
                "sk-123",
            ],
            vec![
                "x",
                "store",
                "--provider",
                "openai",
                "--label",
                "l",
                "sk-123",
            ],
        ] {
            assert!(
                Cli::try_parse_from(args.iter().copied()).is_err(),
                "a key was accepted as an argument: {args:?}"
            );
        }
        let piped = ["x", "store", "--provider", "openai", "--label", "l"];
        assert!(Cli::try_parse_from(piped).is_ok());
        let file = [
            "x",
            "store",
            "--provider",
            "openai",
            "--label",
            "l",
            "--from-file",
            "k",
        ];
        assert!(Cli::try_parse_from(file).is_ok());
    }

    #[test]
    fn the_key_comes_from_the_file_or_piped_standard_input_never_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("k");
        std::fs::write(&file, "sk-from-file\n").unwrap();
        let mut empty: &[u8] = b"";
        assert_eq!(
            read_key(Some(&file), &mut empty, true).unwrap().expose(),
            "sk-from-file"
        );
        let mut piped: &[u8] = b"sk-from-stdin\n";
        assert_eq!(
            read_key(None, &mut piped, false).unwrap().expose(),
            "sk-from-stdin"
        );
        let mut typed: &[u8] = b"sk-typed";
        let refused = read_key(None, &mut typed, true).unwrap_err().to_string();
        assert!(refused.contains("aegis credential store"), "{refused}");
        assert!(refused.contains("--from-file"), "{refused}");
        let mut nothing: &[u8] = b"\n";
        assert!(read_key(None, &mut nothing, false).is_err());
    }
}
