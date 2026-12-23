// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # aegis-core
//!
//! The central orchestration crate for AEGIS. This crate is the runtime heart of the
//! system — it owns the domain model, application use-cases, infrastructure wiring,
//! and gRPC/HTTP presentation surfaces for all major bounded contexts.
//!
//! ## Bounded Contexts Implemented
//!
//! | Bounded Context | Domain files | Key ADR |
//! |---|---|---|
//! | **BC-1 Agent Lifecycle** | [`domain::agent`] | – |
//! | **BC-2 Execution** | [`domain::execution`], [`domain::supervisor`] | ADR-005 |
//! | **BC-3 Workflow Orchestration** | [`domain::workflow`] | ADR-015 |
//! | **BC-4 Security Policy** | [`domain::policy`], [`domain::security_context`] | ADR-035 |
//! | **BC-7 Storage Gateway** | [`domain::volume`], [`domain::fsal`] | ADR-032, ADR-036 |
//! | **BC-11 Secrets & Identity** | [`infrastructure::secrets_manager`] | ADR-034 |
//! | **BC-12 SEAL Protocol** | [`domain::seal_session`] | ADR-035 |
//!
//! ## Layer Structure
//!
//! ```text
//! presentation/   ← gRPC server (tonic), HTTP API (axum)
//!     ↓
//! application/    ← Use-cases, service traits, orchestration
//!     ↓
//! domain/         ← Aggregates, value objects, domain events, repository traits
//!     ↓
//! infrastructure/ ← Postgres repos, Docker runtime, NFS server, SEAL, LLM adapters
//! ```
//!
//! ## Integration Tests
//!
//! See `orchestrator/core/tests/` for integration tests covering the NFS gateway,
//! validation events, and Temporal workflow mapping.

pub mod api;
pub mod application;
pub mod domain;
pub mod infrastructure;
pub mod presentation;

/// The Temporal worker's template helpers, shared with the integration tests.
#[cfg(test)]
#[path = "../tests/worker_templates/mod.rs"]
mod worker_templates;

pub use domain::*;
