// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! `aegis edge spoke register|list`: the hosts a workspace's hubs reach
//! over SSH (ADR-157 D10), through the `aegis.edge.spoke.*` tools over a
//! SEAL session in the workspace. Registering names the workspace
//! explicitly with `--workspace`; it never falls back to the stored choice.

use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use serde_json::{json, Map, Value};

use crate::commands::secret::{call_and_wait, Outcome};
use crate::daemon::seal_client::SealSession;
use crate::output::{render_serialized, OutputFormat};

#[derive(Debug, Subcommand)]
pub enum SpokeCommand {
    /// Register a spoke: a host a hub reaches over SSH, with its pinned host
    /// key and the path#field of the hub's SSH private key in the
    /// workspace's host-state secrets (never the key itself).
    Register {
        /// A name unique among the workspace's spokes.
        #[arg(long)]
        name: String,
        /// The node id of the hub edge that reaches it.
        #[arg(long)]
        hub: String,
        /// Its address, as the hub dials it.
        #[arg(long)]
        address: String,
        /// Its SSH port (default 22). Not `--port`, which is the API's.
        #[arg(long = "ssh-port", id = "ssh_port")]
        port: Option<u16>,
        /// The SSH user. A user other than root applies under `sudo -n`.
        #[arg(long)]
        user: String,
        /// Its pinned host key, `ssh-ed25519 AAAA...`. Any other key is refused.
        #[arg(long)]
        host_key: String,
        /// path#field of the hub's SSH private key in host-state secrets.
        #[arg(long)]
        ssh_key: String,
        /// The node id of the edge daemon this host runs, when it runs one.
        #[arg(long)]
        daemon: Option<String>,
        /// Tags a target selector matches (repeatable).
        #[arg(long = "tag")]
        tags: Vec<String>,
        /// How long to wait for your answer in Zaru, in seconds.
        #[arg(long, default_value_t = 3600)]
        wait_seconds: u64,
    },
    /// List the workspace's spokes.
    List,
}

/// The arguments `aegis.edge.spoke.register` takes for `command`.
pub fn register_arguments(command: &SpokeCommand) -> Option<Value> {
    let SpokeCommand::Register {
        name,
        hub,
        address,
        port,
        user,
        host_key,
        ssh_key,
        daemon,
        tags,
        ..
    } = command
    else {
        return None;
    };
    let mut args = Map::new();
    args.insert("name".into(), json!(name));
    args.insert("hub".into(), json!(hub));
    args.insert("address".into(), json!(address));
    if let Some(port) = port {
        args.insert("port".into(), json!(port));
    }
    args.insert("user".into(), json!(user));
    args.insert("host_key".into(), json!(host_key));
    args.insert("ssh_key".into(), json!(ssh_key));
    if let Some(daemon) = daemon {
        args.insert("daemon".into(), json!(daemon));
    }
    if !tags.is_empty() {
        args.insert("tags".into(), json!(tags));
    }
    Some(Value::Object(args))
}

/// One line per spoke: name, address, user, hub, daemon.
pub fn spoke_lines(answer: &Value) -> Vec<String> {
    answer
        .get("spokes")
        .and_then(Value::as_array)
        .map(|all| {
            all.iter()
                .map(|s| {
                    let f = |k: &str| s.get(k).and_then(Value::as_str).unwrap_or("-").to_string();
                    format!(
                        "{}  {}@{}  hub {}  daemon {}  id {}",
                        f("name"),
                        f("user"),
                        f("address"),
                        f("hub"),
                        f("daemon"),
                        f("id")
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn session(
    host: &str,
    port: u16,
    workspace: Option<String>,
) -> Result<SealSession> {
    crate::daemon::seal_client::person_session(host, port, workspace).await
}

pub(crate) fn refused(tool: &str, answer: &Value) -> Result<()> {
    if let Some(error) = answer.get("error").and_then(Value::as_str) {
        anyhow::bail!("{tool} was refused: {error}");
    }
    Ok(())
}

pub async fn run(command: SpokeCommand, host: &str, port: u16, output: OutputFormat) -> Result<()> {
    match &command {
        SpokeCommand::Register { wait_seconds, .. } => {
            let workspace = crate::auth::explicit_workspace("aegis edge spoke register")?;
            let args = register_arguments(&command).expect("a registration");
            let session = session(host, port, workspace).await?;
            let outcome = call_and_wait(
                &session,
                "aegis.edge.spoke.register",
                args,
                Duration::from_secs(*wait_seconds),
                Duration::from_secs(5),
            )
            .await?;
            let answer = match outcome {
                Outcome::Done(answer) => answer,
                Outcome::Failed(error) => anyhow::bail!("Approved, and it failed: {error}"),
                Outcome::Declined => anyhow::bail!("Declined in Zaru. Nothing was registered."),
                Outcome::Expired => {
                    anyhow::bail!("The request expired unanswered. Nothing was registered.")
                }
            };
            refused("aegis.edge.spoke.register", &answer)?;
            if output.is_structured() {
                return render_serialized(output, &answer);
            }
            for line in spoke_lines(&json!({ "spokes": [answer["spoke"].clone()] })) {
                println!("Registered {line}");
            }
            Ok(())
        }
        SpokeCommand::List => {
            let workspace = crate::auth::selected_workspace()?;
            let answer = session(host, port, workspace)
                .await?
                .call_tool("aegis.edge.spoke.list", json!({}))
                .await?;
            refused("aegis.edge.spoke.list", &answer)?;
            if output.is_structured() {
                return render_serialized(output, &answer);
            }
            let lines = spoke_lines(&answer);
            if lines.is_empty() {
                println!("No spokes in this workspace.");
            }
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: SpokeCommand,
    }

    #[test]
    fn a_registration_sends_the_pinned_key_and_the_key_path_never_a_key() {
        let cli = Cli::try_parse_from([
            "spoke",
            "register",
            "--name",
            "aegis-node-1",
            "--hub",
            "8b37f62b-2139-491a-8275-cddfc66d9559",
            "--address",
            "10.121.0.11",
            "--user",
            "root",
            "--host-key",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFNxPN0O+zNATKt9Ra8qfu4if/1f/1iBnxTE5gMfyuC2",
            "--ssh-key",
            "hubs/ring#private_key",
            "--daemon",
            "ea3fcadf-af4f-4ef2-8e8f-3a8abb6f73e9",
            "--tag",
            "member",
        ])
        .unwrap();
        let args = register_arguments(&cli.command).unwrap();
        assert_eq!(args["name"], "aegis-node-1");
        assert_eq!(args["address"], "10.121.0.11");
        assert_eq!(args["user"], "root");
        assert_eq!(args["ssh_key"], "hubs/ring#private_key");
        assert_eq!(args["daemon"], "ea3fcadf-af4f-4ef2-8e8f-3a8abb6f73e9");
        assert_eq!(args["tags"], json!(["member"]));
        assert!(args.get("port").is_none(), "no port: the tool's default");

        let with_port = Cli::try_parse_from([
            "spoke",
            "register",
            "--name",
            "a",
            "--hub",
            "h",
            "--address",
            "x",
            "--ssh-port",
            "2222",
            "--user",
            "root",
            "--host-key",
            "ssh-ed25519 AAAA",
            "--ssh-key",
            "hubs/ring#private_key",
        ])
        .unwrap();
        assert_eq!(
            register_arguments(&with_port.command).unwrap()["port"],
            2222
        );
        // The tool resolves the tenant from the session; the CLI never sends one.
        assert!(args.get("tenant_id").is_none() && args.get("tenant").is_none());
    }

    #[test]
    fn a_spoke_without_its_pinned_host_key_does_not_parse() {
        assert!(Cli::try_parse_from([
            "spoke",
            "register",
            "--name",
            "a",
            "--hub",
            "h",
            "--address",
            "x",
            "--user",
            "root",
            "--ssh-key",
            "hubs/ring#private_key",
        ])
        .is_err());
    }

    #[test]
    fn registering_names_its_workspace_explicitly() {
        let refused =
            crate::auth::explicit_workspace_from(None, "aegis edge spoke register").unwrap_err();
        assert!(refused.to_string().contains("--workspace"), "{refused}");
        assert_eq!(
            crate::auth::explicit_workspace_from(
                Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e"),
                "x"
            )
            .unwrap()
            .as_deref(),
            Some("t-465fa94f-36a6-464b-b82d-88f2bc07b03e")
        );
        assert_eq!(
            crate::auth::explicit_workspace_from(Some("personal"), "x").unwrap(),
            None
        );
    }

    #[test]
    fn a_listing_shows_each_spoke_on_one_line() {
        let lines = spoke_lines(&json!({ "spokes": [
            { "id": "s1", "name": "aegis-node-1", "user": "root", "address": "10.121.0.11",
              "hub": "8b37f62b", "daemon": "ea3fcadf" },
        ]}));
        assert_eq!(
            lines,
            vec!["aegis-node-1  root@10.121.0.11  hub 8b37f62b  daemon ea3fcadf  id s1"]
        );
    }
}
