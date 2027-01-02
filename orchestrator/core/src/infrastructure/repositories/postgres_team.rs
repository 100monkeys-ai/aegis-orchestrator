// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # PostgreSQL Team Repositories (ADR-111)
//!
//! Production implementations for [`TeamRepository`],
//! [`MembershipRepository`], and [`TeamInvitationRepository`] backed by the
//! `teams`, `team_memberships`, and `team_invitations` tables introduced in
//! migration `022_teams.sql`.

use std::str::FromStr;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgPool;
use sqlx::Row;
use uuid::Uuid;

use crate::domain::repository::RepositoryError;
use crate::domain::team::{
    InvitationStatus, InvitationTokenDigest, Membership, MembershipRepository, MembershipRole,
    MembershipStatus, Team, TeamId, TeamInvitation, TeamInvitationId, TeamInvitationRepository,
    TeamRepository, TeamSlug, TeamStatus,
};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;

// ============================================================================
// The columns the mapping helpers take
// ============================================================================

macro_rules! teams {
    ($rest:literal) => {
        concat!(
            "SELECT id, slug, display_name, owner_user_id, tenant_id, tier, status, created_at, ",
            "updated_at FROM teams ",
            $rest
        )
    };
}

macro_rules! memberships {
    ($rest:literal) => {
        concat!(
            "SELECT team_id, user_id, role, status, joined_at, revoked_at FROM team_memberships ",
            $rest
        )
    };
}

macro_rules! invitations {
    ($rest:literal) => {
        concat!(
            "SELECT id, team_id, invitee_email, token_hash, status, expires_at, invited_by, ",
            "created_at, accepted_at, cancelled_at FROM team_invitations ",
            $rest
        )
    };
}

// ============================================================================
// Mapping helpers
// ============================================================================

fn tier_to_str(tier: &TenantTier) -> &'static str {
    match tier {
        TenantTier::Free => "free",
        TenantTier::Pro => "pro",
        TenantTier::Business => "business",
        TenantTier::Enterprise => "enterprise",
        TenantTier::System => "system",
    }
}

pub(super) fn parse_tier(s: &str) -> Result<TenantTier, RepositoryError> {
    match s {
        "free" => Ok(TenantTier::Free),
        "pro" => Ok(TenantTier::Pro),
        "business" => Ok(TenantTier::Business),
        "enterprise" => Ok(TenantTier::Enterprise),
        "system" => Ok(TenantTier::System),
        other => Err(RepositoryError::Serialization(format!(
            "unknown tier: {other}"
        ))),
    }
}

fn row_to_team(row: &sqlx::postgres::PgRow) -> Result<Team, RepositoryError> {
    let id: Uuid = row.get("id");
    let slug_str: String = row.get("slug");
    let slug = TeamSlug::parse(&slug_str)
        .map_err(|e| RepositoryError::Serialization(format!("invalid team slug: {e}")))?;
    let tenant_id_str: String = row.get("tenant_id");
    let tenant_id = TenantId::from_string(&tenant_id_str)
        .map_err(|e| RepositoryError::Serialization(format!("invalid tenant id: {e}")))?;
    let tier_str: String = row.get("tier");
    // A status that cannot be read is an error, never an active team
    // (ADR-111).
    let status_str: String = row
        .try_get("status")
        .map_err(|e| RepositoryError::Serialization(format!("unreadable team status: {e}")))?;
    let status = status_str
        .parse::<TeamStatus>()
        .map_err(RepositoryError::Serialization)?;
    Ok(Team {
        id: TeamId(id),
        slug,
        display_name: row.get("display_name"),
        owner_user_id: row.get("owner_user_id"),
        tier: parse_tier(&tier_str)?,
        tenant_id,
        status,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        domain_events: Vec::new(),
    })
}

fn row_to_membership(row: &sqlx::postgres::PgRow) -> Result<Membership, RepositoryError> {
    let team_id: Uuid = row.get("team_id");
    let role_str: String = row.get("role");
    let status_str: String = row.get("status");
    let revoked_at: Option<DateTime<Utc>> = row.get("revoked_at");
    Ok(Membership {
        team_id: TeamId(team_id),
        user_id: row.get("user_id"),
        role: MembershipRole::from_str(&role_str).map_err(RepositoryError::Serialization)?,
        status: MembershipStatus::from_str(&status_str).map_err(RepositoryError::Serialization)?,
        joined_at: row.get("joined_at"),
        revoked_at,
    })
}

fn row_to_invitation(row: &sqlx::postgres::PgRow) -> Result<TeamInvitation, RepositoryError> {
    let id: Uuid = row.get("id");
    let team_id: Uuid = row.get("team_id");
    let status_str: String = row.get("status");
    let accepted_at: Option<DateTime<Utc>> = row.get("accepted_at");
    let cancelled_at: Option<DateTime<Utc>> = row.get("cancelled_at");
    Ok(TeamInvitation {
        id: TeamInvitationId(id),
        team_id: TeamId(team_id),
        invitee_email: row.get("invitee_email"),
        token_hash: InvitationTokenDigest::from_stored(row.get::<String, _>("token_hash"))
            .map_err(RepositoryError::Serialization)?,
        status: InvitationStatus::from_str(&status_str).map_err(RepositoryError::Serialization)?,
        expires_at: row.get("expires_at"),
        invited_by: row.get("invited_by"),
        created_at: row.get("created_at"),
        accepted_at,
        cancelled_at,
        domain_events: Vec::new(),
    })
}

// ============================================================================
// PgTeamRepository
// ============================================================================

pub struct PgTeamRepository {
    pool: PgPool,
}

impl PgTeamRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl TeamRepository for PgTeamRepository {
    async fn save(&self, team: &Team) -> Result<(), RepositoryError> {
        let saved = sqlx::query(
            r#"
            INSERT INTO teams (
                id, slug, display_name, owner_user_id, tier, tenant_id, status,
                created_at, updated_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
            ON CONFLICT (id) DO UPDATE SET
                display_name = EXCLUDED.display_name,
                tier = EXCLUDED.tier,
                status = EXCLUDED.status,
                updated_at = EXCLUDED.updated_at
            WHERE teams.tenant_id = EXCLUDED.tenant_id
            "#,
        )
        .bind(team.id.0)
        .bind(team.slug.as_str())
        .bind(&team.display_name)
        .bind(&team.owner_user_id)
        .bind(tier_to_str(&team.tier))
        .bind(team.tenant_id.as_str())
        .bind(team.status.as_str())
        .bind(team.created_at)
        .bind(team.updated_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        // Only the saving tenant's own row is updated (ADR-056;
        // aegis-architecture ITEM-476).
        if saved.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "team {} is not tenant {}'s; nothing was saved",
                team.id.0,
                team.tenant_id.as_str()
            )));
        }
        Ok(())
    }

    async fn find_by_id(&self, id: &TeamId) -> Result<Option<Team>, RepositoryError> {
        let row = sqlx::query(teams!("WHERE id = $1"))
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(row_to_team).transpose()
    }

    async fn find_by_slug(&self, slug: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        let row = sqlx::query(teams!("WHERE slug = $1"))
            .bind(slug.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(row_to_team).transpose()
    }

    async fn find_by_owner(&self, owner_user_id: &str) -> Result<Vec<Team>, RepositoryError> {
        let rows = sqlx::query(teams!("WHERE owner_user_id = $1 ORDER BY created_at"))
            .bind(owner_user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        rows.iter().map(row_to_team).collect()
    }

    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError> {
        let row = sqlx::query(teams!("WHERE tenant_id = $1"))
            .bind(tenant_id.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(row_to_team).transpose()
    }

    async fn delete(&self, id: &TeamId) -> Result<(), RepositoryError> {
        // The end of the team's billing and its whole tree in the vault are
        // owed in the same transaction (migrations 205 and 077).
        let db = |e: sqlx::Error| RepositoryError::Database(e.to_string());
        let mut tx = self.pool.begin().await.map_err(db)?;
        let gone: Option<(String, String)> =
            sqlx::query_as("DELETE FROM teams WHERE id = $1 RETURNING tenant_id, owner_user_id")
                .bind(id.0)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db)?;
        if let Some((tenant, owner)) = &gone {
            // The tenant row is kept and marked deleted; the edge store
            // refuses to enrol under it, so an enrolment token issued to the
            // team before now enrols nothing. Its row comes before the edges,
            // as it does in an enrolment, which holds it meanwhile.
            sqlx::query(
                "UPDATE tenants SET status = 'deleted', \
                 deleted_at = CASE WHEN status = 'deleted' \
                     THEN COALESCE(deleted_at, NOW()) ELSE NOW() END, \
                 updated_at = NOW() \
                 WHERE slug = $1",
            )
            .bind(tenant)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            // ADR-111 Addendum, DEC-111 clause 8 (aegis-architecture ITEM-12):
            // the team's edges are revoked in the same transaction, marked
            // Revoked with their rows kept and every token of each
            // blacklisted until it expires. Every edge envelope and a held
            // stream's re-check refuse a revoked edge (ADR-117 §C).
            crate::infrastructure::edge::postgres_repo::revoke_tenant_edges(
                &mut tx,
                tenant,
                Utc::now() + crate::application::cluster::node_token::NODE_TOKEN_TTL,
            )
            .await
            .map_err(db)?;
            super::postgres_team_bill_queue::owe_end(&mut tx, tenant, owner)
                .await
                .map_err(db)?;
        }
        if let Some(tree) = gone
            .and_then(|(tenant, _)| TenantId::from_string(&tenant).ok())
            .as_ref()
            .and_then(crate::application::vault_delete_outbox::owned_tree)
        {
            super::postgres_vault_delete_queue::enqueue_late(&mut tx, &tree.0, &tree.1, true)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(())
    }
}

// ============================================================================
// PgMembershipRepository
// ============================================================================

pub struct PgMembershipRepository {
    pool: PgPool,
}

impl PgMembershipRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MembershipRepository for PgMembershipRepository {
    async fn save(&self, membership: &Membership) -> Result<(), RepositoryError> {
        let saved = sqlx::query(
            r#"
            INSERT INTO team_memberships (
                team_id, user_id, role, status, joined_at, revoked_at
            )
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (team_id, user_id) DO UPDATE SET
                role = EXCLUDED.role,
                status = EXCLUDED.status,
                revoked_at = EXCLUDED.revoked_at
            WHERE team_memberships.role <> 'owner' OR EXCLUDED.role = 'owner'
            "#,
        )
        .bind(membership.team_id.0)
        .bind(&membership.user_id)
        .bind(membership.role.as_str())
        .bind(membership.status.as_str())
        .bind(membership.joined_at)
        .bind(membership.revoked_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        // They became the Owner after the change was decided.
        if saved.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "the member {} is the owner of team {} now; nothing was saved",
                membership.user_id, membership.team_id
            )));
        }
        Ok(())
    }

    async fn find_by_team(&self, team_id: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        let rows = sqlx::query(memberships!("WHERE team_id = $1"))
            .bind(team_id.0)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        rows.iter().map(row_to_membership).collect()
    }

    async fn find_by_user(&self, user_id: &str) -> Result<Vec<Membership>, RepositoryError> {
        let rows = sqlx::query(memberships!("WHERE user_id = $1"))
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        rows.iter().map(row_to_membership).collect()
    }

    async fn find_active_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<Membership>, RepositoryError> {
        let rows = sqlx::query(memberships!("WHERE user_id = $1 AND status = 'active'"))
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        rows.iter().map(row_to_membership).collect()
    }

    async fn find_active_team_tenants_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        // JOIN teams ↔ team_memberships and project the t-{uuid} tenant slug
        // for every active membership in a team that is not suspended. This
        // is the source list for the `team_memberships` Keycloak attribute /
        // JWT claim consumed by the upstream MCP middleware, which admits a
        // team context on the claim alone (DEC-115 CLAUSE-925, CLAUSE-926;
        // zaru ITEM-1500): a suspended team's tenant is never named in it.
        let rows = sqlx::query(
            "SELECT t.tenant_id AS tenant_id \
             FROM team_memberships m \
             JOIN teams t ON t.id = m.team_id \
             WHERE m.user_id = $1 AND m.status = 'active' AND t.status = 'active'",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let tenant_id: String = row.get("tenant_id");
            out.push(tenant_id);
        }
        Ok(out)
    }

    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &TeamId,
    ) -> Result<bool, RepositoryError> {
        let row = sqlx::query(
            "SELECT 1 AS x FROM team_memberships \
             WHERE user_id = $1 AND team_id = $2 AND status = 'active' LIMIT 1",
        )
        .bind(user_id)
        .bind(team_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(row.is_some())
    }

    async fn count_active(&self, team_id: &TeamId) -> Result<u32, RepositoryError> {
        let row = sqlx::query(
            "SELECT COUNT(*)::BIGINT AS c FROM team_memberships \
             WHERE team_id = $1 AND status = 'active'",
        )
        .bind(team_id.0)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        let count: i64 = row.get("c");
        Ok(count as u32)
    }

    async fn revoke(&self, team_id: &TeamId, user_id: &str) -> Result<(), RepositoryError> {
        let db = |e: sqlx::Error| RepositoryError::Database(e.to_string());
        let mut tx = self.pool.begin().await.map_err(db)?;
        super::postgres_team_bill_queue::lock_members(&mut tx, team_id)
            .await
            .map_err(db)?;
        let ended = sqlx::query(
            "UPDATE team_memberships SET status = 'revoked', revoked_at = NOW() \
             WHERE team_id = $1 AND user_id = $2 AND role <> 'owner'",
        )
        .bind(team_id.0)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if ended.rows_affected() == 0 {
            return Err(RepositoryError::NotFound(format!(
                "team {team_id} has no member {user_id} whose membership can end"
            )));
        }
        super::postgres_team_ownership::end_for_member(&mut tx, team_id, user_id)
            .await
            .map_err(db)?;
        // What the person confirmed here ends with their membership, and
        // coming back does not bring it back (aegis-architecture ITEM-522).
        super::postgres_provider_read_confirmation::end_for_member(&mut tx, team_id.0, user_id)
            .await
            .map_err(db)?;
        // What the person kept for themselves alone in the team goes with
        // their membership, each secret's delete owed here; what they shared
        // with the team stays (Zaru ADR-0085 S10).
        super::postgres_credential::end_for_member(&mut tx, team_id.0, user_id)
            .await
            .map_err(db)?;
        super::postgres_team_bill_queue::store_seats(&mut tx, team_id)
            .await
            .map_err(db)?;
        tx.commit().await.map_err(db)
    }
}

// ============================================================================
// PgTeamInvitationRepository
// ============================================================================

pub struct PgTeamInvitationRepository {
    pool: PgPool,
}

impl PgTeamInvitationRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl TeamInvitationRepository for PgTeamInvitationRepository {
    async fn save(&self, invitation: &TeamInvitation) -> Result<(), RepositoryError> {
        sqlx::query(
            r#"
            INSERT INTO team_invitations (
                id, team_id, invitee_email, token_hash, status, expires_at,
                invited_by, created_at, accepted_at, cancelled_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            ON CONFLICT (id) DO UPDATE SET
                status = EXCLUDED.status,
                accepted_at = EXCLUDED.accepted_at,
                cancelled_at = EXCLUDED.cancelled_at
            "#,
        )
        .bind(invitation.id.0)
        .bind(invitation.team_id.0)
        .bind(&invitation.invitee_email)
        // The digest of the token; the token itself is never stored.
        .bind(invitation.token_hash.as_str())
        .bind(invitation.status.as_str())
        .bind(invitation.expires_at)
        .bind(&invitation.invited_by)
        .bind(invitation.created_at)
        .bind(invitation.accepted_at)
        .bind(invitation.cancelled_at)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(())
    }

    async fn find_by_id(
        &self,
        id: &TeamInvitationId,
    ) -> Result<Option<TeamInvitation>, RepositoryError> {
        let row = sqlx::query(invitations!("WHERE id = $1"))
            .bind(id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(row_to_invitation).transpose()
    }

    async fn find_by_token_hash(
        &self,
        token_hash: &InvitationTokenDigest,
    ) -> Result<Option<TeamInvitation>, RepositoryError> {
        let row = sqlx::query(invitations!("WHERE token_hash = $1"))
            .bind(token_hash.as_str())
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        row.as_ref().map(row_to_invitation).transpose()
    }

    async fn find_pending_by_team(
        &self,
        team_id: &TeamId,
    ) -> Result<Vec<TeamInvitation>, RepositoryError> {
        let rows = sqlx::query(invitations!("WHERE team_id = $1 AND status = 'pending'"))
            .bind(team_id.0)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| RepositoryError::Database(e.to_string()))?;
        rows.iter().map(row_to_invitation).collect()
    }

    async fn accept(
        &self,
        id: &TeamInvitationId,
        membership: &Membership,
    ) -> Result<Option<Membership>, RepositoryError> {
        let failed = |e: sqlx::Error| RepositoryError::Database(e.to_string());
        let mut tx = self.pool.begin().await.map_err(failed)?;
        super::postgres_team_bill_queue::lock_members(&mut tx, &membership.team_id)
            .await
            .map_err(failed)?;
        let accepted = sqlx::query(
            "UPDATE team_invitations SET status = 'accepted', accepted_at = NOW() \
             WHERE id = $1 AND status = 'pending' AND expires_at > NOW()",
        )
        .bind(id.0)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        if accepted.rows_affected() == 0 {
            return Ok(None);
        }
        sqlx::query(
            r#"
            INSERT INTO team_memberships (
                team_id, user_id, role, status, joined_at, revoked_at
            )
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (team_id, user_id) DO UPDATE SET
                role = EXCLUDED.role,
                status = EXCLUDED.status,
                revoked_at = EXCLUDED.revoked_at
            WHERE team_memberships.status <> 'active'
            "#,
        )
        .bind(membership.team_id.0)
        .bind(&membership.user_id)
        .bind(membership.role.as_str())
        .bind(membership.status.as_str())
        .bind(membership.joined_at)
        .bind(membership.revoked_at)
        .execute(&mut *tx)
        .await
        .map_err(failed)?;
        let stored = sqlx::query(memberships!("WHERE team_id = $1 AND user_id = $2"))
            .bind(membership.team_id.0)
            .bind(&membership.user_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(failed)?;
        let stored = row_to_membership(&stored)?;
        super::postgres_team_bill_queue::store_seats(&mut tx, &membership.team_id)
            .await
            .map_err(failed)?;
        tx.commit().await.map_err(failed)?;
        Ok(Some(stored))
    }

    async fn cancel(&self, id: &TeamInvitationId) -> Result<bool, RepositoryError> {
        let cancelled = sqlx::query(
            "UPDATE team_invitations SET status = 'cancelled', cancelled_at = NOW() \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(id.0)
        .execute(&self.pool)
        .await
        .map_err(|e| RepositoryError::Database(e.to_string()))?;
        Ok(cancelled.rows_affected() > 0)
    }
}
