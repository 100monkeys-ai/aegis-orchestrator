// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! An isolation mode whose runtime has not shipped is refused by name, and
//! its configuration value is kept (ADR-003).

use aegis_orchestrator_core::domain::agent::{ExecutionStrategy, ImagePullPolicy};
use aegis_orchestrator_core::domain::execution::ExecutionId;
use aegis_orchestrator_core::domain::runtime::{ResourceLimits, RuntimeConfig, RuntimeError};
use std::collections::HashMap;

fn strategy() -> ExecutionStrategy {
    serde_yaml::from_str("mode: iterative\nmax_retries: 3\nllm_timeout_seconds: 600\n")
        .expect("the strategy parses")
}

fn config(isolation: &str) -> RuntimeConfig {
    RuntimeConfig {
        language: "python".to_string(),
        version: "3.12".to_string(),
        isolation: isolation.to_string(),
        env: HashMap::new(),
        issued_env: Default::default(),
        image_pull_policy: ImagePullPolicy::IfNotPresent,
        container_uid: 1000,
        container_gid: 1000,
        resources: ResourceLimits {
            cpu_millis: None,
            memory_bytes: None,
            disk_bytes: None,
            timeout_seconds: Some(600),
        },
        execution: strategy(),
        volumes: Vec::new(),
        keep_container_on_failure: false,
        image: "python:3.12".to_string(),
        bootstrap_path: None,
        execution_id: ExecutionId::new(),
        workflow_execution_id: None,
        program_files: Vec::new(),
        program_input: None,
        filesystem: None,
    }
}

fn refusal(isolation: &str) -> String {
    let config = config(isolation);
    let Err(RuntimeError::SpawnFailed(sentence)) = config.validate_isolation() else {
        panic!("{isolation} is refused before any instance is spawned");
    };
    assert_eq!(
        config.isolation, isolation,
        "the configured value is kept as it was written"
    );
    sentence
}

#[test]
fn firecracker_is_refused_as_not_yet_implemented() {
    assert_eq!(
        refusal("firecracker"),
        "Firecracker isolation is not yet implemented. Use 'docker' or 'inherit'."
    );
}

#[test]
fn an_unknown_mode_is_told_apart_from_one_not_yet_implemented() {
    assert_eq!(
        refusal("chroot"),
        "Unknown isolation mode 'chroot'. Supported: docker, inherit"
    );
}

#[test]
fn docker_and_inherit_are_accepted() {
    for isolation in ["docker", "inherit"] {
        assert!(
            config(isolation).validate_isolation().is_ok(),
            "{isolation} is accepted"
        );
    }
}
