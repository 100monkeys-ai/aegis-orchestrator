// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # AEGIS Agent Host CLI
//!
//! The `aegis` binary is the Agent Host that enables an Agent Node.
//!
//! ## Architecture
//!
//! This CLI follows a **CLI-first** design with daemon capabilities:
//!
//! - **Default mode**: CLI commands delegate to daemon if running, else embed services
//! - **Daemon mode**: `aegis --daemon` runs as background service
//! - **Detection**: Check PID file + HTTP health check
//!
//! ## Commands
//!
//! - `aegis daemon start|stop|status|install|uninstall` - Manage daemon lifecycle
//! - `aegis task deploy|execute|status|logs` - Agent operations
//! - `aegis config show|validate|generate` - Configuration management
//! - `aegis init` - Interactive setup wizard
//! - `aegis up [--yes] [--tag <TAG>]` - Start the stack (runs init
//!   automatically if needed)
//! - `aegis down [--volumes]` - Stop the Docker Compose stack
//! - `aegis restart [--profile <name>]` - Restart the Docker Compose services
//! - `aegis uninstall [-y]` - Stop stack and remove the ~/.aegis directory
//!
//! See the architecture documentation for details.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for main

use aegis_orchestrator::commands::auth::AuthCommand;
use aegis_orchestrator::commands::{
    AgentCommand, ConfigCommand, CredentialCommand, DaemonCommand, DownArgs, FuseDaemonCommand,
    InitArgs, NodeCommand, RestartArgs, SecretCommand, StatusArgs, TaskCommand, UninstallArgs,
    UpArgs, WorkflowCommand,
};
use aegis_orchestrator::output::{structured_output_unsupported, OutputFormat};
use aegis_orchestrator::{auth, commands, daemon};
use aegis_orchestrator_core::domain::node_config::{LoggingConfig, NodeConfigManifest};
use anyhow::Result;
use clap::{Parser, Subcommand};
use colored::Colorize;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use std::path::PathBuf;
use tracing::{info, warn};
use tracing_subscriber::{filter::FilterExt, layer::SubscriberExt, util::SubscriberInitExt, Layer};

mod log_export;
mod log_output;
mod low_ports;

/// AEGIS Agent Host - Enable autonomous agent execution
#[derive(Parser)]
#[command(name = "aegis")]
#[command(version, about, long_about = None)]
struct Cli {
    /// Run as background daemon service
    #[arg(long)]
    daemon: bool,

    /// Path to configuration file (overrides discovery)
    #[arg(
        short,
        long,
        global = true,
        env = "AEGIS_CONFIG_PATH",
        value_name = "FILE"
    )]
    config: Option<PathBuf>,

    /// HTTP API port. Default: 443 for the signed-in environment's API,
    /// 8088 for the local daemon.
    #[arg(long, global = true, env = "AEGIS_PORT")]
    port: Option<u16>,

    /// HTTP API host. Default: the signed-in environment's API
    /// (`https://api.<env>`; with `AEGIS_KEY` set, the environment
    /// `AEGIS_ENV` names) for the commands that manage your agents,
    /// workflows, tasks, credentials, secrets and workspaces, else the local
    /// daemon at 127.0.0.1; daemon, node and status commands always default
    /// to the local daemon.
    #[arg(long, global = true, env = "AEGIS_HOST")]
    host: Option<String>,

    /// The workspace to act in for this command: `personal`, or a team's
    /// tenant id as `aegis workspace list` shows it. Overrides the choice
    /// made with `aegis workspace use`.
    #[arg(long, global = true, env = "AEGIS_WORKSPACE", value_name = "WORKSPACE")]
    workspace: Option<String>,

    /// Log level (trace, debug, info, warn, error). Default: for the daemon
    /// its configuration's `spec.observability.logging.level`, else info.
    /// `RUST_LOG`, when set, goes before it.
    #[arg(long, global = true, env = "AEGIS_LOG_LEVEL")]
    log_level: Option<String>,

    /// Output format for supported scriptable commands
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Text)]
    output: OutputFormat,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage daemon lifecycle
    #[command(name = "daemon")]
    Daemon {
        #[command(subcommand)]
        command: DaemonCommand,
    },

    /// Agent task operations
    #[command(name = "task")]
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },

    /// Cluster node operations
    #[command(name = "node")]
    Node {
        #[command(subcommand)]
        command: NodeCommand,
    },

    /// The platform CA (mutual TLS between AEGIS's own services): print
    /// its trust bundle, or check a deployed one
    Platform {
        #[command(subcommand)]
        command: commands::platform::PlatformCommand,
    },

    /// AEGIS Edge Mode: user-installed daemons enrolled to a tenant
    #[command(name = "edge")]
    Edge(commands::edge::EdgeArgs),

    /// HostStates: list, show, plan, apply and archive the declared state of
    /// edge hosts, each over a SEAL session (a gated apply waits for your
    /// answer in Zaru, under Approvals)
    #[command(name = "host-state")]
    HostState {
        #[command(subcommand)]
        command: commands::state::StateCommand,
    },

    /// ProviderStates: list, show, plan, apply and archive declared objects
    /// at a provider, each over a SEAL session (a gated apply waits for your
    /// answer in Zaru, under Approvals)
    #[command(name = "provider-state")]
    ProviderState {
        #[command(subcommand)]
        command: commands::state::StateCommand,
    },

    /// SEAL: call one tool over a SEAL session, write its signed envelope
    /// to a file without sending it, or send the envelope a file holds
    #[command(name = "seal")]
    Seal {
        #[command(subcommand)]
        command: commands::seal::SealCommand,
    },

    /// Configuration management
    #[command(name = "config")]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },

    /// Agent management
    #[command(name = "agent")]
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },

    /// Workflow management
    #[command(name = "workflow")]
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommand,
    },
    /// Write, list and delete your secrets in the workspace you act in (each
    /// change waits for your answer in Zaru, under Approvals)
    #[command(name = "secret")]
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },

    /// Manage provider credential bindings (API keys and OAuth tokens)
    #[command(name = "credential")]
    Credential {
        #[command(subcommand)]
        command: CredentialCommand,
    },

    /// Authenticate with an AEGIS environment.
    #[command(name = "auth")]
    Auth {
        #[command(subcommand)]
        command: AuthCommand,
    },

    /// Choose the profile the CLI's tool calls name: one of yours, made in
    /// Zaru under Settings, Profiles.
    #[command(name = "profile")]
    Profile {
        #[command(subcommand)]
        command: commands::profile::ProfileCommand,
    },

    /// Query the database of the team workspace you act in, read-only.
    #[command(name = "db")]
    Db {
        #[command(subcommand)]
        command: commands::db::DbCommand,
    },

    /// Choose the workspace the CLI acts in: your own or a team's.
    #[command(name = "workspace")]
    Workspace {
        #[command(subcommand)]
        command: commands::workspace::WorkspaceCommand,
    },

    /// Host-side FUSE daemon for out-of-process volume mounts
    #[command(name = "fuse-daemon")]
    FuseDaemon {
        #[command(subcommand)]
        command: FuseDaemonCommand,
    },

    /// The network layer's sidecar on a host-process node: forwards a
    /// run's connections to the orchestrator (started by the orchestrator)
    #[command(name = "nal-forward", hide = true)]
    NalForward {
        #[command(flatten)]
        args: commands::nal_forward::NalForwardArgs,
    },

    /// Update AEGIS database
    #[command(name = "update")]
    Update {
        #[command(flatten)]
        command: commands::UpdateCommand,
    },

    /// Interactive setup wizard — install and configure AEGIS from scratch
    #[command(name = "init")]
    Init {
        #[command(flatten)]
        args: InitArgs,
    },

    /// Stop the local AEGIS Docker Compose stack
    #[command(name = "down")]
    Down {
        #[command(flatten)]
        args: DownArgs,
    },

    /// Start the AEGIS stack (runs `aegis init` automatically if not set up)
    #[command(name = "up")]
    Up {
        #[command(flatten)]
        args: UpArgs,
    },

    /// Restart local AEGIS Docker Compose services
    #[command(name = "restart")]
    Restart {
        #[command(flatten)]
        args: RestartArgs,
    },

    /// Check AEGIS service health
    #[command(name = "status")]
    Status {
        #[command(flatten)]
        args: StatusArgs,
    },

    /// Stop the stack and permanently remove the AEGIS data directory
    #[command(name = "uninstall")]
    Uninstall {
        #[command(flatten)]
        args: UninstallArgs,
    },
}

fn main() -> Result<()> {
    low_ports::keep_from_children();
    // Before a runtime, a configuration or a log: this process answers one
    // check of a daemon and ends, or tries such checks out.
    match std::env::args_os().nth(1) {
        Some(first) if first == daemon::schema_check::COMMAND => daemon::schema_check::answer(),
        Some(first) if first == daemon::schema_check::TRY => {
            return daemon::schema_check::try_out();
        }
        _ => {}
    }
    run()
}

#[tokio::main]
async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(workspace) = cli.workspace.clone() {
        auth::set_workspace_flag(workspace);
    }

    // Load config first to initialize logging properly
    let config =
        match aegis_orchestrator_core::domain::node_config::NodeConfigManifest::load_or_default(
            cli.config.clone(),
        ) {
            Ok(config) => config,
            Err(err) => {
                warn!(
                    error = %err,
                    config_path = ?cli.config,
                    "Failed to load configuration, falling back to defaults"
                );
                aegis_orchestrator_core::domain::node_config::NodeConfigManifest::default()
            }
        };

    // Initialize logging
    let log_provider = init_logging(cli.daemon, cli.log_level.as_deref(), &config)?;

    // Handle daemon mode (background service)
    if cli.daemon {
        info!("Starting AEGIS Agent Host in daemon mode");
        return daemon::start_daemon(cli.config, cli.port.unwrap_or(auth::LOCAL_PORT)).await;
    }

    // The local daemon's address, for the daemon, node and status commands.
    let local_host = cli
        .host
        .clone()
        .unwrap_or_else(|| auth::LOCAL_HOST.to_string());
    let local_port = cli.port.unwrap_or(auth::LOCAL_PORT);
    // The API the commands that manage a person's things call: the named
    // host, else the signed-in environment's API, else the local daemon
    // (decision D4).
    let (api_host, api_port) = auth::api_target(cli.host.as_deref(), cli.port);

    // Handle commands in CLI mode
    let res = match cli.command {
        Some(Commands::Daemon { command }) => {
            commands::daemon::handle_command(
                command,
                cli.config,
                cli.log_level.as_deref(),
                &local_host,
                local_port,
                cli.output,
            )
            .await
        }
        Some(Commands::Task { command }) => {
            commands::task::handle_command(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::Node { command }) => {
            commands::node::handle_command(command, cli.config, &local_host, local_port, cli.output)
                .await
        }
        Some(Commands::Platform { command }) => {
            commands::platform::handle_command(command, cli.config).await
        }
        Some(Commands::Edge(args)) => {
            commands::edge::run(args, cli.output, &api_host, api_port).await
        }
        Some(Commands::HostState { command }) => {
            commands::state::run(
                commands::state::Family::Host,
                command,
                &api_host,
                api_port,
                cli.output,
            )
            .await
        }
        Some(Commands::ProviderState { command }) => {
            commands::state::run(
                commands::state::Family::Provider,
                command,
                &api_host,
                api_port,
                cli.output,
            )
            .await
        }
        Some(Commands::Seal { command }) => {
            commands::seal::run(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::Config { command }) => {
            commands::config::handle_command(command, cli.config, cli.output).await
        }
        Some(Commands::Agent { command }) => {
            commands::agent::handle_command(command, cli.config, &api_host, api_port, cli.output)
                .await
        }
        Some(Commands::Workflow { command }) => {
            commands::workflow::handle_command(command, cli.config, &api_host, api_port, cli.output)
                .await
        }
        Some(Commands::Secret { command }) => {
            commands::secret::handle_command(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::Credential { command }) => {
            commands::credential::handle_command(
                command, cli.config, &api_host, api_port, cli.output,
            )
            .await
        }
        Some(Commands::Auth { command }) => {
            commands::auth::handle_command(command, cli.output).await
        }
        Some(Commands::Profile { command }) => {
            commands::profile::handle_command(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::Db { command }) => {
            commands::db::handle_command(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::Workspace { command }) => {
            commands::workspace::handle_command(command, &api_host, api_port, cli.output).await
        }
        Some(Commands::FuseDaemon { command }) => {
            commands::fuse_daemon::handle_command(command, cli.output).await
        }
        Some(Commands::NalForward { args }) => commands::nal_forward::run(args).await,
        Some(Commands::Update { command }) => {
            commands::update::execute(command, cli.config, cli.output).await
        }
        Some(Commands::Init { args }) => {
            if cli.output.is_structured() {
                structured_output_unsupported("aegis init", cli.output)
            } else {
                commands::init::run(args).await
            }
        }
        Some(Commands::Down { args }) => {
            if cli.output.is_structured() {
                structured_output_unsupported("aegis down", cli.output)
            } else {
                commands::down::run(args).await
            }
        }
        Some(Commands::Up { args }) => {
            if cli.output.is_structured() {
                structured_output_unsupported("aegis up", cli.output)
            } else {
                commands::up::run(args).await
            }
        }
        Some(Commands::Restart { args }) => {
            if cli.output.is_structured() {
                structured_output_unsupported("aegis restart", cli.output)
            } else {
                commands::restart::run(args).await
            }
        }
        Some(Commands::Status { args }) => {
            commands::status::run(
                args,
                cli.config,
                &local_host,
                local_port,
                (&api_host, api_port),
                cli.output,
            )
            .await
        }
        Some(Commands::Uninstall { args }) => {
            if cli.output.is_structured() {
                structured_output_unsupported("aegis uninstall", cli.output)
            } else {
                commands::uninstall::run(args).await
            }
        }
        None => {
            // No command provided - show help
            eprintln!("{}", "No command specified. Use --help for usage.".yellow());
            std::process::exit(1);
        }
    };

    if let Some(provider) = log_provider {
        let _ = provider.shutdown();
    }

    res
}

/// `filter` with this package's modules held to the level it gave them while
/// they were compiled into the binary, as `aegis::…`. They are the library's
/// now, `aegis_orchestrator::…`, and a filter written for the core's crates,
/// as the deployment's `info,aegis_orchestrator=debug` is, matches by prefix
/// and would turn them to debug too. A longer name in the filter still wins.
fn with_own_modules_level(filter: &str) -> String {
    use tracing::level_filters::LevelFilter;

    if filter.trim().is_empty() {
        return "error".to_string();
    }
    let mut default = "error";
    let mut own = None;
    for directive in filter.split(',').map(str::trim) {
        match directive.split_once('=') {
            Some(("aegis", level)) => own = Some(level),
            None if directive == "aegis" => own = Some("trace"),
            None if directive.parse::<LevelFilter>().is_ok() => default = directive,
            _ => {}
        }
    }
    format!("{filter},aegis_orchestrator::={}", own.unwrap_or(default))
}

/// Initialize tracing subscriber for logging. `level` is the one this process
/// was started with. What the configuration says of the level, the format and
/// the file is the daemon's: `is_daemon`.
fn init_logging(
    is_daemon: bool,
    level: Option<&str>,
    node: &NodeConfigManifest,
) -> Result<Option<SdkLoggerProvider>> {
    let logging = node
        .spec
        .observability
        .as_ref()
        .and_then(|o| o.logging.as_ref());
    let unset = LoggingConfig::default();
    let output = log_output::LogOutput::new(
        &log_output::Asked::of_this_process(level),
        is_daemon.then(|| logging.unwrap_or(&unset)),
    );

    // Each layer carries its own filter, so the database timing layer sees
    // sqlx's TRACE timings that the log output and its export leave out.
    let subscriber = tracing_subscriber::registry()
        .with(output.layers::<tracing_subscriber::Registry, _>(std::io::stdout)?)
        .with(daemon::db_timing::db_timing_layer());

    let exporter = match logging {
        Some(cfg) => log_export::provider(node, cfg)?.map(|provider| (provider, cfg)),
        None => None,
    };
    let provider = match exporter {
        Some((provider, cfg)) => {
            let otlp_layer =
                opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(&provider);
            let min_level_filter = tracing_subscriber::EnvFilter::new(&cfg.min_level);

            subscriber
                .with(otlp_layer.with_filter(output.filter()?.and(min_level_filter)))
                .init();
            Some(provider)
        }
        None => {
            subscriber.init();
            None
        }
    };

    output.warn_of_values_not_applied();
    Ok(provider)
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    /// The deployment's filter turns the core to debug and leaves the daemon's
    /// own modules at info, as it did while they were the binary's; `aegis=`
    /// and a module's full name still reach them.
    #[test]
    fn a_filter_for_the_core_leaves_the_daemons_level_as_it_was() {
        assert_eq!(
            with_own_modules_level("info,aegis_orchestrator=debug"),
            "info,aegis_orchestrator=debug,aegis_orchestrator::=info"
        );
        assert_eq!(
            with_own_modules_level("warn,aegis=trace"),
            "warn,aegis=trace,aegis_orchestrator::=trace"
        );
        assert_eq!(
            with_own_modules_level("debug"),
            "debug,aegis_orchestrator::=debug"
        );
        assert_eq!(with_own_modules_level(""), "error");

        let enabled = |filter: &str| {
            let filter =
                tracing_subscriber::EnvFilter::try_new(with_own_modules_level(filter)).unwrap();
            let subscriber = tracing_subscriber::registry().with(filter);
            tracing::subscriber::with_default(subscriber, || {
                use tracing::{enabled, Level};
                [
                    enabled!(target: "aegis_orchestrator_core::domain", Level::DEBUG),
                    enabled!(target: "aegis_orchestrator::daemon::server", Level::DEBUG),
                    enabled!(target: "aegis_orchestrator::daemon::server", Level::INFO),
                ]
            })
        };
        assert_eq!(
            enabled("info,aegis_orchestrator=debug"),
            [true, false, true]
        );
        assert_eq!(
            enabled("info,aegis_orchestrator::daemon=debug"),
            [false, true, true]
        );
    }

    /// The library's modules are used from the library. Declared here as well,
    /// they were compiled a second time into this binary, and their thousand
    /// tests ran a second time, on every pipeline run (zaru ITEM-1893).
    #[test]
    fn the_binary_declares_no_module_of_the_library() {
        let modules = |source: &'static str| -> Vec<&'static str> {
            source
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("pub ")
                        .unwrap_or(line)
                        .strip_prefix("mod ")?
                        .strip_suffix(';')
                })
                .collect()
        };
        let library = modules(include_str!("lib.rs"));
        assert!(library.contains(&"daemon"), "lib.rs declares {library:?}");
        let twice: Vec<_> = modules(include_str!("main.rs"))
            .into_iter()
            .filter(|module| library.contains(module))
            .collect();
        assert!(twice.is_empty(), "compiled twice: {twice:?}");
    }

    /// A spoke's SSH port is `--ssh-port`, never the global `--port` (the
    /// API's port): `--port 22` once sent the CLI to the API on port 22.
    #[test]
    fn a_spokes_ssh_port_is_not_the_api_port() {
        let cli = Cli::try_parse_from([
            "aegis",
            "--workspace",
            "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d",
            "edge",
            "spoke",
            "register",
            "--name",
            "fleet-node-1",
            "--hub",
            "8b37f62b-2139-491a-8275-cddfc66d9559",
            "--address",
            "10.201.0.11",
            "--ssh-port",
            "2222",
            "--user",
            "root",
            "--host-key",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFNxPN0O+zNATKt9Ra8qfu4if/1f/1iBnxTE5gMfyuC2",
            "--ssh-key",
            "hubs/ring#private_key",
        ])
        .unwrap();
        assert_eq!(cli.port, None, "the API port is untouched");
    }

    /// `--workspace` is global: it is accepted after any subcommand.
    #[test]
    fn workspace_is_a_global_flag() {
        let cli = Cli::try_parse_from([
            "aegis",
            "secret",
            "list",
            "--store",
            "host-state",
            "--workspace",
            "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d",
        ])
        .unwrap();
        assert_eq!(
            cli.workspace.as_deref(),
            Some("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d")
        );
    }
}
