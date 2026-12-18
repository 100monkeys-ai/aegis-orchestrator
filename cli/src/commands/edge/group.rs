// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge group ls|create|set-pinned|rm`. Listing reads the REST
//! surface; every change runs its `aegis.edge.group.*` tool over a SEAL
//! session in the workspace named with `--workspace` (ADR-157: every
//! action runs through SEAL). The caller of `create` is the group's
//! creator, as the session attests it.
use anyhow::Result;
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::client::EdgeApiClient;
use super::spoke::{refused, session};
use crate::daemon::seal_client::SealSession;

#[derive(Debug, Subcommand)]
pub enum GroupCommand {
    Ls,
    Create {
        name: String,
        #[arg(long)]
        selector: String,
    },
    SetPinned {
        id: String,
        #[arg(long)]
        members: Vec<String>,
    },
    Rm {
        id: String,
    },
}

#[derive(Debug, Deserialize, Serialize)]
struct GroupView {
    id: String,
    name: String,
    selector: aegis_orchestrator_core::domain::edge::EdgeSelector,
    pinned_members: Vec<String>,
    created_by: String,
    created_at: String,
}

/// The tool a change runs and its arguments; `None` for a listing.
fn change(cmd: GroupCommand) -> Result<Option<(&'static str, Value)>> {
    Ok(match cmd {
        GroupCommand::Ls => None,
        GroupCommand::Create { name, selector } => {
            let selector = match super::selector::parse(&selector)? {
                aegis_orchestrator_core::domain::edge::EdgeTarget::Selector(s) => s,
                _ => anyhow::bail!("create requires a selector expression (tags=, labels=, ...)"),
            };
            Some((
                "aegis.edge.group.create",
                json!({ "name": name, "selector": selector, "pinned_members": [] }),
            ))
        }
        GroupCommand::SetPinned { id, members } => Some((
            "aegis.edge.group.update",
            json!({ "group_id": id, "pinned_members": members }),
        )),
        GroupCommand::Rm { id } => Some(("aegis.edge.group.delete", json!({ "group_id": id }))),
    })
}

/// Run the change `cmd` on `session`; the tool's answer.
pub(crate) async fn act(session: &SealSession, cmd: GroupCommand) -> Result<Value> {
    let (tool, arguments) =
        change(cmd)?.ok_or_else(|| anyhow::anyhow!("a listing changes nothing"))?;
    let answer = session.call_tool(tool, arguments).await?;
    refused(tool, &answer)?;
    Ok(answer)
}

pub async fn run(cmd: GroupCommand, host: &str, port: u16) -> Result<()> {
    if let GroupCommand::Ls = cmd {
        let groups: Vec<GroupView> = EdgeApiClient::for_session(host, port)
            .await?
            .get("/v1/edge/groups")
            .await?;
        println!("{}", serde_json::to_string_pretty(&groups)?);
        return Ok(());
    }
    let workspace = crate::auth::explicit_workspace("aegis edge group")?;
    let answer = act(&session(host, port, workspace).await?, cmd).await?;
    match answer.get("group") {
        Some(group) => println!("{}", serde_json::to_string_pretty(group)?),
        None => println!("deleted"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn echo(tool: &str, args: &Value) -> Value {
        json!({"tool": tool, "arguments": args})
    }

    #[tokio::test]
    async fn group_changes_run_the_group_tools_never_the_rest_routes() {
        let (seen, session) = super::super::seal_fake::session(echo).await;
        act(
            &session,
            GroupCommand::Create {
                name: "gpus".into(),
                selector: "tags=gpu".into(),
            },
        )
        .await
        .unwrap();
        act(
            &session,
            GroupCommand::SetPinned {
                id: "g-1".into(),
                members: vec!["n-1".into()],
            },
        )
        .await
        .unwrap();
        act(&session, GroupCommand::Rm { id: "g-1".into() })
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
        let names: Vec<_> = seen.calls.iter().map(|c| c["name"].clone()).collect();
        assert_eq!(
            names,
            vec![
                "aegis.edge.group.create",
                "aegis.edge.group.update",
                "aegis.edge.group.delete"
            ]
        );
        let create = &seen.calls[0]["arguments"];
        assert_eq!(create["name"], "gpus");
        assert_eq!(create["pinned_members"], json!([]));
        assert!(create["selector"].is_object(), "{create}");
        assert!(
            create.get("created_by").is_none(),
            "the caller is the creator"
        );
        assert_eq!(
            seen.calls[1]["arguments"],
            json!({"group_id": "g-1", "pinned_members": ["n-1"]})
        );
        assert_eq!(seen.calls[2]["arguments"], json!({"group_id": "g-1"}));
    }

    #[tokio::test]
    async fn a_group_without_a_selector_expression_is_refused_before_any_call() {
        let (seen, session) = super::super::seal_fake::session(echo).await;
        let refused = act(
            &session,
            GroupCommand::Create {
                name: "one".into(),
                selector: "all".into(),
            },
        )
        .await;
        assert!(refused.is_err());
        assert!(seen.lock().unwrap().calls.is_empty());
    }
}
