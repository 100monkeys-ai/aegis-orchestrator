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
//!   step network at the build's own address (D5), holds each to the
//!   build's memory and CPU, which it shows once before it builds, and ends
//!   them all with the build (D7), and pushes only what it is asked to (D6);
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

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::models::{
    ContainerCreateBody, HostConfig, NetworkingConfig, SystemInfoCgroupVersionEnum,
};
use bollard::query_parameters::{
    BuildImageOptions, BuildImageOptionsBuilder, CreateImageOptionsBuilder,
    InspectContainerOptions, InspectImageOptions, KillContainerOptions,
    ListContainersOptionsBuilder, PushImageOptionsBuilder, RemoveContainerOptions,
    RemoveImageOptionsBuilder, StartContainerOptions, TagImageOptionsBuilder,
};
use bollard::Docker;
use futures::StreamExt;
use serde_json::Value;

use crate::application::run_container_step::StepNetworks;
use crate::application::run_image_build::{
    BuildMinutes, BuildNetwork, EngineBuild, EngineBuildResult, ImageEngine, PublishBinding,
    PublishBindings, RunStates, SourceCheckout,
};
use crate::domain::execution::{ExecutionId, ExecutionStatus};
use crate::domain::image_build::{BuildLimits, EngineMode};
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::proposed_run::{carries_lane_code, is_proposed};
use crate::domain::publish_binding::{
    choose_publish_binding, PublishBindingRepository, RunArchiveRenders, PASSWORD_FIELD,
    USERNAME_FIELD,
};
use crate::domain::repository::{WorkflowExecutionRepository, WorkflowRepository};
use crate::domain::run_tree::VerifiedFile;
use crate::domain::runtime::RunEndpoint;
use crate::domain::secrets::AccessContext;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{StateKind, StateName, Workflow};
use crate::domain::workspace_secrets::SecretRef;
use crate::infrastructure::network_layer::{create_contained, endpoint_settings, NotCreated};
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
/// `RUN` containers on no network or through the network layer's proxy, never
/// told to pull, and told to take no layer from the engine's store unless the
/// build may. `networkmode` holds one of Podman's own words, for it
/// reads any other, `none` and a network's name among them, as its default;
/// an engine that is not Podman knows no network of that name and fails the
/// build. Where they are attached is `namespace_query`'s.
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
        .nocache(!build.layer_cache)
        .networkmode(network)
        .platform(&build.platforms.join(","))
        .buildargs(&args);
    if let Some(target) = &build.target {
        options = options.target(target);
    }
    options.build()
}

/// What Podman's build API takes and [`BuildImageOptions`] cannot say, as a
/// query: the process namespace of the build's `RUN` containers, `held`'s (D7),
/// and their network namespace (D5), a new one with nothing in it or `held`'s,
/// and with that the network layer as their DNS server. A build that names no
/// network namespace has the host's.
fn namespace_query(held: &HeldNamespaces) -> String {
    let mut network = serde_json::json!({"Name": "network", "Host": false});
    let processes = serde_json::json!({"Name": "pid", "Host": false, "Path": held.processes});
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some((path, nal_address)) = &held.network {
        network["Path"] = Value::from(path.as_str());
        let servers = serde_json::json!([nal_address.to_string()]);
        query.append_pair("dnsservers", &servers.to_string());
    }
    let namespaces = Value::from(vec![network, processes]);
    query.append_pair("nsoptions", &namespaces.to_string());
    query.finish()
}

/// The most each `RUN` container of a build may use, as a query (D7, Update
/// of 2026-12-24, second); [`BuildImageOptions`] holds no memory of 2 GiB or
/// more. `memswap` is memory and swap together, so no swap is added, and one
/// job runs one `RUN` at a time.
fn limits_query(limits: BuildLimits) -> String {
    const PERIOD_MICROS: u64 = 100_000;
    let memory = limits.memory_bytes.to_string();
    let quota = u64::from(limits.cpu_millis) * PERIOD_MICROS / 1_000;
    url::form_urlencoded::Serializer::new(String::new())
        .append_pair("memory", &memory)
        .append_pair("memswap", &memory)
        .append_pair("cpuperiod", &PERIOD_MICROS.to_string())
        .append_pair("cpuquota", &quota.to_string())
        .append_pair("jobs", "1")
        .finish()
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

/// The limit a build's output shows: a line that is a number of bytes, or
/// `max`, which is no limit.
fn shown_limit(log: &str) -> Option<&str> {
    log.lines()
        .map(str::trim)
        .find(|line| *line == "max" || line.parse::<u64>().is_ok())
}

/// The end of a failed build's output, on one line: its last three lines that
/// say anything, since an engine's error ends with an empty one.
fn last_words(log: &str) -> String {
    let said: Vec<&str> = log
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if said.is_empty() {
        return "the engine printed nothing".to_string();
    }
    said[said.len().saturating_sub(3)..].join("; ")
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
    /// The image whose shell holds a build's namespaces, and shows a build's
    /// limit.
    holder_image: String,
    /// Whose holders these are: the node's id, the same after a restart.
    owner: String,
    /// How long what a build was running may take to end.
    end_timeout: Duration,
    /// The limits a build was last seen to run under.
    held_limits: std::sync::Mutex<Option<BuildLimits>>,
}

/// The name of the image a build makes to show its limit.
const LIMIT_TAG: &str = "localhost/aegis-build-limit";

/// The longest such a build may take.
const LIMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a build with no timeout may have its namespaces.
const UNBOUNDED_HOLD: Duration = Duration::from_secs(24 * 3600);

/// How long past its build's timeout its namespaces are held: they are made
/// before the build context is packed, which may take minutes.
const HOLD_MARGIN: Duration = Duration::from_secs(600);

/// How long what a build was running may take to end: a killed program ends at
/// once, unless the kernel holds it.
const END_TIMEOUT: Duration = Duration::from_secs(30);

/// The most memory, the most processes and the most of a CPU, a tenth, a
/// build's holder may use: its shell and one `sleep`.
const HOLDER_MEMORY_BYTES: i64 = 32 * 1_048_576;
const HOLDER_PROCESSES: i64 = 16;
const HOLDER_CPU_PERIOD_MICROS: i64 = 100_000;
const HOLDER_CPU_QUOTA_MICROS: i64 = 10_000;

/// The label of a build's holder; its value is the node whose core made it.
const HOLDER_LABEL: &str = "aegis.build-holder";

/// The namespaces a build's `RUN` containers join, held by a container that
/// only waits. Podman offers no way to end a build: it goes on with one whose
/// request was closed. But the kernel ends every program in a process namespace
/// whose first process ends, here the holder's, and lets that one go only once
/// the others are gone; and a `RUN` cannot join a namespace that has ended, so
/// the build fails at its next (D7).
struct HeldNamespaces {
    docker: Docker,
    holder: String,
    /// Whether the holder was already asked to end.
    released: bool,
    end_timeout: Duration,
    /// The process namespace, by its path on the engine's host.
    processes: String,
    /// The network namespace on the run's step network, at the build's address,
    /// by its path, and the network layer's address there; `None`: the build
    /// has no network. A rootless Buildah joins no network by name (D5).
    network: Option<(String, std::net::Ipv4Addr)>,
}

impl HeldNamespaces {
    /// End the holder, and with it all the build runs.
    async fn release(mut self) -> Result<(), String> {
        let ended = end_holder(&self.docker, &self.holder, self.end_timeout).await;
        self.released = true;
        ended
    }
}

impl Drop for HeldNamespaces {
    /// A build whose caller went away releases its namespaces too. The next
    /// build waits for it ([`ImageEngine::clear`]).
    fn drop(&mut self) {
        if !self.released {
            let (docker, holder) = (self.docker.clone(), self.holder.clone());
            let end_timeout = self.end_timeout;
            tokio::spawn(async move {
                if let Err(e) = end_holder(&docker, &holder, end_timeout).await {
                    tracing::warn!(error = %e, "a build whose caller went away was not ended");
                }
            });
        }
    }
}

/// End `holder`, and with it every program in its process namespace. `Ok` once
/// the engine shows that it has ended, or knows it no more.
async fn end_holder(docker: &Docker, holder: &str, within: Duration) -> Result<(), String> {
    let ending = async {
        loop {
            let options = KillContainerOptions {
                signal: "SIGKILL".to_string(),
            };
            // It may have ended already; what it is now is asked next.
            let _ = docker.kill_container(holder, Some(options)).await;
            match docker
                .inspect_container(holder, None::<InspectContainerOptions>)
                .await
            {
                Ok(shown) => {
                    let state = shown.state.unwrap_or_default();
                    if state.running == Some(false) && state.pid.unwrap_or(0) == 0 {
                        return;
                    }
                }
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 404, ..
                }) => return,
                Err(e) => tracing::debug!(holder, error = %e, "a build's holder was not shown"),
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    if tokio::time::timeout(within, ending).await.is_err() {
        return Err(format!(
            "a program of the build that container {holder} holds still runs {} seconds after it was killed",
            within.as_secs()
        ));
    }
    let options = RemoveContainerOptions {
        force: true,
        ..Default::default()
    };
    // The engine removes an ended holder by itself, mostly first.
    if let Err(e) = docker.remove_container(holder, Some(options)).await {
        tracing::debug!(holder, error = %e, "a build's holder was already removed");
    }
    Ok(())
}

impl NodeImageEngine {
    /// `owner` is the node's id: a core ends the builds left by an earlier core
    /// of the same node, and no other's.
    pub fn new(docker: Docker, holder_image: impl Into<String>, owner: impl Into<String>) -> Self {
        Self {
            docker,
            holder_image: holder_image.into(),
            owner: owner.into(),
            end_timeout: END_TIMEOUT,
            held_limits: std::sync::Mutex::new(None),
        }
    }

    /// The output of a build under `limits` whose one `RUN` prints the memory
    /// limit of its own control group. `show` is new each time, so the engine
    /// has no layer to answer from.
    async fn show_limit(&self, limits: BuildLimits) -> Result<String, String> {
        let show = uuid::Uuid::new_v4();
        let text = format!(
            "FROM {}\nUSER 0\nENV AEGIS_SHOW={show}\nRUN cat \"/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max\"\n",
            self.holder_image
        );
        let file = VerifiedFile {
            bytes: text.into_bytes(),
            mode: 0o644,
        };
        let files = BTreeMap::from([("Dockerfile".to_string(), file)]);
        let source = SourceCheckout::written(show, files).await?;
        let architecture = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        let build = EngineBuild {
            context_dir: source.root.clone(),
            file: source.root.join("Dockerfile"),
            target: None,
            platforms: vec![format!("linux/{architecture}")],
            build_args: BTreeMap::new(),
            network: BuildNetwork::None,
            layer_cache: false,
            tag: LIMIT_TAG.to_string(),
            timeout: Some(LIMIT_TIMEOUT),
            limits,
        };
        let result = self.build(build).await;
        self.remove(LIMIT_TAG).await;
        match result {
            EngineBuildResult::Built { log, .. } => Ok(log),
            EngineBuildResult::Failed { log } => Err(format!(
                "a build that shows its limit failed: {}",
                last_words(&log)
            )),
            EngineBuildResult::TimedOut { .. } => {
                Err("a build that shows its limit did not end in time".to_string())
            }
        }
    }

    /// Why the engine does not hold a limit: `seen`, after the name of its
    /// host's cgroup version where that alone explains it.
    async fn unheld(&self, seen: String) -> String {
        let info = self.docker.info().await.ok();
        match info.and_then(|info| info.cgroup_version) {
            Some(SystemInfoCgroupVersionEnum::_1) => format!(
                "it runs on cgroup v1, where a rootless engine has no memory controller, and needs a host with cgroup v2; {seen}"
            ),
            _ => seen,
        }
    }

    /// Hold the namespaces of a build on `network` of at most `timeout`. The
    /// holder has no capability and ends by itself past that time, so one
    /// this process could not end does not stay. Its shell is the first process
    /// there, which no `RUN` can kill and which has to collect what a `RUN`
    /// leaves; a `sleep` would not. It reads the time without a program of its
    /// own, and sleeps again when a `RUN` kills its `sleep`.
    async fn hold(
        &self,
        network: &BuildNetwork,
        timeout: Option<Duration>,
    ) -> Result<HeldNamespaces, String> {
        let endpoint = match network {
            BuildNetwork::None => None,
            BuildNetwork::Step(endpoint) => Some(endpoint),
        };
        let limit = timeout.unwrap_or(UNBOUNDED_HOLD) + HOLD_MARGIN;
        let body = ContainerCreateBody {
            image: Some(self.holder_image.clone()),
            entrypoint: Some(vec![
                "sh".to_string(),
                "-c".to_string(),
                format!(
                    "read -r up _ </proc/uptime; end=$((${{up%.*}} + {})); while [ \"${{up%.*}}\" -lt \"$end\" ]; do sleep 10 & wait; read -r up _ </proc/uptime; done",
                    limit.as_secs()
                ),
            ]),
            cmd: Some(Vec::new()),
            user: Some("65534:65534".to_string()),
            labels: Some(HashMap::from([(
                HOLDER_LABEL.to_string(),
                self.owner.clone(),
            )])),
            host_config: Some(HostConfig {
                network_mode: Some(
                    endpoint.map_or_else(|| "none".to_string(), |step| step.network.clone()),
                ),
                // As every container of a run has.
                dns: endpoint.map(|step| vec![step.nal_address.to_string()]),
                privileged: Some(false),
                cap_drop: Some(vec!["ALL".to_string()]),
                security_opt: Some(vec!["no-new-privileges".to_string()]),
                readonly_rootfs: Some(true),
                memory: Some(HOLDER_MEMORY_BYTES),
                memory_swap: Some(HOLDER_MEMORY_BYTES),
                pids_limit: Some(HOLDER_PROCESSES),
                cpu_period: Some(HOLDER_CPU_PERIOD_MICROS),
                cpu_quota: Some(HOLDER_CPU_QUOTA_MICROS),
                auto_remove: Some(true),
                ..Default::default()
            }),
            networking_config: endpoint.map(|step| NetworkingConfig {
                endpoints_config: Some(HashMap::from([(
                    step.network.clone(),
                    endpoint_settings(Some(step.address)),
                )])),
            }),
            ..Default::default()
        };
        let docker = &self.docker;
        let create = || create_contained(docker, None, body.clone(), endpoint);
        let created = match create().await {
            Err(NotCreated::Engine(bollard::errors::Error::DockerResponseServerError {
                status_code: 404,
                ..
            })) => {
                self.pull_holder().await?;
                create().await
            }
            created => created,
        };
        let id = created.map_err(|e| format!("its holder ({}): {e}", self.holder_image))?;
        let mut held = HeldNamespaces {
            docker: docker.clone(),
            holder: id.clone(),
            released: false,
            end_timeout: self.end_timeout,
            processes: String::new(),
            network: None,
        };
        let namespaces = async {
            docker
                .start_container(&id, None::<StartContainerOptions>)
                .await
                .map_err(|e| format!("its holder did not start: {e}"))?;
            let shown = docker
                .inspect_container(&id, None::<InspectContainerOptions>)
                .await
                .map_err(|e| format!("its holder could not be read: {e}"))?;
            let pid = shown
                .state
                .and_then(|state| state.pid)
                .filter(|pid| *pid > 0)
                .ok_or_else(|| "the engine names no process of its holder".to_string())?;
            let processes = format!("/proc/{pid}/ns/pid");
            let Some(step) = endpoint else {
                return Ok((processes, None));
            };
            let path = shown
                .network_settings
                .and_then(|settings| settings.sandbox_key)
                .filter(|path| path.starts_with('/'))
                .ok_or_else(|| {
                    "the engine names no network namespace for its holder".to_string()
                })?;
            Ok::<_, String>((processes, Some((path, step.nal_address))))
        }
        .await;
        match namespaces {
            Ok((processes, network)) => {
                held.processes = processes;
                held.network = network;
                Ok(held)
            }
            Err(e) => {
                if let Err(left) = held.release().await {
                    tracing::warn!(error = %left, "a build's holder was not ended");
                }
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

    /// Remove `tag`'s image: what a build stopped at its timeout leaves, or
    /// one that showed its limit.
    async fn remove(&self, tag: &str) {
        let options = RemoveImageOptionsBuilder::new().force(true).build();
        if let Err(e) = self.docker.remove_image(tag, Some(options), None).await {
            tracing::debug!(tag, error = %e, "the build left no image to remove");
        }
    }
}

#[async_trait]
impl ImageEngine for NodeImageEngine {
    async fn mode(&self) -> Result<EngineMode, String> {
        let info = self.docker.info().await.map_err(|e| e.to_string())?;
        Ok(engine_mode(info.security_options.as_deref()))
    }

    /// Every build runs beside a holder that names this node, so what is left of
    /// one is found by it.
    async fn clear(&self) -> Result<(), String> {
        let mine = format!("{HOLDER_LABEL}={}", self.owner);
        let options = ListContainersOptionsBuilder::new()
            .all(true)
            .filters(&HashMap::from([("label".to_string(), vec![mine])]))
            .build();
        let left = self
            .docker
            .list_containers(Some(options))
            .await
            .map_err(|e| format!("the engine did not say what is left: {e}"))?;
        for holder in left.into_iter().filter_map(|holder| holder.id) {
            tracing::warn!(holder, "an earlier build is ended");
            end_holder(&self.docker, &holder, self.end_timeout).await?;
        }
        Ok(())
    }

    /// Asked of the engine once for each limit while it holds; an engine that
    /// did not hold it is asked again at the next build.
    async fn holds(&self, limits: BuildLimits) -> Result<(), String> {
        let known = *self.held_limits.lock().unwrap_or_else(|e| e.into_inner());
        if known == Some(limits) {
            return Ok(());
        }
        let log = match self.show_limit(limits).await {
            Ok(log) => log,
            Err(seen) => return Err(self.unheld(seen).await),
        };
        let expected = limits.memory_bytes.to_string();
        if !log.lines().any(|line| line.trim() == expected) {
            let seen = format!(
                "a build under that limit found '{}' instead",
                shown_limit(&log).unwrap_or("nothing")
            );
            return Err(self.unheld(seen).await);
        }
        *self.held_limits.lock().unwrap_or_else(|e| e.into_inner()) = Some(limits);
        Ok(())
    }

    async fn build(&self, build: EngineBuild) -> EngineBuildResult {
        let held = match self.hold(&build.network, build.timeout).await {
            Ok(held) => held,
            Err(e) => {
                let log = format!("the build's namespaces could not be made: {e}\n");
                return EngineBuildResult::Failed { log };
            }
        };
        let tag = build.tag.clone();
        let query = namespace_query(&held);
        let mut result = self.build_in(build, query).await;
        // Once the build is answered its address is another container's, and the
        // next build may start.
        let ended = held.release().await;
        if let Err(left) = &ended {
            tracing::warn!(error = %left, "a build has ended and its programs have not");
        }
        if let EngineBuildResult::TimedOut { log } = &mut result {
            if let Err(left) = ended {
                log.push_str(&format!("{left}\n"));
            }
            self.remove(&tag).await;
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
        let query = format!("{query}&{}", limits_query(build.limits));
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
            None => return EngineBuildResult::TimedOut { log },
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

/// Whether run `run` goes on: `Ok`, or the sentence its build is refused with.
fn goes_on(run: uuid::Uuid, status: &ExecutionStatus) -> Result<(), String> {
    match status {
        ExecutionStatus::Completed | ExecutionStatus::Failed | ExecutionStatus::Cancelled => Err(
            format!("workflow execution {run} has ended, so nothing is built for it"),
        ),
        _ => Ok(()),
    }
}

/// The state the worker names, read against the run's own record, which must
/// not have ended, and the workflow version it was started with.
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
        goes_on(run, &execution.status)?;
        let workflow = self
            .workflows
            .find_by_id_for_tenant(tenant_id, execution.workflow_id)
            .await
            .map_err(|e| format!("the workflow of execution {run} could not be read: {e}"))?
            .ok_or_else(|| format!("the workflow of execution {run} has no record"))?;
        image_build_state_of(&workflow, state)
    }

    async fn reads_layer_cache(&self, tenant_id: &TenantId, run: uuid::Uuid) -> bool {
        match self
            .executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
        {
            Ok(Some(execution)) => {
                is_proposed(&execution.input)
                    || carries_lane_code(&execution.input, execution.workload_initiator.as_ref())
            }
            Ok(None) => false,
            Err(e) => {
                tracing::warn!(error = %e, workflow_execution_id = %run, "the run's record could not be read; its image is built with no layer cache");
                false
            }
        }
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

/// AEGIS ADR-174 D6, Update of 2026-12-22: the publish binding a person
/// wrote for a Carbon tree at its cutover (Carbon Forge ADR-0229 D1.6),
/// given to a run of that tree's pipelines:
/// - only to a run a workload started, whose attested `sub` names the tree
///   ([`choose_publish_binding`]) and whose token's `deploy_environment`
///   says true (Carbon Forge ADR-0229 D1.3, D1.6: never an automatic run of
///   a tree still shadowing; a manual run a person starts is no shadow);
/// - never to a proposed run (Carbon Forge ADR-0217 D2.4), nor to a run that
///   carries a lane's code, which nobody reviewed ([`carries_lane_code`];
///   that ADR's Update of 2026-12-23): trunk and cut runs push;
/// - only for a destination the binding admits; a destination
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
        let workload = execution.workload_initiator.as_ref();
        if is_proposed(&execution.input) || carries_lane_code(&execution.input, workload) {
            return Ok(None);
        }
        // Carbon Forge ADR-0229 D1.3, D1.6: only a run whose token says it
        // may have its deploy environment is given a binding.
        let Some(workload) = workload.filter(|workload| workload.deploy_environment()) else {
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
            layer_cache: false,
            tag: "localhost/aegis-run/x/app".to_string(),
            timeout: None,
            limits: BuildLimits::default(),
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

    #[test]
    fn a_run_that_has_ended_builds_nothing() {
        let run = uuid::Uuid::nil();
        for status in [ExecutionStatus::Pending, ExecutionStatus::Running] {
            assert_eq!(goes_on(run, &status), Ok(()));
        }
        for status in [
            ExecutionStatus::Completed,
            ExecutionStatus::Failed,
            ExecutionStatus::Cancelled,
        ] {
            assert!(goes_on(run, &status).unwrap_err().contains("has ended"));
        }
    }

    /// One request the engine double was sent: method, path, query, body.
    type Sent = (String, String, HashMap<String, String>, Value);

    /// An engine on loopback that answers what Podman's API does and records
    /// each request. Its holder container has the network namespace `sandbox`
    /// and ends when it is killed.
    async fn engine(sandbox: &'static str) -> (NodeImageEngine, Arc<std::sync::Mutex<Vec<Sent>>>) {
        engine_showing(sandbox, None).await
    }

    /// [`engine`], whose builds print `shown` as their memory limit; `None`:
    /// the limit they were asked for with.
    async fn engine_showing(
        sandbox: &'static str,
        shown: Option<&'static str>,
    ) -> (NodeImageEngine, Arc<std::sync::Mutex<Vec<Sent>>>) {
        engine_on("2", sandbox, shown).await
    }

    /// [`engine_showing`] on a host of cgroup version `cgroup`. What it shows
    /// after `error:` is the engine's error, and the build fails with it.
    async fn engine_on(
        cgroup: &'static str,
        sandbox: &'static str,
        shown: Option<&'static str>,
    ) -> (NodeImageEngine, Arc<std::sync::Mutex<Vec<Sent>>>) {
        engine_with(cgroup, sandbox, shown, true).await
    }

    /// [`engine_on`], whose holder container ends when it is killed only where
    /// `ends` says so.
    async fn engine_with(
        cgroup: &'static str,
        sandbox: &'static str,
        shown: Option<&'static str>,
        ends: bool,
    ) -> (NodeImageEngine, Arc<std::sync::Mutex<Vec<Sent>>>) {
        use axum::http::{Method, StatusCode, Uri};
        let sent = Arc::new(std::sync::Mutex::new(Vec::<Sent>::new()));
        let seen = sent.clone();
        let answer = move |method: Method, uri: Uri, asked: axum::body::Bytes| {
            let seen = seen.clone();
            async move {
                let path = uri.path().to_string();
                let query = uri.query().unwrap_or_default();
                let query: HashMap<String, String> = url::form_urlencoded::parse(query.as_bytes())
                    .into_owned()
                    .collect();
                let asked = serde_json::from_slice(&asked).unwrap_or(Value::Null);
                let (status, body) = if path.ends_with("/containers/create") {
                    let created = serde_json::json!({"Id": "holder", "Warnings": []});
                    (StatusCode::CREATED, created.to_string())
                } else if path.ends_with("/containers/holder/json") {
                    // Each build has a holder of its own, under the same id.
                    let killed = seen
                        .lock()
                        .unwrap()
                        .iter()
                        .rev()
                        .map(|(_, path, _, _)| path)
                        .find(|path| path.ends_with("/kill") || path.ends_with("/create"))
                        .is_some_and(|path| path.ends_with("/kill"));
                    let shown = if ends && killed {
                        serde_json::json!({"Id": "holder", "State": {"Running": false, "Pid": 0}})
                    } else {
                        serde_json::json!({
                            "Id": "holder",
                            "State": {"Running": true, "Pid": 4242},
                            "NetworkSettings": {"SandboxKey": sandbox}
                        })
                    };
                    (StatusCode::OK, shown.to_string())
                } else if path.ends_with("/containers/json") {
                    let left = serde_json::json!([{"Id": "holder"}]);
                    (StatusCode::OK, left.to_string())
                } else if path.ends_with("/build") {
                    let asked_for = query.get("memory").map(String::as_str);
                    let limit = shown.or(asked_for).unwrap_or_default();
                    let step = match limit.strip_prefix("error:") {
                        Some(error) => serde_json::json!({
                            "error": error,
                            "errorDetail": {"message": error}
                        }),
                        None => serde_json::json!({"stream": format!("STEP 1/1\n{limit}\n")}),
                    };
                    (StatusCode::OK, format!("{step}\n"))
                } else if path.ends_with("/info") {
                    let info = serde_json::json!({
                        "CgroupVersion": cgroup,
                        "SecurityOptions": ["name=rootless"]
                    });
                    (StatusCode::OK, info.to_string())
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
        let engine = NodeImageEngine::new(docker, "holder-image:1", "node-7");
        (engine, sent)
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
        let ended = at("POST", "/containers/holder/kill");
        assert!(created < started && started < built && built < ended && ended < removed);

        let holder = &sent[created].3;
        assert_eq!(holder["Image"], "holder-image:1");
        assert_eq!(holder["HostConfig"]["NetworkMode"], "aegis-run-net");
        assert_eq!(holder["HostConfig"]["Dns"], serde_json::json!(["10.9.0.1"]));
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
            serde_json::json!([
                {
                    "Name": "network",
                    "Host": false,
                    "Path": "/run/user/1000/netns/netns-1"
                },
                {"Name": "pid", "Host": false, "Path": "/proc/4242/ns/pid"}
            ])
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
        let (_, _, _, holder) = sent
            .iter()
            .find(|(_, path, _, _)| path.ends_with("/containers/create"))
            .expect("a build with no network has a holder too");
        assert_eq!(holder["HostConfig"]["NetworkMode"], "none");
        assert!(holder["HostConfig"]["Dns"].is_null());
        assert_eq!(holder["Labels"][HOLDER_LABEL], "node-7");
        // A `RUN` may take the holder's user: what it could run in there is
        // held too.
        assert_eq!(holder["HostConfig"]["Memory"], 32 * 1_048_576);
        assert_eq!(holder["HostConfig"]["MemorySwap"], 32 * 1_048_576);
        assert_eq!(holder["HostConfig"]["PidsLimit"], 16);
        assert_eq!(holder["HostConfig"]["CpuPeriod"], 100_000);
        assert_eq!(holder["HostConfig"]["CpuQuota"], 10_000);
        let (_, _, query, _) = sent
            .iter()
            .find(|(_, path, _, _)| path.ends_with("/build"))
            .expect("the build is asked for");
        assert_eq!(query["networkmode"], "NetworkDisabled");
        let namespaces: Value = serde_json::from_str(&query["nsoptions"]).unwrap();
        assert_eq!(
            namespaces,
            serde_json::json!([
                {"Name": "network", "Host": false},
                {"Name": "pid", "Host": false, "Path": "/proc/4242/ns/pid"}
            ])
        );
        assert!(!query.contains_key("dnsservers"));
    }

    #[tokio::test]
    async fn what_an_earlier_build_left_is_ended_by_its_label() {
        let (engine, sent) = engine("").await;
        assert_eq!(engine.clear().await, Ok(()));
        let sent = sent.lock().unwrap();
        let (_, _, query, _) = sent
            .iter()
            .find(|(_, path, _, _)| path.ends_with("/containers/json"))
            .expect("the engine is asked what is left");
        let filters: Value = serde_json::from_str(&query["filters"]).unwrap();
        assert_eq!(
            filters,
            serde_json::json!({"label": [format!("{HOLDER_LABEL}=node-7")]})
        );
        assert_eq!(query["all"], "true");
        assert!(sent
            .iter()
            .any(|(_, path, _, _)| path.ends_with("/containers/holder/kill")));
    }

    /// Asking the engine to end it is not enough: it is seen to have ended.
    #[tokio::test]
    async fn a_program_that_does_not_end_is_said_to_run_still() {
        let (mut engine, _) = engine_with("2", "", None, false).await;
        engine.end_timeout = Duration::from_millis(300);
        let left = engine.clear().await.unwrap_err();
        assert!(left.contains("still runs"), "{left}");
    }

    /// A rootless Podman, for a test that needs one: where
    /// `AEGIS_TEST_PODMAN_SOCKET` names its socket. It must where
    /// `AEGIS_TEST_PODMAN` is set, as CI sets both.
    fn podman() -> Option<Docker> {
        let Ok(socket) = std::env::var("AEGIS_TEST_PODMAN_SOCKET") else {
            assert!(
                std::env::var_os("AEGIS_TEST_PODMAN").is_none(),
                "AEGIS_TEST_PODMAN is set and AEGIS_TEST_PODMAN_SOCKET is not"
            );
            eprintln!("SKIPPED: AEGIS_TEST_PODMAN_SOCKET is not set. This test ran nothing.");
            return None;
        };
        Some(Docker::connect_with_unix(&socket, 120, bollard::API_DEFAULT_VERSION).unwrap())
    }

    /// An engine on `docker` whose holders are `owner`'s.
    fn podman_engine(docker: &Docker, owner: &str) -> NodeImageEngine {
        let image = crate::application::git_test_server::STEP_TEST_IMAGE;
        NodeImageEngine::new(docker.clone(), image, owner)
    }

    /// A build in `dir`, with no network, of one `RUN` after the other.
    fn build_running(dir: &Path, runs: &[String]) -> EngineBuild {
        let mut build = build_here(dir, BuildNetwork::None);
        // The build file below has no stage of a name.
        build.target = None;
        build.tag = format!("localhost/aegis-test/{}", uuid::Uuid::new_v4());
        let image = crate::application::git_test_server::STEP_TEST_IMAGE;
        let mut text = format!("FROM {image}\nUSER 0\nENV AEGIS_TEST={}\n", build.tag);
        for run in runs {
            text.push_str(&format!("RUN {run}\n"));
        }
        std::fs::write(dir.join("Dockerfile"), text).unwrap();
        build
    }

    /// Whether a `sleep` of `seconds` runs, as `/proc` shows it: the tests
    /// must see the processes of the Podman they use.
    fn sleeps(seconds: &str) -> bool {
        let programs = std::fs::read_dir("/proc").unwrap().flatten();
        programs
            .filter_map(|program| std::fs::read(program.path().join("cmdline")).ok())
            .any(|line| {
                let mut words = line.split(|byte| *byte == 0);
                words.next() == Some(b"sleep".as_slice())
                    && words.next() == Some(seconds.as_bytes())
            })
    }

    /// Wait until [`sleeps`]; false when it does not within 40 seconds.
    async fn seen_to_sleep(seconds: &str) -> bool {
        for _ in 0..400 {
            if sleeps(seconds) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// ADR-174 D7: no two builds at one time, so what a build stopped at its
    /// timeout was running has ended before its answer. Podman goes on with a
    /// build whose request was closed.
    #[tokio::test]
    async fn a_build_stopped_at_its_timeout_leaves_no_program_running() {
        let Some(docker) = podman() else { return };
        let engine = podman_engine(&docker, "stopped");
        engine.pull_holder().await.unwrap();
        // It ends by itself after two minutes, and no other program sleeps so.
        let seconds = format!("120.{}1", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let mut build = build_running(dir.path(), &[format!("sleep {seconds}")]);
        build.timeout = Some(Duration::from_secs(20));
        let (result, seen) = tokio::join!(engine.build(build), seen_to_sleep(&seconds));
        assert!(seen, "the build's program was never seen: {result:?}");
        assert!(
            matches!(result, EngineBuildResult::TimedOut { .. }),
            "{result:?}"
        );
        assert!(!sleeps(&seconds), "the stopped build's program still runs");
    }

    /// A core that starts again knows its earlier build by its node's name
    /// alone, and ends no other node's.
    #[tokio::test]
    async fn a_build_an_earlier_core_left_is_ended_and_another_nodes_is_not() {
        let Some(docker) = podman() else { return };
        let engine = podman_engine(&docker, "left");
        engine.pull_holder().await.unwrap();
        let seconds = format!("120.{}2", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let build = build_running(dir.path(), &[format!("sleep {seconds}")]);
        let restarting = async {
            let seen = seen_to_sleep(&seconds).await;
            podman_engine(&docker, "another").clear().await.unwrap();
            let kept = sleeps(&seconds);
            podman_engine(&docker, "left").clear().await.unwrap();
            (seen, kept, sleeps(&seconds))
        };
        let (result, (seen, kept, runs)) = tokio::join!(engine.build(build), restarting);
        assert!(seen, "the build's program was never seen: {result:?}");
        assert!(kept, "another node's core ended the build's program");
        assert!(!runs, "the earlier core's program still runs");
        assert!(
            matches!(result, EngineBuildResult::Failed { .. }),
            "{result:?}"
        );
    }

    /// A `RUN` sees its build's holder, and as root there may kill what it
    /// runs. The holder stays, for the next `RUN` joins its namespace.
    #[tokio::test]
    async fn a_run_cannot_end_its_builds_holder() {
        let Some(docker) = podman() else { return };
        let engine = podman_engine(&docker, "killed");
        engine.pull_holder().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let runs = [
            "kill -9 -1; kill -9 1; kill 1; sleep 2".to_string(),
            "true".to_string(),
        ];
        let result = engine.build(build_running(dir.path(), &runs)).await;
        assert!(
            matches!(result, EngineBuildResult::Built { .. }),
            "{result:?}"
        );
        if let EngineBuildResult::Built { image_id, .. } = &result {
            engine.remove(image_id).await;
        }
    }

    /// The `RUN`s of a build share one process namespace; what one leaves
    /// running still ends with it.
    #[tokio::test]
    async fn a_program_one_run_leaves_is_gone_at_the_next() {
        let Some(docker) = podman() else { return };
        let engine = podman_engine(&docker, "two-runs");
        engine.pull_holder().await.unwrap();
        let seconds = format!("120.{}3", std::process::id());
        let dir = tempfile::tempdir().unwrap();
        let runs = [
            format!("sleep {seconds} >/dev/null 2>&1 & sleep 1; ps | grep '[s]leep {seconds}'"),
            format!("! ps | grep '[s]leep {seconds}'"),
        ];
        let result = engine.build(build_running(dir.path(), &runs)).await;
        assert!(
            matches!(result, EngineBuildResult::Built { .. }),
            "{result:?}"
        );
        assert!(!sleeps(&seconds), "a finished build's program still runs");
        if let EngineBuildResult::Built { image_id, .. } = &result {
            engine.remove(image_id).await;
        }
    }

    /// ADR-174 D7, Update of 2026-12-24 (second). Podman puts these on the
    /// container of each `RUN`; `memswap` is memory and swap together.
    #[tokio::test]
    async fn a_build_is_asked_for_with_its_memory_and_cpu_and_no_added_swap() {
        let (engine, sent) = engine("").await;
        let dir = tempfile::tempdir().unwrap();
        let _ = engine
            .build(build_here(dir.path(), BuildNetwork::None))
            .await;
        let sent = sent.lock().unwrap();
        let (_, _, query, _) = sent
            .iter()
            .find(|(_, path, _, _)| path.ends_with("/build"))
            .expect("the build is asked for");
        let asked = |key: &str| query.get(key).map(String::as_str);
        assert_eq!(asked("memory"), Some("2147483648"));
        assert_eq!(asked("memswap"), Some("2147483648"));
        assert_eq!(asked("cpuperiod"), Some("100000"));
        assert_eq!(asked("cpuquota"), Some("100000"));
        assert_eq!(asked("jobs"), Some("1"), "one RUN at a time");
    }

    /// How many builds the engine was asked for.
    fn builds(sent: &std::sync::Mutex<Vec<Sent>>) -> usize {
        let sent = sent.lock().unwrap();
        sent.iter()
            .filter(|(_, path, _, _)| path.ends_with("/build"))
            .count()
    }

    #[tokio::test]
    async fn an_engine_that_holds_a_limit_is_asked_to_show_it_once() {
        let (engine, sent) = engine("").await;
        let limits = BuildLimits::default();
        assert_eq!(engine.holds(limits).await, Ok(()));
        assert_eq!(engine.holds(limits).await, Ok(()));
        assert_eq!(builds(&sent), 1);
        let other = BuildLimits {
            cpu_millis: 500,
            ..limits
        };
        assert_eq!(engine.holds(other).await, Ok(()));
        assert_eq!(builds(&sent), 2, "another limit is shown again");
    }

    #[tokio::test]
    async fn an_engine_that_passes_over_the_limit_is_found_out_and_asked_again() {
        let (engine, sent) = engine_showing("", Some("max")).await;
        for _ in 0..2 {
            let seen = engine.holds(BuildLimits::default()).await.unwrap_err();
            assert!(seen.contains("'max'"), "{seen}");
        }
        assert_eq!(builds(&sent), 2);
    }

    /// An engine's error ends with an empty line, which says nothing.
    const NO_LIMIT_FILE: &str = "error:cat: can't open '/sys/fs/cgroup/memory.max': No such file or directory\nwhile running runtime: exit status 1\n";

    #[tokio::test]
    async fn a_limit_that_cannot_be_shown_is_refused_with_what_the_engine_printed() {
        let (engine, _) = engine_showing("", Some(NO_LIMIT_FILE)).await;
        let seen = engine.holds(BuildLimits::default()).await.unwrap_err();
        for said in ["No such file or directory", "exit status 1"] {
            assert!(seen.contains(said), "{seen}");
        }
        assert!(!seen.contains("cgroup v1"), "{seen}");
    }

    #[test]
    fn a_failed_build_that_printed_nothing_is_said_to_have() {
        assert_eq!(last_words(" \n\n"), "the engine printed nothing");
        assert_eq!(last_words("a\nb\n\nc\nd\n\n"), "b; c; d");
    }

    /// An operator of their own server meets this one: a rootless engine has
    /// no memory controller on cgroup v1, whatever its version.
    #[tokio::test]
    async fn an_engine_on_cgroup_v1_is_refused_by_that_name() {
        for shown in [NO_LIMIT_FILE, "max"] {
            let (engine, _) = engine_on("1", "", Some(shown)).await;
            let seen = engine.holds(BuildLimits::default()).await.unwrap_err();
            assert!(
                seen.contains("cgroup v1") && seen.contains("memory controller"),
                "{seen}"
            );
        }
    }

    /// The one test here that shows a real engine setting the limit.
    #[tokio::test]
    async fn a_rootless_podman_holds_a_build_to_its_memory() {
        use crate::infrastructure::test_podman::podman_4;
        let Some(docker) = podman() else { return };
        // Podman 3.4's Buildah drops every limit of a rootless build
        // (`setupRootlessSpecChanges`), so there is nothing to show.
        let version = docker.version().await.unwrap().version;
        if !podman_4("a_rootless_podman_holds_a_build_to_its_memory", version) {
            return;
        }
        let engine = podman_engine(&docker, "limits");
        let limits = BuildLimits {
            memory_bytes: 64 * 1_048_576,
            cpu_millis: 500,
        };
        assert_eq!(engine.holds(limits).await, Ok(()));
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

    /// AEGIS ADR-174, second Update of 2026-12-23: whose build may read the
    /// layers earlier builds left, by what the engine is asked for.
    mod layer_cache {
        use super::*;
        use crate::application::run_image_build::{
            BuildSources, ImageBuildOutcome, RunImageBuildInput, RunImageBuildUseCase,
        };
        use crate::domain::node_config::ImageBuildsConfig;
        use crate::domain::workflow::{ImageBuildSource, WorkflowExecution};
        use crate::infrastructure::repositories::{
            InMemoryWorkflowExecutionRepository, InMemoryWorkflowRepository,
        };
        use crate::infrastructure::workflow_parser::WorkflowParser;
        use serde_json::json;

        const WORKFLOW: &str = r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: images
  version: "1.0.0"
spec:
  initial_state: APP_IMAGE
  states:
    APP_IMAGE:
      kind: image.build
      name: app
      source: { tree: repos/app, revision: '8223' }
      context: .
      file: Dockerfile
      platforms: [linux/amd64]
      destination: acme/app
      transitions: []
"#;

        struct Source(std::path::PathBuf);

        #[async_trait]
        impl BuildSources for Source {
            async fn checkout(
                &self,
                _tenant_id: &TenantId,
                _run: uuid::Uuid,
                _source: &ImageBuildSource,
            ) -> Result<SourceCheckout, String> {
                Ok(SourceCheckout {
                    root: self.0.clone(),
                    _keep: None,
                })
            }
        }

        /// The engine's `nocache` for the build of a run started with `input`.
        async fn nocache_of(input: Value) -> Option<String> {
            let tenant = TenantId::new("acme").unwrap();
            let workflow = WorkflowParser::parse_yaml(WORKFLOW).unwrap();
            let workflows = Arc::new(InMemoryWorkflowRepository::new());
            workflows.save_for_tenant(&tenant, &workflow).await.unwrap();
            let executions = Arc::new(InMemoryWorkflowExecutionRepository::new());
            let run = uuid::Uuid::new_v4();
            let mut execution =
                WorkflowExecution::new(&workflow, ExecutionId(run), input, "zaru-pro".to_string());
            execution.tenant_id = tenant.clone();
            executions
                .save_for_tenant(&tenant, &execution)
                .await
                .unwrap();

            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
            let (engine, sent) = engine("").await;
            let use_case = RunImageBuildUseCase::new(
                "node-7",
                Some(ImageBuildsConfig {
                    tenant: "acme".to_string(),
                    ..Default::default()
                }),
                Arc::new(RecordedRunStates::new(executions, workflows)),
                Arc::new(engine),
                Arc::new(Source(dir.path().to_path_buf())),
                Arc::new(NoPublishBindings),
                Arc::new(NoStepNetworks),
                Arc::new(LoggedBuildMinutes),
            );
            let output = use_case
                .run(RunImageBuildInput {
                    workflow_execution_id: run,
                    tenant_id: tenant,
                    state_name: StateName::new("APP_IMAGE").unwrap(),
                    name: "app".to_string(),
                    source: ImageBuildSource {
                        tree: "repos/app".to_string(),
                        revision: "8223".to_string(),
                    },
                    context: ".".to_string(),
                    file: "Dockerfile".to_string(),
                    target: None,
                    platforms: vec!["linux/amd64".to_string()],
                    build_args: BTreeMap::new(),
                    destination: "acme/app".to_string(),
                    network: NetworkPolicy::deny_all(),
                    timeout: None,
                })
                .await;
            assert!(
                matches!(output.outcome, ImageBuildOutcome::Built { .. }),
                "{output:?}"
            );
            let sent = sent.lock().unwrap();
            // The build before it shows the engine's limit.
            let (_, _, query, _) = sent
                .iter()
                .rev()
                .find(|(_, path, query, _)| {
                    path.ends_with("/build")
                        && query.get("t").is_some_and(|tag| tag.contains("aegis-run"))
                })
                .expect("the build is asked for");
            query.get("nocache").cloned()
        }

        #[tokio::test]
        async fn only_a_lanes_or_a_proposed_runs_build_reads_the_layers_of_others() {
            for input in [
                json!({ "carbon_pipeline": { "event": "lane.landed" } }),
                json!({ "carbon_pipeline": { "event": "cut.taken", "cut": "v1" } }),
                json!({ "carbon_pipeline": { "event": "cut.prepared", "cut": "v1" } }),
                json!({}),
            ] {
                let nocache = nocache_of(input.clone()).await;
                assert_eq!(nocache.as_deref(), Some("true"), "{input}");
            }
            for input in [
                json!({ "carbon_pipeline": { "event": "lane.updated", "lane": "feat/x" } }),
                json!({ "carbon_pipeline": { "event": "lane.landed", "proposed": true } }),
                json!({ "trees": [{ "workspace": "w", "path": "app", "lane": "feat/x" }] }),
            ] {
                let nocache = nocache_of(input.clone()).await;
                assert_ne!(nocache.as_deref(), Some("true"), "{input}");
            }
        }

        #[tokio::test]
        async fn a_run_whose_record_cannot_be_read_reads_no_layer_of_others() {
            let states = RecordedRunStates::new(
                Arc::new(InMemoryWorkflowExecutionRepository::new()),
                Arc::new(InMemoryWorkflowRepository::new()),
            );
            let tenant = TenantId::new("acme").unwrap();
            assert!(
                !states
                    .reads_layer_cache(&tenant, uuid::Uuid::new_v4())
                    .await
            );
        }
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
            let tenant = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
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
            run_saying(h, sub, pipeline, deploy, Some("trunk")).await
        }

        /// As [`run_deploying`], its token's `run_on` claim `run_on`.
        async fn run_saying(
            h: &Harness,
            sub: Option<String>,
            pipeline: Value,
            deploy: Option<bool>,
            run_on: Option<&str>,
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
                src: {
                    let mut src = json!({ "iss": "https://carbonforge.dev", "sub": sub });
                    if let Some(flag) = deploy {
                        src["deploy_environment"] = json!(flag);
                    }
                    if let Some(on) = run_on {
                        src["run_on"] = json!(on);
                    }
                    src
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

        /// Carbon Forge ADR-0217, Update of 2026-12-23, C1,
        /// C4: a run whose token says it is a lane's, or does not say, is
        /// given no binding though its input names no lane.
        #[tokio::test]
        async fn a_run_whose_token_does_not_say_trunk_gets_no_binding() {
            let h = harness(Some("ghp_not-shown")).await;
            for run_on in [Some("lane"), None] {
                let run = run_saying(&h, Some(sub(TREE)), trunk(), Some(true), run_on).await;
                assert_eq!(
                    h.source
                        .binding_for(&h.tenant, run, "nuclear-notes/app")
                        .await
                        .unwrap(),
                    None,
                    "{run_on:?}"
                );
            }
        }

        /// A run that carries a lane's code by its files, or because of the
        /// run it was started from, is given no binding though its workload
        /// is the trunk's.
        #[tokio::test]
        async fn a_run_that_carries_a_lanes_code_by_its_input_gets_no_binding() {
            let h = harness(Some("ghp_not-shown")).await;
            for (key, value) in [
                ("aegis_started_from", json!({ "as": "lane" })),
                (
                    "trees",
                    json!([{ "workspace": WORKSPACE, "path": "app", "lane": "feat/x" }]),
                ),
            ] {
                let run = run(&h, Some(sub(TREE)), trunk()).await;
                let mut execution = h
                    .executions
                    .find_by_id_for_tenant(&h.tenant, ExecutionId(run))
                    .await
                    .unwrap()
                    .unwrap();
                execution.input[key] = value;
                h.executions
                    .save_for_tenant(&h.tenant, &execution)
                    .await
                    .unwrap();
                assert_eq!(
                    h.source
                        .binding_for(&h.tenant, run, "nuclear-notes/app")
                        .await
                        .unwrap(),
                    None,
                    "{key}"
                );
            }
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
