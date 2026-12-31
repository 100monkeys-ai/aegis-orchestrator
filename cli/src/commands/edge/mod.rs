// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! ADR-117 `aegis edge` subcommand family.

use clap::{Args, Subcommand};

use crate::output::OutputFormat;

pub mod bootstrap;
pub mod client;
pub mod daemon;
pub mod daemon_release;
pub mod enroll;
pub mod fleet;
pub mod group;
pub mod grpc;
pub mod handshake;
pub mod host_apply;
pub mod host_detection;
pub mod host_facts;
pub mod host_run;
pub mod install_host;
pub mod keys;
pub mod logout;
pub mod ls;
pub mod pinned_keys;
pub mod ring;
#[cfg(test)]
mod seal_fake;
pub mod selector;
pub mod service;
pub mod spoke;
pub mod status;
pub mod tag;
pub mod token;

#[derive(Debug, Args)]
pub struct EdgeArgs {
    #[command(subcommand)]
    pub command: EdgeCommand,
}

#[derive(Debug, Subcommand)]
pub enum EdgeCommand {
    /// Redeem an enrollment token and bootstrap local edge state.
    Enroll(enroll::EnrollArgs),
    /// Run the long-lived ConnectEdge lifecycle (bidi stream + heartbeats);
    /// `daemon release` installs a daemon release on a workspace's hosts.
    Daemon(daemon::DaemonArgs),
    /// Show local daemon status, tenant binding and capabilities.
    Status(status::StatusArgs),
    /// Local revocation: remove the entire edge state directory from disk.
    Logout(logout::LogoutArgs),
    /// List edges visible to the current operator (operator-side).
    Ls(ls::LsArgs),
    /// Operator-managed tag mutation.
    #[command(subcommand)]
    Tag(tag::TagCommand),
    /// Edge group operations.
    #[command(subcommand)]
    Group(group::GroupCommand),
    /// Fleet (multi-target) operations.
    #[command(subcommand)]
    Fleet(fleet::FleetCommand),
    /// Local key rotation operations.
    #[command(subcommand)]
    Keys(keys::KeysCommand),
    /// NodeSecurityToken refresh.
    #[command(subcommand)]
    Token(token::TokenCommand),
    /// OS-level service unit management (install/uninstall/status/restart/logs).
    #[command(subcommand)]
    Service(service::ServiceCommand),
    /// A workspace's hub rings: hubs that heal their own ring.
    #[command(subcommand)]
    Ring(ring::RingCommand),
    /// The hosts a workspace's hubs reach over SSH.
    #[command(subcommand)]
    Spoke(spoke::SpokeCommand),
    /// Apply a host state from standard input (run on a spoke by its hub).
    #[command(hide = true)]
    HostApply(host_apply::HostApplyArgs),
    /// Read this host's facts (run on a spoke by its hub).
    #[command(hide = true)]
    HostFacts(host_facts::HostFactsArgs),
    /// Run one command or one checkout from standard input (run on a spoke
    /// by its hub).
    #[command(hide = true)]
    HostRun(host_run::HostRunArgs),
    /// Install this executable as a managed host's edge daemon (run on a
    /// spoke by its hub).
    #[command(hide = true)]
    InstallHost(install_host::InstallHostArgs),
}

pub async fn run(
    args: EdgeArgs,
    output: OutputFormat,
    api_host: &str,
    api_port: u16,
) -> anyhow::Result<()> {
    match args.command {
        EdgeCommand::Enroll(a) => enroll::run(a, output).await,
        EdgeCommand::Daemon(daemon::DaemonArgs {
            command: Some(daemon::DaemonCommand::Release(a)),
            ..
        }) => daemon_release::run(a, api_host, api_port, output).await,
        EdgeCommand::Daemon(a) => daemon::run(a).await,
        EdgeCommand::Status(a) => status::run(a, output).await,
        EdgeCommand::Logout(a) => logout::run(a, api_host, api_port).await,
        EdgeCommand::Ls(a) => ls::run(a, api_host, api_port, output).await,
        EdgeCommand::Tag(c) => tag::run(c, api_host, api_port).await,
        EdgeCommand::Group(c) => group::run(c, api_host, api_port).await,
        EdgeCommand::Fleet(c) => fleet::run(c, api_host, api_port, output).await,
        EdgeCommand::Keys(c) => keys::run(c, api_host, api_port).await,
        EdgeCommand::Token(c) => token::run(c).await,
        EdgeCommand::Service(c) => service::run(c).await,
        EdgeCommand::Ring(c) => ring::run(c, api_host, api_port, output).await,
        EdgeCommand::Spoke(c) => spoke::run(c, api_host, api_port, output).await,
        EdgeCommand::HostApply(a) => host_apply::run(a).await,
        EdgeCommand::HostFacts(a) => host_facts::run(a).await,
        EdgeCommand::HostRun(a) => host_run::run(a).await,
        EdgeCommand::InstallHost(a) => install_host::run(a).await,
    }
}
