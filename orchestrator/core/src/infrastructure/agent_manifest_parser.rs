// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Agent Manifest YAML Parser
//!
//! This module provides infrastructure for parsing agent YAML manifests
//! into domain objects, following the K8s-style format defined in MANIFEST_SPEC_V1.md.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Parse external YAML → Domain objects
//! - **Anti-Corruption:** Translates YAML schema to domain model
//!
//! # Manifest Format
//!
//! ```yaml
//! apiVersion: 100monkeys.ai/v1
//! kind: Agent
//! metadata:
//!   name: email-summarizer
//!   version: "1.0.0"
//!   description: "Summarizes emails using AI"
//! spec:
//!   runtime:
//!     language: "python"
//!     version: "3.11"
//!   task:
//!     instruction: "Summarize emails from the last 24 hours"
//!   execution:
//!     mode: "iterative"
//!     max_iterations: 10
//! ```

use crate::domain::agent::*;
use crate::infrastructure::manifest_refusal;
use anyhow::{anyhow, Context, Result};
use std::path::Path;

// ============================================================================
// Parser API
// ============================================================================

pub struct AgentManifestParser;

impl AgentManifestParser {
    /// Parse agent manifest from YAML string
    pub fn parse_yaml(yaml: &str) -> Result<AgentManifest> {
        // A manifest may only recommend a schedule (`spec.default_schedule`);
        // the retired `spec.schedule` is refused, never silently dropped
        // (AEGIS ADR-139 N12).
        let raw: serde_yaml::Value =
            manifest_refusal::yaml_value(yaml).map_err(Self::unreadable)?;
        crate::domain::schedule::refuse_spec_schedule(&raw).map_err(|refusal| anyhow!(refusal))?;
        // Nor is a field `spec.security` does not have (AEGIS ADR-169 D1).
        let security = raw
            .get("spec")
            .and_then(|spec| spec.get("security"))
            .and_then(serde_yaml::Value::as_mapping);
        let named = security
            .into_iter()
            .flat_map(|fields| fields.keys().filter_map(serde_yaml::Value::as_str));
        if let Some(refusal) = unknown_security_field(named) {
            return Err(anyhow!(refusal));
        }
        let mut manifest: AgentManifest =
            manifest_refusal::manifest(raw).map_err(Self::unreadable)?;

        // Filter out empty tool names produced by YAML tool objects with missing name fields
        manifest.spec.tools.retain(|t| !t.is_empty());

        // Validate the parsed manifest
        manifest
            .validate()
            .map_err(|e| anyhow!("Manifest validation failed: {e}"))?;

        Ok(manifest)
    }

    fn unreadable(why: String) -> anyhow::Error {
        anyhow!("Failed to parse YAML manifest: {why}")
    }

    /// Parse an agent manifest for a node whose image generation aliases are
    /// `image_generation_aliases`: as [`Self::parse_yaml`], and refused when
    /// its `spec.runtime.model` names one of them (AEGIS ADR-143 I1).
    pub fn parse_yaml_for_node(
        yaml: &str,
        image_generation_aliases: &[String],
    ) -> Result<AgentManifest> {
        let manifest = Self::parse_yaml(yaml)?;
        Self::refuse_image_model(&manifest, image_generation_aliases)?;
        Ok(manifest)
    }

    /// Refuse a manifest whose `spec.runtime.model` is an image generation
    /// alias: an agent's model must be a language model.
    pub fn refuse_image_model(
        manifest: &AgentManifest,
        image_generation_aliases: &[String],
    ) -> Result<()> {
        let model = &manifest.spec.runtime.model;
        if image_generation_aliases.iter().any(|alias| alias == model) {
            return Err(anyhow!(
                crate::domain::vision::agent_model_generates_images(model)
            ));
        }
        Ok(())
    }

    /// Parse agent manifest from YAML file
    pub fn parse_file<P: AsRef<Path>>(path: P) -> Result<AgentManifest> {
        let yaml = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("Failed to read manifest file: {:?}", path.as_ref()))?;

        Self::parse_yaml(&yaml)
    }

    /// Serialize agent manifest to YAML string
    pub fn to_yaml(manifest: &AgentManifest) -> Result<String> {
        serde_yaml::to_string(manifest).context("Failed to serialize manifest to YAML")
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_minimal_manifest() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "Do something useful"
"#;

        let manifest = AgentManifestParser::parse_yaml(yaml).unwrap();
        assert_eq!(manifest.api_version, "100monkeys.ai/v1");
        assert_eq!(manifest.kind, "Agent");
        assert_eq!(manifest.metadata.name, "test-agent");
        assert_eq!(manifest.spec.runtime.language, Some("python".to_string()));
        assert_eq!(manifest.spec.runtime.version, Some("3.11".to_string()));
    }

    #[test]
    fn test_parse_full_manifest() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: email-summarizer
  version: "1.0.0"
  description: "Summarizes emails using AI"
  labels:
    role: worker
    category: productivity
spec:
  runtime:
    language: python
    version: "3.11"
    entrypoint: main.py
    isolation: docker
  task:
    instruction: |
      Summarize emails from the last 24 hours
    prompt_template: |
      {instruction}
      
      User: {input}
  execution:
    mode: iterative
    max_iterations: 10
    validation:
      - type: exit_code
        expected: 0
        min_score: 1.0
  security:
    network:
      egress:
        - host: imap.gmail.com
          ports: [993]
          protocol: tls
    filesystem:
      read:
        - /data
      write:
        - /data/output
    resources:
      cpu: 1000
      memory: "512Mi"
      disk: "1Gi"
  tools:
    - "mcp:gmail"
  env:
    DEBUG: "true"
"#;

        let manifest = AgentManifestParser::parse_yaml(yaml).unwrap();
        assert_eq!(manifest.metadata.name, "email-summarizer");
        assert_eq!(manifest.spec.runtime.language, Some("python".to_string()));

        // Check task
        let task = manifest.spec.task.as_ref().unwrap();
        assert!(task.instruction.is_some());

        // Check execution
        let execution = manifest.spec.execution.as_ref().unwrap();
        assert_eq!(execution.mode, ExecutionMode::Iterative);
        assert_eq!(execution.max_retries, 10);

        // Check security
        let security = manifest.spec.security.as_ref().unwrap();
        assert_eq!(security.network.egress.len(), 1);
        assert_eq!(security.network.egress[0].ports, vec![993]);
        assert_eq!(security.resources.cpu, 1000);
    }

    #[test]
    fn test_reject_missing_instruction() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
"#;
        let result = AgentManifestParser::parse_yaml(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("non-empty task.instruction"));
    }

    #[test]
    fn test_reject_empty_instruction() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "   "
"#;
        let result = AgentManifestParser::parse_yaml(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("non-empty task.instruction"));
    }

    /// AEGIS ADR-169 D1: registration refuses a field `spec.security` does
    /// not have, so a network written under another name is never taken as
    /// none in silence.
    #[test]
    fn a_field_spec_security_does_not_have_is_refused_naming_it() {
        let manifest = |field: &str| {
            format!(
                r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "Do something useful"
  security:
    {field}:
      egress:
        - host: api.github.com
          ports: [443]
          protocol: tls
"#
            )
        };
        AgentManifestParser::parse_yaml(&manifest("network"))
            .expect("spec.security.network parses");
        let why = AgentManifestParser::parse_yaml(&manifest("network_policy"))
            .expect_err("spec.security.network_policy is refused")
            .to_string();
        assert!(
            why.contains("spec.security.network_policy") && why.contains("spec.security.network,"),
            "{why}"
        );
        let why = AgentManifestParser::parse_yaml(&manifest("firewall"))
            .expect_err("spec.security.firewall is refused")
            .to_string();
        assert!(why.contains("spec.security.firewall"), "{why}");
    }

    /// A refusal says where and what belongs there, and does not repeat what
    /// stands there.
    #[test]
    fn a_value_in_the_wrong_place_is_refused_by_its_place() {
        let manifest = |name: &str| {
            format!(
                "apiVersion: 100monkeys.ai/v1\nkind: Agent\nmetadata:\n  name: {name}\n  version: \"1.0.0\"\nspec:\n  runtime:\n    language: python\n    version: \"3.11\"\n  task:\n    instruction: \"Do it.\"\n"
            )
        };
        AgentManifestParser::parse_yaml(&manifest("agent")).expect("the manifest reads");
        let why = AgentManifestParser::parse_yaml(&manifest("[cornerstone]"))
            .expect_err("a list is no name")
            .to_string();
        assert_eq!(
            why,
            "Failed to parse YAML manifest: metadata.name: a string belongs here, not a list"
        );
        let why = AgentManifestParser::parse_yaml("spec: [cornerstone")
            .expect_err("not YAML")
            .to_string();
        assert!(why.contains("at line "), "{why}");
        assert!(!why.contains("cornerstone"), "{why}");
    }

    #[test]
    fn test_validate_api_version() {
        let yaml = r#"
apiVersion: invalid/v1
kind: Agent
metadata:
  name: test
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
"#;

        let result = AgentManifestParser::parse_yaml(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid apiVersion"));
    }

    #[test]
    fn test_validate_kind() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: WrongKind
metadata:
  name: test
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
"#;

        let result = AgentManifestParser::parse_yaml(yaml);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Invalid kind"));
    }

    #[test]
    fn test_validate_name_format() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: INVALID_NAME
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
"#;

        let result = AgentManifestParser::parse_yaml(yaml);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid metadata.name"));
    }

    #[test]
    fn test_roundtrip_serialization() {
        use std::collections::HashMap;

        let manifest = AgentManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "Agent".to_string(),
            metadata: ManifestMetadata {
                name: "test-agent".to_string(),
                version: "1.0.0".to_string(),
                description: Some("Test agent".to_string()),
                labels: HashMap::new(),
                annotations: HashMap::new(),
            },
            spec: AgentSpec {
                runtime: RuntimeConfig {
                    language: Some("python".to_string()),
                    version: Some("3.11".to_string()),
                    image: None,
                    image_pull_policy: ImagePullPolicy::IfNotPresent,
                    isolation: "docker".to_string(),
                    model: "default".to_string(),
                    temperature: None,
                },
                task: Some(TaskConfig {
                    instruction: Some("Do something useful".to_string()),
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
        };

        // Serialize to YAML
        let yaml = AgentManifestParser::to_yaml(&manifest).unwrap();

        // Parse back
        let parsed = AgentManifestParser::parse_yaml(&yaml).unwrap();

        // Compare
        assert_eq!(parsed.metadata.name, manifest.metadata.name);
        assert_eq!(parsed.spec.runtime.language, manifest.spec.runtime.language);
    }

    /// A manifest whose `spec.execution` omits `mode` reads `iterative`, so
    /// it runs up to its `max_retries`, and so does the default strategy;
    /// only a written `one-shot` runs once.
    #[test]
    fn mode_defaults_to_iterative_when_omitted() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: no-mode
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
  task:
    instruction: "Answer the question."
  execution:
    max_retries: 4
"#;
        let manifest = AgentManifestParser::parse_yaml(yaml).unwrap();
        let execution = manifest.spec.execution.as_ref().unwrap();
        assert_eq!(execution.mode, ExecutionMode::Iterative);
        assert_eq!(execution.max_retries, 4);
        assert_eq!(
            crate::domain::agent::ExecutionStrategy::default().mode,
            ExecutionMode::Iterative
        );
        assert_eq!(ExecutionMode::default(), ExecutionMode::Iterative);
    }
}
