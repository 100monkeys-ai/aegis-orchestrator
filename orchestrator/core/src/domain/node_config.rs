// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Node Configuration Domain Types
//!
//! Represents the runtime configuration of an **Aegis Node** — the machine
//! running the orchestrator host service. Loaded from `aegis-config.yaml`
//! at startup and validated before any other subsystem initialises.
//!
//! ## Top-Level Sections
//! | Section | Purpose |
//! |---------|---------|
//! | `runtime` | Docker socket path, Firecracker binary (Phase 2) |
//! | `storage` | SeaweedFS filer endpoints, local volume root |
//! | `nfs_gateway` | Bind address / port for NFS Server Gateway |
//! | `llm` | Provider credentials and model aliases |
//! | `secrets.backend` | Secrets backend connection (ADR-034) |
//! | `telemetry` | OTLP exporter endpoints |
//!
//! See AGENTS.md §Aegis Node, §Aegis Host.

// Node Configuration Types - Implements NODE_CONFIGURATION_SPEC_V1.md
//
// Defines the configuration schema for AEGIS Agent Host nodes, including:
// - Kubernetes-style manifest format (apiVersion/kind/metadata/spec)
// - Node identity and capabilities
// - LLM provider configuration (BYOLLM support)
// - Model alias mapping for provider independence
// - LLM selection strategies
// - Network and observability settings

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use tracing::warn;

use crate::domain::cluster::{EffectiveConfigValidator, MergedConfig};
use crate::domain::local_config::LocalConfig;
use crate::domain::secrets::{SensitiveString, SensitiveUrl};

/// Top-level Kubernetes-style node configuration manifest
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfigManifest {
    /// API version (must be "100monkeys.ai/v1")
    #[serde(rename = "apiVersion")]
    pub api_version: String,

    /// Resource kind (must be "NodeConfig")
    pub kind: String,

    /// Node metadata (name, labels, version)
    pub metadata: ManifestMetadata,

    /// Node configuration specification
    pub spec: NodeConfigSpec,
}

/// Minimal configuration subset needed to establish database connectivity and
/// controller contact before the full merged config is available (ADR-060 §4).
///
/// Extracted from `NodeConfigManifest` via [`NodeConfigManifest::bootstrap`].
/// The full effective config is obtained by merging database layers over the
/// bootstrap seed once the database pool is available.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootstrapConfig {
    /// Node identifier (from `spec.node.id`).
    pub node_id: String,
    /// Node role in the cluster (from `spec.cluster.role`).
    pub role: NodeRole,
    /// Database connection settings (required to reach the config layers table).
    pub database: Option<DatabaseConfig>,
    /// Controller endpoint for worker/hybrid nodes to reach the controller.
    pub controller_endpoint: Option<SensitiveUrl>,
    /// Path to the persistent Ed25519 keypair for node authentication.
    pub node_keypair_path: PathBuf,
}

/// Manifest metadata (Kubernetes-style)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestMetadata {
    /// Human-readable node name (unique identifier)
    pub name: String,

    /// Optional: Configuration version for tracking
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    /// Optional: Labels for categorization and discovery
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<HashMap<String, String>>,
}

/// Credentials for pulling container images from a private container registry (ADR-045).
///
/// Sourced from `spec.registry_credentials` in `aegis-config.yaml`.
/// The `registry` field is compared with the resolved image reference by whole
/// parts (`"ghcr.io"` matches `"ghcr.io/myorg/agent:v1.0"`, and no longer host name).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistryCredentials {
    /// The registry's host name with its port, alone or with a path in it
    /// (e.g. `"ghcr.io"`, `"registry.example.com:5000"`).
    pub registry: String,
    /// Username for HTTP Basic authentication with the Docker registry API.
    pub username: String,
    /// Password or personal access token.
    /// Supports `env:VAR_NAME` syntax for environment variable substitution.
    pub password: SensitiveString,
}

/// Node configuration specification (content under spec:)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfigSpec {
    /// Node identity and capabilities
    pub node: NodeIdentity,

    /// Image tag for AEGIS-owned Docker images (e.g. `"0.1.0-pre-alpha"`).
    /// Written by `aegis init --tag <TAG>` and updated by `aegis update`.
    /// Defaults to `env!("CARGO_PKG_VERSION")` when absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_tag: Option<String>,

    /// LLM provider configurations
    #[serde(default)]
    pub llm_providers: Vec<LLMProviderConfig>,

    /// LLM selection strategy
    #[serde(default)]
    pub llm_selection: LLMSelection,

    /// Runtime configuration
    #[serde(default)]
    pub runtime: RuntimeConfig,

    /// Network configuration (for edge nodes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<NetworkConfig>,

    /// Observability configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observability: Option<ObservabilityConfig>,

    /// Where volumes are kept. The daemon does not start without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage: Option<StorageConfig>,

    /// What the approval gate knows of tools the orchestrator does not serve
    /// itself, such as the SEAL gateway's, keyed by tool name pattern (AEGIS
    /// ADR-126 D1 and its Update of 2026-10-04 clause 1; ADR-132's Update).
    /// The orchestrator runs no MCP server of its own: an external tool comes
    /// through the SEAL gateway (ADR-132 G1, G4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_capabilities: Option<Vec<ToolCapabilityConfig>>,

    /// Built-in dispatchers configurations (e.g. cmd.run) (ADR-040)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub builtin_dispatchers: Option<Vec<BuiltinDispatcherConfig>>,

    /// Private container registry credentials for pulling images (ADR-045).
    /// Each entry covers one registry host prefix.
    #[serde(default)]
    pub registry_credentials: Vec<RegistryCredentials>,

    /// Database configuration (PostgreSQL). The daemon does not start without
    /// it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub database: Option<DatabaseConfig>,

    /// Temporal workflow engine configuration (ADR-022)
    /// If omitted, Temporal connection uses defaults (address: "temporal:7233").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temporal: Option<TemporalConfig>,

    /// Cortex (Learning & Memory) gRPC service configuration (ADR-042)
    /// If omitted, the orchestrator runs in memoryless mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cortex: Option<CortexConfig>,

    /// Secrets management configuration (ADR-034).
    /// Placed at `spec.secrets` in `aegis-config.yaml`.
    /// If omitted, the orchestrator uses `MockSecretStore` (dev/test only, logs a warning).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secrets: Option<SecretsConfig>,

    /// SEAL protocol configuration (ADR-035)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seal: Option<SealConfig>,

    /// Cluster configuration (ADR-059)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cluster: Option<ClusterConfig>,

    /// The platform listener: mutual TLS between AEGIS's own services, under
    /// the platform CA (AEGIS ADR-171). The daemon does not start without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<PlatformConfig>,

    /// Named security contexts for SEAL (ADR-035)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub security_contexts: Option<Vec<SecurityContextDefinition>>,

    /// The network layer of this node's runs (AEGIS ADR-169 D5, D7, D8).
    /// Absent: a run's containers are given no network layer, and a step
    /// is refused at its start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_layer: Option<NetworkLayerConfig>,

    /// The in-process event bus (AEGIS ADR-030). Absent: its defaults.
    #[serde(default)]
    pub event_bus: EventBusConfig,

    /// How the bodies of HTTP requests arrive. Absent: its defaults.
    #[serde(default)]
    pub request_bodies: RequestBodyLimits,

    /// Limits on the pipelines this node runs (AEGIS ADR-050, Update of
    /// 2026-12-21, E7 item 7). Absent: the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci: Option<CiConfig>,

    /// The harness children this node runs (AEGIS ADR-172 D2): the profiles
    /// it adds to the built-in `claude-code`, `grok` and `codex`. Absent: the
    /// built-in ones alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<crate::domain::harness::HarnessConfig>,

    /// OIDC IAM configuration (ADR-041)
    /// If omitted, all auth middleware is disabled (pass-through for local development).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iam: Option<IamConfig>,

    /// gRPC authentication configuration (ADR-041)
    /// If omitted, gRPC endpoints are unauthenticated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grpc_auth: Option<GrpcAuthConfig>,

    /// External SEAL tooling gateway configuration (ADR-053).
    /// If omitted, orchestrator does not forward unknown tools to the gateway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seal_gateway: Option<SealGatewayConfig>,

    /// Where workflow runs' code trees live (AEGIS ADR-147): the
    /// `seal_gateway.remote_servers` entry a run's tree calls go to. If
    /// omitted, the one entry grounded with `cortex.ground` is used, when
    /// exactly one is ([`crate::domain::run_tree::RunTreeServer`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trees: Option<TreesConfig>,

    /// This node is a build host for `image.build` states, for the one
    /// tenant it names (AEGIS ADR-174 D1, D2). Absent: the node builds no
    /// image, and such a state is refused before any work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_builds: Option<ImageBuildsConfig>,

    /// Which images a workspace's steps, services, agents and builds may name
    /// on this node. Absent: no registry path is kept, which the start log
    /// says once; an image is named in full all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_images: Option<StepImagesConfig>,

    /// Whose Carbon pipelines run in this node's own room. Absent: every
    /// workspace's, which the start log says once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carbon_pipelines: Option<CarbonPipelinesConfig>,

    /// Whether to deploy vendored built-in agent and workflow templates on startup.
    /// Includes agent-creator-agent, workflow-generator-planner-agent, judge agents, etc.
    /// Default: false (disabled). Enable in deployment configs that need agent/workflow generation.
    #[serde(default)]
    pub deploy_builtins: bool,

    /// Force re-deployment of all vendored built-in agents and workflows on startup,
    /// even if they are already registered. Use after a platform upgrade to flush stale
    /// definitions. Accepts `"true"` or `"env:VAR_NAME"`. Default: disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_deploy_builtins: Option<String>,

    /// Maximum number of executions returned by a single `list_executions` request.
    /// Protects against excessive memory usage. Defaults to 1000 if not configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_execution_list_limit: Option<usize>,

    /// Stripe billing configuration (SaaS mode only).
    /// If omitted, billing endpoints return 501 Not Implemented.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing: Option<BillingConfig>,

    /// Zaru consumer product configuration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zaru: Option<ZaruConfig>,

    /// OAuth 2.0 providers users may connect a credential through (ADR-078,
    /// AEGIS ADR-125 D2). Each entry becomes one provider of the credential
    /// service's registry; an absent block leaves the registry empty and
    /// every initiate answers that the provider is not configured.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oauth_providers: Vec<OAuthProviderEntry>,

    /// `spec.goals` (AEGIS ADR-131 D7): the bounds of a goal and the
    /// thresholds its verdicts are read by. Absent, the record's values.
    #[serde(default)]
    pub goals: GoalsConfig,

    /// The connections the HTTP server holds open. Absent: its defaults.
    #[serde(default)]
    pub http_connections: HttpConnectionLimits,

    /// `spec.vault` (AEGIS ADR-150 V10): which confidential clients may keep
    /// the secrets of their own sessions in the vault. Absent, none may.
    #[serde(default)]
    pub vault: VaultConfig,
    /// `spec.workload_identity` (AEGIS ADR-164 W1): the deployment's public
    /// API origin, which also names this deployment as the issuer of its SEAL
    /// security tokens (the JWKS roll). A trusted issuer's tokens must carry
    /// the audience `<api_origin>/tenants/<tenant id>`. Absent: no public origin,
    /// and no issuer can be trusted.
    #[serde(default)]
    pub workload_identity: WorkloadIdentityConfig,
    /// `spec.app_connections` (AEGIS ADR-157, Update of 2026-12-30, R12):
    /// where the short-lived tokens of a connection that holds an App's key
    /// are fetched. No connection names that address itself.
    #[serde(default)]
    pub app_connections: AppConnectionsConfig,
}

/// `spec.app_connections`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConnectionsConfig {
    /// The https address of the provider's API; an App's signature is sent
    /// there and nowhere else.
    #[serde(default = "default_app_token_address")]
    pub token_address: String,
}

fn default_app_token_address() -> String {
    "https://api.github.com".to_string()
}

impl Default for AppConnectionsConfig {
    fn default() -> Self {
        Self {
            token_address: default_app_token_address(),
        }
    }
}

impl AppConnectionsConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        let url = url::Url::parse(&self.token_address)
            .map_err(|e| anyhow::anyhow!("spec.app_connections.token_address is not a URL: {e}"))?;
        let plain = url.scheme() == "https"
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        if !plain {
            anyhow::bail!(
                "spec.app_connections.token_address must be an https address without a user, a query or a fragment"
            );
        }
        Ok(())
    }
}

/// `spec.http_connections`: the connections the daemon's HTTP server holds
/// open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConnectionLimits {
    /// The most one address holds at a time, an IPv6 address counted with
    /// its /64 network. The proxies of
    /// `spec.workload_identity.trusted_proxies` are not counted. Default 8192:
    /// many senders can arrive from one address.
    pub per_address: usize,
    /// How long a connection may take to send a request's headers, the wait
    /// for the next request included. Default 120, longer than HTTP clients
    /// keep an unused connection, so that they close it and not the node.
    pub headers_within_secs: u64,
}

impl Default for HttpConnectionLimits {
    fn default() -> Self {
        Self {
            per_address: 8192,
            headers_within_secs: 120,
        }
    }
}

impl HttpConnectionLimits {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.per_address == 0 {
            anyhow::bail!("spec.http_connections.per_address must be at least 1");
        }
        if !(1..=600).contains(&self.headers_within_secs) {
            anyhow::bail!(
                "spec.http_connections.headers_within_secs must be between 1 and 600, got {}",
                self.headers_within_secs
            );
        }
        Ok(())
    }
}

/// `spec.vault` (AEGIS ADR-150 V10). Node configuration, never a client id
/// in code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VaultConfig {
    /// The Keycloak client ids whose service accounts may write, read and
    /// delete client secrets under their own paths. Absent or empty, none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub client_secret_clients: Vec<String>,
}

impl VaultConfig {
    /// Whether `client_id` is a declared client.
    pub fn declares_client(&self, client_id: &str) -> bool {
        !client_id.is_empty() && self.client_secret_clients.iter().any(|c| c == client_id)
    }
}

/// One entry of `spec.oauth_providers` (AEGIS ADR-125 D2).
///
/// `client_id` and `client_secret` take the `env:VAR_NAME` form, resolved
/// when the daemon builds its registry; `client_secret` is held as a
/// [`SensitiveString`] so the configuration prints it redacted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthProviderEntry {
    /// The provider's name as credential bindings carry it, e.g. `google`.
    pub provider: String,
    /// The name a client shows for this provider, e.g. `Google`; absent,
    /// the provider string (AEGIS ADR-125, Update of 2026-10-04, clause 2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The provider's authorization endpoint; HTTPS. A URL can carry a
    /// credential, so it prints redacted.
    pub authorization_url: SensitiveUrl,
    /// The provider's token endpoint; HTTPS. Prints redacted.
    pub token_url: SensitiveUrl,
    /// The OAuth client id, literal or `env:VAR_NAME`.
    pub client_id: String,
    /// The OAuth client secret, `env:VAR_NAME`; absent for a public client.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<SensitiveString>,
    /// The exact `redirect_uri` values a flow may use; at least one, each an
    /// absolute HTTPS URL.
    pub redirect_uri_allowlist: Vec<String>,
    /// The scopes requested, sent space-separated as `scope`.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Further authorization-request parameters, e.g. `access_type: offline`
    /// and `prompt: consent` for Google.
    #[serde(default)]
    pub extra_authorization_params: std::collections::BTreeMap<String, String>,
}

/// The authorization-request parameters the flow itself sets; an entry's
/// `extra_authorization_params` may not name one.
pub const OAUTH_FLOW_PARAMETERS: [&str; 7] = [
    "response_type",
    "client_id",
    "state",
    "code_challenge",
    "code_challenge_method",
    "redirect_uri",
    "scope",
];

impl OAuthProviderEntry {
    /// Refuse an entry no flow could use safely. Run when the node
    /// configuration is validated and again when the daemon builds its
    /// registry, before any `env:` value is resolved.
    pub fn validate(&self) -> anyhow::Result<()> {
        let p = self.provider.trim();
        if p.is_empty() {
            anyhow::bail!("spec.oauth_providers: an entry has an empty provider");
        }
        if self.client_id.trim().is_empty() || self.client_id.trim() == "env:" {
            anyhow::bail!("spec.oauth_providers[{p}]: client_id must not be empty");
        }
        if let Some(secret) = &self.client_secret {
            if secret.expose().trim().is_empty() || secret.expose().trim() == "env:" {
                anyhow::bail!(
                    "spec.oauth_providers[{p}]: client_secret must not be empty when present"
                );
            }
        }
        for (field, value) in [
            ("authorization_url", &self.authorization_url),
            ("token_url", &self.token_url),
        ] {
            // Read to validate its form; the error does not repeat it.
            let url = url::Url::parse(value.expose()).map_err(|e| {
                anyhow::anyhow!("spec.oauth_providers[{p}]: {field} is not a URL: {e}")
            })?;
            if url.scheme() != "https" {
                anyhow::bail!("spec.oauth_providers[{p}]: {field} must be HTTPS");
            }
        }
        if self.redirect_uri_allowlist.is_empty() {
            anyhow::bail!(
                "spec.oauth_providers[{p}]: redirect_uri_allowlist must hold at least one URI"
            );
        }
        for entry in &self.redirect_uri_allowlist {
            let url = url::Url::parse(entry).map_err(|e| {
                anyhow::anyhow!(
                    "spec.oauth_providers[{p}]: redirect_uri_allowlist entry {entry} is not a URL: {e}"
                )
            })?;
            if url.scheme() != "https" || url.fragment().is_some() {
                anyhow::bail!(
                    "spec.oauth_providers[{p}]: redirect_uri_allowlist entry {entry} must be an HTTPS URL without a fragment"
                );
            }
        }
        for scope in &self.scopes {
            if scope.is_empty()
                || scope
                    .chars()
                    .any(|c| c.is_whitespace() || c == '"' || c == '\\')
            {
                anyhow::bail!(
                    "spec.oauth_providers[{p}]: scope {scope:?} must be one non-empty token"
                );
            }
        }
        for key in self.extra_authorization_params.keys() {
            if key.is_empty() {
                anyhow::bail!(
                    "spec.oauth_providers[{p}]: extra_authorization_params has an empty name"
                );
            }
            if OAUTH_FLOW_PARAMETERS.contains(&key.as_str()) {
                anyhow::bail!(
                    "spec.oauth_providers[{p}]: extra_authorization_params may not set {key}, which the flow sets"
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeIdentity {
    /// Unique stable node identifier (UUID recommended)
    /// Note: Human-readable name is in metadata.name
    pub id: String,

    /// Node type
    #[serde(rename = "type")]
    pub node_type: NodeType,

    /// Geographic region (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,

    /// Capability tags for execution_targets matching
    #[serde(default)]
    pub tags: Vec<String>,

    /// Available compute resources
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources: Option<NodeResources>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeType {
    Edge,
    Orchestrator,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeResources {
    /// The CPUs this node lends to workflow steps, beside what else it runs
    /// (AEGIS ADR-152, Update `steps-by-size-2026-12-23`, P1). Named together
    /// with `memory_gb`; with neither, core reads the machine when it starts
    /// and keeps a reserve. `0` in both takes no step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_cores: Option<u32>,

    /// The GiB of memory it lends to them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_gb: Option<u32>,

    /// Disk space in GB
    #[serde(default)]
    pub disk_gb: u32,

    /// Number of GPUs available
    #[serde(default)]
    pub gpu_count: u32,

    /// Total VRAM in GB
    #[serde(default)]
    pub vram_gb: u32,

    /// GPU available (legacy flag, kept for compatibility but preferred to use count)
    #[serde(default)]
    pub gpu: bool,

    /// The disk space in GB this node keeps free of workflow steps, on the
    /// disk with its container engine's store. While less is free, no new
    /// step goes to this node, an image pull for a step ends, and an image
    /// build waits. When the space goes on falling, the step that holds the
    /// most is stopped, and so is a running image build. Absent or `0`,
    /// nothing is kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_reserve_gb: Option<u32>,
}

impl NodeResources {
    /// The CPUs and the GiB this node lends to workflow steps, or `None` when
    /// it leaves them to its machine.
    pub fn lends(&self) -> Option<(u32, u32)> {
        self.cpu_cores.zip(self.memory_gb)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LLMProviderConfig {
    /// Unique provider name (e.g., "ollama-local", "openai")
    pub name: String,

    /// Provider type
    #[serde(rename = "type")]
    pub provider_type: String, // "ollama", "openai", "anthropic", "gemini", "openai-compatible"

    /// API endpoint URL
    pub endpoint: SensitiveUrl,

    /// API key (supports "env:VAR_NAME" for environment variables)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SensitiveString>,

    /// Request headers sent on every request to this provider, beside
    /// `Authorization` (AEGIS ADR-124 D3), e.g. `cf-aig-gateway-id`, which
    /// routes a Workers AI request through a Cloudflare AI Gateway. Sent by
    /// the `openai` and `openai-compatible` adapters. A header value is
    /// configuration, not a secret; the key has its own field, so a header
    /// named `authorization`, in any letter case, is refused by `validate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,

    /// Whether this provider is active
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Available models on this provider
    pub models: Vec<ModelConfig>,
}

impl LLMProviderConfig {
    /// Returns `true` when this provider runs inference locally (no external API call).
    ///
    /// Local provider types: `"ollama"`, `"openai-compatible"` (e.g. LM Studio, vLLM).
    /// Cloud provider types: `"openai"`, `"anthropic"`, `"gemini"`.
    /// Used by `ProviderRegistry::build_alias_map` to implement `LLMSelectionStrategy`.
    pub fn is_local(&self) -> bool {
        matches!(self.provider_type.as_str(), "ollama" | "openai-compatible")
    }
}

impl ModelConfig {
    /// True for an image generation model: its capabilities carry
    /// `image_generation`.
    pub fn generates_images(&self) -> bool {
        self.capabilities
            .iter()
            .any(|c| c == crate::domain::vision::IMAGE_GENERATION_CAPABILITY)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    /// Model alias used in agent manifests (e.g., "default", "fast", "smart")
    pub alias: String,

    /// Actual model identifier for the provider API
    pub model: String,

    /// Model capabilities: `chat`, `embedding`, `reasoning`, `vision`,
    /// `code`, `structured_output`, or `image_generation`. An alias with
    /// `image_generation` is an image generation model, bound to an image
    /// provider and never to a language model (AEGIS ADR-143 I1). An alias
    /// with `structured_output` is sent a judge's verdict schema as
    /// `response_format` `json_schema` on an `openai` or `openai-compatible`
    /// provider; declare it only for a model measured to honour it (zaru
    /// ITEM-666).
    pub capabilities: Vec<String>,

    /// Maximum context window size in tokens
    pub context_window: u32,

    /// Cost per 1,000 tokens (0.0 for local models)
    #[serde(default)]
    pub cost_per_1k_tokens: f64,

    /// Maximum output tokens for this model alias.
    /// Overrides the `GenerationOptions` default (8192) when set.
    /// Useful for models like Gemini 2.5 Pro whose thinking mode consumes
    /// output tokens for internal reasoning before producing visible output.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,

    /// Optional temperature override for this model alias.
    #[serde(default)]
    pub temperature: Option<f32>,

    /// Another alias this alias falls back to, tried once after the
    /// provider's time limit on this alias's own model (a Workers AI 408 with
    /// code 3046), with the named alias's own `max_output_tokens` and
    /// `temperature`. Every other failure behaves as it does without it, and
    /// an alias that names one never reaches `llm_selection.fallback_provider`.
    /// The per-alias fallback decision of 2026-10-04, after AEGIS ADR-124's
    /// measured 120 s limit of `smart`. One level only: `validate` refuses a
    /// name no enabled provider maps, the alias itself, and an alias that
    /// itself names a fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_alias: Option<String>,

    /// Bound in seconds on one attempt of a model call on this alias (AEGIS
    /// ADR-124, Update of 2026-12-17 `update-2026-12-17-bounds-per-alias`,
    /// clause 1). An attempt not answered when it elapses ends the call with
    /// the timeout error and is not sent again to the same model (clause 2).
    /// It is also the per-call bound of an agent on this alias that writes no
    /// `llm_timeout_seconds` (clause 4). Required, and a positive number, on
    /// every entry but an image generation one: `validate` refuses a chat
    /// entry without it, because an unbounded model call is how a run hangs
    /// forever. An image generation entry refuses it: its calls go to the
    /// image adapter, which bounds each request itself, and nothing would
    /// read the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_timeout_secs: Option<u64>,
}

/// `spec.llm_selection`. A model call's bounds are its alias's
/// (`ModelConfig::attempt_timeout_secs`), so no key here bounds a call, and
/// an unknown key is refused (AEGIS ADR-124, Update of 2026-12-17).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LLMSelection {
    /// Selection strategy when multiple providers match
    #[serde(default)]
    pub strategy: LLMSelectionStrategy,

    /// Default provider name when no preference specified
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,

    /// Fallback provider if primary fails, for an alias whose model entry
    /// names no `fallback_alias`; resolved to that provider's first model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_provider: Option<String>,

    /// Maximum retry attempts on failure
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,

    /// Delay between retries in milliseconds
    #[serde(default = "default_retry_delay")]
    pub retry_delay_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum LLMSelectionStrategy {
    #[default]
    PreferLocal,
    PreferCloud,
    CostOptimized,
    LatencyOptimized,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeConfig {
    /// Path to bootstrap script for agent containers
    /// Default: "assets/bootstrap.py" (relative to orchestrator binary)
    #[serde(default = "default_bootstrap_script")]
    pub bootstrap_script: String,

    /// Default isolation mode for agent execution
    /// Options: "docker", "firecracker", "inherit", "process"
    /// Default: "inherit" (uses whatever the parent process provides)
    #[serde(default = "default_isolation_mode")]
    pub default_isolation: String,

    /// Path to container runtime socket (for Docker/Podman-based isolation)
    /// Default: platform-specific container socket path (Unix) or named pipe (Windows)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_socket_path: Option<String>,

    /// Orchestrator URL for agent containers to call back to
    /// Used by agent bootstrap scripts to reach the LLM proxy endpoint
    /// Supports env:VAR_NAME syntax for environment variable substitution
    /// Default: "http://localhost:8088" (local development)
    /// Docker deployments should override to "http://aegis-runtime:8088"
    #[serde(default = "default_orchestrator_url")]
    pub orchestrator_url: SensitiveUrl,

    /// NFS server hostname/IP for volume mounts (ADR-036)
    /// Used by the Docker daemon on the host operating system to mount NFS volumes.
    /// CRITICAL: Must be resolvable from the Host Environment where the Docker daemon runs, NOT the container network.
    /// Supports env:VAR_NAME syntax for environment variable substitution.
    /// Examples for local development:
    /// - "127.0.0.1" (WSL2/Linux Native with exposed port 2049)
    /// - "host.docker.internal" (Docker Desktop on Mac/Windows)
    /// - "172.17.0.1" (Docker bridge gateway IP)
    ///   Examples for production:
    /// - "192.168.1.10" (example physical host IP address for Firecracker VMs or remote hosts)
    ///   Default: "127.0.0.1" (covers local native daemon and WSL2 deployments)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nfs_server_host: Option<String>,

    /// NFS server port (ADR-036)
    /// Default: 2049
    #[serde(default = "default_nfs_port")]
    pub nfs_port: u16,

    /// NFS server mountport (ADR-036)
    /// Default: 2049
    #[serde(default = "default_nfs_port")]
    pub nfs_mountport: u16,

    /// Path to the StandardRuntime registry YAML file (ADR-043).
    /// Resolves language+version pairs to deterministic Docker images.
    /// Default: "runtime-registry.yaml" (relative to daemon working directory)
    #[serde(default = "default_runtime_registry_path")]
    pub runtime_registry_path: String,

    /// Host directory prefix for FUSE mountpoints (ADR-107).
    /// Each volume gets a FUSE mount at `{fuse_mount_prefix}/{volume_id}`.
    /// Default: `/tmp/aegis-fuse-mounts`
    pub fuse_mount_prefix: Option<String>,

    /// gRPC endpoint for the host-side FUSE daemon's FuseMountService (ADR-107).
    /// When set, the orchestrator delegates FUSE mount/unmount operations to
    /// this endpoint rather than managing them in-process. The daemon's socket
    /// file is named as `unix:///path`.
    /// Supports env:VAR_NAME syntax for environment variable substitution.
    /// Default: None (FUSE transport disabled; falls back to in-process daemon)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuse_daemon_endpoint: Option<SensitiveUrl>,

    /// Socket file on which the orchestrator serves `FsalService` to its
    /// host's FUSE daemon, beside the gRPC port (ADR-107). Its directory must
    /// be closed to the host's other users; the orchestrator does not start
    /// otherwise. Supports env:VAR_NAME syntax.
    /// Default: None (served on the gRPC port alone)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_service_socket: Option<String>,

    /// How long a container kept by `keep_container_on_failure` is kept
    /// after its execution ends, in hours (zaru ITEM-1464). After it the
    /// reaper removes the container, with its execution's dispatch token and
    /// SEAL material. Default 24, the 24 h of the webhook dedup window and of
    /// the handoff tokens. Retention is never unbounded: a value below 1 is
    /// read as 1, and one above 8760 (a year, ADR-164 V3's longest default
    /// lifetime) as 8760.
    #[serde(default = "default_retained_container_ttl_hours")]
    pub retained_container_ttl_hours: u64,
}

/// The default of [`RuntimeConfig::retained_container_ttl_hours`].
pub const DEFAULT_RETAINED_CONTAINER_TTL_HOURS: u64 = 24;

fn default_retained_container_ttl_hours() -> u64 {
    DEFAULT_RETAINED_CONTAINER_TTL_HOURS
}

impl RuntimeConfig {
    /// [`Self::retained_container_ttl_hours`] as a duration, held to 1 h to
    /// 8760 h.
    pub fn retained_container_ttl(&self) -> chrono::Duration {
        retained_container_ttl_of(self.retained_container_ttl_hours)
    }
}

/// `hours` of retention, held to 1 h to 8760 h (zaru ITEM-1464).
pub fn retained_container_ttl_of(hours: u64) -> chrono::Duration {
    chrono::Duration::hours(hours.clamp(1, 8760) as i64)
}

fn default_runtime_registry_path() -> String {
    "runtime-registry.yaml".to_string()
}

fn default_nfs_port() -> u16 {
    2049
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            bootstrap_script: default_bootstrap_script(),
            default_isolation: default_isolation_mode(),
            container_socket_path: None,
            orchestrator_url: default_orchestrator_url(),
            nfs_server_host: None,
            nfs_port: default_nfs_port(),
            nfs_mountport: default_nfs_port(),
            runtime_registry_path: default_runtime_registry_path(),
            fuse_mount_prefix: None,
            fuse_daemon_endpoint: None,
            file_service_socket: None,
            retained_container_ttl_hours: default_retained_container_ttl_hours(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Orchestrator endpoint (WebSocket URL for edge nodes)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchestrator_endpoint: Option<SensitiveUrl>,

    /// Heartbeat interval in seconds
    #[serde(default = "default_heartbeat")]
    pub heartbeat_interval_seconds: u64,

    /// TLS certificate configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsConfig>,

    /// Network bind address (e.g. "0.0.0.0" or "127.0.0.1")
    #[serde(default = "default_bind_address")]
    pub bind_address: String,

    /// Operator-acknowledged opt-out of the security audit 002 §4.27 gate
    /// that refuses to start when `bind_address` is non-loopback and `tls`
    /// is unset.
    ///
    /// Set `true` only when TLS is terminated UPSTREAM of this pod by a
    /// trusted-network ingress (e.g. Caddy in the `aegis-zaru-edge` pod) and
    /// the bound endpoint is therefore only reachable from inside the
    /// trusted pod-network. The validator emits a `WARN`-level entry on
    /// every boot so the override is visible in startup logs and audit
    /// trails. Setting this `true` on a publicly-exposed host is a serious
    /// security regression.
    #[serde(default)]
    pub allow_insecure_bind: bool,

    /// HTTP API port
    #[serde(default = "default_api_port")]
    pub port: u16,

    /// gRPC API port
    #[serde(default = "default_grpc_port")]
    pub grpc_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TlsConfig {
    /// Path to TLS certificate
    pub cert_path: String,

    /// Path to TLS private key
    pub key_path: String,

    /// Path to CA certificate (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservabilityConfig {
    /// Logging configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingConfig>,

    /// Metrics configuration
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<MetricsConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// The daemon's log level: error, warn, info, debug or trace. `RUST_LOG`,
    /// then `--log-level` or `AEGIS_LOG_LEVEL`, go before it.
    #[serde(default = "default_log_level")]
    pub level: String,

    /// The daemon's log format: "text" or "json". `AEGIS_LOG_FORMAT` goes
    /// before it.
    #[serde(default = "default_log_format")]
    pub format: String,

    /// A file the daemon's log is added to, besides stdout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,

    /// OTLP collector endpoint.
    /// E.g. "http://localhost:4317" or "<https://otlp.datadoghq.com>"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otlp_endpoint: Option<SensitiveUrl>,

    /// OTLP protocol. Defaults to `grpc`.
    #[serde(default)]
    pub otlp_protocol: OtlpProtocol,

    /// Static headers to inject into OTLP requests (e.g. for API keys).
    #[serde(default)]
    pub otlp_headers: std::collections::BTreeMap<String, SensitiveString>,

    /// Minimum log level to export to OTLP. Defaults to "info".
    /// Local file/stdout logging retains its own level control.
    #[serde(default = "default_log_level")]
    pub min_level: String,

    /// Override the default service name ("aegis-orchestrator").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,

    /// Batch processing configuration.
    #[serde(default)]
    pub batch: OtlpBatchConfig,

    /// TLS configuration for the OTLP exporter.
    #[serde(default)]
    pub tls: OtlpTlsConfig,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            file: None,
            otlp_endpoint: None,
            otlp_protocol: OtlpProtocol::default(),
            otlp_headers: std::collections::BTreeMap::new(),
            min_level: default_log_level(),
            service_name: None,
            batch: OtlpBatchConfig::default(),
            tls: OtlpTlsConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OtlpProtocol {
    #[default]
    Grpc,
    Http,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtlpBatchConfig {
    /// Maximum number of log records held in memory before the oldest are dropped.
    #[serde(default = "default_otlp_queue_size")]
    pub max_queue_size: usize,
    /// How often the background exporter flushes the batch (milliseconds).
    #[serde(default = "default_otlp_scheduled_delay_ms")]
    pub scheduled_delay_ms: u64,
    /// Max batch size in log records. Default: 512.
    #[serde(default = "default_otlp_max_export_batch_size")]
    pub max_export_batch_size: usize,
    /// Batch export timeout in milliseconds. Default: 10000.
    #[serde(default = "default_otlp_export_timeout_ms")]
    pub export_timeout_ms: u64,
}

impl Default for OtlpBatchConfig {
    fn default() -> Self {
        Self {
            max_queue_size: default_otlp_queue_size(),
            scheduled_delay_ms: default_otlp_scheduled_delay_ms(),
            max_export_batch_size: default_otlp_max_export_batch_size(),
            export_timeout_ms: default_otlp_export_timeout_ms(),
        }
    }
}

fn default_otlp_queue_size() -> usize {
    2048
}

fn default_otlp_scheduled_delay_ms() -> u64 {
    5000
}

fn default_otlp_max_export_batch_size() -> usize {
    512
}

fn default_otlp_export_timeout_ms() -> u64 {
    10000
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtlpTlsConfig {
    /// Verify the collector's TLS certificate. Default: true.
    #[serde(default = "default_true")]
    pub verify: bool,
    /// Path to custom CA certificate PEM file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<PathBuf>,
}

impl Default for OtlpTlsConfig {
    fn default() -> Self {
        Self {
            verify: true,
            ca_cert_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsConfig {
    /// Enable metrics exposition
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Metrics endpoint bind address.
    ///
    /// Security audit 002 finding 4.37.18: defaults to `127.0.0.1` (loopback)
    /// to prevent unauthenticated network exposure of the Prometheus scrape
    /// endpoint. Operators who need to expose metrics off-host MUST set this
    /// explicitly to a non-loopback address (e.g. `0.0.0.0`) AND front the
    /// endpoint with an authenticating reverse proxy. The value is consumed
    /// by `infrastructure::telemetry::init_metrics`.
    #[serde(default = "default_metrics_bind_address")]
    pub bind_address: String,

    /// Metrics endpoint port
    #[serde(default = "default_metrics_port")]
    pub port: u16,

    /// Metrics path (e.g., "/metrics")
    #[serde(default = "default_metrics_path")]
    pub path: String,

    /// The cluster Prometheus the operator graphs are read from (ADR-152),
    /// e.g. `http://10.201.0.1:9090`; `env:VAR` resolves at use. Absent: the
    /// metrics endpoint answers that no metrics source is configured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_url: Option<String>,
}

/// Storage configuration for distributed agent file systems
/// Related: ADR-032 Unified Storage via SeaweedFS, ADR-036 NFS Server Gateway
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Storage backend: "seaweedfs", "local_host", or "opendal_memory"
    /// Default: "seaweedfs"
    #[serde(default = "default_storage_backend")]
    pub backend: String,

    /// NFS Server Gateway port (ADR-036)
    /// Default: 2049 (standard NFS port)
    #[serde(default = "default_storage_nfs_port")]
    pub nfs_port: Option<u16>,

    /// SeaweedFS configuration (required if backend: "seaweedfs")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seaweedfs: Option<SeaweedFSConfig>,

    /// Local host filesystem configuration (used if backend: "local_host")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_host: Option<LocalHostStorageConfig>,

    /// OpenDAL configuration (used if backend: "opendal")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opendal: Option<OpenDalConfig>,

    /// Git repository bindings' steps (`spec.storage.git`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<GitStorageConfig>,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            backend: default_storage_backend(),
            nfs_port: default_storage_nfs_port(),
            seaweedfs: None,
            local_host: Some(LocalHostStorageConfig::default()),
            opendal: None,
            git: None,
        }
    }
}

/// The network layer of a node's runs (`spec.network_layer`, AEGIS ADR-169
/// D5, D7, D8 and its Updates of 2026-12-19).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkLayerConfig {
    /// The pool each run takes a /26 and a /28 from, as `a.b.c.d/n`: a /25 or
    /// larger.
    pub subnet_pool: String,
    /// How the network layer joins a run's networks: a one-key map naming
    /// the attachment, as ADR-169 D8 writes it (`{container: {...}}`), not
    /// a YAML tag.
    #[serde(with = "serde_yaml::with::singleton_map")]
    pub attach: NalAttachConfig,
    /// The operator's presets, by name: exact hosts on 443 `tls`, added to
    /// and overriding the built-in ones (D5).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub presets: HashMap<String, Vec<String>>,
    /// Names the network layer may dial although they resolve to a private
    /// address, for a rule that names the host exactly (D7).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub internal_hosts: Vec<String>,
    /// The public addresses of the operator's own servers, which a rule for
    /// any public host, or a wildcard, does not reach (D7, Update of
    /// 2026-12-24, item 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_addresses: Vec<std::net::IpAddr>,
    /// The hosts that are told which run a request comes from, by name: the
    /// network layer adds the run's SEAL attestation to each request it
    /// carries to one of them under a `tls: terminate` rule, and to no other
    /// host (D12).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seal_audiences: Vec<String>,
}

/// How the network layer joins a run's networks (D8, Amended 2026-12-19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum NalAttachConfig {
    /// A containerised orchestrator: this container (or its pod's infra
    /// container), by name or id, joins each run network.
    Container { container: String },
    /// A host-process orchestrator: a sidecar of the orchestrator's own
    /// image joins each run's networks. `image` defaults to the published
    /// image at this build's tag; `run_root` holds each run's sockets.
    Sidecar {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<String>,
        run_root: String,
    },
}

impl NetworkLayerConfig {
    /// Refuse a configuration no run could use.
    pub fn validate(&self) -> anyhow::Result<()> {
        let pool = crate::domain::network_layer::Subnet::parse(&self.subnet_pool)
            .map_err(|e| anyhow::anyhow!("spec.network_layer.subnet_pool: {e}"))?;
        crate::domain::network_layer::SubnetPool::new(pool).map_err(anyhow::Error::msg)?;
        if let NalAttachConfig::Container { container } = &self.attach {
            if container.trim().is_empty() {
                anyhow::bail!("spec.network_layer.attach.container names no container");
            }
        }
        if let NalAttachConfig::Sidecar { run_root, .. } = &self.attach {
            if !run_root.starts_with('/') {
                anyhow::bail!(
                    "spec.network_layer.attach.sidecar.run_root must be an absolute path"
                );
            }
        }
        for (name, hosts) in &self.presets {
            if hosts.is_empty() {
                anyhow::bail!("spec.network_layer.presets.{name} names no host");
            }
        }
        let label = |part: &str| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        };
        for audience in &self.seal_audiences {
            let name = audience.strip_suffix('.').unwrap_or(audience);
            if name.len() > 253
                || name.parse::<std::net::IpAddr>().is_ok()
                || !name.split('.').all(label)
            {
                anyhow::bail!(
                    "spec.network_layer.seal_audiences: {audience:?} is not a host name; write \
                     the name alone, with no scheme, port, path or wildcard"
                );
            }
        }
        Ok(())
    }
}

/// How the git steps of repository bindings run (`spec.storage.git`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitStorageConfig {
    /// The container network every git step (clone, fetch, commit, push,
    /// diff on a volume that is not a host directory) runs on. Supports
    /// `env:VAR_NAME`. Absent or empty, a git step has no network and reaches
    /// no git host (AEGIS ADR-136 G12).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_network: Option<String>,
}

/// The certificate shown to the SeaweedFS filer's gRPC
/// (`spec.storage.seaweedfs.grpc_tls`). The files are read again when they are
/// renewed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilerGrpcTlsConfig {
    /// Path to the certificate, PEM.
    pub cert_path: String,
    /// Path to its private key, PEM.
    pub key_path: String,
    /// Path to the CA the filer's own certificate is checked against, PEM.
    pub ca_cert: String,
    /// The name the filer's certificate carries, when it is not the host of
    /// `filer_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// SeaweedFS distributed storage configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeaweedFSConfig {
    /// Filer endpoint URL (e.g., "http://seaweedfs-filer:8888")
    pub filer_url: SensitiveUrl,

    /// Sign each HTTP call to the filer with the keys OpenBao holds at
    /// `aegis-system/kv/storage/filer-signing` (fields `write` and `read`).
    /// Set, the orchestrator does not start without them.
    /// Default: false
    #[serde(default)]
    pub sign_calls: bool,

    /// Speak TLS to the filer's gRPC, showing a certificate. Absent, that
    /// connection is plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc_tls: Option<FilerGrpcTlsConfig>,

    /// Host mount location for volumes
    /// Default: platform-specific aegis storage directory
    #[serde(default = "default_seaweedfs_mount_point")]
    pub mount_point: String,

    /// Default TTL for ephemeral volumes (hours)
    /// Default: 24
    #[serde(default = "default_ttl_hours")]
    pub default_ttl_hours: u32,

    /// Default size limit for volumes (MB)
    /// Default: 1000
    #[serde(default = "default_size_limit_mb")]
    pub default_size_limit_mb: u64,

    /// Maximum allowed size limit (MB)
    /// Default: 10000
    #[serde(default = "default_max_size_limit_mb")]
    pub max_size_limit_mb: u64,

    /// The longest TTL a workflow's workspace volume may ask for (hours),
    /// checked by `CreateWorkspaceVolume` (aegis-architecture ITEM-73).
    /// Default: 24, the longest built-in TTL
    #[serde(default = "default_max_ttl_hours")]
    pub max_ttl_hours: u32,

    /// Garbage collection interval (minutes)
    /// Default: 60
    #[serde(default = "default_gc_interval_minutes")]
    pub gc_interval_minutes: u32,

    /// Optional S3 gateway endpoint
    #[serde(skip_serializing_if = "Option::is_none")]
    pub s3_endpoint: Option<SensitiveUrl>,

    /// S3 region for gateway
    /// Default: "us-east-1"
    #[serde(default = "default_s3_region")]
    pub s3_region: String,
}

impl Default for SeaweedFSConfig {
    fn default() -> Self {
        Self {
            filer_url: SensitiveUrl::new("http://localhost:8888"),
            sign_calls: false,
            grpc_tls: None,
            mount_point: default_seaweedfs_mount_point(),
            default_ttl_hours: default_ttl_hours(),
            default_size_limit_mb: default_size_limit_mb(),
            max_size_limit_mb: default_max_size_limit_mb(),
            max_ttl_hours: default_max_ttl_hours(),
            gc_interval_minutes: default_gc_interval_minutes(),
            s3_endpoint: None,
            s3_region: default_s3_region(),
        }
    }
}

/// Local host filesystem storage configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalHostStorageConfig {
    /// Host filesystem mount point
    /// Default: platform-specific local-host volume directory
    #[serde(default = "default_local_host_mount_point")]
    pub mount_point: String,
}

impl Default for LocalHostStorageConfig {
    fn default() -> Self {
        Self {
            mount_point: default_local_host_mount_point(),
        }
    }
}

/// OpenDAL unified storage configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenDalConfig {
    /// Scheme provider (e.g. "s3", "gcs", "memory", "fs")
    pub provider: String,

    /// Provider options. Held as [`SensitiveString`] because they name the
    /// provider's credentials (e.g. an S3 `secret_access_key`). A credential
    /// is an OpenBao reference, `secret:engine/path#field` (or
    /// `secret:engine/path`, reading the field named like the option), read
    /// by the orchestrator when it builds the backend; `env:` values and
    /// literal credentials are refused (ADR-047 clause 2, ITEM-70).
    #[serde(default)]
    pub options: std::collections::HashMap<String, SensitiveString>,
}

impl Default for OpenDalConfig {
    fn default() -> Self {
        Self {
            provider: "memory".to_string(),
            options: std::collections::HashMap::new(),
        }
    }
}

/// Per-tool capability configuration, including operator-level judge optimization flags.
///
/// The capabilities of a `BuiltinDispatcherConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapabilityConfig {
    /// Tool name exposed to agents (e.g. `"fs.read"`, `"cmd.run"`, `"gmail.send"`)
    pub name: String,

    /// When `true`, the inner-loop semantic judge (if enabled on the agent manifest via
    /// `spec.execution.tool_validation`) is skipped for this specific tool call.
    ///
    /// Intended for read-only or low-risk tools (e.g. `fs.read`, `fs.list`) where the
    /// latency cost of spawning a judge child execution is undesirable and the operation
    /// carries no write-side risk. Defaults to `false` (judge always runs when configured).
    ///
    /// **Security note**: This is an operator-level infrastructure opt-out set in the
    /// node configuration, not an agent-level privilege. Agents cannot influence this flag.
    #[serde(default)]
    pub skip_judge: bool,

    /// When `true`, an agent's call of this tool waits for its user's answer
    /// (approve once, always allow, deny) at the approval gate (AEGIS
    /// ADR-126 D1): the call returns `approval_pending` and the tool runs
    /// only on approval. Defaults to `false`.
    ///
    /// **Security note**: like `skip_judge`, an operator-level flag of the
    /// node configuration. An agent manifest cannot clear it, and it cannot
    /// clear a tool catalogue entry's own mark.
    #[serde(default)]
    pub requires_approval: bool,

    /// The argument naming the credential binding a call of this tool acts
    /// through; the approval gate keys a user's "always allow" on its value
    /// (AEGIS ADR-126, Update of 2026-10-04, clause 1). For a gateway or MCP
    /// tool, which has no input contract of its own. Absent: no binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_argument: Option<String>,

    /// The arguments, in order, the approval gate shows its user before an
    /// answer, each cut at 2,000 characters (the same clause). Absent: the
    /// tool's name and its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_summary: Option<Vec<String>>,

    /// The argument holding the version of what a call of this tool changes;
    /// the approval gate stores its value with the held call (AEGIS ADR-151
    /// P1). It must name an argument of the tool's input schema, or the
    /// configuration is refused when it loads. Absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_argument: Option<String>,
}

impl CapabilityConfig {
    /// What this entry declares to the approval gate.
    pub fn approval_contract(&self) -> crate::domain::tool_approval::ApprovalContract {
        crate::domain::tool_approval::ApprovalContract {
            binding_argument: self.binding_argument.clone(),
            approval_summary: self.approval_summary.clone(),
            version_argument: self.version_argument.clone(),
        }
    }
}

/// Built-in tools configured directly inside the Orchestrator via Dispatch Protocol (ADR-040)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuiltinDispatcherConfig {
    /// Dispatcher name (e.g. "cmd.run")
    pub name: String,

    /// Description for the LLM
    pub description: String,

    /// Is this dispatcher active?
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// Capabilities provided by this dispatcher
    #[serde(default)]
    pub capabilities: Vec<CapabilityConfig>,

    /// Optional API key for builtins that call external services.
    /// Supports "env:VAR_NAME" and "secret:path/to/secret" resolution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SensitiveString>,
}

/// One entry of `spec.tool_capabilities`: what the approval gate knows of a
/// tool the orchestrator does not serve itself (a SEAL gateway tool), keyed
/// by a tool name pattern rather than by a server entry (AEGIS ADR-126 D1 and
/// its Update of 2026-10-04 clause 1; ADR-132's Update).
///
/// `tool_pattern` is an exact tool name, `<prefix>.*` for every tool whose
/// name starts with `<prefix>.`, or `*` for every tool. An unknown key is
/// refused when the configuration loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolCapabilityConfig {
    /// The tools this entry speaks for.
    pub tool_pattern: String,

    /// When `true`, an agent's call of a matching tool waits for its user's
    /// answer at the approval gate (ADR-126 D1). Defaults to `false`; it
    /// cannot clear a mark the tool catalogue or another entry sets.
    #[serde(default)]
    pub requires_approval: bool,

    /// The argument naming the credential binding a call acts through; the
    /// gate keys a user's "always allow" on its value. Absent: no binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding_argument: Option<String>,

    /// The arguments, in order, the gate shows its user before an answer.
    /// Absent: the tool's name and its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_summary: Option<Vec<String>>,

    /// The argument holding the version of what a matching tool's call
    /// changes (a revision id, an ETag); the gate stores its value with the
    /// held call, and the approved run sends it unchanged (AEGIS ADR-151
    /// P1). Absent: none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_argument: Option<String>,
}

impl ToolCapabilityConfig {
    /// Whether `tool_name` is one of the tools this entry speaks for.
    pub fn matches(&self, tool_name: &str) -> bool {
        match self.tool_pattern.as_str() {
            "*" => true,
            pattern => match pattern.strip_suffix(".*") {
                Some(prefix) => tool_name
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.')),
                None => tool_name == pattern,
            },
        }
    }

    /// What this entry declares to the approval gate.
    pub fn approval_contract(&self) -> crate::domain::tool_approval::ApprovalContract {
        crate::domain::tool_approval::ApprovalContract {
            binding_argument: self.binding_argument.clone(),
            approval_summary: self.approval_summary.clone(),
            version_argument: self.version_argument.clone(),
        }
    }
}

/// Database configuration.
///
/// Defines the PostgreSQL connection used for persistent repositories.
/// If this section is omitted from the node config, the orchestrator uses
/// InMemory repositories (suitable for development / testing only).
///
/// The `url` field supports the `env:VAR_NAME` credential resolution pattern
/// (see §Credential Resolution Patterns in NODE_CONFIGURATION_SPEC_V1.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatabaseConfig {
    /// PostgreSQL connection URL.
    /// Supports `env:VAR_NAME` for environment variable resolution
    /// and `secret:namespace/mount/path` for secret-backend references (Phase 2).
    /// Example: `"env:AEGIS_DATABASE_URL"` or `"postgresql://user:pass@host:5432/db"`
    pub url: SensitiveUrl,

    /// Maximum connection pool size.
    #[serde(default = "default_db_max_connections")]
    pub max_connections: u32,

    /// Connection timeout in seconds.
    #[serde(default = "default_db_connect_timeout_seconds")]
    pub connect_timeout_seconds: u64,
}

/// TLS to the Temporal server (`spec.temporal.tls`). The certificate shown is
/// the orchestrator's own from the platform CA (`spec.platform.ca_key`), so
/// none is named here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalTlsConfig {
    /// Path to the CA the Temporal server's certificate is checked against,
    /// PEM.
    pub ca_cert: String,
    /// The name the server's certificate carries, when it is not the host of
    /// `address`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// Temporal workflow engine configuration (ADR-022).
///
/// Configures the connection to the Temporal server used for durable workflow
/// execution. If this section is omitted, the orchestrator uses default values.
///
/// All string fields support the `env:VAR_NAME` credential resolution pattern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemporalConfig {
    /// Temporal server address (host:port).
    /// Example: `"temporal:7233"` (Docker), `"localhost:7233"` (local dev)
    #[serde(default = "default_temporal_address")]
    pub address: SensitiveUrl,

    /// Speak TLS to the Temporal server, showing the orchestrator's platform
    /// certificate (ADR-171). Absent, the connection is plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TemporalTlsConfig>,

    /// HTTP endpoint of the Temporal worker service.
    /// Used for workflow activity callbacks.
    /// Example: `"http://temporal-worker:3000"`
    #[serde(default = "default_temporal_worker_http_endpoint")]
    pub worker_http_endpoint: SensitiveUrl,

    /// Temporal namespace.
    #[serde(default = "default_temporal_namespace")]
    pub namespace: String,

    /// Temporal task queue.
    #[serde(default = "default_temporal_task_queue")]
    pub task_queue: String,

    /// Maximum number of connection retries when establishing the Temporal client.
    /// If omitted, a default of 30 retries is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_connection_retries: Option<i32>,
}

impl Default for TemporalConfig {
    fn default() -> Self {
        Self {
            address: default_temporal_address(),
            tls: None,
            worker_http_endpoint: default_temporal_worker_http_endpoint(),
            namespace: default_temporal_namespace(),
            task_queue: default_temporal_task_queue(),
            max_connection_retries: None,
        }
    }
}

/// Cortex (Learning & Memory) gRPC service configuration (ADR-042).
///
/// Configures the connection to the standalone Cortex service for pattern
/// storage and semantic search. If this section is omitted (or `grpc_url`
/// is `None`), the orchestrator runs in **memoryless mode** — no error,
/// no retry, patterns are simply not stored.
///
/// Both fields support the `env:VAR_NAME` credential resolution pattern.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CortexConfig {
    /// gRPC URL of the Cortex service.
    /// Example: `"http://cortex:50052"`, `"env:CORTEX_GRPC_URL"`
    /// If `None`, the orchestrator runs in memoryless mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub grpc_url: Option<SensitiveUrl>,

    /// API key for the 100monkeys Cortex service (Zaru SaaS).
    /// When set, every outbound Cortex RPC includes `Authorization: Bearer <key>`.
    /// Omit for self-hosted deployments.
    /// Example: `"env:CORTEX_API_KEY"`, or `"secret:<engine>/<path>#<field>"`,
    /// read from the secret store at startup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SensitiveString>,
}

/// Top-level secrets configuration wrapper (ADR-034).
///
/// Placed at `spec.secrets` in `aegis-config.yaml` and deserialized into
/// [`NodeConfigSpec::secrets`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretsConfig {
    /// Secret backend configuration.
    /// If `None`, the orchestrator uses `MockSecretStore` (dev/test only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<SecretBackendConfig>,
}

/// Secret backend configuration (ADR-034).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretBackendConfig {
    /// Backend API address (e.g. "<https://secrets.internal:8200>")
    pub address: SensitiveUrl,

    /// Authentication method (must be "approle" for orchestrators)
    #[serde(default = "default_secret_backend_auth_method")]
    pub auth_method: String,

    /// AppRole authentication credentials
    pub approle: SecretBackendAppRoleConfig,

    /// Default namespace for this node (e.g. "tenant-acme", "aegis-system")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,

    /// TLS configuration for communicating with the secret backend
    #[serde(default)]
    pub tls: SecretBackendTlsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecretBackendAppRoleConfig {
    /// The public Role ID assigned to this orchestrator node
    pub role_id: String,

    /// The environment variable name containing the Secret ID.
    #[serde(default = "default_secret_backend_secret_id_env_var")]
    pub secret_id_env_var: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SecretBackendTlsConfig {
    /// Path to a custom CA certificate PEM file to trust
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert: Option<String>,

    /// Path to the client certificate PEM file (for mTLS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_cert: Option<String>,

    /// Path to the client private key PEM file (for mTLS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_key: Option<String>,
}

fn default_secret_backend_auth_method() -> String {
    "approle".to_string()
}

fn default_secret_backend_secret_id_env_var() -> String {
    "OPENBAO_SECRET_ID".to_string()
}

/// SEAL protocol configuration (ADR-035 §6): the audiences and lifetime of
/// the SecurityTokens the orchestrator issues.
///
/// The token issuer is `spec.workload_identity.api_origin`. The signing key
/// is the `AEGIS_SEAL_PRIVATE_KEY` secret from the environment, unless
/// [`Self::vault_key`] is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealConfig {
    /// The `aud` every SecurityToken names. Default: `["aegis-agents"]`.
    #[serde(default = "default_seal_audiences")]
    pub audiences: Vec<String>,
    /// How long a SecurityToken, and the SEAL session it opens, lives, in
    /// seconds. Default: 3600 (1 hour).
    #[serde(default = "default_seal_token_ttl")]
    pub token_ttl_seconds: u64,
    /// How far the signing key has moved into OpenBao. Left out, OpenBao's
    /// key is not used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault_key: Option<SealVaultKey>,
}

/// The steps by which the SEAL signing key moves from the environment into
/// OpenBao (zaru ITEM-1553), in their order. Every orchestrator of a
/// deployment takes a step before any takes the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SealVaultKey {
    /// `AEGIS_SEAL_PRIVATE_KEY` signs. OpenBao's key is published beside it,
    /// so receivers know it before it is used.
    Announced,
    /// OpenBao's key signs. The key in `AEGIS_SEAL_PRIVATE_KEY` is still
    /// published, and signs only the statement that names both keys.
    Signing,
    /// OpenBao's key alone. `AEGIS_SEAL_PRIVATE_KEY` must be gone.
    Only,
}

impl Default for SealConfig {
    fn default() -> Self {
        Self {
            audiences: default_seal_audiences(),
            token_ttl_seconds: default_seal_token_ttl(),
            vault_key: None,
        }
    }
}

impl SealConfig {
    fn validate(&self) -> anyhow::Result<()> {
        if self.audiences.is_empty() || self.audiences.iter().any(|a| a.trim().is_empty()) {
            anyhow::bail!(
                "spec.seal.audiences must name at least one audience, none of them empty"
            );
        }
        if self.token_ttl_seconds == 0 || i64::try_from(self.token_ttl_seconds).is_err() {
            anyhow::bail!("spec.seal.token_ttl_seconds must be a positive number of seconds");
        }
        Ok(())
    }
}

fn default_node_role() -> NodeRole {
    NodeRole::default()
}

/// The platform listener (AEGIS ADR-171): the port platform services such as
/// the temporal worker call with their platform certificates, and where the
/// platform CA's key is. The key's place is named, never inferred: a
/// configured Transit key that cannot be read stops the start with the
/// reason, and nothing falls back to a key file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformConfig {
    /// The listener's port on `spec.network.bind_address`.
    #[serde(default = "default_platform_port")]
    pub port: u16,
    pub ca_key: PlatformCaKeyConfig,
    /// How a platform service gets its first certificate.
    pub first_certificates: FirstCertificatesConfig,
    /// The role each platform service's certificate is attested as at
    /// `/v1/seal/service-attest`, by service name (AEGIS ADR-167 D2).
    /// Default: `temporal-worker: worker`.
    #[serde(default = "default_service_roles")]
    pub service_roles: std::collections::BTreeMap<String, String>,
    /// Whom `((platform.alert_receiver))` names in a provider state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alert_receiver: Option<AlertReceiverConfig>,
}

/// The address alerts go to and the one workspace whose provider states may
/// name it. Each may be `env:NAME`. Without an address nothing is set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AlertReceiverConfig {
    pub address: String,
    /// The workspace's id (`t-` or `u-`), never its name or slug.
    pub workspace: String,
}

impl AlertReceiverConfig {
    /// The workspace and the address; `None` without an address. A pair
    /// that cannot be used is refused without repeating it.
    pub fn resolved(
        &self,
    ) -> Result<Option<(crate::domain::shared_kernel::TenantId, String)>, &'static str> {
        let read = |raw: &str| {
            resolve_env_value(raw)
                .map(|value| value.trim().to_string())
                .unwrap_or_default()
        };
        let address = read(&self.address);
        if address.is_empty() {
            return Ok(None);
        }
        let one_address = address
            .split_once('@')
            .is_some_and(|(who, at)| !who.is_empty() && !at.is_empty() && !at.contains('@'))
            && !address
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || ",;<>()\"".contains(c));
        if !one_address {
            return Err("its address is not one mail address");
        }
        crate::domain::shared_kernel::TenantId::new(read(&self.workspace))
            .ok()
            .filter(|workspace| {
                // A team's id is written with its hyphens; without them it
                // would match no team, and nobody would be told.
                workspace.consumer_user_sub().is_some()
                    || workspace.as_str().strip_prefix("t-").is_some_and(|id| {
                        uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
                    })
            })
            .map(|workspace| Some((workspace, address)))
            .ok_or("its workspace is not the id of a workspace")
    }
}

/// `spec.platform.service_roles` when it is not set: the temporal worker is
/// attested as `worker`.
pub fn default_service_roles() -> std::collections::BTreeMap<String, String> {
    std::collections::BTreeMap::from([("temporal-worker".to_string(), "worker".to_string())])
}

/// How a platform service gets its first certificate (ADR-171 Update U3).
/// Renewals always come over the service's own mutual-TLS session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum FirstCertificatesConfig {
    /// Kubernetes: the service presents its pod's service-account token,
    /// which the orchestrator checks through TokenReview.
    TokenReview,
    /// The compose stack: the orchestrator writes each named service's
    /// certificate into that service's own volume, mounted here.
    Volumes {
        services: std::collections::BTreeMap<String, std::path::PathBuf>,
    },
}

/// `spec.platform.first_certificates` names a service that is not a
/// platform client.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "spec.platform.first_certificates.services names {name}, which is not a platform client \
     ({clients})"
)]
pub struct UnknownPlatformClient {
    pub name: String,
    pub clients: String,
}

impl FirstCertificatesConfig {
    /// The services whose volumes the orchestrator writes; none for
    /// TokenReview.
    pub fn volume_services(
        &self,
    ) -> Result<
        Vec<(
            crate::infrastructure::platform_tls::PlatformService,
            std::path::PathBuf,
        )>,
        UnknownPlatformClient,
    > {
        use crate::infrastructure::platform_tls::PlatformService;
        let FirstCertificatesConfig::Volumes { services } = self else {
            return Ok(Vec::new());
        };
        services
            .iter()
            .map(|(name, dir)| {
                PlatformService::client_named(name)
                    .map(|service| (service, dir.clone()))
                    .ok_or_else(|| UnknownPlatformClient {
                        name: name.clone(),
                        clients: PlatformService::CLIENTS
                            .iter()
                            .map(|client| client.name())
                            .collect::<Vec<_>>()
                            .join(", "),
                    })
            })
            .collect()
    }
}

/// Where the platform CA's key is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
pub enum PlatformCaKeyConfig {
    /// The OpenBao Transit key `platform-ca` (ecdsa-p256), through
    /// `spec.secrets.backend`.
    Transit,
    /// A P-256 key file of mode 0600 in the orchestrator's data volume,
    /// created on the first start.
    File { path: std::path::PathBuf },
}

fn default_platform_port() -> u16 {
    50057
}

/// Cluster configuration (ADR-059).
///
/// Defines the node's role in a multi-node cluster (Controller, Worker, Hybrid).
/// Controllers manage routing and config sync; Workers execute agents and report
/// heartbeats. Hybrid nodes act as both (single-node default).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfig {
    /// Master switch. false (default) = standalone mode; all other fields ignored.
    #[serde(default)]
    pub enabled: bool,
    /// Node role in the cluster. Default: "hybrid" (single-node backward compat).
    #[serde(default = "default_node_role")]
    pub role: NodeRole,
    /// Controller settings (required for workers)
    pub controller: Option<ClusterControllerConfig>,
    /// Controllers and hybrids only: port to bind NodeClusterService on.
    #[serde(default = "default_cluster_grpc_port")]
    pub cluster_grpc_port: u16,
    /// Phase 1: static peer list (empty on workers; listing known controllers for fallback)
    #[serde(default)]
    pub peers: Vec<SensitiveUrl>,
    /// Path to persistent Ed25519 keypair. Generated by `aegis node init`.
    #[serde(default = "default_keypair_path")]
    pub node_keypair_path: PathBuf,
    /// Heartbeat interval in seconds. Default: 30.
    #[serde(default = "default_heartbeat_interval")]
    pub heartbeat_interval_secs: u64,
    /// Re-attest this many seconds before NodeSecurityToken expiry. Default: 120.
    #[serde(default = "default_token_refresh_margin")]
    pub token_refresh_margin_secs: u64,
    /// Stale threshold in seconds for health sweeper (default: 90)
    #[serde(default)]
    pub stale_threshold_secs: Option<u64>,
    /// Sweep interval in seconds for health sweeper (default: 30)
    #[serde(default)]
    pub sweep_interval_secs: Option<u64>,
    /// TLS configuration for NodeClusterService.
    pub tls: Option<ClusterTlsConfig>,
    /// ADR-117: edge-mode block. Required when `role = edge`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeConfig>,
    /// ADR-117: ingress config for `role = relay-coordinator`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingress: Option<RelayIngressConfig>,
    /// ADR-117 SaaS topology. Set on a Controller pod that sits next to
    /// a separate Relay Coordinator pod. When present, the core
    /// orchestrator's `POST /v1/edge/enrollment-tokens` handler calls
    /// `NodeClusterService.IssueEnrollmentToken` on this endpoint over
    /// the trusted in-pod network rather than attempting to sign locally
    /// (only the relay-coordinator AppRole holds the OpenBao policy on
    /// `transit/sign/edge-enrollment-token`). Format: full base URL,
    /// e.g. `http://aegis-relay-coordinator:50056`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_coordinator_endpoint: Option<SensitiveUrl>,
    /// ADR-152: active-active membership (leases, duties, probes).
    #[serde(default)]
    pub membership: ClusterMembershipConfig,
}

/// Active-active membership of a peer node (ADR-152 D1, D2). Applies to an
/// enabled cluster node with role controller, worker or hybrid and a
/// database: such a node joins `cluster_nodes` under a new incarnation at
/// start, renews its lease, holds its singleton duties under leases in
/// `cluster_duties`, and probes its peers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClusterMembershipConfig {
    /// This node's address on the private network (vRack); peers dial its
    /// NodeClusterService at this address and `cluster_grpc_port`.
    /// `env:VAR` is read from the environment. Absent: the bind address,
    /// which must then not be unspecified (0.0.0.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vrack_address: Option<String>,
    /// How often the node's lease, and each duty it holds, is renewed.
    #[serde(default = "default_lease_renew_secs")]
    pub lease_renew_secs: u64,
    /// How long a renewal lasts, by the database clock. At least twice
    /// `lease_renew_secs`.
    #[serde(default = "default_lease_ttl_secs")]
    pub lease_ttl_secs: u64,
    /// How often each peer is probed over the private network.
    #[serde(default = "default_probe_interval_ms")]
    pub probe_interval_ms: u64,
    /// Consecutive failed probes, together with an expired lease, after
    /// which a peer is judged dead.
    #[serde(default = "default_probe_failures_to_suspect")]
    pub probe_failures_to_suspect: u32,
    /// How long a stopping node lets the executions it runs end before it
    /// ends the rest as failed, `node_drained` (ADR-152 D5.9). The stop takes
    /// up to 8 s more after it ([`END_LEFT_WITHIN`], [`STORE_WITHIN`],
    /// [`HAND_OVER_WITHIN`]). Keep both together under the process's stop
    /// grace period, or the kill loses files not yet stored.
    #[serde(default = "default_drain_timeout_secs")]
    pub drain_timeout_secs: u64,
    /// How many executions this node runs before new ones go to the peer
    /// with the most headroom (ADR-152 D5.3). Absent: this node never
    /// forwards a new execution and is never chosen for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_executions: Option<u32>,
    /// On a Relay Coordinator replica: the cluster member it serves, the
    /// UUID that member's orchestrator joins as (`env:VAR` is read from the
    /// environment). Each edge stream the replica holds is recorded as that
    /// member's (ADR-152 D8), so an execution on any member reaches the edge
    /// through it. Absent: no stream is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_node_id: Option<String>,
    /// The edge daemon enrolled on this node's own host: its node id
    /// (`env:VAR` is read from the environment). A host-state apply, or a
    /// workflow's fleet invoke, whose targets include it is refused here with
    /// the reason, so a step that rolls a host is never run from that host
    /// (ADR-157 D6, Placement); a workflow's step is then placed on another
    /// member. Absent: no host is this node's own, and nothing is refused on
    /// that ground.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_edge: Option<String>,
}

/// After the drain, how long a stopping node has to end the executions left.
pub const END_LEFT_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);
/// Then, how long to store the files its write-back queues still hold, and in
/// the same time the events not yet written to their durable trails.
pub const STORE_WITHIN: std::time::Duration = std::time::Duration::from_secs(4);
/// Then, how long to hand its duties over to its peers.
pub const HAND_OVER_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

fn default_drain_timeout_secs() -> u64 {
    20
}

fn default_lease_renew_secs() -> u64 {
    3
}
fn default_lease_ttl_secs() -> u64 {
    15
}
fn default_probe_interval_ms() -> u64 {
    1000
}
fn default_probe_failures_to_suspect() -> u32 {
    5
}

impl Default for ClusterMembershipConfig {
    fn default() -> Self {
        Self {
            vrack_address: None,
            lease_renew_secs: default_lease_renew_secs(),
            lease_ttl_secs: default_lease_ttl_secs(),
            probe_interval_ms: default_probe_interval_ms(),
            probe_failures_to_suspect: default_probe_failures_to_suspect(),
            drain_timeout_secs: default_drain_timeout_secs(),
            max_executions: None,
            member_node_id: None,
            host_edge: None,
        }
    }
}

impl ClusterConfig {
    /// ADR-117 role-aware validator. Independent of [`NodeConfigManifest::validate`]
    /// so it can be unit-tested without constructing a full manifest.
    pub fn validate_roles(&self) -> anyhow::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        match self.role {
            NodeRole::Edge => {
                if self.edge.is_none() {
                    anyhow::bail!("cluster.edge block required for role=edge");
                }
                if self.controller.is_none() {
                    anyhow::bail!("cluster.controller.endpoint required for role=edge");
                }
                // edge does NOT bind a server.
                if self.cluster_grpc_port != default_cluster_grpc_port() {
                    anyhow::bail!(
                        "cluster.cluster_grpc_port must not be set for role=edge (edge does not bind a server)"
                    );
                }
            }
            NodeRole::RelayCoordinator if self.ingress.is_none() => {
                anyhow::bail!(
                    "cluster.ingress.public_endpoint required for role=relay-coordinator"
                );
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterControllerConfig {
    /// gRPC endpoint of the cluster controller (required for workers)
    pub endpoint: SensitiveUrl,
    /// Secret token for initial node-to-controller authentication (Step 0)
    pub token: Option<SensitiveString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum NodeRole {
    Controller,
    Worker,
    #[default]
    Hybrid,
    /// ADR-117: User-installed daemon that connects via long-lived ConnectEdge
    /// stream and is excluded from worker selection.
    Edge,
    /// ADR-117: Multi-tenant SaaS deployment of NodeClusterService specialized
    /// for edge enrollment and routing (e.g. relay.myzaru.com).
    RelayCoordinator,
}

/// ADR-117 edge-mode configuration. Required when `cluster.role = edge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeConfig {
    /// Tenant id binding written by `aegis edge enroll`. Immutable post-enrollment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_token_path: Option<PathBuf>,
    #[serde(default = "default_node_security_token_path")]
    pub node_security_token_path: PathBuf,
    #[serde(default = "default_stream_reconnect_backoff")]
    pub stream_reconnect_backoff_secs: Vec<u64>,
    #[serde(default)]
    pub capabilities: EdgeCapabilitiesConfig,
    /// This host runs containers for its tenant's isolated runs (ADR-117,
    /// Update of 2026-12-30). `aegis edge enroll` turns it on for a token made
    /// for a machine that runs builds, and its owner turns it off here:
    /// nothing the controller sends after that changes it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runner: bool,
}

impl Default for EdgeConfig {
    fn default() -> Self {
        Self {
            tenant_id: None,
            enrollment_token_path: None,
            node_security_token_path: default_node_security_token_path(),
            stream_reconnect_backoff_secs: default_stream_reconnect_backoff(),
            capabilities: EdgeCapabilitiesConfig::default(),
            runner: false,
        }
    }
}

fn default_node_security_token_path() -> PathBuf {
    PathBuf::from("~/.aegis/edge/node.token")
}

fn default_stream_reconnect_backoff() -> Vec<u64> {
    vec![1, 2, 5, 15, 60]
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EdgeCapabilitiesConfig {
    /// Detected OS identifier ("linux", "macos", "windows"). Populated by
    /// `aegis edge enroll` at bootstrap time via host detection
    /// (`std::env::consts::OS`). Operators may override; advertised to the
    /// controller in the `EdgeCapabilities` Hello frame.
    #[serde(default)]
    pub os: String,
    /// Detected CPU architecture ("x86_64", "aarch64", …). Populated by
    /// `aegis edge enroll` at bootstrap time (`std::env::consts::ARCH`).
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub local_tools: Vec<String>,
    #[serde(default)]
    pub mount_points: Vec<String>,
    #[serde(default)]
    pub custom_labels: std::collections::HashMap<String, String>,
    /// ADR-157 D10: this edge is a **hub**, reaching spokes over SSH
    /// (`ssh.host.apply`). Advertised to the controller as the local tool
    /// `ssh-hub`; a daemon whose configuration does not declare it refuses
    /// every `ssh.*` tool, whatever its security contexts allow.
    #[serde(default)]
    pub ssh_hub: bool,
}

/// ADR-117 ingress configuration — required for `role = relay-coordinator`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayIngressConfig {
    /// Public endpoint advertised in enrollment tokens via the `cep` claim.
    pub public_endpoint: SensitiveUrl,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterTlsConfig {
    /// TLS for NodeClusterService. Strongly recommended in production.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Path to TLS certificate.
    pub cert_path: String,
    /// Path to TLS private key.
    pub key_path: String,
    /// Path to CA certificate used to verify peer certificates (mTLS).
    pub ca_cert: String,
}

/// Declarative security context definition for YAML configuration (ADR-035 §2).
///
/// Allows security contexts to be defined in `aegis-config.yaml` and loaded
/// into the node's `SecurityContextRepository` at startup. Each definition
/// specifies a named permission boundary with capabilities and deny lists.
/// An unknown key is refused: ignored, a misspelt limit would leave the
/// context wider than its operator wrote it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecurityContextDefinition {
    /// Unique context name (e.g. `"research-safe"`, `"coder-unrestricted"`).
    pub name: String,
    /// Human-readable description.
    #[serde(default)]
    pub description: String,
    /// Tool capabilities granted by this context.
    #[serde(default)]
    pub capabilities: Vec<CapabilityDefinition>,
    /// Explicit tool deny list (overrides any matching capability).
    #[serde(default)]
    pub deny_list: Vec<String>,
    /// When true, this context may call a person's, a team's, or the
    /// tenant's own MCP server (AEGIS ADR-137 R9). Absent means false, so a
    /// context keeps the tools it already had.
    #[serde(default)]
    pub own_servers: bool,
    /// What a run under this context may declare to reach through the
    /// network layer (AEGIS ADR-169 D2). Absent: no egress at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<crate::domain::network_decision::NetworkCeiling>,
}

impl SecurityContextDefinition {
    /// The context the daemon and the edge daemon evaluate calls against,
    /// with every limit the file holds.
    pub fn to_security_context(&self) -> crate::domain::security_context::SecurityContext {
        use crate::domain::security_context::{
            capability::RateLimit, Capability, SecurityContext, SecurityContextMetadata,
        };
        let now = chrono::Utc::now();
        SecurityContext {
            name: self.name.clone(),
            description: self.description.clone(),
            capabilities: self
                .capabilities
                .iter()
                .map(|cap| Capability {
                    tool_pattern: cap.tool_pattern.clone(),
                    path_allowlist: cap
                        .path_allowlist
                        .as_ref()
                        .map(|paths| paths.iter().map(PathBuf::from).collect()),
                    command_allowlist: cap.command_allowlist.clone(),
                    subcommand_allowlist: cap.subcommand_allowlist.clone(),
                    domain_allowlist: cap.domain_allowlist.clone(),
                    max_response_size: cap.max_response_size,
                    rate_limit: cap.rate_limit.as_ref().map(|limit| RateLimit {
                        calls: limit.calls,
                        per_seconds: limit.per_seconds,
                    }),
                    max_concurrent: cap.max_concurrent,
                    env_var_denylist: cap.env_var_denylist.clone(),
                })
                .collect(),
            deny_list: self.deny_list.clone(),
            metadata: SecurityContextMetadata {
                created_at: now,
                updated_at: now,
                version: 1,
            },
        }
    }

    /// The limits this context sets that no call is held to yet, each as
    /// its tool pattern and key.
    fn limits_not_enforced(&self) -> Vec<String> {
        self.capabilities
            .iter()
            .flat_map(|cap| {
                [
                    cap.rate_limit.as_ref().map(|_| "rate_limit"),
                    cap.max_response_size.map(|_| "max_response_size"),
                ]
                .into_iter()
                .flatten()
                .map(move |key| format!("{}: {key}", cap.tool_pattern))
            })
            .collect()
    }
}

/// YAML-serializable capability definition within a `SecurityContextDefinition`.
/// An unknown key is refused, as in the context itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityDefinition {
    /// Tool name pattern (e.g. `"fs.*"`, `"web-search.search"`, `"*"`).
    pub tool_pattern: String,
    /// Allowed filesystem path prefixes for `fs.*` tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_allowlist: Option<Vec<String>>,
    /// Allowed shell commands for `cmd.run`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_allowlist: Option<Vec<String>>,
    /// Allowed first arguments for `cmd.run`, by command; a command it does
    /// not name is refused, and an empty list allows any argument.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "subcommands_by_command"
    )]
    pub subcommand_allowlist: Option<HashMap<String, Vec<String>>>,
    /// Allowed network domain suffixes for `web.*` tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_allowlist: Option<Vec<String>>,
    /// Per-capability rate limit. Carried, not enforced yet; the loader
    /// warns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit: Option<RateLimitDefinition>,
    /// Max response size in bytes. Carried, not enforced yet; the loader
    /// warns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_size: Option<u64>,
    /// Environment variables a `cmd.run` env addition never sets, on top of
    /// the default denylist (ADR-040; zaru ITEM-1482).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_var_denylist: Option<Vec<String>>,
    /// How many `cmd.run` calls one run may have open at once. A run sends
    /// them one at a time, so 1 or more changes nothing, and 0 ends the run
    /// at its first command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
}

/// YAML-serializable rate limit for a capability definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitDefinition {
    pub calls: u32,
    pub per_seconds: u32,
}

/// OIDC IAM configuration (ADR-041 §Node Configuration).
///
/// Defines the trusted identity realms, JWKS cache TTL, and custom claim names.
/// When this section is present in `aegis-config.yaml`, all HTTP and gRPC
/// auth middleware is enabled. When absent, auth is disabled (local dev mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IamConfig {
    /// All known realms — determines which JWKS endpoints to trust and cache.
    /// The platform validates JWTs against the realm matching the JWT's "iss" claim.
    pub realms: Vec<IamRealmConfig>,

    /// JWKS cache TTL in seconds — keys refreshed this often to support key rotation.
    /// Default: 300 (5 minutes).
    #[serde(default = "default_jwks_cache_ttl")]
    pub jwks_cache_ttl_seconds: u64,

    /// Custom claim names for OIDC attribute mappers.
    #[serde(default)]
    pub claims: IamClaimsConfig,

    /// Keycloak Admin REST API credentials for tenant provisioning (ADR-097).
    /// If omitted, automatic tenant provisioning on user signup is disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keycloak_admin: Option<KeycloakAdminConfig>,

    /// The operator escalation's bounds (AEGIS ADR-129 D12):
    /// `spec.iam.operator_escalation`.
    #[serde(default)]
    pub operator_escalation: OperatorEscalationConfig,
}

/// `spec.iam.operator_escalation` (AEGIS ADR-129 D5, D7, D8, D12): how long
/// an escalation lasts after redemption, how long a minted code stays
/// redeemable, and how many failed redemptions invalidate it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorEscalationConfig {
    /// Seconds an escalation lasts from its redemption. Default 1800 (D5).
    #[serde(default = "default_operator_escalation_ttl")]
    pub ttl_seconds: u64,
    /// Seconds a minted code stays redeemable. Default 300 (D7).
    #[serde(default = "default_operator_escalation_code_validity")]
    pub code_validity_seconds: u64,
    /// Failed redemptions that invalidate a code. Default 5 (D8).
    #[serde(default = "default_operator_escalation_max_failed_attempts")]
    pub code_max_failed_attempts: u32,
}

impl Default for OperatorEscalationConfig {
    fn default() -> Self {
        Self {
            ttl_seconds: default_operator_escalation_ttl(),
            code_validity_seconds: default_operator_escalation_code_validity(),
            code_max_failed_attempts: default_operator_escalation_max_failed_attempts(),
        }
    }
}

fn default_operator_escalation_ttl() -> u64 {
    1800
}

fn default_operator_escalation_code_validity() -> u64 {
    300
}

fn default_operator_escalation_max_failed_attempts() -> u32 {
    5
}

/// `spec.goals` (AEGIS ADR-131 D7, D5): how many continuations a goal may be
/// granted, how long it stays open, and the thresholds its judge's verdict
/// is read by. Node configuration, never a manifest or a prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalsConfig {
    /// Continuations granted at most per goal. Default 3 (D7).
    #[serde(default = "default_goals_max_continuations")]
    pub max_continuations: u32,
    /// Seconds a goal stays open from its creation. Default 1800 (D7).
    #[serde(default = "default_goals_lifetime_seconds")]
    pub lifetime_seconds: u64,
    /// A verdict meets the goal at this score or above... Default 0.85 (D5).
    #[serde(default = "default_goals_met_min_score")]
    pub met_min_score: f64,
    /// ...and at this confidence or above. Default 0.75 (D5).
    #[serde(default = "default_goals_met_min_confidence")]
    pub met_min_confidence: f64,
    /// A verdict not met whose `feasibility` signal scores at or below this
    /// cannot be met. Default 0.2 (D5).
    #[serde(default = "default_goals_cannot_be_met_max_feasibility")]
    pub cannot_be_met_max_feasibility: f64,
}

impl Default for GoalsConfig {
    fn default() -> Self {
        Self {
            max_continuations: default_goals_max_continuations(),
            lifetime_seconds: default_goals_lifetime_seconds(),
            met_min_score: default_goals_met_min_score(),
            met_min_confidence: default_goals_met_min_confidence(),
            cannot_be_met_max_feasibility: default_goals_cannot_be_met_max_feasibility(),
        }
    }
}

impl GoalsConfig {
    /// Refuse bounds no goal could be judged by: a lifetime of zero, or a
    /// threshold outside 0.0 to 1.0.
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.lifetime_seconds == 0 {
            anyhow::bail!("spec.goals.lifetime_seconds must be above 0");
        }
        for (name, value) in [
            ("met_min_score", self.met_min_score),
            ("met_min_confidence", self.met_min_confidence),
            (
                "cannot_be_met_max_feasibility",
                self.cannot_be_met_max_feasibility,
            ),
        ] {
            if !(0.0..=1.0).contains(&value) {
                anyhow::bail!("spec.goals.{name} must be between 0.0 and 1.0, got {value}");
            }
        }
        Ok(())
    }
}

fn default_goals_max_continuations() -> u32 {
    3
}

fn default_goals_lifetime_seconds() -> u64 {
    1800
}

fn default_goals_met_min_score() -> f64 {
    0.85
}

fn default_goals_met_min_confidence() -> f64 {
    0.75
}

fn default_goals_cannot_be_met_max_feasibility() -> f64 {
    0.2
}

/// Individual realm configuration entry within `spec.iam.realms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IamRealmConfig {
    /// Realm identifier: "aegis-system", "zaru-consumer", or "tenant-{slug}"
    pub slug: String,
    /// Full issuer URL: `https://auth.example.com/realms/{slug}`
    pub issuer_url: SensitiveUrl,
    /// JWKS endpoint: {issuer_url}/protocol/openid-connect/certs
    pub jwks_uri: SensitiveUrl,
    /// Expected "aud" claim value for tokens from this realm
    pub audience: String,
    /// Realm classification: "system", "consumer", or "tenant". A `tenant`
    /// entry whose slug is `tenant-*` stands for every team realm: its
    /// `issuer_url` and `jwks_uri` hold `tenant-*` where the realm's name
    /// goes, and such a realm's token is accepted only as an MCP
    /// connection's (Zaru ADR-0088 Q4).
    pub kind: String,
    /// The realm's own clients (`azp`). When set, a token of any other
    /// client is accepted only as an MCP connection's (`scope` holding
    /// `zaru-mcp`): anonymous dynamic registration lets any client obtain a
    /// person's token, and one registered without the connection scope must
    /// not act as the person's own session (Zaru ADR-0088 O3). The realm
    /// grants every client named here at least one of the scopes core
    /// defines (`domain::api_scope`), such as `agent:list`, and grants those
    /// to no other client: a session's token without one is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_party_clients: Vec<String>,
}

/// Custom claim names for OIDC attribute mappers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IamClaimsConfig {
    /// Role attribute name in aegis-system realm. Default: "aegis_role"
    #[serde(default = "default_aegis_role_claim")]
    pub aegis_role: String,
    /// Custom claim mapper name for per-user tenant ID (ADR-097). Default: "tenant_id"
    #[serde(default = "default_tenant_id_claim")]
    pub tenant_id: String,
}

/// Keycloak Admin REST API credentials (ADR-097).
///
/// Used by [`crate::application::tenant_provisioning::TenantProvisioningService`]
/// to stamp `tenant_id` user attributes on newly registered consumer users.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeycloakAdminConfig {
    /// Keycloak base URL (e.g. `https://auth.aegis.local`). Supports `env:VAR` syntax.
    pub host: SensitiveUrl,
    /// Admin username for the `master` realm. Supports `env:VAR` syntax.
    pub admin_username: String,
    /// Admin password for the `master` realm. Supports `env:VAR` syntax.
    pub admin_password: SensitiveString,
}

impl Default for IamClaimsConfig {
    fn default() -> Self {
        Self {
            aegis_role: default_aegis_role_claim(),
            tenant_id: default_tenant_id_claim(),
        }
    }
}

fn default_jwks_cache_ttl() -> u64 {
    300
}

fn default_aegis_role_claim() -> String {
    "aegis_role".to_string()
}

fn default_tenant_id_claim() -> String {
    "tenant_id".to_string()
}

/// gRPC authentication configuration (ADR-041 §gRPC Authentication Amendment).
///
/// When enabled, a `OIDCAuthInterceptor` is installed on the gRPC server
/// that validates Bearer JWTs on every call except exempted methods.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrpcAuthConfig {
    /// Whether gRPC JWT auth is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Methods exempt from token auth, each the full path gRPC serves it at,
    /// e.g. `/aegis.runtime.v1.AegisRuntime/IngestStimulus`. Empty by default.
    #[serde(default)]
    pub exempt_methods: Vec<String>,
}

/// Standalone SEAL tooling gateway endpoint configuration (ADR-053).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SealGatewayConfig {
    /// gRPC endpoint URL of the gateway invocation service.
    /// Example: "https://aegis-seal-gateway:50055". An `https` address is
    /// dialled over TLS and the gateway's certificate verified; a call that
    /// would carry a person's credential is never sent to an `http` address
    /// (AEGIS ADR-132 H8).
    pub url: SensitiveUrl,

    /// The PEM file of the CA the gateway's TLS certificate is verified
    /// against (AEGIS ADR-132 H8). Absent: the system's root certificates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<std::path::PathBuf>,

    /// The remote MCP servers the gateway serves, each by the name the
    /// gateway registers it under (its `spec.mcp_servers[].name`): a tool
    /// `<name>.<tool>` is called with the acting user's credential for their
    /// binding whose provider is `<name>`, granted to the calling agent, its
    /// workflow or all their agents (AEGIS ADR-132 H1, H4). A name is checked
    /// by the gateway's own rule ([`Self::remote_server_names`]). Empty: no
    /// remote server, and no person's credential is ever resolved.
    ///
    /// Each entry is a bare name or `{name, grounding_tool?, former_names?}`
    /// (AEGIS ADR-136 G14, G14a): `grounding_tool` names the server's tool a
    /// person's token is grounded with when it is stored, rotated or
    /// introspected; a bare name, or an entry without it, means the server
    /// has none. `former_names` are names the server was known by before
    /// (Carbon Forge ADR-0198, Update of 2026-10-21, R2 and R3 step 1): a
    /// tool, a contexts key, a manifest's service, a pattern or a binding's
    /// provider naming one of them is read as naming the entry, and nothing
    /// lists or offers a former name ([`FormerNames`]).
    #[serde(default, skip_serializing_if = "RemoteServers::is_empty")]
    pub remote_servers: RemoteServers,
}

/// `spec.image_builds` (AEGIS ADR-174 D1, D2): this node builds images
/// through its own rootless engine, for one tenant only, because the
/// engine's image store is a layer cache every build on the host shares.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageBuildsConfig {
    /// The tenant whose `image.build` states this node runs, by its slug.
    pub tenant: String,
    /// The most memory a build may use here, a whole number of `Mi` or `Gi`
    /// (D7, Update of 2026-12-24, second). `None`: 2 GiB
    /// ([`crate::domain::image_build::BuildLimits`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// The most CPU a build may use here, in thousandths of a CPU. `None`:
    /// one CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<u32>,
}

/// `spec.step_images`: the registry paths kept for the platform's own
/// workspaces ([`crate::domain::step_image`]). A path is a registry's host
/// name, alone or with a path in it, and holds everything under it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StepImagesConfig {
    /// The paths only a workspace in `tenants`, or the platform itself, may
    /// name an image under.
    #[serde(default)]
    pub kept: Vec<String>,
    /// The paths under them that every workspace may name.
    #[serde(default)]
    pub shared: Vec<String>,
    /// The platform's own workspaces, by their tenants' slugs.
    #[serde(default)]
    pub tenants: Vec<String>,
}

/// `spec.carbon_pipelines`: the workspaces whose Carbon pipelines this node
/// runs ([`crate::domain::carbon_pipelines`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CarbonPipelinesConfig {
    /// The workspaces, by their tenants' slugs. Empty: nobody's run. It is
    /// always written out, so a list left out by mistake stops the start.
    pub tenants: Vec<String>,
}

/// `spec.trees` (AEGIS ADR-147): where workflow runs' code trees live.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TreesConfig {
    /// The `seal_gateway.remote_servers` entry, by its name or a former
    /// name, that runs' trees live on. `None`: the one entry grounded with
    /// `cortex.ground`, when exactly one is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// The origin of the Carbon Forge deployment that server is, such as
    /// `https://carbonforge.dev` (AEGIS ADR-147 Update
    /// `issuer-mint-2026-12-22`): a run a workload starts is granted its
    /// token at `<origin>/api/oauth/token`, and its SEAL mint attestation is
    /// addressed to it. `None`: `https://carbonforge.dev`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The hosts of that deployment's store, such as `store.example.com`
    /// (AEGIS ADR-147 Update `tree-by-signed-links-2026-12-23`): a run's
    /// start reads its tree's files from the signed `https` links to these
    /// hosts that the listing gives. Empty: every file is read with
    /// `blobs.get`, under the run's token's call limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blob_hosts: Vec<String>,
    /// How many files of one tree are copied from those links at once.
    /// `None`: 32 (`TREE_FILES_AT_ONCE` of the tool invocation service).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_at_once: Option<std::num::NonZeroUsize>,
}

/// The one private platform server (AEGIS DEC-132 clause 13), which the SEAL
/// gateway reaches on the platform's own network. Its entry names the one
/// tenant whose people may bind it.
pub const PRIVATE_REMOTE_SERVER: &str = "openbao";

/// One remote server as `seal_gateway.remote_servers` names it (AEGIS
/// ADR-136 G14): its name and, if it has one, the tool a person's token is
/// grounded with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteServer {
    /// The name the gateway registers the server under.
    pub name: String,
    /// The server's tool a token is grounded with (`cortex.ground` for
    /// Carbon Forge, `get_me` for GitHub); `None`: no grounding, and a
    /// binding to the server is stored with no reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grounding_tool: Option<String>,
    /// The names the server was known by before `name` (Carbon Forge
    /// ADR-0198, Update of 2026-10-21, R2): each is read as naming this
    /// server, and none is listed. Empty: none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub former_names: Vec<String>,
    /// The name a person reads the server by, in a refusal such as "You
    /// have not connected Carbon Forge". `None`: its `name`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The one tenant, by its slug, whose people may bind the server.
    /// `None`: every tenant's. [`PRIVATE_REMOTE_SERVER`] must name one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

impl RemoteServer {
    /// A server with no grounding tool.
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            grounding_tool: None,
            former_names: Vec::new(),
            display_name: None,
            tenant: None,
        }
    }

    /// A server whose tokens are grounded with `tool`.
    pub fn grounded_with(name: impl Into<String>, tool: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            grounding_tool: Some(tool.into()),
            former_names: Vec::new(),
            display_name: None,
            tenant: None,
        }
    }

    /// The server, also known by each of `former_names` (Carbon Forge
    /// ADR-0198, Update of 2026-10-21, R2).
    pub fn formerly<I, S>(mut self, former_names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.former_names = former_names.into_iter().map(Into::into).collect();
        self
    }

    /// The server, read by people as `display_name`.
    pub fn displayed_as(mut self, display_name: impl Into<String>) -> Self {
        self.display_name = Some(display_name.into());
        self
    }

    /// The name a person reads the server by: its `display_name`, or its
    /// name.
    pub fn display(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    /// Whether `name` is this server's name or one of its former names.
    pub fn is_named(&self, name: &str) -> bool {
        self.name == name || self.former_names.iter().any(|former| former == name)
    }

    /// Whether the people of `tenant` may bind this server and use a binding
    /// to it. The private platform server with no tenant named admits none.
    pub fn admits_tenant(&self, tenant: &str) -> bool {
        match &self.tenant {
            Some(only) => only == tenant,
            None => !self.is_named(PRIVATE_REMOTE_SERVER),
        }
    }
}

/// An entry of `seal_gateway.remote_servers` as written: a bare name or
/// the object form.
#[derive(Deserialize)]
#[serde(untagged)]
enum RemoteServerEntry {
    Name(String),
    Entry(RemoteServer),
}

/// `seal_gateway.remote_servers` (AEGIS ADR-136 G14a): the remote servers in
/// the order given, each a bare name or `{name, grounding_tool?}`. It
/// dereferences to the servers' names, which is all that the acceptance
/// rule, the start check and the call routing read; the grounding tools are
/// read by [`RemoteServers::entries`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteServers {
    names: Vec<String>,
    grounding_tools: Vec<Option<String>>,
    former_names: Vec<Vec<String>>,
    display_names: Vec<Option<String>>,
    tenants: Vec<Option<String>>,
}

impl RemoteServers {
    /// Whether no remote server is named.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The servers, each with its grounding tool and former names, in the
    /// order given.
    pub fn entries(&self) -> Vec<RemoteServer> {
        self.names
            .iter()
            .zip(&self.grounding_tools)
            .zip(&self.former_names)
            .zip(&self.display_names)
            .zip(&self.tenants)
            .map(
                |((((name, tool), former_names), display_name), tenant)| RemoteServer {
                    name: name.clone(),
                    grounding_tool: tool.clone(),
                    former_names: former_names.clone(),
                    display_name: display_name.clone(),
                    tenant: tenant.clone(),
                },
            )
            .collect()
    }

    /// Each former name with the name of the server it now names (Carbon
    /// Forge ADR-0198, Update of 2026-10-21, R3 step 1).
    pub fn former_names(&self) -> FormerNames {
        FormerNames::of_servers(&self.entries())
    }
}

impl std::ops::Deref for RemoteServers {
    type Target = [String];

    fn deref(&self) -> &[String] {
        &self.names
    }
}

/// Bare names: servers with no grounding tool.
impl FromIterator<String> for RemoteServers {
    fn from_iter<I: IntoIterator<Item = String>>(iter: I) -> Self {
        iter.into_iter().map(RemoteServer::named).collect()
    }
}

impl FromIterator<RemoteServer> for RemoteServers {
    fn from_iter<I: IntoIterator<Item = RemoteServer>>(iter: I) -> Self {
        let mut servers = Self::default();
        for server in iter {
            servers.names.push(server.name);
            servers.grounding_tools.push(server.grounding_tool);
            servers.former_names.push(server.former_names);
            servers.display_names.push(server.display_name);
            servers.tenants.push(server.tenant);
        }
        servers
    }
}

impl<'de> Deserialize<'de> for RemoteServers {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let entries = Vec::<RemoteServerEntry>::deserialize(deserializer)?;
        let servers: Self = entries
            .into_iter()
            .map(|entry| match entry {
                RemoteServerEntry::Name(name) => RemoteServer::named(name),
                RemoteServerEntry::Entry(server) => server,
            })
            .collect();
        // Carbon Forge ADR-0198, Update of 2026-10-21, R2: a former name
        // that is also a name in use would make one name mean two servers;
        // the configuration is refused as it loads.
        check_former_names(&servers.entries()).map_err(serde::de::Error::custom)?;
        check_tenants(&servers.entries()).map_err(serde::de::Error::custom)?;
        Ok(servers)
    }
}

/// A server with no grounding tool, former name, display name or tenant is
/// written as its bare name.
impl Serialize for RemoteServers {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.names.len()))?;
        for server in self.entries() {
            if server.grounding_tool.is_none()
                && server.former_names.is_empty()
                && server.display_name.is_none()
                && server.tenant.is_none()
            {
                seq.serialize_element(&server.name)?;
            } else {
                seq.serialize_element(&server)?;
            }
        }
        seq.end()
    }
}

/// Whether `name` is one the SEAL gateway could register a server under:
/// lowercase letters, digits and hyphens, not empty.
fn is_gateway_server_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// AEGIS DEC-132 clause 13: the private platform server names the one tenant
/// whose people may bind it, and a tenant that is named is not blank.
fn check_tenants(servers: &[RemoteServer]) -> Result<(), String> {
    for server in servers {
        match server.tenant.as_deref().map(str::trim) {
            Some("") => {
                return Err(format!(
                    "seal_gateway.remote_servers: '{}' names an empty tenant",
                    server.name
                ));
            }
            None if server.is_named(PRIVATE_REMOTE_SERVER) => {
                return Err(format!(
                    "seal_gateway.remote_servers: '{}' must name the one tenant whose people may \
                     bind it",
                    server.name
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Carbon Forge ADR-0198, Update of 2026-10-21, R2: each former name is a
/// name the gateway could have registered, is given once, and is no
/// server's name and no other server's former name, so that every name
/// reads as exactly one server. The refusal names both entries.
fn check_former_names(servers: &[RemoteServer]) -> Result<(), String> {
    for (i, server) in servers.iter().enumerate() {
        for (j, former) in server.former_names.iter().enumerate() {
            if !is_gateway_server_name(former) {
                return Err(format!(
                    "seal_gateway.remote_servers: '{}' names the former name '{former}', which \
                     must be lowercase letters, digits and hyphens, the rule of the gateway's \
                     spec.mcp_servers[].name",
                    server.name
                ));
            }
            if server.former_names[..j].contains(former) {
                return Err(format!(
                    "seal_gateway.remote_servers: '{}' names the former name '{former}' twice",
                    server.name
                ));
            }
            for (k, other) in servers.iter().enumerate() {
                if other.name == *former {
                    return Err(if k == i {
                        format!(
                            "seal_gateway.remote_servers: '{}' names its own name as a former name",
                            server.name
                        )
                    } else {
                        format!(
                            "seal_gateway.remote_servers: '{}' names the former name '{former}', \
                             which is the name of the entry '{}'",
                            server.name, other.name
                        )
                    });
                }
                if k != i && other.former_names.contains(former) {
                    return Err(format!(
                        "seal_gateway.remote_servers: '{}' names the former name '{former}', \
                         which the entry '{}' also names as a former name",
                        server.name, other.name
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The remote servers' former names, each with the name of the server it
/// now names (Carbon Forge ADR-0198, Update of 2026-10-21, R2 and R3 step
/// 1): every reader of a server's name resolves a former name to the
/// server's own name before it compares, so a tool `<former>.<tool>`, a
/// contexts key, a manifest's `spec.contexts[].service` or `spec.tools`
/// entry, a profile's or an approval policy's tool pattern and a binding's
/// provider naming a former name are read as naming the server; listings
/// and refusals name the server's own name. Empty (every configuration
/// with no `former_names`): every name reads as written, and nothing
/// changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormerNames {
    /// `(former, current)`, in the order the configuration gives them.
    renames: Vec<(String, String)>,
}

impl FormerNames {
    /// The former names of `servers`, each with its server's name.
    pub fn of_servers(servers: &[RemoteServer]) -> Self {
        Self {
            renames: servers
                .iter()
                .flat_map(|server| {
                    server
                        .former_names
                        .iter()
                        .map(|former| (former.clone(), server.name.clone()))
                })
                .collect(),
        }
    }

    /// Whether no server has a former name.
    pub fn is_empty(&self) -> bool {
        self.renames.is_empty()
    }

    /// The server's own name for `name`: the name it now has when `name` is
    /// a former name, else `name` as written.
    pub fn current<'a>(&'a self, name: &'a str) -> &'a str {
        self.renames
            .iter()
            .find(|(former, _)| former == name)
            .map_or(name, |(_, current)| current.as_str())
    }

    /// The former names of the server named `current`, in order.
    pub fn of<'a>(&'a self, current: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.renames
            .iter()
            .filter(move |(_, now)| now == current)
            .map(|(former, _)| former.as_str())
    }

    /// Every former name, in the order the configuration gives them: what a
    /// stored row is searched for when the former names are rewritten to
    /// their servers' own names at the daemon's start.
    pub fn formers(&self) -> Vec<String> {
        self.renames
            .iter()
            .map(|(former, _)| former.clone())
            .collect()
    }

    /// `tool` (or a tool pattern) with its server, the part before its first
    /// dot, read as the server's own name: `<former>.<rest>` becomes
    /// `<current>.<rest>`, `<former>.*` becomes `<current>.*`; anything
    /// else as written.
    pub fn tool<'a>(&self, tool: &'a str) -> std::borrow::Cow<'a, str> {
        match tool.split_once('.') {
            Some((server, rest)) if self.current(server) != server => {
                std::borrow::Cow::Owned(format!("{}.{rest}", self.current(server)))
            }
            _ => std::borrow::Cow::Borrowed(tool),
        }
    }

    /// Every spelling of `tool` a stored pattern or policy may name it by:
    /// `tool` with its server's own name first, then with each of that
    /// server's former names.
    pub fn spellings(&self, tool: &str) -> Vec<String> {
        let tool = self.tool(tool).into_owned();
        let mut spellings = vec![tool.clone()];
        if let Some((server, rest)) = tool.split_once('.') {
            spellings.extend(self.of(server).map(|former| format!("{former}.{rest}")));
        }
        spellings
    }

    /// A `contexts` map (`{"<server>": <choice>}`) with each key read as its
    /// server's own name. A server named twice, by its name and a former
    /// name or by two former names, takes the bindings both choices name,
    /// in order, each once; when either of them is not a choice of bindings
    /// (`null`, or a value no binding reads from) the two cannot both be
    /// the server's choice, and the map is refused with the sentence naming
    /// both keys.
    pub fn contexts(
        &self,
        map: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Map<String, serde_json::Value>, String> {
        if self.is_empty() {
            return Ok(map);
        }
        fn ids(value: &serde_json::Value) -> Option<Vec<serde_json::Value>> {
            match value {
                serde_json::Value::String(_) => Some(vec![value.clone()]),
                serde_json::Value::Array(items)
                    if !items.is_empty() && items.iter().all(serde_json::Value::is_string) =>
                {
                    Some(items.clone())
                }
                _ => None,
            }
        }
        let mut resolved = serde_json::Map::with_capacity(map.len());
        let mut keyed_by: Vec<(String, String)> = Vec::new();
        for (key, choice) in map {
            let server = self.current(&key).to_string();
            let Some((_, first)) = keyed_by.iter().find(|(s, _)| *s == server) else {
                keyed_by.push((server.clone(), key));
                resolved.insert(server, choice);
                continue;
            };
            let merged = match (resolved.get(&server).and_then(ids), ids(&choice)) {
                (Some(mut chosen), Some(more)) => {
                    for id in more {
                        if !chosen.contains(&id) {
                            chosen.push(id);
                        }
                    }
                    chosen
                }
                _ => {
                    return Err(format!(
                        "contexts chooses for the server '{server}' twice, as '{first}' and as \
                         '{key}', and one of the two chooses no binding; choose for it once"
                    ))
                }
            };
            resolved.insert(server, serde_json::Value::Array(merged));
        }
        Ok(resolved)
    }

    /// An execution's recorded choices with each server read by its own
    /// name, a server recorded under two of its names taking the bindings
    /// both name; where that cannot be read, the choice under the server's
    /// own name stands.
    pub fn execution_contexts(
        &self,
        contexts: crate::domain::execution::ExecutionContexts,
    ) -> crate::domain::execution::ExecutionContexts {
        use crate::domain::execution::ServerChoice;
        if self.is_empty() {
            return contexts;
        }
        let value_of = |choice: &ServerChoice| match choice {
            ServerChoice::NotGiven | ServerChoice::None => serde_json::Value::Null,
            ServerChoice::Bindings(ids) => serde_json::Value::Array(
                ids.iter()
                    .map(|id| serde_json::Value::String(id.0.to_string()))
                    .collect(),
            ),
        };
        // The server's own name first, so it stands where the two differ.
        let mut ordered = serde_json::Map::new();
        let mut former = serde_json::Map::new();
        for (server, choice) in contexts.servers() {
            if matches!(choice, ServerChoice::NotGiven) {
                continue;
            }
            if self.current(server) == server {
                ordered.insert(server.to_string(), value_of(choice));
            } else {
                former.insert(server.to_string(), value_of(choice));
            }
        }
        let mut map = ordered.clone();
        map.extend(former.clone());
        let resolved = match self.contexts(map) {
            Ok(resolved) => resolved,
            Err(_) => {
                let mut kept = ordered;
                for (server, choice) in former {
                    kept.entry(self.current(&server).to_string())
                        .or_insert(choice);
                }
                kept
            }
        };
        crate::domain::execution::ExecutionContexts::from_value(Some(&serde_json::Value::Object(
            resolved,
        )))
    }

    /// `manifest` with each `spec.tools` entry and each
    /// `spec.contexts[].service` read by its server's own name.
    pub fn manifest(
        &self,
        mut manifest: crate::domain::agent::AgentManifest,
    ) -> crate::domain::agent::AgentManifest {
        if self.is_empty() {
            return manifest;
        }
        for tool in &mut manifest.spec.tools {
            if let std::borrow::Cow::Owned(resolved) = self.tool(tool) {
                *tool = resolved;
            }
        }
        for context in &mut manifest.spec.contexts {
            let service = self.current(context.service.trim());
            if service != context.service.trim() {
                context.service = service.to_string();
            }
        }
        manifest
    }
}

impl SealGatewayConfig {
    /// `remote_servers`, each checked by the rule the SEAL gateway applies
    /// to its own `spec.mcp_servers[].name` (`aegis-seal-gateway` `cc0db0f`,
    /// `src/domain/remote_mcp.rs` 18-27 and `src/infrastructure/config.rs`
    /// 55-60): lowercase letters, digits and hyphens, not empty, named once.
    /// A name the gateway could not register is refused here with the
    /// reason, so the daemon does not start with it, rather than answering
    /// its tools as missing at the first call.
    pub fn remote_server_names(&self) -> anyhow::Result<Vec<String>> {
        let mut names: Vec<String> = Vec::with_capacity(self.remote_servers.len());
        for name in self.remote_servers.iter() {
            if !is_gateway_server_name(name) {
                anyhow::bail!(
                    "seal_gateway.remote_servers: '{name}' must be lowercase letters, digits and \
                     hyphens, the rule of the gateway's spec.mcp_servers[].name"
                );
            }
            if names.contains(name) {
                anyhow::bail!("seal_gateway.remote_servers: '{name}' is named twice");
            }
            names.push(name.clone());
        }
        check_former_names(&self.remote_servers.entries()).map_err(anyhow::Error::msg)?;
        Ok(names)
    }

    /// The remote servers' former names (Carbon Forge ADR-0198, Update of
    /// 2026-10-21, R3 step 1), each with the name of the server it names.
    pub fn former_names(&self) -> FormerNames {
        self.remote_servers.former_names()
    }

    /// `remote_servers` with each server's grounding tool, the names checked
    /// as [`Self::remote_server_names`] checks them and each grounding tool
    /// by its rule (AEGIS ADR-136 G14a): not empty, letters, digits, '.',
    /// '_' and '-' only.
    pub fn remote_server_entries(&self) -> anyhow::Result<Vec<RemoteServer>> {
        self.remote_server_names()?;
        let entries = self.remote_servers.entries();
        for entry in &entries {
            if let Some(tool) = &entry.grounding_tool {
                let valid = !tool.is_empty()
                    && tool
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
                if !valid {
                    anyhow::bail!(
                        "seal_gateway.remote_servers: '{}' names the grounding tool '{tool}', \
                         which must be letters, digits, '.', '_' and '-'",
                        entry.name
                    );
                }
            }
            if entry
                .display_name
                .as_deref()
                .is_some_and(|display| display.trim().is_empty())
            {
                anyhow::bail!(
                    "seal_gateway.remote_servers: '{}' names an empty display_name",
                    entry.name
                );
            }
        }
        Ok(entries)
    }
}

/// The client Zaru Web signs a person in with, where `spec.zaru` names none.
pub const DEFAULT_WEB_CLIENT_ID: &str = "zaru-client";

fn default_web_client_id() -> String {
    DEFAULT_WEB_CLIENT_ID.to_string()
}

/// Configuration for the Zaru consumer product service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZaruConfig {
    /// Base URL for the zaru-client service. Supports `env:VAR_NAME` syntax.
    pub public_url: SensitiveUrl,
    /// Shared secret for zaru-client internal endpoints. Supports `env:VAR_NAME` syntax.
    pub internal_secret: SensitiveString,
    /// The client a person's session on Zaru Web is signed in with: its
    /// tokens name it as `azp`. An API key has no claims, and the CLI and
    /// each connected client name their own, so a yes that only the web may
    /// give is told by it (AEGIS DEC-137 c10).
    #[serde(default = "default_web_client_id")]
    pub web_client_id: String,
}

/// Stripe billing configuration (SaaS mode only).
/// If omitted from `NodeConfigSpec`, billing endpoints return 501 Not Implemented.
///
/// Price IDs are fetched dynamically from Stripe at runtime via `GET /v1/billing/prices`
/// rather than being hardcoded in configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BillingConfig {
    /// Stripe API secret key. Supports `env:VAR_NAME` syntax.
    pub stripe_secret_key: SensitiveString,

    /// Stripe webhook signing secret. Supports `env:VAR_NAME` syntax.
    #[serde(default)]
    pub stripe_webhook_secret: Option<SensitiveString>,

    /// HMAC-SHA256 key used to sign team invitation tokens (ADR-111
    /// §Invitation Flow). Supports `env:VAR_NAME` syntax. If absent, team
    /// invitations are disabled and the invitation endpoint returns 501.
    #[serde(default)]
    pub invitation_hmac_key: Option<SensitiveString>,
}

// Default value functions
fn default_true() -> bool {
    true
}

fn default_max_retries() -> u32 {
    3
}

fn default_retry_delay() -> u64 {
    1000
}

fn default_heartbeat() -> u64 {
    30
}

fn default_log_level() -> String {
    "info".to_string()
}

fn default_orchestrator_url() -> SensitiveUrl {
    SensitiveUrl::new("http://localhost:8088")
}

fn default_log_format() -> String {
    "text".to_string()
}

fn default_metrics_port() -> u16 {
    9091
}

/// Default Prometheus metrics bind address.
///
/// Security audit 002 finding 4.37.18: defaults to `127.0.0.1` (loopback)
/// so the metrics endpoint is not unauthenticated-exposed on the public
/// network unless an operator explicitly opts in.
fn default_metrics_bind_address() -> String {
    "127.0.0.1".to_string()
}

fn default_metrics_path() -> String {
    "/metrics".to_string()
}

/// Default network bind address.
///
/// Security audit 002 §4.27: defaults to `127.0.0.1` (loopback). Operators
/// MUST explicitly opt in to binding on a non-loopback address by setting
/// `spec.network.bind_address`, AND MUST also configure `spec.network.tls`
/// when doing so. The startup-time validation in `NodeConfigManifest::validate`
/// refuses to boot otherwise.
fn default_bind_address() -> String {
    "127.0.0.1".to_string()
}

/// Returns true if the configured bind address is a loopback address. Used
/// by the startup-time TLS / mTLS validation gates (audit 002 §4.9, §4.27).
pub fn is_loopback_bind(bind: &str) -> bool {
    // Accept both bare host strings ("127.0.0.1", "::1", "localhost") and
    // the documented YAML form. Anything that is not unambiguously loopback
    // is treated as exposed.
    if bind.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(addr) = bind.parse::<std::net::IpAddr>() {
        return addr.is_loopback();
    }
    false
}

fn default_api_port() -> u16 {
    8088
}

fn default_grpc_port() -> u16 {
    50051
}

fn default_storage_backend() -> String {
    "local_host".to_string()
}

fn default_storage_nfs_port() -> Option<u16> {
    Some(2049) // Standard NFS port (ADR-036)
}

fn default_seaweedfs_mount_point() -> String {
    PathBuf::from("/")
        .join("var")
        .join("lib")
        .join("aegis")
        .join("storage")
        .to_string_lossy()
        .into_owned()
}

fn default_local_host_mount_point() -> String {
    PathBuf::from("/")
        .join("var")
        .join("lib")
        .join("aegis")
        .join("local-host-volumes")
        .to_string_lossy()
        .into_owned()
}

fn default_ttl_hours() -> u32 {
    24
}

fn default_size_limit_mb() -> u64 {
    1000
}

fn default_max_size_limit_mb() -> u64 {
    10000
}

fn default_max_ttl_hours() -> u32 {
    24
}

fn default_gc_interval_minutes() -> u32 {
    60
}

fn default_s3_region() -> String {
    "us-east-1".to_string()
}

fn default_seal_audiences() -> Vec<String> {
    vec!["aegis-agents".to_string()]
}
fn default_seal_token_ttl() -> u64 {
    3600
}
fn default_db_max_connections() -> u32 {
    5
}
fn default_db_connect_timeout_seconds() -> u64 {
    5
}
fn default_temporal_address() -> SensitiveUrl {
    SensitiveUrl::new("temporal:7233")
}
fn default_temporal_worker_http_endpoint() -> SensitiveUrl {
    SensitiveUrl::new("http://localhost:3000")
}
fn default_temporal_namespace() -> String {
    "default".to_string()
}
fn default_temporal_task_queue() -> String {
    "aegis-agents".to_string()
}

fn default_cluster_grpc_port() -> u16 {
    50056
}
fn default_heartbeat_interval() -> u64 {
    30
}
fn default_token_refresh_margin() -> u64 {
    120
}
fn default_keypair_path() -> PathBuf {
    PathBuf::from("~/.aegis/node_keypair")
}

impl Default for LLMSelection {
    fn default() -> Self {
        Self {
            strategy: LLMSelectionStrategy::PreferLocal,
            default_provider: None,
            fallback_provider: None,
            max_retries: 3,
            retry_delay_ms: 1000,
        }
    }
}

/// `spec.workload_identity` (AEGIS ADR-164 W1, W10).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadIdentityConfig {
    /// The deployment's public API origin, e.g. `https://api.myzaru.com`:
    /// an https origin with no path. Literal or `env:VAR_NAME`. It is the
    /// `iss` of every SEAL security token this deployment signs, and the
    /// origin a trusted issuer's audience names.
    #[serde(default)]
    pub api_origin: Option<String>,
    /// The socket peers whose `CF-Connecting-IP` header core believes, as
    /// CIDR blocks: the edge proxies in front of it. The token exchange
    /// limits refusals per client address; a request from one of these is
    /// keyed on the address the edge forwards, any other on its socket peer.
    /// `X-Forwarded-For` is never read. Empty by default: every request is
    /// keyed on its socket peer.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
}

/// `spec.event_bus` (AEGIS ADR-030, ADR-152 D3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventBusConfig {
    /// How many events the bus holds for its slowest live subscriber before
    /// that one misses the oldest. Default 1000, which is also the least
    /// (ADR-152 D3); at most 100000, since the ring is allocated whole.
    #[serde(default = "default_event_bus_capacity")]
    pub capacity: usize,
}

fn default_event_bus_capacity() -> usize {
    1000
}

impl Default for EventBusConfig {
    fn default() -> Self {
        Self {
            capacity: default_event_bus_capacity(),
        }
    }
}

impl EventBusConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if !(1000..=100_000).contains(&self.capacity) {
            anyhow::bail!(
                "spec.event_bus.capacity must be between 1000 and 100000, got {}",
                self.capacity
            );
        }
        Ok(())
    }
}

/// `spec.request_bodies`: how the bodies of HTTP requests arrive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RequestBodyLimits {
    /// The most a body may have without a place. Default 65536.
    pub without_place_bytes: u64,
    /// Places for larger bodies from outside while they arrive. Default 64.
    pub places_outside: usize,
    /// Places for larger bodies from private addresses, our own services
    /// among them. Default 64.
    pub places_inside: usize,
    /// Of `places_outside`, the most one address has at a time. Default 8.
    pub places_per_address: usize,
    /// Of `places_inside`, the most one address has at a time. Default 32.
    pub places_per_inside_address: usize,
    /// Places for larger bodies from runs, each known by the token it was
    /// launched with. Default 64.
    pub places_for_runs: usize,
    /// Of `places_for_runs`, the most one customer's runs have at a time.
    /// Default 16.
    pub places_per_customer: usize,
    /// How long a body waits for a place before it is refused. Default 5.
    pub place_wait_secs: u64,
    /// How long a body may take to arrive, the wait not counted. Default 30.
    pub complete_within_secs: u64,
}

impl Default for RequestBodyLimits {
    fn default() -> Self {
        Self {
            without_place_bytes: 64 * 1024,
            places_outside: 64,
            places_inside: 64,
            places_per_address: 8,
            places_per_inside_address: 32,
            places_for_runs: 64,
            places_per_customer: 16,
            place_wait_secs: 5,
            complete_within_secs: 30,
        }
    }
}

impl RequestBodyLimits {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, for_one, places) in [
            (
                "places_per_address",
                self.places_per_address,
                self.places_outside,
            ),
            (
                "places_per_inside_address",
                self.places_per_inside_address,
                self.places_inside,
            ),
            (
                "places_per_customer",
                self.places_per_customer,
                self.places_for_runs,
            ),
        ] {
            if !(1..=places).contains(&for_one) {
                anyhow::bail!(
                    "spec.request_bodies.{name} must be between 1 and the {places} places there are, got {for_one}"
                );
            }
        }
        if !(1..=600).contains(&self.complete_within_secs) {
            anyhow::bail!(
                "spec.request_bodies.complete_within_secs must be between 1 and 600, got {}",
                self.complete_within_secs
            );
        }
        if self.place_wait_secs > 60 {
            anyhow::bail!(
                "spec.request_bodies.place_wait_secs must be at most 60, got {}",
                self.place_wait_secs
            );
        }
        Ok(())
    }
}

/// `spec.ci` (AEGIS ADR-050, Update of 2026-12-21).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiConfig {
    #[serde(default)]
    pub cache: CiCacheConfig,
}

/// `spec.ci.cache` (E7 item 7): each limit's default when absent is 10 GB
/// and 7 days.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiCacheConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes_per_tenant: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evict_after_days: Option<u32>,
}

impl Default for NodeConfigSpec {
    fn default() -> Self {
        Self {
            node: NodeIdentity {
                id: uuid::Uuid::new_v4().to_string(),
                node_type: NodeType::Edge,
                region: None,
                tags: vec![],
                resources: None,
            },
            llm_providers: vec![],
            llm_selection: LLMSelection::default(),
            runtime: RuntimeConfig::default(),
            network: None,
            observability: None,
            storage: None,
            tool_capabilities: None,
            builtin_dispatchers: None,
            registry_credentials: vec![],
            database: None,
            temporal: None,
            cortex: None,
            secrets: None,
            seal: None,
            cluster: None,
            platform: None,
            security_contexts: None,
            network_layer: None,
            event_bus: EventBusConfig::default(),
            request_bodies: RequestBodyLimits::default(),
            ci: None,
            harness: None,
            iam: None,
            grpc_auth: None,
            seal_gateway: None,
            trees: None,
            image_builds: None,
            step_images: None,
            carbon_pipelines: None,
            image_tag: None,
            deploy_builtins: false,
            force_deploy_builtins: None,
            max_execution_list_limit: None,
            billing: None,
            zaru: None,
            oauth_providers: Vec::new(),
            goals: GoalsConfig::default(),
            http_connections: HttpConnectionLimits::default(),
            vault: VaultConfig::default(),
            workload_identity: WorkloadIdentityConfig::default(),
            app_connections: AppConnectionsConfig::default(),
        }
    }
}

impl Default for NodeConfigManifest {
    fn default() -> Self {
        let hostname = hostname::get()
            .ok()
            .and_then(|h| h.into_string().ok())
            .unwrap_or_else(|| "aegis-node".to_string());

        Self {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "NodeConfig".to_string(),
            metadata: ManifestMetadata {
                name: hostname,
                version: Some("1.0.0".to_string()),
                labels: None,
            },
            spec: NodeConfigSpec::default(),
        }
    }
}

/// A security context that is configured and could not be read. Nothing runs
/// under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedContext {
    /// Its name, or its place in the list (`#2`) when it has none.
    pub name: String,
    /// What could not be read, and what to write instead where that is known.
    pub reason: String,
}

impl std::fmt::Display for ClosedContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "security context '{}' is closed on this node: {}",
            self.name, self.reason
        )
    }
}

impl std::error::Error for ClosedContext {}

/// How much of the set of security contexts that the nodes of one database
/// share a start could read. The set comes from the configuration file and
/// the global configuration layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SharedContexts {
    /// Every name of the set is known, those of closed contexts included.
    #[default]
    Whole,
    /// The set holds a context whose name is not known.
    InPart,
    /// The global layer could not be read: what it sets is not known.
    Unread,
}

impl SharedContexts {
    /// How much of the set `stored`, the global layer, lets a start read.
    pub fn of_global_layer(stored: &serde_json::Value) -> Self {
        let Some(settings) = stored.as_object() else {
            return Self::Unread;
        };
        match settings.get("security_contexts") {
            None | Some(serde_json::Value::Null) => Self::Whole,
            Some(serde_json::Value::Array(contexts))
                if contexts.iter().all(|context| {
                    context
                        .get("name")
                        .is_some_and(serde_json::Value::is_string)
                }) =>
            {
                Self::Whole
            }
            Some(_) => Self::InPart,
        }
    }
}

/// Why a layer for one node sets no security contexts, and where to set them.
const CONTEXTS_ARE_SHARED: &str = "security_contexts cannot be set for one node, because all nodes of a database share one set; set them in the configuration file or in the global layer";

/// Refuses a configuration layer for one node that sets security contexts,
/// an empty list or null included.
pub fn check_node_layer_sets_no_contexts(spec: &serde_json::Value) -> anyhow::Result<()> {
    if spec.get("security_contexts").is_some() {
        anyhow::bail!(CONTEXTS_ARE_SHARED);
    }
    Ok(())
}

/// Reads the security contexts of a configuration stored as JSON one by one:
/// those that read, and those that do not with the reason.
fn read_stored_contexts(
    contexts: &[serde_json::Value],
) -> (Vec<SecurityContextDefinition>, Vec<ClosedContext>) {
    let mut read = Vec::new();
    let mut unread = Vec::new();
    for (at, context) in contexts.iter().enumerate() {
        match SecurityContextDefinition::deserialize(context) {
            Ok(context) => read.push(context),
            Err(error) => unread.push(ClosedContext {
                name: context
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| format!("#{}", at + 1), str::to_string),
                reason: error.to_string(),
            }),
        }
    }
    (read, unread)
}

/// Refuses a configuration about to be stored whose security contexts cannot
/// be read, naming the first of them.
pub fn check_stored_security_contexts(spec: &serde_json::Value) -> anyhow::Result<()> {
    let contexts = match spec.get("security_contexts") {
        None | Some(serde_json::Value::Null) => return Ok(()),
        Some(serde_json::Value::Array(contexts)) => contexts,
        Some(_) => anyhow::bail!("security_contexts is not a list of security contexts"),
    };
    let (_, unread) = read_stored_contexts(contexts);
    if let Some(context) = unread.first() {
        anyhow::bail!(
            "security context '{}' cannot be read: {}",
            context.name,
            context.reason
        );
    }
    Ok(())
}

/// Reads `subcommand_allowlist`, and refuses the list it was once documented
/// as with the form to write.
fn subcommands_by_command<'de, D>(
    deserializer: D,
) -> Result<Option<HashMap<String, Vec<String>>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ByCommand;

    impl<'de> serde::de::Visitor<'de> for ByCommand {
        type Value = Option<HashMap<String, Vec<String>>>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("the allowed first arguments of each command")
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _: A) -> Result<Self::Value, A::Error> {
            Err(serde::de::Error::custom(
                "`subcommand_allowlist` is a list and names no command; write it by command: subcommand_allowlist: { npm: [install, run] }",
            ))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            HashMap::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
    }

    deserializer.deserialize_any(ByCommand)
}

impl NodeConfigManifest {
    /// Load configuration from YAML file
    pub fn from_yaml_file(path: impl AsRef<Path>) -> anyhow::Result<Self> {
        Ok(Self::read_yaml_file(path)?.0)
    }

    /// The configuration of the file at `path`, and of the same reading what
    /// of the file may leave the node.
    fn read_yaml_file(path: impl AsRef<Path>) -> anyhow::Result<(Self, LocalConfig)> {
        let content = std::fs::read_to_string(path)?;
        let config: Self = serde_yaml::from_str(&content)?;
        config.warn_of_settings_without_effect(&content);
        let local = LocalConfig::of_file(&content, chrono::Utc::now());
        Ok((config, local))
    }

    /// Load an edge's configuration file. A security context that cannot be
    /// read is closed instead of stopping the daemon, whose owner would only
    /// see the machine offline: it is left out, and returned with the reason
    /// so that every call under it is refused with it. Anything else that
    /// cannot be read is an error, as for any node (zaru ITEM-2125).
    pub fn load_for_edge(path: impl AsRef<Path>) -> anyhow::Result<(Self, Vec<ClosedContext>)> {
        let content = std::fs::read_to_string(path)?;
        let (mut config, closed) = Self::from_yaml_closing_unread_contexts(&content)?;
        config.warn_of_settings_without_effect(&content);
        config.apply_env_overrides();
        Ok((config, closed))
    }

    fn from_yaml_closing_unread_contexts(yaml: &str) -> anyhow::Result<(Self, Vec<ClosedContext>)> {
        let unread = match serde_yaml::from_str::<Self>(yaml) {
            Ok(config) => return Ok((config, Vec::new())),
            Err(unread) => unread,
        };
        let mut file: serde_yaml::Value = serde_yaml::from_str(yaml)?;
        let mut closed: Vec<ClosedContext> = Vec::new();
        if let Some(contexts) = file
            .get_mut("spec")
            .and_then(|spec| spec.get_mut("security_contexts"))
            .and_then(serde_yaml::Value::as_sequence_mut)
        {
            let mut position = 0;
            contexts.retain(|context| {
                position += 1;
                // Read from text, as the file is: a plain `1.0` is a string
                // there where a string is asked for.
                let read = serde_yaml::to_string(context)
                    .and_then(|text| serde_yaml::from_str::<SecurityContextDefinition>(&text));
                let Err(error) = read else { return true };
                let error = error.to_string();
                closed.push(ClosedContext {
                    name: context
                        .get("name")
                        .and_then(serde_yaml::Value::as_str)
                        .map_or_else(|| format!("#{position}"), str::to_string),
                    // The line is one of this context's own text, not of the file.
                    reason: error
                        .rsplit_once(" at line ")
                        .map_or(error.as_str(), |(reason, _)| reason)
                        .to_string(),
                });
                false
            });
            // Another context of the same name does not stand in for it.
            contexts.retain(|context| {
                let name = context.get("name").and_then(serde_yaml::Value::as_str);
                !closed.iter().any(|c| name == Some(c.name.as_str()))
            });
        }
        if closed.is_empty() {
            return Err(unread.into());
        }
        let config = serde_yaml::from_str(&serde_yaml::to_string(&file)?)?;
        Ok((config, closed))
    }

    /// The path of each key of the configuration file `yaml` that this version
    /// reads nothing from, a mistyped and a removed one alike. No value of the
    /// file is in them; the error of a file that does not read may quote one.
    pub fn unread_keys(yaml: &str) -> Result<Vec<String>, serde_yaml::Error> {
        let look_through = |yaml: &str| {
            let (keys, read) = crate::domain::unread_keys::unread_keys::<Self, _>(
                serde_yaml::Deserializer::from_str(yaml),
            );
            read.map(|()| keys)
        };
        look_through(yaml).or_else(|_| {
            // An edge runs on without the security contexts it cannot read,
            // and is told of them apart.
            let mut file: serde_yaml::Value = serde_yaml::from_str(yaml)?;
            if let Some(spec) = file
                .get_mut("spec")
                .and_then(serde_yaml::Value::as_mapping_mut)
            {
                spec.remove("security_contexts");
            }
            look_through(&serde_yaml::to_string(&file)?)
        })
    }

    /// Warn of each setting of the file `content` that changes nothing.
    fn warn_of_settings_without_effect(&self, content: &str) {
        self.warn_of_limits_not_enforced();
        let Ok(keys) = Self::unread_keys(content) else {
            tracing::warn!(
                "the configuration file could not be looked through for keys that nothing reads"
            );
            return;
        };
        for key in keys {
            let instead = if key.starts_with("spec.runtime.") && key.ends_with("network_mode") {
                ". What agents and steps may reach is their manifests' `network`, through spec.network_layer"
            } else if key == "spec.observability.tracing" {
                ". Logs are exported through spec.observability.logging.otlp_endpoint; traces are not exported"
            } else {
                ""
            };
            tracing::warn!(
                "{key} is not a setting of this version and changes nothing; correct or remove it{instead}"
            );
        }
    }

    /// Warn of each limit of a security context that no call is held to yet.
    pub fn warn_of_limits_not_enforced(&self) {
        for context in self.spec.security_contexts.iter().flatten() {
            for limit in context.limits_not_enforced() {
                tracing::warn!(
                    "security context '{}' sets a limit no call is held to yet: {limit}",
                    context.name
                );
            }
        }
    }

    /// Save configuration to YAML file
    pub fn to_yaml_file(&self, path: impl AsRef<Path>) -> anyhow::Result<()> {
        let yaml = serde_yaml::to_string(self)?;
        std::fs::write(path, yaml)?;
        Ok(())
    }

    /// Parse configuration from YAML string
    pub fn from_yaml_str(yaml: &str) -> anyhow::Result<Self> {
        let config = serde_yaml::from_str(yaml)?;
        Ok(config)
    }

    /// Extract the minimal bootstrap configuration needed to establish database
    /// connectivity and controller contact (ADR-060 Gap 059-12).
    ///
    /// The returned [`BootstrapConfig`] contains only the fields required before
    /// the full merged configuration is available from the database.
    pub fn bootstrap(&self) -> BootstrapConfig {
        let cluster = self.spec.cluster.as_ref();
        BootstrapConfig {
            node_id: self.spec.node.id.clone(),
            role: cluster.map(|c| c.role).unwrap_or_default(),
            database: self.spec.database.clone(),
            controller_endpoint: cluster
                .and_then(|c| c.controller.as_ref())
                .map(|ctrl| ctrl.endpoint.clone()),
            node_keypair_path: cluster
                .map(|c| c.node_keypair_path.clone())
                .unwrap_or_else(default_keypair_path),
        }
    }

    /// Apply one configuration layer stored in the database, `layer` in a
    /// refusal's words, over the current spec (ADR-060 Gap 059-2). A setting
    /// the layer holds wins; every other stays as it is.
    ///
    /// What cannot be read never stops the node (zaru ITEM-2125):
    /// - a security context is closed, so that the calls it governs are
    ///   refused, and is added to `closed`. A layer's list replaces the one
    ///   under it, its closed contexts included; contexts that are no list
    ///   close all of those under it.
    /// - any other setting is left out, and the value under it stands. Each is
    ///   answered with its reason, for the log.
    pub fn apply_stored_layer(
        &mut self,
        layer: &str,
        stored: &serde_json::Value,
        closed: &mut Vec<ClosedContext>,
    ) -> Vec<String> {
        let Some(settings) = stored.as_object() else {
            return vec!["the layer is not a set of settings".to_string()];
        };
        let mut settings = settings.clone();
        match settings.remove("security_contexts") {
            None => {}
            Some(serde_json::Value::Null) => {
                self.spec.security_contexts = None;
                closed.clear();
            }
            Some(serde_json::Value::Array(contexts)) => {
                let (mut read, unread) = read_stored_contexts(&contexts);
                // Another context of the same name does not stand in for it.
                read.retain(|context| !unread.iter().any(|c| c.name == context.name));
                self.spec.security_contexts = Some(read);
                *closed = unread
                    .into_iter()
                    .map(|context| ClosedContext {
                        reason: format!("{layer} cannot be read: {}", context.reason),
                        name: context.name,
                    })
                    .collect();
            }
            Some(_) => {
                let under = self.spec.security_contexts.take().unwrap_or_default();
                closed.extend(under.into_iter().map(|context| ClosedContext {
                    name: context.name,
                    reason: format!(
                        "{layer} cannot be read: security_contexts is not a list of security contexts"
                    ),
                }));
            }
        }

        // As a whole first: one setting may lean on another of the layer.
        if settings.is_empty() || self.apply_stored_settings(settings.clone()).is_ok() {
            return Vec::new();
        }
        settings
            .into_iter()
            .filter_map(|(key, value)| {
                self.apply_stored_settings(serde_json::Map::from_iter([(key.clone(), value)]))
                    .err()
                    .map(|error| format!("{key}: {error}"))
            })
            .collect()
    }

    /// Close every security context on this node, because `layer`, stored for
    /// this node alone, sets `contexts` of its own: those of the shared set
    /// and those it names. Left out in silence, it could leave the node wider
    /// than its operator wrote it. The shared set itself stays as it is.
    pub fn close_contexts_of_node_layer(
        &self,
        layer: &str,
        contexts: &serde_json::Value,
        closed: &mut Vec<ClosedContext>,
    ) {
        let shared = self.spec.security_contexts.iter().flatten();
        let own = contexts.as_array().into_iter().flatten();
        let names: std::collections::BTreeSet<&str> = shared
            .map(|context| context.name.as_str())
            .chain(own.filter_map(|context| context.get("name")?.as_str()))
            .collect();
        for name in names {
            if !closed.iter().any(|context| context.name == name) {
                closed.push(ClosedContext {
                    name: name.to_string(),
                    reason: format!("{layer} is refused: {CONTEXTS_ARE_SHARED}"),
                });
            }
        }
    }

    /// Merge `settings` over the spec, or change nothing: when they cannot be
    /// read, do not validate, or take away a field a node needs (ADR-060 §4).
    fn apply_stored_settings(
        &mut self,
        settings: serde_json::Map<String, serde_json::Value>,
    ) -> anyhow::Result<()> {
        let keys: Vec<String> = settings.keys().cloned().collect();
        let merged = deep_merge_json(
            serde_json::to_value(&self.spec)?,
            serde_json::Value::Object(settings),
        );
        let spec: NodeConfigSpec = serde_json::from_value(merged)?;
        let effective = MergedConfig {
            payload: serde_json::to_value(&spec)?,
            version: String::new(),
        };
        if let Err(missing) = EffectiveConfigValidator::validate(&effective) {
            if let Some(field) = missing.iter().find(|field| keys.contains(field)) {
                anyhow::bail!("a node needs {field}");
            }
        }
        let before = std::mem::replace(&mut self.spec, spec);
        if let Err(error) = self.validate() {
            self.spec = before;
            return Err(error);
        }
        Ok(())
    }

    /// Filesystem locations [`Self::discover_config`] probes, in order, after
    /// `--config` and `AEGIS_CONFIG_PATH`.
    ///
    /// 1. `./aegis-config.yaml` (working directory)
    /// 2. `~/.aegis/aegis-config.yaml` (user home), when a home directory is known
    /// 3. `/etc/aegis/aegis-config.yaml` (Unix) or `%ProgramData%\Aegis\aegis-config.yaml` (Windows)
    pub fn discovery_search_paths() -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(3);
        paths.push(PathBuf::from("./aegis-config.yaml"));
        if let Some(home) = dirs::home_dir() {
            paths.push(home.join(".aegis").join("aegis-config.yaml"));
        }
        paths.push(Self::system_discovery_path());
        paths
    }

    /// Labels for [`Self::discovery_search_paths`], in the same order, as
    /// `aegis config show --paths` prints them.
    pub fn discovery_search_path_labels() -> Vec<String> {
        Self::discovery_search_paths()
            .into_iter()
            .map(|path| {
                if path.as_path() == Path::new("./aegis-config.yaml") {
                    "./aegis-config.yaml".to_string()
                } else if dirs::home_dir()
                    .map(|home| path == home.join(".aegis").join("aegis-config.yaml"))
                    .unwrap_or(false)
                {
                    "~/.aegis/aegis-config.yaml".to_string()
                } else {
                    path.display().to_string()
                }
            })
            .collect()
    }

    fn system_discovery_path() -> PathBuf {
        #[cfg(unix)]
        {
            PathBuf::from("/")
                .join("etc")
                .join("aegis")
                .join("aegis-config.yaml")
        }
        #[cfg(windows)]
        {
            std::env::var_os("ProgramData")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("Aegis")
                .join("aegis-config.yaml")
        }
    }

    /// Discover configuration file using precedence order
    /// 1. AEGIS_CONFIG_PATH environment variable
    /// 2. the paths [`Self::discovery_search_paths`] returns, in that order
    pub fn discover_config() -> Option<PathBuf> {
        // 1. Environment variable
        if let Ok(path) = std::env::var("AEGIS_CONFIG_PATH") {
            let path = PathBuf::from(path);
            if path.exists() {
                return Some(path);
            }
        }

        for path in Self::discovery_search_paths() {
            if path.exists() {
                return Some(path);
            }
        }

        None
    }

    /// Load configuration with discovery, fallback to default
    pub fn load_or_default(cli_path: Option<PathBuf>) -> anyhow::Result<Self> {
        Ok(Self::load_with_local_config(cli_path)?.0)
    }

    /// [`Self::load_or_default`], with what of the file may leave the node
    /// (AEGIS ADR-073 section 5b); `None` where no file was found.
    pub fn load_with_local_config(
        cli_path: Option<PathBuf>,
    ) -> anyhow::Result<(Self, Option<LocalConfig>)> {
        // 1. Explicit CLI path (Fail if missing/invalid)
        if let Some(path) = cli_path {
            tracing::info!("Loading configuration from explicit path: {:?}", path);
            let (mut config, local) = Self::read_yaml_file(&path)
                .map_err(|e| anyhow::anyhow!("Failed to search/load config at {path:?}: {e}"))?;
            config.apply_env_overrides();
            return Ok((config, Some(local)));
        }

        // 2. Discovery (Env -> Cwd -> Home -> System)
        if let Some(config_path) = Self::discover_config() {
            tracing::info!(
                "Loading configuration from discovered path: {:?}",
                config_path
            );
            let (mut config, local) = Self::read_yaml_file(config_path)?;
            config.apply_env_overrides();
            Ok((config, Some(local)))
        } else {
            tracing::warn!(
                "No configuration file found in standard locations. Using empty defaults."
            );
            let mut config = Self::default();
            config.apply_env_overrides();
            Ok((config, None))
        }
    }

    /// Returns true when the node is explicitly configured for production use.
    pub fn is_production(&self) -> bool {
        self.metadata
            .labels
            .as_ref()
            .and_then(|labels| labels.get("environment"))
            .map(|value| value.eq_ignore_ascii_case("production"))
            .unwrap_or(false)
            || self
                .spec
                .node
                .tags
                .iter()
                .any(|tag| tag.eq_ignore_ascii_case("production"))
    }

    /// Apply environment variable overrides to configuration.
    ///
    /// Standard precedence: explicit YAML value > env var override > default.
    /// Only overrides fields that are still at their default values.
    pub fn apply_env_overrides(&mut self) {
        // AEGIS_PORT → spec.network.port (only if network config uses default port)
        if let Ok(port_str) = std::env::var("AEGIS_PORT") {
            if let Ok(port) = port_str.parse::<u16>() {
                let network = self.spec.network.get_or_insert_with(|| NetworkConfig {
                    bind_address: default_bind_address(),
                    port: default_api_port(),
                    grpc_port: default_grpc_port(),
                    orchestrator_endpoint: None,
                    heartbeat_interval_seconds: default_heartbeat(),
                    tls: None,
                    allow_insecure_bind: false,
                });
                if network.port == default_api_port() {
                    network.port = port;
                }
            }
        }

        // AEGIS_HOST → spec.network.bind_address (only if at default)
        if let Ok(host) = std::env::var("AEGIS_HOST") {
            if !host.is_empty() {
                let network = self.spec.network.get_or_insert_with(|| NetworkConfig {
                    bind_address: default_bind_address(),
                    port: default_api_port(),
                    grpc_port: default_grpc_port(),
                    orchestrator_endpoint: None,
                    heartbeat_interval_seconds: default_heartbeat(),
                    tls: None,
                    allow_insecure_bind: false,
                });
                if network.bind_address == default_bind_address() {
                    network.bind_address = host;
                }
            }
        }

        // AEGIS_NETWORK_ALLOW_INSECURE_BIND → spec.network.allow_insecure_bind
        // (only if still at the serde default of `false`). Mirrors the
        // operator-acknowledged opt-out documented on the YAML field. Used by
        // dev-stack compose harnesses where the orchestrator binds 0.0.0.0
        // inside a trusted compose network with no in-pod TLS.
        if let Ok(raw) = std::env::var("AEGIS_NETWORK_ALLOW_INSECURE_BIND") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let parsed = matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                );
                if parsed {
                    let network = self.spec.network.get_or_insert_with(|| NetworkConfig {
                        bind_address: default_bind_address(),
                        port: default_api_port(),
                        grpc_port: default_grpc_port(),
                        orchestrator_endpoint: None,
                        heartbeat_interval_seconds: default_heartbeat(),
                        tls: None,
                        allow_insecure_bind: false,
                    });
                    if !network.allow_insecure_bind {
                        network.allow_insecure_bind = true;
                    }
                }
            }
        }

        // AEGIS_OTLP_ENDPOINT
        if let Ok(endpoint) = std::env::var("AEGIS_OTLP_ENDPOINT") {
            if !endpoint.is_empty() {
                let obs = self.spec.observability.get_or_insert(ObservabilityConfig {
                    logging: None,
                    metrics: None,
                });
                let logging = obs.logging.get_or_insert_with(LoggingConfig::default);
                logging.otlp_endpoint = Some(SensitiveUrl::new(endpoint));
            }
        }

        // AEGIS_OTLP_PROTOCOL
        if let Ok(protocol) = std::env::var("AEGIS_OTLP_PROTOCOL") {
            if !protocol.is_empty() {
                let obs = self.spec.observability.get_or_insert(ObservabilityConfig {
                    logging: None,
                    metrics: None,
                });
                let logging = obs.logging.get_or_insert_with(LoggingConfig::default);
                logging.otlp_protocol = match protocol.to_lowercase().as_str() {
                    "http" => OtlpProtocol::Http,
                    _ => OtlpProtocol::Grpc,
                };
            }
        }

        // AEGIS_OTLP_HEADERS (format: key=value,key=value)
        if let Ok(headers) = std::env::var("AEGIS_OTLP_HEADERS") {
            if !headers.is_empty() {
                let obs = self.spec.observability.get_or_insert(ObservabilityConfig {
                    logging: None,
                    metrics: None,
                });
                let logging = obs.logging.get_or_insert_with(LoggingConfig::default);
                for pair in headers.split(',') {
                    if let Some((k, v)) = pair.split_once('=') {
                        logging
                            .otlp_headers
                            .insert(k.trim().to_string(), SensitiveString::new(v.trim()));
                    }
                }
            }
        }

        // AEGIS_OTLP_LOG_LEVEL
        if let Ok(min_level) = std::env::var("AEGIS_OTLP_LOG_LEVEL") {
            if !min_level.is_empty() {
                let obs = self.spec.observability.get_or_insert(ObservabilityConfig {
                    logging: None,
                    metrics: None,
                });
                let logging = obs.logging.get_or_insert_with(LoggingConfig::default);
                logging.min_level = min_level;
            }
        }

        // AEGIS_OTLP_SERVICE_NAME
        if let Ok(service_name) = std::env::var("AEGIS_OTLP_SERVICE_NAME") {
            if !service_name.is_empty() {
                let obs = self.spec.observability.get_or_insert(ObservabilityConfig {
                    logging: None,
                    metrics: None,
                });
                let logging = obs.logging.get_or_insert_with(LoggingConfig::default);
                logging.service_name = Some(service_name);
            }
        }

        // CONTAINER_HOST (Podman) / DOCKER_HOST (Docker) → container_socket_path.
        // Both use URI format "unix:///path/to/sock"; strip the "unix://" prefix.
        // Precedence: explicit YAML > CONTAINER_HOST > DOCKER_HOST > auto-detect.
        if self.spec.runtime.container_socket_path.is_none() {
            let host_uri = std::env::var("CONTAINER_HOST")
                .or_else(|_| std::env::var("DOCKER_HOST"))
                .ok();
            if let Some(uri) = host_uri {
                let path = uri.strip_prefix("unix://").unwrap_or(&uri);
                if !path.is_empty() {
                    self.spec.runtime.container_socket_path = Some(path.to_string());
                }
            }
        }
    }

    /// Whether an orchestrator starts with this configuration. An edge daemon
    /// and a relay coordinator start on paths of their own.
    fn is_an_orchestrators(&self) -> bool {
        !matches!(
            self.spec.cluster.as_ref().map(|cluster| cluster.role),
            Some(NodeRole::Edge | NodeRole::RelayCoordinator)
        )
    }

    /// The sections this configuration lacks and the orchestrator ends its
    /// start without. None for an edge daemon or a relay coordinator.
    ///
    /// Apart from [`Self::validate`], which every kind of node and each
    /// stored layer is held to: a layer in the database may bring a section
    /// that the file lacks.
    pub fn missing_at_start(&self) -> Vec<&'static str> {
        if !self.is_an_orchestrators() {
            return Vec::new();
        }
        [
            ("spec.platform", self.spec.platform.is_none()),
            ("spec.storage", self.spec.storage.is_none()),
            ("spec.database", self.spec.database.is_none()),
        ]
        .into_iter()
        .filter_map(|(section, missing)| missing.then_some(section))
        .collect()
    }

    /// Whether this is an orchestrator's configuration with no
    /// `spec.network_layer`: it starts, and refuses every agent and every
    /// container step.
    pub fn lacks_network_layer(&self) -> bool {
        self.is_an_orchestrators() && self.spec.network_layer.is_none()
    }

    /// Refuse a configuration the orchestrator ends its start without a
    /// section of, naming every missing one.
    pub fn check_sections(&self) -> anyhow::Result<()> {
        let missing = self.missing_at_start();
        if missing.is_empty() {
            return Ok(());
        }
        let network_layer = if self.lacks_network_layer() {
            ". spec.network_layer is missing too: without it every agent and every container step is refused"
        } else {
            ""
        };
        anyhow::bail!(
            "the orchestrator does not start without these missing sections: {}{network_layer}",
            missing.join(", ")
        )
    }

    /// Validate configuration
    pub fn validate(&self) -> anyhow::Result<()> {
        // Validate apiVersion
        if self.api_version != "100monkeys.ai/v1" {
            anyhow::bail!(
                "Invalid apiVersion: '{}'. Must be '100monkeys.ai/v1'",
                self.api_version
            );
        }

        // Validate kind
        if self.kind != "NodeConfig" {
            anyhow::bail!("Invalid kind: '{}'. Must be 'NodeConfig'", self.kind);
        }

        // Validate metadata.name
        if self.metadata.name.is_empty() {
            anyhow::bail!("metadata.name cannot be empty");
        }

        if let Some(resources) = &self.spec.node.resources {
            if resources.cpu_cores.is_some() != resources.memory_gb.is_some() {
                anyhow::bail!(
                    "spec.node.resources names only one of cpu_cores and memory_gb. Name both, as what this node lends to workflow steps, or neither: the node then reads its machine when it starts"
                );
            }
        }

        if let Some(network_layer) = &self.spec.network_layer {
            network_layer.validate()?;
        }

        if let Some(harness) = &self.spec.harness {
            harness.validate()?;
        }

        crate::domain::step_image::StepImages::new(self.spec.step_images.as_ref())
            .map_err(anyhow::Error::msg)?;

        crate::domain::carbon_pipelines::CarbonPipelines::new(self.spec.carbon_pipelines.as_ref())
            .map_err(anyhow::Error::msg)?;

        // Validate node ID is not empty
        if self.spec.node.id.is_empty() {
            anyhow::bail!("spec.node.id cannot be empty");
        }

        self.spec.goals.validate()?;
        self.spec.http_connections.validate()?;
        self.spec.event_bus.validate()?;
        self.spec.request_bodies.validate()?;

        // AEGIS ADR-164 W1: the API origin a trusted issuer's audience names.
        if let Some(origin) = &self.spec.workload_identity.api_origin {
            if !origin.starts_with("env:") {
                crate::domain::workload_identity::validate_api_origin(origin)
                    .map_err(|e| anyhow::anyhow!("spec.workload_identity.api_origin: {e}"))?;
            }
        }
        // AEGIS ADR-164 W10: the edge proxies whose forwarded address is
        // believed.
        crate::domain::client_address::parse_trusted_proxies(
            &self.spec.workload_identity.trusted_proxies,
        )
        .map_err(|e| anyhow::anyhow!("spec.workload_identity.{e}"))?;

        self.spec.app_connections.validate()?;

        // Validate OAuth providers (AEGIS ADR-125 D2)
        let mut seen_oauth_providers = std::collections::HashSet::new();
        for entry in &self.spec.oauth_providers {
            entry.validate()?;
            if !seen_oauth_providers.insert(entry.provider.trim()) {
                anyhow::bail!(
                    "spec.oauth_providers: provider {} is configured twice",
                    entry.provider.trim()
                );
            }
        }

        // Validate LLM providers
        for provider in &self.spec.llm_providers {
            if provider.name.is_empty() {
                anyhow::bail!("LLM provider name cannot be empty");
            }

            if provider.endpoint.expose().is_empty() {
                anyhow::bail!(
                    "LLM provider endpoint cannot be empty for: {}",
                    provider.name
                );
            }

            if let Some(name) = provider
                .headers
                .iter()
                .flatten()
                .map(|(name, _)| name)
                .find(|name| name.eq_ignore_ascii_case("authorization"))
            {
                anyhow::bail!(
                    "LLM provider '{}' configures a header named '{}': the provider's key is set by api_key, never as a header",
                    provider.name,
                    name
                );
            }

            if provider.models.is_empty() {
                anyhow::bail!(
                    "LLM provider must have at least one model: {}",
                    provider.name
                );
            }

            for model in &provider.models {
                if model.alias.is_empty() {
                    anyhow::bail!("Model alias cannot be empty in provider: {}", provider.name);
                }

                if model.model.is_empty() {
                    anyhow::bail!(
                        "Model identifier cannot be empty for alias: {}",
                        model.alias
                    );
                }

                match (model.generates_images(), model.attempt_timeout_secs) {
                    (true, Some(_)) => anyhow::bail!(
                        "model alias '{}': attempt_timeout_secs is not read on an image_generation entry; \
                         the image adapter bounds each request itself, so remove the key",
                        model.alias
                    ),
                    (true, None) => {}
                    (false, None) => anyhow::bail!(
                        "model alias '{}': attempt_timeout_secs is required, a positive number of seconds \
                         bounding one attempt of a call on this alias (set it from the model's slowest \
                         answer at its max_output_tokens)",
                        model.alias
                    ),
                    (false, Some(0)) => anyhow::bail!(
                        "model alias '{}': attempt_timeout_secs must be a positive number of seconds, got 0",
                        model.alias
                    ),
                    (false, Some(_)) => {}
                }
            }
        }

        // A model entry's fallback_alias names another alias an enabled
        // provider maps, never the entry's own alias, and never an alias that
        // itself names a fallback: the registry's fallback is one level.
        let enabled_models = || {
            self.spec
                .llm_providers
                .iter()
                .filter(|p| p.enabled)
                .flat_map(|p| p.models.iter())
        };
        let mapped: std::collections::HashSet<&str> =
            enabled_models().map(|m| m.alias.as_str()).collect();
        let naming_a_fallback: std::collections::HashSet<&str> = enabled_models()
            .filter(|m| m.fallback_alias.is_some())
            .map(|m| m.alias.as_str())
            .collect();
        for model in enabled_models() {
            let Some(fallback) = model.fallback_alias.as_deref() else {
                continue;
            };
            if fallback == model.alias {
                anyhow::bail!(
                    "model alias '{}' names itself as its fallback_alias",
                    model.alias
                );
            }
            if !mapped.contains(fallback) {
                anyhow::bail!(
                    "model alias '{}' names fallback_alias '{fallback}', which is not mapped by any enabled provider",
                    model.alias
                );
            }
            if naming_a_fallback.contains(fallback) {
                anyhow::bail!(
                    "model alias '{}' names fallback_alias '{fallback}', which itself names a fallback_alias: a fallback is one level only",
                    model.alias
                );
            }
        }

        // Validate default/fallback providers exist
        if let Some(default_provider) = &self.spec.llm_selection.default_provider {
            if !self
                .spec
                .llm_providers
                .iter()
                .any(|p| &p.name == default_provider)
            {
                anyhow::bail!("Default provider '{default_provider}' not found in llm_providers");
            }
        }

        if let Some(fallback_provider) = &self.spec.llm_selection.fallback_provider {
            if !self
                .spec
                .llm_providers
                .iter()
                .any(|p| &p.name == fallback_provider)
            {
                anyhow::bail!("Fallback provider '{fallback_provider}' not found in llm_providers");
            }
        }

        if let Some(cluster) = &self.spec.cluster {
            cluster.validate_roles()?;
        }

        // Security audit 002 §4.27: refuse to start when a non-loopback HTTP
        // bind has no TLS configured. Loopback (127.0.0.1, ::1, localhost)
        // remains permissive for local development. Operators terminating TLS
        // upstream of this pod (Caddy ingress in the trusted pod-network)
        // can opt out via `spec.network.allow_insecure_bind: true`; doing so
        // emits a startup WARN every boot for audit-trail visibility.
        if let Some(network) = &self.spec.network {
            if !is_loopback_bind(&network.bind_address) && network.tls.is_none() {
                if network.allow_insecure_bind {
                    warn!(
                        bind_address = %network.bind_address,
                        "spec.network.allow_insecure_bind is set: this pod is bound to a \
                         non-loopback interface ('{}') without TLS. Operator-acknowledged for \
                         trusted-network deployments where TLS is terminated upstream (e.g. \
                         Caddy ingress). DO NOT set this on a publicly-exposed host.",
                        network.bind_address
                    );
                } else {
                    anyhow::bail!(
                        "spec.network.bind_address '{}' is non-loopback but spec.network.tls is not configured. \
                         Bind to '127.0.0.1' for local development, configure TLS to expose externally, \
                         or set spec.network.allow_insecure_bind: true to acknowledge that TLS is \
                         terminated upstream of this pod.",
                        network.bind_address
                    );
                }
            }
        }

        // Security audit 002 §4.9: when clustering is enabled and the bind
        // address is non-loopback, mTLS (server cert + client CA bundle) is
        // mandatory before the controller will accept inter-node RPCs.
        if let (Some(cluster), Some(network)) = (&self.spec.cluster, &self.spec.network) {
            if cluster.enabled && !is_loopback_bind(&network.bind_address) {
                let tls_ok = cluster
                    .tls
                    .as_ref()
                    .map(|t| t.enabled && !t.ca_cert.is_empty())
                    .unwrap_or(false);
                if !tls_ok {
                    anyhow::bail!(
                        "Cluster mode is enabled with a non-loopback bind ('{}'), \
                         but spec.cluster.tls.ca_cert is not configured. mTLS with a \
                         client-CA bundle is required before the cluster gRPC server \
                         will accept connections.",
                        network.bind_address
                    );
                }
            }
        }

        if let Some(seal) = &self.spec.seal {
            seal.validate()?;
        }

        if self.is_production() {
            if self.spec.database.is_none() {
                anyhow::bail!("Production nodes must configure spec.database");
            }

            if self.spec.iam.is_none() {
                anyhow::bail!("Production nodes must configure spec.iam");
            }

            if self
                .spec
                .network
                .as_ref()
                .and_then(|network| network.tls.as_ref())
                .is_none()
            {
                anyhow::bail!("Production nodes must enable spec.network.tls");
            }
        }

        Ok(())
    }
}

/// Resolve a configuration value that may use the `env:VAR_NAME` pattern.
///
/// The `env:` prefix is the canonical way to inject secrets and deployment-specific
/// values into YAML configuration without hardcoding them. See
/// NODE_CONFIGURATION_SPEC_V1.md §Credential Resolution Patterns.
///
/// # Resolution patterns
///
/// | Pattern | Example | Behaviour |
/// |---------|---------|----------|
/// | `env:VAR` | `env:OPENAI_API_KEY` | Read `$OPENAI_API_KEY` from process env |
/// | literal | `sk-abcdef...` | Return as-is |
///
/// Phase 2 will add `secret:namespace/mount/path` for secret-backend references.
pub fn resolve_env_value(raw: &str) -> anyhow::Result<String> {
    if let Some(var_name) = raw.strip_prefix("env:") {
        std::env::var(var_name).map_err(|_| {
            anyhow::anyhow!(
                "Environment variable '{var_name}' not set (referenced via 'env:{var_name}' in config)",
            )
        })
    } else {
        Ok(raw.to_string())
    }
}

/// Resolve an optional configuration value that may use the `env:VAR_NAME` pattern.
///
/// Returns `None` if the input is `None` or if the env var is not set.
pub fn resolve_env_value_optional(raw: &Option<String>) -> Option<String> {
    raw.as_ref().and_then(|v| resolve_env_value(v).ok())
}

/// Recursively merge two JSON values. When both are objects the overlay's keys
/// take precedence; nested objects are merged recursively. For all other types
/// (arrays, scalars) the overlay value replaces the base.
fn deep_merge_json(base: serde_json::Value, overlay: serde_json::Value) -> serde_json::Value {
    match (base, overlay) {
        (serde_json::Value::Object(mut base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, overlay_val) in overlay_map {
                let merged = if let Some(base_val) = base_map.remove(&key) {
                    deep_merge_json(base_val, overlay_val)
                } else {
                    overlay_val
                };
                base_map.insert(key, merged);
            }
            serde_json::Value::Object(base_map)
        }
        // Overlay wins for non-object types
        (_base, overlay) => overlay,
    }
}

fn default_bootstrap_script() -> String {
    "assets/bootstrap.py".to_string()
}

fn default_isolation_mode() -> String {
    "inherit".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// zaru ITEM-1781: how many files of a tree are copied at once is a
    /// setting with a default, and none at once is refused.
    #[test]
    fn how_many_tree_files_are_copied_at_once_is_a_setting() {
        let unset: TreesConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(unset.files_at_once, None);
        let set: TreesConfig = serde_yaml::from_str("files_at_once: 12").unwrap();
        assert_eq!(set.files_at_once.map(|files| files.get()), Some(12));
        assert!(serde_yaml::from_str::<TreesConfig>("files_at_once: 0").is_err());
    }

    /// Every limit a security context's capability can hold is read from
    /// the file, none dropped (zaru ITEM-2125).
    #[test]
    fn every_limit_of_a_capability_is_read_from_the_file() {
        let written: serde_json::Value = serde_json::json!({
            "tool_pattern": "cmd.run",
            "command_allowlist": ["cargo"],
            "subcommand_allowlist": { "cargo": ["build", "test"] },
            "rate_limit": { "calls": 30, "per_seconds": 60 },
            "max_response_size": 4096,
            "env_var_denylist": ["ACME_TOKEN"],
            "max_concurrent": 2
        });
        let read: CapabilityDefinition =
            serde_json::from_value(written.clone()).expect("the capability reads");
        assert_eq!(serde_json::to_value(&read).unwrap(), written);
    }

    /// The context the daemons evaluate against holds each limit of the
    /// file, and a subcommand outside its list is refused (zaru ITEM-2125).
    #[test]
    fn the_limits_of_the_file_reach_the_security_context() {
        let definition: SecurityContextDefinition = serde_json::from_value(serde_json::json!({
            "name": "a",
            "deny_list": ["fs.delete"],
            "capabilities": [{
                "tool_pattern": "cmd.run",
                "subcommand_allowlist": { "cargo": ["build"] },
                "rate_limit": { "calls": 30, "per_seconds": 60 },
                "max_response_size": 4096,
                "max_concurrent": 2,
                "env_var_denylist": ["ACME_TOKEN"]
            }]
        }))
        .expect("the context reads");
        let context = definition.to_security_context();
        assert_eq!(context.deny_list, vec!["fs.delete".to_string()]);
        let cap = &context.capabilities[0];
        let limit = cap.rate_limit.as_ref().expect("the rate limit is carried");
        assert_eq!((limit.calls, limit.per_seconds), (30, 60));
        assert_eq!(cap.max_response_size, Some(4096));
        assert_eq!(cap.max_concurrent, Some(2));
        assert_eq!(cap.env_var_denylist, Some(vec!["ACME_TOKEN".to_string()]));
        let run = |subcommand: &str| {
            cap.allows(
                "cmd.run",
                &serde_json::json!({ "command": "cargo", "args": [subcommand] }),
            )
        };
        assert!(run("build").is_ok());
        assert!(run("publish").is_err());
        assert_eq!(
            definition.limits_not_enforced(),
            vec!["cmd.run: rate_limit", "cmd.run: max_response_size"]
        );
    }

    /// `subcommand_allowlist` was documented as a list; the refusal says
    /// what to write instead (zaru ITEM-2125).
    #[test]
    fn a_list_of_subcommands_is_refused_with_the_form_to_write() {
        let refused = serde_yaml::from_str::<SecurityContextDefinition>(
            "name: a\ncapabilities:\n  - tool_pattern: cmd.run\n    subcommand_allowlist: [install, run]\n",
        )
        .expect_err("a list names no command")
        .to_string();
        assert!(
            refused.contains("subcommand_allowlist: { npm: [install, run] }"),
            "{refused}"
        );
    }

    /// An edge closes the context it cannot read, a readable one of the same
    /// name with it, and keeps the others (zaru ITEM-2125).
    #[test]
    fn an_edge_closes_only_the_context_it_cannot_read() {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.security_contexts = Some(Vec::new());
        let mut file = serde_yaml::to_value(&manifest).unwrap();
        file["spec"]["security_contexts"] = serde_yaml::from_str(
            "- name: npm-only\n  capabilities:\n    - tool_pattern: cmd.run\n      subcommand_allowlist: [install, run]\n- name: readable\n  deny_list: [fs.delete]\n- name: npm-only\n",
        )
        .unwrap();
        let yaml = serde_yaml::to_string(&file).unwrap();
        assert!(
            NodeConfigManifest::from_yaml_str(&yaml).is_err(),
            "the main daemon does not start on such a file of its own"
        );

        let (config, closed) =
            NodeConfigManifest::from_yaml_closing_unread_contexts(&yaml).expect("the edge starts");
        assert_eq!(context_names(&config), vec!["readable"]);
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(closed[0].name, "npm-only");
        assert!(
            closed[0]
                .reason
                .contains("subcommand_allowlist: { npm: [install, run] }"),
            "{closed:?}"
        );
        assert!(!closed[0].reason.contains(" at line "), "{closed:?}");
    }

    /// What is no security context still stops an edge (zaru ITEM-2125).
    #[test]
    fn an_edge_does_not_start_on_a_file_unreadable_elsewhere() {
        let mut file = serde_yaml::to_value(NodeConfigManifest::default()).unwrap();
        file["spec"]["node"] = serde_yaml::Value::Bool(true);
        let yaml = serde_yaml::to_string(&file).unwrap();
        assert!(NodeConfigManifest::from_yaml_closing_unread_contexts(&yaml).is_err());
    }

    fn context_names(manifest: &NodeConfigManifest) -> Vec<&str> {
        manifest
            .spec
            .security_contexts
            .iter()
            .flatten()
            .map(|context| context.name.as_str())
            .collect()
    }

    /// A stored context that cannot be read is closed with the layer and the
    /// reason, a readable one of the same name with it; the others and the
    /// layer's other settings take effect (zaru ITEM-2125).
    #[test]
    fn a_stored_context_that_cannot_be_read_closes_only_itself() {
        let mut manifest = NodeConfigManifest::default();
        let mut closed = Vec::new();
        let left_out = manifest.apply_stored_layer(
            "the layer `global`",
            &serde_json::json!({
                "deploy_builtins": true,
                "security_contexts": [
                    { "name": "good" },
                    { "name": "npm-only", "denylist": ["cmd.run"] },
                    { "name": "npm-only" }
                ]
            }),
            &mut closed,
        );
        assert_eq!(left_out, Vec::<String>::new());
        assert!(manifest.spec.deploy_builtins);
        assert_eq!(context_names(&manifest), vec!["good"]);
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(closed[0].name, "npm-only");
        let refused = closed[0].to_string();
        for part in ["npm-only", "the layer `global`", "denylist"] {
            assert!(refused.contains(part), "{part}: {refused}");
        }
    }

    /// A layer's list of contexts replaces the one under it, closed contexts
    /// included; what is no list closes those under it.
    #[test]
    fn a_later_layer_decides_which_contexts_are_closed() {
        let mut manifest = NodeConfigManifest::default();
        let mut closed = Vec::new();
        let unread = serde_json::json!({ "security_contexts": [{ "name": "a", "x": 1 }] });
        manifest.apply_stored_layer("global", &unread, &mut closed);
        assert_eq!(closed.len(), 1, "{closed:?}");

        let read = serde_json::json!({ "security_contexts": [{ "name": "a" }] });
        manifest.apply_stored_layer("node", &read, &mut closed);
        assert_eq!(closed, Vec::new());
        assert_eq!(context_names(&manifest), vec!["a"]);

        let no_list = serde_json::json!({ "security_contexts": "none" });
        manifest.apply_stored_layer("node", &no_list, &mut closed);
        assert_eq!(context_names(&manifest), Vec::<&str>::new());
        assert_eq!(closed.len(), 1, "{closed:?}");
        assert_eq!(closed[0].name, "a");
    }

    /// A stored setting that cannot be read, does not validate or takes a
    /// needed field away is left out by itself, and named.
    #[test]
    fn a_stored_setting_that_cannot_be_read_is_left_out_alone() {
        let mut manifest = NodeConfigManifest::default();
        let capacity = manifest.spec.event_bus.capacity;
        let left_out = manifest.apply_stored_layer(
            "the layer",
            &serde_json::json!({
                "deploy_builtins": true,
                "event_bus": { "capacity": 1 },
                "runtime": "docker",
                "storage": null
            }),
            &mut Vec::new(),
        );
        assert!(manifest.spec.deploy_builtins);
        assert_eq!(manifest.spec.event_bus.capacity, capacity);
        assert_eq!(left_out.len(), 3, "{left_out:?}");
        for key in ["event_bus: ", "runtime: ", "storage: "] {
            assert!(
                left_out.iter().any(|reason| reason.starts_with(key)),
                "{key}: {left_out:?}"
            );
        }
    }

    /// A key no security context or capability has is refused: ignored, a
    /// misspelt limit would leave the tool without one (zaru ITEM-2125).
    #[test]
    fn an_unknown_key_in_a_security_context_is_refused() {
        let context = |yaml: &str| serde_yaml::from_str::<SecurityContextDefinition>(yaml);
        context("name: a\ncapabilities:\n  - tool_pattern: cmd.run\n    command_allowlist: [ls]\n")
            .expect("the known keys read");
        let refused = context(
            "name: a\ncapabilities:\n  - tool_pattern: cmd.run\n    comand_allowlist: [ls]\n",
        )
        .expect_err("an unknown key of a capability")
        .to_string();
        assert!(refused.contains("comand_allowlist"), "{refused}");
        let refused = context("name: a\ndenylist: [cmd.run]\n")
            .expect_err("an unknown key of a context")
            .to_string();
        assert!(refused.contains("denylist"), "{refused}");
    }

    /// The alert receiver is used only with an address and the id of a
    /// workspace; unset or blank, nothing is said about it.
    #[test]
    fn an_alert_receiver_needs_an_address_and_a_workspace_id() {
        const TEAM: &str = "t-3f0c5a52-6f0a-4c7e-9a51-0b8f6f1f7a10";
        let resolved = |address: &str, workspace: &str| {
            AlertReceiverConfig {
                address: address.into(),
                workspace: workspace.into(),
            }
            .resolved()
        };
        let (workspace, address) = resolved(" ops@example.com ", TEAM).unwrap().unwrap();
        assert_eq!(
            (workspace.as_str(), address.as_str()),
            (TEAM, "ops@example.com")
        );
        for (address, workspace) in [
            ("", ""),
            ("env:AEGIS_TEST_UNSET_A", "env:AEGIS_TEST_UNSET_B"),
            ("", TEAM),
        ] {
            assert_eq!(resolved(address, workspace), Ok(None), "{address:?}");
        }
        for (address, workspace) in [
            ("ops@example.com", ""),
            ("ops@example.com", "t-acme"),
            ("ops@example.com", "acme"),
            // No team has an id without its hyphens.
            ("ops@example.com", "t-3f0c5a526f0a4c7e9a510b8f6f1f7a10"),
            ("ops example.com", TEAM),
            ("@example.com", TEAM),
            ("ops@example.com, b@example.com", TEAM),
        ] {
            let refused = resolved(address, workspace).unwrap_err();
            assert!(!refused.contains("example.com"), "{refused}");
        }
        let platform: PlatformConfig = serde_yaml::from_str(
            "ca_key: { source: transit }\nfirst_certificates: { source: token_review }",
        )
        .unwrap();
        assert_eq!(platform.alert_receiver, None);
    }

    /// The deploy stops a node with 30 s to end in, then kills it.
    #[test]
    fn a_stop_by_the_defaults_ends_before_the_deploy_kills_it() {
        let drain = std::time::Duration::from_secs(default_drain_timeout_secs());
        let whole = drain + END_LEFT_WITHIN + STORE_WITHIN + HAND_OVER_WITHIN;
        assert!(whole <= std::time::Duration::from_secs(28), "{whole:?}");
    }

    #[test]
    fn test_default_manifest() {
        let manifest = NodeConfigManifest::default();
        assert_eq!(manifest.api_version, "100monkeys.ai/v1");
        assert_eq!(manifest.kind, "NodeConfig");
        assert!(!manifest.metadata.name.is_empty());
        assert_eq!(manifest.spec.node.node_type, NodeType::Edge);
        assert!(manifest.spec.llm_providers.is_empty());
    }

    #[test]
    fn test_yaml_roundtrip() {
        let manifest = NodeConfigManifest {
            api_version: "100monkeys.ai/v1".to_string(),
            kind: "NodeConfig".to_string(),
            metadata: ManifestMetadata {
                name: "test-node".to_string(),
                version: Some("1.0.0".to_string()),
                labels: Some(HashMap::from([(
                    "environment".to_string(),
                    "test".to_string(),
                )])),
            },
            spec: NodeConfigSpec {
                node: NodeIdentity {
                    id: "550e8400-e29b-41d4-a716-446655440000".to_string(),
                    node_type: NodeType::Edge,
                    region: Some("us-east-1".to_string()),
                    tags: vec!["production".to_string()],
                    resources: Some(NodeResources {
                        cpu_cores: Some(4),
                        memory_gb: Some(16),
                        disk_gb: 100,
                        gpu_count: 0,
                        vram_gb: 0,
                        gpu: false,
                        disk_reserve_gb: Some(15),
                    }),
                },
                llm_providers: vec![LLMProviderConfig {
                    name: "ollama".to_string(),
                    provider_type: "ollama".to_string(),
                    endpoint: "http://localhost:11434".into(),
                    api_key: None,
                    headers: None,
                    enabled: true,
                    models: vec![ModelConfig {
                        alias: "default".to_string(),
                        model: "llama3.2:latest".to_string(),
                        capabilities: vec!["chat".to_string(), "reasoning".to_string()],
                        context_window: 8192,
                        cost_per_1k_tokens: 0.0,
                        max_output_tokens: None,
                        temperature: None,
                        fallback_alias: None,
                        attempt_timeout_secs: Some(190),
                    }],
                }],
                llm_selection: LLMSelection::default(),
                runtime: RuntimeConfig::default(),
                network: None,
                observability: None,
                storage: None, // Optional storage configuration (ADR-032)
                database: None,
                temporal: None,
                cortex: None,
                secrets: None,
                tool_capabilities: None,
                builtin_dispatchers: None,
                seal: None,
                cluster: None,
                platform: None,
                security_contexts: None,
                network_layer: None,
                event_bus: EventBusConfig::default(),
                request_bodies: RequestBodyLimits::default(),
                ci: None,
                harness: None,
                registry_credentials: vec![],
                iam: None,
                grpc_auth: None,
                seal_gateway: None,
                trees: None,
                image_builds: None,
                step_images: None,
                carbon_pipelines: None,
                image_tag: None,
                deploy_builtins: false,
                force_deploy_builtins: None,
                max_execution_list_limit: None,
                billing: None,
                zaru: None,
                oauth_providers: Vec::new(),
                goals: GoalsConfig::default(),
                http_connections: HttpConnectionLimits::default(),
                vault: VaultConfig::default(),
                workload_identity: WorkloadIdentityConfig::default(),
                app_connections: AppConnectionsConfig::default(),
            },
        };

        let yaml = serde_yaml::to_string(&manifest).unwrap();
        let parsed: NodeConfigManifest = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(parsed.api_version, "100monkeys.ai/v1");
        assert_eq!(parsed.kind, "NodeConfig");
        assert_eq!(parsed.metadata.name, "test-node");
        assert_eq!(parsed.spec.node.id, "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(parsed.spec.llm_providers.len(), 1);
        assert_eq!(parsed.spec.llm_providers[0].name, "ollama");
    }

    #[test]
    fn a_node_that_names_no_disk_reserve_keeps_none() {
        let sized = "cpu_cores: 4\nmemory_gb: 16\ndisk_gb: 100\n";
        let read = |yaml: &str| serde_yaml::from_str::<NodeResources>(yaml).unwrap();
        assert_eq!(read(sized).disk_reserve_gb, None);
        let named = read(&format!("{sized}disk_reserve_gb: 15\n"));
        assert_eq!(named.disk_reserve_gb, Some(15));
    }

    #[test]
    fn test_discover_config_home_dir() {
        // Regression test: discover_config() must find `aegis-config.yaml` (with
        // the `aegis-` prefix) in ~/.aegis/, matching what `aegis init` writes.
        // Before this fix the home-dir lookup used `config.yaml` (no prefix),
        // causing `aegis update` to silently fall back to empty defaults and then
        // fail with "spec.database not configured".
        use std::fs;

        let tmp = tempfile::tempdir().expect("tempdir");
        let aegis_dir = tmp.path().join(".aegis");
        fs::create_dir_all(&aegis_dir).expect("create .aegis dir");
        let config_file = aegis_dir.join("aegis-config.yaml");
        fs::write(
            &config_file,
            "apiVersion: 100monkeys.ai/v1\nkind: NodeConfig\n",
        )
        .expect("write config");

        // Override HOME so discover_config() searches our temp dir.
        std::env::remove_var("AEGIS_CONFIG_PATH");
        let old_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path());

        let discovered = NodeConfigManifest::discover_config();

        // Restore HOME before any assertions that might panic.
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }

        assert_eq!(
            discovered.as_deref(),
            Some(config_file.as_path()),
            "discover_config() should find ~/.aegis/aegis-config.yaml (the file aegis init writes)",
        );
    }

    #[test]
    fn discovery_search_paths_name_aegis_config_yaml_in_probe_order() {
        let paths = NodeConfigManifest::discovery_search_paths();
        assert_eq!(
            paths.first().map(|path| path.as_path()),
            Some(Path::new("./aegis-config.yaml"))
        );
        for path in &paths {
            assert_eq!(
                path.file_name().and_then(|name| name.to_str()),
                Some("aegis-config.yaml"),
                "every discovery path must be the file aegis init writes: {path:?}"
            );
        }
        assert_eq!(
            NodeConfigManifest::discovery_search_path_labels().len(),
            paths.len(),
            "config show labels must cover every path discover_config probes"
        );
        #[cfg(unix)]
        assert_eq!(
            paths.last().map(|path| path.as_path()),
            Some(Path::new("/etc/aegis/aegis-config.yaml"))
        );
    }

    /// AEGIS ADR-152, Update `steps-by-size-2026-12-23`, P1 (zaru ITEM-2313).
    #[test]
    fn a_node_names_what_it_lends_to_steps_whole_or_leaves_it_to_its_machine() {
        let resources = |yaml: &str| serde_yaml::from_str::<NodeResources>(yaml).unwrap();
        for (yaml, lends, valid) in [
            ("{ cpu_cores: 7, memory_gb: 16 }", Some((7, 16)), true),
            ("{ cpu_cores: 0, memory_gb: 0 }", Some((0, 0)), true),
            ("{ gpu_count: 1, vram_gb: 24 }", None, true),
            ("{ cpu_cores: 7 }", None, false),
            ("{ memory_gb: 16 }", None, false),
        ] {
            let mut manifest = NodeConfigManifest::default();
            manifest.spec.node.resources = Some(resources(yaml));
            let named = manifest.spec.node.resources.as_ref().unwrap();
            assert_eq!(named.lends(), lends, "{yaml}");
            let checked = manifest.validate();
            assert_eq!(checked.is_ok(), valid, "{yaml}: {checked:?}");
        }
    }

    #[test]
    fn test_validation() {
        let mut manifest = NodeConfigManifest::default();

        // Valid default should pass
        assert!(manifest.validate().is_ok());

        // Invalid apiVersion should fail
        manifest.api_version = "wrong/v1".to_string();
        assert!(manifest.validate().is_err());
        manifest.api_version = "100monkeys.ai/v1".to_string();

        // Invalid kind should fail
        manifest.kind = "WrongKind".to_string();
        assert!(manifest.validate().is_err());
        manifest.kind = "NodeConfig".to_string();

        // Empty metadata.name should fail
        manifest.metadata.name = "".to_string();
        assert!(manifest.validate().is_err());
        manifest.metadata.name = "test-node".to_string();

        // Empty node ID should fail
        manifest.spec.node.id = "".to_string();
        assert!(manifest.validate().is_err());
        manifest.spec.node.id = "test-node-id".to_string();

        // Add invalid provider (no models)
        manifest.spec.llm_providers.push(LLMProviderConfig {
            name: "invalid".to_string(),
            provider_type: "openai".to_string(),
            endpoint: "https://api.openai.com".into(),
            api_key: None,
            headers: None,
            enabled: true,
            models: vec![],
        });
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn trusted_proxies_are_cidr_blocks_and_empty_by_default() {
        let mut manifest = NodeConfigManifest::default();
        assert!(manifest.spec.workload_identity.trusted_proxies.is_empty());
        manifest.spec.workload_identity.trusted_proxies = vec![
            "10.0.0.0/8".into(),
            "172.16.0.0/12".into(),
            "192.168.0.0/16".into(),
            "fd00::/8".into(),
        ];
        assert!(manifest.validate().is_ok());
        manifest.spec.workload_identity.trusted_proxies = vec!["10.0.0.0/33".into()];
        let err = manifest.validate().unwrap_err().to_string();
        assert!(err.contains("trusted_proxies"), "{err}");
        manifest.spec.workload_identity.trusted_proxies = vec!["edge-lb".into()];
        assert!(manifest.validate().is_err());
    }

    #[test]
    fn test_bootstrap_extracts_minimal_config() {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.node.id = "550e8400-e29b-41d4-a716-446655440000".to_string();
        manifest.spec.database = Some(DatabaseConfig {
            url: SensitiveUrl::new("postgresql://localhost/aegis"),
            max_connections: 5,
            connect_timeout_seconds: 10,
        });
        manifest.spec.cluster = Some(ClusterConfig {
            enabled: true,
            role: NodeRole::Worker,
            controller: Some(ClusterControllerConfig {
                endpoint: "https://controller:9090".into(),
                token: None,
            }),
            cluster_grpc_port: 9090,
            peers: vec![],
            node_keypair_path: PathBuf::from("/etc/aegis/keypair"),
            heartbeat_interval_secs: 30,
            token_refresh_margin_secs: 120,
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: None,
            edge: None,
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        });

        let bootstrap = manifest.bootstrap();
        assert_eq!(bootstrap.node_id, "550e8400-e29b-41d4-a716-446655440000");
        assert_eq!(bootstrap.role, NodeRole::Worker);
        assert!(bootstrap.database.is_some());
        assert_eq!(
            bootstrap
                .controller_endpoint
                .as_ref()
                .map(SensitiveUrl::expose),
            Some("https://controller:9090")
        );
        assert_eq!(
            bootstrap.node_keypair_path,
            PathBuf::from("/etc/aegis/keypair")
        );
    }

    #[test]
    fn test_bootstrap_defaults_without_cluster() {
        let manifest = NodeConfigManifest::default();
        let bootstrap = manifest.bootstrap();
        assert_eq!(bootstrap.role, NodeRole::Hybrid);
        assert!(bootstrap.controller_endpoint.is_none());
        assert!(bootstrap.database.is_none());
    }

    #[test]
    fn a_stored_layer_overrides_values() {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.node.id = "test-node-id".to_string();
        manifest.spec.runtime.bootstrap_script = "original.py".to_string();
        manifest.spec.runtime.orchestrator_url = "http://original:8088".into();

        let stored = serde_json::json!({
            "runtime": {
                "bootstrap_script": "overridden.py"
            }
        });
        let left_out = manifest.apply_stored_layer("the layer", &stored, &mut Vec::new());
        assert_eq!(left_out, Vec::<String>::new());
        assert_eq!(manifest.spec.runtime.bootstrap_script, "overridden.py");
        // Fields not in overlay are preserved
        assert_eq!(
            manifest.spec.runtime.orchestrator_url.expose(),
            "http://original:8088"
        );
    }

    #[test]
    fn a_stored_layer_preserves_unset_fields() {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.node.id = "test-id".to_string();
        let original_id = manifest.spec.node.id.clone();

        let stored = serde_json::json!({ "deploy_builtins": true });
        let left_out = manifest.apply_stored_layer("the layer", &stored, &mut Vec::new());
        assert_eq!(left_out, Vec::<String>::new());
        assert!(manifest.spec.deploy_builtins);
        assert_eq!(manifest.spec.node.id, original_id);
    }

    // ── ADR-117: NodeRole::Edge / RelayCoordinator + EdgeConfig validator ──

    #[test]
    fn node_role_edge_serde_kebab_case() {
        let yaml = serde_yaml::to_string(&NodeRole::Edge).unwrap();
        assert!(yaml.contains("edge"));
        let parsed: NodeRole = serde_yaml::from_str("edge\n").unwrap();
        assert_eq!(parsed, NodeRole::Edge);
    }

    #[test]
    fn node_role_relay_coordinator_serde_kebab_case() {
        let yaml = serde_yaml::to_string(&NodeRole::RelayCoordinator).unwrap();
        assert!(yaml.contains("relay-coordinator"));
        let parsed: NodeRole = serde_yaml::from_str("relay-coordinator\n").unwrap();
        assert_eq!(parsed, NodeRole::RelayCoordinator);
    }

    #[test]
    fn cluster_config_edge_role_requires_edge_block_and_controller() {
        let cfg = ClusterConfig {
            enabled: true,
            role: NodeRole::Edge,
            controller: None,
            cluster_grpc_port: default_cluster_grpc_port(),
            peers: vec![],
            node_keypair_path: default_keypair_path(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            token_refresh_margin_secs: default_token_refresh_margin(),
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: None,
            edge: None,
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        };
        assert!(cfg.validate_roles().is_err());
    }

    #[test]
    fn cluster_config_edge_role_accepts_complete_block() {
        let cfg = ClusterConfig {
            enabled: true,
            role: NodeRole::Edge,
            controller: Some(ClusterControllerConfig {
                endpoint: "relay.myzaru.com:443".into(),
                token: None,
            }),
            cluster_grpc_port: default_cluster_grpc_port(),
            peers: vec![],
            node_keypair_path: default_keypair_path(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            token_refresh_margin_secs: default_token_refresh_margin(),
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: None,
            edge: Some(EdgeConfig::default()),
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        };
        assert!(cfg.validate_roles().is_ok());
    }

    /// ADR-117, Update of 2026-12-23, item 1: a host runs containers only
    /// when its owner's own configuration says so.
    #[test]
    fn an_edge_runs_containers_only_when_its_own_configuration_says_so() {
        let silent: EdgeConfig = serde_yaml::from_str("tenant_id: u-1\n").unwrap();
        assert!(!silent.runner);
        assert!(!EdgeConfig::default().runner);
        assert!(!serde_yaml::to_string(&silent).unwrap().contains("runner"));
        let on: EdgeConfig = serde_yaml::from_str("runner: true\n").unwrap();
        assert!(on.runner);
    }

    #[test]
    fn cluster_config_relay_coordinator_requires_ingress() {
        let cfg = ClusterConfig {
            enabled: true,
            role: NodeRole::RelayCoordinator,
            controller: None,
            cluster_grpc_port: default_cluster_grpc_port(),
            peers: vec![],
            node_keypair_path: default_keypair_path(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            token_refresh_margin_secs: default_token_refresh_margin(),
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: None,
            edge: None,
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        };
        assert!(cfg.validate_roles().is_err());
    }

    /// Regression for relay-coordinator startup crash-loop:
    /// `cli/src/daemon/server.rs` previously hard-required `spec.storage` for
    /// every role and panicked ~1s after boot when the relay's config — which
    /// has no `spec.storage` block — was loaded. The fix dispatches the
    /// RelayCoordinator role to a self-contained boot path that skips storage
    /// init entirely (the relay brokers gRPC streams and has no FSAL/NFS use).
    /// This test pins the canonical relay config shape: cluster.role =
    /// relay-coordinator AND `spec.storage = None`. If a future change re-adds
    /// a hard storage requirement on this role, this test must be updated
    /// alongside the fix.
    #[test]
    fn relay_coordinator_config_has_no_storage_block() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-relay-coordinator-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-relay-coordinator-1"
    type: "orchestrator"
  cluster:
    enabled: true
    role: "relay-coordinator"
    cluster_grpc_port: 50056
    ingress:
      public_endpoint: "https://relay.myzaru.com"
"#;
        let manifest: NodeConfigManifest =
            serde_yaml::from_str(yaml).expect("relay-coordinator YAML must parse");
        assert!(
            manifest.spec.storage.is_none(),
            "relay-coordinator config must NOT carry a spec.storage block — \
             the relay has no FSAL/NFS use; requiring it caused a startup panic"
        );
        assert_eq!(
            manifest.spec.cluster.as_ref().map(|c| c.role),
            Some(NodeRole::RelayCoordinator),
            "role must round-trip as RelayCoordinator so the daemon dispatches to relay_server::run_relay_coordinator"
        );
    }

    /// Complementary positive test: storage remains required for execution-
    /// hosting roles. A Controller config with no `spec.storage` block parses
    /// fine (storage is `Option`) but the daemon's volume service init still
    /// errors when it tries to read `spec.storage`. We pin the latter at the
    /// shape level: parsing a Controller manifest without `spec.storage`
    /// produces `spec.storage == None`, which the daemon's non-relay path
    /// treats as a fatal misconfiguration (preserving the existing safety
    /// guarantee for Controller / Worker / Hybrid).
    #[test]
    fn controller_config_without_storage_block_parses_but_storage_is_none() {
        let yaml = r#"
apiVersion: 100monkeys.ai/v1
kind: NodeConfig
metadata:
  name: "aegis-controller-1"
  version: "1.0.0"
spec:
  node:
    id: "aegis-controller-1"
    type: "orchestrator"
  cluster:
    enabled: true
    role: "controller"
    cluster_grpc_port: 50056
    controller:
      endpoint: "controller.example.com:50056"
"#;
        let manifest: NodeConfigManifest =
            serde_yaml::from_str(yaml).expect("controller YAML must parse");
        assert!(manifest.spec.storage.is_none());
        assert_eq!(
            manifest.spec.cluster.as_ref().map(|c| c.role),
            Some(NodeRole::Controller),
        );
        // The daemon's non-relay path ungates `spec.storage` and returns an
        // error if it's absent; this preserves the Controller safety guarantee.
        // We assert the precondition (storage is None) so a future change that
        // accidentally defaults `storage` to `Some(...)` will fail this test
        // and force a deliberate decision.
    }

    // ── Security audit 002 §4.27 — default bind + TLS gate ────────────────────

    /// Audit 002 §4.27 regression: the default bind address must be the
    /// loopback (`127.0.0.1`). External exposure requires explicit operator
    /// opt-in.
    #[test]
    fn default_bind_address_is_loopback() {
        assert_eq!(default_bind_address(), "127.0.0.1");
        assert!(is_loopback_bind(&default_bind_address()));
        assert!(is_loopback_bind("127.0.0.1"));
        assert!(is_loopback_bind("::1"));
        assert!(is_loopback_bind("localhost"));
        assert!(!is_loopback_bind("0.0.0.0"));
        assert!(!is_loopback_bind("10.0.0.1"));
    }

    /// Audit 002 finding 4.37.18 — regression.
    ///
    /// The Prometheus metrics endpoint previously bound `0.0.0.0` with no
    /// way to override. The fix adds `MetricsConfig::bind_address` defaulting
    /// to `127.0.0.1`. Pin the default so a future refactor cannot silently
    /// re-expose the unauthenticated scrape endpoint.
    #[test]
    fn default_metrics_bind_address_is_loopback() {
        assert_eq!(default_metrics_bind_address(), "127.0.0.1");
        assert!(is_loopback_bind(&default_metrics_bind_address()));
    }

    /// Audit 002 finding 4.37.18 — regression.
    ///
    /// A `MetricsConfig` deserialized with no `bind_address` field MUST
    /// default to loopback. Operators who need network exposure must set
    /// the field explicitly.
    #[test]
    fn metrics_config_yaml_without_bind_address_defaults_to_loopback() {
        let yaml = r#"
enabled: true
port: 9091
path: "/metrics"
"#;
        let cfg: MetricsConfig = serde_yaml::from_str(yaml).expect("yaml parses");
        assert_eq!(cfg.bind_address, "127.0.0.1");
        assert!(is_loopback_bind(&cfg.bind_address));
    }

    /// ADR-058: metrics are served on 127.0.0.1:9091 unless the file says
    /// otherwise.
    #[test]
    fn metrics_are_served_on_loopback_port_9091_by_default() {
        let cfg: MetricsConfig = serde_yaml::from_str("{}").expect("yaml parses");
        assert!(cfg.enabled);
        assert_eq!(cfg.bind_address, "127.0.0.1");
        assert_eq!(cfg.port, 9091);
    }

    fn manifest_with_network(bind: &str, tls: Option<TlsConfig>) -> NodeConfigManifest {
        manifest_with_network_full(bind, tls, false)
    }

    fn manifest_with_network_full(
        bind: &str,
        tls: Option<TlsConfig>,
        allow_insecure_bind: bool,
    ) -> NodeConfigManifest {
        let mut manifest = NodeConfigManifest::default();
        // Required scalar; default leaves empty in test path.
        manifest.spec.node.id = "550e8400-e29b-41d4-a716-446655440000".to_string();
        manifest.spec.network = Some(NetworkConfig {
            orchestrator_endpoint: None,
            heartbeat_interval_seconds: default_heartbeat(),
            tls,
            bind_address: bind.to_string(),
            port: default_api_port(),
            grpc_port: default_grpc_port(),
            allow_insecure_bind,
        });
        // Minimal LLM provider so unrelated validate() checks pass.
        manifest.spec.llm_providers = vec![LLMProviderConfig {
            name: "ollama".to_string(),
            provider_type: "ollama".to_string(),
            endpoint: "http://localhost:11434".into(),
            api_key: None,
            headers: None,
            enabled: true,
            models: vec![ModelConfig {
                alias: "default".to_string(),
                model: "llama3.2:latest".to_string(),
                capabilities: vec!["chat".to_string()],
                context_window: 8192,
                cost_per_1k_tokens: 0.0,
                max_output_tokens: None,
                temperature: None,
                fallback_alias: None,
                attempt_timeout_secs: Some(190),
            }],
        }];
        manifest
    }

    /// Audit 002 §4.27 regression: a node with `bind_address = 0.0.0.0` and
    /// no `network.tls` configured must refuse to validate. Prior code
    /// silently accepted this in non-production environments, leaving bearer
    /// JWTs and webhook tokens to transit cleartext.
    #[test]
    fn validate_rejects_external_bind_without_tls() {
        let manifest = manifest_with_network("0.0.0.0", None);
        let err = manifest
            .validate()
            .expect_err("non-loopback bind without TLS must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("non-loopback") && msg.contains("terminated upstream"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn validate_accepts_loopback_bind_without_tls() {
        let manifest = manifest_with_network("127.0.0.1", None);
        manifest
            .validate()
            .expect("loopback bind must validate without TLS");
    }

    #[test]
    fn validate_accepts_external_bind_with_tls() {
        let tls = TlsConfig {
            cert_path: "/etc/aegis/cert.pem".into(),
            key_path: "/etc/aegis/key.pem".into(),
            ca_path: None,
        };
        let manifest = manifest_with_network("0.0.0.0", Some(tls));
        manifest
            .validate()
            .expect("external bind WITH TLS must validate");
    }

    /// Audit 002 §4.27 escape-hatch regression: when `allow_insecure_bind` is
    /// `true`, the validator must accept a non-loopback bind without TLS.
    /// This is the SaaS topology where Caddy (in the trusted pod-network)
    /// terminates TLS upstream of the pod. Default behaviour (flag absent or
    /// `false`) MUST continue to fail closed.
    #[test]
    fn validate_accepts_external_bind_without_tls_when_allow_insecure_bind() {
        let manifest = manifest_with_network_full("0.0.0.0", None, true);
        manifest
            .validate()
            .expect("non-loopback bind without TLS must validate when allow_insecure_bind is true");
    }

    /// Audit 002 §4.27 default-fail regression: explicit `allow_insecure_bind: false`
    /// must behave identically to the field being absent — fail closed when bind
    /// is non-loopback and TLS is unset.
    #[test]
    fn validate_rejects_external_bind_without_tls_when_allow_insecure_bind_false() {
        let manifest = manifest_with_network_full("0.0.0.0", None, false);
        let err = manifest
            .validate()
            .expect_err("explicit allow_insecure_bind=false must keep fail-closed default");
        let msg = format!("{err}");
        assert!(
            msg.contains("non-loopback") && msg.contains("terminated upstream"),
            "unexpected error: {msg}"
        );
    }

    /// Audit 002 §4.27 env-override regression: when
    /// `AEGIS_NETWORK_ALLOW_INSECURE_BIND=true` is set in the environment,
    /// `apply_env_overrides` MUST flip `spec.network.allow_insecure_bind`
    /// from its serde default of `false` to `true`. Mirrors the existing
    /// `AEGIS_HOST`/`AEGIS_PORT` env-var precedents and unblocks dev-stack
    /// compose harnesses that need a non-loopback bind without in-pod TLS.
    #[test]
    fn apply_env_overrides_sets_allow_insecure_bind_from_env() {
        // The env var is process-global; clear it before and after to keep
        // parallel tests deterministic. The other env-var-driven tests in
        // this module follow the same pattern.
        std::env::set_var("AEGIS_NETWORK_ALLOW_INSECURE_BIND", "true");
        let mut manifest = manifest_with_network_full("127.0.0.1", None, false);
        manifest.apply_env_overrides();
        std::env::remove_var("AEGIS_NETWORK_ALLOW_INSECURE_BIND");

        let net = manifest
            .spec
            .network
            .as_ref()
            .expect("network section present");
        assert!(
            net.allow_insecure_bind,
            "AEGIS_NETWORK_ALLOW_INSECURE_BIND=true must flip the serde default"
        );
    }

    /// ADR-057: each log export setting has a variable of its own, which wins
    /// over the file and changes nothing else.
    #[test]
    fn apply_env_overrides_sets_each_log_export_setting_from_its_variable() {
        let logging = |variable: &str, value: &str| {
            std::env::set_var(variable, value);
            let mut manifest = manifest_with_network("127.0.0.1", None);
            manifest.spec.observability = Some(ObservabilityConfig {
                logging: Some(LoggingConfig {
                    otlp_endpoint: Some(SensitiveUrl::new("http://from-the-file:4317")),
                    min_level: "error".to_string(),
                    service_name: Some("from-the-file".to_string()),
                    ..Default::default()
                }),
                metrics: None,
            });
            manifest.apply_env_overrides();
            std::env::remove_var(variable);
            let logging = manifest.spec.observability.and_then(|o| o.logging).unwrap();
            let headers: Vec<String> = logging
                .otlp_headers
                .iter()
                .map(|(name, value)| format!("{name}={}", value.expose()))
                .collect();
            (
                logging.otlp_endpoint.unwrap().expose().to_string(),
                logging.otlp_protocol,
                headers.join(","),
                logging.min_level,
                logging.service_name.unwrap(),
            )
        };
        let expected = |endpoint: &str, protocol, headers: &str, level: &str, service: &str| {
            (
                endpoint.to_string(),
                protocol,
                headers.to_string(),
                level.to_string(),
                service.to_string(),
            )
        };
        let (file, name) = ("http://from-the-file:4317", "from-the-file");

        assert_eq!(
            logging("AEGIS_OTLP_ENDPOINT", "http://collector:4318"),
            expected(
                "http://collector:4318",
                OtlpProtocol::Grpc,
                "",
                "error",
                name
            )
        );
        assert_eq!(
            logging("AEGIS_OTLP_PROTOCOL", "HTTP"),
            expected(file, OtlpProtocol::Http, "", "error", name)
        );
        assert_eq!(
            logging("AEGIS_OTLP_HEADERS", "x-key=one, x-team = two"),
            expected(
                file,
                OtlpProtocol::Grpc,
                "x-key=one,x-team=two",
                "error",
                name
            )
        );
        assert_eq!(
            logging("AEGIS_OTLP_LOG_LEVEL", "debug"),
            expected(file, OtlpProtocol::Grpc, "", "debug", name)
        );
        assert_eq!(
            logging("AEGIS_OTLP_SERVICE_NAME", "aegis-canary"),
            expected(file, OtlpProtocol::Grpc, "", "error", "aegis-canary")
        );
    }

    /// Audit 002 §4.27 default-deserialization regression: a YAML manifest
    /// that omits `allow_insecure_bind` MUST default to `false` so the
    /// fail-closed gate remains the default for any operator who has not
    /// explicitly opted out.
    #[test]
    fn network_config_yaml_without_allow_insecure_bind_defaults_to_false() {
        let yaml = r#"
heartbeat_interval_seconds: 30
bind_address: "0.0.0.0"
port: 8088
grpc_port: 50051
"#;
        let cfg: NetworkConfig = serde_yaml::from_str(yaml).expect("yaml parses");
        assert!(!cfg.allow_insecure_bind);
    }

    /// Audit 002 §4.9 regression: a non-loopback bind with cluster mode
    /// enabled but no client-CA bundle (`cluster.tls.ca_cert`) must refuse to
    /// validate. The cluster gRPC server cannot be allowed to accept
    /// inter-node RPCs without mTLS when reachable from the network.
    #[test]
    fn validate_rejects_cluster_external_bind_without_mtls() {
        let mut manifest = manifest_with_network(
            "0.0.0.0",
            Some(TlsConfig {
                cert_path: "/etc/aegis/cert.pem".into(),
                key_path: "/etc/aegis/key.pem".into(),
                ca_path: None,
            }),
        );
        manifest.spec.cluster = Some(ClusterConfig {
            enabled: true,
            role: NodeRole::Hybrid,
            controller: None,
            cluster_grpc_port: default_cluster_grpc_port(),
            peers: vec![],
            node_keypair_path: default_keypair_path(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            token_refresh_margin_secs: default_token_refresh_margin(),
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: None, // ← no mTLS bundle
            edge: None,
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        });
        let err = manifest
            .validate()
            .expect_err("clustered non-loopback bind without mTLS must fail");
        let msg = format!("{err}");
        assert!(
            msg.contains("mTLS") && msg.contains("ca_cert"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn validate_accepts_cluster_external_bind_with_mtls() {
        let mut manifest = manifest_with_network(
            "0.0.0.0",
            Some(TlsConfig {
                cert_path: "/etc/aegis/cert.pem".into(),
                key_path: "/etc/aegis/key.pem".into(),
                ca_path: None,
            }),
        );
        manifest.spec.cluster = Some(ClusterConfig {
            enabled: true,
            role: NodeRole::Hybrid,
            controller: None,
            cluster_grpc_port: default_cluster_grpc_port(),
            peers: vec![],
            node_keypair_path: default_keypair_path(),
            heartbeat_interval_secs: default_heartbeat_interval(),
            token_refresh_margin_secs: default_token_refresh_margin(),
            stale_threshold_secs: None,
            sweep_interval_secs: None,
            tls: Some(ClusterTlsConfig {
                enabled: true,
                cert_path: "/etc/aegis/node.pem".into(),
                key_path: "/etc/aegis/node.key".into(),
                ca_cert: "/etc/aegis/cluster-ca.pem".into(),
            }),
            edge: None,
            ingress: None,
            relay_coordinator_endpoint: None,
            membership: Default::default(),
        });
        manifest
            .validate()
            .expect("clustered external bind WITH mTLS must validate");
    }

    // ── A model call's bounds come from its alias (AEGIS ADR-124, Update of
    // 2026-12-17 `update-2026-12-17-bounds-per-alias`, clause 1) ──
    //
    // One node-wide attempt bound (190 s in production) and one overall
    // budget (300 s) bounded every alias, so gemma, a thinking model that
    // needs about 430 s for its full output, was cut on every slow answer.
    // Each model entry declares its own `attempt_timeout_secs`, and the two
    // node-wide keys are gone.

    /// A node configuration with one enabled provider whose one model entry
    /// carries `entry_extra` (YAML lines at the entry's indent).
    fn manifest_with_model_entry(entry_extra: &str) -> NodeConfigManifest {
        let provider: LLMProviderConfig = serde_yaml::from_str(&format!(
            "name: workers-ai\ntype: openai-compatible\nendpoint: \"https://example.invalid/v1\"\n\
             api_key: \"test-key\"\nenabled: true\nmodels:\n  - alias: \"judge\"\n    \
             model: \"@cf/google/gemma-4-26b-a4b-it\"\n    capabilities: [\"chat\"]\n    \
             context_window: 256000\n{entry_extra}"
        ))
        .expect("the provider block parses");
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.llm_providers = vec![provider];
        manifest
    }

    #[test]
    fn a_node_wide_model_call_bound_is_refused() {
        for key in [
            "llm_attempt_timeout_secs: 190\n",
            "llm_overall_timeout_secs: 300\n",
        ] {
            let err = serde_yaml::from_str::<LLMSelection>(&format!("max_retries: 3\n{key}"))
                .expect_err("a node-wide bound on every alias's model call is not a key");
            let msg = err.to_string();
            let name = key.split(':').next().unwrap();
            assert!(
                msg.contains(name),
                "the refusal must name the key {name}, got: {msg}"
            );
        }
    }

    #[test]
    fn a_model_entrys_attempt_bound_is_read_and_written_back() {
        let manifest = manifest_with_model_entry("    attempt_timeout_secs: 480\n");
        manifest
            .validate()
            .expect("an entry with a positive attempt bound validates");
        let entry = &manifest.spec.llm_providers[0].models[0];
        let written = serde_yaml::to_value(entry).unwrap();
        assert_eq!(
            written.get("attempt_timeout_secs").and_then(|v| v.as_u64()),
            Some(480),
            "the entry's attempt bound is read and written back: {written:?}"
        );
    }

    #[test]
    fn a_model_entrys_attempt_bound_of_zero_is_refused() {
        let manifest = manifest_with_model_entry("    attempt_timeout_secs: 0\n");
        let err = manifest
            .validate()
            .expect_err("an attempt bound of 0 seconds must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("attempt_timeout_secs")
                && msg.contains("judge")
                && msg.contains("positive"),
            "the refusal must name the key, the alias and say it must be positive, got: {msg}"
        );
    }

    /// An unbounded model call is how a run hangs forever: a chat model
    /// entry without its attempt bound is refused when the configuration
    /// loads, naming the alias and the key.
    #[test]
    fn a_model_entry_without_an_attempt_bound_is_refused() {
        let manifest = manifest_with_model_entry("");
        let err = manifest
            .validate()
            .expect_err("a model entry with no attempt bound must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("attempt_timeout_secs")
                && msg.contains("judge")
                && msg.contains("required"),
            "the refusal must name the key, the alias and say it is required, got: {msg}"
        );
    }

    /// An image generation entry's calls never pass through the registry's
    /// attempt bound (the image adapter bounds each request itself), so the
    /// key on it would be read by nothing and is refused; without it the
    /// entry validates.
    #[test]
    fn an_image_generation_entry_takes_no_attempt_bound() {
        let image_entry = |extra: &str| {
            let provider: LLMProviderConfig = serde_yaml::from_str(&format!(
                "name: workers-ai\ntype: openai-compatible\nendpoint: \"https://example.invalid/v1\"\n\
                 api_key: \"test-key\"\nenabled: true\nmodels:\n  - alias: \"image\"\n    \
                 model: \"@cf/black-forest-labs/flux-1-schnell\"\n    \
                 capabilities: [\"image_generation\"]\n    context_window: 0\n{extra}"
            ))
            .expect("the provider block parses");
            let mut manifest = NodeConfigManifest::default();
            manifest.spec.llm_providers = vec![provider];
            manifest
        };
        image_entry("")
            .validate()
            .expect("an image generation entry without an attempt bound validates");
        let err = image_entry("    attempt_timeout_secs: 190\n")
            .validate()
            .expect_err("an attempt bound nothing reads must be refused");
        let msg = format!("{err}");
        assert!(
            msg.contains("attempt_timeout_secs")
                && msg.contains("image")
                && msg.contains("image_generation"),
            "the refusal must name the key, the alias and why, got: {msg}"
        );
    }

    /// A capability entry carries `requires_approval` (AEGIS ADR-126 D1);
    /// an entry that does not name it is not gated.
    #[test]
    fn capability_requires_approval_parses_and_defaults_to_false() {
        let capabilities: Vec<CapabilityConfig> = serde_yaml::from_str(
            "- name: aegis.system.info\n  skip_judge: true\n  requires_approval: true\n- name: fs.read\n",
        )
        .expect("capability entries parse");
        assert!(capabilities[0].requires_approval);
        assert!(capabilities[0].skip_judge);
        assert!(!capabilities[1].requires_approval);
    }

    // ── fallback_alias: one other alias, one level ────────────────────────
    //
    // A model entry may name another alias as its fallback, used after the
    // provider's time limit on its own model. The node refuses to start when
    // the name is not mapped by an enabled provider, names the entry's own
    // alias, or names an alias that itself names a fallback (one level only).

    /// A manifest whose providers are the block an operator writes.
    fn manifest_with_providers(providers_yaml: &str) -> NodeConfigManifest {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.node.id = "550e8400-e29b-41d4-a716-446655440000".to_string();
        manifest.spec.llm_providers =
            serde_yaml::from_str(providers_yaml).expect("the providers block parses");
        manifest
    }

    /// `smart` and `coder` on one enabled provider, with `smart_extra` and
    /// `coder_extra` as extra lines of each entry; a disabled provider maps
    /// `spare`.
    fn fallback_alias_providers(smart_extra: &str, coder_extra: &str) -> String {
        format!(
            r#"- name: workers-ai
  type: openai-compatible
  endpoint: "https://inference.example/v1"
  api_key: "env:TEST_KEY"
  models:
    - alias: "smart"
      model: "m-smart"
      capabilities: ["chat"]
      context_window: 8192
      attempt_timeout_secs: 190
      {smart_extra}
    - alias: "coder"
      model: "m-coder"
      capabilities: ["chat"]
      context_window: 8192
      attempt_timeout_secs: 190
      {coder_extra}
- name: off
  type: openai-compatible
  endpoint: "https://inference.example/v1"
  enabled: false
  models:
    - alias: "spare"
      model: "m-spare"
      capabilities: ["chat"]
      context_window: 8192
      attempt_timeout_secs: 190
"#
        )
    }

    fn refusal(manifest: &NodeConfigManifest) -> String {
        manifest
            .validate()
            .expect_err("the configuration must be refused")
            .to_string()
    }

    #[test]
    fn fallback_alias_to_a_mapped_alias_validates() {
        let manifest =
            manifest_with_providers(&fallback_alias_providers(r#"fallback_alias: "coder""#, ""));
        manifest
            .validate()
            .expect("smart falling back to coder is valid");
    }

    #[test]
    fn fallback_alias_unmapped_is_refused() {
        let manifest =
            manifest_with_providers(&fallback_alias_providers(r#"fallback_alias: "nobody""#, ""));
        let msg = refusal(&manifest);
        assert!(
            msg.contains("'smart'") && msg.contains("'nobody'") && msg.contains("not mapped"),
            "got: {msg}"
        );
    }

    #[test]
    fn fallback_alias_empty_is_refused() {
        let manifest =
            manifest_with_providers(&fallback_alias_providers(r#"fallback_alias: """#, ""));
        let msg = refusal(&manifest);
        assert!(
            msg.contains("'smart'") && msg.contains("not mapped"),
            "got: {msg}"
        );
    }

    #[test]
    fn fallback_alias_on_a_disabled_provider_is_refused() {
        let manifest =
            manifest_with_providers(&fallback_alias_providers(r#"fallback_alias: "spare""#, ""));
        let msg = refusal(&manifest);
        assert!(
            msg.contains("'spare'") && msg.contains("not mapped"),
            "got: {msg}"
        );
    }

    #[test]
    fn fallback_alias_naming_itself_is_refused() {
        let manifest =
            manifest_with_providers(&fallback_alias_providers(r#"fallback_alias: "smart""#, ""));
        let msg = refusal(&manifest);
        assert!(
            msg.contains("'smart'") && msg.contains("itself"),
            "got: {msg}"
        );
    }

    #[test]
    fn fallback_alias_chain_is_refused() {
        let manifest = manifest_with_providers(&fallback_alias_providers(
            r#"fallback_alias: "coder""#,
            r#"fallback_alias: "smart""#,
        ));
        let msg = refusal(&manifest);
        assert!(
            msg.contains("one level"),
            "a chain of two must be refused as more than one level, got: {msg}"
        );
    }

    /// AEGIS ADR-129 D12: without the block, the record's defaults.
    #[test]
    fn operator_escalation_defaults_1800_300_5() {
        let iam: IamConfig = serde_yaml::from_str("realms: []\n").unwrap();
        assert_eq!(iam.operator_escalation.ttl_seconds, 1800);
        assert_eq!(iam.operator_escalation.code_validity_seconds, 300);
        assert_eq!(iam.operator_escalation.code_max_failed_attempts, 5);
    }

    /// AEGIS ADR-129 D12: `spec.iam.operator_escalation` sets each bound,
    /// and a misspelt key is refused rather than ignored.
    #[test]
    fn operator_escalation_block_parses() {
        let iam: IamConfig = serde_yaml::from_str(
            "realms: []\noperator_escalation:\n  ttl_seconds: 900\n  code_validity_seconds: 120\n  code_max_failed_attempts: 3\n",
        )
        .unwrap();
        assert_eq!(
            iam.operator_escalation,
            OperatorEscalationConfig {
                ttl_seconds: 900,
                code_validity_seconds: 120,
                code_max_failed_attempts: 3,
            }
        );
        let misspelt = serde_yaml::from_str::<IamConfig>(
            "realms: []\noperator_escalation:\n  ttl_secs: 900\n",
        );
        assert!(misspelt.is_err(), "a misspelt key was accepted");
    }

    /// AEGIS ADR-131 D7: without the block, the record's values.
    #[test]
    fn goals_default_to_3_1800_085_075_02() {
        let spec: GoalsConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(spec, GoalsConfig::default());
        assert_eq!(spec.max_continuations, 3);
        assert_eq!(spec.lifetime_seconds, 1800);
        assert_eq!(spec.met_min_score, 0.85);
        assert_eq!(spec.met_min_confidence, 0.75);
        assert_eq!(spec.cannot_be_met_max_feasibility, 0.2);
    }

    /// AEGIS ADR-131 D7 and U8: the block exactly as the deployment writes it
    /// under `spec` of `podman/pods/core/aegis-config.yaml`
    /// (`aegis-platform-deployment` 5ee35855, lines 623-628) parses to its
    /// five values, and a misspelt key is refused rather than ignored.
    #[test]
    fn goals_block_as_the_deployment_writes_it_parses() {
        let block = "\
goals:
  max_continuations: 3
  lifetime_seconds: 1800
  met_min_score: 0.85
  met_min_confidence: 0.75
  cannot_be_met_max_feasibility: 0.2
";
        #[derive(Deserialize)]
        struct Spec {
            goals: GoalsConfig,
        }
        let spec: Spec = serde_yaml::from_str(block).unwrap();
        assert_eq!(
            spec.goals,
            GoalsConfig {
                max_continuations: 3,
                lifetime_seconds: 1800,
                met_min_score: 0.85,
                met_min_confidence: 0.75,
                cannot_be_met_max_feasibility: 0.2,
            }
        );
        spec.goals.validate().unwrap();
        let misspelt = serde_yaml::from_str::<GoalsConfig>("max_rounds: 3\n");
        assert!(misspelt.is_err(), "a misspelt key was accepted");
    }

    /// AEGIS DEC-137 c10: `spec.zaru.web_client_id` names the client a
    /// person's session on Zaru Web is signed in with; absent, the default.
    #[test]
    fn the_web_client_is_named_in_the_configuration() {
        let zaru = |more: &str| -> ZaruConfig {
            serde_yaml::from_str(&format!(
                "public_url: https://zaru.test\ninternal_secret: x\n{more}"
            ))
            .unwrap()
        };
        assert_eq!(zaru("").web_client_id, DEFAULT_WEB_CLIENT_ID);
        assert_eq!(zaru("web_client_id: web-two\n").web_client_id, "web-two");
    }

    /// AEGIS ADR-150 V10: `spec.vault.client_secret_clients` parses to its
    /// list of client ids; an absent block declares none; a misspelt key is
    /// refused rather than ignored.
    #[test]
    fn vault_client_secret_clients_parse() {
        #[derive(Deserialize)]
        struct Spec {
            #[serde(default)]
            vault: VaultConfig,
        }
        let spec: Spec =
            serde_yaml::from_str("vault:\n  client_secret_clients:\n    - zaru-web\n").unwrap();
        assert_eq!(
            spec.vault.client_secret_clients,
            vec!["zaru-web".to_string()]
        );
        assert!(spec.vault.declares_client("zaru-web"));
        assert!(!spec.vault.declares_client("aegis-temporal-worker"));
        assert!(!spec.vault.declares_client(""));

        let absent: Spec = serde_yaml::from_str("{}\n").unwrap();
        assert!(absent.vault.client_secret_clients.is_empty());
        assert!(!absent.vault.declares_client("zaru-web"));

        let misspelt = serde_yaml::from_str::<VaultConfig>("client_secrets_clients: [zaru-web]\n");
        assert!(misspelt.is_err(), "a misspelt key was accepted");
    }

    #[test]
    fn a_node_can_change_how_many_connections_it_holds_open() {
        let absent: HttpConnectionLimits = serde_yaml::from_str("{}").unwrap();
        assert_eq!(NodeConfigSpec::default().http_connections, absent);
        assert_eq!(absent.per_address, 8192);
        absent.validate().unwrap();
        let more: HttpConnectionLimits = serde_yaml::from_str("per_address: 20000").unwrap();
        assert_eq!(more.per_address, 20_000);
        assert_eq!(more.headers_within_secs, absent.headers_within_secs);
        more.validate().unwrap();
        for wrong in [
            "per_address: 0",
            "headers_within_secs: 0",
            "headers_within_secs: 601",
        ] {
            let limits: HttpConnectionLimits = serde_yaml::from_str(wrong).unwrap();
            assert!(limits.validate().is_err(), "{wrong}");
        }
        assert!(serde_yaml::from_str::<HttpConnectionLimits>("limit: 9").is_err());
    }

    /// zaru ITEM-1466: the bus holds 1000 events unless the node says more,
    /// and never fewer (ADR-152 D3).
    #[test]
    fn the_event_bus_holds_a_thousand_events_unless_the_node_says_more() {
        let absent: EventBusConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(absent.capacity, 1000);
        assert_eq!(NodeConfigSpec::default().event_bus, absent);
        absent.validate().unwrap();
        let more: EventBusConfig = serde_yaml::from_str("capacity: 5000").unwrap();
        assert_eq!(more.capacity, 5000);
        more.validate().unwrap();
        for capacity in [0, 100, 999, 100_001] {
            assert!(
                EventBusConfig { capacity }.validate().is_err(),
                "{capacity}"
            );
        }
    }

    #[test]
    fn a_node_can_change_how_it_takes_request_bodies_but_not_turn_it_off() {
        let absent: RequestBodyLimits = serde_yaml::from_str("{}").unwrap();
        assert_eq!(NodeConfigSpec::default().request_bodies, absent);
        absent.validate().unwrap();
        let more: RequestBodyLimits = serde_yaml::from_str("places_outside: 128").unwrap();
        assert_eq!(more.places_outside, 128);
        assert_eq!(more.places_inside, absent.places_inside);
        more.validate().unwrap();
        for wrong in [
            "places_outside: 0",
            "places_inside: 0",
            "places_per_address: 0",
            "places_per_address: 65",
            "places_per_inside_address: 65",
            "places_for_runs: 0",
            "places_per_customer: 0",
            "places_per_customer: 65",
            "complete_within_secs: 0",
            "complete_within_secs: 601",
            "place_wait_secs: 61",
        ] {
            let limits: RequestBodyLimits = serde_yaml::from_str(wrong).unwrap();
            assert!(limits.validate().is_err(), "{wrong}");
        }
        assert!(serde_yaml::from_str::<RequestBodyLimits>("places: 9").is_err());
    }

    /// A threshold outside 0.0 to 1.0, or a lifetime of zero, is refused.
    #[test]
    fn goals_out_of_range_are_refused() {
        let goals = GoalsConfig {
            met_min_score: 1.5,
            ..Default::default()
        };
        assert!(goals.validate().is_err());
        let goals = GoalsConfig {
            lifetime_seconds: 0,
            ..Default::default()
        };
        assert!(goals.validate().is_err());
    }

    /// `seal_gateway.remote_servers` (AEGIS ADR-132 H4) names each remote
    /// server as the gateway registers it; absent, it reads as none, and a
    /// configuration without it (production's today) parses unchanged.
    #[test]
    fn seal_gateway_remote_servers_are_read_and_default_to_none() {
        let with: SealGatewayConfig = serde_yaml::from_str(
            "url: https://aegis-seal-gateway:50055\nremote_servers: [nuclear-notes, notes-2]\n",
        )
        .unwrap();
        assert_eq!(
            with.remote_server_names().unwrap(),
            vec!["nuclear-notes".to_string(), "notes-2".to_string()]
        );
        let without: SealGatewayConfig =
            serde_yaml::from_str("url: https://aegis-seal-gateway:50055\n").unwrap();
        assert!(without.remote_servers.is_empty());
        assert!(without.remote_server_names().unwrap().is_empty());
    }

    /// AEGIS ADR-136 G14, G14a: an entry is a bare name (no grounding tool)
    /// or `{name, grounding_tool?}`, in one list; the list dereferences to
    /// the names alone, and a bare name is written back as a bare name.
    #[test]
    fn seal_gateway_remote_servers_read_bare_names_and_the_object_form() {
        let parsed = serde_yaml::from_str::<SealGatewayConfig>(
            "url: https://aegis-seal-gateway:50055\nremote_servers:\n  - name: nuclear-notes\n    grounding_tool: cortex.ground\n  - name: github\n    grounding_tool: get_me\n  - notes-2\n  - name: notes-3\n",
        );
        assert!(
            parsed.is_ok(),
            "the object form of seal_gateway.remote_servers is refused: {:?}",
            parsed.as_ref().err()
        );
        let config = parsed.unwrap();
        assert_eq!(
            config.remote_server_entries().unwrap(),
            vec![
                RemoteServer::grounded_with("nuclear-notes", "cortex.ground"),
                RemoteServer::grounded_with("github", "get_me"),
                RemoteServer::named("notes-2"),
                RemoteServer::named("notes-3"),
            ]
        );
        assert_eq!(
            config.remote_server_names().unwrap(),
            vec!["nuclear-notes", "github", "notes-2", "notes-3"]
        );
        assert_eq!(
            config.remote_servers.join(", "),
            "nuclear-notes, github, notes-2, notes-3"
        );
        let written = serde_json::to_value(&config.remote_servers).unwrap();
        println!("written back {written}");
        assert_eq!(
            written,
            serde_json::json!([
                {"name": "nuclear-notes", "grounding_tool": "cortex.ground"},
                {"name": "github", "grounding_tool": "get_me"},
                "notes-2",
                "notes-3"
            ])
        );
    }

    /// AEGIS DEC-132 clause 13: the OpenBao MCP server is bound by one
    /// tenant's people alone, so an entry that names it and no tenant is
    /// refused as the configuration loads.
    #[test]
    fn the_private_remote_server_names_the_one_tenant_that_may_bind_it() {
        let read = |entries: &str| {
            serde_yaml::from_str::<SealGatewayConfig>(&format!(
                "url: https://aegis-seal-gateway:50055\nremote_servers:\n{entries}"
            ))
        };
        for refused in [
            "  - openbao\n",
            "  - name: openbao\n",
            "  - name: openbao\n    tenant: ''\n",
            "  - name: vault\n    former_names: [openbao]\n",
        ] {
            let error = read(refused).expect_err(refused).to_string();
            assert!(error.contains("tenant"), "{error}");
        }
        let config = read("  - name: openbao\n    tenant: t-platform\n").expect("read");
        let entry = config.remote_server_entries().unwrap().remove(0);
        assert!(entry.admits_tenant("t-platform"));
        assert!(!entry.admits_tenant("t-other"));
        assert_eq!(
            serde_json::to_value(&config.remote_servers).unwrap(),
            serde_json::json!([{"name": "openbao", "tenant": "t-platform"}])
        );
        assert!(RemoteServer::named("notes").admits_tenant("t-other"));
        assert!(!RemoteServer::named("openbao").admits_tenant("t-platform"));
    }

    /// AEGIS ADR-136 G14a: an entry's unknown key, a grounding tool its rule
    /// refuses, and a name given twice across the two forms are refused with
    /// the reason.
    #[test]
    fn a_remote_server_entry_the_rule_refuses_is_refused() {
        let unknown = serde_yaml::from_str::<SealGatewayConfig>(
            "url: https://aegis-seal-gateway:50055\nremote_servers:\n  - name: github\n    tool: get_me\n",
        );
        println!("unknown key: {:?}", unknown.as_ref().err());
        assert!(
            unknown.is_err(),
            "an entry with the unknown key 'tool' was read: {:?}",
            unknown.ok().map(|c| c.remote_servers.entries())
        );
        for (yaml, reason) in [
            (
                "  - name: github\n    grounding_tool: ''\n",
                "names the grounding tool ''",
            ),
            (
                "  - name: github\n    grounding_tool: get me\n",
                "names the grounding tool 'get me'",
            ),
            (
                "  - github\n  - name: github\n    grounding_tool: get_me\n",
                "'github' is named twice",
            ),
        ] {
            let config: SealGatewayConfig = serde_yaml::from_str(&format!(
                "url: https://aegis-seal-gateway:50055\nremote_servers:\n{yaml}"
            ))
            .expect("the entries parse");
            let error = match config.remote_server_entries() {
                Ok(entries) => panic!("{yaml}: read as {entries:?}, not refused"),
                Err(error) => error.to_string(),
            };
            println!("{reason}: {error}");
            assert!(
                error.contains("seal_gateway.remote_servers") && error.contains(reason),
                "{yaml}: {error}"
            );
        }
    }

    /// A name the gateway could not register (its rule: lowercase letters,
    /// digits and hyphens, once each) is refused with the reason, never
    /// carried to the first call to be answered as a missing tool. A dot
    /// matters most: a tool's server is the part before its first dot.
    #[test]
    fn a_remote_server_name_the_gateway_could_not_register_is_refused() {
        for (names, reason) in [
            (
                vec!["nuclear.notes"],
                "lowercase letters, digits and hyphens",
            ),
            (
                vec!["Nuclear-Notes"],
                "lowercase letters, digits and hyphens",
            ),
            (vec![""], "lowercase letters, digits and hyphens"),
            (vec!["notes", "notes"], "named twice"),
        ] {
            let config = SealGatewayConfig {
                url: SensitiveUrl::new("https://aegis-seal-gateway:50055"),
                ca_cert_path: None,
                remote_servers: names.iter().map(|n| n.to_string()).collect(),
            };
            let error = config
                .remote_server_names()
                .expect_err("the name is refused")
                .to_string();
            assert!(
                error.contains("seal_gateway.remote_servers") && error.contains(reason),
                "{names:?}: {error}"
            );
        }
    }

    /// ADR-152: a cluster block with no `membership` takes the record's
    /// defaults; one that names the fields keeps them; a misspelt field is
    /// refused rather than ignored.
    #[test]
    fn cluster_membership_defaults_and_overrides() {
        let c: ClusterConfig = serde_yaml::from_str("enabled: true\nrole: hybrid\n").unwrap();
        assert_eq!(c.membership, ClusterMembershipConfig::default());
        assert_eq!(
            (
                c.membership.lease_renew_secs,
                c.membership.lease_ttl_secs,
                c.membership.probe_interval_ms,
                c.membership.probe_failures_to_suspect
            ),
            (3, 15, 1000, 5)
        );
        let c: ClusterConfig = serde_yaml::from_str(
            "enabled: true\nmembership:\n  vrack_address: \"env:AEGIS_NODE_IP\"\n  lease_ttl_secs: 20\n",
        )
        .unwrap();
        assert_eq!(
            c.membership.vrack_address.as_deref(),
            Some("env:AEGIS_NODE_IP")
        );
        assert_eq!(c.membership.lease_ttl_secs, 20);
        assert_eq!(c.membership.lease_renew_secs, 3);
        assert!(serde_yaml::from_str::<ClusterConfig>(
            "enabled: true\nmembership:\n  lease_tll_secs: 20\n"
        )
        .is_err());
    }

    /// `spec.workload_identity` as our deployment writes it, its token
    /// exchange's `trusted_proxies` beside `api_origin`, is read.
    #[test]
    fn workload_identity_reads_its_api_origin_beside_its_other_keys() {
        let config: WorkloadIdentityConfig = serde_json::from_value(serde_json::json!({
            "api_origin": "https://api.myzaru.com",
            "trusted_proxies": ["10.0.0.254/32"]
        }))
        .expect("spec.workload_identity as the deployment writes it");
        assert_eq!(config.api_origin.as_deref(), Some("https://api.myzaru.com"));
        assert_eq!(config.trusted_proxies, ["10.0.0.254/32"]);
    }

    /// `spec.seal` holds the settings that take effect and nothing else:
    /// the issuer is the API origin and the key a secret from the
    /// environment, so a block naming either is refused.
    #[test]
    fn a_seal_block_names_its_audiences_and_token_lifetime_and_nothing_else() {
        let seal: SealConfig = serde_json::from_value(serde_json::json!({
            "audiences": ["aegis-agents", "carbon-forge"],
            "token_ttl_seconds": 900
        }))
        .expect("spec.seal of its audiences and token lifetime");
        assert_eq!(seal.audiences, ["aegis-agents", "carbon-forge"]);
        assert_eq!(seal.token_ttl_seconds, 900);
        for removed in ["private_key_path", "public_key_path", "issuer"] {
            let mut block = serde_json::Map::new();
            block.insert(removed.to_string(), "/etc/aegis/seal/key.pem".into());
            let err = serde_json::from_value::<SealConfig>(block.into())
                .expect_err("spec.seal naming a key that takes no effect");
            assert!(err.to_string().contains(removed), "{err}");
        }
    }

    /// The place of the signing key is one of three steps, and no other word
    /// is taken for one.
    #[test]
    fn a_seal_block_names_how_far_its_key_has_moved_into_the_vault() {
        let read = |block| serde_json::from_value::<SealConfig>(block);
        assert_eq!(read(serde_json::json!({})).unwrap().vault_key, None);
        for (word, step) in [
            ("announced", SealVaultKey::Announced),
            ("signing", SealVaultKey::Signing),
            ("only", SealVaultKey::Only),
        ] {
            let seal = read(serde_json::json!({ "vault_key": word })).unwrap();
            assert_eq!(seal.vault_key, Some(step));
        }
        assert!(read(serde_json::json!({ "vault_key": "on" })).is_err());
    }

    #[test]
    fn a_seal_block_with_no_audience_or_no_token_lifetime_is_refused() {
        for (seal, refused) in [
            (
                serde_json::json!({ "audiences": [] }),
                "spec.seal.audiences",
            ),
            (
                serde_json::json!({ "audiences": [""] }),
                "spec.seal.audiences",
            ),
            (
                serde_json::json!({ "token_ttl_seconds": 0 }),
                "spec.seal.token_ttl_seconds",
            ),
        ] {
            let mut manifest = NodeConfigManifest::default();
            manifest.spec.seal = Some(
                serde_json::from_value::<SealConfig>(seal.clone())
                    .unwrap_or_else(|e| panic!("{seal}: {e}")),
            );
            let err = manifest
                .validate()
                .expect_err("a seal block with no audience or no lifetime");
            assert!(err.to_string().contains(refused), "{seal}: {err}");
        }
    }

    #[test]
    fn a_production_node_is_not_asked_for_a_seal_block() {
        let mut manifest = NodeConfigManifest::default();
        manifest.spec.node.tags = vec!["production".to_string()];
        manifest.spec.database = Some(
            serde_json::from_value(serde_json::json!({ "url": "postgresql://aegis@db/aegis" }))
                .expect("spec.database"),
        );
        let err = manifest
            .validate()
            .expect_err("a production node with no IAM");
        assert!(!err.to_string().contains("spec.seal"), "{err}");
    }

    /// The unread keys of a file whose `spec` is a node's identity and `spec`.
    fn unread_keys_of(spec: &str) -> Vec<String> {
        NodeConfigManifest::unread_keys(&format!(
            "apiVersion: 100monkeys.ai/v1\nkind: NodeConfig\nmetadata:\n  name: n\nspec:\n  node:\n    id: n\n    type: edge\n{spec}"
        ))
        .unwrap_or_else(|e| panic!("{spec}: {e}"))
    }

    /// A key nothing reads is named, so an operator learns that it changes
    /// nothing: in a block, in a list and directly under `spec`.
    #[test]
    fn a_setting_nothing_reads_is_named_with_its_path() {
        for (spec, named) in [
            (
                "  runtime: { docker_network_mode: aegis-network, nfs_port: 2049 }\n",
                "spec.runtime.docker_network_mode",
            ),
            (
                "  storage: { backend: local_host, fuse_daemon_address: a }\n",
                "spec.storage.fuse_daemon_address",
            ),
            ("  sotrage: { backend: local_host }\n", "spec.sotrage"),
            (
                "  iam:\n    realms:\n      - { slug: s, issuer_url: i, jwks_uri: j, audience: a, kind: system, jwks_url: j }\n",
                "spec.iam.realms[0].jwks_url",
            ),
        ] {
            assert_eq!(unread_keys_of(spec), [named], "{spec}");
        }
    }

    /// A known key is not named for its value: null, empty, its default, or
    /// one of the forms an enum and a remote server are written in.
    #[test]
    fn no_setting_that_is_read_is_named() {
        for spec in [
            "  runtime: { nfs_port: 2050, nfs_server_host: 127.0.0.1, container_socket_path: null }\n",
            "  registry_credentials: []\n  storage: null\n  oauth_providers: []\n",
            "  network_layer: { subnet_pool: 172.30.0.0/16, attach: { container: { container: c } } }\n",
            "  seal_gateway: { url: u, remote_servers: [github, { name: carbon-forge, grounding_tool: cortex.ground }] }\n",
            "  platform: { ca_key: { source: transit }, first_certificates: { source: volumes, services: { temporal-worker: /a } } }\n",
        ] {
            assert_eq!(unread_keys_of(spec), Vec::<String>::new(), "{spec}");
        }
        let defaults = serde_yaml::to_string(&NodeConfigManifest::default()).unwrap();
        assert_eq!(
            NodeConfigManifest::unread_keys(&defaults).unwrap(),
            Vec::<String>::new()
        );
    }

    /// An edge that runs on without a context it cannot read still has the
    /// other keys of its file looked through.
    #[test]
    fn a_context_that_cannot_be_read_hides_no_unread_key() {
        assert_eq!(
            unread_keys_of(
                "  security_contexts:\n    - { name: a, denylist: [cmd.run] }\n  sotrage: {}\n"
            ),
            ["spec.sotrage"]
        );
    }

    /// `spec.network_layer.attach` is written as AEGIS ADR-169 D8 writes it:
    /// a one-key map naming the attachment, `{container: {container}}` or
    /// `{sidecar: {image?, run_root}}`, not a YAML tag (zaru ITEM-1039).
    #[test]
    fn network_layer_attach_parses_in_its_documented_map_form() {
        let container: NetworkLayerConfig = serde_yaml::from_str(
            "subnet_pool: \"172.30.0.0/16\"\nattach:\n  container:\n    container: \"aegis-core-infra\"\n",
        )
        .expect("the container attach parses as a map");
        assert_eq!(
            container.attach,
            NalAttachConfig::Container {
                container: "aegis-core-infra".to_string()
            }
        );
        container
            .validate()
            .expect("the container attach validates");
        let sidecar: NetworkLayerConfig = serde_yaml::from_str(
            "subnet_pool: \"172.30.0.0/16\"\nattach:\n  sidecar:\n    run_root: \"/run/aegis/nal\"\n",
        )
        .expect("the sidecar attach parses as a map");
        assert_eq!(
            sidecar.attach,
            NalAttachConfig::Sidecar {
                image: None,
                run_root: "/run/aegis/nal".to_string()
            }
        );
        let yaml = serde_yaml::to_string(&container).unwrap();
        assert!(
            yaml.contains("container:\n    container: aegis-core-infra"),
            "{yaml}"
        );
    }
}
