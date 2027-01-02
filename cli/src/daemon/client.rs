// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! HTTP client for communicating with daemon API
//!
//! # Architecture
//!
//! - **Layer:** Interface / Presentation Layer
//! - **Purpose:** Implements internal responsibilities for client

use anyhow::{Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_stream::StreamExt;
use tracing::info;
use uuid::Uuid;

use aegis_orchestrator_core::domain::events::CorrelatedActivityEvent;
use aegis_orchestrator_core::domain::run_archive::RunKind;
use aegis_orchestrator_sdk::AgentManifest;

#[derive(Deserialize)]
#[serde(untagged)]
enum WorkflowListResponse {
    Wrapped { workflows: Vec<serde_json::Value> },
    Bare(Vec<serde_json::Value>),
}

/// One archived run, as `GET /v1/archived-runs` lists it.
#[derive(Debug, Serialize, Deserialize)]
pub struct ArchivedRunInfo {
    pub execution_id: Uuid,
    pub target_id: Uuid,
    pub status: String,
    pub started_at: String,
    pub started_by: Option<String>,
    pub archived_at: String,
    pub archived_by: Option<String>,
}

/// The sentence of an answer that is no success, or its whole text.
async fn error_sentence(response: reqwest::Response) -> String {
    let text = response.text().await.unwrap_or_default();
    serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|body| body["error"].as_str().map(str::to_string))
        .unwrap_or(text)
}

#[derive(Debug, Clone)]
pub struct DaemonClient {
    client: Client,
    base_url: String,
    /// Bearer key for the daemon. Prints redacted.
    auth_key: Option<aegis_orchestrator_core::domain::secrets::SensitiveString>,
    /// The team tenant the calls act in, sent as `X-Tenant-Id`; `None` is
    /// the caller's own workspace.
    tenant: Option<String>,
}

impl DaemonClient {
    pub fn new(host: &str, port: u16) -> Result<Self> {
        let client = Client::builder()
            // No global timeout for CLI client as we need long-lived streams
            .build()
            .context("Failed to create HTTP client")?;

        let base_url = if host.starts_with("http://") || host.starts_with("https://") {
            format!("{host}:{port}")
        } else {
            format!("http://{host}:{port}")
        };

        Ok(Self {
            client,
            base_url,
            auth_key: None,
            tenant: None,
        })
    }

    pub fn with_auth(mut self, key: String) -> Self {
        self.auth_key = Some(key.into());
        self
    }

    /// Act in the team workspace `tenant` (a `t-…` tenant id), sent as
    /// `X-Tenant-Id` on every call; the orchestrator checks the caller is a
    /// member before it acts there. `None`, or a value that is not a team's
    /// tenant id, sends no header: the caller's own workspace.
    pub fn with_tenant(mut self, tenant: Option<String>) -> Self {
        self.tenant = tenant.filter(|t| t.starts_with("t-"));
        self
    }

    /// The API's base URL, e.g. `https://api.myzaru.com:443`.
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn request(
        &self,
        method: reqwest::Method,
        url: impl reqwest::IntoUrl,
    ) -> reqwest::RequestBuilder {
        let mut builder = self.client.request(method, url);
        if let Some(ref tenant) = self.tenant {
            builder = builder.header("X-Tenant-Id", tenant);
        }
        if let Some(ref key) = self.auth_key {
            // Read to send as the bearer header.
            builder.header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", key.expose()),
            )
        } else {
            builder
        }
    }

    pub async fn deploy_agent(
        &self,
        manifest: AgentManifest,
        force: bool,
        scope: Option<&str>,
    ) -> Result<Uuid> {
        let mut params = vec![];
        if force {
            params.push("force=true".to_string());
        }
        if let Some(s) = scope {
            params.push(format!("scope={s}"));
        }
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        };
        let url = format!("{}/v1/agents{}", self.base_url, query);
        let response = self
            .request(reqwest::Method::POST, url)
            .json(&manifest)
            .send()
            .await
            .context("Failed to deploy agent")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to deploy agent: {error_text}");
        }

        #[derive(Deserialize)]
        struct DeployResponse {
            agent_id: Uuid,
        }

        let deploy_response: DeployResponse = response
            .json()
            .await
            .context("Failed to parse deploy response")?;

        Ok(deploy_response.agent_id)
    }

    pub async fn execute_agent(
        &self,
        agent_id: Uuid,
        input: serde_json::Value,
        intent: Option<String>,
        context_overrides: Option<serde_json::Value>,
        version: Option<&str>,
        attachments: Vec<aegis_orchestrator_core::domain::execution::AttachmentRef>,
    ) -> Result<Uuid> {
        #[derive(Serialize)]
        struct ExecuteRequest {
            input: serde_json::Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            intent: Option<String>,
            #[serde(skip_serializing_if = "Option::is_none")]
            context_overrides: Option<serde_json::Value>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            attachments: Vec<aegis_orchestrator_core::domain::execution::AttachmentRef>,
        }

        let mut url = format!("{}/v1/agents/{}/execute", self.base_url, agent_id);
        if let Some(ver) = version {
            url.push_str(&format!("?version={ver}"));
        }

        let response = self
            .request(reqwest::Method::POST, url)
            .json(&ExecuteRequest {
                input,
                intent,
                context_overrides,
                attachments,
            })
            .send()
            .await
            .context("Failed to execute agent")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to execute agent: {error_text}");
        }

        #[derive(Deserialize)]
        struct ExecuteResponse {
            execution_id: Uuid,
        }

        let exec_response: ExecuteResponse = response
            .json()
            .await
            .context("Failed to parse execute response")?;

        Ok(exec_response.execution_id)
    }

    pub async fn get_execution(&self, execution_id: Uuid) -> Result<ExecutionInfo> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/executions/{}", self.base_url, execution_id),
            )
            .send()
            .await
            .context("Failed to get execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to get execution: {error_text}");
        }

        response
            .json()
            .await
            .context("Failed to parse execution response")
    }

    pub async fn cancel_execution(&self, execution_id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::POST,
                format!("{}/v1/executions/{}/cancel", self.base_url, execution_id),
            )
            .send()
            .await
            .context("Failed to cancel execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to cancel execution: {error_text}");
        }

        Ok(())
    }

    /// Archive a run that ended, or bring it back. `false`: it was so already.
    pub async fn set_run_archived(&self, kind: RunKind, id: Uuid, archive: bool) -> Result<bool> {
        let runs = match kind {
            RunKind::Agent => "executions",
            RunKind::Workflow => "workflows/executions",
        };
        let change = if archive { "archive" } else { "unarchive" };
        let response = self
            .request(
                reqwest::Method::POST,
                format!("{}/v1/{runs}/{id}/{change}", self.base_url),
            )
            .send()
            .await
            .with_context(|| format!("Failed to {change} the run"))?;
        if !response.status().is_success() {
            anyhow::bail!("{}", error_sentence(response).await);
        }
        let body: Value = response
            .json()
            .await
            .context("Failed to parse the archive's answer")?;
        Ok(body["changed"].as_bool().unwrap_or(false))
    }

    /// The workspace's archived runs of `kind`, the last archived first.
    pub async fn list_archived_runs(
        &self,
        kind: RunKind,
        limit: usize,
    ) -> Result<Vec<ArchivedRunInfo>> {
        #[derive(Deserialize)]
        struct Answer {
            runs: Vec<ArchivedRunInfo>,
        }
        let kind = match kind {
            RunKind::Agent => "agent",
            RunKind::Workflow => "workflow",
        };
        let response = self
            .request(
                reqwest::Method::GET,
                format!(
                    "{}/v1/archived-runs?kind={kind}&limit={limit}",
                    self.base_url
                ),
            )
            .send()
            .await
            .context("Failed to list the archived runs")?;
        if !response.status().is_success() {
            anyhow::bail!("{}", error_sentence(response).await);
        }
        let answer: Answer = response
            .json()
            .await
            .context("Failed to parse the list of archived runs")?;
        Ok(answer.runs)
    }

    pub async fn list_executions(
        &self,
        agent_id: Option<Uuid>,
        limit: usize,
    ) -> Result<Vec<ExecutionInfo>> {
        let filter = agent_id.map(|id| format!("&agent_id={id}"));
        self.read_pages("/v1/executions", filter.as_deref(), limit, "executions")
            .await
    }

    /// The first `limit` rows of the list at `path`, read page by page: a
    /// server answers at most its own highest page and names the offset of
    /// the next one in `x-next-offset`.
    async fn read_pages<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        filter: Option<&str>,
        limit: usize,
        what: &str,
    ) -> Result<Vec<T>> {
        let base = &self.base_url;
        let filter = filter.unwrap_or_default();
        let mut rows: Vec<T> = Vec::new();
        let mut offset = 0;
        loop {
            let left = limit.saturating_sub(rows.len());
            let url = format!("{base}{path}?limit={left}&offset={offset}{filter}");
            let response = self
                .request(reqwest::Method::GET, &url)
                .send()
                .await
                .with_context(|| format!("Failed to list {what}"))?;

            if !response.status().is_success() {
                let error_text = response.text().await.unwrap_or_default();
                anyhow::bail!("Failed to list {what}: {error_text}");
            }

            let next = response
                .headers()
                .get(crate::daemon::handlers::NEXT_OFFSET_HEADER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<usize>().ok());
            let page: Vec<T> = response
                .json()
                .await
                .with_context(|| format!("Failed to parse {what} response"))?;
            rows.extend(page);
            match next {
                Some(next) if next > offset && rows.len() < limit => offset = next,
                _ => return Ok(rows),
            }
        }
    }

    pub async fn stream_logs(
        &self,
        execution_id: Uuid,
        follow: bool,
        errors_only: bool,
        verbose: bool,
    ) -> Result<()> {
        let mut url = format!("{}/v1/executions/{}/events", self.base_url, execution_id);
        if follow {
            url.push_str("?follow=true");
        } else {
            url.push_str("?follow=false");
        }
        if verbose {
            url.push_str("&verbose=true");
        }

        let response = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .context("Failed to connect to event stream")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to stream logs: {error_text}");
        }

        stream_correlated_events(response, errors_only, verbose).await
    }

    pub async fn stream_agent_logs(
        &self,
        agent_id: Uuid,
        follow: bool,
        errors_only: bool,
        verbose: bool,
    ) -> Result<()> {
        let mut url = format!("{}/v1/agents/{}/events", self.base_url, agent_id);
        if follow {
            url.push_str("?follow=true");
        } else {
            url.push_str("?follow=false");
        }
        if verbose {
            url.push_str("&verbose=true");
        }

        let response = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .context("Failed to connect to agent event stream")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to stream agent logs: {error_text}");
        }

        stream_correlated_events(response, errors_only, verbose).await
    }

    pub async fn delete_execution(&self, execution_id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::DELETE,
                format!("{}/v1/executions/{}", self.base_url, execution_id),
            )
            .send()
            .await
            .context("Failed to delete execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to delete execution: {error_text}");
        }

        Ok(())
    }

    pub async fn list_agents(&self) -> Result<Vec<AgentInfo>> {
        let response = self
            .request(reqwest::Method::GET, format!("{}/v1/agents", self.base_url))
            .send()
            .await
            .context("Failed to list agents")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list agents: {error_text}");
        }

        response
            .json()
            .await
            .context("Failed to parse agents response")
    }

    pub async fn get_agent(&self, agent_id: Uuid) -> Result<AgentManifest> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/agents/{}", self.base_url, agent_id),
            )
            .send()
            .await
            .context("Failed to get agent")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to get agent: {error_text}");
        }

        #[derive(Debug, Deserialize)]
        struct GetAgentResponse {
            manifest: AgentManifest,
        }

        let wrapper: GetAgentResponse = response
            .json()
            .await
            .context("Failed to parse agent manifest")?;
        Ok(wrapper.manifest)
    }

    pub async fn lookup_agent(&self, name: &str) -> Result<Option<Uuid>> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/agents/lookup/{}", self.base_url, name),
            )
            .send()
            .await
            .context("Failed to lookup agent")?;

        if response.status() == 404 {
            return Ok(None);
        }

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to lookup agent: {error_text}");
        }

        #[derive(Deserialize)]
        struct LookupResponse {
            id: Uuid,
        }

        let lookup_response: LookupResponse = response
            .json()
            .await
            .context("Failed to parse lookup response")?;

        Ok(Some(lookup_response.id))
    }

    pub async fn lookup_workflow(&self, name: &str) -> Result<Option<Uuid>> {
        let workflows = self.list_workflows().await?;
        Ok(workflows.iter().find_map(|workflow| {
            let workflow_name = workflow.get("name")?.as_str()?;
            if workflow_name == name {
                workflow
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok())
            } else {
                None
            }
        }))
    }

    // ── Credentials ───────────────────────────────────────────────────────────

    pub async fn store_api_key(
        &self,
        provider: &str,
        label: &str,
        scope: Option<&str>,
        value: &str,
    ) -> Result<serde_json::Value> {
        #[derive(Serialize)]
        struct StoreRequest<'a> {
            provider: &'a str,
            label: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            scope: Option<&'a str>,
            value: &'a str,
        }

        let url = format!("{}/v1/credentials/api-keys", self.base_url);
        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&StoreRequest {
                provider,
                label,
                scope,
                value,
            })
            .send()
            .await
            .context("Failed to store API key")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to store API key: {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse store response")
    }

    pub async fn initiate_oauth(
        &self,
        provider: &str,
        redirect_uri: &str,
    ) -> Result<serde_json::Value> {
        #[derive(Serialize)]
        struct OAuthInitRequest<'a> {
            provider: &'a str,
            redirect_uri: &'a str,
        }

        let url = format!("{}/v1/credentials/oauth/initiate", self.base_url);
        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&OAuthInitRequest {
                provider,
                redirect_uri,
            })
            .send()
            .await
            .context("Failed to initiate OAuth flow")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to initiate OAuth: {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse OAuth initiate response")
    }

    pub async fn list_credentials(&self) -> Result<serde_json::Value> {
        let url = format!("{}/v1/credentials", self.base_url);
        let response = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .context("Failed to list credentials")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list credentials: {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse credentials list")
    }

    pub async fn get_credential(&self, id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/v1/credentials/{}", self.base_url, id);
        let response = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .context("Failed to get credential")?;

        if response.status() == reqwest::StatusCode::NOT_FOUND {
            anyhow::bail!("Credential not found: {id}");
        }
        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to get credential '{id}': {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse credential response")
    }

    pub async fn delete_credential(&self, id: &str) -> Result<()> {
        let url = format!("{}/v1/credentials/{}", self.base_url, id);
        let response = self
            .request(reqwest::Method::DELETE, &url)
            .send()
            .await
            .context("Failed to delete credential")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to delete credential '{id}': {err}");
        }
        Ok(())
    }

    pub async fn add_credential_grant(
        &self,
        binding_id: &str,
        target_type: &str,
        target_id: Option<&str>,
        granted_by: Option<&str>,
    ) -> Result<serde_json::Value> {
        #[derive(Serialize)]
        struct GrantRequest<'a> {
            target_type: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            target_id: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            granted_by: Option<&'a str>,
        }

        let url = format!("{}/v1/credentials/{}/grants", self.base_url, binding_id);
        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&GrantRequest {
                target_type,
                target_id,
                granted_by,
            })
            .send()
            .await
            .context("Failed to add credential grant")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to add grant for credential '{binding_id}': {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse grant response")
    }

    pub async fn list_credential_grants(&self, binding_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/v1/credentials/{}/grants", self.base_url, binding_id);
        let response = self
            .request(reqwest::Method::GET, &url)
            .send()
            .await
            .context("Failed to list credential grants")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list grants for credential '{binding_id}': {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse grants response")
    }

    pub async fn revoke_credential_grant(&self, binding_id: &str, grant_id: &str) -> Result<()> {
        let url = format!(
            "{}/v1/credentials/{}/grants/{}",
            self.base_url, binding_id, grant_id
        );
        let response = self
            .request(reqwest::Method::DELETE, &url)
            .send()
            .await
            .context("Failed to revoke credential grant")?;

        if !response.status().is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "Failed to revoke grant '{grant_id}' from credential '{binding_id}': {err}"
            );
        }
        Ok(())
    }

    /// Stat a single file in a volume to get attachment-shaped metadata
    /// (`name`, `mime_type`, `size`). Backs the CLI's
    /// `--attachment <volume_id:path>` shorthand resolver.
    pub async fn stat_attachment_file(
        &self,
        volume_id: Uuid,
        path: &str,
    ) -> Result<AttachmentStatResponse> {
        let url = format!("{}/v1/volumes/{}/files/stat", self.base_url, volume_id);
        let response = self
            .request(reqwest::Method::GET, url)
            .query(&[("path", path)])
            .send()
            .await
            .context("Failed to stat attachment file")?;
        let status = response.status();
        if !status.is_success() {
            let err = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to stat {volume_id}:{path}: {status} {err}");
        }
        response
            .json()
            .await
            .context("Failed to parse stat response")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AttachmentStatResponse {
    pub name: String,
    pub mime_type: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecutionInfo {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub status: String,
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentInfo {
    pub id: Uuid,
    pub name: String,
    pub version: String,
    pub description: String,
    pub status: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkflowExecutionInfo {
    pub execution_id: Uuid,
    pub workflow_id: Uuid,
    #[serde(default)]
    pub workflow_name: Option<String>,
    pub status: String,
    #[serde(default)]
    pub current_state: Option<String>,
    /// The states running now; more than one while the run's branches run
    /// at once (AEGIS ADR-015, Update of 2026-12-19, `needs`).
    #[serde(default)]
    pub running_states: Vec<String>,
    /// The edge host the run was placed on; none for a run on the hosted
    /// servers.
    #[serde(default)]
    pub edge_id: Option<Uuid>,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub last_transition_at: Option<String>,
    #[serde(default)]
    pub temporal_workflow_id: Option<String>,
    #[serde(default)]
    pub temporal_run_id: Option<String>,
    #[serde(default)]
    pub blackboard: Option<Value>,
    #[serde(default)]
    pub state_outputs: Option<Value>,
    /// What the daemon answered the run without.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<LeftOut>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkflowLogEvent {
    pub execution_id: Uuid,
    #[serde(default)]
    pub workflow_id: Option<Uuid>,
    #[serde(default)]
    pub workflow_name: Option<String>,
    pub event_type: String,
    pub message: String,
    #[serde(default)]
    pub state_name: Option<String>,
    #[serde(default)]
    pub iteration_number: Option<u8>,
    pub timestamp: String,
    #[serde(default)]
    pub details: Value,
    #[serde(default)]
    pub temporal_workflow_id: Option<String>,
    #[serde(default)]
    pub temporal_run_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkflowLogOptions {
    pub transitions_only: bool,
    pub errors_only: bool,
    pub verbose: bool,
}

/// What the daemon left out of an answer: `fields`, for which a caller needs
/// the scope `needs`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct LeftOut {
    pub fields: Vec<String>,
    pub needs: String,
}

impl std::fmt::Display for LeftOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Left out: {} (needs the scope {})",
            self.fields.join(", "),
            self.needs
        )
    }
}

/// The events of a run that were asked for, and what they were read without.
#[derive(Debug, Clone)]
pub struct WorkflowLogs {
    pub events: Vec<WorkflowLogEvent>,
    pub left_out: Option<LeftOut>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowLogsResponse {
    events: Vec<WorkflowLogEvent>,
    #[serde(default)]
    left_out: Option<LeftOut>,
}

async fn stream_correlated_events(
    response: reqwest::Response,
    errors_only: bool,
    verbose: bool,
) -> Result<()> {
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Failed to read event stream chunk")?;
        let text = String::from_utf8_lossy(&chunk);

        for line in text.lines() {
            if let Some(json_str) = line.strip_prefix("data: ") {
                if let Ok(event) = serde_json::from_str::<CorrelatedActivityEvent>(json_str) {
                    if errors_only && !is_error_event(&event) {
                        continue;
                    }
                    print_event(&event, verbose);
                }
            }
        }
    }

    Ok(())
}

async fn stream_workflow_events(
    response: reqwest::Response,
    options: WorkflowLogOptions,
) -> Result<()> {
    let mut stream = response.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Failed to read workflow event stream chunk")?;
        let text = String::from_utf8_lossy(&chunk);

        for line in text.lines() {
            if let Some(json_str) = line.strip_prefix("data: ") {
                if let Ok(event) = serde_json::from_str::<WorkflowLogEvent>(json_str) {
                    if should_skip_workflow_event(&event, options) {
                        continue;
                    }
                    info!(
                        execution_id = %event.execution_id,
                        event_type = %event.event_type,
                        "{}",
                        format_workflow_log_event(&event, options.verbose).trim_end()
                    );
                }
            }
        }
    }

    Ok(())
}

fn should_skip_workflow_event(event: &WorkflowLogEvent, options: WorkflowLogOptions) -> bool {
    (options.transitions_only && !is_transition_workflow_event(event))
        || (options.errors_only && !is_error_workflow_event(event))
}

fn is_transition_workflow_event(event: &WorkflowLogEvent) -> bool {
    matches!(
        canonical_event_type(&event.event_type).as_str(),
        "workflow_execution_started"
            | "workflow_state_entered"
            | "workflow_state_exited"
            | "workflow_execution_completed"
            | "workflow_execution_failed"
            | "workflow_execution_cancelled"
    )
}

fn is_error_workflow_event(event: &WorkflowLogEvent) -> bool {
    matches!(
        canonical_event_type(&event.event_type).as_str(),
        "workflow_iteration_failed" | "workflow_execution_failed"
    )
}

pub(crate) fn format_workflow_log_event(event: &WorkflowLogEvent, verbose: bool) -> String {
    let mut output = format!("[{}] {}", event.timestamp, event.message);

    if let Some(iteration) = event.iteration_number {
        output.push_str(&format!(" (iteration {iteration})"));
    }

    if !verbose {
        output.push('\n');
        return output;
    }

    output.push('\n');
    if let Some(workflow_name) = &event.workflow_name {
        output.push_str(&format!("  Workflow:   {workflow_name}\n"));
    }
    if let Some(workflow_id) = event.workflow_id {
        output.push_str(&format!("  Workflow ID: {workflow_id}\n"));
    }
    output.push_str(&format!(
        "  Event:      {}\n",
        canonical_event_type(&event.event_type)
    ));
    if let Some(state_name) = &event.state_name {
        output.push_str(&format!("  State:      {state_name}\n"));
    }
    if let Some(iteration) = event.iteration_number {
        output.push_str(&format!("  Iteration:  {iteration}\n"));
    }
    if let Some(temporal_workflow_id) = &event.temporal_workflow_id {
        output.push_str(&format!("  Temporal workflow: {temporal_workflow_id}\n"));
    }
    if let Some(temporal_run_id) = &event.temporal_run_id {
        output.push_str(&format!("  Temporal run:      {temporal_run_id}\n"));
    }
    if event.details != Value::Null && !event.details.is_null() {
        let rendered = serde_json::to_string_pretty(&event.details)
            .unwrap_or_else(|_| event.details.to_string());
        output.push_str("  Details:\n");
        for line in rendered.lines() {
            output.push_str("    ");
            output.push_str(line);
            output.push('\n');
        }
    }

    output
}

fn is_error_event(event: &CorrelatedActivityEvent) -> bool {
    let event_type = canonical_event_type(&event.event_type);

    matches!(
        event_type.as_str(),
        "iteration_failed"
            | "execution_failed"
            | "execution_timed_out"
            | "workflow_iteration_failed"
            | "workflow_execution_failed"
            | "volume_mount_failed"
            | "volume_quota_exceeded"
            | "filesystem_policy_violation"
            | "path_traversal_blocked"
            | "quota_exceeded"
            | "unauthorized_volume_access"
            | "policy_violation"
            | "invocation_failed"
            | "policy_violation_blocked"
            | "server_failed"
            | "server_unhealthy"
            | "container_run_failed"
            | "image_pull_failed"
            | "classification_failed"
            | "stimulus_rejected"
            | "secret_access_denied"
            | "token_validation_failed"
            | "jwks_cache_refresh_failed"
            | "agent_failed"
    )
}

fn extract_iteration_error_message(event: &CorrelatedActivityEvent) -> String {
    if let Some(msg) = event
        .details
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        return msg.to_string();
    }

    if let Some(msg) = event
        .details
        .get("error")
        .and_then(Value::as_str)
        .or_else(|| event.details.get("reason").and_then(Value::as_str))
    {
        return msg.to_string();
    }

    if !event.message.is_empty() {
        return event.message.clone();
    }

    "Unknown error".to_string()
}

fn print_event(event: &CorrelatedActivityEvent, verbose: bool) {
    info!(
        event_type = %event.event_type,
        category = %event.category,
        "{}",
        format_event(event, verbose)
    );
}

fn format_event(event: &CorrelatedActivityEvent, verbose: bool) -> String {
    use colored::Colorize;

    let event_type = canonical_event_type(&event.event_type);
    let timestamp = event.timestamp.to_rfc3339();
    let header = format!("[{timestamp}]").dimmed().to_string();
    let category = format!("[{}]", event.category).dimmed().to_string();

    match event_type.as_str() {
        "console_output" => {
            let stream = event
                .details
                .get("stream")
                .and_then(Value::as_str)
                .unwrap_or("stdout");
            let content = event
                .details
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or(&event.message);
            let prefix = match stream {
                "stderr" => "[STDERR]".red().to_string(),
                "judge" => "[JUDGE]".magenta().bold().to_string(),
                _ => "[STDOUT]".cyan().to_string(),
            };
            format!("{prefix} {}", content.trim_end())
        }
        "llm_interaction" if verbose => {
            let model = event
                .details
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let prompt = event
                .details
                .get("prompt")
                .and_then(Value::as_str)
                .unwrap_or("");
            let response = event
                .details
                .get("response")
                .and_then(Value::as_str)
                .unwrap_or("");
            format!(
                "{header} {category} {} [{model}]\n{}\n{prompt}\n{}\n{response}\n{}",
                "LLM Interaction".purple().bold(),
                "PROMPT:".dimmed(),
                "RESPONSE:".dimmed(),
                "-".repeat(40).dimmed()
            )
        }
        "llm_interaction" => {
            let model = event
                .details
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            format!("{header} {category} {} [{model}]", "LLM".purple())
        }
        "iteration_failed" => {
            let error = extract_iteration_error_message(event);
            format!(
                "{header} {category} {}",
                format!("Iteration failed: {error}").red().bold()
            )
        }
        "execution_failed" | "execution_timed_out" => {
            format!("{header} {category} {}", event.message.red().bold())
        }
        "execution_completed" if !verbose => format!(
            "{header} {category} {}",
            "Execution completed".green().bold()
        ),
        _ if verbose => {
            let base = format!("{header} {category} {}", event.message);
            let pretty_details = format_details(&event.details);
            if pretty_details.is_empty() {
                base
            } else {
                format!("{base}\n{pretty_details}")
            }
        }
        _ => format!("{header} {category} {}", event.message),
    }
}

fn canonical_event_type(event_type: &str) -> String {
    if event_type.bytes().any(|byte| byte.is_ascii_uppercase()) {
        let mut canonical = String::with_capacity(event_type.len() + 4);
        for (index, ch) in event_type.chars().enumerate() {
            if ch.is_ascii_uppercase() {
                if index != 0 {
                    canonical.push('_');
                }
                canonical.push(ch.to_ascii_lowercase());
            } else {
                canonical.push(ch);
            }
        }
        canonical
    } else {
        event_type.to_string()
    }
}

fn format_details(details: &Value) -> String {
    match details {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        _ => serde_json::to_string_pretty(details).unwrap_or_default(),
    }
}

// ============================================================================
// Workflow Management Methods
// ============================================================================

impl DaemonClient {
    /// Deploy a workflow from a file with optional force overwrite.
    /// Deploy a workflow from a file with optional force overwrite and scope.
    pub async fn deploy_workflow_with_force_and_scope(
        &self,
        file: &std::path::Path,
        force: bool,
        scope: Option<&str>,
        acknowledged_warnings: &[String],
    ) -> Result<Vec<String>> {
        let workflow_yaml =
            std::fs::read_to_string(file).context("Failed to read workflow file")?;
        self.deploy_workflow_manifest_with_force_and_scope(
            &workflow_yaml,
            force,
            scope,
            acknowledged_warnings,
        )
        .await
    }

    /// Deploy a workflow from YAML content with optional force overwrite and
    /// scope. Answers what the registration warns of, one sentence each.
    pub async fn deploy_workflow_manifest_with_force_and_scope(
        &self,
        workflow_yaml: &str,
        force: bool,
        scope: Option<&str>,
        acknowledged_warnings: &[String],
    ) -> Result<Vec<String>> {
        let mut params = Vec::new();
        if force {
            params.push("force=true".to_string());
        }
        if let Some(s) = scope {
            params.push(format!("scope={s}"));
        }
        if !acknowledged_warnings.is_empty() {
            params.push(format!(
                "acknowledged_warnings={}",
                acknowledged_warnings.join(",")
            ));
        }
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        };
        let url = format!("{}/v1/workflows{query}", self.base_url);

        let response = self
            .request(reqwest::Method::POST, url)
            .header("Content-Type", "application/x-yaml")
            .body(workflow_yaml.to_string())
            .send()
            .await
            .context("Failed to deploy workflow")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to deploy workflow: {error_text}");
        }

        #[derive(Default, Deserialize)]
        struct Registered {
            #[serde(default)]
            warnings: Vec<String>,
        }
        // The workflow is registered by now, so an answer that lists no
        // warnings fails nothing.
        let registered: Registered = response.json().await.unwrap_or_default();
        Ok(registered.warnings)
    }

    /// Run a workflow
    pub async fn run_workflow(
        &self,
        name: &str,
        input: serde_json::Value,
        blackboard: Option<serde_json::Value>,
        version: Option<&str>,
        intent: Option<String>,
    ) -> Result<Uuid> {
        #[derive(Serialize)]
        struct RunRequest {
            input: serde_json::Value,
            #[serde(skip_serializing_if = "Option::is_none")]
            blackboard: Option<serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            intent: Option<String>,
        }

        let mut url = format!("{}/v1/workflows/{}/run", self.base_url, name);
        if let Some(ver) = version {
            url.push_str(&format!("?version={ver}"));
        }

        let response = self
            .request(reqwest::Method::POST, url)
            .json(&RunRequest {
                input,
                blackboard,
                intent,
            })
            .send()
            .await
            .context("Failed to run workflow")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to run workflow: {error_text}");
        }

        #[derive(Deserialize)]
        struct RunResponse {
            execution_id: Uuid,
        }

        let run_response: RunResponse = response
            .json()
            .await
            .context("Failed to parse run response")?;

        Ok(run_response.execution_id)
    }

    /// List all workflows
    pub async fn list_workflows(&self) -> Result<Vec<serde_json::Value>> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/workflows", self.base_url),
            )
            .send()
            .await
            .context("Failed to list workflows")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list workflows: {error_text}");
        }

        let list_response: WorkflowListResponse = response
            .json()
            .await
            .context("Failed to parse list response")?;

        let workflows = match list_response {
            WorkflowListResponse::Wrapped { workflows } => workflows,
            WorkflowListResponse::Bare(workflows) => workflows,
        };

        Ok(workflows)
    }

    /// List workflows with optional scope filter or visible-all mode.
    pub async fn list_workflows_with_scope(
        &self,
        scope: Option<&str>,
        visible: bool,
    ) -> Result<Vec<serde_json::Value>> {
        let mut params = Vec::new();
        if let Some(s) = scope {
            params.push(format!("scope={s}"));
        }
        if visible {
            params.push("visible=true".to_string());
        }
        let query = if params.is_empty() {
            String::new()
        } else {
            format!("?{}", params.join("&"))
        };
        let url = format!("{}/v1/workflows{query}", self.base_url);

        let response = self
            .request(reqwest::Method::GET, url)
            .send()
            .await
            .context("Failed to list workflows")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list workflows: {error_text}");
        }

        let list_response: WorkflowListResponse = response
            .json()
            .await
            .context("Failed to parse list response")?;

        let workflows = match list_response {
            WorkflowListResponse::Wrapped { workflows } => workflows,
            WorkflowListResponse::Bare(workflows) => workflows,
        };

        Ok(workflows)
    }

    /// Archive or unarchive one version of an agent or a workflow
    /// (`kind` is `agents` or `workflows`; AEGIS ADR-148): nothing is
    /// deleted.
    pub async fn set_status(
        &self,
        kind: &str,
        name: &str,
        version: Option<&str>,
        status: &str,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/v1/{kind}/{name}/status", self.base_url);
        let body = serde_json::json!({ "status": status, "version": version });
        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&body)
            .send()
            .await
            .context("Failed to change the status")?;
        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to change the status: {error_text}");
        }
        response
            .json()
            .await
            .context("Failed to parse the status change response")
    }

    /// Every version of the agent of that name the caller sees, any status.
    pub async fn agent_versions(&self, name: &str) -> Result<Vec<serde_json::Value>> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/agents?status=all", self.base_url),
            )
            .send()
            .await
            .context("Failed to list agents")?;
        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list agents: {error_text}");
        }
        let rows: Vec<serde_json::Value> = response
            .json()
            .await
            .context("Failed to parse agents response")?;
        Ok(rows
            .into_iter()
            .filter(|row| row.get("name").and_then(|n| n.as_str()) == Some(name))
            .collect())
    }

    /// Every version of the workflow of that name the caller sees, any
    /// status, newest first.
    pub async fn workflow_versions(&self, name: &str) -> Result<Vec<serde_json::Value>> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/workflows/{name}/versions", self.base_url),
            )
            .send()
            .await
            .context("Failed to list the workflow's versions")?;
        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to list the workflow's versions: {error_text}");
        }
        response
            .json()
            .await
            .context("Failed to parse the workflow's versions")
    }

    /// Change workflow scope (promote/demote).
    /// Change an agent's scope to `target_scope` (`global` or `tenant`),
    /// an operator's alone.
    pub async fn change_agent_scope(
        &self,
        agent_id: Uuid,
        target_scope: &str,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/v1/agents/{agent_id}/scope", self.base_url);
        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&serde_json::json!({ "target_scope": target_scope }))
            .send()
            .await
            .context("Failed to change agent scope")?;
        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to change agent scope: {error_text}");
        }
        response
            .json()
            .await
            .context("Failed to parse scope change response")
    }

    pub async fn change_workflow_scope(
        &self,
        name_or_id: &str,
        target_scope: &str,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/v1/workflows/{}/scope", self.base_url, name_or_id);
        let body = serde_json::json!({ "target_scope": target_scope });

        let response = self
            .request(reqwest::Method::POST, &url)
            .json(&body)
            .send()
            .await
            .context("Failed to change workflow scope")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to change workflow scope: {error_text}");
        }

        let result: serde_json::Value = response
            .json()
            .await
            .context("Failed to parse scope change response")?;

        Ok(result)
    }

    /// List workflow executions (paginated, newest first)
    pub async fn list_workflow_executions(
        &self,
        limit: usize,
        workflow_id: Option<uuid::Uuid>,
    ) -> Result<Vec<WorkflowExecutionInfo>> {
        let filter = workflow_id.map(|id| format!("&workflow_id={id}"));
        self.read_pages(
            "/v1/workflows/executions",
            filter.as_deref(),
            limit,
            "workflow executions",
        )
        .await
    }

    /// Describe a workflow (get YAML definition)
    pub async fn describe_workflow(&self, name: &str) -> Result<serde_json::Value> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/workflows/{}", self.base_url, name),
            )
            .send()
            .await
            .context("Failed to describe workflow")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to describe workflow: {error_text}");
        }

        let value = response
            .json::<serde_json::Value>()
            .await
            .context("Failed to parse workflow JSON")?;

        Ok(value)
    }

    pub async fn get_workflow_execution(
        &self,
        execution_id: Uuid,
    ) -> Result<WorkflowExecutionInfo> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!("{}/v1/workflows/executions/{}", self.base_url, execution_id),
            )
            .send()
            .await
            .context("Failed to get workflow execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to get workflow execution: {error_text}");
        }

        response
            .json()
            .await
            .context("Failed to parse workflow execution response")
    }

    pub async fn signal_workflow_execution(
        &self,
        execution_id: Uuid,
        response_text: &str,
    ) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::POST,
                format!(
                    "{}/v1/workflows/executions/{}/signal",
                    self.base_url, execution_id
                ),
            )
            .json(&serde_json::json!({ "response": response_text }))
            .send()
            .await
            .context("Failed to signal workflow execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to signal workflow execution: {error_text}");
        }

        Ok(())
    }

    pub async fn cancel_workflow_execution(&self, execution_id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::POST,
                format!(
                    "{}/v1/workflows/executions/{}/cancel",
                    self.base_url, execution_id
                ),
            )
            .send()
            .await
            .context("Failed to cancel workflow execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to cancel workflow execution: {error_text}");
        }

        Ok(())
    }

    pub async fn remove_workflow_execution(&self, execution_id: Uuid) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::DELETE,
                format!("{}/v1/workflows/executions/{}", self.base_url, execution_id),
            )
            .send()
            .await
            .context("Failed to remove workflow execution")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to remove workflow execution: {error_text}");
        }

        Ok(())
    }

    pub async fn stream_workflow_logs(
        &self,
        execution_id: Uuid,
        options: WorkflowLogOptions,
    ) -> Result<()> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!(
                    "{}/v1/workflows/executions/{}/logs/stream",
                    self.base_url, execution_id
                ),
            )
            .send()
            .await
            .context("Failed to connect to workflow log stream")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to stream workflow logs: {error_text}");
        }

        stream_workflow_events(response, options).await
    }

    pub async fn get_workflow_logs(
        &self,
        execution_id: Uuid,
        options: WorkflowLogOptions,
    ) -> Result<WorkflowLogs> {
        let response = self
            .request(
                reqwest::Method::GET,
                format!(
                    "{}/v1/workflows/executions/{}/logs",
                    self.base_url, execution_id
                ),
            )
            .send()
            .await
            .context("Failed to get workflow logs")?;

        if !response.status().is_success() {
            let error_text = response.text().await.unwrap_or_default();
            anyhow::bail!("Failed to get workflow logs: {error_text}");
        }

        let payload: WorkflowLogsResponse = response
            .json()
            .await
            .context("Failed to parse workflow logs response")?;

        Ok(WorkflowLogs {
            events: payload
                .events
                .into_iter()
                .filter(|event| !should_skip_workflow_event(event, options))
                .collect(),
            left_out: payload.left_out,
        })
    }
}

#[cfg(test)]
#[path = "client_left_out_tests.rs"]
mod client_left_out_tests;

#[cfg(test)]
mod debug_tests {
    type SeenAuth = std::sync::Arc<std::sync::Mutex<Option<(String, Option<String>)>>>;

    async fn record_auth(
        axum::extract::State(seen): axum::extract::State<SeenAuth>,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<serde_json::Value> {
        *seen.lock().unwrap() = Some((
            uri.path().to_string(),
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        ));
        axum::Json(serde_json::json!([]))
    }

    /// A request from the daemon client carries the auth key, exactly as
    /// given, as its bearer token.
    #[tokio::test]
    async fn daemon_client_sends_the_auth_key_as_given() {
        let seen: SeenAuth = Default::default();
        let app = axum::Router::new()
            .route("/v1/agents", axum::routing::get(record_auth))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = super::DaemonClient::new("127.0.0.1", addr.port())
            .unwrap()
            .with_auth("Mk7-daemon-client-bearer-marker".to_string());

        client.list_agents().await.expect("served");

        let (path, auth) = seen.lock().unwrap().clone().expect("the request arrived");
        assert_eq!(path, "/v1/agents");
        assert_eq!(
            auth.as_deref(),
            Some("Bearer Mk7-daemon-client-bearer-marker"),
            "the daemon client presented a different bearer token than the key given"
        );
    }

    type SeenTenant = std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>;

    async fn record_tenant(
        axum::extract::State(seen): axum::extract::State<SeenTenant>,
        headers: axum::http::HeaderMap,
    ) -> axum::Json<serde_json::Value> {
        seen.lock().unwrap().push(
            headers
                .get("x-tenant-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        );
        axum::Json(serde_json::json!([]))
    }

    /// In a team workspace every call names the team's tenant as
    /// `X-Tenant-Id` (decision D5); in the person's own, none.
    #[tokio::test]
    async fn daemon_client_names_the_team_workspace_on_every_call() {
        let seen: SeenTenant = Default::default();
        let app = axum::Router::new()
            .route("/v1/agents", axum::routing::get(record_tenant))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let team = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
        for tenant in [
            Some(team.to_string()),
            None,
            Some("u-not-a-team".to_string()),
        ] {
            super::DaemonClient::new("127.0.0.1", addr.port())
                .unwrap()
                .with_auth("k".to_string())
                .with_tenant(tenant)
                .list_agents()
                .await
                .expect("served");
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some(team.to_string()), None, None],
            "the team workspace was not named, or a value that is not a team's was sent"
        );
    }

    /// Two of five executions a page, each page but the last naming where
    /// the next begins, as a server whose highest page is two answers.
    async fn two_a_page(
        axum::extract::Query(query): axum::extract::Query<
            std::collections::HashMap<String, String>,
        >,
    ) -> (axum::http::HeaderMap, axum::Json<serde_json::Value>) {
        let asked = |name: &str| query.get(name).and_then(|v| v.parse::<usize>().ok());
        let offset = asked("offset").unwrap_or(0);
        let limit = asked("limit").unwrap_or(20).min(2);
        let end = (offset + limit).min(5);
        let mut headers = axum::http::HeaderMap::new();
        if end < 5 {
            headers.insert("x-next-offset", axum::http::HeaderValue::from(end));
        }
        let rows: Vec<serde_json::Value> = (offset..end)
            .map(|at| {
                serde_json::json!({
                    "id": uuid::Uuid::from_u128(at as u128),
                    "agent_id": uuid::Uuid::nil(),
                    "status": "Completed",
                })
            })
            .collect();
        (headers, axum::Json(serde_json::Value::Array(rows)))
    }

    /// A list is read page by page until it holds the rows asked for, or
    /// the server names no next page: a server's highest page cuts nothing
    /// off unsaid.
    #[tokio::test]
    async fn a_list_is_read_page_by_page_to_the_rows_asked_for() {
        let app = axum::Router::new().route("/v1/executions", axum::routing::get(two_a_page));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = super::DaemonClient::new("127.0.0.1", addr.port()).unwrap();
        for (limit, expected) in [(1, 0..1), (3, 0..3), (50, 0..5)] {
            let rows = client.list_executions(None, limit).await.expect("served");
            let ids: Vec<u128> = rows.iter().map(|row| row.id.as_u128()).collect();
            assert_eq!(ids, expected.collect::<Vec<u128>>(), "limit {limit}");
        }
    }

    /// zaru ITEM-2566: what a registration warns of reaches the person who
    /// deployed the workflow.
    #[tokio::test]
    async fn a_deploy_answers_what_its_registration_warns_of() {
        async fn registered() -> axum::Json<serde_json::Value> {
            axum::Json(serde_json::json!({
                "name": "site-check",
                "status": "registered",
                "warnings": ["BEAT (alerts.heartbeat): no tree"],
            }))
        }
        let app = axum::Router::new().route("/v1/workflows", axum::routing::post(registered));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let warnings = super::DaemonClient::new("127.0.0.1", addr.port())
            .unwrap()
            .deploy_workflow_manifest_with_force_and_scope("kind: Workflow", false, None, &[])
            .await
            .expect("deployed");
        assert_eq!(warnings, ["BEAT (alerts.heartbeat): no tree"]);
    }

    #[test]
    fn daemon_client_debug_does_not_print_the_auth_key() {
        let client = super::DaemonClient::new("localhost", 8088)
            .unwrap()
            .with_auth("Mk7-daemon-client-key-marker".to_string());
        let printed = format!("{client:?}");
        assert!(
            !printed.contains("Mk7-daemon-client-key-marker"),
            "DaemonClient's Debug printed its auth key: {printed}"
        );
        assert!(
            printed.contains("localhost"),
            "Debug lost the base URL: {printed}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        extract_iteration_error_message, format_event, is_error_event, CorrelatedActivityEvent,
        WorkflowListResponse,
    };
    use chrono::Utc;
    use serde_json::{json, Value};
    use uuid::Uuid;

    /// A REST call carries the signed-in person's token as `Authorization:
    /// Bearer` and nothing of a SEAL session: no signed envelope, here no
    /// body at all (ADR-093 SD6).
    #[tokio::test]
    async fn a_rest_call_carries_the_token_as_bearer_and_no_envelope() {
        type Seen =
            std::sync::Arc<std::sync::Mutex<Option<(axum::http::HeaderMap, axum::body::Bytes)>>>;
        async fn agents(
            axum::extract::State(seen): axum::extract::State<Seen>,
            headers: axum::http::HeaderMap,
            body: axum::body::Bytes,
        ) -> axum::Json<Value> {
            *seen.lock().unwrap() = Some((headers, body));
            axum::Json(json!([]))
        }
        let seen: Seen = Default::default();
        let app = axum::Router::new()
            .route("/v1/agents", axum::routing::get(agents))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        super::DaemonClient::new("127.0.0.1", port)
            .unwrap()
            .with_auth("a-persons-token".to_string())
            .list_agents()
            .await
            .expect("the list is answered");

        let (headers, body) = seen.lock().unwrap().take().expect("the request arrived");
        assert_eq!(headers["authorization"], "Bearer a-persons-token");
        assert!(body.is_empty(), "{body:?}");
        assert!(
            !headers.keys().any(|name| name.as_str().contains("seal")),
            "{headers:?}"
        );
    }

    #[test]
    fn test_error_object_with_message_precedence() {
        let event = CorrelatedActivityEvent {
            event_type: "IterationFailed".to_string(),
            category: "execution".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: Some(1),
            stage: None,
            message: "top-level error".to_string(),
            details: json!({
                "error": {
                    "message": "object message",
                    "code": "SOME_CODE"
                }
            }),
        };

        let msg = extract_iteration_error_message(&event);
        assert_eq!(msg, "object message");
    }

    #[test]
    fn test_error_string_in_data_precedence() {
        let event = CorrelatedActivityEvent {
            event_type: "IterationFailed".to_string(),
            category: "execution".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: Some(1),
            stage: None,
            message: "top-level error".to_string(),
            details: json!({
                "error": "data error string"
            }),
        };

        let msg = extract_iteration_error_message(&event);
        assert_eq!(msg, "data error string");
    }

    #[test]
    fn test_error_string_top_level_precedence() {
        let event = CorrelatedActivityEvent {
            event_type: "IterationFailed".to_string(),
            category: "execution".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: Some(1),
            stage: None,
            message: "top-level error".to_string(),
            details: json!({}),
        };

        let msg = extract_iteration_error_message(&event);
        assert_eq!(msg, "top-level error");
    }

    #[test]
    fn test_error_fallback_unknown() {
        let event = CorrelatedActivityEvent {
            event_type: "IterationFailed".to_string(),
            category: "execution".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: Some(1),
            stage: None,
            message: String::new(),
            details: json!({
                "error": {
                    "not_message": "no message field here"
                }
            }),
        };

        let msg = extract_iteration_error_message(&event);
        assert_eq!(msg, "Unknown error");
    }

    #[test]
    fn detects_backend_failures_as_errors() {
        let event = CorrelatedActivityEvent {
            event_type: "FilesystemPolicyViolation".to_string(),
            category: "storage".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: None,
            stage: None,
            message: "Filesystem policy violation".to_string(),
            details: json!({}),
        };

        assert!(is_error_event(&event));
    }

    #[test]
    fn verbose_output_includes_structured_details() {
        let event = CorrelatedActivityEvent {
            event_type: "PolicyViolation".to_string(),
            category: "mcp".to_string(),
            timestamp: Utc::now(),
            execution_id: None,
            agent_id: None,
            iteration: None,
            stage: Some("fs.write".to_string()),
            message: "Tool policy violation blocked: fs.write".to_string(),
            details: json!({
                "tool_name": "fs.write",
                "details": "attempted to write outside workspace"
            }),
        };

        let rendered = format_event(&event, true);
        assert!(rendered.contains("Tool policy violation blocked: fs.write"));
        assert!(rendered.contains("\"tool_name\": \"fs.write\""));
    }

    #[test]
    fn parses_typed_correlated_activity_event() {
        let payload = json!({
            "event_type": "ContainerRunFailed",
            "category": "container_run",
            "timestamp": Utc::now(),
            "execution_id": Uuid::nil(),
            "agent_id": Value::Null,
            "iteration": Value::Null,
            "stage": "BUILD",
            "message": "Container step failed: Compile",
            "details": { "step_name": "Compile" }
        })
        .to_string();

        let parsed: CorrelatedActivityEvent = serde_json::from_str(&payload).expect("must parse");
        assert_eq!(parsed.event_type, "ContainerRunFailed");
        assert_eq!(parsed.category, "container_run");
        assert_eq!(parsed.stage.as_deref(), Some("BUILD"));
    }

    #[test]
    fn parses_wrapped_workflow_list_response() {
        let payload = r#"{"workflows":[{"name":"alpha"}]}"#;
        let parsed: WorkflowListResponse = serde_json::from_str(payload).expect("must parse");

        match parsed {
            WorkflowListResponse::Wrapped { workflows } => assert_eq!(workflows.len(), 1),
            WorkflowListResponse::Bare(_) => panic!("expected wrapped workflow list"),
        }
    }

    #[test]
    fn parses_bare_workflow_list_response() {
        let payload = r#"[{"name":"alpha"}]"#;
        let parsed: WorkflowListResponse = serde_json::from_str(payload).expect("must parse");

        match parsed {
            WorkflowListResponse::Bare(workflows) => assert_eq!(workflows.len(), 1),
            WorkflowListResponse::Wrapped { .. } => panic!("expected bare workflow list"),
        }
    }

    #[test]
    fn parses_empty_bare_workflow_list_response() {
        let payload = "[]";
        let parsed: WorkflowListResponse = serde_json::from_str(payload).expect("must parse");

        match parsed {
            WorkflowListResponse::Bare(workflows) => assert_eq!(workflows.len(), 0),
            WorkflowListResponse::Wrapped { .. } => panic!("expected bare workflow list"),
        }
    }
}
