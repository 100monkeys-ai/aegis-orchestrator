// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Command implementations for AEGIS CLI
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for mod

pub mod agent;
mod archived_runs;
pub mod auth;
pub mod builtins;
pub mod config;
pub mod credential;
pub mod daemon;
#[cfg(test)]
mod database_schema_tests;
pub mod db;
pub mod down;
pub mod edge;
pub mod fuse_daemon;
mod fuse_mount_cleanup;
pub mod init;
pub mod nal_forward;
pub mod node;
pub mod platform;
mod private_file;
pub mod profile;
pub mod restart;
pub mod seal;
pub mod secret;
pub mod state;
pub mod status;
pub mod task;
pub mod uninstall;
pub mod up;
pub mod workflow;
pub mod workspace;

pub use self::agent::AgentCommand;
pub use self::config::ConfigCommand;
pub use self::credential::CredentialCommand;
pub use self::daemon::DaemonCommand;
pub use self::down::DownArgs;
pub use self::fuse_daemon::FuseDaemonCommand;
pub use self::init::InitArgs;
pub use self::node::NodeCommand;
pub use self::restart::RestartArgs;
pub use self::secret::SecretCommand;
pub use self::status::StatusArgs;
pub use self::task::TaskCommand;
pub use self::uninstall::UninstallArgs;
pub use self::up::UpArgs;
pub use self::workflow::WorkflowCommand;
pub mod update;
pub use self::update::UpdateCommand;
