// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Node command implementations for AEGIS CLI
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements node-related commands (clustering, registration)

use anyhow::{Context, Result};
use clap::{Subcommand, ValueEnum};
use colored::Colorize;
use ed25519_dalek::rand_core::UnwrapErr;
use ed25519_dalek::{Signer, SigningKey};
use getrandom::SysRng;
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use tonic::Request;

use crate::output::{render_serialized, OutputFormat};
use aegis_orchestrator_core::domain::cluster::NodeId;
use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    node_cluster_service_client::NodeClusterServiceClient, AttestNodeRequest, ChallengeNodeRequest,
    ListPeersRequest, NodeCapabilities, NodeRole,
};
use aegis_orchestrator_core::infrastructure::cluster::overview::PgClusterOverview;
use aegis_orchestrator_core::infrastructure::cluster::PgClusterEnrolmentTokenRepository;

/// The role an enrolment token admits its node under.
#[derive(Debug, Clone, Copy, ValueEnum, PartialEq, Eq)]
pub enum EnrolRole {
    /// Runs work the controller routes to it
    Worker,
    /// Controls the cluster and runs work
    Hybrid,
    /// Controls the cluster
    Controller,
}

impl From<EnrolRole> for aegis_orchestrator_core::domain::node_config::NodeRole {
    fn from(role: EnrolRole) -> Self {
        match role {
            EnrolRole::Worker => Self::Worker,
            EnrolRole::Hybrid => Self::Hybrid,
            EnrolRole::Controller => Self::Controller,
        }
    }
}

#[derive(Subcommand)]
pub enum NodeCommand {
    /// Generates Ed25519 keypairs for node identity
    Init {
        /// Use development defaults
        #[arg(long)]
        dev: bool,
    },
    /// Attests this node with a controller, which gives it no work until its
    /// daemon has registered it
    Join {
        /// Controller gRPC endpoint (e.g., https://controller:50056)
        endpoint: String,
    },
    /// Graceful deregistration from the cluster
    Leave,
    /// Queries the controller for the list of registered cluster peers
    Peers,
    /// Shows what each server lends to workflow steps, what is taken of it,
    /// and how many steps wait for room. Reads this node's database.
    Room,
    /// Issues a single-use enrolment token for a node (DEC-59 clause 8).
    /// Run on the controller: it stores the SHA-256 of a fresh secret, bound
    /// to the node and its role, with its expiry, and prints
    /// `<token_id>.<secret>` once, for the node's
    /// `spec.cluster.controller.token`.
    EnrolToken {
        /// The node the token admits (its `spec.node.id`, a UUID)
        #[arg(long)]
        node_id: uuid::Uuid,
        /// The role the token admits it under (its `spec.cluster.role`)
        #[arg(long, value_enum, default_value_t = EnrolRole::Worker)]
        role: EnrolRole,
        /// Hours until the token expires, 1 to 168
        #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u32).range(1..=168))]
        ttl_hours: u32,
    },
    /// Takes the volumes' root of this node's local_host storage as it is
    /// now, made if it is absent, and records its id for the node. Run on
    /// the node after its disk was replaced or its volumes' directory was
    /// cleared on purpose, then restart the node: until then the node makes
    /// and removes nothing under a root whose id is not the one on record.
    TakeStorageRoot,
}

pub async fn handle_command(
    command: NodeCommand,
    config_path: Option<PathBuf>,
    _host: &str,
    _port: u16,
    output_format: OutputFormat,
) -> Result<()> {
    let config = NodeConfigManifest::load_or_default(config_path)?;

    match command {
        NodeCommand::Init { dev: _ } => init_node(&config, output_format).await,
        NodeCommand::Join { endpoint } => join_cluster(&config, endpoint, output_format).await,
        NodeCommand::Peers => list_peers(&config, output_format).await,
        NodeCommand::Room => show_step_room(&config, output_format).await,
        NodeCommand::EnrolToken {
            node_id,
            role,
            ttl_hours,
        } => issue_enrolment_token(&config, node_id, role, ttl_hours, output_format).await,
        NodeCommand::TakeStorageRoot => take_storage_root(&config, output_format).await,
        NodeCommand::Leave => {
            anyhow::bail!("Node leave is unavailable in the single-node baseline protocol")
        }
    }
}

#[derive(Serialize)]
struct NodeStorageRootOutput {
    node_id: String,
    mount_point: String,
    root_id: String,
}

/// `aegis node take-storage-root` (ADR-047, Update of 2026-12-31).
pub(super) async fn take_storage_root(
    config: &NodeConfigManifest,
    output_format: OutputFormat,
) -> Result<()> {
    use aegis_orchestrator_core::infrastructure::repositories::postgres_storage_root_mark::PgStorageRootMarks;
    use aegis_orchestrator_core::infrastructure::storage::root_mark::{
        take_root, volumes_root, StorageRootMarks,
    };

    let storage = config
        .spec
        .storage
        .as_ref()
        .context("Storage configuration (spec.storage) is missing in aegis-config.yaml")?;
    if storage.backend != "local_host" {
        anyhow::bail!(
            "This node's storage backend is '{}': only the local_host backend has a volumes' \
             root to take",
            storage.backend
        );
    }
    let mount_point = storage
        .local_host
        .as_ref()
        .map(|l| l.mount_point.clone())
        .unwrap_or_else(crate::daemon::server::default_local_host_mount_point);
    let pool = crate::daemon::server::connect_postgres_as_it_is(config)
        .await
        .context("The id of the volumes' root is kept in the node's database")?;

    let root = std::path::Path::new(&mount_point);
    let root_id = take_root(root)
        .with_context(|| format!("Failed to take the volumes' root under {mount_point}"))?;
    PgStorageRootMarks::new(pool)
        .record(&config.spec.node.id, &mount_point, root_id)
        .await
        .context("Failed to record the id of the volumes' root")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &NodeStorageRootOutput {
                node_id: config.spec.node.id.clone(),
                mount_point,
                root_id: root_id.to_string(),
            },
        );
    }
    println!(
        "{} The volumes' root {} is taken as it is now, with the id {}, for node {}.",
        "✓".green(),
        volumes_root(root).display().to_string().cyan(),
        root_id.to_string().cyan(),
        config.spec.node.id.cyan()
    );
    println!(
        "{} Restart the node: a running node holds the id it started with.",
        "ℹ".blue()
    );
    Ok(())
}

#[derive(Serialize)]
struct NodeInitOutput {
    created: bool,
    path: String,
}

#[derive(Serialize)]
struct NodeJoinOutput {
    endpoint: String,
    node_id: String,
    token_issued: bool,
    registered: bool,
}

#[derive(Serialize)]
struct NodeEnrolTokenOutput {
    token_id: String,
    node_id: String,
    role: String,
    expires_at: String,
    token: String,
}

#[derive(Serialize)]
struct NodePeerOutput {
    node_id: String,
    role: String,
    status: String,
    grpc_address: String,
}

#[derive(Serialize)]
struct NodePeersOutput {
    controller_endpoint: String,
    peers: Vec<NodePeerOutput>,
}

async fn init_node(config: &NodeConfigManifest, output_format: OutputFormat) -> Result<()> {
    let path = config
        .spec
        .cluster
        .as_ref()
        .map(|c| c.node_keypair_path.clone())
        .unwrap_or_else(|| PathBuf::from("~/.aegis/node_keypair.pem"));

    // Resolve home directory if needed
    let path = if path.to_string_lossy().starts_with('~') {
        if let Some(home) = dirs_next::home_dir() {
            home.join(
                path.to_string_lossy()
                    .trim_start_matches("~/")
                    .trim_start_matches('~'),
            )
        } else {
            path
        }
    } else {
        path
    };

    if path.exists() {
        if output_format.is_structured() {
            return render_serialized(
                output_format,
                &NodeInitOutput {
                    created: false,
                    path: path.display().to_string(),
                },
            );
        }
        println!(
            "{} Node identity keypair already exists at {}",
            "ℹ".blue(),
            path.display().to_string().cyan()
        );
        return Ok(());
    }

    let mut csprng = UnwrapErr(SysRng);
    let signing_key = SigningKey::generate(&mut csprng);
    let bytes = signing_key.to_bytes();

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, bytes).context("Failed to write node keypair")?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &NodeInitOutput {
                created: true,
                path: path.display().to_string(),
            },
        );
    }

    println!(
        "{} Generated new node identity keypair at {}",
        "✓".green(),
        path.display().to_string().cyan()
    );
    Ok(())
}

/// `aegis node room`: what each server lends to workflow steps (zaru
/// ITEM-2313).
async fn show_step_room(config: &NodeConfigManifest, output_format: OutputFormat) -> Result<()> {
    let pool = crate::daemon::server::connect_postgres_as_it_is(config).await?;
    let alone = crate::daemon::cluster_helpers::node_alone(config);
    let view = PgClusterOverview::new(pool, alone)
        .step_room()
        .await
        .context("Failed to read what the servers lend to workflow steps")?;
    if output_format.is_structured() {
        return render_serialized(output_format, &view);
    }
    println!(
        "{:<36} {:<24} {:<24} {}",
        "NODE ID".bold(),
        "LENDS TO STEPS".bold(),
        "TAKEN".bold(),
        "TAKES STEPS NOW".bold()
    );
    for server in &view.servers {
        let lends = match &server.lends {
            Some(room) => room.to_string(),
            None => "not said yet".to_string(),
        };
        println!(
            "{:<36} {:<24} {:<24} {}",
            server.node_id,
            lends,
            server.taken.to_string(),
            if server.takes_steps { "yes" } else { "no" }
        );
    }
    println!("Waiting for room: {}", view.waiting);
    Ok(())
}

/// `aegis node enrol-token`: issue one admission token for `node_id`, under
/// `role`, into this controller's `cluster_enrolment_tokens`
/// (aegis-architecture ITEM-76).
pub(super) async fn issue_enrolment_token(
    config: &NodeConfigManifest,
    node_id: uuid::Uuid,
    role: EnrolRole,
    ttl_hours: u32,
    output_format: OutputFormat,
) -> Result<()> {
    let pool = crate::daemon::server::connect_postgres_as_it_is(config)
        .await
        .context("Enrolment tokens are issued on the controller, into its database")?;
    let repo = PgClusterEnrolmentTokenRepository::new(pool);
    let issued = repo
        .issue(
            &NodeId(node_id),
            role.into(),
            chrono::Duration::hours(i64::from(ttl_hours)),
        )
        .await
        .context("Failed to issue the enrolment token")?;
    let role = format!("{:?}", issued.role).to_lowercase();

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &NodeEnrolTokenOutput {
                token_id: issued.token_id.to_string(),
                node_id: issued.node_id.0.to_string(),
                role,
                expires_at: issued.exp.to_rfc3339(),
                token: issued.token,
            },
        );
    }
    println!(
        "{} Enrolment token for node {} as {} (single use, expires {}):",
        "✓".green(),
        issued.node_id.0.to_string().cyan(),
        role.cyan(),
        issued.exp.to_rfc3339()
    );
    println!("{}", issued.token);
    println!(
        "{} It is shown once and only its hash is stored. Set it as spec.cluster.controller.token on that node, whose spec.cluster.role must be {}.",
        "ℹ".blue(),
        role
    );
    Ok(())
}

async fn join_cluster(
    config: &NodeConfigManifest,
    endpoint: String,
    output_format: OutputFormat,
) -> Result<()> {
    if !output_format.is_structured() {
        println!(
            "{} Attempting to join cluster at {}...",
            "⚙".yellow(),
            endpoint.cyan()
        );
    }

    let mut client = NodeClusterServiceClient::connect(endpoint.clone())
        .await
        .context("Failed to connect to cluster controller")?;

    // Load Identity Keypair
    let key_path = config
        .spec
        .cluster
        .as_ref()
        .map(|c| &c.node_keypair_path)
        .context("Cluster configuration (spec.cluster) is missing in aegis-config.yaml")?;

    // Resolve home directory if needed
    let key_path = if key_path.to_string_lossy().starts_with('~') {
        if let Some(home) = dirs_next::home_dir() {
            home.join(
                key_path
                    .to_string_lossy()
                    .trim_start_matches("~/")
                    .trim_start_matches('~'),
            )
        } else {
            key_path.clone()
        }
    } else {
        key_path.clone()
    };

    let key_bytes = fs::read(&key_path).context(format!(
        "Failed to read node identity keypair at {}. Run 'aegis node init' first.",
        key_path.display()
    ))?;

    let signing_key = SigningKey::from_bytes(
        key_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid keypair format"))?,
    );

    // 1. Step 1: AttestNode (Identity Presentation)
    let attest_req = AttestNodeRequest {
        node_id: config.spec.node.id.clone(),
        role: match config
            .spec
            .cluster
            .as_ref()
            .map(|c| c.role)
            .unwrap_or_default()
        {
            aegis_orchestrator_core::domain::node_config::NodeRole::Controller => {
                NodeRole::Controller.into()
            }
            aegis_orchestrator_core::domain::node_config::NodeRole::Worker => {
                NodeRole::Worker.into()
            }
            aegis_orchestrator_core::domain::node_config::NodeRole::Hybrid => {
                NodeRole::Hybrid.into()
            }
            aegis_orchestrator_core::domain::node_config::NodeRole::Edge => NodeRole::Edge.into(),
            aegis_orchestrator_core::domain::node_config::NodeRole::RelayCoordinator => {
                NodeRole::RelayCoordinator.into()
            }
        },
        public_key: signing_key.verifying_key().to_bytes().to_vec(),
        capabilities: Some(NodeCapabilities {
            gpu_count: config
                .spec
                .node
                .resources
                .as_ref()
                .map(|r| r.gpu_count)
                .unwrap_or(0),
            vram_gb: config
                .spec
                .node
                .resources
                .as_ref()
                .map(|r| r.vram_gb)
                .unwrap_or(0),
            cpu_cores: config
                .spec
                .node
                .resources
                .as_ref()
                .and_then(|r| r.cpu_cores)
                .unwrap_or(0),
            available_memory_gb: config
                .spec
                .node
                .resources
                .as_ref()
                .and_then(|r| r.memory_gb)
                .unwrap_or(0),
            supported_runtimes: vec!["docker".to_string()], // Single-node baseline runtime
            tags: config.spec.node.tags.clone(),
        }),
        grpc_address: config
            .spec
            .network
            .as_ref()
            .map(|n| format!("localhost:{}", n.grpc_port))
            .unwrap_or_else(|| "localhost:50051".to_string()),
        // Audit 002 §4.9: cluster admission token. Sourced from
        // spec.cluster.controller.token (env: indirection supported via
        // resolve_env_value). Edge daemons leave this empty and present a
        // bootstrap_proof on ChallengeNode instead.
        enrolment_token: config
            .spec
            .cluster
            .as_ref()
            .and_then(|c| c.controller.as_ref())
            .and_then(|c| c.token.as_ref())
            .map(|t| t.expose())
            .map(|t| {
                aegis_orchestrator_core::domain::node_config::resolve_env_value(t)
                    .unwrap_or_else(|_| t.to_string())
            })
            .unwrap_or_default(),
    };

    if !output_format.is_structured() {
        println!("{} Sending AttestNodeRequest (Step 1)...", "➜".blue());
    }
    let attest_resp = client
        .attest_node(Request::new(attest_req))
        .await
        .context("Attestation failed at Step 1 (AttestNode)")?
        .into_inner();

    // 2. Step 2: ChallengeNode (Proof of Possession)
    if !output_format.is_structured() {
        println!("{} Solving challenge nonce (Step 2)...", "➜".blue());
    }
    let signature = signing_key.sign(&attest_resp.challenge_nonce);
    let challenge_req = ChallengeNodeRequest {
        challenge_id: attest_resp.challenge_id,
        node_id: config.spec.node.id.clone(),
        challenge_signature: signature.to_bytes().to_vec(),
        // ADR-117: workers / hybrids / controllers do not supply a bootstrap
        // proof. Edge daemons populate this with `EnrollmentToken`.
        bootstrap_proof: None,
    };

    let _challenge_resp = client
        .challenge_node(Request::new(challenge_req))
        .await
        .context("Attestation failed at Step 2 (ChallengeNode)")?
        .into_inner();

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &NodeJoinOutput {
                endpoint,
                node_id: config.spec.node.id.clone(),
                token_issued: true,
                registered: false,
            },
        );
    }

    println!("{} Attested with the controller", "✓".green());
    println!("{} NodeSecurityToken issued (expires in 1h)", "ℹ".blue());
    println!(
        "{} The node is not registered yet and is given no work. Its daemon registers it when it starts.",
        "ℹ".blue()
    );

    // Persisting or forwarding the issued token belongs to the daemon/runtime
    // integration path. This CLI command stops after the attestation handshake.

    Ok(())
}

async fn list_peers(config: &NodeConfigManifest, output_format: OutputFormat) -> Result<()> {
    let cluster_config = config
        .spec
        .cluster
        .as_ref()
        .context("Cluster configuration (spec.cluster) is missing in aegis-config.yaml")?;

    let endpoint = cluster_config
        .controller
        .as_ref()
        .map(|c| c.endpoint.expose().to_string())
        .context("Controller endpoint not configured in spec.cluster.controller.endpoint")?;

    if !output_format.is_structured() {
        println!(
            "{} Querying cluster peers from {}...",
            "⚙".yellow(),
            endpoint.cyan()
        );
    }

    let mut client = NodeClusterServiceClient::connect(endpoint.clone())
        .await
        .context("Failed to connect to cluster controller")?;

    let resp = client
        .list_peers(Request::new(ListPeersRequest::default()))
        .await
        .context("Failed to list peers")?
        .into_inner();

    let peers = resp
        .nodes
        .into_iter()
        .map(|node| {
            let role = format!("{:?}", node.role());
            let status = format!("{:?}", node.status()).to_ascii_lowercase();
            let node_id = node.node_id;
            let grpc_address = node.grpc_address;
            NodePeerOutput {
                node_id,
                role,
                status,
                grpc_address,
            }
        })
        .collect::<Vec<_>>();

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &NodePeersOutput {
                controller_endpoint: endpoint,
                peers,
            },
        );
    }

    println!(
        "\n{:<36} {:<12} {:<10} {:<15}",
        "NODE ID".bold(),
        "ROLE".bold(),
        "STATUS".bold(),
        "GRPC ADDRESS".bold()
    );
    println!("{}", "-".repeat(85));

    for node in peers {
        let status_color = match node.status.as_str() {
            "active" => "green",
            "draining" => "yellow",
            "unhealthy" => "red",
            _ => "white",
        };

        println!(
            "{:<36} {:<12} {:<10} {:<15}",
            node.node_id.dimmed(),
            node.role,
            node.status.color(status_color),
            node.grpc_address.cyan()
        );
    }
    println!();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{EnrolRole, NodeCommand};
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: NodeCommand,
    }

    // aegis-architecture ITEM-76: the operator's issuing command.
    #[test]
    fn enrol_token_takes_a_node_id_and_a_bounded_lifetime() {
        let id = "6f1c0f6e-2f7b-4d43-9b0e-6f1f2a1f0b11";
        match Cli::try_parse_from(["node", "enrol-token", "--node-id", id])
            .expect("the defaults parse")
            .command
        {
            NodeCommand::EnrolToken {
                node_id,
                role,
                ttl_hours,
            } => {
                assert_eq!(node_id.to_string(), id);
                assert_eq!(role, EnrolRole::Worker);
                assert_eq!(ttl_hours, 24);
            }
            _ => panic!("enrol-token parsed as another command"),
        }
        match Cli::try_parse_from(["node", "enrol-token", "--node-id", id, "--ttl-hours", "2"])
            .expect("a lifetime parses")
            .command
        {
            NodeCommand::EnrolToken { ttl_hours, .. } => assert_eq!(ttl_hours, 2),
            _ => panic!("enrol-token parsed as another command"),
        }
        for refused in ["0", "169"] {
            assert!(
                Cli::try_parse_from([
                    "node",
                    "enrol-token",
                    "--node-id",
                    id,
                    "--ttl-hours",
                    refused
                ])
                .is_err(),
                "a lifetime of {refused} hours was accepted"
            );
        }
        assert!(
            Cli::try_parse_from(["node", "enrol-token"]).is_err(),
            "no node id was accepted"
        );
        assert!(
            Cli::try_parse_from(["node", "enrol-token", "--node-id", "not-a-uuid"]).is_err(),
            "a node id that is no UUID was accepted"
        );
    }

    // ADR-047, Update of 2026-12-31: the command that takes the volumes'
    // root of the node's local storage as it is now.
    #[test]
    fn take_storage_root_takes_no_argument() {
        assert!(matches!(
            Cli::try_parse_from(["node", "take-storage-root"])
                .expect("the command parses")
                .command,
            NodeCommand::TakeStorageRoot
        ));
        assert!(
            Cli::try_parse_from(["node", "take-storage-root", "/some/path"]).is_err(),
            "a path was accepted: the root is the configured one"
        );
    }

    // The token names the role it admits.
    #[test]
    fn enrol_token_takes_a_cluster_role() {
        let id = "6f1c0f6e-2f7b-4d43-9b0e-6f1f2a1f0b11";
        for (named, expected) in [
            ("worker", EnrolRole::Worker),
            ("hybrid", EnrolRole::Hybrid),
            ("controller", EnrolRole::Controller),
        ] {
            match Cli::try_parse_from(["node", "enrol-token", "--node-id", id, "--role", named])
                .expect("a cluster role parses")
                .command
            {
                NodeCommand::EnrolToken { role, .. } => assert_eq!(role, expected),
                _ => panic!("enrol-token parsed as another command"),
            }
        }
        for refused in ["edge", "relay-coordinator", "operator"] {
            assert!(
                Cli::try_parse_from(["node", "enrol-token", "--node-id", id, "--role", refused])
                    .is_err(),
                "the role {refused} was accepted"
            );
        }
    }
}
