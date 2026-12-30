// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Edge Mode Infrastructure (ADR-117)
//!
//! Postgres-backed repositories and gRPC handlers for the AEGIS Edge Daemon
//! aggregate. See `crate::domain::edge` for the trait contracts implemented
//! here.

pub mod command_seal;
pub mod connection_registry;
pub mod controller_keys;
pub mod edge_runs;
pub mod enrollment_issue_log;
pub mod enrollment_token_repo;
pub mod fleet_owners;
pub mod group_repo;
pub mod grpc_stream;
pub mod placed_runs;
pub mod postgres_repo;
pub mod ring_repo;
pub mod run_host;
pub mod run_network_mux;
pub mod run_sockets;
pub mod run_stand_in;
pub mod runs_on_host;
pub mod runs_orders;
pub mod runs_wire;
pub mod secret_log;
pub mod service_orders;
pub mod service_runs;
pub mod service_tickets;
pub mod service_transit;
pub mod service_uplink;
pub mod spoke_repo;
pub mod stream_owners;

pub use connection_registry::{
    EdgeCommandTx, EdgeConnectionGuard, EdgeConnectionRegistry, PendingEdgeCalls,
};
pub use controller_keys::{ControllerKeys, PublishedControllerKeys};
pub use enrollment_issue_log::PgEnrollmentIssueLog;
pub use enrollment_token_repo::PgEnrollmentTokenRepository;
pub use fleet_owners::{FleetCommandOwners, PgFleetCommandOwners};
pub use group_repo::PgEdgeGroupRepository;
pub use postgres_repo::PgEdgeDaemonRepository;
pub use ring_repo::PgHubRingRepository;
pub use spoke_repo::PgSpokeRepository;
pub use stream_owners::{EdgeStreamOwners, PgEdgeStreamOwners};
