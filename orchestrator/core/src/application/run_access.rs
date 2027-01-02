// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Who may do what with a run where several people share the tenant
//! (aegis-architecture ITEM-616).
//!
//! | Act | In a team | In a company's own tenant |
//! |---|---|---|
//! | see it | every member | its starter |
//! | read its files | its starter, owners and admins | its starter |
//! | stop it | its starter, owners and admins | its starter |
//! | delete its record | its starter | its starter |
//!
//! The files follow AEGIS ADR-087, Update of 2026-12-25. A caller nobody can
//! name ([`Asker::Unknown`]) is allowed none of them.
//!
//! What a list of runs holds for somebody is [`RunsShown`].

use uuid::Uuid;

use crate::application::registration_authority::holds_registration_authority;
use crate::domain::agent::AgentId;
use crate::domain::execution::Execution;
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity};
use crate::domain::repository::{ExecutionsOf, RepositoryError};
use crate::domain::team::{MembershipRepository, TeamRepository};
use crate::domain::tenant::TenantId;

/// What somebody wants to do with a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAct {
    /// Find it in a list, read its status, its answer and its events.
    See,
    ReadFiles,
    Stop,
    Delete,
}

/// The answer to a [`RunAct`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunAnswer {
    Allowed,
    /// To be answered as if the run did not exist.
    NotFound,
    /// They see the run and may not do this; the sentence says who may.
    Refused(&'static str),
}

/// Who asks about the runs of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asker<'a> {
    /// A person, by their id, where several share the tenant: a team's
    /// workspace, or a company's own tenant.
    Person(&'a str),
    /// A person in the workspace made from their own id, all of whose runs
    /// are theirs.
    OwnWorkspace,
    /// An operator or a service account. Which tenant it reaches is decided
    /// by its kind, before it asks.
    TrustedService,
    /// Anybody else: a caller with no identity, a workload, or a person in a
    /// workspace that is neither shared nor their own.
    Unknown,
}

/// The [`Asker`] that `identity` is in `tenant`. A consumer whose identity
/// carries a tenant that is not made from their own id is a member of a
/// company there, one person among several.
pub fn who_asks<'a>(identity: Option<&'a UserIdentity>, tenant: &TenantId) -> Asker<'a> {
    let Some(identity) = identity else {
        return Asker::Unknown;
    };
    match &identity.identity_kind {
        IdentityKind::TenantUser { .. } => Asker::Person(&identity.sub),
        IdentityKind::ConsumerUser { .. } if tenant.is_team() => Asker::Person(&identity.sub),
        IdentityKind::ConsumerUser { tenant_id, .. } => {
            if TenantId::for_consumer_user(&identity.sub).is_ok_and(|own| &own == tenant) {
                Asker::OwnWorkspace
            } else if tenant_id == tenant && !tenant.is_consumer() {
                Asker::Person(&identity.sub)
            } else {
                Asker::Unknown
            }
        }
        IdentityKind::Operator { .. } | IdentityKind::ServiceAccount { .. } => {
            Asker::TrustedService
        }
        IdentityKind::Workload { .. } => Asker::Unknown,
    }
}

/// Whether `asker` is shown a run of `tenant` that `started_by` started. That
/// a person may act in `tenant` at all has been asked before, for a team by
/// the tenant middleware.
pub fn sees_run(asker: Asker<'_>, tenant: &TenantId, started_by: Option<&str>) -> bool {
    match asker {
        Asker::Person(person) => tenant.is_team() || started_by == Some(person),
        Asker::OwnWorkspace | Asker::TrustedService => true,
        Asker::Unknown => false,
    }
}

/// Whose agent runs somebody is shown in a tenant. A store reads a list by it
/// ([`Self::list_in`]), so a run they are not shown takes no place on a page
/// of theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunsShown {
    /// Everybody's.
    Every,
    /// Those this person started.
    StartedBy(String),
    /// Those started for the workload of this binding.
    OfWorkload(Uuid),
    NoRun,
}

impl RunsShown {
    /// What `identity` is shown in `tenant`, as [`sees_run`] says it. A
    /// workload is no member of a team: it is shown the runs started for its
    /// own binding.
    pub fn for_caller(identity: Option<&UserIdentity>, tenant: &TenantId) -> Self {
        if let Some(IdentityKind::Workload { binding, .. }) =
            identity.map(|identity| &identity.identity_kind)
        {
            return Self::OfWorkload(*binding);
        }
        match who_asks(identity, tenant) {
            Asker::Person(person) if !tenant.is_team() => Self::StartedBy(person.to_string()),
            Asker::Person(_) | Asker::OwnWorkspace | Asker::TrustedService => Self::Every,
            Asker::Unknown => Self::NoRun,
        }
    }

    /// What the caller of a tool is shown in `tenant`. The dispatch rebuilds
    /// a service account as a consumer, so the kind its session or its run
    /// recorded decides for it.
    ///
    /// A run that no person started calls with no `caller`. It is shown every
    /// run where whoever reads what it says is shown them too: in a team, in
    /// a person's own workspace and in the system tenant.
    pub fn for_dispatch(
        scope: &TenantScope,
        caller: Option<&UserIdentity>,
        tenant: &TenantId,
    ) -> Self {
        if let Some((binding, _)) = scope.workload_binding() {
            return Self::OfWorkload(binding);
        }
        let is_service = |kind: &IdentityKind| matches!(kind, IdentityKind::ServiceAccount { .. });
        if scope.is_operator()
            || is_service(&scope.identity_kind)
            || scope.recorded_kind.as_ref().is_some_and(is_service)
        {
            return Self::Every;
        }
        let one_audience =
            tenant.is_team() || tenant.is_system() || tenant.consumer_user_sub().is_some();
        if caller.is_none() && one_audience {
            return Self::Every;
        }
        Self::for_caller(caller, tenant)
    }

    /// The list of the runs in `tenant`, of `agent` alone when one is given,
    /// that holds these; `None` when it is empty whatever the store holds.
    pub fn list_in(&self, tenant: &TenantId, agent: Option<AgentId>) -> Option<ExecutionsOf> {
        let tenant = tenant.clone();
        match self {
            Self::Every => Some(match agent {
                Some(agent) => ExecutionsOf::Agent(tenant, agent),
                None => ExecutionsOf::Tenant(tenant),
            }),
            Self::StartedBy(person) => Some(ExecutionsOf::StartedBy {
                tenant,
                person: person.clone(),
                agent,
                workflows: Vec::new(),
            }),
            Self::OfWorkload(binding) => Some(ExecutionsOf::OfWorkload {
                tenant,
                binding: *binding,
                agent,
            }),
            Self::NoRun => None,
        }
    }

    /// Whether `run`, one of the tenant asked about, is among these.
    pub fn holds(&self, run: &Execution) -> bool {
        match self {
            Self::Every => true,
            Self::StartedBy(person) => run.initiating_user_sub.as_ref() == Some(person),
            Self::OfWorkload(binding) => run.workload_binding() == Some(*binding),
            Self::NoRun => false,
        }
    }
}

/// Whether `asker` may do `act` with a run of `tenant` that `started_by`
/// started. As for [`sees_run`], that a person may act in `tenant` has been
/// asked before.
pub async fn may_act_on_run(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    asker: Asker<'_>,
    tenant: &TenantId,
    started_by: Option<&str>,
    act: RunAct,
) -> RunAnswer {
    let person = match asker {
        Asker::Person(person) => person,
        Asker::OwnWorkspace | Asker::TrustedService => return RunAnswer::Allowed,
        Asker::Unknown => return RunAnswer::NotFound,
    };
    if started_by == Some(person) {
        return RunAnswer::Allowed;
    }
    let allowed = match act {
        RunAct::See => sees_run(asker, tenant, started_by),
        RunAct::ReadFiles | RunAct::Stop => {
            holds_registration_authority(teams, memberships, person, tenant).await
        }
        RunAct::Delete => false,
    };
    if allowed {
        return RunAnswer::Allowed;
    }
    match act {
        RunAct::Stop if tenant.is_team() => RunAnswer::Refused(
            "Only the person who started this run, or an owner or admin of the team, can stop it.",
        ),
        RunAct::Delete if tenant.is_team() => {
            RunAnswer::Refused("Only the person who started this run can delete it.")
        }
        _ => RunAnswer::NotFound,
    }
}

/// Whether the caller may have the record of a run of `tenant` removed that
/// `started_by` started. `operator`: the call is made with an operator's
/// right to change something, whoever `identity` is.
pub async fn may_remove_run(
    identity: Option<&UserIdentity>,
    operator: bool,
    tenant: &TenantId,
    started_by: Option<&str>,
) -> bool {
    if operator {
        return true;
    }
    if let Some(IdentityKind::Operator { aegis_role }) = identity.map(|i| &i.identity_kind) {
        return aegis_role.decides_approvals();
    }
    let asker = who_asks(identity, tenant);
    // Whether a person manages the team is not asked for this act.
    let answer = may_act_on_run(None, None, asker, tenant, started_by, RunAct::Delete).await;
    answer == RunAnswer::Allowed
}

/// Whether `person` is an active member of the team `tenant` is, asked of the
/// stores now. An error says that it could not be read, and allows nothing. A
/// team that is not there, or a node with no team stores, has no members.
pub async fn is_member_now(
    teams: Option<&dyn TeamRepository>,
    memberships: Option<&dyn MembershipRepository>,
    person: &str,
    tenant: &TenantId,
) -> Result<bool, RepositoryError> {
    let (Some(teams), Some(memberships)) = (teams, memberships) else {
        return Ok(false);
    };
    let Some(team) = teams.find_by_tenant_id(tenant).await? else {
        return Ok(false);
    };
    memberships.is_active_member(person, &team.id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::iam::{AegisRole, ZaruTier};
    use crate::domain::team::{Membership, MembershipRole, Team};
    use crate::domain::tenancy::TenantTier;
    use crate::presentation::tenant_middleware::tests::{InMemoryMembershipRepo, InMemoryTeamRepo};

    const STARTER: &str = "starter";
    const ACTS: [RunAct; 4] = [RunAct::See, RunAct::ReadFiles, RunAct::Stop, RunAct::Delete];
    const EVERYTHING: [&str; 4] = ["allowed"; 4];
    const NOTHING: [&str; 4] = ["not found"; 4];

    /// A team with an owner, an admin and two members, and its stores.
    struct Shared {
        teams: InMemoryTeamRepo,
        memberships: InMemoryMembershipRepo,
        team: TenantId,
    }

    fn shared() -> Shared {
        let team =
            Team::provision("Runs".into(), "owner".into(), TenantTier::Business).expect("a team");
        let memberships = InMemoryMembershipRepo::default();
        for (sub, role) in [
            ("owner", MembershipRole::Owner),
            ("admin", MembershipRole::Admin),
            (STARTER, MembershipRole::Member),
            ("colleague", MembershipRole::Member),
        ] {
            memberships.insert(Membership::new_active(team.id, sub.into(), role));
        }
        let tenant = team.tenant_id.clone();
        let teams = InMemoryTeamRepo::default();
        teams.insert(team);
        Shared {
            teams,
            memberships,
            team: tenant,
        }
    }

    impl Shared {
        /// What `asker` is answered for each of [`ACTS`].
        async fn answers(
            &self,
            asker: Asker<'_>,
            tenant: &TenantId,
            started_by: Option<&str>,
        ) -> [&'static str; 4] {
            let mut answers = [""; 4];
            for (answer, act) in answers.iter_mut().zip(ACTS) {
                *answer = match may_act_on_run(
                    Some(&self.teams),
                    Some(&self.memberships),
                    asker,
                    tenant,
                    started_by,
                    act,
                )
                .await
                {
                    RunAnswer::Allowed => "allowed",
                    RunAnswer::NotFound => "not found",
                    RunAnswer::Refused(_) => "refused",
                };
            }
            answers
        }
    }

    fn company() -> TenantId {
        TenantId::from_realm_slug("acme").expect("a company's tenant")
    }

    fn identity(sub: &str, identity_kind: IdentityKind) -> UserIdentity {
        UserIdentity {
            sub: sub.into(),
            realm_slug: "a-realm".into(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind,
        }
    }

    /// The consumer `sub` whose identity carries `tenant_id`.
    fn consumer(sub: &str, tenant_id: TenantId) -> UserIdentity {
        let zaru_tier = ZaruTier::Free;
        identity(
            sub,
            IdentityKind::ConsumerUser {
                zaru_tier,
                tenant_id,
            },
        )
    }

    /// The module's table, act by act: see, files, stop, delete.
    #[tokio::test]
    async fn each_person_is_answered_as_the_table_says() {
        let s = shared();
        let manager = ["allowed", "allowed", "allowed", "refused"];
        for (person, expected) in [
            (STARTER, EVERYTHING),
            ("owner", manager),
            ("admin", manager),
            ("colleague", ["allowed", "not found", "refused", "refused"]),
        ] {
            let asker = Asker::Person(person);
            let answers = s.answers(asker, &s.team, Some(STARTER)).await;
            assert_eq!(answers, expected, "{person} in the team");
        }
        for (person, expected) in [(STARTER, EVERYTHING), ("colleague", NOTHING)] {
            let asker = Asker::Person(person);
            let answers = s.answers(asker, &company(), Some(STARTER)).await;
            assert_eq!(answers, expected, "{person} in a company");
        }
        for asker in [Asker::OwnWorkspace, Asker::TrustedService] {
            let answers = s.answers(asker, &s.team, Some(STARTER)).await;
            assert_eq!(answers, EVERYTHING, "{asker:?}");
        }
    }

    /// In a company's tenant a run is its starter's, whichever kind of
    /// identity carries that tenant.
    #[tokio::test]
    async fn in_a_company_a_run_is_its_starters_for_each_kind_of_identity() {
        let s = shared();
        let company = company();
        for (person, of_theirs) in [(STARTER, EVERYTHING), ("colleague", NOTHING)] {
            let tenant_slug = company.as_str().to_string();
            for identity in [
                identity(person, IdentityKind::TenantUser { tenant_slug }),
                consumer(person, company.clone()),
            ] {
                let asker = who_asks(Some(&identity), &company);
                for (started_by, expected) in [(Some(STARTER), of_theirs), (None, NOTHING)] {
                    let answers = s.answers(asker, &company, started_by).await;
                    assert_eq!(answers, expected, "{identity:?}, by {started_by:?}");
                    let seen = sees_run(asker, &company, started_by);
                    assert_eq!(seen, expected == EVERYTHING, "{identity:?}");
                }
            }
        }
    }

    /// A caller nobody can name is allowed no act, in no workspace, whoever
    /// started the run, and is shown no run.
    #[tokio::test]
    async fn a_caller_nobody_can_name_is_allowed_nothing() {
        let s = shared();
        let own = TenantId::for_consumer_user(STARTER).expect("a person's own tenant");
        for tenant in [&s.team, &company(), &own] {
            for started_by in [Some(STARTER), None] {
                let answers = s.answers(Asker::Unknown, tenant, started_by).await;
                assert_eq!(answers, NOTHING, "{tenant}, started by {started_by:?}");
                assert!(!sees_run(Asker::Unknown, tenant, started_by), "{tenant}");
            }
        }
    }

    /// Of an agent's runs, and of a tenant's, those a list holds for somebody
    /// are those that [`RunsShown::holds`] says they are shown: each
    /// person's, each binding's, everybody's or none.
    #[tokio::test]
    async fn a_list_holds_the_runs_its_reader_is_shown() {
        use crate::domain::execution::ExecutionInput;
        use crate::domain::repository::ExecutionRepository;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryExecutionRepository;

        let (tenant, agent) = (company(), AgentId::new());
        let (binding, another, issuer) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let initiator = |id| WorkloadInitiator {
            binding: MachineTokenBinding { id, revision: 1 },
            issuer,
            src: serde_json::json!({}),
        };
        let by_its_kind = IdentityKind::Workload {
            tenant_id: tenant.clone(),
            binding,
            issuer,
        };
        let repo = InMemoryExecutionRepository::new();
        let mut runs = Vec::new();
        for (at, (agent, started_by, workload, kind)) in [
            (agent, Some(STARTER), None, None),
            (agent, Some("colleague"), None, None),
            (agent, None, None, None),
            (agent, Some("wi"), Some(initiator(binding)), None),
            (agent, Some("wi"), Some(initiator(another)), None),
            (agent, Some("wi"), None, Some(by_its_kind)),
            (AgentId::new(), Some(STARTER), None, None),
        ]
        .into_iter()
        .enumerate()
        {
            let input = ExecutionInput {
                intent: None,
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            };
            let mut run = Execution::new(agent, input, 1, "zaru-free".to_string());
            run.started_at -= chrono::Duration::minutes(at as i64);
            run.initiating_user_sub = started_by.map(str::to_string);
            run.workload_initiator = workload;
            run.initiating_user_kind = kind;
            repo.save_for_tenant(&tenant, &run).await.expect("saved");
            runs.push(run);
        }
        for (shown, expected) in [
            (RunsShown::Every, vec![0, 1, 2, 3, 4, 5]),
            (RunsShown::StartedBy(STARTER.to_string()), vec![0]),
            (RunsShown::OfWorkload(binding), vec![3, 5]),
            (RunsShown::NoRun, vec![]),
        ] {
            let expected: Vec<_> = expected.into_iter().map(|at: usize| runs[at].id).collect();
            let held: Vec<_> = runs
                .iter()
                .filter(|run| run.agent_id == agent && shown.holds(run))
                .map(|run| run.id)
                .collect();
            assert_eq!(held, expected, "{shown:?}");
            let of_every_agent: Vec<_> = runs
                .iter()
                .filter(|run| shown.holds(run))
                .map(|run| run.id)
                .collect();
            for (agent, expected) in [(Some(agent), expected), (None, of_every_agent)] {
                let mut listed = Vec::new();
                if let Some(of) = shown.list_in(&tenant, agent) {
                    for offset in 0..runs.len() {
                        let page = repo.list_rows(&of, false, 1, offset).await.expect("a page");
                        listed.extend(page.iter().map(|row| row.id));
                    }
                }
                assert_eq!(listed, expected, "{shown:?}, listed of {agent:?}");
            }
        }
    }

    /// The record of a run goes only by its starter, by a person in their own
    /// workspace, or by a service or an operator that may change something.
    #[tokio::test]
    async fn a_record_is_removed_by_its_starter_and_who_may_change_it() {
        let team = shared().team;
        let own = TenantId::for_consumer_user(STARTER).expect("a person's own tenant");
        let starter = consumer(STARTER, own.clone());
        let colleague = consumer("colleague", team.clone());
        let operator = |aegis_role| identity("operator", IdentityKind::Operator { aegis_role });
        let service = identity(
            "service",
            IdentityKind::ServiceAccount {
                client_id: "a-worker".into(),
            },
        );
        let workload = identity(
            STARTER,
            IdentityKind::Workload {
                tenant_id: team.clone(),
                binding: uuid::Uuid::new_v4(),
                issuer: uuid::Uuid::new_v4(),
            },
        );
        let by_starter = Some(STARTER);
        for (caller, as_operator, tenant, started_by, may) in [
            (Some(starter.clone()), false, &team, by_starter, true),
            (Some(starter.clone()), false, &team, None, false),
            (Some(starter), false, &own, None, true),
            (Some(colleague.clone()), false, &team, by_starter, false),
            (Some(colleague), true, &team, by_starter, true),
            (Some(operator(AegisRole::Admin)), false, &team, None, true),
            (
                Some(operator(AegisRole::Operator)),
                false,
                &team,
                None,
                true,
            ),
            (
                Some(operator(AegisRole::Readonly)),
                false,
                &team,
                None,
                false,
            ),
            (Some(service), false, &team, by_starter, true),
            (Some(workload), false, &team, by_starter, false),
            (None, false, &team, by_starter, false),
        ] {
            let answer = may_remove_run(caller.as_ref(), as_operator, tenant, started_by).await;
            assert_eq!(answer, may, "{caller:?}, {as_operator}, {tenant}");
        }
    }

    /// Every kind of identity is the asker its kind and the tenant make it.
    #[test]
    fn an_identity_is_the_asker_its_kind_and_the_tenant_make_it() {
        let team = shared().team;
        let own = TenantId::for_consumer_user(STARTER).expect("a person's own tenant");
        let other = TenantId::for_consumer_user("colleague").expect("another's tenant");
        let of = |identity_kind| identity(STARTER, identity_kind);
        let person = Asker::Person(STARTER);
        let carries_a_company = consumer(STARTER, company());
        assert_eq!(who_asks(Some(&carries_a_company), &company()), person);
        for claimed in [own.clone(), TenantId::consumer(), company()] {
            let identity = consumer(STARTER, claimed);
            assert_eq!(who_asks(Some(&identity), &team), person);
            assert_eq!(who_asks(Some(&identity), &own), Asker::OwnWorkspace);
            assert_eq!(who_asks(Some(&identity), &other), Asker::Unknown);
            let everybodys = TenantId::consumer();
            assert_eq!(who_asks(Some(&identity), &everybodys), Asker::Unknown);
        }
        let of_a_company = of(IdentityKind::TenantUser {
            tenant_slug: "acme".into(),
        });
        assert_eq!(who_asks(Some(&of_a_company), &company()), person);
        for service in [
            of(IdentityKind::Operator {
                aegis_role: AegisRole::Admin,
            }),
            of(IdentityKind::ServiceAccount {
                client_id: "a-worker".into(),
            }),
        ] {
            assert_eq!(who_asks(Some(&service), &team), Asker::TrustedService);
        }
        let workload = of(IdentityKind::Workload {
            tenant_id: team.clone(),
            binding: uuid::Uuid::new_v4(),
            issuer: uuid::Uuid::new_v4(),
        });
        assert_eq!(who_asks(Some(&workload), &team), Asker::Unknown);
        assert_eq!(who_asks(None, &team), Asker::Unknown);
    }
}
