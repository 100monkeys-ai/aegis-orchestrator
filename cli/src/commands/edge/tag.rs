// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use anyhow::Result;
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use super::client::EdgeApiClient;

#[derive(Debug, Subcommand)]
pub enum TagCommand {
    Add { node_id: String, tags: Vec<String> },
    Rm { node_id: String, tags: Vec<String> },
}

#[derive(Serialize)]
struct PatchHost {
    #[serde(skip_serializing_if = "Option::is_none")]
    add_tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    remove_tags: Option<Vec<String>>,
}

/// Subset of the orchestrator's `EdgeHostView` response that this command
/// needs — only `tags` is consumed for the user-facing summary.
#[derive(Deserialize)]
struct EdgeHostResponse {
    tags: Vec<String>,
}

pub async fn run(cmd: TagCommand) -> Result<()> {
    let client = EdgeApiClient::from_env()?;
    match cmd {
        TagCommand::Add { node_id, tags } => {
            let body = PatchHost {
                add_tags: Some(tags),
                remove_tags: None,
            };
            let updated: EdgeHostResponse = client
                .patch(&format!("/v1/edge/hosts/{node_id}"), &body)
                .await?;
            println!("tags: {}", updated.tags.join(","));
        }
        TagCommand::Rm { node_id, tags } => {
            let body = PatchHost {
                add_tags: None,
                remove_tags: Some(tags),
            };
            let updated: EdgeHostResponse = client
                .patch(&format!("/v1/edge/hosts/{node_id}"), &body)
                .await?;
            println!("tags: {}", updated.tags.join(","));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn host(_: &str, args: &Value) -> Value {
        json!({"host": {"node_id": args["node_id"], "tags": ["gpu", "eu"]}})
    }

    #[tokio::test]
    async fn tagging_a_host_runs_the_host_update_tool_never_the_rest_route() {
        let (seen, session) = super::super::seal_fake::session(host).await;
        let added = act(
            &session,
            TagCommand::Add {
                node_id: "n-1".into(),
                tags: vec!["gpu".into()],
            },
        )
        .await
        .unwrap();
        assert_eq!(added, vec!["gpu", "eu"]);
        act(
            &session,
            TagCommand::Rm {
                node_id: "n-1".into(),
                tags: vec!["old".into()],
            },
        )
        .await
        .unwrap();
        let seen = seen.lock().unwrap();
        assert!(seen.rest.is_empty(), "a REST route was called: {:?}", seen.rest);
        assert_eq!(seen.calls[0]["name"], "aegis.edge.host.update");
        assert_eq!(
            seen.calls[0]["arguments"],
            json!({"node_id": "n-1", "add_tags": ["gpu"]})
        );
        assert_eq!(
            seen.calls[1]["arguments"],
            json!({"node_id": "n-1", "remove_tags": ["old"]})
        );
    }

    #[tokio::test]
    async fn a_refused_tag_change_is_an_error() {
        fn refuse(tool: &str, _: &Value) -> Value {
            json!({"tool": tool, "error": "Not found."})
        }
        let (_, session) = super::super::seal_fake::session(refuse).await;
        let refused = act(
            &session,
            TagCommand::Add {
                node_id: "n-1".into(),
                tags: vec!["gpu".into()],
            },
        )
        .await
        .unwrap_err();
        assert!(refused.to_string().contains("Not found."), "{refused}");
    }
}
