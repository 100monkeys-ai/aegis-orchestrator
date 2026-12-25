// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A build host's image builds (AEGIS ADR-174)
//!
//! The ports [`RunImageBuildUseCase`](crate::application::run_image_build::RunImageBuildUseCase)
//! runs an `image.build` state through, as a build host's daemon wires them:
//! - [`NodeImageEngine`]: the node's own container engine, through its build
//!   API, which builds daemonless inside the engine's user namespace (D1);
//!   it reports itself rootless or not, is never told to pull a tag (D4),
//!   attaches the build's `RUN` containers to no network or to the run's
//!   step network at the build's own address (D5), and pushes only what it
//!   is asked to (D6);
//! - [`RecordedRunStates`]: the state the worker names, read against the
//!   run's registered workflow;
//! - [`RegisteredPublishBindings`]: the publish binding of the Carbon tree
//!   whose pipeline run the build is, for a trunk or cut run a workload
//!   started, with its push credential read from the workspace's secrets and
//!   the run's archive commit as a source tag (D6, Update of 2026-12-22);
//! - [`NoPublishBindings`]: a node with no database, where no run carries a
//!   publish binding, so nothing is pushed and the output is the image's
//!   content address (D6);
//! - [`NoStepNetworks`]: a node with no network layer, where only a build
//!   with no network runs (D5);
//! - [`LoggedBuildMinutes`]: each build's minutes, logged for its tenant
//!   and run (D7).
//!
//! The source is the run's tree as its start materialized it, read by the
//! tool invocation service's `BuildSources` (D3).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::models::{ContainerCreateBody, HostConfig, NetworkingConfig};
use bollard::query_parameters::{
    BuildImageOptions, BuildImageOptionsBuilder, CreateContainerOptions, CreateImageOptionsBuilder,
    InspectContainerOptions, InspectImageOptions, PushImageOptionsBuilder, RemoveContainerOptions,
    RemoveImageOptionsBuilder, StartContainerOptions, TagImageOptionsBuilder,
};
use bollard::Docker;
use futures::StreamExt;
use serde_json::Value;

use crate::application::run_container_step::StepNetworks;
use crate::application::run_image_build::{
    BuildMinutes, BuildNetwork, EngineBuild, EngineBuildResult, ImageEngine, PublishBinding,
    PublishBindings, RunStates,
};
use crate::domain::execution::ExecutionId;
use crate::domain::execution_token::CARBON_PIPELINE_INPUT_KEY;
use crate::domain::image_build::EngineMode;
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::proposed_run::is_proposed;
use crate::domain::publish_binding::{
    choose_publish_binding, PublishBindingRepository, RunArchiveRenders, PASSWORD_FIELD,
    USERNAME_FIELD,
};
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::runtime::RunEndpoint;
use crate::domain::secrets::AccessContext;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{StateKind, StateName, Workflow};
use crate::domain::workspace_secrets::SecretRef;
use crate::infrastructure::network_layer::endpoint_settings;
use crate::infrastructure::secrets_manager::SecretsManager;

/// The name a build file outside its build context is sent under, inside
/// the context the engine receives.
pub const OUTSIDE_BUILD_FILE: &str = ".aegis-build-file";

/// How the engine runs, from the security options it reports: rootless
/// only when one of them says so.
pub fn engine_mode(security_options: Option<&[String]>) -> EngineMode {
    if security_options
        .unwrap_or_default()
        .iter()
        .any(|option| option.contains("rootless"))
    {
        EngineMode::Rootless
    } else {
        EngineMode::Rootful
    }
}

/// The engine's build options for `build`, whose build file is `dockerfile`
/// inside the archived context: tagged with the name the run owns, its
/// `RUN` containers on no network or through the network layer's proxy, and
/// never told to pull. `networkmode` holds one of Podman's own words, for it
/// reads any other, `none` and a network's name among them, as its default;
/// an engine that is not Podman knows no network of that name and fails the
/// build. Where they are attached is `network_query`'s.
pub fn build_options(build: &EngineBuild, dockerfile: &str) -> BuildImageOptions {
    let network = match &build.network {
        BuildNetwork::None => "NetworkDisabled",
        BuildNetwork::Step(_) => "NetworkEnabled",
    };
    let mut args: HashMap<String, String> = build
        .build_args
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    // A networked build's `RUN` containers send through the network layer's
    // proxy (AEGIS ADR-174 D5, ADR-169 D9), named in the proxy build args
    // every engine gives `RUN` with no `ARG`, unless the state names its own.
    if let BuildNetwork::Step(endpoint) = &build.network {
        let proxy = format!(
            "http://{}:{}",
            endpoint.nal_address,
            crate::infrastructure::network_layer::nal::PROXY_PORT
        );
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            args.entry(key.to_string()).or_insert_with(|| proxy.clone());
        }
    }
    let mut options = BuildImageOptionsBuilder::new()
        .dockerfile(dockerfile)
        .t(&build.tag)
        .rm(true)
        .forcerm(true)
        .networkmode(network)
        .platform(&build.platforms.join(","))
        .buildargs(&args);
    if let Some(target) = &build.target {
        options = options.target(target);
    }
    options.build()
}

/// What Podman's build API takes and [`BuildImageOptions`] cannot say, as a
/// query (D5): the network namespace of the build's `RUN` containers, a new
/// one with nothing in it or the one `held` names, and with it the network
/// layer as their DNS server. A build that names no namespace has the
/// host's.
fn network_query(held: Option<&HeldNamespace>) -> String {
    let mut namespace = serde_json::json!({"Name": "network", "Host": false});
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some(held) = held {
        namespace["Path"] = Value::from(held.path.as_str());
        let servers = serde_json::json!([held.nal_address.to_string()]);
        query.append_pair("dnsservers", &servers.to_string());
    }
    query.append_pair("nsoptions", &Value::from(vec![namespace]).to_string());
    query.finish()
}

/// `request` with `query` joined to its own.
fn with_query<B>(mut request: hyper::Request<B>, query: &str) -> hyper::Request<B> {
    let mut parts = request.uri().clone().into_parts();
    let own = parts
        .path_and_query
        .as_ref()
        .map_or("/", |own| own.as_str());
    let separator = if own.contains('?') { '&' } else { '?' };
    let joined = format!("{own}{separator}{query}");
    parts.path_and_query = Some(joined.parse().expect("an encoded query is a valid one"));
    *request.uri_mut() = hyper::Uri::from_parts(parts).expect("only the query has changed");
    request
}

/// The manifest digest a registry's push status names (`<tag>: digest:
/// sha256:<64 hex> size: <n>`), as `sha256:<64 hex>`.
pub fn pushed_digest(status: &str) -> Option<String> {
    const MARK: &str = "digest: sha256:";
    let at = status.find(MARK)? + MARK.len();
    let hex: String = status[at..]
        .chars()
        .take_while(char::is_ascii_hexdigit)
        .collect();
    (hex.len() == 64).then(|| format!("sha256:{hex}"))
}

/// The build context as the engine's build API takes it: a tar of
/// `context_dir` with its symbolic links kept as links, and the name of the
/// build file `file` in it: its path inside the context, or
/// [`OUTSIDE_BUILD_FILE`] when it lies outside and is added there.
pub fn context_archive(context_dir: &Path, file: &Path) -> std::io::Result<(Vec<u8>, String)> {
    let mut archive = tar::Builder::new(Vec::new());
    archive.follow_symlinks(false);
    archive.append_dir_all("", context_dir)?;
    let dockerfile = match file.strip_prefix(context_dir) {
        Ok(inside) => inside.to_string_lossy().into_owned(),
        Err(_) => {
            archive.append_path_with_name(file, OUTSIDE_BUILD_FILE)?;
            OUTSIDE_BUILD_FILE.to_string()
        }
    };
    Ok((archive.into_inner()?, dockerfile))
}

/// The node's image store, read for the tags of an image a step or a
/// service names (aegis-architecture ITEM-287): a run's own build carries
/// `localhost/aegis-run/<run>/<state>`.
pub struct DockerLocalImages {
    docker: Docker,
}

impl DockerLocalImages {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
    }
}

#[async_trait]
impl crate::domain::image_build::LocalImages for DockerLocalImages {
    async fn tags_of(&self, reference: &str) -> Result<Option<Vec<String>>, String> {
        match self
            .docker
            .inspect_image(reference, None::<InspectImageOptions>)
            .await
        {
            Ok(image) => Ok(Some(image.repo_tags.unwrap_or_default())),
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The node's own container engine, reached through its API socket (D1).
/// A rootless Podman builds through Buildah inside its user namespace, with
/// no build daemon of its own.
pub struct NodeImageEngine {
    docker: Docker,
    /// The image whose `sleep` holds a networked build's namespace.
    holder_image: String,
}

/// How long a build with no timeout may have its namespace.
const UNBOUNDED_HOLD: Duration = Duration::from_secs(24 * 3600);

/// How long past its build's timeout a namespace is held.
const HOLD_MARGIN: Duration = Duration::from_secs(60);

/// A network namespace on a run's step network, at the build's address, held
/// by a container that only sleeps. A rootless Buildah joins no network by
/// name, but it does join a namespace by its path (D5).
struct HeldNamespace {
    docker: Docker,
    /// The holder's id, until it is removed.
    holder: Option<String>,
    path: String,
    nal_address: std::net::Ipv4Addr,
}

impl HeldNamespace {
    /// Remove the holder, and its namespace with it.
    async fn release(mut self) {
        if let Some(holder) = self.holder.take() {
            remove_holder(&self.docker, &holder).await;
        }
    }
}

impl Drop for HeldNamespace {
    /// A build whose caller went away releases its namespace too.
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take() {
            let docker = self.docker.clone();
            tokio::spawn(async move { remove_holder(&docker, &holder).await });
        }
    }
}

async fn remove_holder(docker: &Docker, holder: &str) {
    let options = RemoveContainerOptions {
        force: true,
        ..Default::default()
    };
    if let Err(e) = docker.remove_container(holder, Some(options)).await {
        tracing::warn!(holder, error = %e, "a build's network namespace was not removed");
    }
}

impl NodeImageEngine {
    pub fn new(docker: Docker, holder_image: impl Into<String>) -> Self {
        Self {
            docker,
            holder_image: holder_image.into(),
        }
    }

    /// Hold a namespace at `endpoint` for a build of at most `timeout`. The
    /// holder has no capability and ends by itself past that time, so one
    /// this process could not remove does not stay.
    async fn hold(
        &self,
        endpoint: &RunEndpoint,
        timeout: Option<Duration>,
    ) -> Result<HeldNamespace, String> {
        let limit = timeout.unwrap_or(UNBOUNDED_HOLD) + HOLD_MARGIN;
        let body = ContainerCreateBody {
            image: Some(self.holder_image.clone()),
            entrypoint: Some(vec!["sleep".to_string(), limit.as_secs().to_string()]),
            cmd: Some(Vec::new()),
            user: Some("65534:65534".to_string()),
            host_config: Some(HostConfig {
                network_mode: Some(endpoint.network.clone()),
                privileged: Some(false),
                cap_drop: Some(vec!["ALL".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                readonly_rootfs: Some(true),
                auto_remove: Some(true),
                ..Default::default()
            }),
            networking_config: Some(NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    endpoint.network.clone(),
                    endpoint_settings(Some(endpoint.address)),
                )])),
            }),
            ..Default::default()
        };
        let docker = &self.docker;
        let create = || docker.create_container(None::<CreateContainerOptions>, body.clone());
        let created = match create().await {
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                self.pull_holder().await?;
                create().await
            }
            created => created,
        };
        let id = created
            .map_err(|e| format!("its holder ({}): {e}", self.holder_image))?
            .id;
        let mut held = HeldNamespace {
            docker: docker.clone(),
            holder: Some(id.clone()),
            path: String::new(),
            nal_address: endpoint.nal_address,
        };
        let path = async {
            docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .map_err(|e| format!("its holder did not start: {e}"))?;
            docker
                .inspect_container(&id, None::<InspectContainerOptions>)
                .await
                .map_err(|e| format!("its holder could not be read: {e}"))?
                .network_settings
                .and_then(|settings| settings.sandbox_key)
                .filter(|path| path.starts_with('/'))
                .ok_or_else(|| "the engine names no network namespace for its holder".to_string())
        }
        .await;
        match path {
            Ok(path) => {
                held.path = path;
                Ok(held)
            }
            Err(e) => {
                held.release().await;
                Err(e)
            }
        }
    }

    /// Pull the holder's image, on a node that does not have it yet.
    async fn pull_holder(&self) -> Result<(), String> {
        let options = CreateImageOptionsBuilder::new()
            .from_image(&self.holder_image)
            .build();
        let mut stream = Box::pin(self.docker.create_image(Some(options), None, None));
        while let Some(item) = stream.next().await {
            item.map_err(|e| format!("its holder's image {}: {e}", self.holder_image))?;
        }
        Ok(())
    }

    /// Remove `tag`'s image, as a build stopped at its timeout leaves it.
    async fn remove(&self, tag: &str) {
        let options = RemoveImageOptionsBuilder::new().force(true).build();
        if let Err(e) = self.docker.remove_image(tag, Some(options), None).await {
            tracing::debug!(tag, error = %e, "a timed-out build left no image to remove");
        }
    }
}

#[async_trait]
impl ImageEngine for NodeImageEngine {
    async fn mode(&self) -> Result<EngineMode, String> {
        let info = self.docker.info().await.map_err(|e| e.to_string())?;
        Ok(engine_mode(info.security_options.as_deref()))
    }

    async fn build(&self, build: EngineBuild) -> EngineBuildResult {
        let held = match &build.network {
            BuildNetwork::None => None,
            BuildNetwork::Step(endpoint) => match self.hold(endpoint, build.timeout).await {
                Ok(held) => Some(held),
                Err(e) => {
                    let log = format!("the build's network could not be made: {e}\n");
                    return EngineBuildResult::Failed { log };
                }
            },
        };
        let query = network_query(held.as_ref());
        let result = self.build_in(build, query).await;
        // Its address is another container's once the build is answered.
        if let Some(held) = held {
            held.release().await;
        }
        result
    }

    async fn push(
        &self,
        image_id: &str,
        reference: &str,
        binding: &PublishBinding,
    ) -> Result<String, String> {
        let credentials = || DockerCredentials {
            username: Some(binding.username.clone()),
            password: Some(binding.password.clone()),
            serveraddress: Some(binding.registry.clone()),
            ..Default::default()
        };
        let tag = format!("sha256-{}", image_id.trim_start_matches("sha256:"));
        let digest = self
            .push_tag(image_id, reference, &tag, credentials())
            .await?;
        // ADR-174 D6, Update of 2026-12-22: the run's archive commit, as
        // GitHub's pushes tag the commit they built. The output stays named
        // by the digest.
        if let Some(source_tag) = &binding.source_tag {
            self.push_tag(image_id, reference, source_tag, credentials())
                .await?;
        }
        Ok(digest)
    }
}

impl NodeImageEngine {
    /// Run `build`, with `query` joined to the engine's build request.
    async fn build_in(&self, build: EngineBuild, query: String) -> EngineBuildResult {
        let (context_dir, file) = (build.context_dir.clone(), build.file.clone());
        let archiving = tokio::task::spawn_blocking(move || context_archive(&context_dir, &file));
        let archived = match archiving.await {
            Ok(archived) => archived.map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        let (archive, dockerfile) = match archived {
            Ok(archived) => archived,
            Err(e) => {
                let log = format!("the build context could not be archived: {e}\n");
                return EngineBuildResult::Failed { log };
            }
        };
        let options = build_options(&build, &dockerfile);
        let docker = &self.docker;
        // Only this request is sent through `builder`.
        let builder = docker
            .clone()
            .with_request_modifier(move |request| with_query(request, &query));
        let mut log = String::new();
        let building = async {
            let body = Some(bollard::body_full(archive.into()));
            let mut stream = Box::pin(builder.build_image(options, None, body));
            while let Some(item) = stream.next().await {
                match item {
                    Ok(info) => {
                        if let Some(text) = info.stream {
                            log.push_str(&text);
                        }
                        if let Some(detail) = info.error_detail {
                            log.push_str(&detail.message.unwrap_or_default());
                            log.push('\n');
                            return false;
                        }
                    }
                    Err(e) => {
                        log.push_str(&format!("{e}\n"));
                        return false;
                    }
                }
            }
            true
        };
        let finished = match build.timeout {
            Some(limit) => tokio::time::timeout(limit, building).await.ok(),
            None => Some(building.await),
        };
        match finished {
            None => {
                self.remove(&build.tag).await;
                return EngineBuildResult::TimedOut { log };
            }
            Some(false) => return EngineBuildResult::Failed { log },
            Some(true) => {}
        }
        let options = None::<InspectImageOptions>;
        let id = match docker.inspect_image(&build.tag, options).await {
            Ok(image) => image.id,
            Err(e) => {
                log.push_str(&format!("the built image could not be read: {e}\n"));
                return EngineBuildResult::Failed { log };
            }
        };
        let Some(id) = id else {
            log.push_str("the engine names no id for the image it built\n");
            return EngineBuildResult::Failed { log };
        };
        let image_id = format!("sha256:{}", id.trim_start_matches("sha256:"));
        EngineBuildResult::Built { image_id, log }
    }

    /// Name `image_id` `reference:tag` and push that tag with
    /// `credentials`; answers the manifest digest the registry reported.
    async fn push_tag(
        &self,
        image_id: &str,
        reference: &str,
        tag: &str,
        credentials: DockerCredentials,
    ) -> Result<String, String> {
        let options = TagImageOptionsBuilder::new()
            .repo(reference)
            .tag(tag)
            .build();
        let docker = &self.docker;
        docker
            .tag_image(image_id, Some(options))
            .await
            .map_err(|e| format!("{image_id} could not be named {reference}:{tag}: {e}"))?;
        let options = PushImageOptionsBuilder::new().tag(tag).build();
        let pushing = docker.push_image(reference, Some(options), Some(credentials));
        let mut stream = Box::pin(pushing);
        let mut digest = None;
        while let Some(item) = stream.next().await {
            let info = item.map_err(|e| e.to_string())?;
            if let Some(detail) = info.error_detail {
                return Err(detail.message.unwrap_or_default());
            }
            if let Some(found) = info.status.as_deref().and_then(pushed_digest) {
                digest = Some(found);
            }
        }
        digest.ok_or_else(|| format!("the push of {reference}:{tag} answered no digest"))
    }
}

/// Whether `state` is an image.build state of `workflow`: `Ok`, or the
/// sentence the build is refused with.
pub fn image_build_state_of(workflow: &Workflow, state: &StateName) -> Result<(), String> {
    match workflow.get_state(state) {
        Some(found) if matches!(found.kind, StateKind::ImageBuild { .. }) => Ok(()),
        Some(_) => Err(format!(
            "state {state} of this run's workflow is not an ImageBuild state"
        )),
        None => Err(format!("this run's workflow has no state {state}")),
    }
}

/// The state the worker names, read against the run's own record and the
/// workflow version it was started with.
pub struct RecordedRunStates {
    executions: Arc<dyn WorkflowExecutionRepository>,
    workflows: Arc<dyn WorkflowRepository>,
}

impl RecordedRunStates {
    pub fn new(
        executions: Arc<dyn WorkflowExecutionRepository>,
        workflows: Arc<dyn WorkflowRepository>,
    ) -> Self {
        Self {
            executions,
            workflows,
        }
    }
}

#[async_trait]
impl RunStates for RecordedRunStates {
    async fn image_build_state(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<(), String> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| format!("workflow execution {run} could not be read: {e}"))?
            .ok_or_else(|| format!("workflow execution {run} has no record"))?;
        let workflow = self
            .workflows
            .find_by_id_for_tenant(tenant_id, execution.workflow_id)
            .await
            .map_err(|e| format!("the workflow of execution {run} could not be read: {e}"))?
            .ok_or_else(|| format!("the workflow of execution {run} has no record"))?;
        image_build_state_of(&workflow, state)
    }
}

/// A node with no database keeps no publish binding: nothing is pushed,
/// and the output is the image's content address on the build host (D6).
pub struct NoPublishBindings;

#[async_trait]
impl PublishBindings for NoPublishBindings {
    async fn binding_for(
        &self,
        _tenant_id: &TenantId,
        _run: uuid::Uuid,
        _destination: &str,
    ) -> Result<Option<PublishBinding>, String> {
        Ok(None)
    }
}

/// The lane a run's Carbon pipeline dispatch names, when it names one.
fn dispatched_lane(input: &Value) -> Option<&str> {
    input
        .get(CARBON_PIPELINE_INPUT_KEY)
        .and_then(|pipeline| pipeline.get("lane"))
        .and_then(Value::as_str)
        .filter(|lane| !lane.is_empty())
}

/// AEGIS ADR-174 D6, Update of 2026-12-22: the publish binding a person
/// wrote for a Carbon tree at its cutover (Carbon Forge ADR-0229 D1.6),
/// given to a run of that tree's pipelines:
/// - only to a run a workload started, whose attested `sub` names the tree
///   ([`choose_publish_binding`]) and whose token's `deploy_environment`
///   says true (Carbon Forge ADR-0229 D1.3, D1.6: never an automatic run of
///   a tree still shadowing; a manual run a person starts is no shadow);
/// - never to a proposed run (Carbon Forge ADR-0217 D2.4), nor to a run on
///   a lane, whose code nobody reviewed: trunk and cut runs push;
/// - only for a destination under the binding's prefix; a destination
///   outside it refuses the build.
///
/// The credential is read from the workspace's own `secrets/` at the
/// binding's vault path, its `username` and `password`, when the build
/// asks, and never written anywhere. The push's source tag is the archive
/// commit Carbon Forge signed into the run's token (zaru ITEM-2025), else
/// the one the run's own render recorded; never one its input names.
pub struct RegisteredPublishBindings {
    executions: Arc<dyn WorkflowExecutionRepository>,
    bindings: Arc<dyn PublishBindingRepository>,
    renders: Arc<dyn RunArchiveRenders>,
    secrets: Arc<SecretsManager>,
}

impl RegisteredPublishBindings {
    pub fn new(
        executions: Arc<dyn WorkflowExecutionRepository>,
        bindings: Arc<dyn PublishBindingRepository>,
        renders: Arc<dyn RunArchiveRenders>,
        secrets: Arc<SecretsManager>,
    ) -> Self {
        Self {
            executions,
            bindings,
            renders,
            secrets,
        }
    }
}

#[async_trait]
impl PublishBindings for RegisteredPublishBindings {
    async fn binding_for(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        destination: &str,
    ) -> Result<Option<PublishBinding>, String> {
        let execution = self
            .executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| format!("workflow execution {run} could not be read: {e}"))?
            .ok_or_else(|| format!("workflow execution {run} has no record"))?;
        if is_proposed(&execution.input) || dispatched_lane(&execution.input).is_some() {
            return Ok(None);
        }
        // Carbon Forge ADR-0229 D1.3, D1.6: only a run whose token says it
        // may have its deploy environment is given a binding.
        let Some(workload) = execution
            .workload_initiator
            .as_ref()
            .filter(|workload| workload.deploy_environment())
        else {
            return Ok(None);
        };
        let Some(sub) = workload.src.get("sub").and_then(Value::as_str) else {
            return Ok(None);
        };
        let bindings = self.bindings.list(tenant_id).await.map_err(|e| {
            tracing::error!(error = %e, "the workspace's publish bindings could not be read");
            "the workspace's publish bindings could not be read, so nothing was built".to_string()
        })?;
        let Some(chosen) = choose_publish_binding(&bindings, sub, destination)? else {
            return Ok(None);
        };
        let vault_path = chosen.spec.vault_path.clone();
        let unreadable = || {
            format!(
                "the push credential of publish binding {:?}, the {USERNAME_FIELD} and {PASSWORD_FIELD} of {vault_path} in the workspace's secrets/, could not be read, so nothing was built",
                chosen.spec.name
            )
        };
        let at = SecretRef {
            path: vault_path.clone(),
            field: USERNAME_FIELD.to_string(),
        }
        .location(tenant_id);
        let mut secret = self
            .secrets
            .read_secret(
                &at.effective_mount(),
                at.path(),
                &AccessContext::system("aegis-image-publish"),
            )
            .await
            .map_err(|_| unreadable())?;
        let (Some(username), Some(password)) =
            (secret.remove(USERNAME_FIELD), secret.remove(PASSWORD_FIELD))
        else {
            return Err(unreadable());
        };
        let source_tag = match workload.commit_sha() {
            Some(commit) => crate::domain::publish_binding::source_tag(commit),
            None => {
                let commits = self.renders.commits(tenant_id, run).await.map_err(|e| {
                    tracing::error!(error = %e, workflow_execution_id = %run, "a run's archive renders could not be read");
                    "the run's archive renders could not be read, so nothing was built".to_string()
                })?;
                match commits.as_slice() {
                    [commit] => crate::domain::publish_binding::source_tag(commit),
                    _ => None,
                }
            }
        };
        Ok(Some(PublishBinding {
            registry: chosen.spec.registry.clone(),
            username: username.expose().to_string(),
            password: password.expose().to_string(),
            source_tag,
        }))
    }
}

/// The refusal of a build that declares a network, on a node with no
/// network layer (D5).
pub const NO_BUILD_NETWORK: &str = "this node has no network layer (spec.network_layer), so an image.build that declares a network does not run here; one with no network does";

/// A node with no network layer: a build that declares a network is
/// refused, and one with none runs with no network.
pub struct NoStepNetworks;

#[async_trait]
impl StepNetworks for NoStepNetworks {
    async fn place_step(
        &self,
        _run: uuid::Uuid,
        _tenant_id: &TenantId,
        _state: &StateName,
        _declared: &NetworkPolicy,
    ) -> Result<RunEndpoint, String> {
        Err(NO_BUILD_NETWORK.to_string())
    }

    async fn release_step(&self, _run: uuid::Uuid, _endpoint: &RunEndpoint) {}
}

/// Each build's minutes, logged for its tenant and run (D7).
pub struct LoggedBuildMinutes;

#[async_trait]
impl BuildMinutes for LoggedBuildMinutes {
    async fn record(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        duration: Duration,
    ) {
        tracing::info!(
            tenant_id = %tenant_id,
            workflow_execution_id = %run,
            state = %state,
            build_seconds = duration.as_secs_f64(),
            "image build minutes"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn endpoint() -> RunEndpoint {
        RunEndpoint {
            network: "aegis-run-net".to_string(),
            address: std::net::Ipv4Addr::new(10, 9, 0, 5),
            nal_address: std::net::Ipv4Addr::new(10, 9, 0, 1),
        }
    }

    fn build(network: BuildNetwork) -> EngineBuild {
        EngineBuild {
            context_dir: std::path::PathBuf::from("/src/docker"),
            file: std::path::PathBuf::from("/src/docker/Dockerfile.pgbouncer"),
            target: Some("runtime".to_string()),
            platforms: vec!["linux/amd64".to_string()],
            build_args: BTreeMap::from([("VERSION".to_string(), "1.23.1".to_string())]),
            network,
            tag: "localhost/aegis-run/x/app".to_string(),
            timeout: None,
        }
    }

    #[test]
    fn an_engine_is_rootless_only_when_its_security_options_say_so() {
        let rootless = vec![
            "name=seccomp,profile=default".to_string(),
            "name=rootless".to_string(),
        ];
        assert_eq!(engine_mode(Some(rootless.as_slice())), EngineMode::Rootless);
        let rootful = vec!["name=seccomp,profile=default".to_string()];
        assert_eq!(engine_mode(Some(rootful.as_slice())), EngineMode::Rootful);
        assert_eq!(engine_mode(None), EngineMode::Rootful);
    }

    #[test]
    fn a_builds_options_name_its_image_and_the_engines_own_word_for_its_network() {
        let none = build_options(&build(BuildNetwork::None), "Dockerfile.pgbouncer");
        assert_eq!(none.networkmode.as_deref(), Some("NetworkDisabled"));
        assert_eq!(none.dockerfile, "Dockerfile.pgbouncer");
        assert_eq!(none.t.as_deref(), Some("localhost/aegis-run/x/app"));
        assert_eq!(none.platform, "linux/amd64");
        assert_eq!(none.target, "runtime");
        assert_eq!(
            none.buildargs
                .as_ref()
                .and_then(|args| args.get("VERSION"))
                .map(String::as_str),
            Some("1.23.1")
        );
        assert_eq!(none.pull, None, "the engine is never told to pull");

        let step = build_options(&build(BuildNetwork::Step(endpoint())), "Dockerfile");
        assert_eq!(step.networkmode.as_deref(), Some("NetworkEnabled"));
    }

    /// One request the engine double was sent: method, path, query, body.
    type Sent = (String, String, HashMap<String, String>, Value);

    /// An engine on loopback that answers what Podman's API does and records
    /// each request. Its holder container has the namespace `sandbox`.
    async fn engine(sandbox: &'static str) -> (NodeImageEngine, Arc<std::sync::Mutex<Vec<Sent>>>) {
        use axum::http::{Method, StatusCode, Uri};
        let sent = Arc::new(std::sync::Mutex::new(Vec::<Sent>::new()));
        let seen = sent.clone();
        let answer = move |method: Method, uri: Uri, asked: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                let query = uri.query().unwrap_or_default();
                let query = url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect();
                let asked = serde_json::from_slice(&asked).unwrap_or(Value::Null);
                let (status, body) = if path.ends_with("/containers/create") {
                    let created = serde_json::json!({"Id": "holder", "Warnings": []});
                    (StatusCode::CREATED, created.to_string())
                } else if path.ends_with("/containers/holder/json") {
                    let network = serde_json::json!({"SandboxKey": sandbox});
                    let shown = serde_json::json!({"Id": "holder", "NetworkSettings": network});
                    (StatusCode::OK, shown.to_string())
                } else if path.ends_with("/build") {
                    (StatusCode::OK, "{\"stream\":\"STEP 1/1\"}\n".to_string())
                } else if path.contains("/images/") {
                    let image = serde_json::json!({"Id": format!("sha256:{}", "2".repeat(64))});
                    (StatusCode::OK, image.to_string())
                } else {
                    (StatusCode::NO_CONTENT, String::new())
                };
                seen.lock()
                    .unwrap()
                    .push((method.to_string(), path, query, asked));
                (status, body)
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        (NodeImageEngine::new(docker, "holder-image:1"), sent)
    }

    /// A build of an empty context, on `network`.
    fn build_here(dir: &Path, network: BuildNetwork) -> EngineBuild {
        std::fs::write(dir.join("Dockerfile"), "FROM scratch\n").unwrap();
        EngineBuild {
            context_dir: dir.to_path_buf(),
            file: dir.join("Dockerfile"),
            ..build(network)
        }
    }

    /// Podman's build API takes no network's name: it reads an unknown
    /// `networkmode` as its default, and with no `nsoptions` runs every
    /// `RUN` on the host's own network.
    #[tokio::test]
    async fn a_networked_builds_run_containers_join_a_namespace_held_at_the_builds_address() {
        let (engine, sent) = engine("/run/user/1000/netns/netns-1").await;
        let dir = tempfile::tempdir().unwrap();
        let result = engine
            .build(build_here(dir.path(), BuildNetwork::Step(endpoint())))
            .await;
        assert!(
            matches!(result, EngineBuildResult::Built { .. }),
            "{result:?}"
        );
        let sent = sent.lock().unwrap();
        let at = |method: &str, end: &str| {
            sent.iter()
                .position(|(m, path, _, _)| m == method && path.ends_with(end))
                .unwrap_or_else(|| panic!("no {method} {end} in {sent:?}"))
        };
        let created = at("POST", "/containers/create");
        let started = at("POST", "/containers/holder/start");
        let built = at("POST", "/build");
        let removed = at("DELETE", "/containers/holder");
        assert!(created < started && started < built && built < removed);

        let holder = &sent[created].3;
        assert_eq!(holder["Image"], "holder-image:1");
        assert_eq!(holder["HostConfig"]["NetworkMode"], "aegis-run-net");
        assert_eq!(
            holder["NetworkingConfig"]["EndpointsConfig"]["aegis-run-net"]["IPAMConfig"]
                ["IPv4Address"],
            "10.9.0.5"
        );
        assert_eq!(holder["HostConfig"]["CapDrop"][0], "ALL");

        let query = &sent[built].2;
        let namespaces: Value = serde_json::from_str(&query["nsoptions"]).unwrap();
        assert_eq!(
            namespaces,
            serde_json::json!([{
                "Name": "network",
                "Host": false,
                "Path": "/run/user/1000/netns/netns-1"
            }])
        );
        assert_eq!(query["dnsservers"], "[\"10.9.0.1\"]");
        assert_eq!(query["networkmode"], "NetworkEnabled");
    }

    #[tokio::test]
    async fn a_build_with_no_network_is_never_given_the_hosts() {
        let (engine, sent) = engine("").await;
        let dir = tempfile::tempdir().unwrap();
        let result = engine
            .build(build_here(dir.path(), BuildNetwork::None))
            .await;
        assert!(
            matches!(result, EngineBuildResult::Built { .. }),
            "{result:?}"
        );
        let sent = sent.lock().unwrap();
        assert!(sent
            .iter()
            .all(|(_, path, _, _)| !path.contains("/containers/")));
        let (_, _, query, _) = sent
            .iter()
            .find(|(_, path, _, _)| path.ends_with("/build"))
            .expect("the build is asked for");
        assert_eq!(query["networkmode"], "NetworkDisabled");
        let namespaces: Value = serde_json::from_str(&query["nsoptions"]).unwrap();
        assert_eq!(
            namespaces,
            serde_json::json!([{"Name": "network", "Host": false}])
        );
        assert!(!query.contains_key("dnsservers"));
    }

    #[tokio::test]
    async fn a_build_whose_namespace_cannot_be_named_fails_and_is_never_asked_for() {
        let (engine, sent) = engine("").await;
        let dir = tempfile::tempdir().unwrap();
        let result = engine
            .build(build_here(dir.path(), BuildNetwork::Step(endpoint())))
            .await;
        assert!(
            matches!(&result, EngineBuildResult::Failed { log } if log.contains("network")),
            "{result:?}"
        );
        let sent = sent.lock().unwrap();
        assert!(sent.iter().all(|(_, path, _, _)| !path.ends_with("/build")));
        assert!(
            sent.iter()
                .any(|(method, path, _, _)| method == "DELETE" && path.ends_with("/holder")),
            "the holder is removed: {sent:?}"
        );
    }

    #[test]
    fn a_networked_builds_run_containers_are_sent_through_the_network_layers_proxy() {
        let step = build_options(&build(BuildNetwork::Step(endpoint())), "Dockerfile");
        let args = step.buildargs.unwrap_or_default();
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert_eq!(
                args.get(key).map(String::as_str),
                Some("http://10.9.0.1:3128"),
                "{key}"
            );
        }
        assert_eq!(args.get("VERSION").map(String::as_str), Some("1.23.1"));

        let mut declared = build(BuildNetwork::Step(endpoint()));
        declared.build_args.insert(
            "HTTPS_PROXY".to_string(),
            "http://declared.example:8080".to_string(),
        );
        let args = build_options(&declared, "Dockerfile")
            .buildargs
            .unwrap_or_default();
        assert_eq!(
            args.get("HTTPS_PROXY").map(String::as_str),
            Some("http://declared.example:8080"),
            "a proxy the state names is its own"
        );

        let none = build_options(&build(BuildNetwork::None), "Dockerfile");
        let args = none.buildargs.unwrap_or_default();
        assert!(
            args.keys().all(|key| !key.to_lowercase().contains("proxy")),
            "{args:?}"
        );
    }

    #[test]
    fn the_pushed_digest_is_read_from_the_registrys_status() {
        let digest = "a".repeat(64);
        assert_eq!(
            pushed_digest(&format!("sha256-x: digest: sha256:{digest} size: 528")),
            Some(format!("sha256:{digest}"))
        );
        assert_eq!(pushed_digest("Pushing"), None);
        assert_eq!(pushed_digest("digest: sha256:abc size: 1"), None);
    }

    /// The entries of `archive`, by their paths.
    fn names(archive: &[u8]) -> Vec<String> {
        let mut archive = tar::Archive::new(archive);
        let mut names = Vec::new();
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            let path = entry.path().unwrap();
            names.push(path.to_string_lossy().trim_end_matches('/').to_string());
        }
        names
    }

    #[test]
    fn the_context_is_archived_with_its_build_file_inside_or_added_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let context = dir.path().join("docker");
        std::fs::create_dir_all(context.join("conf")).unwrap();
        std::fs::write(context.join("Dockerfile.pgbouncer"), "FROM scratch\n").unwrap();
        std::fs::write(context.join("conf/pgbouncer.ini"), "[pgbouncer]\n").unwrap();
        let outside = dir.path().join("Dockerfile");
        std::fs::write(&outside, "FROM scratch\n").unwrap();

        let inside = context.join("Dockerfile.pgbouncer");
        let (archive, dockerfile) = context_archive(&context, &inside).unwrap();
        assert_eq!(dockerfile, "Dockerfile.pgbouncer");
        let held = names(&archive);
        assert!(
            held.contains(&"Dockerfile.pgbouncer".to_string()),
            "{held:?}"
        );
        assert!(held.contains(&"conf/pgbouncer.ini".to_string()), "{held:?}");
        assert!(!held.contains(&OUTSIDE_BUILD_FILE.to_string()), "{held:?}");

        let (archive, dockerfile) = context_archive(&context, &outside).unwrap();
        assert_eq!(dockerfile, OUTSIDE_BUILD_FILE);
        let held = names(&archive);
        assert!(held.contains(&OUTSIDE_BUILD_FILE.to_string()), "{held:?}");
        assert!(
            held.contains(&"Dockerfile.pgbouncer".to_string()),
            "{held:?}"
        );
    }

    /// AEGIS ADR-174 D6, Update of 2026-12-22: which runs a Carbon tree's
    /// publish binding is given to, and what it carries.
    mod registered_publish_bindings {
        use super::*;
        use crate::domain::publish_binding::{
            InMemoryPublishBindingRepository, InMemoryRunArchiveRenders, PublishBindingSpec,
        };
        use crate::domain::secrets::SensitiveString;
        use crate::domain::workflow::WorkflowExecution;
        use crate::domain::workload_identity_exchange::{MachineTokenBinding, WorkloadInitiator};
        use crate::infrastructure::repositories::InMemoryWorkflowExecutionRepository;
        use crate::infrastructure::secrets_manager::TestSecretStore;
        use crate::infrastructure::workflow_parser::WorkflowParser;
        use serde_json::json;

        const INSTANCE: &str = "df0d384a-f539-45ae-b790-2bf477b472b0";
        const WORKSPACE: &str = "845fa621-43df-4561-a9af-2fd85e7d4644";
        const TREE: &str = "8c44e100-2bd2-4804-bace-6d5520584440";
        const COMMIT: &str = "89abcdef0123456789abcdef0123456789abcdef";

        const WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: deploy
  version: "1.0.0"
spec:
  initial_state: TEST
  states:
    TEST:
      kind: ContainerRun
      name: test
      image: "alpine:3.20"
      command: ["true"]
      transitions: []
"#;

        fn sub(tree: &str) -> String {
            format!("carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{tree}:pipeline:deploy")
        }

        struct Harness {
            tenant: TenantId,
            executions: Arc<InMemoryWorkflowExecutionRepository>,
            renders: Arc<InMemoryRunArchiveRenders>,
            source: RegisteredPublishBindings,
        }

        async fn harness(password: Option<&str>) -> Harness {
            let tenant = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
            let bindings = Arc::new(InMemoryPublishBindingRepository::new());
            let spec: PublishBindingSpec = serde_json::from_value(json!({
                "name": "nuclear-notes",
                "instance_id": INSTANCE,
                "workspace_id": WORKSPACE,
                "tree_id": TREE,
                "registry": "ghcr.io/100monkeys-ai",
                "destination_prefix": "nuclear-notes/",
                "vault_path": "ci/ghcr",
            }))
            .unwrap();
            bindings.put(&tenant, &spec, "person").await.unwrap();
            let secrets = Arc::new(SecretsManager::from_store(
                Arc::new(TestSecretStore::new()),
                Arc::new(crate::infrastructure::event_bus::EventBus::new(8)),
            ));
            let at = SecretRef::parse("ci/ghcr#username")
                .unwrap()
                .location(&tenant);
            let mut fields =
                HashMap::from([("username".to_string(), SensitiveString::new("ci-bot"))]);
            if let Some(password) = password {
                fields.insert("password".to_string(), SensitiveString::new(password));
            }
            secrets
                .write_secret(
                    &at.effective_mount(),
                    at.path(),
                    fields,
                    &AccessContext::system("test"),
                )
                .await
                .unwrap();
            let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let renders = Arc::new(InMemoryRunArchiveRenders::new());
            let source = RegisteredPublishBindings::new(
                executions.clone(),
                bindings,
                renders.clone(),
                secrets,
            );
            Harness {
                tenant,
                executions,
                renders,
                source,
            }
        }

        /// A run of the workflow, started by a workload of subject `sub`
        /// (none for a person's run), dispatched with `pipeline`.
        async fn run(h: &Harness, sub: Option<String>, pipeline: Value) -> uuid::Uuid {
            run_deploying(h, sub, pipeline, Some(true)).await
        }

        /// As [`run`], its token's `deploy_environment` claim `deploy`.
        async fn run_deploying(
            h: &Harness,
            sub: Option<String>,
            pipeline: Value,
            deploy: Option<bool>,
        ) -> uuid::Uuid {
            let workflow = WorkflowParser::parse_yaml(WORKFLOW).unwrap();
            let id = uuid::Uuid::new_v4();
            let mut execution = WorkflowExecution::new(
                &workflow,
                ExecutionId(id),
                json!({ "carbon_pipeline": pipeline }),
                "zaru-pro".to_string(),
            );
            execution.tenant_id = h.tenant.clone();
            execution.workload_initiator = sub.map(|sub| WorkloadInitiator {
                binding: MachineTokenBinding {
                    id: uuid::Uuid::new_v4(),
                    revision: 1,
                },
                issuer: uuid::Uuid::new_v4(),
                src: match deploy {
                    Some(flag) => json!({
                        "iss": "https://carbonforge.dev",
                        "sub": sub,
                        "deploy_environment": flag,
                    }),
                    None => json!({ "iss": "https://carbonforge.dev", "sub": sub }),
                },
            });
            h.executions
                .save_for_tenant(&h.tenant, &execution)
                .await
                .unwrap();
            id
        }

        fn trunk() -> Value {
            json!({ "run_id": "r-1", "event": "cut.taken", "lane": null, "cut": "v1" })
        }

        #[tokio::test]
        async fn a_trunk_run_of_the_bound_tree_gets_its_registry_and_credential() {
            let h = harness(Some("ghp_not-shown")).await;
            let run = run(&h, Some(sub(TREE)), trunk()).await;
            let binding = h
                .source
                .binding_for(&h.tenant, run, "nuclear-notes/app")
                .await
                .unwrap()
                .expect("a binding");
            assert_eq!(binding.registry, "ghcr.io/100monkeys-ai");
            assert_eq!(binding.username, "ci-bot");
            assert_eq!(binding.password, "ghp_not-shown");
            assert_eq!(binding.source_tag, None);
            assert!(!format!("{binding:?}").contains("ghp_not-shown"));
        }

        #[tokio::test]
        async fn a_run_that_rendered_its_cut_carries_the_archive_commit_as_its_source_tag() {
            let h = harness(Some("ghp_not-shown")).await;
            let run = run(&h, Some(sub(TREE)), trunk()).await;
            h.renders
                .record(&h.tenant, run, "repos/nuclear-notes", "v1", COMMIT)
                .await
                .unwrap();
            let binding = h
                .source
                .binding_for(&h.tenant, run, "nuclear-notes/app")
                .await
                .unwrap()
                .expect("a binding");
            assert_eq!(binding.source_tag.as_deref(), Some(COMMIT));
        }

        /// zaru ITEM-2025: the commit is the one Carbon Forge signed into the
        /// run's token. One written in the run's input is never read, and a
        /// signed value that is no full commit tags nothing.
        #[tokio::test]
        async fn a_runs_signed_commit_is_its_source_tag_and_its_inputs_is_never_read() {
            let other = "0123456789abcdef0123456789abcdef01234567";
            for (signed, tag) in [
                (Some(COMMIT), Some(COMMIT)),
                (Some("main"), None),
                (None, None),
            ] {
                let h = harness(Some("ghp_not-shown")).await;
                let mut pipeline = trunk();
                pipeline["commit_sha"] = json!(other);
                let run = run(&h, Some(sub(TREE)), pipeline).await;
                if let Some(signed) = signed {
                    let mut execution = h
                        .executions
                        .find_by_id_for_tenant(&h.tenant, ExecutionId(run))
                        .await
                        .unwrap()
                        .unwrap();
                    let workload = execution.workload_initiator.as_mut().unwrap();
                    workload.src["commit_sha"] = json!(signed);
                    h.executions
                        .save_for_tenant(&h.tenant, &execution)
                        .await
                        .unwrap();
                }
                let binding = h
                    .source
                    .binding_for(&h.tenant, run, "nuclear-notes/app")
                    .await
                    .unwrap()
                    .expect("a binding");
                assert_eq!(binding.source_tag.as_deref(), tag, "{signed:?}");
            }
        }

        /// No binding for a proposed run, a run on a lane, a run of another
        /// tree, or a run no workload started: nothing is pushed.
        #[tokio::test]
        async fn proposed_lane_other_tree_and_person_runs_get_no_binding() {
            let h = harness(Some("ghp_not-shown")).await;
            let proposed = run(
                &h,
                Some(sub(TREE)),
                json!({ "run_id": "r-2", "proposed": true, "lane": "feat/x" }),
            )
            .await;
            let lane = run(
                &h,
                Some(sub(TREE)),
                json!({ "run_id": "r-3", "lane": "feat/x", "composition_hash": "c" }),
            )
            .await;
            let other = run(
                &h,
                Some(sub("11111111-1111-1111-1111-111111111111")),
                trunk(),
            )
            .await;
            let person = run(&h, None, trunk()).await;
            for (what, run) in [
                ("proposed", proposed),
                ("lane", lane),
                ("other tree", other),
                ("person", person),
            ] {
                assert_eq!(
                    h.source
                        .binding_for(&h.tenant, run, "nuclear-notes/app")
                        .await
                        .unwrap(),
                    None,
                    "{what}"
                );
            }
        }

        /// zaru ITEM-1436 (Carbon Forge ADR-0229 D1.3, D1.6): a run whose
        /// token says `deploy_environment: false`, an automatic run of a
        /// tree still shadowing, or says nothing, gets no binding; a manual
        /// run a person starts says true and gets it.
        #[tokio::test]
        async fn a_run_whose_claim_withholds_its_deploy_environment_gets_no_binding() {
            let h = harness(Some("ghp_not-shown")).await;
            let shadow = run_deploying(&h, Some(sub(TREE)), trunk(), Some(false)).await;
            let silent = run_deploying(&h, Some(sub(TREE)), trunk(), None).await;
            for (what, run) in [("shadow", shadow), ("no claim", silent)] {
                assert_eq!(
                    h.source
                        .binding_for(&h.tenant, run, "nuclear-notes/app")
                        .await
                        .unwrap(),
                    None,
                    "{what}"
                );
            }
            let manual = run_deploying(
                &h,
                Some(sub(TREE)),
                json!({ "run_id": "r-9", "event": "manual", "lane": null }),
                Some(true),
            )
            .await;
            assert!(h
                .source
                .binding_for(&h.tenant, manual, "nuclear-notes/app")
                .await
                .unwrap()
                .is_some());
        }

        #[tokio::test]
        async fn a_destination_outside_the_prefix_refuses_the_build() {
            let h = harness(Some("ghp_not-shown")).await;
            let run = run(&h, Some(sub(TREE)), trunk()).await;
            let refused = h
                .source
                .binding_for(&h.tenant, run, "zaru/app")
                .await
                .unwrap_err();
            assert!(refused.contains("nuclear-notes/"), "{refused}");
        }

        #[tokio::test]
        async fn a_credential_with_no_password_refuses_the_build_without_showing_a_value() {
            let h = harness(None).await;
            let run = run(&h, Some(sub(TREE)), trunk()).await;
            let refused = h
                .source
                .binding_for(&h.tenant, run, "nuclear-notes/app")
                .await
                .unwrap_err();
            assert!(refused.contains("ci/ghcr"), "{refused}");
            assert!(!refused.contains("ci-bot"), "{refused}");
        }

        #[tokio::test]
        async fn a_run_with_no_record_refuses_the_build() {
            let h = harness(Some("ghp_not-shown")).await;
            assert!(h
                .source
                .binding_for(&h.tenant, uuid::Uuid::new_v4(), "nuclear-notes/app")
                .await
                .is_err());
        }
    }
}
