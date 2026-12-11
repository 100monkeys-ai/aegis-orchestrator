// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge ring declare|list`: a workspace's hub rings (ADR-157 Update
//! R1 to R6), through the `aegis.edge.ring.*` tools over a SEAL session in
//! the workspace. Declaring names the workspace explicitly with
//! `--workspace`; it never falls back to the stored choice.

use anyhow::Result;
use clap::Subcommand;
use serde_json::{json, Map, Value};

use super::spoke::{refused, session};
use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum RingCommand {
    /// Declare a hub ring over the workspace's hubs, in ring order: each
    /// member is reached by the one before it, the first by the last.
    /// Refused unless every member is already a spoke of every other
    /// member's hub.
    Declare {
        /// A name unique among the workspace's rings.
        #[arg(long)]
        name: String,
        /// A hub edge's node id, in ring order (repeat for each member).
        #[arg(long = "member", required = true)]
        members: Vec<String>,
        /// Seconds a member's hub is down before its predecessor reaches it.
        #[arg(long)]
        grace_seconds: Option<u32>,
        /// Seconds a hub is back before it reaches its member again.
        #[arg(long)]
        hold_seconds: Option<u32>,
    },
    /// List the workspace's rings, with each member's live state and hub.
    List,
}

/// The arguments `aegis.edge.ring.declare` takes for `command`.
pub fn declare_arguments(command: &RingCommand) -> Option<Value> {
    let RingCommand::Declare {
        name,
        members,
        grace_seconds,
        hold_seconds,
    } = command
    else {
        return None;
    };
    let mut args = Map::new();
    args.insert("name".into(), json!(name));
    args.insert("members".into(), json!(members));
    if let Some(g) = grace_seconds {
        args.insert("grace_seconds".into(), json!(g));
    }
    if let Some(h) = hold_seconds {
        args.insert("hold_seconds".into(), json!(h));
    }
    Some(Value::Object(args))
}

/// Per ring: a header line, then one line per member with the hub that
/// reaches it now.
pub fn ring_lines(rings: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for r in rings {
        let f = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
        out.push(format!(
            "{}  id {}  grace {}s  hold {}s",
            f(r, "name"),
            f(r, "id"),
            r["grace_seconds"],
            r["hold_seconds"]
        ));
        for m in r["health"].as_array().into_iter().flatten() {
            out.push(format!(
                "  {}  {}  hub {} (declared {})",
                f(m, "node_id"),
                if m["live"].as_bool() == Some(true) {
                    "live"
                } else {
                    "down"
                },
                f(m, "hub"),
                f(m, "declared_hub")
            ));
        }
    }
    out
}

pub async fn run(command: RingCommand, host: &str, port: u16, output: OutputFormat) -> Result<()> {
    let (tool, args, workspace) = match &command {
        RingCommand::Declare { .. } => (
            "aegis.edge.ring.declare",
            declare_arguments(&command).expect("a declaration"),
            crate::auth::explicit_workspace("aegis edge ring declare")?,
        ),
        RingCommand::List => (
            "aegis.edge.ring.list",
            json!({}),
            crate::auth::selected_workspace()?,
        ),
    };
    let answer = session(host, port, workspace)
        .await?
        .call_tool(tool, args)
        .await?;
    refused(tool, &answer)?;
    if output.is_structured() {
        return render_serialized(output, &answer);
    }
    let rings = match answer.get("ring") {
        Some(one) => vec![one.clone()],
        None => answer["rings"].as_array().cloned().unwrap_or_default(),
    };
    if rings.is_empty() {
        println!("No hub rings in this workspace.");
    }
    for line in ring_lines(&rings) {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: RingCommand,
    }

    #[test]
    fn a_declaration_sends_its_members_in_ring_order() {
        let cli = Cli::try_parse_from([
            "ring",
            "declare",
            "--name",
            "hubs",
            "--member",
            "n1",
            "--member",
            "n2",
            "--member",
            "n3",
            "--grace-seconds",
            "60",
        ])
        .unwrap();
        let args = declare_arguments(&cli.command).unwrap();
        assert_eq!(args["members"], json!(["n1", "n2", "n3"]));
        assert_eq!(args["grace_seconds"], 60);
        assert!(args.get("hold_seconds").is_none(), "the tool's default");
        assert!(args.get("tenant_id").is_none());
    }

    #[test]
    fn a_ring_without_members_does_not_parse() {
        assert!(Cli::try_parse_from(["ring", "declare", "--name", "hubs"]).is_err());
    }

    #[test]
    fn declaring_names_its_workspace_explicitly() {
        let refused =
            crate::auth::explicit_workspace_from(None, "aegis edge ring declare").unwrap_err();
        assert!(refused.to_string().contains("--workspace"), "{refused}");
    }

    #[test]
    fn a_listing_shows_each_member_and_the_hub_that_reaches_it() {
        let lines = ring_lines(&[json!({
            "id": "r1", "name": "hubs", "grace_seconds": 120, "hold_seconds": 600,
            "health": [
                { "node_id": "n1", "live": true, "hub": "n3", "declared_hub": "n3" },
                { "node_id": "n2", "live": false, "hub": null, "declared_hub": "n1" },
            ],
        })]);
        assert_eq!(
            lines,
            vec![
                "hubs  id r1  grace 120s  hold 600s",
                "  n1  live  hub n3 (declared n3)",
                "  n2  down  hub - (declared n1)",
            ]
        );
    }
}
