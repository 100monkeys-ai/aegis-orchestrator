// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The start event of a model step names the image that runs by its digest
//! (AEGIS ADR-143 M3, M7, clause 3): the built-in `transcribe-audio`, resolved
//! by the stack template's registry as a registration resolves it, handed to
//! the real container step runner. The runner publishes `ContainerRunStarted`
//! before it asks for the image, so the engine here is a socket nobody
//! answers: no container runs and nothing is pulled.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry;
use aegis_orchestrator_core::domain::agent::ImagePullPolicy;
use aegis_orchestrator_core::domain::events::ContainerRunEvent;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepRunner,
};
use aegis_orchestrator_core::domain::runtime_registry::StandardRuntimeRegistry;
use aegis_orchestrator_core::domain::step_output::KeptOutput;
use aegis_orchestrator_core::domain::workflow::StateKind;
use aegis_orchestrator_core::infrastructure::container_step_runner::{
    ContainerStepRunnerConfig, ContainerStepRunnerImpl,
};
use aegis_orchestrator_core::infrastructure::event_bus::{DomainEvent, EventBus};
use aegis_orchestrator_core::infrastructure::image_manager::{
    NodeConfigCredentialResolver, StandardDockerImageManager,
};
use aegis_orchestrator_core::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;

/// The real runner on an engine socket nobody answers.
fn runner(socket: &Path, event_bus: Arc<EventBus>) -> ContainerStepRunnerImpl {
    // The listener is dropped at once: its socket file stays and refuses.
    drop(std::os::unix::net::UnixListener::bind(socket).unwrap());
    let docker = bollard::Docker::connect_with_unix(
        socket.to_str().unwrap(),
        5,
        bollard::API_DEFAULT_VERSION,
    )
    .expect("a client on the engine socket");
    let image_manager = Arc::new(StandardDockerImageManager::new(
        docker.clone(),
        Arc::new(NodeConfigCredentialResolver::new(vec![])),
    ));
    let secrets = Arc::new(SecretsManager::from_store(
        Arc::new(TestSecretStore::new()),
        event_bus.clone(),
    ));
    ContainerStepRunnerImpl::new(
        docker,
        image_manager,
        ContainerStepRunnerConfig {
            network_mode: None,
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        },
        event_bus,
        secrets,
        Arc::new(NfsVolumeRegistry::new()),
        None,
    )
}

#[tokio::test]
async fn a_transcription_steps_start_event_names_the_published_image_by_its_digest() {
    let templates = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../cli/templates");
    let registry_file = templates.join("stack/runtime-registry.yaml");
    let registry = StandardRuntimeRegistry::from_file(registry_file)
        .expect("the stack template's registry loads");
    let yaml = std::fs::read_to_string(templates.join("workflows/transcribe-audio.yaml")).unwrap();
    let mut workflow = WorkflowParser::parse_yaml(&yaml).expect("the template parses");
    workflow
        .resolve_model_images(Some(&registry))
        .expect("the template's model steps resolve in the stack registry");

    let dir = tempfile::tempdir().unwrap();
    let event_bus = Arc::new(EventBus::new(16));
    let runner = runner(&dir.path().join("engine.sock"), event_bus.clone());

    for (state, model) in [
        ("TRANSCRIBE", "model:speech-to-text/whisper-base"),
        (
            "TRANSCRIBE_TURNS",
            "model:speech-to-text/whisper-small-en-tdrz",
        ),
    ] {
        let published = registry
            .resolve_model(model)
            .expect("the registry holds the model")
            .image;
        let (_, digest) = published
            .split_once("@sha256:")
            .expect("the registry names the image by its digest");
        assert_eq!(digest.len(), 64, "{published}");

        let (state_name, step) = workflow
            .spec
            .states
            .iter()
            .find(|(name, _)| name.to_string() == state)
            .unwrap_or_else(|| panic!("transcribe-audio has no state {state}"));
        let StateKind::ContainerRun { image, .. } = &step.kind else {
            panic!("{state} is not a ContainerRun");
        };
        let execution_id = ExecutionId::new();
        let mut events = event_bus.subscribe();
        let answered = runner
            .run_step(ContainerStepConfig {
                name: state.to_string(),
                image: image.clone(),
                image_pull_policy: ImagePullPolicy::Never,
                entrypoint: None,
                command: vec!["transcribe".to_string()],
                stdin: None,
                env: HashMap::new(),
                workdir: None,
                volumes: Vec::new(),
                resources: None,
                registry_credentials: None,
                tenant_id: None,
                execution_id,
                state_name: state_name.clone(),
                read_only_root_filesystem: false,
                run_as_user: None,
                network_mode: None,
                run_endpoint: None,
                workflow_execution_id: None,
                files: Vec::new(),
                restore: Vec::new(),
                collect: Vec::new(),
                output: KeptOutput::both_ends(),
            })
            .await;
        assert!(
            matches!(answered, Err(ContainerStepError::ImagePullFailed { .. })),
            "a step ran on an engine that does not answer: {answered:?}"
        );

        let started = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let DomainEvent::ContainerRun(ContainerRunEvent::ContainerRunStarted {
                    execution_id,
                    state_name,
                    image,
                    ..
                }) = events.recv().await.expect("the event bus is open")
                {
                    return (execution_id, state_name, image);
                }
            }
        })
        .await
        .expect("no ContainerRunStarted was published");
        assert_eq!(started, (execution_id, state.to_string(), published));
    }
}
