// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Room for an image build
//!
//! A build runs beside the workflow steps of its server, so it takes its
//! limit out of what that server lends to them (AEGIS ADR-152, ADR-174 D7).
//! Core starts the build itself, so core waits here and the worker does not
//! ask.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;
use uuid::Uuid;

use super::{ask_again_after, unread, StepRooms};
use crate::domain::cluster::NodeId;
use crate::domain::step_room::{
    build_too_large_sentence, build_waited_sentence, Choice, Found, Room, StepAsk,
    StepRoomRepository,
};
use crate::domain::tenant::TenantId;
use crate::domain::workflow::StateKind;

/// How long the record has to answer one ask.
const ANSWERS_WITHIN: Duration = Duration::from_secs(20);

/// How long the record may fail before a build that waits is refused: well
/// within the two minutes after which it would lose its place.
const FAILS_AT_MOST: Duration = Duration::from_secs(60);

/// How often room is given back before it is left to the end of the run.
const GIVEN_BACK_AT_MOST: usize = 3;

const TRIED_AGAIN_AFTER: Duration = Duration::from_secs(1);

/// Why a build has no room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoRoomForBuild {
    /// Its time to wait is over.
    TimedOut(String),
    /// Waiting would not help.
    Refused(String),
}

/// A build that has room on this server, or waits for it. Dropped, it gives
/// back the room, or its place among the waiting.
pub struct BuildInRoom {
    rooms: Arc<dyn StepRoomRepository>,
    tenant: TenantId,
    run: Uuid,
    state: String,
    /// Kept until the room is given back, so that a state built again does
    /// not lose its new room to the end of the build before.
    turn: Option<OwnedMutexGuard<()>>,
}

impl std::fmt::Debug for BuildInRoom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildInRoom")
            .field("run", &self.run)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Drop for BuildInRoom {
    fn drop(&mut self) {
        // Without a runtime core is ending; the room then counts until the
        // state asks again or its run ends.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (rooms, tenant, run) = (self.rooms.clone(), self.tenant.clone(), self.run);
        let state = std::mem::take(&mut self.state);
        let turn = self.turn.take();
        runtime.spawn(async move {
            for _ in 0..GIVEN_BACK_AT_MOST {
                let giving = rooms.give_back(&tenant, run, &state);
                let e = match tokio::time::timeout(ANSWERS_WITHIN, giving).await {
                    Ok(Ok(())) => break,
                    Ok(Err(e)) => e.to_string(),
                    Err(_) => "no answer in time".to_string(),
                };
                tracing::warn!(execution_id = %run, state, error = %e, "a build's room was not given back");
                tokio::time::sleep(TRIED_AGAIN_AFTER).await;
            }
            drop(turn);
        });
    }
}

impl StepRooms {
    /// Give back the room that builds of an earlier core have on `here`, this
    /// server, beside the build of `state` of `run`. The caller holds the turn
    /// of builds, so no other build runs or has room by right. `false` when a
    /// room was not decided and this is to be tried again.
    async fn give_back_left(&self, here: NodeId, run: Uuid, state: &str) -> bool {
        let giving = async {
            let mut decided = true;
            for (tenant, its_run, its_state) in self.rooms.taken_on(here).await? {
                if its_run == run && its_state == state {
                    continue;
                }
                match self.states.state(&tenant, its_run, &its_state).await {
                    Ok(declared) if matches!(declared.kind, StateKind::ImageBuild { .. }) => {
                        tracing::info!(execution_id = %its_run, state = its_state, "an earlier core's build gives its room back");
                        self.rooms.give_back(&tenant, its_run, &its_state).await?;
                    }
                    Ok(_) => {}
                    Err(_) => decided = false,
                }
            }
            anyhow::Ok(decided)
        };
        match tokio::time::timeout(ANSWERS_WITHIN, giving).await {
            Ok(Ok(decided)) => decided,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "the room builds left on this server was not given back");
                false
            }
            Err(_) => false,
        }
    }

    /// Take `room` of what this server lends, for the image build of `state`
    /// of `run`, and wait at most `within` for it. One build has room at a
    /// time.
    pub async fn take_for_build(
        &self,
        tenant: &TenantId,
        run: Uuid,
        state: &str,
        room: Room,
        within: Duration,
    ) -> Result<BuildInRoom, NoRoomForBuild> {
        let Some(here) = self.here.get().copied() else {
            return Err(NoRoomForBuild::Refused(build_too_large_sentence(
                state, &room, None,
            )));
        };
        let until = Instant::now() + within;
        let over = |most_free| {
            NoRoomForBuild::TimedOut(build_waited_sentence(state, &room, within, most_free))
        };
        let turn = tokio::time::timeout_at(until, self.builds.clone().lock_owned())
            .await
            .map_err(|_| over(None))?;
        // Made before the first ask: this wait may be given up at any moment.
        let build = BuildInRoom {
            rooms: self.rooms.clone(),
            tenant: tenant.clone(),
            run,
            state: state.to_string(),
            turn: Some(turn),
        };
        let ask = StepAsk {
            tenant_id: tenant.clone(),
            run,
            state: state.to_string(),
            room,
            only: Some(here),
        };
        let mut answered = Instant::now();
        let mut most_free = None;
        let mut only_steps = false;
        loop {
            only_steps = only_steps || self.give_back_left(here, run, state).await;
            let asked = tokio::time::timeout(ANSWERS_WITHIN, self.rooms.take(&ask)).await;
            let ask_again = match asked {
                Ok(Ok(Found { choice, waited })) => {
                    answered = Instant::now();
                    match choice {
                        Choice::On(_) => return Ok(build),
                        Choice::TooLarge { most } => {
                            return Err(NoRoomForBuild::Refused(build_too_large_sentence(
                                state, &room, most,
                            )))
                        }
                        // With no server to name, as one short of disk space,
                        // there is no figure to tell.
                        Choice::Full { most_free: free } => {
                            most_free = Some(free).filter(|free| *free != Room::default());
                        }
                    }
                    ask_again_after(waited)
                }
                failed => {
                    let e = match failed {
                        Ok(Err(e)) => e.to_string(),
                        _ => "no answer in time".to_string(),
                    };
                    if answered.elapsed() >= FAILS_AT_MOST {
                        return Err(NoRoomForBuild::Refused(unread("the servers' room", e)));
                    }
                    tracing::warn!(execution_id = %run, state, error = %e, "a build's room could not be asked for; it asks again");
                    TRIED_AGAIN_AFTER
                }
            };
            if Instant::now() + ask_again >= until {
                tokio::time::sleep_until(until).await;
                return Err(over(most_free));
            }
            tokio::time::sleep(ask_again).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use async_trait::async_trait;
    use parking_lot::Mutex;

    use super::*;
    use crate::application::step_room::DeclaredStates;
    use crate::domain::cluster::NodeId;
    use crate::domain::step_room::{Servers, Waiting};
    use crate::domain::workflow::WorkflowState;
    use crate::infrastructure::workflow_parser::WorkflowParser;

    const GIB: u64 = 1_073_741_824;

    fn room(gib: u64, cpus: u64) -> Room {
        Room {
            cpu_millis: cpus * 1_000,
            memory_bytes: gib * GIB,
        }
    }

    fn here() -> NodeId {
        NodeId(Uuid::from_u128(7))
    }

    /// A server that gives each ask the next of `answers`, and the last one
    /// from then on; `None` is a record that fails.
    struct Answers {
        answers: Mutex<VecDeque<Option<Choice>>>,
        /// "ask" and "back", in the order they came.
        heard: Mutex<Vec<&'static str>>,
        asked: Mutex<Vec<StepAsk>>,
        /// The states that have room there, by their runs.
        taken: Mutex<Vec<(Uuid, String)>>,
        gives_back_after: Duration,
    }

    impl Answers {
        fn heard(&self) -> Vec<&'static str> {
            self.heard.lock().clone()
        }
    }

    #[async_trait]
    impl StepRoomRepository for Answers {
        async fn lend(&self, _: NodeId, _: Room) -> anyhow::Result<()> {
            Ok(())
        }
        async fn takes_steps(&self, _: NodeId, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        async fn servers(&self) -> anyhow::Result<Servers> {
            Ok(Servers::default())
        }
        async fn take(&self, ask: &StepAsk) -> anyhow::Result<Found> {
            self.heard.lock().push("ask");
            self.asked.lock().push(ask.clone());
            let mut answers = self.answers.lock();
            let answer = if answers.len() > 1 {
                answers.pop_front().flatten()
            } else {
                answers.front().copied().flatten()
            };
            let choice = answer.ok_or_else(|| anyhow::anyhow!("the connection was closed"))?;
            Ok(Found {
                choice,
                waited: Duration::ZERO,
            })
        }
        async fn held(
            &self,
            _: &TenantId,
            _: Uuid,
            _: &str,
        ) -> anyhow::Result<Option<(NodeId, Room)>> {
            Ok(None)
        }
        async fn give_back(&self, _: &TenantId, run: Uuid, state: &str) -> anyhow::Result<()> {
            tokio::time::sleep(self.gives_back_after).await;
            self.heard.lock().push("back");
            self.taken
                .lock()
                .retain(|(its_run, its_state)| (*its_run, its_state.as_str()) != (run, state));
            Ok(())
        }
        async fn taken_on(&self, _: NodeId) -> anyhow::Result<Vec<(TenantId, Uuid, String)>> {
            let taken = self.taken.lock().clone();
            Ok(taken
                .into_iter()
                .map(|(run, state)| (TenantId::consumer(), run, state))
                .collect())
        }
        async fn waiting(&self, _: &TenantId, _: Uuid) -> anyhow::Result<Vec<Waiting>> {
            Ok(Vec::new())
        }
    }

    /// A build's room is its server's limit, never the manifest's.
    struct Unread;

    #[async_trait]
    impl DeclaredStates for Unread {
        async fn state(&self, _: &TenantId, _: Uuid, _: &str) -> Result<WorkflowState, String> {
            Err("a build asks for no manifest".to_string())
        }
    }

    async fn server(answers: &[Option<Choice>]) -> (Arc<Answers>, StepRooms) {
        let answers = Arc::new(Answers {
            answers: Mutex::new(answers.iter().copied().collect()),
            heard: Mutex::default(),
            asked: Mutex::default(),
            taken: Mutex::default(),
            gives_back_after: Duration::from_secs(3),
        });
        let service = StepRooms::new(answers.clone(), Arc::new(Unread), false);
        service.lend(here(), Some(room(16, 7)), None).await.unwrap();
        (answers, service)
    }

    async fn build(service: &StepRooms, within: u64) -> Result<BuildInRoom, NoRoomForBuild> {
        service
            .take_for_build(
                &TenantId::consumer(),
                Uuid::from_u128(1),
                "BUILD",
                room(6, 4),
                Duration::from_secs(within),
            )
            .await
    }

    const HAS_ROOM: Option<Choice> = Some(Choice::On(NodeId(Uuid::from_u128(7))));

    fn full() -> Option<Choice> {
        Some(Choice::Full {
            most_free: room(4, 3),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_asks_its_own_server_for_its_limit_and_gives_it_back_at_its_end() {
        let (answers, service) = server(&[HAS_ROOM]).await;
        let running = build(&service, 60).await.unwrap();
        let asked = answers.asked.lock().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].room, room(6, 4));
        assert_eq!(asked[0].only, Some(here()));
        tokio::time::sleep(Duration::from_secs(3600)).await;
        assert_eq!(answers.heard(), ["ask"], "it keeps the room while it runs");
        drop(running);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(answers.heard(), ["ask", "back"]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_that_finds_its_server_full_waits_until_steps_end() {
        let (answers, service) = server(&[full(), None, full(), HAS_ROOM]).await;
        let running = build(&service, 60).await;
        assert!(running.is_ok(), "{running:?}");
        assert_eq!(answers.heard(), ["ask"; 4], "it keeps its place meanwhile");
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_that_waited_as_long_as_it_may_did_not_start_and_leaves_no_place() {
        let (answers, service) = server(&[full()]).await;
        let began = Instant::now();
        assert_eq!(
            build(&service, 600).await.unwrap_err(),
            NoRoomForBuild::TimedOut(
                "The build in step BUILD needs 6 GiB and 4 CPUs. Its server did not have that much free for 10 minutes; it has 4 GiB and 3 CPUs free now. Run it again later.".to_string()
            )
        );
        assert_eq!(began.elapsed().as_secs(), 600);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(answers.heard().last(), Some(&"back"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_larger_than_its_server_lends_is_refused_at_once() {
        for (most, says) in [
            (
                Some(room(4, 2)),
                "The server that builds images lends at most 4 GiB and 2 CPUs. Ask an operator for more room there, or for a smaller limit for builds.",
            ),
            (
                Some(Room::default()),
                "The server that was to build it lends no room; ask an operator.",
            ),
            (
                None,
                "The server that was to build it lends no room; ask an operator.",
            ),
        ] {
            let (_, service) = server(&[Some(Choice::TooLarge { most })]).await;
            let began = Instant::now();
            assert_eq!(
                build(&service, 600).await.unwrap_err(),
                NoRoomForBuild::Refused(format!(
                    "The build in step BUILD needs 6 GiB and 4 CPUs. {says}"
                ))
            );
            assert_eq!(began.elapsed().as_secs(), 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_server_that_has_not_said_what_it_lends_builds_nothing() {
        let (answers, _) = server(&[HAS_ROOM]).await;
        let service = StepRooms::new(answers, Arc::new(Unread), false);
        assert!(matches!(
            build(&service, 60).await,
            Err(NoRoomForBuild::Refused(_))
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_whose_caller_went_away_gives_its_place_back() {
        let (answers, service) = server(&[full()]).await;
        let gone = tokio::time::timeout(Duration::from_secs(30), build(&service, 600)).await;
        assert!(gone.is_err());
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(answers.heard().last(), Some(&"back"));
    }

    /// A server's states: `IMAGE` builds an image, `CHECK` is a step.
    struct Kinds;

    #[async_trait]
    impl DeclaredStates for Kinds {
        async fn state(&self, _: &TenantId, _: Uuid, state: &str) -> Result<WorkflowState, String> {
            const WORKFLOW: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: builds
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/busybox:1"
      command: ["true"]
      transitions: []
    IMAGE:
      kind: image.build
      name: image
      needs: [CHECK]
      source: { tree: repos/app, revision: '{{input.revision}}' }
      context: .
      file: Dockerfile
      platforms: [linux/amd64]
      destination: acme/app
      transitions: []
"#;
            let workflow = WorkflowParser::parse_yaml(WORKFLOW).expect("the workflow parses");
            let (_, declared) = workflow
                .spec
                .states
                .into_iter()
                .find(|(name, _)| name.as_str() == state)
                .ok_or_else(|| format!("no state {state}"))?;
            Ok(declared)
        }
    }

    /// Core has started again, and another run's build is sent first. With the
    /// room of the build before still taken, both would wait for each other.
    #[tokio::test(start_paused = true)]
    async fn a_build_gives_back_the_room_builds_of_an_earlier_core_left_and_no_steps() {
        let (answers, _) = server(&[HAS_ROOM]).await;
        *answers.taken.lock() = vec![
            (Uuid::from_u128(2), "IMAGE".to_string()),
            (Uuid::from_u128(3), "CHECK".to_string()),
        ];
        let service = StepRooms::new(answers.clone(), Arc::new(Kinds), false);
        service.lend(here(), Some(room(16, 7)), None).await.unwrap();
        let _running = build(&service, 60).await.unwrap();
        assert_eq!(answers.heard(), ["back", "ask"]);
        assert_eq!(
            *answers.taken.lock(),
            [(Uuid::from_u128(3), "CHECK".to_string())]
        );
    }

    /// The worker may ask for a build again whose first answer was lost.
    #[tokio::test(start_paused = true)]
    async fn a_state_built_again_keeps_the_room_it_took() {
        let (answers, service) = server(&[HAS_ROOM]).await;
        drop(build(&service, 60).await.unwrap());
        let _again = build(&service, 60).await.unwrap();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            answers.heard(),
            ["ask", "back", "ask"],
            "the end of the first build is over before the second asks"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_record_that_stays_silent_for_a_minute_refuses_the_build() {
        let (_, service) = server(&[None]).await;
        let began = Instant::now();
        assert!(matches!(
            build(&service, 6 * 3600).await,
            Err(NoRoomForBuild::Refused(_))
        ));
        assert!(began.elapsed() <= Duration::from_secs(90));
    }
}
