// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The services of a run on an edge host (ADR-117, Update of 2026-12-30 on
//! services; DEC-117 clause 15; zaru ITEM-907).
//!
//! A service is a container of its run, ordered from the run's host as a
//! step's is and stopped by the same order. Nobody waits for its end, so what
//! the host says of it is kept until the service is removed.

use super::{told, EdgeRuns, Run, Unfinished};
use crate::application::state_services::{LeftService, ServiceContainers};
use crate::domain::edge_run::{service_refusal, ContainerEnd, ContainerOrder, OrderedOutput};
use crate::domain::network_layer::RunNetwork;
use crate::domain::runtime::RunEndpoint;
use crate::domain::step_room::Room;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{ContainerService, StateName};
use crate::domain::workspace_secrets::{scrub_lines, SecretRef, SecretValues};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

/// How long a host has to remove a service's container once it was told to.
const GONE_WITHIN: Duration = Duration::from_secs(15);
/// What a host keeps of the end of each of a service's two streams.
const KEPT: u64 = 16 * 1024;
/// How much of that is told of a service that ended early: this many lines of
/// each stream, and no more bytes.
const TOLD_LINES: usize = 5;
const TOLD_BYTES: usize = 800;

/// A service of a run, as its host tells of it.
pub(super) struct Service {
    /// How it ended; `None` while it runs.
    ended: watch::Sender<Option<String>>,
}

impl Service {
    fn new() -> Self {
        Self {
            ended: watch::Sender::new(None),
        }
    }

    /// It ended, as `how` says. What was said first stays.
    pub(super) fn end(&self, how: String) {
        self.ended.send_if_modified(|ended| {
            let first = ended.is_none();
            if first {
                *ended = Some(how);
            }
            first
        });
    }
}

/// How the service on the edge host `edge` ended, for its state's failure,
/// without the `secrets` of its run: a step may have given it one. They are
/// taken out before a text is cut, so that no half of one is left.
pub(super) fn how_it_ended(
    edge: impl std::fmt::Display,
    end: &ContainerEnd,
    secrets: &HashMap<SecretRef, String>,
) -> String {
    if let Some(why) = &end.error {
        return format!("on edge host {edge}: {}", told(&scrub_lines(why, secrets)));
    }
    let last: Vec<String> = [&end.stdout, &end.stderr]
        .into_iter()
        .map(|text| last_of(&scrub_lines(text, secrets)))
        .filter(|text| !text.is_empty())
        .collect();
    let code = end.exit_code;
    if last.is_empty() {
        format!("exited with code {code}")
    } else {
        let last = last.join("\n");
        format!("exited with code {code}; its last output: {last}")
    }
}

/// The last lines of `text`.
fn last_of(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    let last = lines[lines.len().saturating_sub(TOLD_LINES)..].join("\n");
    let from = last.ceil_char_boundary(last.len().saturating_sub(TOLD_BYTES));
    last[from..].to_string()
}

/// The order for `service` of `run` at `endpoint`, or what of it an edge host
/// may not run.
fn order_for(
    run: Uuid,
    step: Uuid,
    service: &ContainerService,
    endpoint: &RunEndpoint,
) -> Result<ContainerOrder, String> {
    if let Some(why) = service_refusal(service) {
        return Err(why);
    }
    let network = RunNetwork::service_of(&endpoint.network, run);
    let network = network.ok_or("the service is on no service network of its run")?;
    // What it names, or what one that names no size is limited to here too.
    let size = Room::of(service.resources.as_ref());
    let order = ContainerOrder {
        run,
        step,
        service: Some(network),
        image: service.image.clone(),
        entrypoint: None,
        command: service.command.clone(),
        env: service.env.clone().into_iter().collect(),
        workdir: None,
        volume: None,
        tree: None,
        shared: Vec::new(),
        files: Vec::new(),
        stdin: None,
        run_as_user: None,
        read_only_root_filesystem: false,
        cpu_millis: Some(u32::try_from(size.cpu_millis).unwrap_or(u32::MAX)),
        memory_bytes: Some(size.memory_bytes),
        // It runs as long as its state.
        timeout_secs: None,
        address: endpoint.address,
        nal_address: endpoint.nal_address,
        output: OrderedOutput {
            first: 0,
            last: KEPT,
            secrets: BTreeMap::new(),
        },
    };
    match order.refusal() {
        Some(why) => Err(why),
        None => Ok(order),
    }
}

impl EdgeRuns {
    /// The service `id`, its run and what is known of its end.
    fn service(&self, id: &str) -> Option<(Arc<Run>, Uuid, watch::Receiver<Option<String>>)> {
        let id = Uuid::try_parse(id).ok()?;
        let runs: Vec<Arc<Run>> = self.runs.lock().values().cloned().collect();
        runs.into_iter().find_map(|run| {
            let ended = run.state.lock().services.get(&id)?.ended.subscribe();
            Some((run, id, ended))
        })
    }
}

#[async_trait]
impl ServiceContainers for EdgeRuns {
    /// Answers once the host took the service. That its image could not be
    /// pulled, or that it did not start, is told as its end. A service whose
    /// env names a secret is refused, so its values go to no host.
    async fn start_service(
        &self,
        execution_id: Uuid,
        _tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        endpoint: &RunEndpoint,
        _secrets: &SecretValues,
    ) -> Result<String, String> {
        let run = self.run(execution_id);
        let run = run.ok_or_else(|| format!("run {execution_id} has no edge host here"))?;
        let step = Uuid::new_v4();
        let order = order_for(run.id, step, service, endpoint)?;
        let edge = run.edge.node_id;
        {
            let mut state = run.state.lock();
            if state.over {
                return Err(format!("the run on edge host {edge} is over"));
            }
            // Known before the host is asked: its end may come before the
            // host's word that it took it.
            state.services.insert(step, Service::new());
        }
        // The host may have taken an order whose answer was lost.
        let mut unfinished = Unfinished(Some((run.clone(), step)));
        if let Err(why) = run.orders.run(&run.edge, &order).await {
            run.state.lock().services.remove(&step);
            return Err(format!("on edge host {edge}: {}", told(&why)));
        }
        unfinished.0 = None;
        info!(run = %run.id, %edge, state = %state, service = %service.name, "an edge host took a state's service");
        Ok(step.to_string())
    }

    async fn exited(&self, id: &str, _secrets: &SecretValues) -> Option<String> {
        match self.service(id) {
            Some((_, _, ended)) => {
                let told = ended.borrow().clone();
                told
            }
            None => Some("its run ended".to_string()),
        }
    }

    /// Answers once the host says that the container is gone: the next
    /// service may be given its network and its address.
    async fn remove_service(&self, id: &str) {
        let Some((run, step, mut ended)) = self.service(id) else {
            return;
        };
        let runs_on = ended.borrow().is_none();
        if runs_on {
            run.stop(step).await;
            let gone = tokio::time::timeout(GONE_WITHIN, ended.wait_for(Option::is_some));
            let is_gone = matches!(gone.await, Ok(Ok(_)));
            if !is_gone {
                warn!(run = %run.id, edge = %run.edge.node_id, service = %step, "an edge host did not say that a stopped service is gone; it is removed with its run at the latest");
            }
        }
        run.state.lock().services.remove(&step);
    }
}

/// A state's services where its run is: on the edge host the run is placed
/// on, else on this server's own engine.
pub struct ServicesByRun {
    hosted: Arc<dyn ServiceContainers>,
    /// Set once this member holds runs on edge hosts.
    edges: OnceLock<Arc<EdgeRuns>>,
}

impl ServicesByRun {
    pub fn new(hosted: Arc<dyn ServiceContainers>) -> Self {
        Self {
            hosted,
            edges: OnceLock::new(),
        }
    }

    /// The runs on edge hosts that this member holds. A second call is
    /// ignored.
    pub fn set_edges(&self, edges: Arc<EdgeRuns>) {
        let _ = self.edges.set(edges);
    }

    /// Who started the service `id`: an edge host's has a UUID, and an
    /// engine's own ids are none.
    fn starter_of(&self, id: &str) -> &dyn ServiceContainers {
        match self.edges.get() {
            Some(edges) if Uuid::try_parse(id).is_ok() => edges.as_ref(),
            _ => self.hosted.as_ref(),
        }
    }
}

#[async_trait]
impl ServiceContainers for ServicesByRun {
    async fn start_service(
        &self,
        execution_id: Uuid,
        tenant_id: &TenantId,
        state: &StateName,
        service: &ContainerService,
        endpoint: &RunEndpoint,
        secrets: &SecretValues,
    ) -> Result<String, String> {
        let on: &dyn ServiceContainers = match self.edges.get() {
            Some(edges) if edges.run(execution_id).is_some() => edges.as_ref(),
            _ => self.hosted.as_ref(),
        };
        on.start_service(execution_id, tenant_id, state, service, endpoint, secrets)
            .await
    }

    async fn exited(&self, id: &str, secrets: &SecretValues) -> Option<String> {
        self.starter_of(id).exited(id, secrets).await
    }

    async fn remove_service(&self, id: &str) {
        self.starter_of(id).remove_service(id).await
    }

    /// Those on this server's own engine: an edge host's daemon removes what
    /// is left there.
    async fn left_services(&self) -> Result<Vec<LeftService>, String> {
        self.hosted.left_services().await
    }
}
