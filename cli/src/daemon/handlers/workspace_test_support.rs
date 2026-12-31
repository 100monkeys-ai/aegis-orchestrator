// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the tests of the volume, canvas and script routes share: a team with two
//! members and a person outside it, two people of one company's tenant, a
//! request that names a workspace as Zaru Web does, and volumes in memory.

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use reqwest::Method;
use serde_json::Value;

use aegis_orchestrator_core::application::volume_manager::VolumeService;
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::repository::VolumeRepository;
use aegis_orchestrator_core::domain::runtime::InstanceId;
use aegis_orchestrator_core::domain::team::{
    Membership, MembershipRepository, MembershipRole, Team, TeamRepository,
};
use aegis_orchestrator_core::domain::tenancy::TenantTier;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::volume::{
    AccessMode, StorageClass, Volume, VolumeBackend, VolumeId, VolumeMount, VolumeOwnership,
    VolumeStatus,
};
use aegis_orchestrator_core::infrastructure::repositories::InMemoryVolumeRepository;

use crate::daemon::handlers::test_support::{
    consumer, identity_provider, serve_with_teams, tenant_user, Memberships, Teams,
};

pub(crate) const MEMBER: &str = "5a2e0000-team-member";
pub(crate) const SECOND_MEMBER: &str = "6c1d0000-second-member";
const OUTSIDER: &str = "7b3f0000-not-a-member";

/// `MEMBER`'s own workspace.
pub(crate) fn own_workspace() -> TenantId {
    TenantId::for_consumer_user(MEMBER).unwrap()
}

fn on_pro(sub: &str) -> UserIdentity {
    let mut identity = consumer(sub);
    if let IdentityKind::ConsumerUser { zaru_tier, .. } = &mut identity.identity_kind {
        *zaru_tier = ZaruTier::Pro;
    }
    identity
}

/// `router` served behind the daemon's authentication stack, and the team
/// whose active members the bearers `member` and `second` are; `outsider` is
/// a member of none. `acme-one` and `acme-two` are two people of one
/// company's tenant.
pub(crate) async fn serve_in_a_team(router: Router, scopes: &str) -> (String, Team) {
    let team =
        Team::provision("Platform".into(), MEMBER.into(), TenantTier::Business).expect("a team");
    let teams: Arc<dyn TeamRepository> = Arc::new(Teams(vec![team.clone()]));
    let memberships: Arc<dyn MembershipRepository> = Arc::new(Memberships(vec![
        Membership::new_active(team.id, MEMBER.into(), MembershipRole::Member),
        Membership::new_active(team.id, SECOND_MEMBER.into(), MembershipRole::Member),
    ]));
    let base = serve_with_teams(
        router,
        Some(identity_provider(&[
            ("member", on_pro(MEMBER), scopes),
            ("second", on_pro(SECOND_MEMBER), scopes),
            ("outsider", on_pro(OUTSIDER), scopes),
            ("acme-one", tenant_user("acme-one-sub", "acme"), scopes),
            ("acme-two", tenant_user("acme-two-sub", "acme"), scopes),
        ])),
        Some(memberships),
        Some(teams),
    )
    .await;
    (base, team)
}

/// One request as `bearer`, naming `workspace` in `X-Tenant-Id` as Zaru Web
/// does for a team: its status and its JSON body, `null` for a body that is
/// no JSON. An event stream is not read, since it does not end.
pub(crate) async fn call(
    base: &str,
    bearer: &str,
    workspace: Option<&TenantId>,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let mut request = reqwest::Client::new()
        .request(method, format!("{base}{path}"))
        .bearer_auth(bearer);
    if let Some(workspace) = workspace {
        request = request.header("X-Tenant-Id", workspace.as_str());
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.expect("loopback request");
    let status = response.status().as_u16();
    let is_stream = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    if is_stream {
        return (status, Value::Null);
    }
    (status, response.json().await.unwrap_or(Value::Null))
}

/// Makes each volume a directory of its own under `root`. A deleted volume's
/// row stays, marked deleted, as the daemon's volume service leaves it.
pub(crate) struct Directories {
    pub(crate) volumes: Arc<InMemoryVolumeRepository>,
    pub(crate) root: std::path::PathBuf,
}

#[async_trait]
impl VolumeService for Directories {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> anyhow::Result<VolumeId> {
        let id = VolumeId::new();
        let path = self.root.join(id.0.to_string());
        std::fs::create_dir_all(&path)?;
        self.volumes
            .save(&Volume {
                id,
                name,
                tenant_id,
                storage_class,
                backend: VolumeBackend::HostPath { path },
                size_limit_bytes: size_limit_mb * 1024 * 1024,
                status: VolumeStatus::Available,
                ownership,
                created_at: chrono::Utc::now(),
                attached_at: None,
                detached_at: None,
                expires_at: None,
                host_node_id: None,
            })
            .await?;
        Ok(id)
    }
    async fn get_volume(&self, id: VolumeId) -> anyhow::Result<Volume> {
        self.volumes
            .find_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no such volume"))
    }
    async fn list_volumes_by_tenant(&self, tenant_id: TenantId) -> anyhow::Result<Vec<Volume>> {
        Ok(self.volumes.find_by_tenant(tenant_id).await?)
    }
    async fn list_volumes_by_ownership(
        &self,
        ownership: &VolumeOwnership,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(self.volumes.find_by_ownership(ownership).await?)
    }
    async fn attach_volume(
        &self,
        _: VolumeId,
        _: InstanceId,
        _: std::path::PathBuf,
        _: AccessMode,
    ) -> anyhow::Result<VolumeMount> {
        anyhow::bail!("nothing is attached here")
    }
    async fn detach_volume(&self, _: VolumeId, _: InstanceId) -> anyhow::Result<()> {
        anyhow::bail!("nothing is attached here")
    }
    async fn delete_volume(&self, id: VolumeId) -> anyhow::Result<()> {
        let mut volume = self.get_volume(id).await?;
        volume.status = VolumeStatus::Deleted;
        self.volumes.save(&volume).await?;
        Ok(())
    }
    async fn get_volume_usage(&self, _: VolumeId) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn cleanup_expired_volumes(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    async fn create_volumes_for_execution(
        &self,
        _: aegis_orchestrator_core::domain::execution::ExecutionId,
        _: TenantId,
        _: &[aegis_orchestrator_core::domain::agent::VolumeSpec],
        _: &str,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(Vec::new())
    }
    async fn persist_external_volume(
        &self,
        _: VolumeId,
        _: String,
        _: TenantId,
        _: String,
        _: u64,
        _: VolumeOwnership,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}
