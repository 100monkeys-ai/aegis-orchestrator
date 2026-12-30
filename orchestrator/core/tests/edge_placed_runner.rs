// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A step stays with its run's edge host (DEC-117 clause 10; zaru ITEM-907).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::network_layer::RunNetwork;
use aegis_orchestrator_core::domain::repository::WorkflowExecutionRepository;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner, RunEndpoint,
};
use aegis_orchestrator_core::domain::shared_kernel::{ImagePullPolicy, TenantId};
use aegis_orchestrator_core::domain::step_output::KeptOutput;
use aegis_orchestrator_core::domain::workflow::{StateName, WorkflowExecution};
use aegis_orchestrator_core::infrastructure::edge::placed_runs::{EdgeRunsHere, PlacedRunner};
use aegis_orchestrator_core::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use uuid::Uuid;

const MANIFEST: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: ci
  version: "1.0.0"
spec:
  initial_state: CHECK
  states:
    CHECK:
      kind: ContainerRun
      name: check
      image: "docker.io/library/alpine:3.20"
      command: ["true"]
      transitions: []
"#;

/// This server's own engine, which only counts what it is asked to run.
#[derive(Default)]
struct Hosted(AtomicUsize);

#[async_trait::async_trait]
impl ContainerStepRunner for Hosted {
    async fn run_step(
        &self,
        _: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(ContainerStepError::DockerError("asked here".to_string()))
    }
}

/// A step of `run`, on the run's step network.
fn step(run: Uuid, tenant_id: Option<TenantId>) -> ContainerStepConfig {
    ContainerStepConfig {
        name: "check".to_string(),
        image: "docker.io/library/alpine:3.20".to_string(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        entrypoint: None,
        command: vec!["true".to_string()],
        stdin: None,
        env: HashMap::new(),
        workdir: None,
        volumes: Vec::new(),
        resources: None,
        registry_credentials: None,
        tenant_id,
        execution_id: ExecutionId(run),
        state_name: StateName::new("CHECK").unwrap(),
        read_only_root_filesystem: false,
        run_as_user: None,
        network_mode: None,
        run_endpoint: Some(RunEndpoint {
            network: RunNetwork::name_for(run),
            address: "10.90.0.3".parse().unwrap(),
            nal_address: "10.90.0.2".parse().unwrap(),
        }),
        workflow_execution_id: None,
        files: Vec::new(),
        restore: Vec::new(),
        collect: Vec::new(),
        output: KeptOutput::of_a_run_step(HashMap::new()),
    }
}

/// A step of a run whose record names an edge host is refused by a server
/// that does not hold the run, whether or not the step names its tenant. A
/// step of any other run is run by the server's own engine.
#[tokio::test]
async fn a_step_of_an_edge_run_is_refused_where_the_run_is_not_held() {
    let tenant = TenantId::consumer();
    let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
    let workflow = WorkflowParser::parse_yaml(MANIFEST).expect("the manifest parses");
    let mut recorded = Vec::new();
    for edge_id in [Some(Uuid::new_v4()), None] {
        let mut run = WorkflowExecution::new(
            &workflow,
            ExecutionId::new(),
            serde_json::json!({}),
            "zaru-pro".to_string(),
        );
        run.edge_id = edge_id;
        executions.save_for_tenant(&tenant, &run).await.unwrap();
        recorded.push(run.id.0);
    }
    let hosted = Arc::new(Hosted::default());
    let runner = PlacedRunner::new(hosted.clone(), executions, EdgeRunsHere::default());
    for named in [Some(tenant.clone()), None] {
        let refused = runner.run_step(step(recorded[0], named)).await;
        let refused = refused.err().expect("a refusal").to_string();
        assert!(refused.contains("not run hosted instead"), "{refused}");
    }
    assert_eq!(hosted.0.load(Ordering::SeqCst), 0);
    let mut alone = step(recorded[0], None);
    alone.run_endpoint = None;
    for config in [step(recorded[1], Some(tenant)), alone] {
        let asked = runner.run_step(config).await.err().expect("the engine's");
        assert!(asked.to_string().contains("asked here"), "{asked}");
    }
    assert_eq!(hosted.0.load(Ordering::SeqCst), 2);
}
