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
//!   step network (D5), and pushes only what it is asked to (D6);
//! - [`RecordedRunStates`]: the state the worker names, read against the
//!   run's registered workflow;
//! - [`NoPublishBindings`]: no run carries a publish binding yet, so
//!   nothing is pushed and the output is the image's content address (D6);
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
use bollard::query_parameters::{
    BuildImageOptions, BuildImageOptionsBuilder, InspectImageOptions, PushImageOptionsBuilder,
    RemoveImageOptionsBuilder, TagImageOptionsBuilder,
};
use bollard::Docker;
use futures::StreamExt;

use crate::application::run_container_step::StepNetworks;
use crate::application::run_image_build::{
    BuildMinutes, BuildNetwork, EngineBuild, EngineBuildResult, ImageEngine, PublishBinding,
    PublishBindings, RunStates,
};
use crate::domain::execution::ExecutionId;
use crate::domain::image_build::EngineMode;
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::runtime::RunEndpoint;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{StateKind, StateName, Workflow};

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
/// `RUN` containers on no network (`none`) or on the run's step network
/// through the network layer's proxy, and never told to pull.
pub fn build_options(build: &EngineBuild, dockerfile: &str) -> BuildImageOptions {
    let network = match &build.network {
        BuildNetwork::None => "none".to_string(),
        BuildNetwork::Step(endpoint) => endpoint.network.clone(),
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
        .networkmode(&network)
        .platform(&build.platforms.join(","))
        .buildargs(&args);
    if let Some(target) = &build.target {
        options = options.target(target);
    }
    options.build()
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

/// The node's own container engine, reached through its API socket (D1).
/// A rootless Podman builds through Buildah inside its user namespace, with
/// no build daemon of its own.
pub struct NodeImageEngine {
    docker: Docker,
}

impl NodeImageEngine {
    pub fn new(docker: Docker) -> Self {
        Self { docker }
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
        let mut log = String::new();
        let building = async {
            let body = Some(bollard::body_full(archive.into()));
            let mut stream = Box::pin(docker.build_image(options, None, body));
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

    async fn push(
        &self,
        image_id: &str,
        reference: &str,
        binding: &PublishBinding,
    ) -> Result<String, String> {
        let tag = format!("sha256-{}", image_id.trim_start_matches("sha256:"));
        let options = TagImageOptionsBuilder::new()
            .repo(reference)
            .tag(&tag)
            .build();
        let docker = &self.docker;
        docker
            .tag_image(image_id, Some(options))
            .await
            .map_err(|e| format!("{image_id} could not be named {reference}: {e}"))?;
        let credentials = DockerCredentials {
            username: Some(binding.username.clone()),
            password: Some(binding.password.clone()),
            serveraddress: Some(binding.registry.clone()),
            ..Default::default()
        };
        let options = PushImageOptionsBuilder::new().tag(&tag).build();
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
        digest.ok_or_else(|| format!("the push of {reference} answered no digest"))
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

/// No run carries a publish binding yet: nothing is pushed, and the
/// output is the image's content address on the build host (D6).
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
    fn a_build_with_no_network_has_none_and_a_networked_one_joins_its_step_network() {
        let none = build_options(&build(BuildNetwork::None), "Dockerfile.pgbouncer");
        assert_eq!(none.networkmode.as_deref(), Some("none"));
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
        assert_eq!(step.networkmode.as_deref(), Some("aegis-run-net"));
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
}
