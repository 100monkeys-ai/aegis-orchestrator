// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis workspace list|use`: the workspace the CLI acts in, the person's
//! own (`personal`) or a team's they are an active member of. A team's is
//! sent as `X-Tenant-Id` on every call; the orchestrator checks the
//! membership on each one, so a workspace the person has left is refused
//! there with its reason, never replaced by another.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements `aegis workspace` subcommands

use anyhow::{Context, Result};
use clap::Subcommand;
use colored::Colorize;
use serde::{Deserialize, Serialize};

use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum WorkspaceCommand {
    /// List your workspaces: your own and each team's you are a member of.
    List,
    /// Act in a workspace from now on: `personal`, or a team's slug, name
    /// or tenant id.
    Use {
        /// The workspace.
        name: String,
    },
}

/// A team the person is an active member of, as `GET /v1/colony/teams`
/// lists it.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct Team {
    pub slug: String,
    pub display_name: String,
    pub tenant_id: String,
    pub role: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct WorkspaceRow {
    name: String,
    tenant: String,
    role: String,
    selected: bool,
}

/// The rows `aegis workspace list` shows: personal, then each team by its
/// name, as Zaru shows it, beside its tenant id (a team's slug is its
/// tenant id, so it names nothing a person reads).
pub(crate) fn workspace_rows(teams: &[Team], selected: Option<&str>) -> Vec<WorkspaceRow> {
    let mut rows = vec![WorkspaceRow {
        name: "personal".to_string(),
        tenant: "your own".to_string(),
        role: "owner".to_string(),
        selected: selected.is_none(),
    }];
    rows.extend(teams.iter().map(|t| WorkspaceRow {
        name: t.display_name.clone(),
        tenant: t.tenant_id.clone(),
        role: t.role.clone(),
        selected: selected == Some(t.tenant_id.as_str()),
    }));
    rows
}

/// The text lines of `rows`, under a header; the selected one marked `*`.
pub(crate) fn render_rows(rows: &[WorkspaceRow]) -> Vec<String> {
    let width = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(9);
    let mut lines = vec![format!("  {:width$}  {:44}  ROLE", "WORKSPACE", "TENANT")];
    lines.extend(rows.iter().map(|row| {
        let mark = if row.selected { "*" } else { " " };
        format!(
            "{mark} {:width$}  {:44}  {}",
            row.name, row.tenant, row.role
        )
    }));
    lines
}

/// The workspace `selected` names, as a sentence reads it: "your personal
/// workspace", or "the team workspace `<name>`".
pub(crate) fn label_of(selected: Option<&str>, teams: &[Team]) -> String {
    match selected {
        None => "your personal workspace".to_string(),
        Some(tenant) => {
            let name = teams
                .iter()
                .find(|t| t.tenant_id == tenant)
                .map(|t| t.display_name.as_str())
                .unwrap_or(tenant);
            format!("the team workspace {name}")
        }
    }
}

/// The workspace the CLI acts in, as a sentence reads it.
pub(crate) async fn current_label(host: &str, port: u16) -> Result<String> {
    let selected = crate::auth::selected_workspace()?;
    if selected.is_none() {
        return Ok(label_of(None, &[]));
    }
    let teams = list_teams(host, port).await.unwrap_or_default();
    Ok(label_of(selected.as_deref(), &teams))
}

/// The workspace `name` names among `teams`: `None` for `personal`, else
/// the team's tenant id. A name that is none of them is refused with the
/// names there are.
pub(crate) fn resolve_workspace(name: &str, teams: &[Team]) -> Result<Option<String>> {
    if name == "personal" {
        return Ok(None);
    }
    teams
        .iter()
        .find(|t| t.slug == name || t.display_name == name || t.tenant_id == name)
        .map(|t| Some(t.tenant_id.clone()))
        .ok_or_else(|| {
            let mut names = vec!["personal".to_string()];
            names.extend(teams.iter().map(|t| t.display_name.clone()));
            anyhow::anyhow!(
                "{name:?} is not one of your workspaces: {}.",
                names.join(", ")
            )
        })
}

async fn list_teams(host: &str, port: u16) -> Result<Vec<Team>> {
    // The teams are the person's own list, read in their own workspace.
    let key = crate::auth::require_key().await?;
    let client = crate::daemon::DaemonClient::new(host, port)?.with_auth(key);
    let response = client
        .request(
            reqwest::Method::GET,
            format!("{}/v1/colony/teams", client.base_url()),
        )
        .send()
        .await
        .context("Failed to read your teams")?;
    let status = response.status();
    let body: serde_json::Value = response.json().await.unwrap_or(serde_json::Value::Null);
    if !status.is_success() {
        anyhow::bail!(
            "Your teams could not be read ({status}): {}",
            crate::daemon::seal_client::refusal_sentence(&body)
        );
    }
    serde_json::from_value(body.get("teams").cloned().unwrap_or_default())
        .context("Failed to read your teams")
}

pub async fn handle_command(
    command: WorkspaceCommand,
    host: &str,
    port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    if matches!(command, WorkspaceCommand::Use { .. }) {
        crate::auth::needs_stored_session("aegis workspace use")?;
    }
    let teams = list_teams(host, port).await?;
    match command {
        WorkspaceCommand::List => {
            let selected = crate::auth::selected_workspace()?;
            let rows = workspace_rows(&teams, selected.as_deref());
            if output_format.is_structured() {
                return render_serialized(output_format, &rows);
            }
            for line in render_rows(&rows) {
                println!("{line}");
            }
            Ok(())
        }
        WorkspaceCommand::Use { name } => {
            let workspace = resolve_workspace(&name, &teams)?;
            crate::auth::set_workspace(workspace.clone())?;
            let label = label_of(workspace.as_deref(), &teams);
            println!("{} Acting in {}.", "✓".green(), label.cyan());
            // Each workspace keeps its own profile: the one chosen there
            // applies, and a workspace with none says so.
            if let Some(session) = crate::auth::active_profile()? {
                if let Some(notice) =
                    crate::auth::switch_notice(&session, workspace.as_deref(), &label)
                {
                    println!("{notice}");
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn teams() -> Vec<Team> {
        vec![Team {
            slug: "100monkeys".to_string(),
            display_name: "100monkeys.ai".to_string(),
            tenant_id: "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d".to_string(),
            role: "owner".to_string(),
        }]
    }

    #[test]
    fn personal_is_the_persons_own_workspace() {
        assert_eq!(resolve_workspace("personal", &teams()).unwrap(), None);
    }

    #[test]
    fn a_team_is_named_by_slug_name_or_tenant() {
        for name in [
            "100monkeys",
            "100monkeys.ai",
            "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d",
        ] {
            assert_eq!(
                resolve_workspace(name, &teams()).unwrap().as_deref(),
                Some("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d"),
                "{name}"
            );
        }
    }

    /// A team is listed by its name, as Zaru shows it, beside its id
    /// (finding F2: both columns showed the id).
    #[test]
    fn a_team_is_listed_by_its_name_beside_its_id() {
        let mut team = teams();
        team[0].slug = team[0].tenant_id.clone();
        let tenant = team[0].tenant_id.clone();
        let rows = workspace_rows(&team, Some(&tenant));
        assert_eq!(rows[1].name, "100monkeys.ai");
        assert_eq!(rows[1].tenant, tenant);
        assert!(rows[1].selected && !rows[0].selected);
        let lines = render_rows(&rows);
        let line = lines
            .iter()
            .find(|l| l.contains(&tenant))
            .expect("the team's line");
        assert!(line.starts_with("* 100monkeys.ai"), "{line}");
        assert_eq!(line.matches(&tenant).count(), 1, "{line}");
    }

    #[test]
    fn the_workspace_is_named_in_a_sentence_by_its_name() {
        assert_eq!(label_of(None, &teams()), "your personal workspace");
        assert_eq!(
            label_of(Some("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d"), &teams()),
            "the team workspace 100monkeys.ai"
        );
    }

    #[test]
    fn a_workspace_the_person_is_not_in_is_refused_with_the_ones_they_are() {
        let refused = resolve_workspace("someone-elses", &teams())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("personal") && refused.contains("100monkeys.ai"),
            "{refused}"
        );
    }
}
