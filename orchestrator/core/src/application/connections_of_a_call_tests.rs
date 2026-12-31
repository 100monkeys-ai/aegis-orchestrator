// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # What a call in a team's workspace carries
//!
//! A person's own connections, and what is shared with their team, are
//! carried in the team's workspace while the team is active and the person is
//! an active member of it, both read for each call. The real credential
//! service over in-memory bindings and secrets.
//!
//! | Scenario | Test |
//! |---|---|
//! | Each kind of connection, before and after | `a_connection_is_carried_in_a_team_only_while_the_team_and_the_person_are_active` |
//! | A person's own workspace | `a_persons_own_workspace_reads_no_team` |
//! | A node with no store of teams | `no_connection_is_carried_in_a_team_where_teams_cannot_be_read` |
//! | A workload, which is no person | `a_workload_still_carries_its_workspaces_own_server` |
//!
//! [`TeamNow`] is the store of teams and members the gateway's wire tests
//! use too.

use super::credential_service::{
    OAuthProviderRegistry, StandardCredentialManagementService, ToolCalendarSource, ToolCallActor,
    ToolCredentialSource, ToolMailboxSource,
};
use crate::domain::agent::AgentId;
use crate::domain::credential::{
    CalendarSettings, CredentialBindingId, CredentialBindingRepository, CredentialGrant,
    CredentialMetadata, CredentialProvider, CredentialScope, CredentialStatus, CredentialType,
    GrantTarget, MailSecurity, MailboxSettings, OAuthPendingState, UserCredentialBinding,
};
use crate::domain::execution::ContextChoice;
use crate::domain::repository::RepositoryError;
use crate::domain::secrets::{AccessContext, SecretPath, SensitiveString};
use crate::domain::team::{
    Membership, MembershipRepository, Team, TeamId, TeamRepository, TeamSlug, TeamStatus,
};
use crate::domain::tenancy::TenantTier;
use crate::domain::tenant::TenantId;
use crate::infrastructure::event_bus::EventBus;
use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const PERSON: &str = "connections-person";
const COLLEAGUE: &str = "connections-colleague";
const GITHUB: &str = "github";
const OWN_SERVER: &str = "acme-a1";
const SHARED_SERVER: &str = "shared-a1";

/// What changes between two calls of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Change {
    PersonNotAMember,
    TeamSuspended,
    TeamGone,
    TeamUnread,
    MembershipUnread,
}

pub(crate) const CHANGES: [Change; 5] = [
    Change::PersonNotAMember,
    Change::TeamSuspended,
    Change::TeamGone,
    Change::TeamUnread,
    Change::MembershipUnread,
];

/// A store in which every team's workspace is one team's, with `members`,
/// as it stands when read.
pub(crate) struct TeamNow {
    id: TeamId,
    members: Mutex<Vec<String>>,
    changed: Mutex<Option<(Change, String)>>,
}

impl TeamNow {
    pub(crate) fn of(members: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            id: TeamId::new(),
            members: Mutex::new(members.iter().map(|m| m.to_string()).collect()),
            changed: Mutex::new(None),
        })
    }

    /// `change` has happened; `person` is whose membership it ends.
    pub(crate) fn apply(&self, change: Change, person: &str) {
        *self.changed.lock().unwrap() = Some((change, person.to_string()));
    }

    fn is_now(&self, change: Change) -> bool {
        matches!(&*self.changed.lock().unwrap(), Some((now, _)) if *now == change)
    }
}

#[async_trait]
impl TeamRepository for TeamNow {
    async fn save(&self, _: &Team) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_id(&self, _: &TeamId) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_slug(&self, _: &TeamSlug) -> Result<Option<Team>, RepositoryError> {
        Ok(None)
    }
    async fn find_by_owner(&self, _: &str) -> Result<Vec<Team>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_tenant_id(
        &self,
        tenant_id: &TenantId,
    ) -> Result<Option<Team>, RepositoryError> {
        if self.is_now(Change::TeamUnread) {
            return Err(RepositoryError::Database("the store is down".to_string()));
        }
        if !tenant_id.is_team() || self.is_now(Change::TeamGone) {
            return Ok(None);
        }
        let now = Utc::now();
        Ok(Some(Team {
            id: self.id,
            slug: TeamSlug::new(self.id),
            display_name: "Platform".to_string(),
            owner_user_id: COLLEAGUE.to_string(),
            tier: TenantTier::Business,
            tenant_id: tenant_id.clone(),
            status: match self.is_now(Change::TeamSuspended) {
                true => TeamStatus::Suspended,
                false => TeamStatus::Active,
            },
            created_at: now,
            updated_at: now,
            domain_events: Vec::new(),
        }))
    }
    async fn delete(&self, _: &TeamId) -> Result<(), RepositoryError> {
        Ok(())
    }
}

#[async_trait]
impl MembershipRepository for TeamNow {
    async fn save(&self, _: &Membership) -> Result<(), RepositoryError> {
        Ok(())
    }
    async fn find_by_team(&self, _: &TeamId) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_by_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_for_user(&self, _: &str) -> Result<Vec<Membership>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn find_active_team_tenants_for_user(
        &self,
        _: &str,
    ) -> Result<Vec<String>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn is_active_member(
        &self,
        user_id: &str,
        team_id: &TeamId,
    ) -> Result<bool, RepositoryError> {
        if self.is_now(Change::MembershipUnread) {
            return Err(RepositoryError::Database("the store is down".to_string()));
        }
        let ended = matches!(
            &*self.changed.lock().unwrap(),
            Some((Change::PersonNotAMember, person)) if person == user_id
        );
        Ok(!ended
            && team_id == &self.id
            && self.members.lock().unwrap().iter().any(|m| m == user_id))
    }
    async fn count_active(&self, _: &TeamId) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn revoke(&self, _: &TeamId, _: &str) -> Result<(), RepositoryError> {
        Ok(())
    }
}

/// Bindings in memory, counting every read of one.
#[derive(Default)]
struct Bindings {
    rows: Mutex<Vec<UserCredentialBinding>>,
    reads: AtomicUsize,
}

impl Bindings {
    fn read(&self, keep: impl Fn(&UserCredentialBinding) -> bool) -> Vec<UserCredentialBinding> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let rows = self.rows.lock().unwrap();
        rows.iter().filter(|b| keep(b)).cloned().collect()
    }
}

#[async_trait]
impl CredentialBindingRepository for Bindings {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|b| b.id != binding.id);
        rows.push(binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.read(|b| &b.id == id).pop())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self.read(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id))
    }
    async fn find_by_tenant(
        &self,
        tenant_id: &TenantId,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self.read(|b| &b.tenant_id == tenant_id))
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, _: &CredentialBindingId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(&self, _: DateTime<Utc>) -> anyhow::Result<u64> {
        Ok(0)
    }
}

fn personal() -> TenantId {
    TenantId::for_consumer_user(PERSON).expect("a person's own workspace")
}

fn a_team() -> TenantId {
    TeamSlug::new(TeamId::new())
        .to_tenant_id()
        .expect("a team's workspace")
}

/// `PERSON`'s connections of each kind, for themselves alone, and a server
/// shared with all of `workspace`; all kept in `workspace`.
struct Connections {
    service: StandardCredentialManagementService,
    bindings: Arc<Bindings>,
    secrets: Arc<SecretsManager>,
    server: CredentialBindingId,
    own_server: CredentialBindingId,
    mailbox: CredentialBindingId,
    calendar: CredentialBindingId,
}

impl Connections {
    async fn new(workspace: &TenantId, team: Option<Arc<TeamNow>>) -> Self {
        let bindings = Arc::new(Bindings::default());
        let events = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            Arc::new(TestSecretStore::new()),
            events.clone(),
        ));
        let service = StandardCredentialManagementService::new(
            bindings.clone(),
            secrets.clone(),
            events,
            Arc::new(OAuthProviderRegistry::new()),
        );
        let mut made = Self {
            service: match team {
                Some(team) => service.with_team_members(team.clone(), team),
                None => service,
            },
            bindings,
            secrets,
            server: CredentialBindingId::new(),
            own_server: CredentialBindingId::new(),
            mailbox: CredentialBindingId::new(),
            calendar: CredentialBindingId::new(),
        };
        let value = [("value", "the-value")];
        made.server = made
            .keep(
                PERSON,
                workspace,
                CredentialType::Secret,
                GITHUB,
                &value,
                |_| {},
            )
            .await;
        made.own_server = made
            .keep(
                PERSON,
                workspace,
                CredentialType::Secret,
                OWN_SERVER,
                &value,
                |b| {
                    b.metadata.service_url = Some("https://mcp.example.com/mcp".to_string());
                },
            )
            .await;
        made.mailbox = made
            .keep(
                PERSON,
                workspace,
                CredentialType::Mailbox,
                CredentialProvider::imap().as_str(),
                &[("password", "the-password")],
                |b| {
                    b.metadata.mailbox = Some(MailboxSettings {
                        address: "person@example.com".to_string(),
                        display_name: None,
                        imap_host: "imap.example.com".to_string(),
                        imap_port: 993,
                        imap_security: MailSecurity::Tls,
                        smtp_host: "smtp.example.com".to_string(),
                        smtp_port: 465,
                        smtp_security: MailSecurity::Tls,
                        username: "person".to_string(),
                    });
                },
            )
            .await;
        made.calendar = made
            .keep(
                PERSON,
                workspace,
                CredentialType::Calendar,
                CredentialProvider::caldav().as_str(),
                &[("username", "person"), ("password", "the-password")],
                |b| {
                    b.metadata.calendar = Some(CalendarSettings {
                        server: "https://caldav.example.com/".to_string(),
                        principal: "person/user".to_string(),
                        address: "person@example.com".to_string(),
                    });
                },
            )
            .await;
        made.keep(
            COLLEAGUE,
            workspace,
            CredentialType::Secret,
            SHARED_SERVER,
            &value,
            |b| {
                b.scope = CredentialScope::Tenant;
                b.metadata.service_url = Some("https://shared.example.com/mcp".to_string());
            },
        )
        .await;
        made
    }

    async fn keep(
        &self,
        owner: &str,
        tenant: &TenantId,
        credential_type: CredentialType,
        provider: &str,
        fields: &[(&str, &str)],
        settle: impl FnOnce(&mut UserCredentialBinding),
    ) -> CredentialBindingId {
        let id = CredentialBindingId::new();
        let path = SecretPath::for_tenant(tenant.clone(), "kv", format!("credentials/{}", id.0));
        self.secrets
            .write_secret(
                &path.effective_mount(),
                path.path(),
                fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), SensitiveString::new(*v)))
                    .collect(),
                &AccessContext::system("connections-test"),
            )
            .await
            .expect("the secret is kept");
        let now = Utc::now();
        let mut binding = UserCredentialBinding {
            id,
            owner_user_id: owner.to_string(),
            tenant_id: tenant.clone(),
            credential_type,
            provider: CredentialProvider::new(provider),
            secret_path: path,
            scope: CredentialScope::Personal,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: provider.to_string(),
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        settle(&mut binding);
        self.bindings
            .save(&binding)
            .await
            .expect("the binding is kept");
        id
    }

    /// For each kind of connection, whether a call of `PERSON` in
    /// `workspace` carries it.
    async fn carried(&self, workspace: &TenantId) -> Vec<(&'static str, bool)> {
        let actor = |id| ToolCallActor {
            tenant_id: workspace,
            user_id: PERSON,
            agent_id: AgentId::new(),
            workflow_id: None,
            context: ContextChoice::Binding(id),
        };
        let run = uuid::Uuid::new_v4();
        let service = &self.service;
        vec![
            (
                "a server, in a run",
                service
                    .run_tool_server_credential(&actor(self.server), GITHUB, run)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "a server, in a conversation",
                service
                    .tool_server_credential(&actor(self.server), GITHUB)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "a server, chosen by nothing",
                service
                    .own_server_credential(workspace, PERSON, GITHUB)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "the person's own server",
                service
                    .own_mcp_handover(workspace, PERSON, OWN_SERVER, Some(self.own_server))
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "the workspace's own server",
                service
                    .own_mcp_handover(workspace, PERSON, SHARED_SERVER, None)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "a mailbox",
                service
                    .tool_mailbox(&actor(self.mailbox), &self.mailbox)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
            (
                "a calendar",
                service
                    .tool_calendar(&actor(self.calendar), &self.calendar)
                    .await
                    .expect("answered")
                    .is_some(),
            ),
        ]
    }
}

/// The names of the kinds whose answer is `carried`.
fn those(answers: &[(&'static str, bool)], carried: bool) -> Vec<&'static str> {
    answers
        .iter()
        .filter(|(_, was)| *was == carried)
        .map(|(kind, _)| *kind)
        .collect()
}

/// Every kind is carried, then none is, and no binding is read to find out.
#[tokio::test]
async fn a_connection_is_carried_in_a_team_only_while_the_team_and_the_person_are_active() {
    let mut failures = Vec::new();
    for change in CHANGES {
        let workspace = a_team();
        let team = TeamNow::of(&[PERSON, COLLEAGUE]);
        let connections = Connections::new(&workspace, Some(team.clone())).await;
        let missing = those(&connections.carried(&workspace).await, false);
        if !missing.is_empty() {
            failures.push(format!("before {change:?}, not carried: {missing:?}"));
        }

        team.apply(change, PERSON);
        connections.bindings.reads.store(0, Ordering::SeqCst);
        let still = those(&connections.carried(&workspace).await, true);

        if !still.is_empty() {
            failures.push(format!("after {change:?}, still carried: {still:?}"));
        }
        let reads = connections.bindings.reads.load(Ordering::SeqCst);
        if reads != 0 {
            failures.push(format!(
                "after {change:?}: bindings were read {reads} times"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn a_persons_own_workspace_reads_no_team() {
    let workspace = personal();
    let team = TeamNow::of(&[]);
    team.apply(Change::TeamUnread, PERSON);
    let connections = Connections::new(&workspace, Some(team)).await;

    let missing = those(&connections.carried(&workspace).await, false);

    assert!(missing.is_empty(), "not carried: {missing:?}");
}

#[tokio::test]
async fn no_connection_is_carried_in_a_team_where_teams_cannot_be_read() {
    let workspace = a_team();
    let connections = Connections::new(&workspace, None).await;

    let still = those(&connections.carried(&workspace).await, true);

    assert!(still.is_empty(), "carried: {still:?}");
}

/// A run a workload started has no person who could be a member: its
/// standing is its binding's, which other checks read.
#[tokio::test]
async fn a_workload_still_carries_its_workspaces_own_server() {
    let workspace = a_team();
    let connections = Connections::new(&workspace, Some(TeamNow::of(&[]))).await;
    let workload = crate::domain::workload_identity_exchange::machine_subject(
        &workspace,
        uuid::Uuid::new_v4(),
    );

    let handover = connections
        .service
        .own_mcp_handover(&workspace, &workload, SHARED_SERVER, None)
        .await
        .expect("answered");

    assert!(handover.is_some(), "the workspace's own server was refused");
}
