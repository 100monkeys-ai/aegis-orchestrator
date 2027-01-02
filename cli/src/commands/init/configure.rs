// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Node configuration step of `aegis init`.
//!
//! Prompts the user for node name, working directory, and LLM API key (when a
//! cloud provider was selected). Renders the `aegis-config.yaml` and `.env`
//! from templates and writes them to disk.
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** configure step inside the `aegis init` wizard

use std::path::{Path, PathBuf};

use aegis_orchestrator_core::domain::secrets::{SensitiveString, SensitiveUrl};
use anyhow::{Context, Result};
use colored::Colorize;
use dialoguer::{Confirm, Input, Password};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::rand_core::OsRng;
use rsa::RsaPrivateKey;
use uuid::Uuid;

use super::components::{LlmChoice, SelectedComponents};
use super::download::publish_node_ports;
use crate::commands::private_file::write_private;

/// The resolved configuration values collected during the wizard.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub node_name: String,
    pub node_id: String,
    /// Ollama model alias (e.g. "llama3.2:latest")
    pub ollama_model: String,
    /// Cloud LLM API key (None when Ollama is selected).
    ///
    /// Wrapped in [`SensitiveString`] so it is auto-redacted by `Debug` /
    /// `Display` (security audit 002 §4.30 — prevent
    /// `tracing::debug!("{:?}", cfg)` from leaking the credential).
    pub api_key: Option<SensitiveString>,
    /// The working directory where stack files will be written
    pub working_dir: PathBuf,
    /// Gemini model alias if Gemini is the primary provider
    pub gemini_model: Option<String>,
    /// Endpoint if an OpenAI-compatible provider is selected
    pub openai_compatible_endpoint: Option<String>,
    /// Model alias if an OpenAI-compatible provider is selected
    pub openai_compatible_model: Option<String>,
    /// Extended init settings collected via advanced walkthrough
    pub advanced: AdvancedConfig,
}

/// Expanded node/env settings for advanced init walkthrough.
#[derive(Debug, Clone)]
pub struct AdvancedConfig {
    pub node_type: String,
    pub bind_address: String,
    pub api_port: u16,
    pub log_level: String,
    pub docker_network: String,
    pub orchestrator_url: String,
    pub nfs_host: String,
    /// May carry the database password; prints redacted.
    pub database_url: SensitiveUrl,
    pub keep_container: bool,
    pub enable_lmstudio: bool,
    pub lmstudio_endpoint: String,
    pub lmstudio_smart_model: String,
    pub lmstudio_judge_model: String,
    pub enable_anthropic_extra: bool,
    /// Wrapped to auto-redact in `Debug` (security audit 002 §4.30).
    pub anthropic_api_key: SensitiveString,
    pub anthropic_smart_model: String,
    pub anthropic_judge_model: String,
    pub enable_gemini: bool,
    pub gemini_endpoint: String,
    /// Wrapped to auto-redact in `Debug` (security audit 002 §4.30).
    pub gemini_api_key: SensitiveString,
    pub gemini_smart_model: String,
    pub gemini_judge_model: String,
    pub enable_otlp_logging: bool,
    pub otlp_endpoint: String,
    pub otlp_protocol: String,
    pub otlp_min_level: String,
    pub otlp_service_name: String,
    pub enable_metrics: bool,
    pub metrics_port: u16,
    pub metrics_path: String,
    pub enable_cluster: bool,
    pub cluster_role: String,
    pub cluster_grpc_port: u16,
    pub cluster_controller_endpoint: String,
    /// Wrapped to auto-redact in `Debug` (security audit 002 §4.30).
    pub cluster_token: SensitiveString,
    /// What the node lends to workflow steps. With `0` in either, the file
    /// names no amount and the node reads its machine.
    pub cpu_cores: u32,
    pub memory_gb: u32,
    pub disk_gb: u32,
    pub gpu_count: u32,
    pub vram_gb: u32,
}

/// Drives the interactive configuration step.
pub struct ConfigWizard {
    yes: bool,
    dir: PathBuf,
    advanced_override: Option<bool>,
}

impl ConfigWizard {
    pub fn new(yes: bool, dir: PathBuf, advanced_override: Option<bool>) -> Self {
        Self {
            yes,
            dir,
            advanced_override,
        }
    }

    /// Run the configuration step.
    ///
    /// Returns the `NodeConfig` and also writes `aegis-config.yaml`, `.env`,
    /// and `runtime-registry.yaml` to the working directory.
    pub fn configure(
        &self,
        tag: &str,
        components: &SelectedComponents,
        compose_content: &str,
        runtime_registry_content: &str,
        seal_gateway_config_content: &str,
    ) -> Result<NodeConfig> {
        println!();
        println!("{}", "Configure your AEGIS node:".bold());

        let working_dir = expand_tilde(&self.dir);

        let node_name: String = if self.yes {
            "my-aegis-node".to_string()
        } else {
            Input::new()
                .with_prompt("Node name")
                .default("my-aegis-node".to_string())
                .interact_text()?
        };

        let node_id = Uuid::new_v4().to_string();

        let ollama_model: String = if components.ollama_llm {
            if self.yes {
                "llama3.2:latest".to_string()
            } else {
                Input::new()
                    .with_prompt("Ollama model")
                    .default("llama3.2:latest".to_string())
                    .interact_text()?
            }
        } else {
            String::new()
        };

        let mut gemini_model = None;
        let mut openai_compatible_endpoint = None;
        let mut openai_compatible_model = None;

        let api_key: Option<String> = match &components.llm {
            LlmChoice::Ollama => None,
            LlmChoice::OpenAI => {
                if self.yes {
                    println!(
                        "  {} No OpenAI API key provided in --yes mode. Set OPENAI_API_KEY in .env.",
                        "⚠".yellow()
                    );
                    None
                } else {
                    let key: String = Password::new()
                        .with_prompt("OpenAI API key (sk-...)")
                        .interact()?;
                    Some(key)
                }
            }
            LlmChoice::Anthropic => {
                if self.yes {
                    println!(
                        "  {} No Anthropic API key provided in --yes mode. Set ANTHROPIC_API_KEY in .env.",
                        "⚠".yellow()
                    );
                    None
                } else {
                    let key: String = Password::new()
                        .with_prompt("Anthropic API key (sk-ant-...)")
                        .interact()?;
                    Some(key)
                }
            }
            LlmChoice::Gemini => {
                if self.yes {
                    println!(
                        "  {} No Gemini API key provided in --yes mode. Set GEMINI_API_KEY in .env.",
                        "⚠".yellow()
                    );
                    gemini_model = Some("gemini-2.5-flash".to_string());
                    None
                } else {
                    let key: String = Password::new().with_prompt("Gemini API key").interact()?;
                    let model: String = Input::new()
                        .with_prompt("Gemini model")
                        .default("gemini-2.5-flash".to_string())
                        .interact_text()?;
                    gemini_model = Some(model);
                    Some(key)
                }
            }
            LlmChoice::OpenAICompatible => {
                if self.yes {
                    println!(
                        "  {} No endpoint/key provided for OpenAI-compatible provider in --yes mode.",
                        "⚠".yellow()
                    );
                    openai_compatible_endpoint =
                        Some("http://host.docker.internal:1234/v1".to_string());
                    openai_compatible_model = Some("google/gemma-3-4b".to_string());
                    None
                } else {
                    let endpoint: String = Input::new()
                        .with_prompt("OpenAI-compatible Endpoint URL")
                        .default("http://host.docker.internal:1234/v1".to_string())
                        .interact_text()?;
                    let model: String = Input::new()
                        .with_prompt("Model Name")
                        .default("google/gemma-3-4b".to_string())
                        .interact_text()?;
                    let key: String = Password::new()
                        .with_prompt("API key (optional, press Enter to skip)")
                        .allow_empty_password(true)
                        .interact()?;

                    openai_compatible_endpoint = Some(endpoint);
                    openai_compatible_model = Some(model);

                    if key.is_empty() {
                        None
                    } else {
                        Some(key)
                    }
                }
            }
        };

        let advanced = self.collect_advanced_config(components)?;

        let node_config = NodeConfig {
            node_name,
            node_id,
            ollama_model,
            api_key: api_key.map(SensitiveString::new),
            working_dir: working_dir.clone(),
            gemini_model,
            openai_compatible_endpoint,
            openai_compatible_model,
            advanced,
        };

        let config_path = working_dir.join("aegis-config.yaml");
        let env_path = working_dir.join(".env");
        let compose_path = working_dir.join("docker-compose.yml");
        let runtime_registry_path = working_dir.join("runtime-registry.yaml");
        let seal_gateway_config_path = working_dir.join("seal-gateway-config.yaml");

        // Check for existing config *before* writing anything.
        if config_path.exists() && !self.yes {
            let overwrite = Confirm::new()
                .with_prompt(format!(
                    "{} already exists. Overwrite?",
                    config_path.display()
                ))
                .default(false)
                .interact()?;
            if !overwrite {
                println!("  Skipping file write — keeping existing configuration.");
                return Ok(node_config);
            }
        }

        // Write files
        std::fs::create_dir_all(&working_dir)
            .with_context(|| format!("Failed to create directory {}", working_dir.display()))?;
        ensure_local_volumes_dir_permissions(&working_dir)?;
        ensure_generated_artifacts_dir_permissions(&working_dir)?;

        let aegis_config_content = self.render_aegis_config(&node_config, components, tag);
        let env_content = self.render_env(&node_config, components)?;

        let advanced = &node_config.advanced;
        let compose_content = publish_node_ports(
            compose_content,
            advanced.enable_metrics.then_some(advanced.metrics_port),
            advanced
                .enable_cluster
                .then_some(advanced.cluster_grpc_port),
        );

        std::fs::write(&config_path, &aegis_config_content)
            .with_context(|| format!("Failed to write {}", config_path.display()))?;
        ignore_env_file(&working_dir)?;
        write_private(&env_path, &env_content)?;
        std::fs::write(&compose_path, compose_content)
            .with_context(|| format!("Failed to write {}", compose_path.display()))?;
        std::fs::write(&runtime_registry_path, runtime_registry_content)
            .with_context(|| format!("Failed to write {}", runtime_registry_path.display()))?;
        std::fs::write(&seal_gateway_config_path, seal_gateway_config_content)
            .with_context(|| format!("Failed to write {}", seal_gateway_config_path.display()))?;

        println!("  {} {}", "✓".green(), config_path.display());
        println!(
            "  {} {} (holds this stack's signing key and your API keys: only you can read it, so keep it out of git and shared backups)",
            "✓".green(),
            env_path.display()
        );
        println!("  {} {}", "✓".green(), compose_path.display());
        println!("  {} {}", "✓".green(), runtime_registry_path.display());
        println!("  {} {}", "✓".green(), seal_gateway_config_path.display());

        Ok(node_config)
    }

    fn collect_advanced_config(&self, components: &SelectedComponents) -> Result<AdvancedConfig> {
        // Audit 002 §4.27: default bind is loopback. Operators must explicitly
        // change this AND configure TLS to expose the daemon externally. The
        // stack's compose file opens it inside the runtime's container only
        // (AEGIS_HOST), and publishes each port on the host's loopback.
        let defaults = AdvancedConfig {
            node_type: "hybrid".to_string(),
            bind_address: "127.0.0.1".to_string(),
            api_port: 8088,
            log_level: "info".to_string(),
            docker_network: "aegis-network".to_string(),
            orchestrator_url: "http://aegis-runtime:8088".to_string(),
            nfs_host: "127.0.0.1".to_string(),
            database_url: SensitiveUrl::new("postgresql://aegis:aegis@postgres:5432/aegis"),

            keep_container: false,
            enable_lmstudio: false,
            lmstudio_endpoint: "http://host.docker.internal:1234/v1".to_string(),
            lmstudio_smart_model: "google/gemma-3-4b".to_string(),
            lmstudio_judge_model: "google/gemma-3-4b".to_string(),
            enable_anthropic_extra: false,
            anthropic_api_key: SensitiveString::new(""),
            anthropic_smart_model: "claude-sonnet-4-5".to_string(),
            anthropic_judge_model: "claude-sonnet-4-5".to_string(),
            enable_gemini: false,
            // Use Gemini's OpenAI-compatible endpoint by default. This mirrors the
            // default used in the test fixtures and is intentional so that
            // Gemini can be treated as an OpenAI-style provider; update both places
            // together if this default ever changes.
            gemini_endpoint: "https://generativelanguage.googleapis.com/v1beta/openai".to_string(),
            gemini_api_key: SensitiveString::new(""),
            gemini_smart_model: "gemini-2.5-flash".to_string(),
            gemini_judge_model: "gemini-2.5-pro".to_string(),
            enable_otlp_logging: components.observability,
            otlp_endpoint: if components.observability {
                "http://jaeger:4317".to_string()
            } else {
                "http://localhost:4317".to_string()
            },
            otlp_protocol: "grpc".to_string(),
            otlp_min_level: "info".to_string(),
            otlp_service_name: "aegis-orchestrator".to_string(),
            enable_metrics: true,
            metrics_port: 9091,
            metrics_path: "/metrics".to_string(),
            enable_cluster: false,
            cluster_role: "hybrid".to_string(),
            cluster_grpc_port: 50056,
            cluster_controller_endpoint: "https://aegis-controller.example.com:50056".to_string(),
            cluster_token: SensitiveString::new("env:AEGIS_CLUSTER_TOKEN"),
            cpu_cores: 0,
            memory_gb: 0,
            disk_gb: 100,
            gpu_count: 0,
            vram_gb: 0,
        };

        if self.yes {
            return Ok(defaults);
        }

        let advanced = match self.advanced_override {
            Some(value) => value,
            None => Confirm::new()
                .with_prompt("Run advanced configuration walkthrough?")
                .default(false)
                .interact()?,
        };
        if !advanced {
            return Ok(defaults);
        }

        println!();
        println!("{}", "Advanced configuration:".bold());

        let enable_lmstudio = Confirm::new()
            .with_prompt("Enable LM Studio provider?")
            .default(defaults.enable_lmstudio)
            .interact()?;
        let enable_anthropic_extra = Confirm::new()
            .with_prompt("Enable Anthropic provider in addition to base LLM choice?")
            .default(defaults.enable_anthropic_extra)
            .interact()?;
        let enable_gemini = Confirm::new()
            .with_prompt("Enable Gemini provider (OpenAI-compatible endpoint)?")
            .default(defaults.enable_gemini)
            .interact()?;
        let enable_otlp_logging = Confirm::new()
            .with_prompt("Enable external OTLP logging?")
            .default(defaults.enable_otlp_logging)
            .interact()?;
        let enable_metrics = Confirm::new()
            .with_prompt("Enable Prometheus metrics endpoint?")
            .default(defaults.enable_metrics)
            .interact()?;
        let enable_cluster = Confirm::new()
            .with_prompt("Enable clustering?")
            .default(defaults.enable_cluster)
            .interact()?;

        Ok(AdvancedConfig {
            node_type: Input::new()
                .with_prompt("Node type")
                .default(defaults.node_type.clone())
                .interact_text()?,
            bind_address: Input::new()
                .with_prompt("API bind address")
                .default(defaults.bind_address.clone())
                .interact_text()?,
            api_port: Input::new()
                .with_prompt("API port")
                .default(defaults.api_port)
                .interact_text()?,
            log_level: Input::new()
                .with_prompt("Log level (trace/debug/info/warn/error)")
                .default(defaults.log_level.clone())
                .interact_text()?,
            docker_network: Input::new()
                .with_prompt("AEGIS_CONTAINER_NETWORK")
                .default(defaults.docker_network.clone())
                .interact_text()?,
            orchestrator_url: Input::new()
                .with_prompt("AEGIS_ORCHESTRATOR_URL")
                .default(defaults.orchestrator_url.clone())
                .interact_text()?,
            nfs_host: Input::new()
                .with_prompt("AEGIS_NFS_HOST")
                .default(defaults.nfs_host.clone())
                .interact_text()?,
            database_url: SensitiveUrl::new(
                Input::<String>::new()
                    .with_prompt("AEGIS_DATABASE_URL")
                    .default(defaults.database_url.expose().to_string())
                    .interact_text()?,
            ),
            keep_container: Confirm::new()
                .with_prompt("Set AEGIS_KEEP_CONTAINER=true for debugging?")
                .default(defaults.keep_container)
                .interact()?,
            enable_lmstudio,
            lmstudio_endpoint: if enable_lmstudio {
                Input::new()
                    .with_prompt("LM Studio endpoint")
                    .default(defaults.lmstudio_endpoint.clone())
                    .interact_text()?
            } else {
                defaults.lmstudio_endpoint.clone()
            },
            lmstudio_smart_model: if enable_lmstudio {
                Input::new()
                    .with_prompt("LM Studio smart model")
                    .default(defaults.lmstudio_smart_model.clone())
                    .interact_text()?
            } else {
                defaults.lmstudio_smart_model.clone()
            },
            lmstudio_judge_model: if enable_lmstudio {
                Input::new()
                    .with_prompt("LM Studio judge model")
                    .default(defaults.lmstudio_judge_model.clone())
                    .interact_text()?
            } else {
                defaults.lmstudio_judge_model.clone()
            },
            enable_anthropic_extra,
            anthropic_api_key: if enable_anthropic_extra {
                let s: String = Password::new()
                    .with_prompt("ANTHROPIC_API_KEY (optional; blank to set later)")
                    .allow_empty_password(true)
                    .interact()?;
                SensitiveString::new(s)
            } else {
                SensitiveString::new("")
            },
            anthropic_smart_model: if enable_anthropic_extra {
                Input::new()
                    .with_prompt("Anthropic smart model")
                    .default(defaults.anthropic_smart_model.clone())
                    .interact_text()?
            } else {
                defaults.anthropic_smart_model.clone()
            },
            anthropic_judge_model: if enable_anthropic_extra {
                Input::new()
                    .with_prompt("Anthropic judge model")
                    .default(defaults.anthropic_judge_model.clone())
                    .interact_text()?
            } else {
                defaults.anthropic_judge_model.clone()
            },
            enable_gemini,
            gemini_endpoint: if enable_gemini {
                Input::new()
                    .with_prompt("Gemini endpoint")
                    .default(defaults.gemini_endpoint.clone())
                    .interact_text()?
            } else {
                defaults.gemini_endpoint.clone()
            },
            gemini_api_key: if enable_gemini {
                let s: String = Password::new()
                    .with_prompt("GEMINI_API_KEY (optional; blank to set later)")
                    .allow_empty_password(true)
                    .interact()?;
                SensitiveString::new(s)
            } else {
                SensitiveString::new("")
            },
            gemini_smart_model: if enable_gemini {
                Input::new()
                    .with_prompt("Gemini smart model")
                    .default(defaults.gemini_smart_model.clone())
                    .interact_text()?
            } else {
                defaults.gemini_smart_model.clone()
            },
            gemini_judge_model: if enable_gemini {
                Input::new()
                    .with_prompt("Gemini judge model")
                    .default(defaults.gemini_judge_model.clone())
                    .interact_text()?
            } else {
                defaults.gemini_judge_model.clone()
            },
            enable_otlp_logging,
            otlp_endpoint: if enable_otlp_logging {
                Input::new()
                    .with_prompt("OTLP collector endpoint")
                    .default(defaults.otlp_endpoint.clone())
                    .interact_text()?
            } else {
                defaults.otlp_endpoint.clone()
            },
            otlp_protocol: if enable_otlp_logging {
                Input::new()
                    .with_prompt("OTLP protocol (grpc/http)")
                    .default(defaults.otlp_protocol.clone())
                    .interact_text()?
            } else {
                defaults.otlp_protocol.clone()
            },
            otlp_min_level: if enable_otlp_logging {
                Input::new()
                    .with_prompt("Minimum OTLP log level")
                    .default(defaults.otlp_min_level.clone())
                    .interact_text()?
            } else {
                defaults.otlp_min_level.clone()
            },
            otlp_service_name: if enable_otlp_logging {
                Input::new()
                    .with_prompt("OTLP service name")
                    .default(defaults.otlp_service_name.clone())
                    .interact_text()?
            } else {
                defaults.otlp_service_name.clone()
            },
            enable_metrics,
            metrics_port: if enable_metrics {
                Input::new()
                    .with_prompt("Metrics port")
                    .default(defaults.metrics_port)
                    .interact_text()?
            } else {
                defaults.metrics_port
            },
            metrics_path: if enable_metrics {
                Input::new()
                    .with_prompt("Metrics path")
                    .default(defaults.metrics_path.clone())
                    .interact_text()?
            } else {
                defaults.metrics_path.clone()
            },
            enable_cluster,
            cluster_role: if enable_cluster {
                Input::new()
                    .with_prompt("Cluster role (controller/worker/hybrid)")
                    .default(defaults.cluster_role.clone())
                    .interact_text()?
            } else {
                defaults.cluster_role.clone()
            },
            cluster_grpc_port: if enable_cluster {
                Input::new()
                    .with_prompt("Cluster gRPC port")
                    .default(defaults.cluster_grpc_port)
                    .interact_text()?
            } else {
                defaults.cluster_grpc_port
            },
            cluster_controller_endpoint: if enable_cluster {
                Input::new()
                    .with_prompt("Cluster controller endpoint")
                    .default(defaults.cluster_controller_endpoint.clone())
                    .interact_text()?
            } else {
                defaults.cluster_controller_endpoint.clone()
            },
            cluster_token: if enable_cluster {
                let s: String = Input::new()
                    .with_prompt("Cluster bootstrap token")
                    .default(defaults.cluster_token.expose().to_string())
                    .interact_text()?;
                SensitiveString::new(s)
            } else {
                defaults.cluster_token.clone()
            },
            cpu_cores: Input::new()
                .with_prompt("CPU cores to lend to workflow steps (0: what this machine can spare)")
                .default(defaults.cpu_cores)
                .interact_text()?,
            memory_gb: Input::new()
                .with_prompt(
                    "Memory in GB to lend to workflow steps (0: what this machine can spare)",
                )
                .default(defaults.memory_gb)
                .interact_text()?,
            disk_gb: Input::new()
                .with_prompt("Disk (GB)")
                .default(defaults.disk_gb)
                .interact_text()?,
            gpu_count: Input::new()
                .with_prompt("GPU count")
                .default(defaults.gpu_count)
                .interact_text()?,
            vram_gb: Input::new()
                .with_prompt("VRAM (GB)")
                .default(defaults.vram_gb)
                .interact_text()?,
        })
    }

    /// Render the `aegis-config.yaml` content from collected inputs.
    pub fn render_aegis_config(
        &self,
        config: &NodeConfig,
        components: &SelectedComponents,
        tag: &str,
    ) -> String {
        let (base_provider_section, default_provider, strategy) = match &components.llm {
            LlmChoice::Ollama => (
                format!(
                    r#"    - name: "local"
      type: "ollama"
      endpoint: "http://ollama:11434"
      enabled: true
      models:
        - alias: "default"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "smart"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "tool-judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
"#,
                    model = config.ollama_model
                ),
                "local",
                "prefer-local",
            ),
            LlmChoice::OpenAI => (
                r#"    - name: "openai"
      type: "openai"
      endpoint: "https://api.openai.com/v1"
      enabled: true
      api_key: "env:OPENAI_API_KEY"
      models:
        - alias: "default"
          model: "gpt-4o"
          capabilities: ["code", "reasoning"]
          context_window: 128000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.005
        - alias: "smart"
          model: "gpt-4o"
          capabilities: ["code", "reasoning"]
          context_window: 128000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.005
        - alias: "judge"
          model: "gpt-4o"
          capabilities: ["reasoning"]
          context_window: 128000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.005
        - alias: "tool-judge"
          model: "gpt-4o"
          capabilities: ["reasoning"]
          context_window: 128000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.005
"#
                .to_string(),
                "openai",
                "prefer-cloud",
            ),
            LlmChoice::Anthropic => (
                r#"    - name: "anthropic"
      type: "anthropic"
      endpoint: "https://api.anthropic.com/v1"
      enabled: true
      api_key: "env:ANTHROPIC_API_KEY"
      models:
        - alias: "default"
          model: "claude-haiku-4-5"
          capabilities: ["code", "reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0008
        - alias: "smart"
          model: "claude-sonnet-4-5"
          capabilities: ["code", "reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
        - alias: "judge"
          model: "claude-sonnet-4-5"
          capabilities: ["reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
        - alias: "tool-judge"
          model: "claude-sonnet-4-5"
          capabilities: ["reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
"#
                .to_string(),
                "anthropic",
                "prefer-cloud",
            ),
            LlmChoice::Gemini => (
                format!(
                    r#"    - name: "gemini"
      type: "gemini"
      endpoint: "https://generativelanguage.googleapis.com/v1beta/openai"
      enabled: true
      api_key: "env:GEMINI_API_KEY"
      models:
        - alias: "default"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
        - alias: "smart"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
        - alias: "judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
        - alias: "tool-judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
"#,
                    model = config.gemini_model.as_deref().unwrap_or("gemini-2.5-flash")
                ),
                "gemini",
                "prefer-cloud",
            ),
            LlmChoice::OpenAICompatible => (
                format!(
                    r#"    - name: "openai-compatible"
      type: "openai-compatible"
      endpoint: "{endpoint}"
      enabled: true
      api_key: "env:OPENAI_COMPATIBLE_API_KEY"
      models:
        - alias: "default"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "smart"
          model: "{model}"
          capabilities: ["code", "reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "tool-judge"
          model: "{model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
"#,
                    endpoint = config
                        .openai_compatible_endpoint
                        .as_deref()
                        .unwrap_or("http://host.docker.internal:1234/v1"),
                    model = config
                        .openai_compatible_model
                        .as_deref()
                        .unwrap_or("google/gemma-3-4b")
                ),
                "openai-compatible",
                "prefer-local",
            ),
        };
        let extra_lmstudio_section = if config.advanced.enable_lmstudio {
            format!(
                r#"
    - name: "lmstudio"
      type: "openai-compatible"
      endpoint: "{endpoint}"
      enabled: true
      models:
        - alias: "smart"
          model: "{smart_model}"
          capabilities: ["code", "reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
        - alias: "tool-judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 8192
          attempt_timeout_secs: 600
          cost_per_1k_tokens: 0.0
"#,
                endpoint = config.advanced.lmstudio_endpoint,
                smart_model = config.advanced.lmstudio_smart_model,
                judge_model = config.advanced.lmstudio_judge_model,
            )
        } else {
            String::new()
        };
        let extra_anthropic_section = if config.advanced.enable_anthropic_extra
            && !matches!(components.llm, LlmChoice::Anthropic)
        {
            format!(
                r#"
    - name: "anthropic-extra"
      type: "anthropic"
      endpoint: "https://api.anthropic.com/v1"
      enabled: true
      api_key: "env:ANTHROPIC_API_KEY"
      models:
        - alias: "smart"
          model: "{smart_model}"
          capabilities: ["code", "reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
        - alias: "judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
        - alias: "tool-judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 200000
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.003
"#,
                smart_model = config.advanced.anthropic_smart_model,
                judge_model = config.advanced.anthropic_judge_model,
            )
        } else {
            String::new()
        };
        let extra_gemini_section = if config.advanced.enable_gemini {
            format!(
                r#"
    - name: "gemini"
      type: "gemini"
      endpoint: "{endpoint}"
      enabled: true
      api_key: "env:GEMINI_API_KEY"
      models:
        - alias: "smart"
          model: "{smart_model}"
          capabilities: ["code", "reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
        - alias: "judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
        - alias: "tool-judge"
          model: "{judge_model}"
          capabilities: ["reasoning"]
          context_window: 1048576
          attempt_timeout_secs: 190
          cost_per_1k_tokens: 0.0
"#,
                endpoint = config.advanced.gemini_endpoint,
                smart_model = config.advanced.gemini_smart_model,
                judge_model = config.advanced.gemini_judge_model,
            )
        } else {
            String::new()
        };
        let llm_section = format!(
            r#"  llm_providers:
{base_provider_section}{extra_lmstudio_section}{extra_anthropic_section}{extra_gemini_section}

  llm_selection:
    strategy: "{strategy}"
    default_provider: "{default_provider}"
    max_retries: 3
    retry_delay_ms: 1000
"#,
        );

        let database_section = r#"
  database:
    url: "env:AEGIS_DATABASE_URL"
    max_connections: 5
    connect_timeout_seconds: 5
"#;

        let builtin_dispatchers_section = r#"
  builtin_dispatchers:
    - name: "cmd.run"
      enabled: true
      description: "Executes a shell command inside the agent's ephemeral container environment."
      capabilities:
        - name: "cmd.run"
    - name: "fs.read"
      enabled: true
      description: "Read the contents of a file at the given POSIX path."
      capabilities:
        - name: "fs.read"
          skip_judge: true
    - name: "fs.write"
      enabled: true
      description: "Write content to a file at the given POSIX path."
      capabilities:
        - name: "fs.write"
    - name: "fs.list"
      enabled: true
      description: "List the contents of a directory."
      capabilities:
        - name: "fs.list"
          skip_judge: true
    - name: "fs.create_dir"
      enabled: true
      description: "Creates a new directory along with any necessary parent directories."
      capabilities:
        - name: "fs.create_dir"
    - name: "fs.delete"
      enabled: true
      description: "Deletes a file or directory."
      capabilities:
        - name: "fs.delete"
    - name: "fs.edit"
      enabled: true
      description: "Performs an exact string replacement in a file."
      capabilities:
        - name: "fs.edit"
    - name: "fs.multi_edit"
      enabled: true
      description: "Performs multiple sequential string replacements in a file."
      capabilities:
        - name: "fs.multi_edit"
    - name: "fs.grep"
      enabled: true
      description: "Recursively searches for a regex pattern within files in a given directory."
      capabilities:
        - name: "fs.grep"
          skip_judge: true
    - name: "fs.glob"
      enabled: true
      description: "Recursively matches files against a glob pattern."
      capabilities:
        - name: "fs.glob"
          skip_judge: true
    - name: "web.search"
      enabled: true
      description: "Performs an internet search query."
      capabilities:
        - name: "web.search"
          skip_judge: true
    - name: "web.fetch"
      enabled: true
      description: "Fetches content from a URL, optionally converting HTML to Markdown."
      capabilities:
        - name: "web.fetch"
          skip_judge: true
    - name: "aegis.schema.get"
      enabled: true
      description: "Returns the canonical JSON Schema for a manifest kind (agent or workflow)."
      capabilities:
        - name: "aegis.schema.get"
          skip_judge: true
    - name: "aegis.schema.validate"
      enabled: true
      description: "Validates a manifest YAML string against its canonical JSON Schema."
      capabilities:
        - name: "aegis.schema.validate"
          skip_judge: true
    - name: "aegis.agent.create"
      enabled: true
      description: "Parses, validates, and deploys an Agent manifest."
      capabilities:
        - name: "aegis.agent.create"
    - name: "aegis.agent.list"
      enabled: true
      description: "Lists currently deployed agents and metadata."
      capabilities:
        - name: "aegis.agent.list"
          skip_judge: true
    - name: "aegis.workflow.create"
      enabled: true
      description: "Performs strict deterministic + semantic workflow validation and registers the workflow on pass."
      capabilities:
        - name: "aegis.workflow.create"
    - name: "aegis.agent.update"
      enabled: true
      description: "Updates an existing Agent manifest in the registry."
      capabilities:
        - name: "aegis.agent.update"
    - name: "aegis.agent.export"
      enabled: true
      description: "Exports an Agent manifest by name."
      capabilities:
        - name: "aegis.agent.export"
          skip_judge: true
    - name: "aegis.agent.generate"
      enabled: true
      description: "Generates an Agent manifest from a natural-language intent."
      capabilities:
        - name: "aegis.agent.generate"
    - name: "aegis.workflow.list"
      enabled: true
      description: "Lists currently registered workflows and metadata."
      capabilities:
        - name: "aegis.workflow.list"
          skip_judge: true
    - name: "aegis.workflow.update"
      enabled: true
      description: "Updates an existing Workflow manifest in the registry."
      capabilities:
        - name: "aegis.workflow.update"
    - name: "aegis.workflow.export"
      enabled: true
      description: "Exports a Workflow manifest by name."
      capabilities:
        - name: "aegis.workflow.export"
          skip_judge: true
    - name: "aegis.workflow.run"
      enabled: true
      description: "Executes a registered workflow by name with optional input parameters."
      capabilities:
        - name: "aegis.workflow.run"
    - name: "aegis.workflow.generate"
      enabled: true
      description: "Generates a Workflow manifest from a natural-language objective."
      capabilities:
        - name: "aegis.workflow.generate"
    - name: "aegis.task.execute"
      enabled: true
      description: "Starts a new agent execution (task) by agent UUID or name."
      capabilities:
        - name: "aegis.task.execute"
    - name: "aegis.task.status"
      enabled: true
      description: "Returns the current status and output of an execution by UUID."
      capabilities:
        - name: "aegis.task.status"
          skip_judge: true
    - name: "aegis.task.list"
      enabled: true
      description: "Lists recent executions, optionally filtered by agent."
      capabilities:
        - name: "aegis.task.list"
          skip_judge: true
    - name: "aegis.task.cancel"
      enabled: true
      description: "Cancels an active agent execution by UUID."
      capabilities:
        - name: "aegis.task.cancel"
    - name: "aegis.task.remove"
      enabled: true
      description: "Removes a completed or failed execution record by UUID."
      capabilities:
        - name: "aegis.task.remove"
    - name: "aegis.task.logs"
      enabled: true
      description: "Returns paginated execution events for a task by UUID."
      capabilities:
        - name: "aegis.task.logs"
          skip_judge: true
    - name: "aegis.system.info"
      enabled: true
      description: "Returns system version, status, and capabilities."
      capabilities:
        - name: "aegis.system.info"
          skip_judge: true
    - name: "aegis.system.config"
      enabled: true
      description: "Returns the current node configuration."
      capabilities:
        - name: "aegis.system.config"
          skip_judge: true
"#;

        let temporal_section = if components.temporal {
            r#"
  temporal:
    address: "temporal:7233"
    worker_http_endpoint: "http://temporal-worker:3000"
    namespace: "default"
    task_queue: "aegis-agents"
    max_connection_retries: 30
"#
        } else {
            ""
        };

        let storage_section = if components.storage {
            r#"
  storage:
    backend: "seaweedfs"
    seaweedfs:
      filer_url: "http://seaweedfs-filer:8888"
    git:
      step_network: "env:AEGIS_CONTAINER_NETWORK"
"#
        } else {
            r#"
  storage:
    backend: "local_host"
    local_host:
      mount_point: "/tmp/aegis-volumes"
    git:
      step_network: "env:AEGIS_CONTAINER_NETWORK"
"#
        };
        let seal_gateway_section = if components.seal_gateway {
            r#"
  seal_gateway:
    url: "env:SEAL_GATEWAY_URL"
"#
        } else {
            ""
        };

        let otlp_section = if config.advanced.enable_otlp_logging {
            format!(
                r#"
      otlp_endpoint: "env:AEGIS_OTLP_ENDPOINT"
      otlp_protocol: "{protocol}"
      min_level: "{min_level}"
      service_name: "{service_name}"
      batch:
        max_queue_size: 2048
        scheduled_delay_ms: 5000
        max_export_batch_size: 512
        export_timeout_ms: 10000
      tls:
        verify: true"#,
                protocol = config.advanced.otlp_protocol,
                min_level = config.advanced.otlp_min_level,
                service_name = config.advanced.otlp_service_name,
            )
        } else {
            String::new()
        };

        let metrics_section = if config.advanced.enable_metrics {
            format!(
                r#"
    metrics:
      enabled: true
      # Inside the container; its port is published on the host's 127.0.0.1.
      bind_address: "0.0.0.0"
      port: {port}
      path: "{path}""#,
                port = config.advanced.metrics_port,
                path = config.advanced.metrics_path,
            )
        } else {
            String::new()
        };

        let cluster_section = if config.advanced.enable_cluster {
            format!(
                r#"
  cluster:
    enabled: true
    role: "{role}"
    cluster_grpc_port: {port}
    controller:
      endpoint: "{endpoint}"
      token: "{token}"
    tls:
      ca_cert: "/etc/aegis/certs/ca.crt"
      cert_path: "/etc/aegis/certs/node.crt"
      key_path: "/etc/aegis/certs/node.key""#,
                role = config.advanced.cluster_role,
                port = config.advanced.cluster_grpc_port,
                endpoint = config.advanced.cluster_controller_endpoint,
                token = config.advanced.cluster_token.expose(),
            )
        } else {
            String::new()
        };

        // Without an amount, core reads the machine when it starts and keeps a
        // reserve (AEGIS ADR-152, Update `steps-by-size-2026-12-23`).
        let lent_section = match (config.advanced.cpu_cores, config.advanced.memory_gb) {
            (0, _) | (_, 0) => String::new(),
            (cpus, gib) => format!("\n      cpu_cores: {cpus}\n      memory_gb: {gib}"),
        };

        format!(
            r#"# AEGIS Agent Host — node configuration
# Generated by `aegis init`
#
# apiVersion / kind follow the Kubernetes-style manifest convention (ADR-002).
apiVersion: 100monkeys.ai/v1
kind: NodeConfig

metadata:
  name: "{node_name}"
  version: "1.0.0"

spec:
  node:
    id: "{node_id}"
    type: "{node_type}"
    # cpu_cores and memory_gb: what this node lends to workflow steps. Without
    # them it lends what the machine can spare when it starts.
    resources:{lent_section}
      disk_gb: {disk_gb}
      gpu_count: {gpu_count}
      vram_gb: {vram_gb}

  image_tag: "{image_tag}"
  max_execution_list_limit: {max_execution_list_limit}
{llm_section}
{builtin_dispatchers_section}
  runtime:
    orchestrator_url: "env:AEGIS_ORCHESTRATOR_URL"
    nfs_server_host: "env:AEGIS_NFS_HOST"

  # The address the aegis CLI on this machine calls. In its container the
  # runtime listens on AEGIS_HOST of docker-compose.yml in place of 127.0.0.1.
  network:
    bind_address: "{bind_address}"
    port: {api_port}

  # The network layer every agent and container step runs behind (ADR-169).
  # Without it this node starts neither. A run takes a /26 and a /28 of the
  # pool; change the pool if it overlaps a network of yours. The run root is
  # mounted at the same path in the runtime's container.
  network_layer:
    subnet_pool: "172.30.0.0/16"
    attach:
      sidecar:
        image: "ghcr.io/100monkeys-ai/aegis-runtime:{image_tag}"
        run_root: "/run/aegis/nal"

  # Mutual TLS between AEGIS's own services: the temporal worker publishes
  # run events here with its platform certificate. Without OpenBao, the
  # platform CA's key is a 0600 file in the runtime's data volume, made on
  # the first start. The worker's certificate is written into its own
  # volume, which only it and the runtime mount, and renewed at half-life.
  platform:
    port: 50057
    ca_key:
      source: file
      path: /app/data/platform-ca.key
    first_certificates:
      source: volumes
      services:
        temporal-worker: /app/platform/temporal-worker

  observability:
    logging:
      level: "{log_level}"{otlp_section}{metrics_section}
{cluster_section}
{database_section}{temporal_section}{storage_section}{seal_gateway_section}"#,
            node_name = config.node_name,
            node_id = config.node_id,
            node_type = config.advanced.node_type,
            disk_gb = config.advanced.disk_gb,
            gpu_count = config.advanced.gpu_count,
            vram_gb = config.advanced.vram_gb,
            bind_address = config.advanced.bind_address,
            api_port = config.advanced.api_port,
            log_level = config.advanced.log_level,
            image_tag = tag,
            llm_section = llm_section,
            builtin_dispatchers_section = builtin_dispatchers_section,
            otlp_section = otlp_section,
            metrics_section = metrics_section,
            cluster_section = cluster_section,
            database_section = database_section,
            temporal_section = temporal_section,
            storage_section = storage_section,
            seal_gateway_section = seal_gateway_section,
            max_execution_list_limit = crate::daemon::server::DEFAULT_MAX_EXECUTION_LIST_LIMIT,
        )
    }

    /// Render the `.env` file content.
    pub fn render_env(
        &self,
        config: &NodeConfig,
        components: &SelectedComponents,
    ) -> Result<String> {
        let profiles = components.compose_profiles();
        let seal_private_key = generate_seal_private_key_env_value()?;
        let seal_gateway_url_section = if components.seal_gateway {
            "\n# ─── SEAL Tooling Gateway ─────────────────────────────────────────────────────\nSEAL_GATEWAY_URL=http://aegis-seal-gateway:50055\n"
        } else {
            ""
        };

        let otlp_logging_section = if config.advanced.enable_otlp_logging {
            format!(
                "\n# ─── OTLP External Logging ───────────────────────────────────────────────────\nAEGIS_OTLP_ENDPOINT={}\n",
                config.advanced.otlp_endpoint
            )
        } else {
            String::new()
        };

        let cluster_section = if config.advanced.enable_cluster {
            format!(
                "\n# ─── Cluster / Multi-Node ────────────────────────────────────────────────────\nAEGIS_CLUSTER_PORT={}\nAEGIS_CLUSTER_TOKEN={}\n",
                config.advanced.cluster_grpc_port,
                config.advanced.cluster_token.expose()
            )
        } else {
            "".to_string()
        };

        // `.expose()` is the audited injection point — these credentials
        // are being written to a `.env` file the user explicitly asked
        // for (security audit 002 §4.30 wraps them only against
        // accidental `Debug` leaks).
        let api_key_str = config.api_key.as_ref().map(|s| s.expose());
        let api_key_line = match &components.llm {
            LlmChoice::Ollama => {
                "# OPENAI_API_KEY=sk-...\n# ANTHROPIC_API_KEY=sk-ant-...".to_string()
            }
            LlmChoice::OpenAI => format!("OPENAI_API_KEY={}", api_key_str.unwrap_or("sk-...")),
            LlmChoice::Anthropic => {
                format!("ANTHROPIC_API_KEY={}", api_key_str.unwrap_or("sk-ant-..."))
            }
            LlmChoice::Gemini => format!("GEMINI_API_KEY={}", api_key_str.unwrap_or("AIza...")),
            LlmChoice::OpenAICompatible => {
                format!("OPENAI_COMPATIBLE_API_KEY={}", api_key_str.unwrap_or(""))
            }
        };
        let anthropic_key_line = if config.advanced.enable_anthropic_extra
            && !matches!(components.llm, LlmChoice::Anthropic)
        {
            if config.advanced.anthropic_api_key.expose().is_empty() {
                "ANTHROPIC_API_KEY=sk-ant-...".to_string()
            } else {
                format!(
                    "ANTHROPIC_API_KEY={}",
                    config.advanced.anthropic_api_key.expose()
                )
            }
        } else {
            String::new()
        };
        let gemini_key_line = if config.advanced.enable_gemini {
            if config.advanced.gemini_api_key.expose().is_empty() {
                "GEMINI_API_KEY=AIza...".to_string()
            } else {
                format!("GEMINI_API_KEY={}", config.advanced.gemini_api_key.expose())
            }
        } else {
            String::new()
        };
        let additional_provider_env = [anthropic_key_line, gemini_key_line]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");

        Ok(format!(
            r#"# AEGIS Local Stack — generated by `aegis init`
# Edit this file to customise your environment.
#
# It holds secrets: the key this stack signs its tokens with, and your API keys.
# Keep it readable by you alone (chmod 600), and out of git and shared backups.

# ─── Compose Profiles ─────────────────────────────────────────────────────────
# Controls which optional services are started.
# Profiles: core (always), temporal, storage, seal-gateway, llm
COMPOSE_PROFILES={profiles}

# ─── LLM Provider ─────────────────────────────────────────────────────────────
{api_key_line}
{additional_provider_env}

# ─── AEGIS Runtime Networking ─────────────────────────────────────────────────
# The network git steps (clone, fetch, push) run on. Agents and container
# steps run on networks of their run's own.
AEGIS_CONTAINER_NETWORK={docker_network}
AEGIS_ORCHESTRATOR_URL={orchestrator_url}

# NFS server host — set to the correct value for your platform:
#   Linux native / WSL2  → 127.0.0.1
#   Docker Desktop       → host.docker.internal
AEGIS_NFS_HOST={nfs_host}

# ─── Database ─────────────────────────────────────────────────────────────────
AEGIS_DATABASE_URL={database_url}

# ─── Runtime ──────────────────────────────────────────────────────────────────
AEGIS_KEEP_CONTAINER={keep_container}
AEGIS_SEAL_PRIVATE_KEY='{seal_private_key}'
{seal_gateway_url_section}{otlp_logging_section}{cluster_section}"#,
            profiles = profiles,
            api_key_line = api_key_line,
            additional_provider_env = additional_provider_env,
            docker_network = config.advanced.docker_network,
            orchestrator_url = config.advanced.orchestrator_url,
            nfs_host = config.advanced.nfs_host,
            database_url = config.advanced.database_url.expose(),
            keep_container = if config.advanced.keep_container {
                "true"
            } else {
                "false"
            },
            seal_private_key = seal_private_key,
            seal_gateway_url_section = seal_gateway_url_section,
            otlp_logging_section = otlp_logging_section,
            cluster_section = cluster_section,
        ))
    }
}

/// Generate a 2048-bit RSA private key for SEAL token signing and encode it as
/// PEM for multi-line single-quoted `.env` storage.
fn generate_seal_private_key_env_value() -> Result<String> {
    let mut rng = OsRng;
    let private_key =
        RsaPrivateKey::new(&mut rng, 2048).context("Failed to generate SEAL RSA private key")?;
    let pem = private_key
        .to_pkcs1_pem(LineEnding::LF)
        .context("Failed to encode SEAL RSA private key as PEM")?;
    Ok(pem.trim_end().to_string())
}

/// Ensure `./local-volumes` exists with permissions that allow the non-root
/// runtime container user to create execution volume directories.
fn ensure_local_volumes_dir_permissions(working_dir: &Path) -> Result<()> {
    let local_volumes_dir = working_dir.join("local-volumes");
    std::fs::create_dir_all(&local_volumes_dir).with_context(|| {
        format!(
            "Failed to create local volumes directory {}",
            local_volumes_dir.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&local_volumes_dir)
            .with_context(|| {
                format!(
                    "Failed to read metadata for {}",
                    local_volumes_dir.display()
                )
            })?
            .permissions();
        perms.set_mode(0o777);
        std::fs::set_permissions(&local_volumes_dir, perms).with_context(|| {
            format!(
                "Failed to set permissions on {}",
                local_volumes_dir.display()
            )
        })?;
    }

    Ok(())
}

/// Ensure `./generated` exists with permissions that allow the runtime
/// container user to persist generated agent and workflow manifests.
fn ensure_generated_artifacts_dir_permissions(working_dir: &Path) -> Result<()> {
    let generated_dir = working_dir.join("generated");
    std::fs::create_dir_all(&generated_dir).with_context(|| {
        format!(
            "Failed to create generated artifacts directory {}",
            generated_dir.display()
        )
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&generated_dir)
            .with_context(|| format!("Failed to read metadata for {}", generated_dir.display()))?
            .permissions();
        perms.set_mode(0o777);
        std::fs::set_permissions(&generated_dir, perms)
            .with_context(|| format!("Failed to set permissions on {}", generated_dir.display()))?;
    }

    Ok(())
}

/// Name `.env` in the working directory's `.gitignore`, whose other lines stay:
/// a stack may be set up inside a git repository.
fn ignore_env_file(working_dir: &Path) -> Result<()> {
    let path = working_dir.join(".gitignore");
    let mut text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", path.display())),
    };
    if text
        .lines()
        .any(|line| matches!(line.trim(), ".env" | "/.env"))
    {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str("/.env\n");
    std::fs::write(&path, text).with_context(|| format!("Failed to write {}", path.display()))
}

/// Expand a leading `~` to the user's home directory.
fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.starts_with('~') {
        if let Some(home) = dirs_next::home_dir() {
            return home.join(s.trim_start_matches("~/").trim_start_matches('~'));
        }
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        dir.push(format!(
            "aegis-configure-test-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn render_aegis_config_includes_task_logs_dispatcher() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let config = NodeConfig {
            node_name: "test-node".to_string(),
            node_id: "test-node-id".to_string(),
            ollama_model: "llama3.2:latest".to_string(),
            api_key: None,
            working_dir: PathBuf::from("/tmp"),
            gemini_model: None,
            openai_compatible_endpoint: None,
            openai_compatible_model: None,
            advanced: AdvancedConfig {
                node_type: "hybrid".to_string(),
                bind_address: "0.0.0.0".to_string(),
                api_port: 8088,
                log_level: "info".to_string(),
                docker_network: "aegis-network".to_string(),
                orchestrator_url: "http://aegis-runtime:8088".to_string(),
                nfs_host: "127.0.0.1".to_string(),
                database_url: SensitiveUrl::new("postgresql://aegis:aegis@postgres:5432/aegis"),

                keep_container: false,
                enable_lmstudio: false,
                lmstudio_endpoint: "http://host.docker.internal:1234/v1".to_string(),
                lmstudio_smart_model: "google/gemma-3-4b".to_string(),
                lmstudio_judge_model: "google/gemma-3-4b".to_string(),
                enable_anthropic_extra: false,
                anthropic_api_key: SensitiveString::new(""),
                anthropic_smart_model: "claude-sonnet-4-5".to_string(),
                anthropic_judge_model: "claude-sonnet-4-5".to_string(),
                enable_gemini: false,
                // Use Gemini's OpenAI-compatible endpoint by default; this is intentional
                // and allows treating Gemini as an OpenAI-style provider.
                gemini_endpoint: "https://generativelanguage.googleapis.com/v1beta/openai"
                    .to_string(),
                gemini_api_key: SensitiveString::new(""),
                gemini_smart_model: "gemini-2.5-flash".to_string(),
                gemini_judge_model: "gemini-2.5-pro".to_string(),
                enable_otlp_logging: false,
                otlp_endpoint: "http://localhost:4317".to_string(),
                otlp_protocol: "grpc".to_string(),
                otlp_min_level: "info".to_string(),
                otlp_service_name: "aegis-orchestrator".to_string(),
                enable_metrics: true,
                metrics_port: 9091,
                metrics_path: "/metrics".to_string(),
                enable_cluster: false,
                cluster_role: "hybrid".to_string(),
                cluster_grpc_port: 50056,
                cluster_controller_endpoint: "https://aegis-controller.example.com:50056"
                    .to_string(),
                cluster_token: SensitiveString::new("env:AEGIS_CLUSTER_TOKEN"),
                cpu_cores: 4,
                memory_gb: 16,
                disk_gb: 100,
                gpu_count: 0,
                vram_gb: 0,
            },
        };
        let components = SelectedComponents {
            temporal: false,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Ollama,
        };

        let rendered = wizard.render_aegis_config(&config, &components, "test-tag");

        assert!(rendered.contains("aegis.task.logs"));
        assert!(rendered.contains("Returns paginated execution events for a task by UUID."));
    }

    /// zaru ITEM-2313: `aegis init` wrote 4 CPUs and 16 GB for every machine,
    /// and core lends to workflow steps what the configuration names.
    #[test]
    fn a_new_configuration_names_no_amount_a_person_did_not_choose() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let components = SelectedComponents {
            temporal: false,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Ollama,
        };
        let resources = |config: &NodeConfig| {
            let rendered = wizard.render_aegis_config(config, &components, "test-tag");
            let manifest: serde_yaml::Value = serde_yaml::from_str(&rendered).unwrap();
            manifest["spec"]["node"]["resources"].clone()
        };
        let mut config = alias_test_config(false);
        config.advanced = wizard.collect_advanced_config(&components).unwrap();
        let unnamed = resources(&config);
        assert!(unnamed.get("cpu_cores").is_none(), "{unnamed:?}");
        assert!(unnamed.get("memory_gb").is_none(), "{unnamed:?}");
        assert_eq!(unnamed["disk_gb"], 100);

        config.advanced.cpu_cores = 3;
        config.advanced.memory_gb = 6;
        let named = resources(&config);
        assert_eq!(named["cpu_cores"], 3);
        assert_eq!(named["memory_gb"], 6);
    }

    #[test]
    fn render_aegis_config_uses_anthropic_v1_and_updated_models() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let config = NodeConfig {
            node_name: "test-node".to_string(),
            node_id: "test-node-id".to_string(),
            ollama_model: "llama3.2:latest".to_string(),
            api_key: Some(SensitiveString::new("anthropic-key")),
            working_dir: PathBuf::from("/tmp"),
            gemini_model: None,
            openai_compatible_endpoint: None,
            openai_compatible_model: None,
            advanced: AdvancedConfig {
                node_type: "hybrid".to_string(),
                bind_address: "0.0.0.0".to_string(),
                api_port: 8088,
                log_level: "info".to_string(),
                docker_network: "aegis-network".to_string(),
                orchestrator_url: "http://aegis-runtime:8088".to_string(),
                nfs_host: "127.0.0.1".to_string(),
                database_url: SensitiveUrl::new("postgresql://aegis:aegis@postgres:5432/aegis"),

                keep_container: false,
                enable_lmstudio: false,
                lmstudio_endpoint: "http://host.docker.internal:1234/v1".to_string(),
                lmstudio_smart_model: "google/gemma-3-4b".to_string(),
                lmstudio_judge_model: "google/gemma-3-4b".to_string(),
                enable_anthropic_extra: false,
                anthropic_api_key: SensitiveString::new(""),
                anthropic_smart_model: "claude-sonnet-4-5".to_string(),
                anthropic_judge_model: "claude-sonnet-4-5".to_string(),
                enable_gemini: false,
                gemini_endpoint: "https://generativelanguage.googleapis.com/v1beta/openai"
                    .to_string(),
                gemini_api_key: SensitiveString::new(""),
                gemini_smart_model: "gemini-2.5-flash".to_string(),
                gemini_judge_model: "gemini-2.5-pro".to_string(),
                enable_otlp_logging: false,
                otlp_endpoint: "http://localhost:4317".to_string(),
                otlp_protocol: "grpc".to_string(),
                otlp_min_level: "info".to_string(),
                otlp_service_name: "aegis-orchestrator".to_string(),
                enable_metrics: true,
                metrics_port: 9091,
                metrics_path: "/metrics".to_string(),
                enable_cluster: false,
                cluster_role: "hybrid".to_string(),
                cluster_grpc_port: 50056,
                cluster_controller_endpoint: "https://aegis-controller.example.com:50056"
                    .to_string(),
                cluster_token: SensitiveString::new("env:AEGIS_CLUSTER_TOKEN"),
                cpu_cores: 4,
                memory_gb: 16,
                disk_gb: 100,
                gpu_count: 0,
                vram_gb: 0,
            },
        };
        let components = SelectedComponents {
            temporal: false,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Anthropic,
        };

        let rendered = wizard.render_aegis_config(&config, &components, "test-tag");

        assert!(rendered.contains(r#"endpoint: "https://api.anthropic.com/v1""#));
        assert!(rendered.contains(r#"model: "claude-sonnet-4-5""#));
        assert!(!rendered.contains(r#"endpoint: "https://api.anthropic.com""#));
    }

    /// A wizard configuration with every optional provider enabled or none.
    fn alias_test_config(extras: bool) -> NodeConfig {
        NodeConfig {
            node_name: "test-node".to_string(),
            node_id: "test-node-id".to_string(),
            ollama_model: "llama3.2:latest".to_string(),
            api_key: None,
            working_dir: PathBuf::from("/tmp"),
            gemini_model: None,
            openai_compatible_endpoint: None,
            openai_compatible_model: None,
            advanced: AdvancedConfig {
                node_type: "hybrid".to_string(),
                bind_address: "0.0.0.0".to_string(),
                api_port: 8088,
                log_level: "info".to_string(),
                docker_network: "aegis-network".to_string(),
                orchestrator_url: "http://aegis-runtime:8088".to_string(),
                nfs_host: "127.0.0.1".to_string(),
                database_url: SensitiveUrl::new("postgresql://aegis:aegis@postgres:5432/aegis"),
                keep_container: false,
                enable_lmstudio: extras,
                lmstudio_endpoint: "http://host.docker.internal:1234/v1".to_string(),
                lmstudio_smart_model: "lmstudio-smart".to_string(),
                lmstudio_judge_model: "lmstudio-judge".to_string(),
                enable_anthropic_extra: extras,
                anthropic_api_key: SensitiveString::new(""),
                anthropic_smart_model: "anthropic-smart".to_string(),
                anthropic_judge_model: "anthropic-judge".to_string(),
                enable_gemini: extras,
                gemini_endpoint: "https://generativelanguage.googleapis.com/v1beta/openai"
                    .to_string(),
                gemini_api_key: SensitiveString::new(""),
                gemini_smart_model: "gemini-smart".to_string(),
                gemini_judge_model: "gemini-judge".to_string(),
                enable_otlp_logging: false,
                otlp_endpoint: "http://localhost:4317".to_string(),
                otlp_protocol: "grpc".to_string(),
                otlp_min_level: "info".to_string(),
                otlp_service_name: "aegis-orchestrator".to_string(),
                enable_metrics: true,
                metrics_port: 9091,
                metrics_path: "/metrics".to_string(),
                enable_cluster: false,
                cluster_role: "hybrid".to_string(),
                cluster_grpc_port: 50056,
                cluster_controller_endpoint: "https://aegis-controller.example.com:50056"
                    .to_string(),
                cluster_token: SensitiveString::new("env:AEGIS_CLUSTER_TOKEN"),
                cpu_cores: 4,
                memory_gb: 16,
                disk_gb: 100,
                gpu_count: 0,
                vram_gb: 0,
            },
        }
    }

    /// Every alias a built-in agent template names on a `model:` key.
    fn template_model_aliases() -> std::collections::BTreeSet<String> {
        fn walk(value: &serde_yaml::Value, out: &mut std::collections::BTreeSet<String>) {
            match value {
                serde_yaml::Value::Mapping(map) => {
                    for (k, v) in map {
                        if k.as_str() == Some("model") {
                            if let Some(alias) = v.as_str() {
                                out.insert(alias.to_string());
                            }
                        }
                        walk(v, out);
                    }
                }
                serde_yaml::Value::Sequence(seq) => seq.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("templates/agents");
        let mut out = std::collections::BTreeSet::new();
        for entry in fs::read_dir(&dir).expect("templates/agents is readable") {
            let path = entry.expect("directory entry").path();
            if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
                continue;
            }
            let text = fs::read_to_string(&path).expect("template is readable");
            let doc: serde_yaml::Value = serde_yaml::from_str(&text)
                .unwrap_or_else(|e| panic!("{} parses: {e}", path.display()));
            walk(&doc, &mut out);
        }
        out
    }

    /// Regression (AEGIS known defects volume 5, "`aegis init` maps no
    /// `tool-judge` alias"): `tool-call-policy-judge` names `tool-judge`
    /// since `b78bae8c`, and an unmapped alias fails every judged tool call
    /// with "Model alias '<alias>' not found". Every provider block `aegis
    /// init` can render maps `tool-judge`, and every rendered configuration
    /// maps every alias a built-in template names.
    #[test]
    fn every_rendered_provider_maps_tool_judge_and_every_template_alias() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let template_aliases = template_model_aliases();
        assert!(
            template_aliases.contains("tool-judge"),
            "the templates name tool-judge: {template_aliases:?}"
        );
        let mut variants = Vec::new();
        for llm in [
            LlmChoice::Ollama,
            LlmChoice::OpenAI,
            LlmChoice::Anthropic,
            LlmChoice::Gemini,
            LlmChoice::OpenAICompatible,
        ] {
            variants.push((llm, false));
        }
        // The three optional providers (lmstudio, anthropic-extra, gemini)
        // render beside a base provider other than Anthropic.
        variants.push((LlmChoice::OpenAI, true));

        let mut failures = Vec::new();
        let mut providers_seen = std::collections::BTreeSet::new();
        for (llm, extras) in variants {
            let label = format!("{llm:?} (extras {extras})");
            let components = SelectedComponents {
                temporal: false,
                storage: false,
                seal_gateway: false,
                ollama_llm: false,
                observability: false,
                llm,
            };
            let rendered =
                wizard.render_aegis_config(&alias_test_config(extras), &components, "test-tag");
            let doc: serde_yaml::Value =
                serde_yaml::from_str(&rendered).expect("rendered configuration parses");
            let providers = doc["spec"]["llm_providers"]
                .as_sequence()
                .expect("spec.llm_providers is a list");
            let mut mapped = std::collections::BTreeSet::new();
            for provider in providers {
                let name = provider["name"].as_str().unwrap_or("?").to_string();
                let aliases: std::collections::BTreeMap<String, String> = provider["models"]
                    .as_sequence()
                    .expect("models is a list")
                    .iter()
                    .map(|m| {
                        (
                            m["alias"].as_str().unwrap_or_default().to_string(),
                            m["model"].as_str().unwrap_or_default().to_string(),
                        )
                    })
                    .collect();
                providers_seen.insert(name.clone());
                match (aliases.get("tool-judge"), aliases.get("judge")) {
                    (Some(tool_judge), Some(judge)) if tool_judge == judge => {}
                    (tool_judge, judge) => failures.push(format!(
                        "{label}: provider {name} must map tool-judge on its judge model {judge:?}, maps {tool_judge:?}"
                    )),
                }
                mapped.extend(aliases.into_keys());
            }
            let missing: Vec<_> = template_aliases.difference(&mapped).collect();
            if !missing.is_empty() {
                failures.push(format!("{label}: unmapped template aliases {missing:?}"));
            }
        }
        assert_eq!(
            providers_seen.len(),
            7,
            "every provider block is rendered (gemini is both a base and an extra name): {providers_seen:?}"
        );
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    /// A model call is bounded by its alias's `attempt_timeout_secs`, which
    /// every chat model entry must carry or the node refuses to start: every
    /// model entry `aegis init` renders carries a positive bound, and every
    /// rendered `llm_providers` block validates.
    /// A node with no `spec.network_layer` refuses every agent (AEGIS
    /// ADR-169 D9 as amended 2026-12-23; zaru ITEM-905), so `aegis init`
    /// writes one, and mounts its run root at the same path in the runtime's
    /// container as on the host.
    #[test]
    fn the_rendered_stack_has_a_network_layer_its_agents_run_on() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let components = SelectedComponents {
            temporal: true,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Anthropic,
        };
        let rendered =
            wizard.render_aegis_config(&alias_test_config(false), &components, "test-tag");
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&rendered).expect("rendered configuration parses");
        let layer: aegis_orchestrator_core::domain::node_config::NetworkLayerConfig =
            serde_yaml::from_value(doc["spec"]["network_layer"].clone())
                .expect("the rendered spec.network_layer parses");
        layer
            .validate()
            .expect("the rendered spec.network_layer validates");
        let sidecar = &doc["spec"]["network_layer"]["attach"]["sidecar"];
        assert_eq!(
            sidecar["image"].as_str(),
            Some("ghcr.io/100monkeys-ai/aegis-runtime:test-tag")
        );
        let run_root = sidecar["run_root"].as_str().expect("a run root");

        let compose: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../templates/stack/docker-compose.yml"))
                .expect("the compose template parses");
        let mounted = format!("{run_root}:{run_root}");
        assert!(
            compose["services"]["aegis-runtime"]["volumes"]
                .as_sequence()
                .expect("the runtime mounts volumes")
                .iter()
                .any(|volume| volume.as_str() == Some(mounted.as_str())),
            "the runtime mounts {run_root} where the engine finds it"
        );
        assert!(doc["spec"]["runtime"]["container_network_mode"].is_null());
    }

    /// `aegis init` writes no key that the runtime then warns of.
    #[test]
    fn the_rendered_configuration_holds_no_key_that_nothing_reads() {
        use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let mut config = alias_test_config(true);
        config.advanced.enable_otlp_logging = true;
        config.advanced.enable_cluster = true;
        for storage in [true, false] {
            let components = SelectedComponents {
                temporal: true,
                storage,
                seal_gateway: true,
                ollama_llm: false,
                observability: false,
                llm: LlmChoice::OpenAI,
            };
            let rendered = wizard.render_aegis_config(&config, &components, "test-tag");
            let unread = NodeConfigManifest::unread_keys(&rendered)
                .unwrap_or_else(|e| panic!("{e}\n{rendered}"));
            assert!(unread.is_empty(), "{unread:?}");
        }
    }

    /// Every variable a text value of `value` names as `env:NAME`.
    fn env_references(value: &serde_yaml::Value, out: &mut std::collections::BTreeSet<String>) {
        match value {
            serde_yaml::Value::String(text) => {
                if let Some(name) = text.strip_prefix("env:") {
                    out.insert(name.to_string());
                }
            }
            serde_yaml::Value::Mapping(map) => map.values().for_each(|v| env_references(v, out)),
            serde_yaml::Value::Sequence(seq) => seq.iter().for_each(|v| env_references(v, out)),
            _ => {}
        }
    }

    /// aegis-architecture ITEM-712: a variable that the written configuration
    /// names resolves inside the runtime's container only when the compose
    /// file hands it over from `.env`.
    #[test]
    fn the_runtime_is_given_every_variable_the_configuration_names() {
        let compose: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../templates/stack/docker-compose.yml"))
                .expect("the compose template parses");
        let given: std::collections::BTreeMap<&str, &str> = compose["services"]["aegis-runtime"]
            ["environment"]
            .as_sequence()
            .expect("the runtime has an environment")
            .iter()
            .map(|entry| {
                entry
                    .as_str()
                    .and_then(|entry| entry.split_once('='))
                    .expect("NAME=value")
            })
            .collect();

        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let mut named = std::collections::BTreeSet::new();
        for llm in [
            LlmChoice::Ollama,
            LlmChoice::OpenAI,
            LlmChoice::Anthropic,
            LlmChoice::Gemini,
            LlmChoice::OpenAICompatible,
        ] {
            for everything in [false, true] {
                let mut config = alias_test_config(everything);
                config.advanced.enable_otlp_logging = everything;
                config.advanced.enable_cluster = everything;
                let components = SelectedComponents {
                    temporal: everything,
                    storage: everything,
                    seal_gateway: everything,
                    ollama_llm: false,
                    observability: everything,
                    llm: llm.clone(),
                };
                let rendered = wizard.render_aegis_config(&config, &components, "test-tag");
                let doc: serde_yaml::Value =
                    serde_yaml::from_str(&rendered).expect("rendered configuration parses");
                env_references(&doc, &mut named);
            }
        }
        assert!(named.contains("OPENAI_COMPATIBLE_API_KEY"), "{named:?}");

        let missing: Vec<_> = named
            .iter()
            .filter(|name| {
                !given.get(name.as_str()).is_some_and(|value| {
                    value.starts_with(&format!("${{{name}}}"))
                        || value.starts_with(&format!("${{{name}:-"))
                })
            })
            .collect();
        assert!(
            missing.is_empty(),
            "the compose file does not hand these on from .env: {missing:?}"
        );
    }

    /// aegis-architecture ITEM-725: the runtime sends the SEAL gateway each
    /// run's session over HTTP, at `AEGIS_SEAL_GATEWAY_URL`. Without one it
    /// calls its own localhost, which inside its container is not the gateway.
    #[test]
    fn the_runtime_is_given_the_seal_gateways_http_address() {
        let compose: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../templates/stack/docker-compose.yml"))
                .expect("the compose template parses");
        let setting = |service: &str, name: &str| -> Option<String> {
            compose["services"][service]["environment"]
                .as_sequence()
                .expect("the service has an environment")
                .iter()
                .filter_map(|entry| entry.as_str()?.split_once('='))
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        };

        let gateway = "aegis-seal-gateway";
        let bind = setting(gateway, "SEAL_GATEWAY_BIND").expect("the gateway's HTTP address");
        let (_, port) = bind.rsplit_once(':').expect("an address and a port");
        assert_eq!(
            setting("aegis-runtime", "AEGIS_SEAL_GATEWAY_URL"),
            Some(format!(
                "${{AEGIS_SEAL_GATEWAY_URL:-http://{gateway}:{port}}}"
            )),
            "the gateway's own port, at its service's name, unless .env says otherwise"
        );
        assert_eq!(
            compose["services"]["aegis-runtime"]["networks"],
            compose["services"][gateway]["networks"],
            "the service's name resolves only on a network both are on"
        );
    }

    /// The stack `aegis init` renders runs the platform listener (AEGIS
    /// ADR-171) with its CA key in the runtime's data volume, which the
    /// compose template mounts there and keeps across restarts.
    #[test]
    fn the_rendered_stack_keeps_the_platform_ca_key_in_the_runtimes_data_volume() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let components = SelectedComponents {
            temporal: true,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Anthropic,
        };
        let rendered =
            wizard.render_aegis_config(&alias_test_config(false), &components, "test-tag");
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&rendered).expect("rendered configuration parses");
        let platform: aegis_orchestrator_core::domain::node_config::PlatformConfig =
            serde_yaml::from_value(doc["spec"]["platform"].clone())
                .expect("the rendered spec.platform parses");
        assert_eq!(platform.port, 50057);
        assert_eq!(
            platform.ca_key,
            aegis_orchestrator_core::domain::node_config::PlatformCaKeyConfig::File {
                path: PathBuf::from("/app/data/platform-ca.key")
            }
        );

        let compose: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../templates/stack/docker-compose.yml"))
                .expect("the compose template parses");
        let runtime_volumes = compose["services"]["aegis-runtime"]["volumes"]
            .as_sequence()
            .expect("the runtime mounts volumes");
        assert!(
            runtime_volumes
                .iter()
                .any(|volume| volume.as_str() == Some("aegis-runtime-data:/app/data")),
            "the runtime's data volume holds /app/data"
        );
        assert!(compose["volumes"]["aegis-runtime-data"].is_mapping());

        // The worker's first certificate is written by the runtime into the
        // worker's own volume: read-write for the runtime, read-only for the
        // worker, mounted into no other service (ADR-171 Update U3).
        assert_eq!(
            platform.first_certificates.volume_services().unwrap(),
            vec![(
                aegis_orchestrator_core::infrastructure::platform_tls::PlatformService::TemporalWorker,
                PathBuf::from("/app/platform/temporal-worker")
            )]
        );
        assert!(runtime_volumes.iter().any(|volume| volume.as_str()
            == Some("aegis-platform-temporal-worker:/app/platform/temporal-worker")));
        let worker_volumes = compose["services"]["temporal-worker"]["volumes"]
            .as_sequence()
            .expect("the worker mounts volumes");
        assert!(worker_volumes.iter().any(
            |volume| volume.as_str() == Some("aegis-platform-temporal-worker:/app/platform:ro")
        ));
        let mounting: Vec<&str> = compose["services"]
            .as_mapping()
            .unwrap()
            .iter()
            .filter(|(_, service)| {
                service["volumes"].as_sequence().is_some_and(|volumes| {
                    volumes.iter().any(|volume| {
                        volume
                            .as_str()
                            .is_some_and(|v| v.starts_with("aegis-platform-temporal-worker:"))
                    })
                })
            })
            .map(|(name, _)| name.as_str().unwrap())
            .collect();
        assert_eq!(mounting, vec!["temporal-worker", "aegis-runtime"]);
        assert!(compose["volumes"]["aegis-platform-temporal-worker"].is_mapping());

        // The worker admits the runtime's calls by the runtime's SEAL keys and
        // issuer (zaru ITEM-1463). The issuer is the one a runtime with no
        // public API origin names, and the rendered configuration sets none.
        assert!(doc["spec"]["workload_identity"].is_null());
        for variable in [
            "AEGIS_SEAL_JWKS_URL=http://aegis-runtime:8088/v1/seal/jwks",
            "AEGIS_SEAL_ISSUER=aegis-orchestrator",
        ] {
            assert!(
                compose["services"]["temporal-worker"]["environment"]
                    .as_sequence()
                    .is_some_and(|env| env.iter().any(|v| v.as_str() == Some(variable))),
                "the worker is given {variable}"
            );
        }

        // The worker reaches the listener on the runtime's platform port and
        // reads its certificate where the volume is mounted.
        let worker_env: Vec<&str> = compose["services"]["temporal-worker"]["environment"]
            .as_sequence()
            .expect("the worker has an environment")
            .iter()
            .filter_map(|value| value.as_str())
            .collect();
        for setting in [
            format!("AEGIS_PLATFORM_URL=aegis-runtime:{}", platform.port),
            "AEGIS_PLATFORM_CERTIFICATES=volume".to_string(),
            "AEGIS_PLATFORM_CERT_DIR=/app/platform".to_string(),
        ] {
            assert!(worker_env.contains(&setting.as_str()), "{setting}");
        }
    }

    #[test]
    fn every_rendered_model_entry_carries_its_attempt_bound() {
        let wizard = ConfigWizard::new(true, PathBuf::from("/tmp"), None);
        let mut failures = Vec::new();
        for (llm, extras) in [
            (LlmChoice::Ollama, false),
            (LlmChoice::OpenAI, false),
            (LlmChoice::Anthropic, false),
            (LlmChoice::Gemini, false),
            (LlmChoice::OpenAICompatible, false),
            (LlmChoice::OpenAI, true),
        ] {
            let label = format!("{llm:?} (extras {extras})");
            let components = SelectedComponents {
                temporal: false,
                storage: false,
                seal_gateway: false,
                ollama_llm: false,
                observability: false,
                llm,
            };
            let rendered =
                wizard.render_aegis_config(&alias_test_config(extras), &components, "test-tag");
            let doc: serde_yaml::Value =
                serde_yaml::from_str(&rendered).expect("rendered configuration parses");
            let mut manifest =
                aegis_orchestrator_core::domain::node_config::NodeConfigManifest::default();
            manifest.spec.llm_providers =
                serde_yaml::from_value(doc["spec"]["llm_providers"].clone())
                    .expect("the rendered llm_providers parse");
            for provider in &manifest.spec.llm_providers {
                for model in &provider.models {
                    if !matches!(model.attempt_timeout_secs, Some(secs) if secs > 0) {
                        failures.push(format!(
                            "{label}: {}/{} has attempt_timeout_secs {:?}",
                            provider.name, model.alias, model.attempt_timeout_secs
                        ));
                    }
                }
            }
            if let Err(e) = manifest.validate() {
                failures.push(format!("{label}: llm_providers refused: {e}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("; "));
    }

    /// Build a `NodeConfig` whose every credential field is set to a
    /// known sentinel string, then assert that `format!("{:?}", cfg)`
    /// does NOT contain the sentinel. This is the regression for
    /// security audit 002 §4.30: a `tracing::debug!("{:?}", cfg)` call
    /// MUST NOT leak any of the four secret-bearing fields
    /// (`api_key`, `anthropic_api_key`, `gemini_api_key`,
    /// `cluster_token`).
    #[test]
    fn debug_format_does_not_leak_secrets() {
        const SENTINEL: &str = "SECRET-SENTINEL-12345";
        let config = NodeConfig {
            node_name: "test-node".to_string(),
            node_id: "test-node-id".to_string(),
            ollama_model: String::new(),
            api_key: Some(SensitiveString::new(SENTINEL)),
            working_dir: PathBuf::from("/tmp"),
            gemini_model: None,
            openai_compatible_endpoint: None,
            openai_compatible_model: None,
            advanced: AdvancedConfig {
                node_type: "hybrid".to_string(),
                bind_address: "0.0.0.0".to_string(),
                api_port: 8088,
                log_level: "info".to_string(),
                docker_network: "aegis-network".to_string(),
                orchestrator_url: "http://aegis-runtime:8088".to_string(),
                nfs_host: "127.0.0.1".to_string(),
                database_url: SensitiveUrl::new(format!(
                    "postgresql://aegis:{SENTINEL}@postgres:5432/aegis"
                )),
                keep_container: false,
                enable_lmstudio: false,
                lmstudio_endpoint: "x".to_string(),
                lmstudio_smart_model: "x".to_string(),
                lmstudio_judge_model: "x".to_string(),
                enable_anthropic_extra: true,
                anthropic_api_key: SensitiveString::new(SENTINEL),
                anthropic_smart_model: "x".to_string(),
                anthropic_judge_model: "x".to_string(),
                enable_gemini: true,
                gemini_endpoint: "x".to_string(),
                gemini_api_key: SensitiveString::new(SENTINEL),
                gemini_smart_model: "x".to_string(),
                gemini_judge_model: "x".to_string(),
                enable_otlp_logging: false,
                otlp_endpoint: "x".to_string(),
                otlp_protocol: "grpc".to_string(),
                otlp_min_level: "info".to_string(),
                otlp_service_name: "x".to_string(),
                enable_metrics: false,
                metrics_port: 0,
                metrics_path: "/m".to_string(),
                enable_cluster: true,
                cluster_role: "controller".to_string(),
                cluster_grpc_port: 0,
                cluster_controller_endpoint: "x".to_string(),
                cluster_token: SensitiveString::new(SENTINEL),
                cpu_cores: 0,
                memory_gb: 0,
                disk_gb: 0,
                gpu_count: 0,
                vram_gb: 0,
            },
        };

        let dbg = format!("{:?}", config);
        assert!(
            !dbg.contains(SENTINEL),
            "Debug output MUST NOT contain the secret sentinel ({SENTINEL}) \
             — security audit 002 §4.30 regressed. Output: {dbg}"
        );
        assert!(
            dbg.contains("[REDACTED]"),
            "Debug output should contain redaction marker. Output: {dbg}"
        );

        // Also assert each sub-field individually.
        assert!(!format!("{:?}", config.api_key).contains(SENTINEL));
        assert!(!format!("{:?}", config.advanced.anthropic_api_key).contains(SENTINEL));
        assert!(!format!("{:?}", config.advanced.gemini_api_key).contains(SENTINEL));
        assert!(!format!("{:?}", config.advanced.cluster_token).contains(SENTINEL));
        assert!(!format!("{:?}", config.advanced.database_url).contains(SENTINEL));
    }

    /// aegis-architecture ITEM-232: the stack `aegis init` writes (and
    /// `aegis update` rewrites) publishes every port on the loopback: inside
    /// its container the runtime listens on every interface, without TLS.
    #[test]
    fn the_stack_template_publishes_every_port_on_the_loopback_only() {
        let compose: serde_yaml::Value =
            serde_yaml::from_str(include_str!("../../../templates/stack/docker-compose.yml"))
                .expect("the compose template parses");
        let mut published = 0;
        for (name, service) in compose["services"]
            .as_mapping()
            .expect("the template has services")
        {
            let name = name.as_str().unwrap_or("?");
            let Some(ports) = service["ports"].as_sequence() else {
                continue;
            };
            for port in ports {
                let port = port
                    .as_str()
                    .unwrap_or_else(|| panic!("{name}: a ports entry is a quoted string"));
                published += 1;
                assert!(
                    port.starts_with("127.0.0.1:"),
                    "{name}: {port} is not published on the loopback"
                );
            }
        }
        assert!(published > 0, "the template publishes no port at all");
    }

    /// Run the wizard with its defaults, for a stack in `dir`.
    fn configure_defaults(dir: &Path) {
        let components = SelectedComponents {
            temporal: false,
            storage: false,
            seal_gateway: false,
            ollama_llm: false,
            observability: false,
            llm: LlmChoice::Ollama,
        };
        ConfigWizard::new(true, dir.to_path_buf(), None)
            .configure("test-tag", &components, "services: {}\n", "", "")
            .expect("configure the stack");
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .expect("read metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn the_env_file_is_its_owners_alone_when_new_and_when_written_over() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let env = dir.join(".env");

        configure_defaults(&dir);
        assert_eq!(mode_of(&env), 0o600);

        fs::set_permissions(&env, fs::Permissions::from_mode(0o644)).expect("open the file up");
        configure_defaults(&dir);
        assert_eq!(mode_of(&env), 0o600);

        let text = fs::read_to_string(&env).expect("read .env");
        assert_eq!(text.matches("AEGIS_SEAL_PRIVATE_KEY=").count(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn git_is_told_to_leave_the_env_file_out() {
        let dir = temp_dir();
        configure_defaults(&dir);
        let text = fs::read_to_string(dir.join(".gitignore")).expect("read .gitignore");
        assert!(text.lines().any(|line| line == "/.env"), "{text}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_gitignore_that_is_there_keeps_its_lines_and_names_the_env_file_once() {
        let dir = temp_dir();
        let path = dir.join(".gitignore");
        fs::write(&path, "target").expect("write .gitignore");

        ignore_env_file(&dir).expect("add the line");
        let first = fs::read_to_string(&path).expect("read .gitignore");
        assert_eq!(first.lines().next(), Some("target"));
        assert_eq!(first.lines().filter(|line| *line == "/.env").count(), 1);

        ignore_env_file(&dir).expect("leave it as it is");
        assert_eq!(fs::read_to_string(&path).expect("read .gitignore"), first);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ensure_generated_artifacts_dir_permissions_creates_generated_directory() {
        let tmp = temp_dir();
        ensure_generated_artifacts_dir_permissions(&tmp).expect("create generated dir");

        let generated_dir = tmp.join("generated");
        assert!(generated_dir.exists());
        assert!(generated_dir.is_dir());

        let _ = fs::remove_dir_all(tmp);
    }
}
