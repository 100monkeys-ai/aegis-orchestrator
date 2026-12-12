// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::Result;
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use super::client::EdgeApiClient;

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

#[derive(Serialize)]
struct CreateGroupBody {
    name: String,
    selector: aegis_orchestrator_core::domain::edge::EdgeSelector,
    pinned_members: Vec<String>,
    created_by: String,
}

#[derive(Serialize)]
struct PatchGroupBody {
    pinned_members: Vec<String>,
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

pub async fn run(cmd: GroupCommand) -> Result<()> {
    let client = EdgeApiClient::from_env()?;
    match cmd {
        GroupCommand::Ls => {
            let groups: Vec<GroupView> = client.get("/v1/edge/groups").await?;
            println!("{}", serde_json::to_string_pretty(&groups)?);
        }
        GroupCommand::Create { name, selector } => {
            let target = super::selector::parse(&selector)?;
            let sel = match target {
                aegis_orchestrator_core::domain::edge::EdgeTarget::Selector(s) => s,
                _ => {
                    return Err(anyhow::anyhow!(
                        "create requires a selector expression (tags=, labels=, ...)"
                    ))
                }
            };
            let body = CreateGroupBody {
                name,
                selector: sel,
                pinned_members: vec![],
                created_by: std::env::var("AEGIS_OPERATOR_SUB").unwrap_or_else(|_| "cli".into()),
            };
            let group: GroupView = client.post("/v1/edge/groups", &body).await?;
            println!("{}", serde_json::to_string_pretty(&group)?);
        }
        GroupCommand::SetPinned { id, members } => {
            let body = PatchGroupBody {
                pinned_members: members,
            };
            let group: GroupView = client
                .patch(&format!("/v1/edge/groups/{id}"), &body)
                .await?;
            println!("{}", serde_json::to_string_pretty(&group)?);
        }
        GroupCommand::Rm { id } => {
            client.delete(&format!("/v1/edge/groups/{id}")).await?;
            println!("deleted");
        }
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
        assert!(seen.rest.is_empty(), "a REST route was called: {:?}", seen.rest);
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
        assert!(create.get("created_by").is_none(), "the caller is the creator");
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
