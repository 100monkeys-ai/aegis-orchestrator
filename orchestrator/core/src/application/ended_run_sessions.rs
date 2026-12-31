// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A run's SEAL sessions end with the run (ADR-035; ADR-088 S5)
//!
//! A pass, made at a short interval, over the runs that have ended and still
//! have an active session: the gateway's session is ended first, then core's.
//! Core's session stays `Active` until the gateway has answered, so it is the
//! record of what is still to do. A gateway that does not answer, and an
//! orchestrator that stops half way, leave the rest to the next pass.
//!
//! The pass reads the runs' own records, so it does not matter how a run
//! ended: by itself, by a cancel, by its deadline, by the container reaper,
//! by a drain or by the restart pass. Core itself does not wait for it:
//! `ToolInvocationService` reads the run's record at each call.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::application::ports::SealGatewayClient;
use crate::domain::repository::ExecutionRepository;
use crate::domain::seal_session_repository::SealSessionRepository;

/// Why the session of a run that has ended is no longer active.
pub const RUN_ENDED: &str = "run_ended";

/// How often the pass is made.
pub const END_SESSIONS_EVERY: Duration = Duration::from_secs(15);

/// The longest one call to the gateway may take.
const GATEWAY_ANSWERS_WITHIN: Duration = Duration::from_secs(5);

/// After this many calls the gateway did not take, the pass stops.
const MAX_FAILED_CALLS: usize = 3;

/// End the sessions of every run that has ended, on the gateway and then in
/// core's store. Answers how many runs' sessions were ended.
pub async fn end_sessions_of_ended_runs(
    sessions: &dyn SealSessionRepository,
    executions: &dyn ExecutionRepository,
    gateway: &dyn SealGatewayClient,
) -> Result<usize> {
    let runs = sessions
        .runs_with_sessions_to_end()
        .await
        .context("list the ended runs with an active SEAL session")?;
    let mut ended = 0;
    let mut failed = 0;
    for run in runs {
        match executions.find_by_id_unscoped(run).await {
            Ok(Some(execution)) if execution.is_completed() => {}
            Ok(_) => continue,
            Err(e) => {
                tracing::warn!(execution_id = %run, error = %e, "Could not read a run whose SEAL session may be due to end; the next pass reads it again");
                continue;
            }
        }
        let answer = tokio::time::timeout(
            GATEWAY_ANSWERS_WITHIN,
            gateway.end_session(&run.0.to_string()),
        )
        .await;
        let refused = match answer {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(_) => Some("no answer in time".to_string()),
        };
        if let Some(error) = refused {
            tracing::warn!(execution_id = %run, %error, "The SEAL gateway did not end a run's session; the next pass asks again");
            failed += 1;
            if failed >= MAX_FAILED_CALLS {
                break;
            }
            continue;
        }
        if let Err(e) = sessions
            .revoke_for_execution(&run, RUN_ENDED.to_string())
            .await
        {
            tracing::warn!(execution_id = %run, error = %e, "Could not record the end of a run's SEAL session; the next pass records it");
            continue;
        }
        ended += 1;
    }
    Ok(ended)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ports::SealSessionCreateRequest;
    use crate::domain::agent::AgentId;
    use crate::domain::execution::{Execution, ExecutionId, ExecutionInput};
    use crate::domain::seal_session::{AttestingCredential, SealSession};
    use crate::domain::secrets::SensitiveString;
    use crate::domain::security_context::{SecurityContext, SecurityContextMetadata};
    use crate::domain::tenant::TenantId;
    use crate::infrastructure::repositories::InMemoryExecutionRepository;
    use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
    use std::sync::Mutex;

    /// A gateway that is told of each end, and refuses while `down`.
    #[derive(Default)]
    struct Gateway {
        down: Mutex<bool>,
        ended: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl SealGatewayClient for Gateway {
        async fn end_session(
            &self,
            execution_id: &str,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            if *self.down.lock().unwrap() {
                return Err("down".into());
            }
            self.ended.lock().unwrap().push(execution_id.to_string());
            Ok(())
        }

        async fn create_session(
            &self,
            _request: SealSessionCreateRequest,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            unreachable!("no session is made in these tests")
        }
    }

    #[derive(Default)]
    struct Node {
        agent: AgentId,
        sessions: InMemorySealSessionRepository,
        executions: InMemoryExecutionRepository,
        gateway: Gateway,
    }

    impl Node {
        /// A session under `token` for a run `end` has brought to its state.
        async fn run(&self, token: &str, end: impl FnOnce(&mut Execution)) -> ExecutionId {
            let mut execution = Execution::new(
                self.agent,
                ExecutionInput {
                    intent: None,
                    input: serde_json::Value::Null,
                    workspace_volume_id: None,
                    workspace_volume_mount_path: None,
                    workspace_remote_path: None,
                    workflow_execution_id: None,
                    attachments: Vec::new(),
                },
                1,
                "ctx".to_string(),
            );
            execution.tenant_id = TenantId::consumer();
            execution.start();
            end(&mut execution);
            self.executions
                .save_for_tenant(&TenantId::consumer(), &execution)
                .await
                .unwrap();
            self.session(token, execution.id).await;
            execution.id
        }

        async fn session(&self, token: &str, execution: ExecutionId) {
            let context = SecurityContext {
                name: "ctx".to_string(),
                description: "ctx".to_string(),
                capabilities: vec![],
                deny_list: vec![],
                metadata: SecurityContextMetadata {
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                    version: 1,
                },
            };
            self.sessions
                .save(
                    SealSession::new(
                        self.agent,
                        execution,
                        vec![],
                        token.to_string(),
                        context,
                        TenantId::consumer(),
                    )
                    .with_attesting_credential(AttestingCredential::Issued),
                )
                .await
                .unwrap();
        }

        async fn is_active(&self, token: &str) -> bool {
            self.sessions
                .find_active_by_security_token(&SensitiveString::from(token.to_string()))
                .await
                .unwrap()
                .is_some()
        }

        async fn pass(&self) -> usize {
            end_sessions_of_ended_runs(&self.sessions, &self.executions, &self.gateway)
                .await
                .unwrap()
        }
    }

    #[tokio::test]
    async fn an_ended_runs_session_ends_on_the_gateway_and_in_core() {
        let node = Node::default();
        let completed = node.run("completed", |e| e.complete()).await;
        let failed = node.run("failed", |e| e.fail("stopped".to_string())).await;

        assert_eq!(node.pass().await, 2);

        let mut told = node.gateway.ended.lock().unwrap().clone();
        told.sort();
        let mut expected = vec![completed.0.to_string(), failed.0.to_string()];
        expected.sort();
        assert_eq!(told, expected);
        assert!(!node.is_active("completed").await);
        assert!(!node.is_active("failed").await);
        assert_eq!(node.pass().await, 0, "an ended session is not ended twice");
    }

    /// The same agent's other run, and a conversation, which has no record,
    /// keep their sessions.
    #[tokio::test]
    async fn a_running_runs_session_and_a_conversations_stay() {
        let node = Node::default();
        node.run("ended", |e| e.complete()).await;
        node.run("running", |_| {}).await;
        node.session("conversation", ExecutionId::new()).await;

        assert_eq!(node.pass().await, 1);

        assert!(!node.is_active("ended").await);
        assert!(node.is_active("running").await);
        assert!(node.is_active("conversation").await);
    }

    #[tokio::test]
    async fn a_gateway_that_does_not_answer_is_asked_again() {
        let node = Node::default();
        let run = node.run("ended", |e| e.complete()).await;
        *node.gateway.down.lock().unwrap() = true;
        assert_eq!(node.pass().await, 0);
        assert!(
            node.is_active("ended").await,
            "the session is still to be ended"
        );

        *node.gateway.down.lock().unwrap() = false;
        assert_eq!(node.pass().await, 1);
        assert_eq!(*node.gateway.ended.lock().unwrap(), vec![run.0.to_string()]);
        assert!(!node.is_active("ended").await);
    }
}
