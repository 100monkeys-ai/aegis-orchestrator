// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # IAM Infrastructure Layer (BC-13, ADR-041)
//!
//! Implements [`crate::domain::iam::IdentityProvider`] using JWKS endpoint
//! fetching, JWT signature verification, and claim extraction.

pub mod keycloak_admin_client;
pub mod keycloak_iam_service;
pub mod keycloak_operator_role_lookup;
pub mod keycloak_person_profiles;
#[cfg(test)]
mod realm_clients_metric_tests;
pub mod realm_family_directory;

pub use keycloak_iam_service::StandardIamService;
pub use realm_family_directory::RepositoryRealmFamilyDirectory;
