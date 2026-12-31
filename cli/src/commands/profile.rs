// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis profile list|show|use|clear`: the profile the CLI's tool calls
//! name. A profile is made in Zaru, under Settings, Profiles; the CLI
//! chooses one of the person's, by name or id, and names it in every tool
//! call's `_meta.profile`, where the orchestrator admits only the tools the
//! profile allows. On an API-key session the key's own profile governs, and
//! a chosen one only narrows it.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements `aegis profile` subcommands

use anyhow::{Context, Result};
use clap::Subcommand;
use colored::Colorize;
use serde::Serialize;

use crate::auth::{ChosenProfile, ListedProfile, LoginKind};
use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    /// List your profiles in the workspace you act in.
    List,
    /// Show the profile the CLI's calls name.
    Show,
    /// Name a profile in every tool call from now on, by its name or id;
    /// `--none` names none.
    Use {
        /// The profile's name or id.
        #[arg(required_unless_present = "none", conflicts_with = "none")]
        name: Option<String>,
        /// Name no profile: the account's defaults apply (or, on an API-key
        /// session, the key's own profile).
        #[arg(long)]
        none: bool,
    },
    /// Name no profile from now on; the same as `aegis profile use --none`.
    Clear,
}

#[derive(Debug, Serialize)]
struct ProfileRow {
    id: uuid::Uuid,
    name: String,
    selected: bool,
}

/// The person's profiles in the workspace they act in (`GET /v1/profiles`),
/// read with their device session.
async fn list_profiles(host: &str, port: u16) -> Result<Vec<ListedProfile>> {
    let client = crate::auth::api_client(host, port).await?;
    let response = client
        .request(
            reqwest::Method::GET,
            format!("{}/v1/profiles", client.base_url()),
        )
        .send()
        .await
        .context("Failed to read your profiles")?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        anyhow::bail!(
            "Your profiles could not be read ({status}): {}",
            crate::daemon::seal_client::refusal_sentence(&body)
        );
    }
    serde_json::from_value(body.get("profiles").cloned().unwrap_or_default())
        .context("Failed to read your profiles")
}

/// The profile `named` names: looked up among the person's profiles on a
/// device session; on an API-key session, which cannot read them, an id
/// only, checked by the orchestrator on each call.
async fn choose(named: &str, host: &str, port: u16) -> Result<ChosenProfile> {
    let login = crate::auth::active_profile()?
        .map(|p| p.login)
        .ok_or_else(|| anyhow::anyhow!("Not authenticated. Run 'aegis auth login'."))?;
    match login {
        LoginKind::Device => crate::auth::resolve_profile(named, &list_profiles(host, port).await?),
        LoginKind::ApiKey => match uuid::Uuid::parse_str(named) {
            Ok(id) => Ok(ChosenProfile { id, name: None }),
            Err(_) => anyhow::bail!(
                "An API-key session cannot read your profiles by name: name the profile by its id, as Zaru shows it under Settings, Profiles."
            ),
        },
    }
}

pub async fn handle_command(
    command: ProfileCommand,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        ProfileCommand::Use { .. } => crate::auth::needs_stored_session("aegis profile use")?,
        ProfileCommand::Clear => crate::auth::needs_stored_session("aegis profile clear")?,
        ProfileCommand::List | ProfileCommand::Show => {}
    }
    match command {
        ProfileCommand::List => {
            let selected = crate::auth::selected_profile()?.map(|p| p.id);
            let rows: Vec<ProfileRow> = list_profiles(host, port)
                .await?
                .into_iter()
                .map(|p| ProfileRow {
                    selected: Some(p.id) == selected,
                    id: p.id,
                    name: p.name,
                })
                .collect();
            if output_format.is_structured() {
                return render_serialized(output_format, &rows);
            }
            if rows.is_empty() {
                println!(
                    "No profiles in this workspace. Make one in Zaru, under Settings, Profiles."
                );
            }
            for row in rows {
                let mark = if row.selected { "*" } else { " " };
                println!("{mark} {:36}  {}", row.id, row.name);
            }
            Ok(())
        }
        ProfileCommand::Show => {
            let chosen = crate::auth::selected_profile()?;
            if output_format.is_structured() {
                return render_serialized(output_format, &chosen);
            }
            println!(
                "Profile: {}",
                chosen
                    .as_ref()
                    .map(ChosenProfile::label)
                    .unwrap_or_else(|| crate::commands::status::NO_PROFILE.to_string())
            );
            Ok(())
        }
        ProfileCommand::Use { name: None, .. } | ProfileCommand::Clear => {
            crate::auth::set_profile(None)?;
            println!(
                "{} Calls name no profile: {}.",
                "✓".green(),
                crate::commands::status::NO_PROFILE
            );
            Ok(())
        }
        ProfileCommand::Use {
            name: Some(named), ..
        } => {
            let chosen = choose(&named, host, port).await?;
            let label = chosen.label();
            crate::auth::set_profile(Some(chosen))?;
            println!("{} Calls name profile {}.", "✓".green(), label.cyan());
            Ok(())
        }
    }
}
