// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Run an `image.build` state on this node's rootless engine (AEGIS ADR-174)
//!
//! The interpreter's own step: the worker calls it for a state whose kind is
//! ImageBuild, with the state's fields rendered. Every rule is checked again
//! here, whatever the sender checked, and every refusal comes before any
//! work. In order:
//! - the registration rules (ADR-162 D1, D3);
//! - the build host, its rootless engine and its one tenant (D1, D2);
//! - the source, the run's tree at its revision, with no symbolic link
//!   leaving the context (D3);
//! - every `FROM` pinned (D4) and one the tenant may name, and no `ADD` the
//!   engine would fetch (D5);
//! - the publish binding (D6).
//!
//! The build's `RUN` containers join the run's step network at the one
//! address the build is given, bound to the state's policy, with the network
//! layer as their DNS server and proxy, or have no network at all; none has
//! the host's (D5). The state's timeout bounds the build and its wait for
//! that address, and the build minutes are recorded on the run for its
//! tenant (D7).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::application::run_container_step::StepNetworks;
use crate::domain::image_build::check_remote_add;
use crate::domain::image_build::{
    admit_build, check_build_file, check_build_file_name, check_run_networks, images_fetched,
    BuildOutput, EngineMode, LocalImages,
};
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::node_config::ImageBuildsConfig;
use crate::domain::run_tree::VerifiedFile;
use crate::domain::runtime::RunEndpoint;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{image_build_refusal, ImageBuildSource, StateName};

/// The most of the engine's output a result carries: its last 1 MiB.
pub const BUILD_LOG_LIMIT: usize = 1024 * 1024;

/// An `image.build` state as the worker sends it, rendered, with the tenant
/// and run taken from the workflow execution, never from the request.
#[derive(Debug, Clone)]
pub struct RunImageBuildInput {
    pub workflow_execution_id: uuid::Uuid,
    pub tenant_id: TenantId,
    pub state_name: StateName,
    pub name: String,
    pub source: ImageBuildSource,
    pub context: String,
    pub file: String,
    pub target: Option<String>,
    pub platforms: Vec<String>,
    pub build_args: BTreeMap<String, String>,
    pub destination: String,
    /// The state's policy; [`NetworkPolicy::deny_all`]: no network.
    pub network: NetworkPolicy,
    /// The state's bound; `None`: no bound from the state.
    pub timeout: Option<Duration>,
}

/// How a build ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageBuildOutcome {
    /// Built, and pushed under a binding when there is one.
    Built {
        output: BuildOutput,
        /// The image's id in the build host's store, `sha256:<64 hex>`.
        image_id: String,
    },
    /// Refused before any work, in its own sentence.
    Refused(String),
    /// The engine ran and the build or its push failed.
    Failed(String),
    /// Stopped at the state's timeout; its partial image removed.
    TimedOut(String),
}

/// What a build answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunImageBuildOutput {
    pub outcome: ImageBuildOutcome,
    /// The build host.
    pub node_id: String,
    pub duration_ms: u64,
    /// The engine's output, its last [`BUILD_LOG_LIMIT`] bytes.
    pub log: String,
}

/// Where a build's `RUN` containers are attached (D5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildNetwork {
    /// No network: `--network none`.
    None,
    /// The run's step network, bound to the state's policy.
    Step(RunEndpoint),
}

/// One build, as the engine is asked for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineBuild {
    /// The build context, a directory on this host.
    pub context_dir: PathBuf,
    /// The build file, a file on this host.
    pub file: PathBuf,
    pub target: Option<String>,
    pub platforms: Vec<String>,
    pub build_args: BTreeMap<String, String>,
    pub network: BuildNetwork,
    /// The name the run owns the image under in the build host's store.
    pub tag: String,
    pub timeout: Option<Duration>,
}

/// An engine's build that ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineBuildResult {
    Built {
        image_id: String,
        log: String,
    },
    Failed {
        log: String,
    },
    /// Stopped at its timeout; the engine removed what it had built.
    TimedOut {
        log: String,
    },
}

/// A registry and the credentials to push to it (D6): the run's, never the
/// state's.
#[derive(Clone, PartialEq, Eq)]
pub struct PublishBinding {
    pub registry: String,
    pub username: String,
    pub password: String,
    /// The archive commit of the run's cut, when the run rendered one: the
    /// push also tags the image with it (ADR-174 D6, Update of 2026-12-22).
    /// The output stays named by its digest.
    pub source_tag: Option<String>,
}

impl std::fmt::Debug for PublishBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishBinding")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .field("source_tag", &self.source_tag)
            .finish_non_exhaustive()
    }
}

/// The node's container engine, as its unprivileged user (D1). The engine
/// never pulls a tag (D4).
#[async_trait]
pub trait ImageEngine: Send + Sync {
    /// Whether the engine runs rootless.
    async fn mode(&self) -> Result<EngineMode, String>;
    async fn build(&self, build: EngineBuild) -> EngineBuildResult;
    /// Push `image_id` as `reference`, and as `reference:<source tag>` when
    /// the binding names one; answers the manifest digest.
    async fn push(
        &self,
        image_id: &str,
        reference: &str,
        binding: &PublishBinding,
    ) -> Result<String, String>;
}

/// A build's source on this host: the run's tree at its revision (D3).
pub struct SourceCheckout {
    pub root: PathBuf,
    /// Whatever keeps the checkout on disk, dropped with it.
    pub _keep: Option<Box<dyn std::any::Any + Send + Sync>>,
}

impl SourceCheckout {
    /// `files`, by their paths relative to the source's root, written into a
    /// new directory of this host's own for the run `run`, which is removed
    /// when the checkout is dropped. A path that does not stay inside the
    /// source is refused, and nothing written is kept.
    pub async fn written(
        run: uuid::Uuid,
        files: BTreeMap<String, VerifiedFile>,
    ) -> Result<Self, String> {
        let name = format!("aegis-image-build-{run}-{}", uuid::Uuid::new_v4());
        let root = std::env::temp_dir().join(name);
        let keep = RemovedOnDrop(root.clone());
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|e| format!("the source could not be written: {e}"))?;
        for (path, file) in files {
            if !stays_inside(&path) {
                return Err(format!(
                    "the source names the path '{path}', which does not stay inside it"
                ));
            }
            let at = root.join(&path);
            if let Some(parent) = at.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| format!("the source could not be written at '{path}': {e}"))?;
            }
            tokio::fs::write(&at, file.bytes)
                .await
                .map_err(|e| format!("the source could not be written at '{path}': {e}"))?;
            // The file keeps the mode the run's tree holds it with (AEGIS
            // ADR-147 Update `tree-modes-and-links-2026-12-22`, L4).
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                tokio::fs::set_permissions(&at, std::fs::Permissions::from_mode(file.mode))
                    .await
                    .map_err(|e| format!("the source could not be written at '{path}': {e}"))?;
            }
        }
        Ok(Self {
            root,
            _keep: Some(Box::new(keep)),
        })
    }
}

/// Whether `path` stays inside the directory it is relative to: relative,
/// with no empty, `.` or `..` component.
fn stays_inside(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// A directory removed, with everything in it, when this is dropped.
struct RemovedOnDrop(PathBuf);

impl Drop for RemovedOnDrop {
    fn drop(&mut self) {
        let Err(e) = std::fs::remove_dir_all(&self.0) else {
            return;
        };
        if e.kind() != std::io::ErrorKind::NotFound {
            tracing::warn!(path = %self.0.display(), error = %e, "an image build's source was not removed");
        }
    }
}

#[async_trait]
pub trait BuildSources: Send + Sync {
    /// The run's tree at `source`'s revision, as a directory on this host;
    /// refused, in its own sentence, when `source` is not the run's tree.
    async fn checkout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        source: &ImageBuildSource,
    ) -> Result<SourceCheckout, String>;
}

#[async_trait]
pub trait PublishBindings: Send + Sync {
    /// The run's publish binding for `destination`, from its environment;
    /// `None`: nothing is pushed.
    async fn binding_for(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        destination: &str,
    ) -> Result<Option<PublishBinding>, String>;
}

#[async_trait]
pub trait BuildMinutes: Send + Sync {
    /// Record `duration` of build on the run, for its tenant (D7).
    async fn record(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        duration: Duration,
    );
}

#[async_trait]
pub trait RunStates: Send + Sync {
    /// `Ok` when `state` is an ImageBuild state of the run's registered
    /// manifest version; else the sentence the build is refused with. The
    /// state's name is the worker's claim, read against the run's own record.
    async fn image_build_state(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
    ) -> Result<(), String>;
}

/// The refusal of a node that runs no image builds at all.
pub const NO_IMAGE_BUILDS: &str = "This node is not a build host: an image.build state runs only on a node whose configuration sets spec.image_builds.";

/// The name the run owns its image under in the build host's store (D6).
pub fn run_image_tag(run: uuid::Uuid, state: &StateName) -> String {
    let state: String = state
        .as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    format!(
        "{}{state}",
        crate::domain::image_build::run_image_prefix(run)
    )
}

/// `log`'s last [`BUILD_LOG_LIMIT`] bytes, cut at a character boundary.
fn last_of(log: String) -> String {
    if log.len() <= BUILD_LOG_LIMIT {
        return log;
    }
    let mut start = log.len() - BUILD_LOG_LIMIT;
    while !log.is_char_boundary(start) {
        start += 1;
    }
    log[start..].to_string()
}

/// `relative` inside `root`, refused unless it stays there once every
/// symbolic link is followed.
fn inside(root: &Path, relative: &str, field: &str) -> Result<PathBuf, String> {
    let joined = root.join(relative);
    let resolved = joined
        .canonicalize()
        .map_err(|_| format!("{field} '{relative}' is not in the source"))?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "{field} '{relative}' leaves the source through a symbolic link"
        ));
    }
    Ok(resolved)
}

/// The first symbolic link under `context` whose target leaves it (D3).
fn link_leaving(context: &Path) -> Option<PathBuf> {
    let mut pending = vec![context.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                match path.canonicalize() {
                    Ok(target) if target.starts_with(context) => {}
                    _ => return Some(path),
                }
            } else if kind.is_dir() {
                pending.push(path);
            }
        }
    }
    None
}

/// Use case: run one `image.build` state on this node (AEGIS ADR-174).
pub struct RunImageBuildUseCase {
    node_id: String,
    config: Option<ImageBuildsConfig>,
    states: Arc<dyn RunStates>,
    engine: Arc<dyn ImageEngine>,
    sources: Arc<dyn BuildSources>,
    bindings: Arc<dyn PublishBindings>,
    networks: Arc<dyn StepNetworks>,
    minutes: Arc<dyn BuildMinutes>,
    /// This node's image store, which says which run built an unpushed base
    /// image. Unset: a build file naming one is refused.
    local_images: Option<Arc<dyn LocalImages>>,
}

impl RunImageBuildUseCase {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        node_id: impl Into<String>,
        config: Option<ImageBuildsConfig>,
        states: Arc<dyn RunStates>,
        engine: Arc<dyn ImageEngine>,
        sources: Arc<dyn BuildSources>,
        bindings: Arc<dyn PublishBindings>,
        networks: Arc<dyn StepNetworks>,
        minutes: Arc<dyn BuildMinutes>,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            config,
            states,
            engine,
            sources,
            bindings,
            networks,
            minutes,
            local_images: None,
        }
    }

    /// Read which run built each unpushed image from `images`, this node's
    /// store.
    pub fn with_local_images(mut self, images: Arc<dyn LocalImages>) -> Self {
        self.local_images = Some(images);
        self
    }

    fn answer(
        &self,
        outcome: ImageBuildOutcome,
        started: Instant,
        log: String,
    ) -> RunImageBuildOutput {
        RunImageBuildOutput {
            outcome,
            node_id: self.node_id.clone(),
            duration_ms: started.elapsed().as_millis() as u64,
            log: last_of(log),
        }
    }

    pub async fn run(&self, input: RunImageBuildInput) -> RunImageBuildOutput {
        let started = Instant::now();
        let refused = |sentence: String| {
            self.answer(ImageBuildOutcome::Refused(sentence), started, String::new())
        };

        if let Some(sentence) = image_build_refusal(
            &input.name,
            &input.source,
            &input.context,
            &input.file,
            &input.build_args,
            &input.destination,
        ) {
            return refused(sentence);
        }
        if input.source.revision.contains("{{") {
            return refused(format!(
                "source.revision '{}' was not rendered to a revision",
                input.source.revision
            ));
        }
        let run = input.workflow_execution_id;
        if let Err(sentence) = self
            .states
            .image_build_state(&input.tenant_id, run, &input.state_name)
            .await
        {
            return refused(sentence);
        }
        let engine = match self.engine.mode().await {
            Ok(mode) => mode,
            Err(e) => {
                return refused(format!(
                    "Node {}'s container engine did not answer: {e}",
                    self.node_id
                ))
            }
        };
        if let Err(sentence) = admit_build(
            &self.node_id,
            self.config.as_ref(),
            engine,
            &input.tenant_id,
        ) {
            return refused(sentence);
        }

        let checkout = match self
            .sources
            .checkout(&input.tenant_id, run, &input.source)
            .await
        {
            Ok(checkout) => checkout,
            Err(sentence) => return refused(sentence),
        };
        let root = match checkout.root.canonicalize() {
            Ok(root) => root,
            Err(e) => return refused(format!("the source could not be read: {e}")),
        };
        let context_dir = match inside(&root, &input.context, "context") {
            Ok(dir) => dir,
            Err(sentence) => return refused(sentence),
        };
        let file = match inside(&root, &input.file, "file") {
            Ok(file) => file,
            Err(sentence) => return refused(sentence),
        };
        let resolved = file
            .strip_prefix(&root)
            .unwrap_or(&file)
            .to_string_lossy()
            .into_owned();
        for name in [&input.file, &resolved] {
            if let Err(sentence) = check_build_file_name(name) {
                return refused(sentence);
            }
        }
        if let Some(link) = link_leaving(&context_dir) {
            let shown = link
                .strip_prefix(&root)
                .unwrap_or(&link)
                .display()
                .to_string();
            return refused(format!(
                "{shown} is a symbolic link that leaves the build context {}",
                input.context
            ));
        }
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) => return refused(format!("file '{}' could not be read: {e}", input.file)),
        };
        if let Err(sentence) = check_build_file(&input.file, &text) {
            return refused(sentence);
        }
        let fetched = match images_fetched(&input.file, &text, &input.build_args) {
            Ok(fetched) => fetched,
            Err(sentence) => return refused(sentence),
        };
        for (line, image) in &fetched {
            if let Err(sentence) = crate::domain::step_image::of_this_node()
                .admit_in_build_file(self.local_images.as_deref(), image, &input.tenant_id, run)
                .await
            {
                return refused(format!("{}, line {line}: {sentence}", input.file));
            }
        }
        if let Err(sentence) = check_run_networks(&input.file, &text) {
            return refused(sentence);
        }
        if let Err(sentence) = check_remote_add(&input.file, &text) {
            return refused(sentence);
        }
        let binding = match self
            .bindings
            .binding_for(&input.tenant_id, run, &input.destination)
            .await
        {
            Ok(binding) => binding,
            Err(sentence) => return refused(sentence),
        };
        let network = if input.network == NetworkPolicy::deny_all() {
            BuildNetwork::None
        } else {
            match self
                .networks
                .place_build(run, &input.tenant_id, &input.state_name, &input.network)
                .await
            {
                Ok(endpoint) => BuildNetwork::Step(endpoint),
                Err(sentence) => return refused(sentence),
            }
        };

        let tag = run_image_tag(run, &input.state_name);
        let built = self
            .engine
            .build(EngineBuild {
                context_dir,
                file,
                target: input.target.clone(),
                platforms: input.platforms.clone(),
                build_args: input.build_args.clone(),
                network: network.clone(),
                tag: tag.clone(),
                // What the wait for an address left of the state's bound.
                timeout: input
                    .timeout
                    .map(|bound| bound.saturating_sub(started.elapsed())),
            })
            .await;
        if let BuildNetwork::Step(endpoint) = &network {
            self.networks.release_build(run, endpoint).await;
        }

        let (outcome, log) = match built {
            EngineBuildResult::Failed { log } => (
                ImageBuildOutcome::Failed(format!("the build of {} failed", input.name)),
                log,
            ),
            EngineBuildResult::TimedOut { log } => (
                ImageBuildOutcome::TimedOut(format!(
                    "the build of {} ran past its timeout and was stopped",
                    input.name
                )),
                log,
            ),
            EngineBuildResult::Built { image_id, log } => match &binding {
                None => (
                    ImageBuildOutcome::Built {
                        output: BuildOutput::Local {
                            image_id: image_id.clone(),
                        },
                        image_id,
                    },
                    log,
                ),
                Some(binding) => {
                    let registry = binding.registry.trim_end_matches('/');
                    let destination = input.destination.trim_matches('/');
                    let reference = format!("{registry}/{destination}");
                    match self.engine.push(&image_id, &reference, binding).await {
                        Ok(digest) => (
                            ImageBuildOutcome::Built {
                                output: BuildOutput::Pushed {
                                    registry: registry.to_string(),
                                    destination: destination.to_string(),
                                    digest,
                                },
                                image_id,
                            },
                            log,
                        ),
                        Err(e) => (
                            ImageBuildOutcome::Failed(format!(
                                "{} was built but its push to {reference} failed: {e}",
                                input.name
                            )),
                            log,
                        ),
                    }
                }
            },
        };
        self.minutes
            .record(&input.tenant_id, run, &input.state_name, started.elapsed())
            .await;
        drop(checkout);
        self.answer(outcome, started, log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const IMAGE_ID: &str =
        "sha256:2222222222222222222222222222222222222222222222222222222222222222";
    const PUSHED: &str = "sha256:3333333333333333333333333333333333333333333333333333333333333333";

    struct Engine {
        mode: EngineMode,
        result: Mutex<Option<EngineBuildResult>>,
        builds: Mutex<Vec<EngineBuild>>,
        pushes: Mutex<Vec<(String, String, String)>>,
        /// The source tag each push was asked to carry.
        tags: Mutex<Vec<Option<String>>>,
    }

    impl Engine {
        fn new(mode: EngineMode, result: EngineBuildResult) -> Arc<Self> {
            Arc::new(Self {
                mode,
                result: Mutex::new(Some(result)),
                builds: Mutex::new(Vec::new()),
                pushes: Mutex::new(Vec::new()),
                tags: Mutex::new(Vec::new()),
            })
        }
        fn built() -> EngineBuildResult {
            EngineBuildResult::Built {
                image_id: IMAGE_ID.to_string(),
                log: "STEP 1/2: FROM scratch\n".to_string(),
            }
        }
    }

    #[async_trait]
    impl ImageEngine for Engine {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(self.mode)
        }
        async fn build(&self, build: EngineBuild) -> EngineBuildResult {
            self.builds.lock().unwrap().push(build);
            self.result.lock().unwrap().take().expect("one build")
        }
        async fn push(
            &self,
            image_id: &str,
            reference: &str,
            binding: &PublishBinding,
        ) -> Result<String, String> {
            self.pushes.lock().unwrap().push((
                image_id.to_string(),
                reference.to_string(),
                binding.username.clone(),
            ));
            self.tags.lock().unwrap().push(binding.source_tag.clone());
            Ok(PUSHED.to_string())
        }
    }

    struct Sources(PathBuf);

    #[async_trait]
    impl BuildSources for Sources {
        async fn checkout(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            source: &ImageBuildSource,
        ) -> Result<SourceCheckout, String> {
            if source.tree != "repos/app" {
                return Err(format!("{} is not this run's tree", source.tree));
            }
            Ok(SourceCheckout {
                root: self.0.clone(),
                _keep: None,
            })
        }
    }

    struct States(Option<String>);

    #[async_trait]
    impl RunStates for States {
        async fn image_build_state(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            state: &StateName,
        ) -> Result<(), String> {
            match &self.0 {
                Some(kind) => Err(format!(
                    "state {state} of this run is a {kind}, not an ImageBuild"
                )),
                None => Ok(()),
            }
        }
    }

    struct Bindings(Option<PublishBinding>);

    #[async_trait]
    impl PublishBindings for Bindings {
        async fn binding_for(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            _destination: &str,
        ) -> Result<Option<PublishBinding>, String> {
            Ok(self.0.clone())
        }
    }

    #[derive(Default)]
    struct Networks {
        /// The policies builds were placed under, as builds.
        placed: Mutex<Vec<NetworkPolicy>>,
        released: Mutex<Vec<RunEndpoint>>,
        /// What was placed as a ContainerRun step: never a build.
        steps: Mutex<Vec<NetworkPolicy>>,
        /// How long a build waits for its address.
        wait: Duration,
    }

    fn endpoint() -> RunEndpoint {
        RunEndpoint {
            network: "aegis-run-net".to_string(),
            address: std::net::Ipv4Addr::new(10, 9, 0, 5),
            nal_address: std::net::Ipv4Addr::new(10, 9, 0, 1),
        }
    }

    #[async_trait]
    impl StepNetworks for Networks {
        async fn place_step(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &TenantId,
            _state: &StateName,
            declared: &NetworkPolicy,
        ) -> Result<RunEndpoint, String> {
            self.steps.lock().unwrap().push(declared.clone());
            Ok(endpoint())
        }
        async fn release_step(&self, _run: uuid::Uuid, _endpoint: &RunEndpoint) {}
        async fn place_build(
            &self,
            _run: uuid::Uuid,
            _tenant_id: &TenantId,
            _state: &StateName,
            declared: &NetworkPolicy,
        ) -> Result<RunEndpoint, String> {
            tokio::time::sleep(self.wait).await;
            self.placed.lock().unwrap().push(declared.clone());
            Ok(endpoint())
        }
        async fn release_build(&self, _run: uuid::Uuid, endpoint: &RunEndpoint) {
            self.released.lock().unwrap().push(endpoint.clone());
        }
    }

    #[derive(Default)]
    struct Minutes(Mutex<Vec<(String, String)>>);

    #[async_trait]
    impl BuildMinutes for Minutes {
        async fn record(
            &self,
            tenant_id: &TenantId,
            _run: uuid::Uuid,
            state: &StateName,
            _duration: Duration,
        ) {
            self.0
                .lock()
                .unwrap()
                .push((tenant_id.as_str().to_string(), state.as_str().to_string()));
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        engine: Arc<Engine>,
        networks: Arc<Networks>,
        minutes: Arc<Minutes>,
        binding: Option<PublishBinding>,
        config: Option<ImageBuildsConfig>,
        state_kind: Option<String>,
    }

    impl Fixture {
        fn new(dockerfile: &str, engine: Arc<Engine>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("deploy")).unwrap();
            std::fs::write(dir.path().join("deploy/Dockerfile"), dockerfile).unwrap();
            std::fs::write(dir.path().join("main.txt"), "app").unwrap();
            Self {
                dir,
                engine,
                networks: Arc::new(Networks::default()),
                minutes: Arc::new(Minutes::default()),
                binding: None,
                config: Some(ImageBuildsConfig {
                    tenant: "acme".to_string(),
                }),
                state_kind: None,
            }
        }

        fn use_case(&self) -> RunImageBuildUseCase {
            RunImageBuildUseCase::new(
                "node-7",
                self.config.clone(),
                Arc::new(States(self.state_kind.clone())),
                self.engine.clone(),
                Arc::new(Sources(self.dir.path().to_path_buf())),
                Arc::new(Bindings(self.binding.clone())),
                self.networks.clone(),
                self.minutes.clone(),
            )
        }
    }

    fn pinned() -> String {
        format!("FROM alpine@sha256:{DIGEST} AS base\nRUN true\nFROM base\n")
    }

    fn input() -> RunImageBuildInput {
        RunImageBuildInput {
            workflow_execution_id: uuid::Uuid::nil(),
            tenant_id: TenantId::new("acme").unwrap(),
            state_name: StateName::new("APP_IMAGE").unwrap(),
            name: "app".to_string(),
            source: ImageBuildSource {
                tree: "repos/app".to_string(),
                revision: "8223".to_string(),
            },
            context: ".".to_string(),
            file: "deploy/Dockerfile".to_string(),
            target: None,
            platforms: vec!["linux/amd64".to_string()],
            build_args: BTreeMap::new(),
            destination: "acme/app".to_string(),
            network: NetworkPolicy::deny_all(),
            timeout: Some(Duration::from_secs(3600)),
        }
    }

    fn refusal(output: &RunImageBuildOutput) -> &str {
        match &output.outcome {
            ImageBuildOutcome::Refused(sentence) => sentence,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_node_that_is_no_build_host_refuses_before_the_engine_builds() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        fixture.config = None;
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("node-7"), "{output:?}");
        assert!(refusal(&output).contains("spec.image_builds"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
        assert!(fixture.minutes.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_state_that_is_no_image_build_of_the_runs_manifest_is_refused() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        fixture.state_kind = Some("ContainerRun".to_string());
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("not an ImageBuild"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_rootful_engine_refuses_before_any_build() {
        let fixture = Fixture::new(&pinned(), Engine::new(EngineMode::Rootful, Engine::built()));
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("runs as root"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn another_tenants_build_is_refused_on_a_build_host() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut other = input();
        other.tenant_id = TenantId::new("globex").unwrap();
        let output = fixture.use_case().run(other).await;
        assert!(refusal(&output).contains("tenant acme only"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_from_naming_a_tag_is_refused_with_its_line_before_the_build() {
        let fixture = Fixture::new(
            "# app\nFROM localhost/nuclear-notes/app:cf-current\n",
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let output = fixture.use_case().run(input()).await;
        assert!(
            refusal(&output).starts_with("deploy/Dockerfile, line 2:"),
            "{output:?}"
        );
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    /// A content address names an image in this node's store: a build starts
    /// from one its own run built, and from no other.
    #[tokio::test]
    async fn a_base_image_no_state_of_the_run_built_is_refused_before_the_build() {
        let fixture = Fixture::new(
            &format!("# app\nFROM sha256:{DIGEST}\n"),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let output = fixture.use_case().run(input()).await;
        assert!(
            refusal(&output).starts_with("deploy/Dockerfile, line 2:"),
            "{output:?}"
        );
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_base_image_under_a_kept_path_is_built_on_only_by_its_own_workspace() {
        crate::domain::step_image::tests::hold_this_process();
        let text = format!(
            "FROM docker.io/library/alpine@sha256:{DIGEST}\n\
             COPY --from=registry.kept.test/base/app@sha256:{DIGEST} /app /app\n"
        );
        for (tenant, builds) in [(crate::domain::step_image::tests::OWN, 1), ("globex", 0)] {
            let mut fixture =
                Fixture::new(&text, Engine::new(EngineMode::Rootless, Engine::built()));
            fixture.config = Some(ImageBuildsConfig {
                tenant: tenant.to_string(),
            });
            let mut build = input();
            build.tenant_id = TenantId::new(tenant).unwrap();
            let output = fixture.use_case().run(build).await;
            assert_eq!(
                fixture.engine.builds.lock().unwrap().len(),
                builds,
                "{tenant}: {output:?}"
            );
            if builds == 0 {
                assert!(refusal(&output).contains("line 2"), "{output:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_add_the_engine_would_fetch_is_refused_before_the_build() {
        let fixture = Fixture::new(
            &format!("FROM alpine@sha256:{DIGEST}\nADD https://example.org/x /tmp/x\n"),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut networked = input();
        networked.network = serde_json::from_value(serde_json::json!({
            "egress": [{"host": "example.org", "ports": [443], "protocol": "tls"}]
        }))
        .unwrap();
        // Declared or not, the host is not reached through the network layer.
        for build in [input(), networked] {
            let output = fixture.use_case().run(build).await;
            assert!(refusal(&output).contains("line 2"), "{output:?}");
        }
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
        assert!(fixture.networks.placed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_build_file_not_written_plainly_is_refused_with_its_line_before_the_build() {
        for (text, line) in [
            ("FROM scratch\nRUN echo one \\\n# note\n  two\n", 3),
            ("FROM scratch\nRUN echo one \\\n\n  two\n", 3),
            ("FROM scratch\nRUN echo o\\\nne\n", 2),
            ("FROM scratch\nRUN echo one\\\n  two\n", 2),
            ("FROM scratch\nRUN cat <<EOF\nEOF\n", 2),
            ("FROM scratch\r\nRUN true\r\n", 1),
            ("\u{feff}FROM scratch\n", 1),
            ("FROM scratch\nRUN\u{a0}true\n", 2),
            ("FROM scratch\nRUN\u{b}true\n", 2),
            ("FROM scratch\n# Escape = `\nRUN true\n", 2),
            ("FROM scratch\nRUN --mount=\"type=cache\" true\n", 2),
            ("FROM scratch\nCOPY --chown=1\\:1 main.txt /\n", 2),
            ("FROM scratch\nONBUILD WORKDIR /app\n", 2),
            ("FROM scratch\nNOTE one\n", 2),
            ("FROM scratch AS Base\n", 1),
            ("FROM scratch base\n", 1),
            ("FROM scratch --x AS base\nFROM scratch\n", 1),
            ("ARG TARGETARCH=amd64\nFROM scratch\n", 1),
            ("ARG BASE=app\nFROM scratch AS app\nFROM $BASE\n", 3),
            ("FROM scratch\nRUN --other=1 true\n", 2),
            ("ARG A=1 A=2\nFROM scratch\n", 1),
            ("ARG A='1'\nFROM scratch\n", 1),
            ("ARG A=\"1 B=2\"\nFROM scratch\n", 1),
            ("RUN true\nFROM scratch\n", 1),
        ] {
            let fixture = Fixture::new(text, Engine::new(EngineMode::Rootless, Engine::built()));
            let output = fixture.use_case().run(input()).await;
            assert!(
                refusal(&output).starts_with(&format!("deploy/Dockerfile, line {line}:")),
                "{text:?}: {output:?}"
            );
            assert!(fixture.engine.builds.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_build_file_written_plainly_is_built() {
        let text = format!(
            "# syntax=docker/dockerfile:1\n\n\
             ARG BASE=\"alpine@sha256:{DIGEST}\"\n\
             from ${{BASE}} as base\n\
             \tRUN\t--network=none echo \"a \\\\ b\" \\ \t\n\t&& true\n\
             ENV A='1'\n\
             # caf\u{e9}\n\
             COPY --chown=1:1 \\\n  main.txt /app/\n\
             ARG A='2'\n\
             FROM base\n"
        );
        let fixture = Fixture::new(&text, Engine::new(EngineMode::Rootless, Engine::built()));
        let output = fixture.use_case().run(input()).await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::Built { .. }),
            "{output:?}"
        );
        assert_eq!(fixture.engine.builds.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_build_file_not_named_plainly_is_refused_before_the_build() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let deploy = fixture.dir.path().join("deploy");
        for name in ["app.in", "null", "[\"Dockerfile\"]", "app file"] {
            std::fs::write(deploy.join(name), pinned()).unwrap();
        }
        // The name read is the file's own, past any link.
        std::os::unix::fs::symlink("app.in", deploy.join("linked")).unwrap();
        for name in ["app.in", "null", "[\"Dockerfile\"]", "app file", "linked"] {
            let mut named = input();
            named.file = format!("deploy/{name}");
            let output = fixture.use_case().run(named).await;
            assert!(refusal(&output).contains("name"), "{name}: {output:?}");
        }
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_registration_rules_are_checked_again_on_receipt() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut moving = input();
        moving.source.revision = "main".to_string();
        assert!(refusal(&fixture.use_case().run(moving).await).contains("not a full revision"));
        let mut unrendered = input();
        unrendered.source.revision = "{{input.revision}}".to_string();
        assert!(refusal(&fixture.use_case().run(unrendered).await).contains("not rendered"));
        let mut secret = input();
        secret
            .build_args
            .insert("TOKEN".to_string(), "((secret.ci/token#value))".to_string());
        assert!(refusal(&fixture.use_case().run(secret).await).contains("vault path"));
        let mut climbing = input();
        climbing.context = "../elsewhere".to_string();
        assert!(refusal(&fixture.use_case().run(climbing).await).contains("inside the source"));
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_source_that_is_not_the_runs_tree_is_refused() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut other = input();
        other.source.tree = "repos/other".to_string();
        let output = fixture.use_case().run(other).await;
        assert!(
            refusal(&output).contains("not this run's tree"),
            "{output:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symbolic_link_leaving_the_context_is_refused() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), fixture.dir.path().join("deploy/escape"))
            .unwrap();
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("deploy/escape"), "{output:?}");
        assert!(refusal(&output).contains("symbolic link"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn with_no_binding_the_image_stays_on_the_host_by_its_content_address() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let output = fixture.use_case().run(input()).await;
        match &output.outcome {
            ImageBuildOutcome::Built { output, image_id } => {
                assert_eq!(output.reference(), IMAGE_ID);
                assert_eq!(image_id, IMAGE_ID);
            }
            other => panic!("expected a build, got {other:?}"),
        }
        assert_eq!(output.node_id, "node-7");
        assert!(output.log.contains("FROM scratch"));
        let builds = fixture.engine.builds.lock().unwrap();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0].network, BuildNetwork::None);
        assert_eq!(
            builds[0].tag,
            format!("localhost/aegis-run/{}/app-image", uuid::Uuid::nil())
        );
        let left = builds[0].timeout.expect("the state's bound");
        assert!(
            left <= Duration::from_secs(3600) && left > Duration::from_secs(3500),
            "{left:?}"
        );
        assert!(builds[0].file.ends_with("deploy/Dockerfile"));
        assert!(fixture.engine.pushes.lock().unwrap().is_empty());
        assert!(fixture.networks.placed.lock().unwrap().is_empty());
        assert_eq!(
            fixture.minutes.0.lock().unwrap().as_slice(),
            [("acme".to_string(), "APP_IMAGE".to_string())]
        );
    }

    #[tokio::test]
    async fn under_a_binding_the_image_is_pushed_and_named_by_its_digest() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        fixture.binding = Some(PublishBinding {
            registry: "registry.example.com/".to_string(),
            username: "ci".to_string(),
            password: "not-shown".to_string(),
            source_tag: None,
        });
        let output = fixture.use_case().run(input()).await;
        match &output.outcome {
            ImageBuildOutcome::Built { output, .. } => assert_eq!(
                output.reference(),
                format!("registry.example.com/acme/app@{PUSHED}")
            ),
            other => panic!("expected a build, got {other:?}"),
        }
        assert_eq!(
            fixture.engine.pushes.lock().unwrap().as_slice(),
            [(
                IMAGE_ID.to_string(),
                "registry.example.com/acme/app".to_string(),
                "ci".to_string()
            )]
        );
        assert_eq!(fixture.engine.tags.lock().unwrap().as_slice(), [None]);
        let shown = format!("{:?}", fixture.binding);
        assert!(!shown.contains("not-shown"), "{shown}");
    }

    /// AEGIS ADR-174 D6, Update of 2026-12-22: a binding that carries the
    /// run's archive commit has the engine push that tag too; the output
    /// stays named by its digest.
    #[tokio::test]
    async fn under_a_binding_with_a_source_tag_the_push_carries_it_and_the_output_its_digest() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let commit = "89abcdef0123456789abcdef0123456789abcdef";
        fixture.binding = Some(PublishBinding {
            registry: "ghcr.io/100monkeys-ai".to_string(),
            username: "ci".to_string(),
            password: "not-shown".to_string(),
            source_tag: Some(commit.to_string()),
        });
        let mut nn = input();
        nn.destination = "nuclear-notes/app".to_string();
        let output = fixture.use_case().run(nn).await;
        match &output.outcome {
            ImageBuildOutcome::Built { output, .. } => assert_eq!(
                output.reference(),
                format!("ghcr.io/100monkeys-ai/nuclear-notes/app@{PUSHED}")
            ),
            other => panic!("expected a build, got {other:?}"),
        }
        assert_eq!(
            fixture.engine.tags.lock().unwrap().as_slice(),
            [Some(commit.to_string())]
        );
        let shown = format!("{:?}", fixture.binding);
        assert!(shown.contains(commit), "{shown}");
        assert!(!shown.contains("not-shown"), "{shown}");
    }

    #[tokio::test]
    async fn a_declared_network_places_the_build_on_the_step_network_and_releases_it() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut networked = input();
        networked.network = serde_json::from_value(serde_json::json!({
            "egress": [{"host": "deb.debian.org", "ports": [443], "protocol": "tls"}]
        }))
        .unwrap();
        let _ = fixture.use_case().run(networked.clone()).await;
        assert_eq!(
            fixture.networks.placed.lock().unwrap().as_slice(),
            [networked.network]
        );
        assert_eq!(
            fixture.networks.released.lock().unwrap().as_slice(),
            [endpoint()]
        );
        assert_eq!(
            fixture.engine.builds.lock().unwrap()[0].network,
            BuildNetwork::Step(endpoint())
        );
        assert!(
            fixture.networks.steps.lock().unwrap().is_empty(),
            "a build is placed as a build"
        );
    }

    #[tokio::test]
    async fn a_builds_wait_for_an_address_comes_out_of_its_states_timeout() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        fixture.networks = Arc::new(Networks {
            wait: Duration::from_millis(200),
            ..Networks::default()
        });
        let mut networked = input();
        networked.timeout = Some(Duration::from_secs(60));
        networked.network = serde_json::from_value(serde_json::json!({
            "egress": [{"host": "deb.debian.org", "ports": [443], "protocol": "tls"}]
        }))
        .unwrap();
        let _ = fixture.use_case().run(networked).await;
        let left = fixture.engine.builds.lock().unwrap()[0].timeout;
        assert!(
            left.is_some_and(|left| left <= Duration::from_millis(59_800)),
            "{left:?}"
        );
    }

    #[tokio::test]
    async fn a_run_on_the_hosts_network_is_refused_before_the_engine_builds() {
        let fixture = Fixture::new(
            &format!("FROM alpine@sha256:{DIGEST}\nRUN --network=host true\n"),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("line 2"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_build_past_its_timeout_is_timed_out_and_a_failed_build_is_failed() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(
                EngineMode::Rootless,
                EngineBuildResult::TimedOut {
                    log: "STEP 2/2".to_string(),
                },
            ),
        );
        let output = fixture.use_case().run(input()).await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::TimedOut(s) if s.contains("timeout")),
            "{output:?}"
        );
        assert_eq!(output.log, "STEP 2/2");
        assert_eq!(fixture.minutes.0.lock().unwrap().len(), 1);

        let fixture = Fixture::new(
            &pinned(),
            Engine::new(
                EngineMode::Rootless,
                EngineBuildResult::Failed {
                    log: "error: exit status 1".to_string(),
                },
            ),
        );
        let output = fixture.use_case().run(input()).await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::Failed(s) if s.contains("app")),
            "{output:?}"
        );
        assert!(output.log.contains("exit status 1"));
    }

    fn file(bytes: &[u8], mode: u32) -> VerifiedFile {
        VerifiedFile {
            bytes: bytes.to_vec(),
            mode,
        }
    }

    #[tokio::test]
    async fn a_checkout_is_written_from_the_runs_files_and_removed_when_dropped() {
        let files = BTreeMap::from([
            (
                "docker/Dockerfile".to_string(),
                file(b"FROM scratch\n", 0o644),
            ),
            ("README.md".to_string(), file(b"app", 0o644)),
        ]);
        let checkout = SourceCheckout::written(uuid::Uuid::nil(), files)
            .await
            .expect("written");
        let root = checkout.root.clone();
        assert_eq!(
            std::fs::read_to_string(root.join("docker/Dockerfile")).unwrap(),
            "FROM scratch\n"
        );
        assert_eq!(std::fs::read(root.join("README.md")).unwrap(), b"app");
        drop(checkout);
        assert!(!root.exists(), "{} was left behind", root.display());

        let climbing = BTreeMap::from([("../escape".to_string(), file(b"", 0o644))]);
        let refused = SourceCheckout::written(uuid::Uuid::nil(), climbing)
            .await
            .err()
            .expect("a path leaving the source is refused");
        assert!(refused.contains("../escape"), "{refused}");
    }

    /// ITEM-1418: a checkout writes each file with the mode the run's
    /// record holds, so a build's executable script stays executable (AEGIS
    /// ADR-147 Update `tree-modes-and-links-2026-12-22`, L4).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_checkout_writes_each_file_with_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let files = BTreeMap::from([
            ("build.sh".to_string(), file(b"#!/bin/sh\n", 0o755)),
            ("README.md".to_string(), file(b"app", 0o644)),
        ]);
        let checkout = SourceCheckout::written(uuid::Uuid::nil(), files)
            .await
            .expect("written");
        let mode = |path: &str| {
            std::fs::metadata(checkout.root.join(path))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!((mode("build.sh"), mode("README.md")), (0o755, 0o644));
    }

    #[test]
    fn the_log_keeps_its_last_mebibyte() {
        let log = format!("{}{}", "a".repeat(10), "b".repeat(BUILD_LOG_LIMIT));
        let kept = last_of(log);
        assert_eq!(kept.len(), BUILD_LOG_LIMIT);
        assert!(kept.chars().all(|c| c == 'b'));
    }
}
