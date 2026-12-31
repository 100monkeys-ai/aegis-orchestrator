// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The built-in workflows' registration at the daemon's start (zaru
//! ITEM-1463).
//!
//! A registration gives the workflow to the Temporal worker, and a worker
//! that starts beside this node fetches its keys from this node's HTTP port
//! before it takes anything. So the built-ins are registered once the port is
//! open, beside the requests it serves, and again until the worker has taken
//! each one. Until then `/health/ready` names those that are missing.

use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use aegis_orchestrator_core::application::register_workflow::RegisterWorkflowUseCase;
use aegis_orchestrator_core::domain::repository::{AgentRepository, WorkflowRepository};
use aegis_orchestrator_core::domain::runtime_registry::StandardRuntimeRegistry;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::domain::workflow::{RegistrationConsent, WorkflowScope};
use anyhow::{Context, Result};
use tokio::net::TcpListener;
use tracing::{error, info, warn};

use crate::commands::builtins;

/// The wait after the first round that left a built-in out; it doubles after
/// each further one, up to [`LONGEST_PAUSE`].
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

/// The built-in workflows the worker is not known to hold, by name.
pub(crate) struct BuiltinWorkflows {
    missing: Mutex<Vec<&'static str>>,
}

impl BuiltinWorkflows {
    /// Every one of `names` is missing until it is [`Self::taken`].
    pub(crate) fn expecting(names: impl IntoIterator<Item = &'static str>) -> Self {
        Self {
            missing: Mutex::new(names.into_iter().collect()),
        }
    }

    pub(crate) fn missing(&self) -> Vec<&'static str> {
        self.missing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn taken(&self, name: &str) {
        self.missing
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|missing| *missing != name);
    }
}

/// Calls `register` for each missing built-in, round after round with a
/// growing pause from `first_pause`, until none is missing. A round that
/// leaves some out ends in one line that names them and why. `settle` runs
/// after the first round and after each one that registered something.
pub(crate) async fn register_until_taken<R, RF, S, SF>(
    workflows: &BuiltinWorkflows,
    first_pause: Duration,
    register: R,
    settle: S,
) where
    R: Fn(&'static str) -> RF,
    RF: Future<Output = Result<()>>,
    S: Fn() -> SF,
    SF: Future<Output = ()>,
{
    let mut pending = workflows.missing();
    let mut pause = first_pause;
    let mut first_round = true;
    loop {
        let before = pending.len();
        let mut left = Vec::new();
        let mut reasons = Vec::new();
        for name in pending {
            match register(name).await {
                Ok(()) => workflows.taken(name),
                Err(e) => {
                    left.push(name);
                    reasons.push(format!("'{name}' ({e:#})"));
                }
            }
        }
        if first_round || left.len() < before {
            settle().await;
        }
        first_round = false;
        if left.is_empty() {
            info!("Every built-in workflow is registered");
            return;
        }
        let line = format!(
            "Built-in workflows not registered yet, next try in {pause:?}: {}",
            reasons.join("; ")
        );
        if pause < LONGEST_PAUSE {
            warn!("{line}");
        } else {
            error!("{line}");
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(LONGEST_PAUSE);
        pending = left;
    }
}

/// What a built-in's registration needs of the daemon.
pub(crate) struct BuiltinRegistrar {
    pub(crate) register: Arc<dyn RegisterWorkflowUseCase>,
    pub(crate) workflows: Arc<dyn WorkflowRepository>,
    pub(crate) agents: Arc<dyn AgentRepository>,
    pub(crate) runtime_registry: Arc<StandardRuntimeRegistry>,
    /// `spec.force_deploy_builtins`: registered whether or not it changed.
    pub(crate) force: bool,
}

impl BuiltinRegistrar {
    /// Registers the built-ins `workflows` misses, in the background. It asks
    /// for the daemon's open HTTP listener because the worker may need that
    /// port before it takes anything.
    pub(crate) fn start(self, _open: &TcpListener, workflows: Arc<BuiltinWorkflows>) {
        tokio::spawn(async move {
            register_until_taken(
                &workflows,
                FIRST_PAUSE,
                |name| self.register(name),
                || self.archive_superseded(),
            )
            .await;
        });
    }

    /// Registers the built-in `name`, unless the stored one equals its
    /// template.
    async fn register(&self, name: &'static str) -> Result<()> {
        let (_, template) = builtins::BUILTIN_WORKFLOWS
            .iter()
            .find(|(known, _)| *known == name)
            .with_context(|| format!("no built-in workflow is named '{name}'"))?;
        let system = TenantId::system();
        if !self.force {
            let stored = self
                .workflows
                .find_by_name_for_tenant(&system, name)
                .await
                .context("reading the stored workflow")?;
            if let Some(stored) = stored {
                let registry = Some(self.runtime_registry.as_ref());
                match builtins::workflow_matches(&stored, template, registry) {
                    Ok(true) => {
                        info!("Built-in workflow '{name}' already up to date");
                        return Ok(());
                    }
                    Ok(false) => {
                        info!("Built-in workflow '{name}' content drift detected — overwriting")
                    }
                    Err(e) => warn!(
                        "Failed to compare built-in workflow '{name}' against deployed: {e}; \
                         falling back to overwrite"
                    ),
                }
            }
        }
        self.register
            .register_workflow_for_tenant(
                &system,
                template,
                true,
                WorkflowScope::Global,
                &RegistrationConsent::platform(),
            )
            .await?;
        info!("Deployed built-in workflow '{name}'");
        Ok(())
    }

    /// AEGIS ADR-148, A9: each built-in name keeps one active row.
    async fn archive_superseded(&self) {
        let archive = crate::daemon::server::archive_superseded_builtins(
            self.workflows.as_ref(),
            self.agents.as_ref(),
        )
        .await;
        if archive.failed > 0 {
            error!(
                "Built-in archive step: {} archived, {} failed",
                archive.archived, archive.failed
            );
        } else {
            info!(
                "Built-in archive step: {} older row(s) archived",
                archive.archived
            );
        }
    }
}
