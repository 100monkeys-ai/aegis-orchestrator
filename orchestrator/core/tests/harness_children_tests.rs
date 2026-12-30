// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Harness children (AEGIS ADR-172 D1, D2; zaru ITEM-915) on a single node
//! with no Carbon and no database configured: a child is spawned from a
//! profile, run by the container step runner on a run network of its own, and
//! recorded to its end; a model API's key is added at the network layer or
//! the profile is refused; and a child found after a restart is taken up
//! again or failed with the reason. The step runner and the run networks are
//! stand-ins that record what they were asked for.

use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::application::harness_service::{
    HarnessError, HarnessProposedRuns, HarnessRoots, HarnessSecretReaders, HarnessService,
    HarnessServiceDeps, RecordedHarnessRoots, SpawnHarness,
};
use aegis_orchestrator_core::application::nfs_gateway::NfsVolumeRegistry;
use aegis_orchestrator_core::application::run_container_step::StepNetworks;
use aegis_orchestrator_core::application::volume_manager::StandardVolumeService;
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::harness::{
    HarnessConfig, HarnessExecution, HarnessExecutionId, HarnessParent, HarnessProfiles,
    HarnessRepository, HarnessState, UsageReader, UsageSource, HARNESS_KIND,
};
use aegis_orchestrator_core::domain::iam::{IdentityKind, UserIdentity, ZaruTier};
use aegis_orchestrator_core::domain::network_policy::NetworkPolicy;
use aegis_orchestrator_core::domain::proposed_run::ProposedRuns;
use aegis_orchestrator_core::domain::runtime::{
    ContainerStepConfig, ContainerStepError, ContainerStepResult, ContainerStepRunner, RunEndpoint,
    RUN_TRUST_FILE,
};
use aegis_orchestrator_core::domain::runtime_registry::StandardRuntimeRegistry;
use aegis_orchestrator_core::domain::shared_kernel::TenantId;
use aegis_orchestrator_core::domain::workflow::StateName;
use aegis_orchestrator_core::domain::workspace_secrets::{
    SecretReaders, TeamRoles, MEMBER_RUN_READS_NO_TEAM_SECRET,
};
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::postgres_harness::InMemoryHarnessRepository;
use aegis_orchestrator_core::infrastructure::repositories::{
    InMemoryExecutionRepository, InMemoryVolumeRepository, InMemoryWorkflowExecutionRepository,
};
use aegis_orchestrator_core::infrastructure::storage::LocalHostStorageProvider;
use parking_lot::Mutex;

const NODE: &str = "node-1";
const PERSON: &str = "7d0c2f1e-person";

/// A keyless profile an operator adds.
const ECHO: &str = r#"
profiles:
  - name: echo
    image: "registry.test/echo:1"
    command: ["echo-harness", "--file", "{task}"]
    task: { via: file, path: /run/aegis/task.md }
    usage: claude_json
    network:
      egress:
        - host: docs.example.com
          ports: [443]
          protocol: tls
"#;

const RUNTIMES: &str = r#"
apiVersion: aegis.ai/v1
kind: RuntimeRegistry
metadata:
  name: test
spec:
  registry_url: docker.io
  runtimes:
    javascript:
      "20":
        image: "registry.test/node:20"
"#;

/// A step runner that answers `exit_code` with `stdout`, and holds `held` as
/// the container of a step an earlier process started.
struct Runner {
    exit_code: i32,
    stdout: String,
    held: Option<String>,
    ran: Mutex<Vec<ContainerStepConfig>>,
    resumed: Mutex<Vec<(String, ContainerStepConfig)>>,
    removed: Mutex<Vec<String>>,
}

impl Runner {
    fn new(exit_code: i32, stdout: &str, held: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            exit_code,
            stdout: stdout.to_string(),
            held: held.map(str::to_string),
            ran: Mutex::default(),
            resumed: Mutex::default(),
            removed: Mutex::default(),
        })
    }

    fn result(&self) -> ContainerStepResult {
        ContainerStepResult {
            exit_code: self.exit_code,
            stdout: self.stdout.clone(),
            stderr: String::new(),
            duration_ms: 1500,
            collected: Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl ContainerStepRunner for Runner {
    async fn run_step(
        &self,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.ran.lock().push(config);
        Ok(self.result())
    }

    async fn find_step(&self, _: ExecutionId) -> Option<String> {
        self.held.clone()
    }

    async fn resume_step(
        &self,
        container: &str,
        config: ContainerStepConfig,
    ) -> Result<ContainerStepResult, ContainerStepError> {
        self.resumed.lock().push((container.to_string(), config));
        Ok(self.result())
    }

    async fn remove_step(&self, container: &str) {
        self.removed.lock().push(container.to_string());
    }
}

/// Run networks that place every container at one address, or refuse.
#[derive(Default)]
struct Networks {
    refuses: Option<&'static str>,
    run_ca: Option<&'static str>,
    placed: Mutex<Vec<(uuid::Uuid, NetworkPolicy)>>,
    adopted: Mutex<Vec<(uuid::Uuid, RunEndpoint)>>,
    ended: Mutex<Vec<uuid::Uuid>>,
}

fn endpoint() -> RunEndpoint {
    RunEndpoint {
        network: "aegis-run-test".to_string(),
        address: "10.89.0.3".parse().unwrap(),
        nal_address: "10.89.0.2".parse().unwrap(),
    }
}

#[async_trait::async_trait]
impl StepNetworks for Networks {
    async fn place_step(
        &self,
        run: uuid::Uuid,
        _: &TenantId,
        _: &StateName,
        declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        self.placed.lock().push((run, declared.clone()));
        match self.refuses {
            Some(why) => Err(why.to_string()),
            None => Ok(endpoint()),
        }
    }

    async fn release_step(&self, _: uuid::Uuid, _: &RunEndpoint) {}

    async fn run_ca(&self, _: uuid::Uuid, _: &RunEndpoint) -> Option<String> {
        self.run_ca.map(str::to_string)
    }

    async fn adopt_step(
        &self,
        run: uuid::Uuid,
        _: &TenantId,
        _: &StateName,
        _: &NetworkPolicy,
        endpoint: &RunEndpoint,
    ) -> Result<(), String> {
        if let Some(why) = self.refuses {
            return Err(why.to_string());
        }
        self.adopted.lock().push((run, endpoint.clone()));
        Ok(())
    }

    async fn end_run(&self, run: uuid::Uuid) {
        self.ended.lock().push(run);
    }
}

struct Node {
    service: HarnessService,
    harnesses: Arc<InMemoryHarnessRepository>,
    registry: NfsVolumeRegistry,
    _storage: tempfile::TempDir,
}

/// A node whose operator adds `profiles`; its children live in `harnesses`.
fn node(
    profiles: &str,
    runner: Arc<Runner>,
    networks: Option<Arc<Networks>>,
    harnesses: Arc<InMemoryHarnessRepository>,
) -> Node {
    let storage = tempfile::tempdir().unwrap();
    let config: HarnessConfig = serde_yaml::from_str(profiles).unwrap();
    let registry = NfsVolumeRegistry::new();
    let volumes = StandardVolumeService::new(
        Arc::new(InMemoryVolumeRepository::new()),
        Arc::new(LocalHostStorageProvider::new(storage.path()).unwrap()),
        Arc::new(EventBus::with_default_capacity()),
        "http://localhost:8888".to_string(),
        "local_host",
    )
    .unwrap();
    let service = HarnessService::new(HarnessServiceDeps {
        harnesses: harnesses.clone(),
        roots: Arc::new(RecordedHarnessRoots {
            harnesses: harnesses.clone(),
            executions: Arc::new(InMemoryExecutionRepository::new()),
            workflow_executions: Arc::new(InMemoryWorkflowExecutionRepository::new()),
            tenant_contexts: None,
        }),
        profiles: HarnessProfiles::with_operator(Some(&config)).unwrap(),
        runtimes: Arc::new(StandardRuntimeRegistry::from_yaml_str(RUNTIMES).unwrap()),
        runner,
        networks: networks.map(|n| n as Arc<dyn StepNetworks>),
        volumes: Arc::new(volumes),
        volume_registry: registry.clone(),
        node_id: NODE.to_string(),
    });
    Node {
        service,
        harnesses,
        registry,
        _storage: storage,
    }
}

fn tenant() -> TenantId {
    TenantId::new("t-acme").unwrap()
}

fn person() -> UserIdentity {
    UserIdentity {
        sub: PERSON.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: IdentityKind::ConsumerUser {
            zaru_tier: ZaruTier::Pro,
            tenant_id: tenant(),
        },
    }
}

fn spawn_of(profile: &str) -> SpawnHarness {
    SpawnHarness {
        tenant_id: tenant(),
        parent: HarnessParent::Person {
            sub: PERSON.to_string(),
        },
        starter: Some(person()),
        profile: profile.to_string(),
        task: "Fix the failing test".to_string(),
    }
}

/// The child's record once it has ended.
async fn ended(harnesses: &InMemoryHarnessRepository, id: HarnessExecutionId) -> HarnessExecution {
    for _ in 0..200 {
        let harness = harnesses.find(&tenant(), id).await.unwrap().unwrap();
        if harness.state != HarnessState::Running {
            return harness;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("harness child {id} did not end");
}

fn sentence(refusal: Result<HarnessExecution, HarnessError>) -> String {
    match refusal {
        Err(HarnessError::Refused(why)) => why,
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_harness_child_runs_from_its_profile_to_its_recorded_end_without_carbon() {
    let runner = Runner::new(
        0,
        r#"{"type":"result","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":85,"output_tokens":7}}"#,
        None,
    );
    let networks = Arc::new(Networks::default());
    let node = node(
        ECHO,
        runner.clone(),
        Some(networks.clone()),
        Arc::new(InMemoryHarnessRepository::new()),
    );

    let spawned = node.service.spawn(spawn_of("echo")).await.unwrap();
    assert_eq!(spawned.kind(), HARNESS_KIND);
    assert_eq!(spawned.state, HarnessState::Running);
    assert_eq!(spawned.root_person.as_deref(), Some(PERSON));
    assert_eq!(spawned.security_context_name, "zaru-pro");
    assert_eq!(spawned.image, "registry.test/echo:1");
    assert_eq!(spawned.node_id, NODE);

    let harness = ended(&node.harnesses, spawned.id).await;
    assert_eq!(harness.state, HarnessState::Succeeded);
    assert_eq!(harness.exit_code, Some(0));
    assert_eq!(harness.error, None);
    assert!(harness.ended_at.is_some());
    assert_eq!(harness.usage.wall_ms, Some(1500));
    let tokens = harness.usage.tokens.unwrap();
    assert_eq!(
        (tokens.input, tokens.cached_input, tokens.output),
        (100, 85, 7)
    );
    assert_eq!(tokens.reported_by, UsageSource::Harness);

    // One container, given the task as its profile says, on the child's own
    // run network with its working volume and nothing else.
    let ran = runner.ran.lock().clone();
    assert_eq!(ran.len(), 1);
    let config = &ran[0];
    assert_eq!(
        config.command,
        ["echo-harness", "--file", "/run/aegis/task.md"]
    );
    assert_eq!(config.files.len(), 1);
    assert_eq!(config.files[0].path, "/run/aegis/task.md");
    assert_eq!(config.files[0].content, b"Fix the failing test");
    assert!(config.stdin.is_none());
    assert_eq!(config.execution_id.0, spawned.id.0);
    assert_eq!(config.run_endpoint, Some(endpoint()));
    assert_eq!(config.run_as_user.as_deref(), Some("1000:1000"));
    assert_eq!(config.volumes.len(), 1);
    assert_eq!(
        config.volumes[0].name,
        spawned.working_volume_id.0.to_string()
    );
    assert_eq!(config.volumes[0].mount_path, "/workspace");

    let placed = networks.placed.lock().clone();
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].0, spawned.id.0);
    assert_eq!(placed[0].1, spawned.profile.network_policy().unwrap());
    assert_eq!(*networks.ended.lock(), vec![spawned.id.0]);
    // Its volume is no longer registered, and its late storage events are
    // still its own.
    let id = ExecutionId(spawned.id.0);
    assert!(!node.registry.holds(spawned.working_volume_id, id));
    assert!(node.registry.is_harness(id));
}

#[tokio::test]
async fn a_harness_that_exits_otherwise_than_0_failed() {
    let node = node(
        ECHO,
        Runner::new(3, "", None),
        Some(Arc::new(Networks::default())),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let spawned = node.service.spawn(spawn_of("echo")).await.unwrap();
    let harness = ended(&node.harnesses, spawned.id).await;
    assert_eq!(harness.state, HarnessState::Failed);
    assert_eq!(harness.exit_code, Some(3));
    assert_eq!(
        harness.error.as_deref(),
        Some("the harness exited with code 3")
    );
    assert_eq!(harness.usage.tokens, None);
}

#[test]
fn claude_code_grok_and_codex_ship_as_profiles_and_an_operator_adds_or_replaces_one() {
    let built_in = HarnessProfiles::built_in();
    assert_eq!(built_in.names(), ["claude-code", "codex", "grok"]);
    for name in built_in.names() {
        built_in.get(name).unwrap().validate().unwrap();
    }

    let config: HarnessConfig = serde_yaml::from_str(ECHO).unwrap();
    let with_echo = HarnessProfiles::with_operator(Some(&config)).unwrap();
    assert_eq!(with_echo.names(), ["claude-code", "codex", "echo", "grok"]);

    let mut replaced = config.clone();
    replaced.profiles[0].name = "codex".to_string();
    let replaced = HarnessProfiles::with_operator(Some(&replaced)).unwrap();
    assert_eq!(
        replaced.get("codex").unwrap().image.as_deref(),
        Some("registry.test/echo:1")
    );

    let mut twice = config.clone();
    twice.profiles.push(config.profiles[0].clone());
    let refused = HarnessProfiles::with_operator(Some(&twice)).unwrap_err();
    assert!(refused.contains("echo is given twice"), "{refused}");

    let unknown = with_echo.get("aider").unwrap_err();
    assert!(
        unknown.contains("claude-code, codex, echo, grok"),
        "{unknown}"
    );
}

#[test]
fn a_profile_no_spawn_could_use_is_refused_when_it_is_read() {
    let refusal = |change: fn(&mut HarnessConfig)| {
        let mut config: HarnessConfig = serde_yaml::from_str(ECHO).unwrap();
        change(&mut config);
        config.validate().unwrap_err().to_string()
    };
    let no_image = refusal(|c| c.profiles[0].image = None);
    assert!(
        no_image.contains("exactly one of image and runtime"),
        "{no_image}"
    );
    let no_task = refusal(|c| {
        c.profiles[0].command.pop();
    });
    assert!(no_task.contains("{task}"), "{no_task}");
    let key_in_env = refusal(|c| {
        c.profiles[0].env.insert(
            "API_KEY".to_string(),
            "((secret.model#api_key))".to_string(),
        );
    });
    assert!(key_in_env.contains("API_KEY"), "{key_in_env}");
    let unknown_api = refusal(|c| {
        c.profiles[0].model_apis = serde_yaml::from_str("[{api: other}]").unwrap();
    });
    assert!(
        unknown_api.contains("other") && unknown_api.contains("anthropic, openai, xai"),
        "{unknown_api}"
    );
    // What was written where a path belongs may be a key: it is not repeated.
    let literal_key = refusal(|c| {
        c.model_keys
            .insert("anthropic".to_string(), "sk-ant-literal".to_string());
    });
    assert!(
        literal_key.contains("api.anthropic.com") && !literal_key.contains("sk-ant-literal"),
        "{literal_key}"
    );
    assert!(serde_yaml::from_str::<HarnessConfig>("profile: []").is_err());
}

#[tokio::test]
async fn a_profile_whose_key_is_kept_nowhere_is_refused_naming_the_host_and_runs_nothing() {
    let runner = Runner::new(0, "", None);
    let networks = Arc::new(Networks::default());
    let node = node(
        ECHO,
        runner.clone(),
        Some(networks.clone()),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    for (profile, host) in [
        ("claude-code", "api.anthropic.com"),
        ("codex", "api.openai.com"),
        ("grok", "api.x.ai"),
    ] {
        let refused = sentence(node.service.spawn(spawn_of(profile)).await);
        assert!(refused.contains(host), "{refused}");
    }
    assert!(runner.ran.lock().is_empty());
    assert!(networks.placed.lock().is_empty());
    assert!(node.harnesses.running_on(NODE).await.unwrap().is_empty());
}

/// The operator says only where each key is kept.
const KEYS: &str = "model_keys: {anthropic: \"models/anthropic#key\"}\n";

#[tokio::test]
async fn claude_code_runs_with_its_key_added_at_the_network_layer_and_none_in_its_container() {
    let runner = Runner::new(0, "", None);
    let networks = Arc::new(Networks {
        run_ca: Some("RUN-CA"),
        ..Default::default()
    });
    let node = node(
        KEYS,
        runner.clone(),
        Some(networks.clone()),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let spawned = node.service.spawn(spawn_of("claude-code")).await.unwrap();
    ended(&node.harnesses, spawned.id).await;

    let placed = networks.placed.lock().clone();
    let rule = placed[0].1.terminate_rule().unwrap();
    assert!(rule.to_string().starts_with("api.anthropic.com"), "{rule}");
    let inject = rule.inject.as_ref().unwrap();
    assert_eq!(inject.header, "x-api-key");
    assert_eq!(inject.secret, "((secret.models/anthropic#key))");

    let ran = runner.ran.lock();
    let config = &ran[0];
    assert_eq!(config.image, "registry.test/node:20");
    assert_eq!(
        config.stdin.as_ref().unwrap().expose(),
        b"Fix the failing test"
    );
    assert_eq!(config.files.len(), 1);
    assert_eq!(config.files[0].path, RUN_TRUST_FILE);
    assert_eq!(config.files[0].content, b"RUN-CA");
    let given = format!("{:?} {:?}", config.env, config.command);
    assert!(
        !given.contains("models/anthropic") && !given.contains("secret"),
        "{given}"
    );
}

#[tokio::test]
async fn a_child_with_a_key_is_refused_where_its_run_has_no_ca() {
    let runner = Runner::new(0, "", None);
    let node = node(
        KEYS,
        runner.clone(),
        Some(Arc::new(Networks::default())),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let refused = sentence(node.service.spawn(spawn_of("claude-code")).await);
    assert!(refused.contains("api.anthropic.com"), "{refused}");
    assert!(runner.ran.lock().is_empty());
}

/// Every workflow run is proposed and owned by no person; `admins` manage
/// every team.
struct Records {
    admins: Vec<&'static str>,
}

const PROPOSED: &str = "proposed";
const UNOWNED: &str = "unowned";

#[async_trait::async_trait]
impl ProposedRuns for Records {
    async fn vault_refusal(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        Ok(Some(PROPOSED))
    }
}

#[async_trait::async_trait]
impl SecretReaders for Records {
    async fn read_refusal(
        &self,
        _: &TenantId,
        _: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>> {
        Ok(Some(UNOWNED))
    }
}

#[async_trait::async_trait]
impl TeamRoles for Records {
    async fn is_owner_or_admin(&self, _: &TenantId, sub: &str) -> anyhow::Result<bool> {
        Ok(self.admins.contains(&sub))
    }
}

#[tokio::test]
async fn a_childs_key_is_read_as_the_run_or_the_person_at_its_root_may_read_it() {
    let harnesses = Arc::new(InMemoryHarnessRepository::new());
    let node = node(
        ECHO,
        Runner::new(0, "", None),
        Some(Arc::new(Networks::default())),
        harnesses.clone(),
    );
    let of_person = node.service.spawn(spawn_of("echo")).await.unwrap();
    let of_run = HarnessExecution {
        id: HarnessExecutionId::new(),
        root_run: Some(uuid::Uuid::new_v4()),
        ..of_person.clone()
    };
    harnesses.insert(&of_run).await.unwrap();

    let records = |admins: Vec<&'static str>| Arc::new(Records { admins });
    let proposed = HarnessProposedRuns {
        harnesses: harnesses.clone(),
        runs: records(vec![]),
    };
    let vault = |id: uuid::Uuid| {
        let proposed = &proposed;
        async move { proposed.vault_refusal(&tenant(), id).await.unwrap() }
    };
    assert_eq!(vault(of_person.id.0).await, None);
    assert_eq!(vault(of_run.id.0).await, Some(PROPOSED));
    assert_eq!(vault(uuid::Uuid::new_v4()).await, Some(PROPOSED));

    for (admins, of_persons) in [
        (vec![PERSON], None),
        (vec![], Some(MEMBER_RUN_READS_NO_TEAM_SECRET)),
    ] {
        let readers = HarnessSecretReaders {
            harnesses: harnesses.clone(),
            runs: records(vec![]),
            roles: records(admins),
        };
        let read = |id: uuid::Uuid| {
            let readers = &readers;
            async move { readers.read_refusal(&tenant(), id).await.unwrap() }
        };
        assert_eq!(read(of_person.id.0).await, of_persons);
        assert_eq!(read(of_run.id.0).await, Some(UNOWNED));
        assert_eq!(read(uuid::Uuid::new_v4()).await, Some(UNOWNED));
    }
}

#[tokio::test]
async fn a_node_with_no_network_layer_runs_no_harness_child() {
    let runner = Runner::new(0, "", None);
    let node = node(
        ECHO,
        runner.clone(),
        None,
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let refused = sentence(node.service.spawn(spawn_of("echo")).await);
    assert!(refused.contains("spec.network_layer"), "{refused}");
    assert!(runner.ran.lock().is_empty());
}

#[tokio::test]
async fn a_child_its_context_gives_no_network_is_refused_in_the_networks_words() {
    let runner = Runner::new(0, "", None);
    let networks = Arc::new(Networks {
        refuses: Some("context zaru-pro does not admit docs.example.com"),
        ..Default::default()
    });
    let node = node(
        ECHO,
        runner.clone(),
        Some(networks),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let refused = sentence(node.service.spawn(spawn_of("echo")).await);
    assert_eq!(refused, "context zaru-pro does not admit docs.example.com");
    assert!(runner.ran.lock().is_empty());
    assert!(node.harnesses.running_on(NODE).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_harness_childs_child_has_its_root_person_and_context_and_an_ended_one_starts_none() {
    let harnesses = Arc::new(InMemoryHarnessRepository::new());
    let node = node(
        ECHO,
        Runner::new(0, "", None),
        Some(Arc::new(Networks::default())),
        harnesses.clone(),
    );
    let first = node.service.spawn(spawn_of("echo")).await.unwrap();
    ended(&harnesses, first.id).await;
    let of = |id| SpawnHarness {
        parent: HarnessParent::Harness { id },
        starter: None,
        ..spawn_of("echo")
    };
    let over = sentence(node.service.spawn(of(first.id)).await);
    assert!(over.contains("has ended"), "{over}");

    // A parent still running.
    let parent = HarnessExecution {
        id: HarnessExecutionId::new(),
        ..first
    };
    harnesses.insert(&parent).await.unwrap();
    let child = node.service.spawn(of(parent.id)).await.unwrap();
    assert_eq!(child.parent, HarnessParent::Harness { id: parent.id });
    assert_eq!(child.root_person.as_deref(), Some(PERSON));
    assert_eq!(child.security_context_name, "zaru-pro");

    let foreign = SpawnHarness {
        tenant_id: TenantId::new("t-other").unwrap(),
        ..of(parent.id)
    };
    let refused = sentence(node.service.spawn(foreign).await);
    assert!(refused.contains("not one of this tenant's"), "{refused}");
}

#[tokio::test]
async fn a_person_is_a_parent_only_when_they_asked_for_the_spawn() {
    let node = node(
        ECHO,
        Runner::new(0, "", None),
        Some(Arc::new(Networks::default())),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    for starter in [
        None,
        Some(UserIdentity {
            sub: "someone-else".to_string(),
            ..person()
        }),
        Some(UserIdentity::internal_service("webhook")),
    ] {
        let refused = sentence(
            node.service
                .spawn(SpawnHarness {
                    starter,
                    ..spawn_of("echo")
                })
                .await,
        );
        assert!(
            refused.contains("is not who asked for this spawn"),
            "{refused}"
        );
    }
}

/// An execution a machine started outside a workflow run is no parent; one a
/// person started is.
#[tokio::test]
async fn an_execution_a_machine_started_outside_a_run_starts_no_harness_child() {
    use aegis_orchestrator_core::domain::agent::AgentId;
    use aegis_orchestrator_core::domain::execution::{Execution, ExecutionInput};
    use aegis_orchestrator_core::domain::repository::ExecutionRepository;
    use aegis_orchestrator_core::domain::workload_identity_exchange::{
        MachineTokenBinding, WorkloadInitiator,
    };
    let executions = Arc::new(InMemoryExecutionRepository::new());
    let roots = RecordedHarnessRoots {
        harnesses: Arc::new(InMemoryHarnessRepository::new()),
        executions: executions.clone(),
        workflow_executions: Arc::new(InMemoryWorkflowExecutionRepository::new()),
        tenant_contexts: None,
    };
    let workload = WorkloadInitiator {
        binding: MachineTokenBinding {
            id: uuid::Uuid::new_v4(),
            revision: 1,
        },
        issuer: uuid::Uuid::new_v4(),
        src: serde_json::json!({}),
    };
    let machine = workload.identity(&workload.subject(&tenant()), &tenant());
    for (starter, recorded, admitted) in [
        (person(), None, true),
        (machine.clone(), Some(workload), false),
        (machine, None, false),
    ] {
        let mut execution = Execution::new(
            AgentId::new(),
            ExecutionInput {
                intent: None,
                input: serde_json::json!({}),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            1,
            "zaru-pro".to_string(),
        );
        execution.tenant_id = tenant();
        execution.initiating_user_sub = Some(starter.sub);
        execution.initiating_user_kind = Some(starter.identity_kind);
        execution.workload_initiator = recorded;
        executions
            .save_for_tenant(&tenant(), &execution)
            .await
            .unwrap();
        let root = roots
            .root_of(
                &tenant(),
                &HarnessParent::Execution { id: execution.id.0 },
                None,
            )
            .await;
        match root {
            Ok(_) => assert!(admitted),
            Err(HarnessError::Refused(why)) => {
                assert!(!admitted && why.contains("outside a workflow run"), "{why}");
            }
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The record of a child the last process left running, on `node`.
async fn left_running(node: &Node, profile: &str) -> HarnessExecution {
    let spawned = node.service.spawn(spawn_of(profile)).await.unwrap();
    ended(&node.harnesses, spawned.id).await;
    let left = HarnessExecution {
        id: HarnessExecutionId::new(),
        started_at: chrono::Utc::now() - chrono::Duration::minutes(10),
        ..spawned
    };
    node.harnesses.insert(&left).await.unwrap();
    left
}

#[tokio::test]
async fn a_child_still_running_after_a_restart_is_taken_up_and_not_run_again() {
    let runner = Runner::new(0, "", Some("container-1"));
    let networks = Arc::new(Networks::default());
    let node = node(
        ECHO,
        runner.clone(),
        Some(networks.clone()),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let left = left_running(&node, "echo").await;
    let ran_before = runner.ran.lock().len();

    assert_eq!(node.service.recover().await.unwrap(), 1);
    let harness = ended(&node.harnesses, left.id).await;
    assert_eq!(harness.state, HarnessState::Succeeded);
    assert!(harness.usage.wall_ms.unwrap() >= 600_000);
    assert_eq!(*networks.adopted.lock(), vec![(left.id.0, endpoint())]);
    assert_eq!(runner.ran.lock().len(), ran_before, "it was run again");
    let resumed = runner.resumed.lock();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].0, "container-1");
    // Its hour runs from its spawn.
    let left_to_run = resumed[0].1.resources.as_ref().unwrap().timeout.unwrap();
    assert!(
        left_to_run <= Duration::from_secs(50 * 60),
        "{left_to_run:?}"
    );
}

#[tokio::test]
async fn a_child_with_a_key_is_not_taken_up_after_a_restart_and_its_container_is_removed() {
    let runner = Runner::new(0, "", Some("container-1"));
    let networks = Arc::new(Networks {
        run_ca: Some("RUN-CA"),
        ..Default::default()
    });
    let node = node(
        KEYS,
        runner.clone(),
        Some(networks),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let left = left_running(&node, "claude-code").await;

    assert_eq!(node.service.recover().await.unwrap(), 0);
    let harness = ended(&node.harnesses, left.id).await;
    assert_eq!(harness.state, HarnessState::Failed);
    let why = harness.error.unwrap();
    assert!(
        why.contains("api.anthropic.com") && why.contains("went with the last process"),
        "{why}"
    );
    assert_eq!(*runner.removed.lock(), ["container-1"]);
    assert!(runner.resumed.lock().is_empty());
}

#[tokio::test]
async fn a_child_whose_container_is_gone_after_a_restart_failed_with_the_reason() {
    let runner = Runner::new(0, "", None);
    let networks = Arc::new(Networks::default());
    let node = node(
        ECHO,
        runner.clone(),
        Some(networks.clone()),
        Arc::new(InMemoryHarnessRepository::new()),
    );
    let left = left_running(&node, "echo").await;

    assert_eq!(node.service.recover().await.unwrap(), 0);
    let harness = ended(&node.harnesses, left.id).await;
    assert_eq!(harness.state, HarnessState::Failed);
    let why = harness.error.unwrap();
    assert!(
        why.contains("restarted") && why.contains("container is gone"),
        "{why}"
    );
    assert!(runner.resumed.lock().is_empty());
    assert!(networks.ended.lock().contains(&left.id.0));
}

#[test]
fn codex_usage_is_summed_over_its_turns_and_a_harness_that_reports_none_has_none() {
    let events = concat!(
        "{\"type\":\"thread.started\",\"thread_id\":\"t\"}\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":40,\"output_tokens\":5}}\n",
        "not json\n",
        "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":50,\"cached_input_tokens\":0,\"output_tokens\":6}}\n",
    );
    let tokens = UsageReader::CodexJsonl.read(events).unwrap();
    assert_eq!(
        (tokens.input, tokens.cached_input, tokens.output),
        (150, 40, 11)
    );
    assert_eq!(UsageReader::CodexJsonl.read("done"), None);
    assert_eq!(UsageReader::ClaudeJson.read("done"), None);
    assert_eq!(UsageReader::None.read(events), None);
}
