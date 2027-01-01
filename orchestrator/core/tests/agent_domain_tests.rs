// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Agent Lifecycle Domain Tests (BC-1)
//!
//! Comprehensive unit tests for the Agent aggregate root and its value objects:
//! `Agent`, `AgentManifest`, `RuntimeConfig`, `SecurityConfig`, `ResourceLimits`,
//! `VolumeSpec`, `ExecutionStrategy`, `DefaultSchedule`, `ValidationConfig`, and
//! serialization round-trips.
//!
//! # Architecture
//!
//! - **Layer:** Domain
//! - **Bounded Context:** BC-1 Agent Lifecycle
//! - **Purpose:** Verify domain invariants, state transitions, and value-object semantics

use aegis_orchestrator_core::domain::agent::{
    Agent, AgentManifest, AgentSpec, AgentStatus, ContextItem, DeliveryCondition, DeliveryConfig,
    DeliveryDestination, DeliveryType, EmailConfig, ExecutionMode, ExecutionStrategy,
    FilesystemPolicy, ManifestMetadata, ResourceLimits, RuntimeConfig, RuntimeType, SecurityConfig,
    TaskConfig, ValidatorSpec, VolumeSpec, WebhookConfig,
};
use aegis_orchestrator_core::domain::network_policy::{
    EgressTarget, HostPattern, NetworkPolicy, Protocol,
};
use aegis_orchestrator_core::domain::schedule::DefaultSchedule;
use aegis_orchestrator_core::domain::shared_kernel::{AgentId, ImagePullPolicy};
use aegis_orchestrator_core::domain::workflow::ConsensusStrategy;
use std::collections::HashMap;

// ============================================================================
// Test Fixtures
// ============================================================================

/// Build a minimal valid manifest with a standard runtime (language+version).
fn make_standard_manifest(name: &str) -> AgentManifest {
    AgentManifest {
        api_version: "100monkeys.ai/v1".to_string(),
        kind: "Agent".to_string(),
        metadata: ManifestMetadata {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            description: None,
            labels: HashMap::new(),
            annotations: HashMap::new(),
        },
        spec: AgentSpec {
            runtime: RuntimeConfig {
                language: Some("python".to_string()),
                version: Some("3.11".to_string()),
                image: None,
                image_pull_policy: ImagePullPolicy::IfNotPresent,
                isolation: "inherit".to_string(),
                model: "default".to_string(),
                temperature: None,
            },
            task: Some(TaskConfig {
                instruction: Some("Test instruction".to_string()),
                prompt_template: None,
                input_data: None,
            }),
            context: vec![],
            contexts: Vec::new(),
            execution: None,
            security: None,
            default_schedule: None,
            tools: vec![],
            env: HashMap::new(),
            volumes: vec![],
            advanced: None,
            input_schema: None,
            security_context: None,
            output_handler: None,
            program: None,
            profile: None,
        },
    }
}

/// Build a manifest with a custom Docker image runtime.
fn make_custom_runtime_manifest(name: &str, image: &str) -> AgentManifest {
    let mut m = make_standard_manifest(name);
    m.spec.runtime = RuntimeConfig {
        language: None,
        version: None,
        image: Some(image.to_string()),
        image_pull_policy: ImagePullPolicy::Always,
        isolation: "docker".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    m
}

/// Build a VolumeSpec for testing.
fn make_volume_spec(name: &str, storage_class: &str, mount_path: &str) -> VolumeSpec {
    VolumeSpec {
        name: name.to_string(),
        storage_class: storage_class.to_string(),
        volume_type: "seaweedfs".to_string(),
        provider: None,
        config: None,
        mount_path: mount_path.to_string(),
        access_mode: "read-write".to_string(),
        size_limit: "1Gi".to_string(),
        ttl_hours: None,
    }
}

// ============================================================================
// 1. Agent Creation
// ============================================================================

#[test]
fn agent_new_defaults_to_active() {
    let manifest = make_standard_manifest("my-agent");
    let agent = Agent::new(manifest);

    assert_eq!(agent.status, AgentStatus::Active);
    assert_eq!(agent.name, "my-agent");
}

#[test]
fn agent_new_copies_name_from_manifest_metadata() {
    let manifest = make_standard_manifest("code-reviewer");
    let agent = Agent::new(manifest);

    assert_eq!(agent.name, "code-reviewer");
    assert_eq!(agent.manifest.metadata.name, "code-reviewer");
}

#[test]
fn agent_new_generates_unique_ids() {
    let a = Agent::new(make_standard_manifest("agent-a"));
    let b = Agent::new(make_standard_manifest("agent-b"));

    assert_ne!(a.id, b.id);
}

#[test]
fn agent_new_sets_timestamps() {
    let agent = Agent::new(make_standard_manifest("ts-agent"));

    // created_at and updated_at should be very close to each other
    let diff = agent.updated_at - agent.created_at;
    assert!(diff.num_milliseconds().abs() < 100);
}

// ============================================================================
// 2. Agent State Transitions
// ============================================================================

#[test]
fn agent_pause_sets_paused_status() {
    let mut agent = Agent::new(make_standard_manifest("lifecycle-agent"));
    agent.pause();

    assert_eq!(agent.status, AgentStatus::Paused);
}

#[test]
fn agent_resume_returns_to_active() {
    let mut agent = Agent::new(make_standard_manifest("lifecycle-agent"));
    agent.pause();
    agent.resume();

    assert_eq!(agent.status, AgentStatus::Active);
}

#[test]
fn agent_archive_sets_archived_status() {
    let mut agent = Agent::new(make_standard_manifest("lifecycle-agent"));
    agent.archive();

    assert_eq!(agent.status, AgentStatus::Archived);
}

#[test]
fn agent_pause_updates_timestamp() {
    let mut agent = Agent::new(make_standard_manifest("ts-agent"));
    let before = agent.updated_at;
    // Small busy-wait to ensure time advances
    std::thread::sleep(std::time::Duration::from_millis(5));
    agent.pause();

    assert!(agent.updated_at >= before);
}

#[test]
fn agent_update_manifest_changes_name_and_manifest() {
    let mut agent = Agent::new(make_standard_manifest("old-name"));
    let new_manifest = make_standard_manifest("new-name");
    agent.update_manifest(new_manifest.clone());

    assert_eq!(agent.name, "new-name");
    assert_eq!(agent.manifest, new_manifest);
}

#[test]
fn agent_full_lifecycle_active_paused_active_archived() {
    let mut agent = Agent::new(make_standard_manifest("full-lifecycle"));

    assert_eq!(agent.status, AgentStatus::Active);
    agent.pause();
    assert_eq!(agent.status, AgentStatus::Paused);
    agent.resume();
    assert_eq!(agent.status, AgentStatus::Active);
    agent.archive();
    assert_eq!(agent.status, AgentStatus::Archived);
}

// ============================================================================
// 3. AgentManifest Validation
// ============================================================================

#[test]
fn manifest_valid_standard_runtime() {
    let manifest = make_standard_manifest("code-reviewer");
    assert!(manifest.validate().is_ok());
}

#[test]
fn manifest_invalid_api_version() {
    let mut m = make_standard_manifest("test");
    m.api_version = "aegis.ai/v2".to_string();
    let err = m.validate().unwrap_err();
    assert!(err.contains("apiVersion"));
}

#[test]
fn manifest_invalid_kind() {
    let mut m = make_standard_manifest("test");
    m.kind = "Workflow".to_string();
    let err = m.validate().unwrap_err();
    assert!(err.contains("kind"));
}

#[test]
fn manifest_empty_name_rejected() {
    let mut m = make_standard_manifest("test");
    m.metadata.name = String::new();
    let err = m.validate().unwrap_err();
    assert!(err.contains("name"));
}

#[test]
fn manifest_uppercase_name_rejected() {
    let mut m = make_standard_manifest("test");
    m.metadata.name = "MyAgent".to_string();
    let err = m.validate().unwrap_err();
    assert!(err.contains("lowercase"));
}

#[test]
fn manifest_leading_hyphen_rejected() {
    let mut m = make_standard_manifest("test");
    m.metadata.name = "-bad-name".to_string();
    let err = m.validate().unwrap_err();
    assert!(err.contains("hyphen"));
}

#[test]
fn manifest_trailing_hyphen_rejected() {
    let mut m = make_standard_manifest("test");
    m.metadata.name = "bad-name-".to_string();
    let err = m.validate().unwrap_err();
    assert!(err.contains("hyphen"));
}

#[test]
fn manifest_numeric_name_accepted() {
    let mut m = make_standard_manifest("test");
    m.metadata.name = "agent-42".to_string();
    assert!(m.validate().is_ok());
}

#[test]
fn manifest_runtime_string_for_standard_runtime() {
    let m = make_standard_manifest("test");
    assert_eq!(m.runtime_string(), Some("python:3.11".to_string()));
}

#[test]
fn manifest_runtime_string_none_for_custom_runtime() {
    let m = make_custom_runtime_manifest("test", "ghcr.io/myorg/agent:v1.0");
    assert_eq!(m.runtime_string(), None);
}

// ============================================================================
// 4. RuntimeConfig Validation
// ============================================================================

#[test]
fn runtime_config_valid_standard() {
    let rc = RuntimeConfig {
        language: Some("python".to_string()),
        version: Some("3.11".to_string()),
        image: None,
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    assert!(rc.validate().is_ok());
    assert_eq!(rc.runtime_type(), RuntimeType::Standard);
}

#[test]
fn runtime_config_valid_custom() {
    let rc = RuntimeConfig {
        language: None,
        version: None,
        image: Some("ghcr.io/myorg/custom:v2".to_string()),
        image_pull_policy: ImagePullPolicy::Always,
        isolation: "docker".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    assert!(rc.validate().is_ok());
    assert_eq!(rc.runtime_type(), RuntimeType::Custom);
}

#[test]
fn runtime_config_both_specified_is_error() {
    let rc = RuntimeConfig {
        language: Some("python".to_string()),
        version: Some("3.11".to_string()),
        image: Some("ghcr.io/myorg/custom:v2".to_string()),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    let err = rc.validate().unwrap_err();
    assert!(err.contains("mutually exclusive"));
}

#[test]
fn runtime_config_neither_specified_is_error() {
    let rc = RuntimeConfig {
        language: None,
        version: None,
        image: None,
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    let err = rc.validate().unwrap_err();
    assert!(err.contains("must specify"));
}

#[test]
fn runtime_config_language_without_version_is_error() {
    let rc = RuntimeConfig {
        language: Some("python".to_string()),
        version: None,
        image: None,
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    let err = rc.validate().unwrap_err();
    assert!(err.contains("language requires version"));
}

#[test]
fn runtime_config_version_without_language_is_error() {
    let rc = RuntimeConfig {
        language: None,
        version: Some("3.11".to_string()),
        image: None,
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    let err = rc.validate().unwrap_err();
    assert!(err.contains("version requires language"));
}

#[test]
fn runtime_config_custom_image_must_be_fully_qualified() {
    let rc = RuntimeConfig {
        language: None,
        version: None,
        image: Some("myimage:latest".to_string()), // no slash → not fully qualified
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        isolation: "inherit".to_string(),
        model: "default".to_string(),
        temperature: None,
    };
    let err = rc.validate().unwrap_err();
    assert!(err.contains("fully-qualified"));
}

// ============================================================================
// 5. SecurityConfig Defaults
// ============================================================================

#[test]
fn security_config_network_defaults() {
    // AEGIS ADR-169 D1 rule 1: no `network` block is no egress.
    let sec: SecurityConfig =
        serde_yaml::from_str("filesystem: {}\nresources: {}\n").expect("no network block reads");
    assert_eq!(sec.network, NetworkPolicy::deny_all());
    assert!(NetworkPolicy::default().is_empty());
}

/// AEGIS ADR-169 D10: the unenforced `{mode, allowlist, denylist}` is gone,
/// and a manifest still naming it is refused, not read as something else.
#[test]
fn security_config_refuses_the_old_network_fields() {
    for old in [
        "network:\n  mode: none\n",
        "network:\n  allowlist: [github.com]\n",
        "network:\n  denylist: [github.com]\n",
    ] {
        let error = serde_yaml::from_str::<SecurityConfig>(old)
            .expect_err("an old network field was read")
            .to_string();
        assert!(error.contains("unknown field"), "{error}");
    }
}

/// An agent declares no services, so a peer rule of its own names none
/// (AEGIS ADR-169, Update of 2026-12-19, item 3).
#[test]
fn an_agents_peer_rule_is_refused_naming_the_service() {
    let manifest: AgentManifest = serde_yaml::from_str(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: peer-reader
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  security:
    network:
      peers:
        - service: postgres
          ports: [5432]
"#,
    )
    .expect("the manifest parses");
    let refusal = manifest.validate().expect_err("the peer rule was accepted");
    assert!(
        refusal.starts_with("spec.security.network's peer rule names service 'postgres'"),
        "{refusal}"
    );
}

#[test]
fn security_config_filesystem_defaults() {
    let fp = FilesystemPolicy::default();
    assert!(fp.read.is_empty());
    assert!(fp.write.is_empty());
    assert!(!fp.read_only);
}

#[test]
fn security_config_with_custom_network() {
    let sec = SecurityConfig {
        network: github_on_443(),
        filesystem: FilesystemPolicy::default(),
        resources: ResourceLimits::default(),
    };
    assert_eq!(sec.network.egress.len(), 1);
    assert_eq!(
        sec.network.egress[0].target,
        EgressTarget::Host(HostPattern::Exact("github.com".to_string()))
    );
    assert_eq!(sec.network.egress[0].ports, vec![443]);
    assert_eq!(sec.network.egress[0].protocol, Some(Protocol::Tls));
}

fn github_on_443() -> NetworkPolicy {
    serde_yaml::from_str("egress:\n  - host: github.com\n    ports: [443]\n    protocol: tls\n")
        .expect("the policy reads")
}

#[test]
fn security_config_filesystem_read_only() {
    let fp = FilesystemPolicy {
        read: vec!["/workspace".to_string()],
        write: vec![],
        read_only: true,
    };
    assert!(fp.read_only);
    assert_eq!(fp.read.len(), 1);
}

// ============================================================================
// 6. ResourceLimits
// ============================================================================

#[test]
fn resource_limits_default_values() {
    let limits = ResourceLimits::default();
    assert_eq!(limits.cpu, 1000);
    assert_eq!(limits.memory, "512Mi");
    assert_eq!(limits.disk, "1Gi");
    assert!(limits.timeout.is_none());
}

#[test]
fn parse_size_to_bytes_mebibytes() {
    assert_eq!(
        ResourceLimits::parse_size_to_bytes("512Mi"),
        Some(512 * 1024 * 1024)
    );
}

#[test]
fn parse_size_to_bytes_gibibytes() {
    assert_eq!(
        ResourceLimits::parse_size_to_bytes("1Gi"),
        Some(1024 * 1024 * 1024)
    );
    assert_eq!(
        ResourceLimits::parse_size_to_bytes("4Gi"),
        Some(4 * 1024 * 1024 * 1024)
    );
}

#[test]
fn parse_size_to_bytes_kibibytes() {
    assert_eq!(
        ResourceLimits::parse_size_to_bytes("128Ki"),
        Some(128 * 1024)
    );
}

#[test]
fn parse_size_to_bytes_plain_number() {
    assert_eq!(ResourceLimits::parse_size_to_bytes("4096"), Some(4096));
}

#[test]
fn parse_size_to_bytes_invalid_returns_none() {
    assert_eq!(ResourceLimits::parse_size_to_bytes("not-a-size"), None);
    assert_eq!(ResourceLimits::parse_size_to_bytes(""), None);
}

#[test]
fn memory_bytes_and_disk_bytes() {
    let limits = ResourceLimits {
        cpu: 2000,
        memory: "256Mi".to_string(),
        disk: "2Gi".to_string(),
        timeout: None,
    };
    assert_eq!(limits.memory_bytes(), Some(256 * 1024 * 1024));
    assert_eq!(limits.disk_bytes(), Some(2 * 1024 * 1024 * 1024));
}

#[test]
fn parse_timeout_seconds_with_s_suffix() {
    let limits = ResourceLimits {
        timeout: Some("60s".to_string()),
        ..ResourceLimits::default()
    };
    assert_eq!(limits.parse_timeout_seconds(), Some(60));
}

#[test]
fn parse_timeout_seconds_with_m_suffix() {
    let limits = ResourceLimits {
        timeout: Some("5m".to_string()),
        ..ResourceLimits::default()
    };
    assert_eq!(limits.parse_timeout_seconds(), Some(300));
}

#[test]
fn parse_timeout_seconds_with_h_suffix() {
    let limits = ResourceLimits {
        timeout: Some("2h".to_string()),
        ..ResourceLimits::default()
    };
    assert_eq!(limits.parse_timeout_seconds(), Some(7200));
}

#[test]
fn parse_timeout_seconds_bare_integer() {
    let limits = ResourceLimits {
        timeout: Some("120".to_string()),
        ..ResourceLimits::default()
    };
    assert_eq!(limits.parse_timeout_seconds(), Some(120));
}

/// A timeout is at most 100 years of 365 days, whatever its unit.
#[test]
fn parse_timeout_seconds_is_at_most_a_hundred_years() {
    for timeout in [
        "18446744073709551615",
        "18446744073709551615s",
        "18446744073709551615m",
        "18446744073709551615h",
        "9223372036854775s",
    ] {
        let limits = ResourceLimits {
            timeout: Some(timeout.to_string()),
            ..ResourceLimits::default()
        };
        assert_eq!(
            limits.parse_timeout_seconds(),
            Some(3_153_600_000),
            "{timeout}"
        );
    }
}

#[test]
fn parse_timeout_seconds_none_when_unset() {
    let limits = ResourceLimits::default();
    assert_eq!(limits.parse_timeout_seconds(), None);
}

#[test]
fn parse_timeout_seconds_empty_string_returns_none() {
    let limits = ResourceLimits {
        timeout: Some("".to_string()),
        ..ResourceLimits::default()
    };
    assert_eq!(limits.parse_timeout_seconds(), None);
}

// ============================================================================
// 7. VolumeSpec
// ============================================================================

#[test]
fn volume_spec_ephemeral_with_ttl() {
    let vol = VolumeSpec {
        name: "scratch".to_string(),
        storage_class: "ephemeral".to_string(),
        volume_type: "seaweedfs".to_string(),
        provider: None,
        config: None,
        mount_path: "/tmp/scratch".to_string(),
        access_mode: "read-write".to_string(),
        size_limit: "500Mi".to_string(),
        ttl_hours: Some(24),
    };
    assert_eq!(vol.storage_class, "ephemeral");
    assert_eq!(vol.ttl_hours, Some(24));
    assert_eq!(vol.volume_type, "seaweedfs");
}

#[test]
fn volume_spec_persistent() {
    let vol = make_volume_spec("data", "persistent", "/data");
    assert_eq!(vol.storage_class, "persistent");
    assert!(vol.ttl_hours.is_none());
}

#[test]
fn volume_spec_with_opendal_provider() {
    let vol = VolumeSpec {
        name: "s3-data".to_string(),
        storage_class: "persistent".to_string(),
        volume_type: "opendal".to_string(),
        provider: Some("s3".to_string()),
        config: Some(serde_json::json!({"bucket": "my-bucket"})),
        mount_path: "/mnt/s3".to_string(),
        access_mode: "read-only".to_string(),
        size_limit: "10Gi".to_string(),
        ttl_hours: None,
    };
    assert_eq!(vol.volume_type, "opendal");
    assert_eq!(vol.provider, Some("s3".to_string()));
    assert_eq!(vol.access_mode, "read-only");
}

#[test]
fn volume_spec_seal_backend() {
    let vol = VolumeSpec {
        name: "remote-vol".to_string(),
        storage_class: "persistent".to_string(),
        volume_type: "seal".to_string(),
        provider: None,
        config: None,
        mount_path: "/mnt/remote".to_string(),
        access_mode: "read-write".to_string(),
        size_limit: "2Gi".to_string(),
        ttl_hours: None,
    };
    assert_eq!(vol.volume_type, "seal");
}

// ============================================================================
// 8. ExecutionStrategy
// ============================================================================

/// A manifest that writes no `llm_timeout_seconds` leaves its per-call bound
/// to its model's alias (AEGIS ADR-124, Update of 2026-12-17
/// `update-2026-12-17-bounds-per-alias`, clause 4): no number is filled in
/// for it, so the default strategy carries none.
#[test]
fn an_unwritten_llm_timeout_seconds_is_left_to_the_alias() {
    let written = serde_json::to_value(ExecutionStrategy::default()).unwrap();
    assert!(
        written.get("llm_timeout_seconds").is_none(),
        "no per-call bound is filled in for a manifest that writes none: {written}"
    );
}

#[test]
fn execution_strategy_defaults() {
    let es = ExecutionStrategy::default();
    assert_eq!(es.max_retries, 5);
    assert_eq!(es.llm_timeout_seconds, None);
    assert!(matches!(es.mode, ExecutionMode::Iterative));
    assert!(es.validation.is_none());
    assert!(es.tool_validation.is_none());
    assert!(es.delivery.is_none());
    assert!(es.iteration_timeout.is_none());
}

#[test]
fn execution_strategy_iterative_with_validation() {
    let es = ExecutionStrategy {
        mode: ExecutionMode::Iterative,
        max_retries: 10,
        iteration_timeout: Some("60s".to_string()),
        llm_timeout_seconds: Some(120),
        validation: Some(vec![ValidatorSpec::ExitCode {
            expected: 0,
            min_score: 1.0,
        }]),
        tool_validation: None,
        delivery: None,
        outputs: Vec::new(),
        require_tool_call: false,
        max_tool_calls: 50,
        done_when: None,
    };
    assert!(matches!(es.mode, ExecutionMode::Iterative));
    assert_eq!(es.max_retries, 10);
    assert!(es.validation.is_some());
    assert_eq!(es.validation.as_ref().unwrap().len(), 1);
}

#[test]
fn execution_strategy_with_delivery_config() {
    let es = ExecutionStrategy {
        delivery: Some(DeliveryConfig {
            destinations: vec![DeliveryDestination {
                name: "notify-email".to_string(),
                condition: DeliveryCondition::OnSuccess,
                transform: None,
                config: DeliveryType::Email {
                    email: EmailConfig {
                        to: "admin@example.com".to_string(),
                        subject: "Agent completed".to_string(),
                        body_template: None,
                        attachments: vec![],
                    },
                },
            }],
        }),
        ..ExecutionStrategy::default()
    };
    let delivery = es.delivery.unwrap();
    assert_eq!(delivery.destinations.len(), 1);
    assert_eq!(delivery.destinations[0].name, "notify-email");
    assert!(matches!(
        delivery.destinations[0].condition,
        DeliveryCondition::OnSuccess
    ));
}

#[test]
fn execution_strategy_webhook_delivery() {
    let dest = DeliveryDestination {
        name: "webhook-notify".to_string(),
        condition: DeliveryCondition::Always,
        transform: None,
        config: DeliveryType::Webhook {
            webhook: WebhookConfig {
                url: "https://hooks.example.com/notify".to_string(),
                method: "POST".to_string(),
                headers: HashMap::new(),
                body: None,
            },
        },
    };
    assert!(matches!(dest.config, DeliveryType::Webhook { .. }));
}

// ============================================================================
// 9. DefaultSchedule (a recommended schedule; it never creates one)
// ============================================================================

#[test]
fn default_schedule_takes_utc_and_no_jitter_when_unsaid() {
    let parsed: DefaultSchedule =
        serde_json::from_value(serde_json::json!({ "cron": "0 15 * * 1-5" })).expect("parses");
    assert_eq!(
        parsed,
        DefaultSchedule {
            cron: "0 15 * * 1-5".to_string(),
            timezone: "UTC".to_string(),
            jitter_seconds: 0,
        }
    );
    assert_eq!(parsed.validate(), Ok(()));
}

#[test]
fn default_schedule_is_held_to_a_schedules_timing_rules() {
    let too_often = DefaultSchedule {
        cron: "* * * * *".to_string(),
        timezone: "UTC".to_string(),
        jitter_seconds: 0,
    };
    assert_eq!(
        too_often.validate(),
        Err("A schedule runs at most once every 5 minutes.".to_string())
    );
    let unknown_key: Result<DefaultSchedule, _> =
        serde_json::from_value(serde_json::json!({ "cron": "0 15 * * *", "enabled": true }));
    assert!(unknown_key.is_err(), "an unknown key was accepted");
}

// ============================================================================
// 10. ValidationConfig (Vec<ValidatorSpec>)
// ============================================================================

#[test]
fn validator_spec_exit_code() {
    let v = ValidatorSpec::ExitCode {
        expected: 0,
        min_score: 1.0,
    };
    assert!(matches!(v, ValidatorSpec::ExitCode { expected: 0, .. }));
}

#[test]
fn validator_spec_json_schema() {
    let schema = serde_json::json!({
        "type": "object",
        "required": ["result"]
    });
    let v = ValidatorSpec::JsonSchema {
        schema: schema.clone(),
        min_score: 1.0,
    };
    if let ValidatorSpec::JsonSchema {
        schema: s,
        min_score,
    } = &v
    {
        assert_eq!(s, &schema);
        assert_eq!(*min_score, 1.0);
    } else {
        panic!("expected JsonSchema variant");
    }
}

#[test]
fn validator_spec_regex() {
    let v = ValidatorSpec::Regex {
        pattern: r"^\{.*\}$".to_string(),
        target: "stdout".to_string(),
        min_score: 1.0,
    };
    if let ValidatorSpec::Regex {
        pattern, target, ..
    } = &v
    {
        assert_eq!(pattern, r"^\{.*\}$");
        assert_eq!(target, "stdout");
    } else {
        panic!("expected Regex variant");
    }
}

#[test]
fn validator_spec_semantic() {
    let v = ValidatorSpec::Semantic {
        judge_agent: "quality-judge".to_string(),
        criteria: "Output must be idiomatic Rust".to_string(),
        min_score: 0.8,
        min_confidence: 0.5,
        timeout_seconds: 120,
    };
    if let ValidatorSpec::Semantic {
        judge_agent,
        criteria,
        min_score,
        ..
    } = &v
    {
        assert_eq!(judge_agent, "quality-judge");
        assert_eq!(criteria, "Output must be idiomatic Rust");
        assert_eq!(*min_score, 0.8);
    } else {
        panic!("expected Semantic variant");
    }
}

#[test]
fn validator_spec_multi_judge() {
    let v = ValidatorSpec::MultiJudge {
        judges: vec![
            "security-judge".to_string(),
            "style-judge".to_string(),
            "correctness-judge".to_string(),
        ],
        consensus: ConsensusStrategy::Majority,
        min_judges_required: 2,
        criteria: "Evaluate code quality".to_string(),
        min_score: 0.7,
        min_confidence: 0.0,
        timeout_seconds: 300,
    };
    if let ValidatorSpec::MultiJudge {
        judges,
        consensus,
        min_judges_required,
        ..
    } = &v
    {
        assert_eq!(judges.len(), 3);
        assert!(matches!(consensus, ConsensusStrategy::Majority));
        assert_eq!(*min_judges_required, 2);
    } else {
        panic!("expected MultiJudge variant");
    }
}

#[test]
fn validation_config_ordered_pipeline() {
    let pipeline: Vec<ValidatorSpec> = vec![
        ValidatorSpec::ExitCode {
            expected: 0,
            min_score: 1.0,
        },
        ValidatorSpec::Regex {
            pattern: r"\{".to_string(),
            target: "stdout".to_string(),
            min_score: 1.0,
        },
        ValidatorSpec::Semantic {
            judge_agent: "output-judge".to_string(),
            criteria: "Must be valid JSON".to_string(),
            min_score: 0.7,
            min_confidence: 0.0,
            timeout_seconds: 300,
        },
    ];
    assert_eq!(pipeline.len(), 3);
    assert!(matches!(pipeline[0], ValidatorSpec::ExitCode { .. }));
    assert!(matches!(pipeline[1], ValidatorSpec::Regex { .. }));
    assert!(matches!(pipeline[2], ValidatorSpec::Semantic { .. }));
}

// ============================================================================
// 11. Serialization Round-Trips
// ============================================================================

#[test]
fn manifest_json_round_trip() {
    let original = make_standard_manifest("round-trip-agent");
    let json = serde_json::to_string_pretty(&original).expect("serialize to JSON");
    let deserialized: AgentManifest = serde_json::from_str(&json).expect("deserialize from JSON");
    assert_eq!(original, deserialized);
}

#[test]
fn manifest_yaml_round_trip() {
    let original = make_standard_manifest("yaml-agent");
    let yaml = serde_yaml::to_string(&original).expect("serialize to YAML");
    let deserialized: AgentManifest = serde_yaml::from_str(&yaml).expect("deserialize from YAML");
    assert_eq!(original, deserialized);
}

#[test]
fn custom_runtime_manifest_json_round_trip() {
    let original = make_custom_runtime_manifest("custom-rt", "ghcr.io/org/image:v1.0");
    let json = serde_json::to_string(&original).expect("serialize to JSON");
    let deserialized: AgentManifest = serde_json::from_str(&json).expect("deserialize from JSON");
    assert_eq!(original, deserialized);
}

#[test]
fn default_schedule_json_round_trip() {
    let original = DefaultSchedule {
        cron: "0 0 * * *".to_string(),
        timezone: "America/New_York".to_string(),
        jitter_seconds: 900,
    };
    let json = serde_json::to_string(&original).expect("serialize");
    let deserialized: DefaultSchedule = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(original, deserialized);
}

#[test]
fn volume_spec_json_round_trip() {
    let original = make_volume_spec("workspace", "persistent", "/workspace");
    let json = serde_json::to_string(&original).expect("serialize");
    let deserialized: VolumeSpec = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(original, deserialized);
}

#[test]
fn execution_strategy_json_round_trip() {
    let original = ExecutionStrategy {
        mode: ExecutionMode::Iterative,
        max_retries: 3,
        iteration_timeout: Some("120s".to_string()),
        llm_timeout_seconds: Some(60),
        validation: Some(vec![ValidatorSpec::ExitCode {
            expected: 0,
            min_score: 1.0,
        }]),
        tool_validation: None,
        delivery: None,
        outputs: Vec::new(),
        require_tool_call: false,
        max_tool_calls: 50,
        done_when: None,
    };
    let json = serde_json::to_string(&original).expect("serialize");
    let deserialized: ExecutionStrategy = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(original, deserialized);
}

#[test]
fn security_config_json_round_trip() {
    let original = SecurityConfig {
        network: github_on_443(),
        filesystem: FilesystemPolicy {
            read: vec!["/workspace".to_string()],
            write: vec!["/output".to_string()],
            read_only: false,
        },
        resources: ResourceLimits {
            cpu: 2000,
            memory: "1Gi".to_string(),
            disk: "5Gi".to_string(),
            timeout: Some("10m".to_string()),
        },
    };
    let json = serde_json::to_string(&original).expect("serialize");
    let deserialized: SecurityConfig = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(original, deserialized);
}

#[test]
fn resource_limits_yaml_round_trip() {
    let original = ResourceLimits {
        cpu: 4000,
        memory: "2Gi".to_string(),
        disk: "10Gi".to_string(),
        timeout: Some("1h".to_string()),
    };
    let yaml = serde_yaml::to_string(&original).expect("serialize to YAML");
    let deserialized: ResourceLimits = serde_yaml::from_str(&yaml).expect("deserialize from YAML");
    assert_eq!(original, deserialized);
}

#[test]
fn agent_status_json_round_trip() {
    let statuses = vec![
        AgentStatus::Active,
        AgentStatus::Paused,
        AgentStatus::Archived,
        AgentStatus::Failed,
    ];
    for status in statuses {
        let json = serde_json::to_string(&status).expect("serialize");
        let deserialized: AgentStatus = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(status, deserialized);
    }
}

#[test]
fn image_pull_policy_json_round_trip() {
    let policies = vec![
        ImagePullPolicy::Always,
        ImagePullPolicy::IfNotPresent,
        ImagePullPolicy::Never,
    ];
    for policy in policies {
        let json = serde_json::to_string(&policy).expect("serialize");
        let deserialized: ImagePullPolicy = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(policy, deserialized);
    }
}

#[test]
fn context_item_variants_json_round_trip() {
    let items = vec![
        ContextItem::Text {
            content: "Some context".to_string(),
            description: Some("background info".to_string()),
        },
        ContextItem::File {
            path: "/workspace/input.txt".to_string(),
            description: None,
        },
        ContextItem::Directory {
            path: "/workspace/src".to_string(),
            description: Some("source code".to_string()),
        },
        ContextItem::Url {
            url: "https://example.com/spec.md".to_string(),
            description: None,
        },
    ];
    for item in items {
        let json = serde_json::to_string(&item).expect("serialize");
        let deserialized: ContextItem = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(item, deserialized);
    }
}

#[test]
fn validator_spec_exit_code_json_round_trip() {
    let original = ValidatorSpec::ExitCode {
        expected: 1,
        min_score: 0.5,
    };
    let json = serde_json::to_string(&original).expect("serialize");
    let deserialized: ValidatorSpec = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(original, deserialized);
}

#[test]
fn full_manifest_yaml_parsing() {
    let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: code-reviewer
  version: "1.0.0"
  description: "Reviews pull requests"
  labels:
    team: backend
spec:
  runtime:
    language: python
    version: "3.11"
    model: smart
  task:
    instruction: "Review the code for correctness"
  execution:
    mode: iterative
    max_retries: 3
    llm_timeout_seconds: 120
    validation:
      - type: exit_code
        expected: 0
      - type: regex
        pattern: "PASS"
        target: stdout
  security:
    network:
      egress:
        - host: github.com
          ports: [443]
          protocol: tls
    filesystem:
      read:
        - /workspace
      write:
        - /output
      read_only: false
    resources:
      cpu: 2000
      memory: 1Gi
      disk: 5Gi
      timeout: 10m
  default_schedule:
    cron: "0 */6 * * *"
    timezone: UTC
  volumes:
    - name: workspace
      storage_class: persistent
      type: seaweedfs
      mount_path: /workspace
      access_mode: read-write
      size_limit: 2Gi
  tools:
    - github-mcp
  env:
    REVIEW_MODE: strict
"#;
    let manifest: AgentManifest = serde_yaml::from_str(yaml).expect("parse YAML manifest");
    assert!(manifest.validate().is_ok());
    assert_eq!(manifest.metadata.name, "code-reviewer");
    assert_eq!(
        manifest.metadata.description,
        Some("Reviews pull requests".to_string())
    );
    assert_eq!(manifest.metadata.labels.get("team").unwrap(), "backend");
    assert_eq!(manifest.spec.runtime.language, Some("python".to_string()));
    assert_eq!(manifest.spec.runtime.model, "smart");
    assert!(manifest.spec.task.is_some());
    assert!(manifest.spec.execution.is_some());

    let exec = manifest.spec.execution.as_ref().unwrap();
    assert!(matches!(exec.mode, ExecutionMode::Iterative));
    assert_eq!(exec.max_retries, 3);
    assert_eq!(exec.validation.as_ref().unwrap().len(), 2);

    assert_eq!(
        manifest.spec.default_schedule,
        Some(DefaultSchedule {
            cron: "0 */6 * * *".to_string(),
            timezone: "UTC".to_string(),
            jitter_seconds: 0,
        })
    );
    assert_eq!(manifest.spec.volumes.len(), 1);
    assert_eq!(manifest.spec.tools, vec!["github-mcp"]);
    assert_eq!(manifest.spec.env.get("REVIEW_MODE").unwrap(), "strict");

    let sec = manifest.spec.security.as_ref().unwrap();
    assert_eq!(sec.network, github_on_443());
    assert_eq!(sec.resources.cpu, 2000);
    assert_eq!(sec.resources.memory, "1Gi");
    assert_eq!(sec.resources.parse_timeout_seconds(), Some(600));
}

// ============================================================================
// AgentId Shared Kernel
// ============================================================================

#[test]
fn agent_id_display_matches_uuid() {
    let id = AgentId::new();
    let display = format!("{id}");
    // Should be a valid UUID string
    assert!(uuid::Uuid::parse_str(&display).is_ok());
}

#[test]
fn agent_id_from_string_invalid() {
    assert!(AgentId::from_string("garbage").is_err());
}

#[test]
fn agent_id_equality() {
    let id = AgentId::new();
    let cloned = id;
    assert_eq!(id, cloned);
}

// ============================================================================
// Declared contexts (Zaru ADR-0055 D5, D16)
// ============================================================================

fn declaring(services: &[(&str, bool)]) -> AgentManifest {
    let mut manifest = make_standard_manifest("context-reader");
    manifest.spec.contexts = services
        .iter()
        .map(
            |(service, required)| aegis_orchestrator_core::domain::agent::ContextDeclaration {
                service: service.to_string(),
                required: *required,
            },
        )
        .collect();
    manifest
}

#[test]
fn a_declared_context_parses_with_required_defaulting_to_false() {
    let spec: AgentSpec = serde_yaml::from_str(
        r#"
runtime:
  language: python
  version: "3.11"
contexts:
  - service: nuclear-notes
  - service: other
    required: true
"#,
    )
    .expect("the spec parses");
    let declared: Vec<(String, bool)> = spec
        .contexts
        .iter()
        .map(|c| (c.service.clone(), c.required))
        .collect();
    assert_eq!(
        declared,
        vec![
            ("nuclear-notes".to_string(), false),
            ("other".to_string(), true)
        ]
    );
}

#[test]
fn validate_refuses_a_context_naming_no_service_and_a_service_declared_twice() {
    let control = declaring(&[("nuclear-notes", true)]).validate();
    assert_eq!(
        control,
        make_standard_manifest("context-reader").validate(),
        "one declared context changed the manifest's verdict"
    );
    assert_eq!(
        declaring(&[("  ", false)]).validate(),
        Err("spec.contexts: a context names no service".to_string())
    );
    assert_eq!(
        declaring(&[("nuclear-notes", false), ("nuclear-notes", true)]).validate(),
        Err("spec.contexts: the service 'nuclear-notes' is declared twice".to_string())
    );
}

#[test]
fn a_filled_declared_context_adds_its_servers_pattern_to_the_sessions_patterns() {
    use aegis_orchestrator_core::domain::agent::add_filled_context_patterns;
    use aegis_orchestrator_core::domain::execution::ExecutionContexts;
    let declared = declaring(&[("nuclear-notes", false), ("unfilled", true)])
        .spec
        .contexts;
    let contexts = ExecutionContexts::from_value(Some(&serde_json::json!({
        "nuclear-notes": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e",
        "unfilled": null,
        "undeclared": "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e"
    })));

    let mut patterns = vec!["cmd.run".to_string()];
    add_filled_context_patterns(&mut patterns, &declared, &contexts);
    assert_eq!(patterns, vec!["cmd.run", "nuclear-notes.*"]);

    let mut everything = vec!["*".to_string()];
    add_filled_context_patterns(&mut everything, &declared, &contexts);
    assert_eq!(
        everything,
        vec!["*"],
        "a pattern allowing every tool was widened"
    );
}

/// AEGIS ADR-141, Update of 2026-10-14, R3 and R4: `spec.execution` parses
/// `done_when` with its one kind, `new_files {under, count}`, and
/// `max_tool_calls`; an unknown kind is refused; a manifest that sets
/// neither has no `done_when` and a budget of 50.
#[test]
fn execution_strategy_parses_done_when_and_max_tool_calls() {
    use aegis_orchestrator_core::domain::agent::{DoneWhen, NewFilesDone};
    let parsed: ExecutionStrategy = serde_yaml::from_str(
        "mode: iterative\nmax_tool_calls: 24\ndone_when:\n  new_files:\n    under: \"{{repository.path}}\"\n    count: \"1\"\n",
    )
    .expect("parses");
    assert_eq!(parsed.max_tool_calls, 24);
    assert_eq!(
        parsed.done_when,
        Some(DoneWhen {
            new_files: NewFilesDone {
                under: "{{repository.path}}".to_string(),
                count: "1".to_string(),
            }
        })
    );
    let unknown = serde_yaml::from_str::<ExecutionStrategy>(
        "mode: iterative\ndone_when:\n  tests_pass:\n    command: make test\n",
    );
    assert!(
        unknown.is_err(),
        "an unknown kind was accepted: {unknown:?}"
    );
    let plain: ExecutionStrategy = serde_yaml::from_str("mode: iterative\n").expect("parses");
    assert_eq!(plain.done_when, None);
    assert_eq!(plain.max_tool_calls, 50);
}
