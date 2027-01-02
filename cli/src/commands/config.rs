// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Configuration management commands
//!
//! Commands: show, validate, generate
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for config

use anyhow::{Context, Result};
use clap::Subcommand;
use colored::Colorize;
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::PathBuf;

use aegis_orchestrator_core::domain::node_config::{NodeConfigManifest, PlatformCaKeyConfig};

use crate::output::{render_serialized, OutputFormat};

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Show current configuration
    Show {
        /// Show config file paths checked
        #[arg(long)]
        paths: bool,
    },

    /// Validate configuration file
    Validate {
        /// Path to config file (default: discover)
        #[arg(value_name = "FILE")]
        file: Option<PathBuf>,
    },

    /// Generate sample configuration
    Generate {
        /// Destination path (default: ./aegis-config.yaml)
        #[arg(short = 'o', long = "out", default_value = "./aegis-config.yaml")]
        out: PathBuf,

        /// Include examples and comments
        #[arg(long)]
        examples: bool,
    },
}

pub async fn handle_command(
    command: ConfigCommand,
    config_override: Option<PathBuf>,
    output_format: OutputFormat,
) -> Result<()> {
    match command {
        ConfigCommand::Show { paths } => show(config_override, paths, output_format).await,
        ConfigCommand::Validate { file } => validate(file.or(config_override), output_format).await,
        ConfigCommand::Generate { out, examples } => generate(out, examples, output_format).await,
    }
}

#[derive(Serialize)]
struct ConfigShowOutput {
    config: NodeConfigManifest,
    #[serde(skip_serializing_if = "Option::is_none")]
    discovery_paths: Option<Vec<String>>,
}

#[derive(Serialize)]
struct ConfigValidateOutput {
    valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// The keys of the file that this version reads nothing from.
    unread_keys: Vec<String>,
    /// The sections an orchestrator needs and the file lacks. It is valid
    /// when `spec.network_layer` alone is missing: the orchestrator starts,
    /// and refuses every agent.
    missing_sections: Vec<&'static str>,
}

#[derive(Serialize)]
struct ConfigGenerateOutput {
    path: String,
    examples: bool,
    needed_beside_the_file: Vec<String>,
}

async fn show(
    config_override: Option<PathBuf>,
    show_paths: bool,
    output_format: OutputFormat,
) -> Result<()> {
    let config = NodeConfigManifest::load_or_default(config_override.clone())
        .context("Failed to load configuration")?;

    if output_format.is_structured() {
        let discovery_paths = show_paths.then(|| {
            let mut paths = vec![
                config_override
                    .as_ref()
                    .map(|path| format!("--config: {}", path.display()))
                    .unwrap_or_else(|| "--config: (not set)".to_string()),
                format!(
                    "AEGIS_CONFIG_PATH: {}",
                    std::env::var("AEGIS_CONFIG_PATH").unwrap_or_else(|_| "(not set)".to_string())
                ),
            ];
            paths.extend(listed_filesystem_discovery_paths());
            paths
        });

        return render_serialized(
            output_format,
            &ConfigShowOutput {
                config,
                discovery_paths,
            },
        );
    }

    if show_paths {
        println!("{}", "Configuration discovery paths:".bold());
        if let Some(path) = &config_override {
            println!("  1. --config flag: {}", path.display());
        } else {
            println!("  1. --config flag: {}", "(not set)".dimmed());
        }
        println!(
            "  2. AEGIS_CONFIG_PATH: {}",
            std::env::var("AEGIS_CONFIG_PATH")
                .unwrap_or_else(|_| "(not set)".to_string())
                .dimmed()
        );
        for (index, path) in listed_filesystem_discovery_paths().iter().enumerate() {
            println!("  {}. {path}", index + 3);
        }
        println!();
    }

    println!("{}", "Current configuration:".bold());
    println!();

    // Manifest info
    println!("{}", "Manifest:".bold());
    println!("  API Version: {}", config.api_version);
    println!("  Kind: {}", config.kind);
    println!();

    // Metadata
    println!("{}", "Metadata:".bold());
    println!("  Name: {}", config.metadata.name);
    if let Some(version) = &config.metadata.version {
        println!("  Version: {version}");
    }
    if let Some(labels) = &config.metadata.labels {
        if !labels.is_empty() {
            println!("  Labels:");
            for (key, value) in labels {
                println!("    {key}: {value}");
            }
        }
    }
    println!();

    // Node identity
    println!("{}", "Node Identity:".bold());
    println!("  ID: {}", config.spec.node.id);
    println!("  Type: {:?}", config.spec.node.node_type);
    if let Some(region) = &config.spec.node.region {
        println!("  Region: {region}");
    }
    if !config.spec.node.tags.is_empty() {
        println!("  Tags: {}", config.spec.node.tags.join(", "));
    }
    println!();

    // LLM providers
    println!("{}", "LLM Providers:".bold());
    for provider in &config.spec.llm_providers {
        println!("  {} ({})", provider.name.bold(), provider.provider_type);
        println!("    Endpoint: {}", provider.endpoint);
        println!("    Models: {}", provider.models.len());
        for model in &provider.models {
            println!("      - {} → {}", model.alias, model.model);
        }
    }
    println!();

    // LLM selection strategy
    println!("{}", "LLM Selection:".bold());
    println!("  Strategy: {:?}", config.spec.llm_selection.strategy);
    println!(
        "  Default provider: {}",
        config
            .spec
            .llm_selection
            .default_provider
            .as_deref()
            .unwrap_or("(none)")
    );
    if let Some(fallback) = &config.spec.llm_selection.fallback_provider {
        println!("  Fallback provider: {fallback}");
    }
    println!();

    Ok(())
}

async fn validate(config_path: Option<PathBuf>, output_format: OutputFormat) -> Result<()> {
    if !output_format.is_structured() {
        println!("Validating configuration...");
    }

    let config = NodeConfigManifest::load_or_default(config_path.clone())
        .context("Failed to load configuration")?;

    config
        .validate()
        .context("Configuration validation failed")?;

    // The file that was loaded: none when the defaults were.
    let file = config_path
        .clone()
        .or_else(NodeConfigManifest::discover_config);
    let unread_keys = match file {
        Some(file) => {
            let yaml = std::fs::read_to_string(&file)
                .with_context(|| format!("Failed to read {}", file.display()))?;
            // The parser's error may quote a value of the file.
            NodeConfigManifest::unread_keys(&yaml).map_err(|_| {
                anyhow::anyhow!(
                    "{} could not be looked through for keys that nothing reads",
                    file.display()
                )
            })?
        }
        None => Vec::new(),
    };

    let sections = config.check_sections();

    if output_format.is_structured() {
        let mut missing_sections = config.missing_at_start();
        if config.lacks_network_layer() {
            missing_sections.push("spec.network_layer");
        }
        render_serialized(
            output_format,
            &ConfigValidateOutput {
                valid: sections.is_ok(),
                path: config_path.map(|path| path.display().to_string()),
                unread_keys,
                missing_sections,
            },
        )?;
        return sections.context("Configuration validation failed");
    }

    if sections.is_ok() {
        println!("{}", "✓ Configuration is valid".green());
    }
    // Of a refused file too: a mistyped section is a missing one.
    for key in &unread_keys {
        println!(
            "{}",
            format!("! {key} is not a setting of this version and changes nothing").yellow()
        );
    }
    if sections.is_ok() && config.lacks_network_layer() {
        println!(
            "{}",
            "! spec.network_layer is missing: the orchestrator starts, and refuses every agent and every container step"
                .yellow()
        );
    }

    sections.context("Configuration validation failed")
}

/// Every variable a text value of `value` names as `env:NAME`.
fn named_variables(value: &serde_yaml::Value, names: &mut BTreeSet<String>) {
    match value {
        serde_yaml::Value::String(text) => {
            names.extend(text.strip_prefix("env:").map(str::to_string));
        }
        serde_yaml::Value::Mapping(map) => map.values().for_each(|v| named_variables(v, names)),
        serde_yaml::Value::Sequence(list) => list.iter().for_each(|v| named_variables(v, names)),
        _ => {}
    }
}

/// What an orchestrator needs for its start that stands outside its
/// configuration file `yaml`, one line each.
fn needed_beside_the_file(yaml: &str) -> Result<Vec<String>> {
    let config = NodeConfigManifest::from_yaml_str(yaml)?;
    let mut variables = BTreeSet::new();
    named_variables(&serde_yaml::from_str(yaml)?, &mut variables);

    let mut needed = Vec::new();
    let database = config.spec.database.as_ref();
    if let Some(name) = database.and_then(|db| db.url.expose().strip_prefix("env:")) {
        variables.remove(name);
        needed.push(format!(
            "a PostgreSQL database that answers, its URL in the environment variable {name}"
        ));
    }
    needed.push(
        "the SEAL signing key, an RSA private key as PEM, in the environment variable AEGIS_SEAL_PRIVATE_KEY"
            .to_string(),
    );
    needed.push(format!(
        "the runtime registry, the file {} in the directory the daemon starts in, or where spec.runtime.runtime_registry_path says (`aegis init` writes one)",
        config.spec.runtime.runtime_registry_path
    ));
    if let Some(platform) = &config.spec.platform {
        if let PlatformCaKeyConfig::File { path } = &platform.ca_key {
            if let Some(dir) = path.parent() {
                needed.push(format!(
                    "the directory {}, writable by the orchestrator, which makes its platform CA key there",
                    dir.display()
                ));
            }
        }
        for (service, dir) in platform.first_certificates.volume_services()? {
            needed.push(format!(
                "the directory {}, writable by the orchestrator, which writes the certificate of {} there and does not make the directory",
                dir.display(),
                service.name()
            ));
        }
    }
    if !variables.is_empty() {
        needed.push(format!(
            "the other environment variables the file names: {}",
            variables.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(needed)
}

async fn generate(output: PathBuf, with_examples: bool, output_format: OutputFormat) -> Result<()> {
    let sample = if with_examples {
        include_str!("../../templates/config-with-examples.yaml")
    } else {
        include_str!("../../templates/config-minimal.yaml")
    };

    let needed = needed_beside_the_file(sample).context("The template cannot be read")?;

    std::fs::write(&output, sample)
        .with_context(|| format!("Failed to write config to {output:?}"))?;

    if output_format.is_structured() {
        return render_serialized(
            output_format,
            &ConfigGenerateOutput {
                path: output.display().to_string(),
                examples: with_examples,
                needed_beside_the_file: needed,
            },
        );
    }

    println!(
        "{}",
        format!("✓ Configuration generated: {}", output.display()).green()
    );
    println!();
    if with_examples {
        println!("Its addresses, names and certificate paths are examples: put in your own.");
    }
    println!("The orchestrator also needs, outside this file:");
    for one in &needed {
        println!("  - {one}");
    }

    Ok(())
}

/// Filesystem locations `aegis config show --paths` lists, in the order it prints them.
fn listed_filesystem_discovery_paths() -> Vec<String> {
    NodeConfigManifest::discovery_search_path_labels()
}

#[cfg(test)]
mod tests {
    use super::listed_filesystem_discovery_paths;
    use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;

    /// The filesystem paths `discover_config` probes, labelled as `config show` prints them.
    /// Built here from the same locations discovery opens, not from the show helper,
    /// so a drift between the two lists fails this test.
    fn paths_discover_config_probes() -> Vec<String> {
        let mut paths = vec!["./aegis-config.yaml".to_string()];
        if dirs_next::home_dir().is_some() {
            paths.push("~/.aegis/aegis-config.yaml".to_string());
        }
        #[cfg(unix)]
        paths.push("/etc/aegis/aegis-config.yaml".to_string());
        #[cfg(windows)]
        {
            let system = std::env::var_os("ProgramData")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("Aegis")
                .join("aegis-config.yaml");
            paths.push(system.display().to_string());
        }
        paths
    }

    /// The shared probe list and the labels `config show` prints name the same files.
    #[test]
    fn discovery_search_paths_match_the_labels_config_show_prints() {
        let probed = NodeConfigManifest::discovery_search_paths();
        let labels = listed_filesystem_discovery_paths();
        assert_eq!(probed.len(), labels.len());
        assert_eq!(labels, paths_discover_config_probes());
        for path in &probed {
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some("aegis-config.yaml")
            );
        }
    }

    /// A person who follows `aegis config show --paths` must be told the
    /// files discovery actually opens, in the same order.
    #[test]
    fn config_show_paths_equal_discover_config_probes_in_order() {
        assert_eq!(
            listed_filesystem_discovery_paths(),
            paths_discover_config_probes(),
            "config show must list the paths discover_config probes, in order"
        );
    }

    /// The configuration `aegis config generate` writes bounds every model
    /// call: each chat model entry of both templates carries a positive
    /// `attempt_timeout_secs`, without which the node refuses to start, and
    /// each template's `llm_providers` and `llm_selection` validate.
    #[test]
    fn the_generated_templates_bound_every_model_call() {
        for (name, yaml) in [
            (
                "config-minimal.yaml",
                include_str!("../../templates/config-minimal.yaml"),
            ),
            (
                "config-with-examples.yaml",
                include_str!("../../templates/config-with-examples.yaml"),
            ),
        ] {
            let doc: serde_yaml::Value =
                serde_yaml::from_str(yaml).unwrap_or_else(|e| panic!("{name} parses: {e}"));
            let mut manifest = NodeConfigManifest::default();
            manifest.spec.llm_providers =
                serde_yaml::from_value(doc["spec"]["llm_providers"].clone())
                    .unwrap_or_else(|e| panic!("{name}: llm_providers parse: {e}"));
            manifest.spec.llm_selection =
                serde_yaml::from_value(doc["spec"]["llm_selection"].clone())
                    .unwrap_or_else(|e| panic!("{name}: llm_selection parses: {e}"));
            for provider in &manifest.spec.llm_providers {
                for model in &provider.models {
                    assert!(
                        matches!(model.attempt_timeout_secs, Some(secs) if secs > 0),
                        "{name}: {}/{} carries no attempt_timeout_secs",
                        provider.name,
                        model.alias
                    );
                }
            }
            manifest
                .validate()
                .unwrap_or_else(|e| panic!("{name}: the model configuration is refused: {e}"));
        }
    }

    /// A generated template sets nothing that is read by nobody.
    #[test]
    fn the_generated_templates_hold_no_key_that_nothing_reads() {
        for (name, yaml) in [
            (
                "config-minimal.yaml",
                include_str!("../../templates/config-minimal.yaml"),
            ),
            (
                "config-with-examples.yaml",
                include_str!("../../templates/config-with-examples.yaml"),
            ),
        ] {
            let unread = NodeConfigManifest::unread_keys(yaml)
                .unwrap_or_else(|e| panic!("{name} reads: {e}"));
            assert!(unread.is_empty(), "{name}: {unread:?}");
        }
    }

    /// The orchestrator does not start without `spec.platform` (AEGIS
    /// ADR-171): every generated template carries one that parses, with the
    /// temporal worker's first certificate written where it is named.
    #[test]
    fn the_generated_templates_carry_the_platform_listener() {
        use aegis_orchestrator_core::domain::node_config::{PlatformCaKeyConfig, PlatformConfig};
        for (name, yaml) in [
            (
                "config-minimal.yaml",
                include_str!("../../templates/config-minimal.yaml"),
            ),
            (
                "config-with-examples.yaml",
                include_str!("../../templates/config-with-examples.yaml"),
            ),
        ] {
            let doc: serde_yaml::Value =
                serde_yaml::from_str(yaml).unwrap_or_else(|e| panic!("{name} parses: {e}"));
            let platform: PlatformConfig = serde_yaml::from_value(doc["spec"]["platform"].clone())
                .unwrap_or_else(|e| panic!("{name}: spec.platform parses: {e}"));
            assert_eq!(platform.port, 50057, "{name}");
            // Under the unit's StateDirectory, which the daemon may write
            // under ProtectSystem=strict.
            let PlatformCaKeyConfig::File { path } = &platform.ca_key else {
                panic!("{name}: the CA's key is not a file");
            };
            assert!(
                path.starts_with("/var/lib/aegis/"),
                "{name}: {}",
                path.display()
            );
            let services = platform.first_certificates.volume_services().unwrap();
            assert_eq!(
                services.len(),
                1,
                "{name}: the temporal worker's certificate directory"
            );
            for (_, dir) in &services {
                assert!(
                    dir.starts_with("/var/lib/aegis/"),
                    "{name}: {}",
                    dir.display()
                );
            }
        }
        let unit = include_str!("../../templates/aegis.service");
        assert!(
            unit.lines().any(|l| l.trim() == "StateDirectory=aegis"),
            "the daemon's unit gives it no /var/lib/aegis to make its platform CA key in"
        );
    }
}
