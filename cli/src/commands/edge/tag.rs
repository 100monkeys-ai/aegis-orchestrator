// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge tag add|rm`: change an edge host's tags through the
//! `aegis.edge.host.update` tool over a SEAL session in the workspace named
//! with `--workspace` (ADR-157: every action runs through SEAL).
use anyhow::Result;
use clap::Subcommand;
use serde_json::{json, Value};

use super::spoke::{refused, session};
use crate::daemon::seal_client::SealSession;

const TOOL: &str = "aegis.edge.host.update";

#[derive(Debug, Subcommand)]
pub enum TagCommand {
    Add { node_id: String, tags: Vec<String> },
    Rm { node_id: String, tags: Vec<String> },
}

/// Run `cmd` on `session`; the host's tags after the change.
pub(crate) async fn act(session: &SealSession, cmd: TagCommand) -> Result<Vec<String>> {
    let arguments = match cmd {
        TagCommand::Add { node_id, tags } => json!({ "node_id": node_id, "add_tags": tags }),
        TagCommand::Rm { node_id, tags } => json!({ "node_id": node_id, "remove_tags": tags }),
    };
    let answer = session.call_tool(TOOL, arguments).await?;
    refused(TOOL, &answer)?;
    Ok(answer["host"]["tags"]
        .as_array()
        .map(|tags| {
            tags.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default())
}

pub async fn run(cmd: TagCommand, host: &str, port: u16) -> Result<()> {
    let workspace = crate::auth::explicit_workspace("aegis edge tag")?;
    let tags = act(&session(host, port, workspace).await?, cmd).await?;
    println!("tags: {}", tags.join(","));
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
        assert!(
            seen.rest.is_empty(),
            "a REST route was called: {:?}",
            seen.rest
        );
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
