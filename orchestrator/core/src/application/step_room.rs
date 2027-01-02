// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Which server a workflow state's containers run on
//!
//! AEGIS ADR-152, Update `steps-by-size-2026-12-23`. The run's worker asks
//! [`StepRooms::take`] before it starts a container state, and
//! [`StepRooms::give_back`] when the state has ended. Every call answers at
//! once; a state that finds the servers full is told when to ask again, so
//! the wait is the workflow's and survives a restart of any core.
//!
//! What a state asks for is read from its run's own manifest, never from the
//! worker.

mod builds;

pub use builds::{BuildInRoom, NoRoomForBuild};

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::application::edge::run_placement::{hosted_instead, EDGE_RUN_MEMBER_INPUT_KEY};
use crate::domain::cluster::NodeId;
use crate::domain::execution::ExecutionId;
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::runner_choice::names_a_runner;
use crate::domain::runtime::ContainerResources;
use crate::domain::step_room::{
    asked_by, elsewhere_sentence, full_sentence, one_server_sentence, outside_its_room_sentence,
    short_of_disk_sentence, too_large_sentence, waited_sentence, workflow_refusal, Choice, Machine,
    Room, StepAsk, StepRoomRepository, Waiting, WAITS_AT_MOST,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{StateName, Workflow, WorkflowState};

/// A state of a run, as the run's registered manifest declares it.
#[async_trait]
pub trait DeclaredStates: Send + Sync {
    async fn state(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<WorkflowState, String>;

    /// Whether the run was for a runner and was started on our servers
    /// instead. By default, none was.
    async fn hosted_instead(&self, _tenant: &TenantId, _run: Uuid) -> Result<bool, String> {
        Ok(false)
    }

    /// The member that holds the run's stream, where the run is on an edge
    /// host; `None` for a run on our servers. By default, none is on one.
    async fn holder_of_edge_run(
        &self,
        _tenant: &TenantId,
        _run: Uuid,
    ) -> Result<Option<NodeId>, String> {
        Ok(None)
    }
}

/// [`DeclaredStates`] of the recorded runs.
pub struct RecordedStates {
    pub executions: Arc<dyn WorkflowExecutionRepository>,
    pub workflows: Arc<dyn WorkflowRepository>,
}

#[async_trait]
impl DeclaredStates for RecordedStates {
    async fn state(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<WorkflowState, String> {
        let execution = answered("the state's run", || {
            self.executions
                .find_by_id_for_tenant(tenant, ExecutionId(run))
        })
        .await?
        .ok_or_else(|| format!("no workflow run {run}"))?;
        let workflow = answered("the run's workflow", || {
            self.workflows
                .find_by_id_visible(tenant, execution.workflow_id)
        })
        .await?
        .ok_or_else(|| "the run's workflow was not found, so its state was not run".to_string())?;
        StateName::new(state)
            .ok()
            .and_then(|name| workflow.spec.states.get(&name).cloned())
            .ok_or_else(|| format!("the run's workflow has no state {state:?}"))
    }

    async fn hosted_instead(&self, tenant: &TenantId, run: Uuid) -> Result<bool, String> {
        let execution = answered("the state's run", || {
            self.executions
                .find_by_id_for_tenant(tenant, ExecutionId(run))
        })
        .await?;
        Ok(execution
            .is_some_and(|run| run.edge_id.is_none() && hosted_instead(&run.input).is_some()))
    }

    async fn holder_of_edge_run(
        &self,
        tenant: &TenantId,
        run: Uuid,
    ) -> Result<Option<NodeId>, String> {
        let execution = answered("the state's run", || {
            self.executions
                .find_by_id_for_tenant(tenant, ExecutionId(run))
        })
        .await?;
        let Some(execution) = execution.filter(|run| run.edge_id.is_some()) else {
            return Ok(None);
        };
        execution
            .input
            .get(EDGE_RUN_MEMBER_INPUT_KEY)
            .and_then(|member| serde_json::from_value(member.clone()).ok())
            .map(|member| Some(NodeId(member)))
            .ok_or_else(|| {
                "the run is on an edge host, and its record names no server that holds it"
                    .to_string()
            })
    }
}

fn unread(what: &str, e: impl std::fmt::Display) -> String {
    tracing::warn!(error = %e, what, "a state's room could not be decided");
    format!("{what} could not be read, so the state was not run")
}

/// How long the record has to answer. The worker gives one ask a minute.
const ANSWERS_WITHIN: Duration = Duration::from_secs(20);

/// The pause before the record is asked again.
const ASKED_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// What the record answers to `ask`, asked again while it fails: a refusal
/// ends the state, and a connection that was closed is no reason for that.
/// `ask` may be made twice, since an answer can be lost after it was given.
async fn answered<T, E, F>(what: &str, ask: impl Fn() -> F) -> Result<T, String>
where
    E: std::fmt::Display,
    F: std::future::Future<Output = Result<T, E>>,
{
    let until = tokio::time::Instant::now() + ANSWERS_WITHIN;
    loop {
        let e = match tokio::time::timeout_at(until, ask()).await {
            Ok(Ok(answer)) => return Ok(answer),
            Ok(Err(e)) => e,
            Err(_) => return Err(unread(what, "no answer in time")),
        };
        if tokio::time::Instant::now() + ASKED_AGAIN_AFTER >= until {
            return Err(unread(what, e));
        }
        tracing::warn!(error = %e, what, "the record did not answer; it is asked again");
        tokio::time::sleep(ASKED_AGAIN_AFTER).await;
    }
}

/// Where a state stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoomAnswer {
    /// It runs no container, so it needs no room.
    NotNeeded,
    /// It has its room on the only node there is.
    Here,
    /// It has its room on this member of the cluster.
    On(NodeId),
    /// It waits; the caller asks again after `ask_again`.
    Waits {
        ask_again: Duration,
        sentence: String,
    },
    Refused(String),
}

/// How long a step waits for a step from before to end. A state that ran out
/// of time may be entered again while the step it gave up on still ends.
const EARLIER_STEP_ENDS_WITHIN: Duration = Duration::from_secs(60);

/// What each step now running on this node may use, by its run and state.
#[derive(Debug, Default)]
struct InUse {
    steps: Mutex<HashMap<(Uuid, String), Vec<Room>>>,
    /// Told whenever a step has ended.
    ended: Notify,
}

/// A step that runs within its state's room, until it is dropped.
#[derive(Debug)]
pub struct StepInRoom {
    in_use: Arc<InUse>,
    state: (Uuid, String),
    room: Room,
}

impl Drop for StepInRoom {
    fn drop(&mut self) {
        let mut in_use = self.in_use.steps.lock();
        if let Some(steps) = in_use.get_mut(&self.state) {
            if let Some(at) = steps.iter().position(|room| *room == self.room) {
                steps.swap_remove(at);
            }
            if steps.is_empty() {
                in_use.remove(&self.state);
            }
        }
        drop(in_use);
        self.in_use.ended.notify_waiters();
    }
}

/// Gives workflow states room on servers.
pub struct StepRooms {
    rooms: Arc<dyn StepRoomRepository>,
    states: Arc<dyn DeclaredStates>,
    /// Whether this node is in no cluster, so that every step runs on it.
    alone: bool,
    /// This node, once it has said what it lends.
    here: OnceLock<NodeId>,
    in_use: Arc<InUse>,
    /// Held by the one image build that has room or waits for it.
    builds: Arc<tokio::sync::Mutex<()>>,
}

/// How long a state that has waited `waited` waits before it asks again:
/// often at first, and seldom enough later that six hours of waiting stay
/// small in the run's history. Always well within the two minutes after which
/// a state that has not asked again loses its place.
fn ask_again_after(waited: Duration) -> Duration {
    Duration::from_secs(match waited.as_secs() {
        0..=59 => 5,
        60..=599 => 15,
        600..=3599 => 30,
        _ => 60,
    })
}

impl StepRooms {
    pub fn new(
        rooms: Arc<dyn StepRoomRepository>,
        states: Arc<dyn DeclaredStates>,
        alone: bool,
    ) -> Self {
        Self {
            rooms,
            states,
            alone,
            here: OnceLock::new(),
            in_use: Arc::default(),
            builds: Arc::default(),
        }
    }

    /// The room `state` of `run` has, with the state as it was counted.
    /// `None` when it took none, as a run from before steps took room. The
    /// manifest may be stored again while a run goes on; a state it gives
    /// another size by then is refused, and so is one with room elsewhere.
    async fn held(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
    ) -> Result<Option<(WorkflowState, Room)>, String> {
        let held = answered("the state's room", || self.rooms.held(tenant, run, state)).await?;
        let Some((node, room)) = held else {
            return Ok(None);
        };
        if self.here.get().is_some_and(|here| *here != node) {
            return Err(elsewhere_sentence(state));
        }
        let declared = self.states.state(tenant, run, state).await?;
        if asked_by(&declared) != Some(room) {
            return Err(outside_its_room_sentence(state));
        }
        Ok(Some((declared, room)))
    }

    /// Let a step that is limited to `resources` start in `state` of `run`:
    /// it, the state's other steps now running and its services fit in the
    /// room the state took. The worker names a step's size, from the manifest
    /// as the run began with it, so it is held against what was counted. A step
    /// that fits only without the others waits a while for them to end.
    pub async fn admit(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
        resources: Option<&ContainerResources>,
    ) -> Result<Option<StepInRoom>, String> {
        let room = Room::of(resources);
        let until = tokio::time::Instant::now() + EARLIER_STEP_ENDS_WITHIN;
        let mut waited = false;
        loop {
            let ended = self.in_use.ended.notified();
            tokio::pin!(ended);
            // From here on no end is missed, so one after the look below is
            // still heard.
            ended.as_mut().enable();
            // Read each time: the state may have given its room back meanwhile,
            // and then the step starts no more.
            let Some((declared, held)) = self.held(tenant, run, state).await? else {
                if waited {
                    return Err(outside_its_room_sentence(state));
                }
                return Ok(None);
            };
            let services = declared.services.iter().fold(Room::default(), |sum, s| {
                sum.plus(Room::of(s.resources.as_ref()))
            });
            if !held.holds(&services.plus(room)) {
                return Err(outside_its_room_sentence(state));
            }
            if let Some(step) = self.enter((run, state.to_string()), held, services, room) {
                return Ok(Some(step));
            }
            if tokio::time::timeout_at(until, ended).await.is_err() {
                return Err(outside_its_room_sentence(state));
            }
            waited = true;
        }
    }

    /// Count a step of `state` that uses `room`, when `held` holds it beside
    /// `services` and the steps already counted.
    fn enter(
        &self,
        state: (Uuid, String),
        held: Room,
        services: Room,
        room: Room,
    ) -> Option<StepInRoom> {
        let mut in_use = self.in_use.steps.lock();
        let used = in_use
            .get(&state)
            .into_iter()
            .flatten()
            .fold(services, |sum, step| sum.plus(*step));
        if !held.holds(&used.plus(room)) {
            return None;
        }
        in_use.entry(state.clone()).or_default().push(room);
        Some(StepInRoom {
            in_use: self.in_use.clone(),
            state,
            room,
        })
    }

    /// `node` lends steps what `spec.node.resources` names. Where an operator
    /// named nothing, it lends what `machine` has beside a reserve for
    /// production ([`Machine::lends`]), and nothing when the machine could
    /// not be read. Either way the log says what.
    pub async fn lend(
        &self,
        node: NodeId,
        named: Option<Room>,
        machine: Option<Machine>,
    ) -> anyhow::Result<()> {
        let lent = match (named, machine) {
            (Some(named), machine) => {
                tracing::info!(%node, "This node lends {named} to workflow steps, as spec.node.resources says");
                if let Some(machine) = machine.filter(|machine| !machine.total.holds(&named)) {
                    tracing::warn!(
                        %node,
                        "spec.node.resources lends {named} to workflow steps, and this machine has {} in all: lower it, or leave it out and the node lends what it can spare",
                        machine.total
                    );
                }
                named
            }
            (None, Some(machine)) => {
                let lent = machine.lends();
                tracing::warn!(
                    %node,
                    machine = %machine.total,
                    available_memory_bytes = machine.available_memory_bytes,
                    "This node lends {lent} to workflow steps and keeps the rest for production: spec.node.resources is not set, so it was read from the machine"
                );
                lent
            }
            (None, None) => {
                tracing::error!(
                    %node,
                    "This node lends nothing to workflow steps: spec.node.resources is not set and the machine could not be read"
                );
                Room::default()
            }
        };
        let _ = self.here.set(node);
        self.rooms.lend(node, lent).await
    }

    /// This node can run a container, or cannot, from now on. Without what it
    /// lends no step comes here, so there is nothing to say then.
    pub async fn takes_steps_here(&self, takes: bool) -> anyhow::Result<()> {
        match self.here.get() {
            Some(here) => self.rooms.takes_steps(*here, takes).await,
            None => Ok(()),
        }
    }

    /// Why a run of `workflow` is not started: one of its states asks for
    /// more than any server lends. A run is not refused because the servers
    /// could not be read; each of its states asks again.
    pub async fn refuse_start(&self, workflow: &Workflow) -> Option<String> {
        match self.rooms.servers().await {
            Ok(servers) => workflow_refusal(workflow, &servers),
            Err(e) => {
                tracing::warn!(error = %e, "the servers' room could not be read at a run's start");
                None
            }
        }
    }

    /// Take room for `state` of `run`, on `only` when it is named.
    pub async fn take(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
        only: Option<NodeId>,
    ) -> RoomAnswer {
        let declared = match self.states.state(tenant, run, state).await {
            Ok(declared) => declared,
            Err(sentence) => return RoomAnswer::Refused(sentence),
        };
        let Some(room) = asked_by(&declared) else {
            return RoomAnswer::NotNeeded;
        };
        // The containers of a run on an edge host are there, and only the
        // server that holds the run reaches it.
        match self.states.holder_of_edge_run(tenant, run).await {
            Ok(None) if names_a_runner(&declared.kind) => {
                match self.states.hosted_instead(tenant, run).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return RoomAnswer::Refused(format!(
                            "State {state} is for a runner and its run is on none, so it was not run; it is not run hosted instead"
                        ));
                    }
                    Err(sentence) => return RoomAnswer::Refused(sentence),
                }
            }
            Ok(None) => {}
            Ok(Some(_)) if self.alone => return RoomAnswer::Here,
            Ok(Some(holder)) => return RoomAnswer::On(holder),
            Err(sentence) => return RoomAnswer::Refused(sentence),
        }
        let services = declared.services.len();
        let ask = StepAsk {
            tenant_id: tenant.clone(),
            run,
            state: state.to_string(),
            room,
            only,
        };
        let found = match answered("the servers' room", || self.rooms.take(&ask)).await {
            Ok(found) => found,
            Err(sentence) => return RoomAnswer::Refused(sentence),
        };
        let waits = matches!(found.choice, Choice::Full { .. }) && found.waited < WAITS_AT_MOST;
        let for_disk =
            matches!(found.choice, Choice::Full { .. }) && self.waits_for_disk(&room, only).await;
        let sentence = match found.choice {
            Choice::On(_) if self.alone => return RoomAnswer::Here,
            Choice::On(node) => return RoomAnswer::On(node),
            Choice::Full { .. } if for_disk => {
                short_of_disk_sentence(state, &room, services, waits)
            }
            _ if only.is_some() => {
                one_server_sentence(state, &room, services, &found.choice, waits)
            }
            Choice::Full { most_free } if waits => full_sentence(state, &room, services, most_free),
            Choice::Full { most_free } => waited_sentence(state, &room, services, most_free),
            Choice::TooLarge { most } => too_large_sentence(state, &room, services, most),
        };
        if waits {
            return RoomAnswer::Waits {
                ask_again: ask_again_after(found.waited),
                sentence,
            };
        }
        self.give_back(tenant, run, state).await;
        RoomAnswer::Refused(sentence)
    }

    /// Whether a state that found no room would have it but for a server's
    /// disk space. It changes only what the state is told.
    async fn waits_for_disk(&self, room: &Room, only: Option<NodeId>) -> bool {
        match self.rooms.servers().await {
            Ok(servers) => servers.waits_for_disk(room, only),
            Err(e) => {
                tracing::warn!(error = %e, "whether a state waits for disk space could not be read");
                false
            }
        }
    }

    /// The state has ended, or asks no more. A row that could not be removed
    /// counts for nothing once its run has ended.
    pub async fn give_back(&self, tenant: &TenantId, run: Uuid, state: &str) {
        if let Err(e) = self.rooms.give_back(tenant, run, state).await {
            tracing::warn!(execution_id = %run, state, error = %e, "a state's room was not given back");
        }
    }
}

impl StepRooms {
    /// What the states of `run` that have no room yet wait for.
    pub async fn waiting(&self, tenant: &TenantId, run: Uuid) -> Vec<Waiting> {
        match self.rooms.waiting(tenant, run).await {
            Ok(waiting) => waiting,
            Err(e) => {
                tracing::warn!(execution_id = %run, error = %e, "a run's waiting states could not be read");
                Vec::new()
            }
        }
    }
}

/// What each service of a state may use, by the service's name.
#[async_trait]
impl crate::application::state_services::ServiceResources for StepRooms {
    async fn of_state(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &StateName,
    ) -> Result<HashMap<String, ContainerResources>, String> {
        let declared = match self.held(tenant, run, state.as_str()).await? {
            Some((declared, _)) => declared,
            None => self.states.state(tenant, run, state.as_str()).await?,
        };
        let unnamed = ContainerResources {
            cpu: None,
            memory: None,
            timeout: None,
        };
        Ok(declared
            .services
            .into_iter()
            .map(|service| {
                let resources = service.resources.unwrap_or_else(|| unnamed.clone());
                (service.name, resources)
            })
            .collect())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::domain::step_room::{Found, Machine, Member, Servers, Waiting};
    use crate::infrastructure::workflow_parser::WorkflowParser;

    const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: sized
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/rust:1"
      command: ["cargo", "test"]
      resources: { cpu: 4000, memory: "8Gi" }
      services:
        - name: postgres
          image: "docker.io/library/postgres:17"
          ports: [5432]
          resources: { cpu: 500, memory: "1Gi" }
        - name: redis
          image: "docker.io/library/redis:7"
          ports: [6379]
      transitions:
        - { condition: always, target: DONE }
    DONE:
      kind: ContainerRun
      name: done
      image: "docker.io/library/busybox:1"
      command: ["true"]
      transitions: []
"#;

    const GIB: u64 = 1_073_741_824;

    fn workflow() -> Workflow {
        WorkflowParser::parse_yaml(WORKFLOW).expect("the workflow parses")
    }

    struct Manifest(Workflow);

    #[async_trait]
    impl DeclaredStates for Manifest {
        async fn state(&self, _: &TenantId, _: Uuid, state: &str) -> Result<WorkflowState, String> {
            self.0
                .spec
                .states
                .iter()
                .find(|(name, _)| name.as_str() == state)
                .map(|(_, declared)| declared.clone())
                .ok_or_else(|| format!("no state {state}"))
        }
    }

    /// One server, and a wait of a given length.
    pub(crate) struct OneServer {
        servers: Servers,
        waited: Duration,
        asked: Mutex<Vec<Room>>,
        lent: Mutex<Vec<Room>>,
        given_back: Mutex<Vec<String>>,
        /// How many asks fail before one is answered.
        failures: Mutex<usize>,
    }

    impl OneServer {
        fn fails(&self) -> anyhow::Result<()> {
            let mut failures = self.failures.lock();
            if *failures > 0 {
                *failures -= 1;
                anyhow::bail!("the connection was closed");
            }
            Ok(())
        }
    }

    #[async_trait]
    impl StepRoomRepository for OneServer {
        async fn lend(&self, _: NodeId, room: Room) -> anyhow::Result<()> {
            self.lent.lock().push(room);
            Ok(())
        }
        async fn takes_steps(&self, _: NodeId, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn servers(&self) -> anyhow::Result<Servers> {
            Ok(self.servers.clone())
        }
        async fn take(&self, ask: &StepAsk) -> anyhow::Result<Found> {
            self.asked.lock().push(ask.room);
            self.fails()?;
            Ok(Found {
                choice: self.servers.choose(&ask.room, ask.only),
                waited: self.waited,
            })
        }
        async fn held(
            &self,
            _: &TenantId,
            _: Uuid,
            _: &str,
        ) -> anyhow::Result<Option<(NodeId, Room)>> {
            self.fails()?;
            let here = NodeId(Uuid::from_u128(7));
            Ok(self.asked.lock().last().map(|room| (here, *room)))
        }
        async fn give_back(&self, _: &TenantId, _: Uuid, state: &str) -> anyhow::Result<()> {
            self.given_back.lock().push(state.to_string());
            Ok(())
        }
        async fn taken_on(&self, _: NodeId) -> anyhow::Result<Vec<(TenantId, Uuid, String)>> {
            Ok(Vec::new())
        }
        async fn waiting(&self, _: &TenantId, _: Uuid) -> anyhow::Result<Vec<Waiting>> {
            Ok(vec![Waiting {
                state: "CHECK".to_string(),
                room: Room {
                    cpu_millis: 1_000,
                    memory_bytes: GIB,
                },
                since: chrono::DateTime::UNIX_EPOCH,
                waited: Duration::from_secs(90),
                ahead: Some(2),
            }])
        }
    }

    pub(crate) fn rooms(
        lends_gib: u64,
        taken_gib: u64,
        waited: u64,
    ) -> (Arc<OneServer>, StepRooms) {
        let room = |gib: u64, cpu_millis| Room {
            cpu_millis,
            memory_bytes: gib * GIB,
        };
        let one = Arc::new(OneServer {
            servers: Servers {
                members: vec![Member {
                    node_id: NodeId(Uuid::from_u128(7)),
                    lends: room(lends_gib, 8_000),
                    taken: room(taken_gib, 0),
                    takes_steps: true,
                    drained: false,
                    short_of_disk: false,
                }],
                ..Default::default()
            },
            waited: Duration::from_secs(waited),
            asked: Mutex::default(),
            lent: Mutex::default(),
            given_back: Mutex::default(),
            failures: Mutex::default(),
        });
        let service = StepRooms::new(one.clone(), Arc::new(Manifest(workflow())), false);
        (one, service)
    }

    /// Run 1 asks for room for its state CHECK.
    pub(crate) async fn check(service: &StepRooms) -> RoomAnswer {
        service
            .take(&TenantId::consumer(), Uuid::from_u128(1), "CHECK", None)
            .await
    }

    #[tokio::test]
    async fn a_step_asks_for_itself_and_its_services_together() {
        let (one, service) = rooms(12, 0, 0);
        assert_eq!(
            check(&service).await,
            RoomAnswer::On(NodeId(Uuid::from_u128(7)))
        );
        assert_eq!(
            *one.asked.lock(),
            vec![Room {
                cpu_millis: 5_500,
                memory_bytes: 11 * GIB
            }],
            "8 GiB for the step, 1 for postgres, 2 for redis, which names no size"
        );
    }

    /// Every run is on an edge host, held by member 9.
    struct OnEdge(Workflow);

    #[async_trait]
    impl DeclaredStates for OnEdge {
        async fn state(&self, t: &TenantId, r: Uuid, state: &str) -> Result<WorkflowState, String> {
            Manifest(self.0.clone()).state(t, r, state).await
        }
        async fn holder_of_edge_run(
            &self,
            _: &TenantId,
            _: Uuid,
        ) -> Result<Option<NodeId>, String> {
            Ok(Some(NodeId(Uuid::from_u128(9))))
        }
    }

    /// [`WORKFLOW`] with every step for a runner.
    fn for_a_runner() -> Workflow {
        let kind = "kind: ContainerRun\n";
        let placed = format!("{kind}      placement: edge\n      edge: {{ labels: [linux] }}\n");
        let manifest = WORKFLOW.replace(kind, &placed);
        WorkflowParser::parse_yaml(&manifest).expect("the workflow parses")
    }

    /// Every run was for a runner and was started on our servers instead.
    struct HostedInstead(Workflow);

    #[async_trait]
    impl DeclaredStates for HostedInstead {
        async fn state(&self, t: &TenantId, r: Uuid, state: &str) -> Result<WorkflowState, String> {
            Manifest(self.0.clone()).state(t, r, state).await
        }
        async fn hosted_instead(&self, _: &TenantId, _: Uuid) -> Result<bool, String> {
            Ok(true)
        }
    }

    /// A state for a runner takes room as any other once its run was started
    /// on our servers.
    #[tokio::test]
    async fn a_state_of_a_run_our_servers_took_over_takes_room_there() {
        let (one, _) = rooms(12, 0, 0);
        let states = Arc::new(HostedInstead(for_a_runner()));
        let rooms = StepRooms::new(one.clone(), states, false);
        let server = NodeId(Uuid::from_u128(7));
        assert_eq!(check(&rooms).await, RoomAnswer::On(server));
        assert_eq!(one.asked.lock().len(), 1);
    }

    /// A state that names a runner, of a run that is on none, takes no room
    /// on a server.
    #[tokio::test]
    async fn a_state_for_a_runner_is_not_run_on_a_server() {
        let (one, _) = rooms(12, 0, 0);
        let rooms = StepRooms::new(one.clone(), Arc::new(Manifest(for_a_runner())), false);
        match check(&rooms).await {
            RoomAnswer::Refused(why) => assert!(why.contains("not run hosted instead"), "{why}"),
            answer => panic!("it was answered {answer:?}"),
        }
        assert!(one.asked.lock().is_empty());
    }

    /// A state of a run on an edge host takes no room on a server, and is run
    /// by the member that holds the run's stream.
    #[tokio::test]
    async fn a_state_on_an_edge_host_takes_no_servers_room() {
        let (one, _) = rooms(1, 0, 0);
        let states = Arc::new(OnEdge(workflow()));
        let cluster = StepRooms::new(one.clone(), states.clone(), false);
        let holder = NodeId(Uuid::from_u128(9));
        assert_eq!(check(&cluster).await, RoomAnswer::On(holder));
        let alone = StepRooms::new(one.clone(), states, true);
        assert_eq!(check(&alone).await, RoomAnswer::Here);
        assert!(one.asked.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_the_record_fails_to_answer_for_a_moment_is_made_again() {
        let (one, service) = rooms(12, 0, 0);
        *one.failures.lock() = 3;
        assert_eq!(
            check(&service).await,
            RoomAnswer::On(NodeId(Uuid::from_u128(7)))
        );
        assert_eq!(one.asked.lock().len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_starts_when_its_states_room_is_read_a_moment_later() {
        let (one, service) = rooms(12, 0, 0);
        check(&service).await;
        *one.failures.lock() = 3;
        assert!(admit(&service, 4_000, "8Gi").await.unwrap().is_some());
        assert_eq!(*one.failures.lock(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_ask_the_record_does_not_answer_in_time_is_refused() {
        let (one, service) = rooms(12, 0, 0);
        *one.failures.lock() = usize::MAX;
        let began = tokio::time::Instant::now();
        assert_eq!(
            check(&service).await,
            RoomAnswer::Refused(
                "the servers' room could not be read, so the state was not run".to_string()
            )
        );
        // The worker's own limit for one ask is a minute.
        assert!(began.elapsed() <= Duration::from_secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_never_answers_is_not_waited_for_for_ever() {
        let asked = Mutex::new(0);
        let answer = answered("the state's run", || {
            *asked.lock() += 1;
            std::future::pending::<Result<(), String>>()
        });
        let limit = Duration::from_secs(21);
        let answer = tokio::time::timeout(limit, answer).await;
        assert_eq!(
            answer.expect("it ends by itself").unwrap_err(),
            "the state's run could not be read, so the state was not run"
        );
        assert_eq!(*asked.lock(), 1);
    }

    #[tokio::test]
    async fn a_step_that_fits_nowhere_is_refused_at_once_with_the_numbers() {
        let (one, service) = rooms(4, 0, 0);
        let said = "Step CHECK asks for 11 GiB and 5.5 CPUs, its 2 services included. The most a server here lends to one step is 4 GiB and 8 CPUs. Ask for less, or ask an operator for a larger server.";
        assert_eq!(check(&service).await, RoomAnswer::Refused(said.to_string()));
        assert_eq!(*one.given_back.lock(), vec!["CHECK".to_string()]);
        assert_eq!(
            service.refuse_start(&workflow()).await.as_deref(),
            Some(said),
            "and its run is refused before it starts"
        );
    }

    #[tokio::test]
    async fn a_step_that_finds_the_server_full_waits_six_hours_and_then_fails() {
        let (one, service) = rooms(12, 6, 90);
        assert_eq!(service.refuse_start(&workflow()).await, None);
        assert_eq!(
            check(&service).await,
            RoomAnswer::Waits {
                ask_again: Duration::from_secs(15),
                sentence: "Step CHECK asks for 11 GiB and 5.5 CPUs, its 2 services included. It waits: the most a server has free now is 6 GiB and 8 CPUs.".to_string(),
            }
        );
        assert!(one.given_back.lock().is_empty(), "it keeps its place");
        assert_eq!(
            service
                .waiting(&TenantId::consumer(), Uuid::from_u128(1))
                .await,
            vec![Waiting {
                state: "CHECK".to_string(),
                room: Room {
                    cpu_millis: 1_000,
                    memory_bytes: GIB,
                },
                since: chrono::DateTime::UNIX_EPOCH,
                waited: Duration::from_secs(90),
                ahead: Some(2),
            }]
        );

        // One cut starts the pipelines of many trees, whose steps run one after
        // another on the one large server.
        let (one, service) = rooms(12, 6, 21_599);
        let RoomAnswer::Waits { ask_again, .. } = check(&service).await else {
            panic!("it waits for six hours");
        };
        assert_eq!(ask_again, Duration::from_secs(60));
        assert!(one.given_back.lock().is_empty(), "it keeps its place");

        let (one, service) = rooms(12, 6, 21_600);
        let RoomAnswer::Refused(sentence) = check(&service).await else {
            panic!("six hours is the most a step waits");
        };
        assert!(sentence.contains("for 360 minutes"), "{sentence}");
        assert_eq!(*one.given_back.lock(), vec!["CHECK".to_string()]);
    }

    #[tokio::test]
    async fn a_step_whose_server_is_short_of_disk_space_waits_and_is_told_so() {
        let node = NodeId(Uuid::from_u128(7));
        for (waited, only, waits) in [
            (90, None, true),
            (90, Some(node), true),
            (21_600, None, false),
        ] {
            let (one, service) = rooms(12, 0, waited);
            drop(service);
            let mut one = Arc::try_unwrap(one).ok().expect("held here alone");
            one.servers.members[0].short_of_disk = true;
            let one = Arc::new(one);
            let service = StepRooms::new(one.clone(), Arc::new(Manifest(workflow())), false);
            let answer = service
                .take(&TenantId::consumer(), Uuid::from_u128(1), "CHECK", only)
                .await;
            let asks = "Step CHECK asks for 11 GiB and 5.5 CPUs, its 2 services included.";
            let expected = if waits {
                RoomAnswer::Waits {
                    ask_again: Duration::from_secs(15),
                    sentence: format!(
                        "{asks} It waits: the server with room for it is low on disk space."
                    ),
                }
            } else {
                RoomAnswer::Refused(format!(
                    "{asks} It waited 360 minutes, and the server with room for it is low on disk space. Run it again later."
                ))
            };
            assert_eq!(answer, expected);
            assert_eq!(one.given_back.lock().is_empty(), waits);
        }
    }

    /// Another server may lend more, so what this step is told is about the
    /// one server that has its image.
    #[tokio::test]
    async fn a_step_that_uses_an_image_its_run_built_is_told_about_the_server_that_has_it() {
        let node = NodeId(Uuid::from_u128(7));
        for (lends, taken, waited, says) in [
            (
                4,
                0,
                0,
                "That server lends at most 4 GiB and 8 CPUs to one step. Ask for less, or ask an operator for more room there.",
            ),
            (12, 6, 90, "It waits: that server has 6 GiB and 8 CPUs free now."),
            (
                12,
                6,
                21_600,
                "That server did not have that much free for 360 minutes; it has 6 GiB and 8 CPUs free now. Run it again later, or ask for less.",
            ),
        ] {
            let (_, service) = rooms(lends, taken, waited);
            let answer = service
                .take(&TenantId::consumer(), Uuid::from_u128(1), "CHECK", Some(node))
                .await;
            let (RoomAnswer::Refused(sentence) | RoomAnswer::Waits { sentence, .. }) = answer
            else {
                panic!("the server has no room for it: {answer:?}");
            };
            assert_eq!(
                sentence,
                format!("Step CHECK asks for 11 GiB and 5.5 CPUs, its 2 services included. It uses an image its run built, which only one server has. {says}")
            );
        }
    }

    #[tokio::test]
    async fn an_operators_amount_is_lent_as_it_is_and_without_one_the_reserve_is_kept() {
        let (one, service) = rooms(12, 0, 0);
        let node = NodeId(Uuid::from_u128(7));
        let room = |gib: u64, cpu_millis| Room {
            cpu_millis,
            memory_bytes: gib * GIB,
        };
        let machine = Machine {
            total: room(7, 2_000),
            available_memory_bytes: 5 * GIB,
        };
        let named = room(6, 2_000);
        service
            .lend(node, Some(named), Some(machine))
            .await
            .unwrap();
        service.lend(node, None, Some(machine)).await.unwrap();
        service.lend(node, None, None).await.unwrap();
        assert_eq!(
            *one.lent.lock(),
            vec![named, room(3, 1_000), Room::default()],
            "a machine that could not be read lends nothing"
        );
    }

    #[tokio::test]
    async fn a_service_is_held_to_what_its_manifest_names() {
        use crate::application::state_services::ServiceResources;
        let (_, service) = rooms(12, 0, 0);
        let named = service
            .of_state(
                &TenantId::consumer(),
                Uuid::from_u128(1),
                &StateName::new("CHECK").unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(named["postgres"].cpu, Some(500));
        assert_eq!(named["redis"].memory, None, "it names none");
    }

    async fn admit(
        service: &StepRooms,
        cpu: u32,
        memory: &str,
    ) -> Result<Option<StepInRoom>, String> {
        let asks = ContainerResources {
            cpu: Some(cpu),
            memory: Some(memory.to_string()),
            timeout: None,
        };
        service
            .admit(
                &TenantId::consumer(),
                Uuid::from_u128(1),
                "CHECK",
                Some(&asks),
            )
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_states_steps_and_services_stay_in_the_room_it_took() {
        let (_, service) = rooms(12, 0, 0);
        assert!(
            admit(&service, 64_000, "64Gi").await.unwrap().is_none(),
            "a state that took no room is held to none"
        );
        check(&service).await;

        let refused = admit(&service, 4_000, "9Gi").await.unwrap_err();
        assert_eq!(
            refused,
            "Step CHECK does not fit in the room it was given: its workflow was changed while the run went on, or the step is still running from before. Run it again."
        );
        assert!(admit(&service, 4_001, "8Gi").await.is_err(), "nor by CPU");

        let step = admit(&service, 4_000, "8Gi").await.unwrap();
        assert!(step.is_some());
        assert!(
            admit(&service, 100, "1Mi").await.is_err(),
            "the step and the services use all of it"
        );
        drop(step);
        let first = admit(&service, 2_000, "4Gi").await.unwrap();
        let second = admit(&service, 2_000, "4Gi").await.unwrap();
        assert!(
            first.is_some() && second.is_some(),
            "parallel steps share it"
        );
    }

    /// A state that ran out of time is entered again while its step from
    /// before still ends.
    #[tokio::test(start_paused = true)]
    async fn a_step_waits_for_the_one_from_before_to_end() {
        let (_, service) = rooms(12, 0, 0);
        check(&service).await;
        let before = admit(&service, 4_000, "8Gi").await.unwrap();
        let began = tokio::time::Instant::now();
        let (step, ()) = tokio::join!(admit(&service, 4_000, "8Gi"), async {
            tokio::time::sleep(Duration::from_secs(40)).await;
            drop(before);
        });
        assert!(step.unwrap().is_some());
        assert_eq!(began.elapsed().as_secs(), 40, "it starts as soon as it can");
    }

    #[tokio::test(start_paused = true)]
    async fn a_step_waits_a_minute_at_most_and_one_too_large_by_itself_not_at_all() {
        let (_, service) = rooms(12, 0, 0);
        check(&service).await;
        let _before = admit(&service, 4_000, "8Gi").await.unwrap();
        let began = tokio::time::Instant::now();
        assert!(admit(&service, 4_000, "9Gi").await.is_err());
        assert_eq!(began.elapsed().as_secs(), 0);
        assert!(admit(&service, 4_000, "8Gi").await.is_err());
        assert_eq!(began.elapsed().as_secs(), 60);
    }

    /// Its time ran out, or its run was cancelled, while it waited.
    #[tokio::test(start_paused = true)]
    async fn a_step_whose_state_gave_its_room_back_while_it_waited_is_refused() {
        let (one, service) = rooms(12, 0, 0);
        check(&service).await;
        let before = admit(&service, 4_000, "8Gi").await.unwrap();
        let (step, ()) = tokio::join!(admit(&service, 4_000, "8Gi"), async {
            tokio::time::sleep(Duration::from_secs(40)).await;
            one.asked.lock().clear();
            drop(before);
        });
        assert!(step.is_err(), "nobody would count it");
    }

    #[tokio::test]
    async fn room_on_another_server_starts_nothing_here() {
        let (_, service) = rooms(12, 0, 0);
        check(&service).await;
        let other = NodeId(Uuid::from_u128(8));
        service.lend(other, None, None).await.unwrap();
        assert_eq!(
            admit(&service, 4_000, "8Gi").await.unwrap_err(),
            "Step CHECK was given room on another server than the one it reached. Run it again."
        );

        let (_, service) = rooms(12, 0, 0);
        check(&service).await;
        let here = NodeId(Uuid::from_u128(7));
        service.lend(here, None, None).await.unwrap();
        assert!(admit(&service, 4_000, "8Gi").await.unwrap().is_some());
    }

    /// The workflow is stored again, smaller, after the state took its room.
    #[tokio::test]
    async fn a_state_whose_size_changed_after_it_took_room_starts_nothing() {
        use crate::application::state_services::ServiceResources;
        let (one, service) = rooms(12, 0, 0);
        check(&service).await;
        let smaller = WORKFLOW.replace("cpu: 4000, memory: \"8Gi\"", "cpu: 500, memory: \"1Gi\"");
        let smaller = WorkflowParser::parse_yaml(&smaller).expect("the workflow parses");
        let after = StepRooms::new(one, Arc::new(Manifest(smaller)), false);
        assert!(admit(&after, 500, "1Gi").await.is_err());
        let services = after
            .of_state(
                &TenantId::consumer(),
                Uuid::from_u128(1),
                &StateName::new("CHECK").unwrap(),
            )
            .await;
        assert!(services.is_err(), "{services:?}");
    }
}
