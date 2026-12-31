// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Postgres-backed [`ClusterEnrolmentTokenRepository`] (security audit 002 §4.9).
//!
//! Issuing and single-use, atomic redemption of cluster enrolment tokens.
//! Token format is `<token_id>.<secret>`; rows store the SHA-256 of the
//! secret (migration 030), never the secret. Redemption is enforced via
//! `UPDATE ... WHERE redeemed_at IS NULL RETURNING node_id` — if the row is
//! already redeemed (or missing) the RETURNING clause yields no rows and we
//! surface `NotFound`. Node-binding mismatch is verified BEFORE the update so
//! a hostile caller cannot consume a legitimate node's token by guessing its
//! identity. The role the token was issued for (migration 193) is verified
//! there too.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPool;
use sqlx::Row;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use super::postgres_repo::parse_role_str;
use crate::domain::cluster::{
    ClusterEnrolmentTokenError, ClusterEnrolmentTokenRepository, NodeId, NodeRole,
};

pub struct PgClusterEnrolmentTokenRepository {
    pool: PgPool,
}

/// An enrolment token as [`PgClusterEnrolmentTokenRepository::issue`] issued
/// it. `token` is `<token_id>.<secret>`, the one place the secret exists: the
/// row holds only its SHA-256. Deliberately not `Debug`, so the value is not
/// printed by accident.
pub struct IssuedEnrolmentToken {
    /// The row's id, the part of the token before the `.`.
    pub token_id: Uuid,
    /// The node the token admits.
    pub node_id: NodeId,
    /// The role it admits the node under.
    pub role: NodeRole,
    /// When the token stops admitting.
    pub exp: DateTime<Utc>,
    /// The value the worker presents as `spec.cluster.controller.token`.
    pub token: String,
}

impl PgClusterEnrolmentTokenRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    fn parse_token(token: &str) -> Result<(Uuid, &str), ClusterEnrolmentTokenError> {
        let (id_part, secret) = token
            .split_once('.')
            .ok_or(ClusterEnrolmentTokenError::Malformed)?;
        let token_id =
            Uuid::parse_str(id_part).map_err(|_| ClusterEnrolmentTokenError::Malformed)?;
        if secret.is_empty() {
            return Err(ClusterEnrolmentTokenError::Malformed);
        }
        Ok((token_id, secret))
    }

    fn hash_secret(secret: &str) -> Vec<u8> {
        let mut hasher = Sha256::new();
        hasher.update(secret.as_bytes());
        hasher.finalize().to_vec()
    }

    /// Issue a single-use enrolment token bound to `node_id` and `role`, valid
    /// for `ttl` (DEC-59 clause 8; aegis-architecture ITEM-76): one row holding
    /// the node, the role, the SHA-256 of a fresh 256-bit secret and `exp`, redeemed
    /// later by [`ClusterEnrolmentTokenRepository::redeem`] exactly once.
    ///
    /// # Errors
    ///
    /// [`ClusterEnrolmentTokenError::Other`] for a lifetime that is not
    /// positive or a role `AttestNode` admits without a token or not at all
    /// (nothing is written), and for a database failure.
    pub async fn issue(
        &self,
        node_id: &NodeId,
        role: NodeRole,
        ttl: chrono::Duration,
    ) -> Result<IssuedEnrolmentToken, ClusterEnrolmentTokenError> {
        if ttl <= chrono::Duration::zero() {
            return Err(ClusterEnrolmentTokenError::Other(anyhow::anyhow!(
                "an enrolment token needs a positive lifetime"
            )));
        }
        match role {
            NodeRole::Controller | NodeRole::Worker | NodeRole::Hybrid => {}
            NodeRole::Edge | NodeRole::RelayCoordinator => {
                return Err(ClusterEnrolmentTokenError::Other(anyhow::anyhow!(
                    "an enrolment token admits a controller, a worker or a hybrid node, not {role:?}"
                )));
            }
        }
        let mut secret_bytes = [0u8; 32];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut secret_bytes);
        let secret = hex::encode(secret_bytes);
        let token_id = Uuid::new_v4();
        let exp = Utc::now() + ttl;
        sqlx::query(
            r#"
            INSERT INTO cluster_enrolment_tokens (token_id, node_id, secret_hash, exp, role)
            VALUES ($1, $2, $3, $4, $5)
            "#,
        )
        .bind(token_id)
        .bind(node_id.0)
        .bind(Self::hash_secret(&secret))
        .bind(exp)
        .bind(format!("{role:?}").to_lowercase())
        .execute(&self.pool)
        .await
        .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;
        Ok(IssuedEnrolmentToken {
            token_id,
            node_id: *node_id,
            role,
            exp,
            token: format!("{token_id}.{secret}"),
        })
    }
}

#[async_trait]
impl ClusterEnrolmentTokenRepository for PgClusterEnrolmentTokenRepository {
    async fn redeem(
        &self,
        token: &str,
        presented_node_id: &NodeId,
        presented_role: NodeRole,
    ) -> Result<NodeId, ClusterEnrolmentTokenError> {
        let (token_id, secret) = Self::parse_token(token)?;
        let presented_secret_hash = Self::hash_secret(secret);

        // Look up the row by token_id (do NOT yet redeem). We need to verify
        // the secret, the node_id and the role before consuming the token,
        // otherwise a hostile caller could burn a legitimate node's token by
        // guessing the token_id.
        let row = sqlx::query(
            r#"
            SELECT node_id, secret_hash, exp, redeemed_at, role
              FROM cluster_enrolment_tokens
             WHERE token_id = $1
            "#,
        )
        .bind(token_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;

        let row = row.ok_or(ClusterEnrolmentTokenError::NotFound)?;
        let bound_node_id: Uuid = row
            .try_get("node_id")
            .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;
        let stored_secret_hash: Vec<u8> = row
            .try_get("secret_hash")
            .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;
        let exp: DateTime<Utc> = row
            .try_get("exp")
            .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;
        let redeemed_at: Option<DateTime<Utc>> = row
            .try_get("redeemed_at")
            .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;

        let stored_role: Option<String> = row
            .try_get("role")
            .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;

        if redeemed_at.is_some() {
            return Err(ClusterEnrolmentTokenError::NotFound);
        }
        if exp < Utc::now() {
            return Err(ClusterEnrolmentTokenError::Expired(exp));
        }
        if presented_secret_hash.ct_eq(&stored_secret_hash).unwrap_u8() != 1 {
            // Treat hash mismatch as NotFound — leaks no information about
            // whether the token_id exists.
            return Err(ClusterEnrolmentTokenError::NotFound);
        }
        let bound = NodeId(bound_node_id);
        if &bound != presented_node_id {
            return Err(ClusterEnrolmentTokenError::NodeIdMismatch {
                bound,
                presented: *presented_node_id,
            });
        }
        let stored_role = stored_role.ok_or(ClusterEnrolmentTokenError::NoRole)?;
        let bound_role = parse_role_str(&stored_role).map_err(ClusterEnrolmentTokenError::Other)?;
        if bound_role != presented_role {
            return Err(ClusterEnrolmentTokenError::RoleMismatch {
                bound: bound_role,
                presented: presented_role,
            });
        }

        // Atomic single-use: only succeeds if redeemed_at is still NULL.
        let updated = sqlx::query(
            r#"
            UPDATE cluster_enrolment_tokens
               SET redeemed_at = NOW()
             WHERE token_id = $1
               AND redeemed_at IS NULL
            RETURNING node_id
            "#,
        )
        .bind(token_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ClusterEnrolmentTokenError::Other(e.into()))?;

        if updated.is_none() {
            // Lost the race against a concurrent redemption.
            return Err(ClusterEnrolmentTokenError::NotFound);
        }
        Ok(bound)
    }
}
