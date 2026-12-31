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
//! tenant (D7). Its wait for another build, and for room on its server, does
//! not count against it; after that the run must still go on, and only then is
//! its publish binding read.
//!
//! A build uses no more memory and CPU than this node's configuration names,
//! one build runs at a time, and a node whose engine does not hold a build to
//! that limit builds nothing (D7, Update of 2026-12-24, second).
//!
//! Where the node keeps a disk reserve, a build whose turn has come waits while
//! it is used, and a running build is stopped when the space goes on falling.
//!
//! Only the build of a lane's or a proposed run may read the layers other
//! builds left on the host; every other is a full build (Update of 2026-12-23,
//! second).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use crate::application::disk_reserve::{free_within, goes_on_falling};
use crate::application::run_container_step::StepNetworks;
use crate::application::step_room::{NoRoomForBuild, StepRooms};
use crate::domain::disk_reserve::DiskReserve;
use crate::domain::image_build::check_remote_add;
use crate::domain::image_build::{
    admit_build, check_build_file, check_build_file_name, check_run_networks, images_fetched,
    shows_a_killed_program, BuildLimits, BuildOutput, EngineMode, LocalImages,
};
use crate::domain::network_policy::NetworkPolicy;
use crate::domain::node_config::ImageBuildsConfig;
use crate::domain::run_tree::VerifiedFile;
use crate::domain::runtime::RunEndpoint;
use crate::domain::step_room::Room;
use crate::domain::tenant::TenantId;
use crate::domain::workflow::{image_build_refusal, ImageBuildSource, StateName};

/// How long the engine may take to show its limit, or a push to end, where the
/// state names no timeout: every other build on the host waits meanwhile.
const UNBOUNDED_TURN: Duration = Duration::from_secs(3600);

/// The longest a build waits for the others on its host and for room there, as
/// long as a step waits for room. The temporal worker keeps the call open for this and the
/// state's bound (IMAGE_BUILD_TURN_WAIT_SECONDS in its aegis-workflow.ts).
const TURN_WAIT: Duration = Duration::from_secs(6 * 3600);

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
    /// Whether the build may take layers from the build host's store.
    pub layer_cache: bool,
    /// The name the run owns the image under in the build host's store.
    pub tag: String,
    pub timeout: Option<Duration>,
    /// The most each of the build's `RUN` containers may use (D7).
    pub limits: BuildLimits,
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
    /// Stopped at its timeout, what it was running ended; the engine removed
    /// what it had built.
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
    /// End what an earlier build of this host left running, also one a core
    /// that has since started again asked for. `Ok` once nothing of it runs;
    /// else what does.
    async fn clear(&self) -> Result<(), String>;
    /// `Ok` when a build under `limits` was seen to run under them; else
    /// what was seen. An engine without root may pass over a limit it cannot
    /// set and say nothing.
    async fn holds(&self, limits: BuildLimits) -> Result<(), String>;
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

/// The room of a build on its server, given back when it is dropped.
pub type BuildRoom = Box<dyn Send + Sync>;

/// What this host lends to steps, of which a build takes its limit (D7).
#[async_trait]
pub trait BuildRooms: Send + Sync {
    /// Take `limits` as room for the build of `state`, waiting at most
    /// `within` for it.
    async fn take(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        limits: BuildLimits,
        within: Duration,
    ) -> Result<BuildRoom, NoRoomForBuild>;
}

#[async_trait]
impl BuildRooms for StepRooms {
    async fn take(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        state: &StateName,
        limits: BuildLimits,
        within: Duration,
    ) -> Result<BuildRoom, NoRoomForBuild> {
        let room = Room {
            cpu_millis: u64::from(limits.cpu_millis),
            memory_bytes: limits.memory_bytes,
        };
        let taken = self
            .take_for_build(tenant_id, run, state.as_str(), room, within)
            .await?;
        Ok(Box::new(taken))
    }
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

    /// Whether the run's build may read the build host's layer cache: a lane's
    /// or a proposed run's, by the run's own record. `false` when the record
    /// cannot be read.
    async fn reads_layer_cache(&self, _tenant_id: &TenantId, _run: uuid::Uuid) -> bool {
        false
    }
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

/// How long the engine has to end what a build left: longer than it gives a
/// killed program.
const CLEARED_WITHIN: Duration = Duration::from_secs(60);

/// The pause before the engine is asked again to end what a build left.
const CLEARED_AGAIN_AFTER: Duration = Duration::from_secs(5);

/// [`ImageEngine::clear`], with an end of its own.
async fn cleared(engine: &dyn ImageEngine) -> Result<(), String> {
    tokio::time::timeout(CLEARED_WITHIN, engine.clear())
        .await
        .unwrap_or_else(|_| Err("the engine did not answer in time".to_string()))
}

/// What a build has on its server: its room, and that no other build runs.
/// Dropped, also when the build's caller went away, it gives both back once
/// the engine has ended all the build ran, however long that takes (D7).
struct BuildPlace {
    engine: Arc<dyn ImageEngine>,
    room: Option<BuildRoom>,
    alone: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for BuildPlace {
    fn drop(&mut self) {
        // Without a runtime core is ending, and with it all it holds.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (engine, room, alone) = (self.engine.clone(), self.room.take(), self.alone.take());
        runtime.spawn(async move {
            while let Err(seen) = cleared(engine.as_ref()).await {
                tracing::warn!(error = %seen, "a build that is over still runs; its room stays taken");
                tokio::time::sleep(CLEARED_AGAIN_AFTER).await;
            }
            drop(room);
            drop(alone);
        });
    }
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
    /// Held by the one build that runs (D7).
    turn: tokio::sync::Mutex<()>,
    /// Held from a build's room to the end of all it ran, which may come
    /// after its turn.
    place: Arc<tokio::sync::Mutex<()>>,
    /// How long a build waits for these, and then for room.
    turn_wait: Duration,
    /// What this host lends to steps. Unset, on a node with no database: a
    /// build takes no room.
    rooms: Option<Arc<dyn BuildRooms>>,
    /// The disk space this node keeps free, if its configuration names any.
    disk_reserve: Option<Arc<DiskReserve>>,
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
            turn: tokio::sync::Mutex::new(()),
            place: Arc::default(),
            turn_wait: TURN_WAIT,
            rooms: None,
            disk_reserve: None,
        }
    }

    /// Read which run built each unpushed image from `images`, this node's
    /// store.
    pub fn with_local_images(mut self, images: Arc<dyn LocalImages>) -> Self {
        self.local_images = Some(images);
        self
    }

    /// Take each build's limit as room of what `rooms` lends.
    pub fn with_rooms(mut self, rooms: Option<Arc<dyn BuildRooms>>) -> Self {
        self.rooms = rooms;
        self
    }

    /// Keep `reserve` free of image builds.
    pub fn with_disk_reserve(mut self, reserve: Option<Arc<DiskReserve>>) -> Self {
        self.disk_reserve = reserve;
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
        let limits = match self.config.as_ref() {
            Some(config) => match BuildLimits::of(&self.node_id, config) {
                Ok(limits) => limits,
                Err(sentence) => return refused(sentence),
            },
            None => BuildLimits::default(),
        };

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
        // One build at a time, its push included: side by side, builds could
        // take the limit as many times over (D7). The wait does not count
        // against the state's bound: the other builds' length is not its own.
        let asked = Instant::now();
        let waited_too_long = || {
            let sentence = format!(
                "the build of {} waited for another build on node {} for {} minutes, the longest a build waits, and did not start",
                input.name,
                self.node_id,
                self.turn_wait.as_secs() / 60
            );
            self.answer(
                ImageBuildOutcome::TimedOut(sentence),
                started,
                String::new(),
            )
        };
        let Ok(_turn) = tokio::time::timeout(self.turn_wait, self.turn.lock()).await else {
            return waited_too_long();
        };
        // The turn may be free while a build before it still runs: one whose
        // caller went away, or that a core which has started again asked for.
        if let Err(seen) = cleared(self.engine.as_ref()).await {
            return refused(format!(
                "Node {} builds no image until what an earlier build left there has ended: {seen}.",
                self.node_id
            ));
        }
        let within = || self.turn_wait.saturating_sub(asked.elapsed());
        let Ok(alone) = tokio::time::timeout(within(), self.place.clone().lock_owned()).await
        else {
            return waited_too_long();
        };
        // Its limit is taken as room of what this server lends to steps, and
        // given back once the engine runs nothing of it any more.
        let mut place = BuildPlace {
            engine: self.engine.clone(),
            room: None,
            alone: Some(alone),
        };
        if let Some(rooms) = &self.rooms {
            let taken = rooms
                .take(&input.tenant_id, run, &input.state_name, limits, within())
                .await;
            match taken {
                Ok(room) => place.room = Some(room),
                Err(NoRoomForBuild::Refused(sentence)) => return refused(sentence),
                Err(NoRoomForBuild::TimedOut(sentence)) => {
                    return self.answer(
                        ImageBuildOutcome::TimedOut(sentence),
                        started,
                        String::new(),
                    )
                }
            }
        }
        let turn_began = Instant::now();
        let waited = turn_began.duration_since(asked);
        // What is left of the state's bound, for the build and for what holds
        // the turn beside it.
        let bound = input.timeout;
        let bound_left = move || {
            bound.map(|bound| bound.saturating_sub(started.elapsed().saturating_sub(waited)))
        };
        let left = move || bound_left().unwrap_or(UNBOUNDED_TURN);
        // After what an earlier build left has ended, since that may be what
        // fills the disk. The wait counts against the state's bound.
        let turn_began = match &self.disk_reserve {
            Some(reserve) if reserve.is_used_now() => {
                tracing::warn!(execution_id = %run, "an image build waits: this node is low on disk space");
                if !free_within(reserve, left()).await {
                    let sentence = format!(
                        "the build of {} did not start: node {} stayed low on disk space until the build's time was up. Run it again later",
                        input.name, self.node_id
                    );
                    return self.answer(
                        ImageBuildOutcome::TimedOut(sentence),
                        started,
                        String::new(),
                    );
                }
                // The wait is not the tenant's to pay.
                Instant::now()
            }
            _ => turn_began,
        };
        // The run may have ended while its build waited, and its publish binding
        // may have been changed or taken away.
        let read_again = async {
            self.states
                .image_build_state(&input.tenant_id, run, &input.state_name)
                .await?;
            let binding = self
                .bindings
                .binding_for(&input.tenant_id, run, &input.destination)
                .await?;
            let layer_cache = self.states.reads_layer_cache(&input.tenant_id, run).await;
            Ok::<_, String>((binding, layer_cache))
        };
        let (binding, layer_cache) = match tokio::time::timeout(left(), read_again).await {
            Ok(Ok(read)) => read,
            Ok(Err(sentence)) => return refused(sentence),
            Err(_) => {
                let sentence = format!(
                    "the build of {} did not start: its run and its publish binding could not be read before the build's timeout",
                    input.name
                );
                return self.answer(
                    ImageBuildOutcome::TimedOut(sentence),
                    started,
                    String::new(),
                );
            }
        };
        let Ok(held) = tokio::time::timeout(left(), self.engine.holds(limits)).await else {
            let sentence = format!(
                "the build of {} did not start: the container engine on node {} did not show its limit before the build's timeout",
                input.name, self.node_id
            );
            return self.answer(
                ImageBuildOutcome::TimedOut(sentence),
                started,
                String::new(),
            );
        };
        if let Err(seen) = held {
            return refused(format!(
                "Node {} builds no image: its container engine does not hold a build to its limit of {} of memory ({seen}).",
                self.node_id,
                limits.memory()
            ));
        }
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
        let building = self.engine.build(EngineBuild {
            context_dir,
            file,
            target: input.target.clone(),
            platforms: input.platforms.clone(),
            build_args: input.build_args.clone(),
            network: network.clone(),
            layer_cache,
            tag: tag.clone(),
            // What the waits for disk space and for an address left of the
            // state's bound.
            timeout: bound_left(),
            limits,
        });
        let built = match &self.disk_reserve {
            None => Some(building.await),
            Some(reserve) => tokio::select! {
                biased;
                built = building => Some(built),
                () = goes_on_falling(reserve) => None,
            },
        };
        if built.is_none() {
            // The engine goes on with a build whose request was closed, so it is
            // ended here, before another container gets its address.
            match cleared(self.engine.as_ref()).await {
                Ok(()) => tracing::warn!(
                    execution_id = %run,
                    state = %input.state_name,
                    "an image build was stopped: the disk was filling"
                ),
                Err(seen) => tracing::error!(
                    execution_id = %run,
                    error = %seen,
                    "the disk is filling, and an image build was not seen to end"
                ),
            }
        }
        if let BuildNetwork::Step(endpoint) = &network {
            self.networks.release_build(run, endpoint).await;
        }
        let Some(built) = built else {
            self.minutes
                .record(
                    &input.tenant_id,
                    run,
                    &input.state_name,
                    turn_began.elapsed(),
                )
                .await;
            let sentence = format!(
                "the build of {} was stopped: node {} was low on disk space, and the space went on falling. Something else on that node may have used it. Run it again later, or have the build write less",
                input.name, self.node_id
            );
            return self.answer(ImageBuildOutcome::Failed(sentence), started, String::new());
        };

        let (outcome, log) = match built {
            EngineBuildResult::Failed { log } => {
                let mut sentence = format!("the build of {} failed", input.name);
                if shows_a_killed_program(&log) {
                    sentence.push_str(&format!(
                        ": a program in it was killed, probably for passing the {} of memory a build may use on node {}. Make the build smaller, or ask an operator to raise spec.image_builds.memory there",
                        limits.memory(),
                        self.node_id
                    ));
                }
                (ImageBuildOutcome::Failed(sentence), log)
            }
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
                    let pushing = self.engine.push(&image_id, &reference, binding);
                    match tokio::time::timeout(left(), pushing).await {
                        Ok(Ok(digest)) => (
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
                        Ok(Err(e)) => (
                            ImageBuildOutcome::Failed(format!(
                                "{} was built but its push to {reference} failed: {e}",
                                input.name
                            )),
                            log,
                        ),
                        Err(_) => (
                            ImageBuildOutcome::TimedOut(format!(
                                "{} was built but its push to {reference} did not end before the build's timeout",
                                input.name
                            )),
                            log,
                        ),
                    }
                }
            },
        };
        self.minutes
            .record(
                &input.tenant_id,
                run,
                &input.state_name,
                // Its wait for another build is not the tenant's to pay.
                turn_began.elapsed(),
            )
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
        /// What a build under a limit showed instead of it.
        unheld: Mutex<Option<String>>,
        /// What an earlier build left running, that does not end.
        left: Mutex<Option<String>>,
    }

    impl Engine {
        fn new(mode: EngineMode, result: EngineBuildResult) -> Arc<Self> {
            Arc::new(Self {
                mode,
                unheld: Mutex::new(None),
                left: Mutex::new(None),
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
        async fn clear(&self) -> Result<(), String> {
            match self.left.lock().unwrap().clone() {
                Some(left) => Err(left),
                None => Ok(()),
            }
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            match self.unheld.lock().unwrap().clone() {
                Some(seen) => Err(seen),
                None => Ok(()),
            }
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
                    ..Default::default()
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
                ..ImageBuildsConfig::default()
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
            ("FROM scratch\nRUN --mount=type=cache,target=/c true\n", 2),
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

    #[tokio::test]
    async fn a_build_runs_under_what_its_host_names_and_one_it_cannot_read_refuses() {
        let mut fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let named = |memory: &str| {
            Some(ImageBuildsConfig {
                tenant: "acme".to_string(),
                memory: Some(memory.to_string()),
                cpu: Some(500),
            })
        };
        fixture.config = named("lots");
        let output = fixture.use_case().run(input()).await;
        assert!(refusal(&output).contains("'lots'"), "{output:?}");
        assert!(fixture.engine.builds.lock().unwrap().is_empty());

        fixture.config = named("512Mi");
        let _ = fixture.use_case().run(input()).await;
        assert_eq!(
            fixture.engine.builds.lock().unwrap()[0].limits,
            BuildLimits {
                memory_bytes: 512 * 1_048_576,
                cpu_millis: 500
            }
        );
    }

    #[tokio::test]
    async fn a_host_whose_engine_does_not_hold_the_limit_builds_nothing() {
        let engine = Engine::new(EngineMode::Rootless, Engine::built());
        *engine.unheld.lock().unwrap() = Some("a build found the limit 'max'".to_string());
        let fixture = Fixture::new(&pinned(), engine);
        let output = fixture.use_case().run(input()).await;
        for said in ["node-7", "2 GiB", "'max'"] {
            assert!(refusal(&output).contains(said), "{output:?}");
        }
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
        assert!(fixture.networks.placed.lock().unwrap().is_empty());
    }

    /// No two builds at one time (D7): while what an earlier build ran cannot
    /// be ended, the host builds nothing, and builds again once it is gone.
    #[tokio::test]
    async fn a_host_where_an_earlier_builds_program_runs_builds_nothing() {
        let engine = Engine::new(EngineMode::Rootless, Engine::built());
        *engine.left.lock().unwrap() = Some("holder 1 still runs".to_string());
        let fixture = Fixture::new(&pinned(), engine);
        let host = fixture.use_case();
        let output = host.run(input()).await;
        for said in ["node-7", "earlier build", "holder 1 still runs"] {
            assert!(refusal(&output).contains(said), "{output:?}");
        }
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
        *fixture.engine.left.lock().unwrap() = None;
        let _ = host.run(input()).await;
        assert_eq!(fixture.engine.builds.lock().unwrap().len(), 1);
    }

    /// An engine whose builds take a while, and that counts how many it runs
    /// at one time.
    #[derive(Default)]
    struct SlowEngine {
        running: std::sync::atomic::AtomicUsize,
        most: std::sync::atomic::AtomicUsize,
        /// The time each build was given.
        timeouts: std::sync::Mutex<Vec<Option<Duration>>>,
    }

    #[async_trait]
    impl ImageEngine for SlowEngine {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(EngineMode::Rootless)
        }
        async fn clear(&self) -> Result<(), String> {
            Ok(())
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            Ok(())
        }
        async fn build(&self, build: EngineBuild) -> EngineBuildResult {
            use std::sync::atomic::Ordering::SeqCst;
            self.timeouts.lock().unwrap().push(build.timeout);
            let now = self.running.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            tokio::time::sleep(Duration::from_millis(500)).await;
            self.running.fetch_sub(1, SeqCst);
            Engine::built()
        }
        async fn push(&self, _: &str, _: &str, _: &PublishBinding) -> Result<String, String> {
            unreachable!("no build here has a publish binding")
        }
    }

    /// A build host whose engine is `engine`.
    fn slow_host(fixture: &Fixture, engine: Arc<SlowEngine>) -> RunImageBuildUseCase {
        RunImageBuildUseCase::new(
            "node-7",
            fixture.config.clone(),
            Arc::new(States(None)),
            engine,
            Arc::new(Sources(fixture.dir.path().to_path_buf())),
            Arc::new(Bindings(None)),
            fixture.networks.clone(),
            fixture.minutes.clone(),
        )
    }

    /// ADR-174 D7, Update of 2026-12-24 (second): side by side, two builds
    /// could take twice the limit.
    #[tokio::test]
    async fn two_builds_never_run_at_one_time_on_a_build_host() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let engine = Arc::new(SlowEngine::default());
        let host = slow_host(&fixture, engine.clone());
        let (first, second) = tokio::join!(host.run(input()), host.run(input()));
        for output in [first, second] {
            assert!(
                matches!(output.outcome, ImageBuildOutcome::Built { .. }),
                "{output:?}"
            );
        }
        assert_eq!(engine.most.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Builds that start together run one after another, so a limit that also
    /// counted the wait would end a healthy build for the length of the others.
    #[tokio::test]
    async fn a_builds_wait_for_another_build_does_not_count_against_its_timeout() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let engine = Arc::new(SlowEngine::default());
        let host = slow_host(&fixture, engine.clone());
        let mut hurried = input();
        hurried.timeout = Some(Duration::from_millis(400));
        let (_, behind) = tokio::join!(host.run(input()), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            host.run(hurried).await
        });
        assert!(
            matches!(behind.outcome, ImageBuildOutcome::Built { .. }),
            "{behind:?}"
        );
        let given = engine.timeouts.lock().unwrap().clone();
        assert!(
            given.len() == 2 && given.iter().all(|t| t.is_some_and(|t| !t.is_zero())),
            "{given:?}"
        );
    }

    #[tokio::test]
    async fn a_build_that_waits_too_long_behind_another_build_says_so() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut host = slow_host(&fixture, Arc::new(SlowEngine::default()));
        assert_eq!(host.turn_wait, Duration::from_secs(6 * 3600));
        host.turn_wait = Duration::from_millis(100);
        let (_, behind) = tokio::join!(host.run(input()), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            host.run(input()).await
        });
        assert!(
            matches!(&behind.outcome, ImageBuildOutcome::TimedOut(s)
                if s.contains("waited for another build") && s.contains("node-7")),
            "{behind:?}"
        );
    }

    /// A run that ends while its build waits, and how often a publish binding
    /// was read.
    #[derive(Default)]
    struct EndingRun {
        ended: std::sync::atomic::AtomicBool,
        bindings_read: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl RunStates for EndingRun {
        async fn image_build_state(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            _state: &StateName,
        ) -> Result<(), String> {
            if self.ended.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("the run has ended".to_string());
            }
            Ok(())
        }
    }

    #[async_trait]
    impl PublishBindings for EndingRun {
        async fn binding_for(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            _destination: &str,
        ) -> Result<Option<PublishBinding>, String> {
            self.bindings_read
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None)
        }
    }

    /// Hours may pass before a build's turn. A run cancelled meanwhile builds
    /// nothing, and one that goes on pushes under the binding of now.
    #[tokio::test]
    async fn a_run_that_ended_while_its_build_waited_builds_nothing() {
        use std::sync::atomic::Ordering::SeqCst;
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let engine = Arc::new(SlowEngine::default());
        let run = Arc::new(EndingRun::default());
        let host = RunImageBuildUseCase::new(
            "node-7",
            fixture.config.clone(),
            run.clone(),
            engine.clone(),
            Arc::new(Sources(fixture.dir.path().to_path_buf())),
            run.clone(),
            fixture.networks.clone(),
            fixture.minutes.clone(),
        );
        let (_, behind, read_before) = tokio::join!(
            host.run(input()),
            async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                host.run(input()).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(250)).await;
                run.ended.store(true, SeqCst);
                run.bindings_read.load(SeqCst)
            }
        );
        assert!(refusal(&behind).contains("has ended"), "{behind:?}");
        assert_eq!(engine.timeouts.lock().unwrap().len(), 1);
        assert_eq!(read_before, 1, "the waiting build read its binding early");
        assert_eq!(run.bindings_read.load(SeqCst), 1);
    }

    /// Room for a build, and an engine that sees whether it is held.
    #[derive(Default)]
    struct OneRoom {
        none: Option<NoRoomForBuild>,
        asked: Mutex<Vec<(BuildLimits, Duration)>>,
        held: Arc<std::sync::atomic::AtomicBool>,
        seen: Mutex<Vec<(&'static str, bool)>>,
    }

    struct GivenBack(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for GivenBack {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl OneRoom {
        fn sees(&self, at: &'static str) {
            let held = self.held.load(std::sync::atomic::Ordering::SeqCst);
            self.seen.lock().unwrap().push((at, held));
        }
    }

    #[async_trait]
    impl BuildRooms for OneRoom {
        async fn take(
            &self,
            _tenant_id: &TenantId,
            _run: uuid::Uuid,
            _state: &StateName,
            limits: BuildLimits,
            within: Duration,
        ) -> Result<BuildRoom, NoRoomForBuild> {
            self.asked.lock().unwrap().push((limits, within));
            if let Some(none) = &self.none {
                return Err(none.clone());
            }
            self.held.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(GivenBack(self.held.clone())))
        }
    }

    #[async_trait]
    impl ImageEngine for OneRoom {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(EngineMode::Rootless)
        }
        async fn clear(&self) -> Result<(), String> {
            Ok(())
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            self.sees("holds");
            Ok(())
        }
        async fn build(&self, _build: EngineBuild) -> EngineBuildResult {
            self.sees("build");
            Engine::built()
        }
        async fn push(&self, _: &str, _: &str, _: &PublishBinding) -> Result<String, String> {
            self.sees("push");
            Ok(PUSHED.to_string())
        }
    }

    /// A build host that lends `room`, and builds in it.
    fn host_with(fixture: &Fixture, room: Arc<OneRoom>) -> RunImageBuildUseCase {
        RunImageBuildUseCase::new(
            "node-7",
            fixture.config.clone(),
            Arc::new(States(None)),
            room.clone(),
            Arc::new(Sources(fixture.dir.path().to_path_buf())),
            Arc::new(Bindings(Some(PublishBinding {
                registry: "ghcr.io/acme".to_string(),
                username: "robot".to_string(),
                password: "hunter2".to_string(),
                source_tag: None,
            }))),
            fixture.networks.clone(),
            fixture.minutes.clone(),
        )
        .with_rooms(Some(room))
    }

    /// A build uses the memory its server lends to steps, so it takes its
    /// limit as room, as a step does (zaru ITEM-2160).
    #[tokio::test]
    async fn a_build_has_room_on_its_server_until_its_push_has_ended() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let room = Arc::new(OneRoom::default());
        let output = host_with(&fixture, room.clone()).run(input()).await;
        assert!(
            matches!(output.outcome, ImageBuildOutcome::Built { .. }),
            "{output:?}"
        );
        let seen = room.seen.lock().unwrap().clone();
        assert_eq!(seen, [("holds", true), ("build", true), ("push", true)]);
        let given_back = async {
            while room.held.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), given_back)
            .await
            .expect("a build that ended gives its room back");
        let asked = room.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].0, BuildLimits::default());
        // The wait for the other builds comes out of the same six hours.
        assert!(asked[0].1 < TURN_WAIT, "{asked:?}");
    }

    #[tokio::test]
    async fn a_build_with_no_room_does_not_start_and_says_why() {
        for (none, waited) in [
            (NoRoomForBuild::TimedOut("no room".to_string()), true),
            (NoRoomForBuild::Refused("no room".to_string()), false),
        ] {
            let fixture = Fixture::new(
                &pinned(),
                Engine::new(EngineMode::Rootless, Engine::built()),
            );
            let room = Arc::new(OneRoom {
                none: Some(none),
                ..Default::default()
            });
            let output = host_with(&fixture, room.clone()).run(input()).await;
            let said = if waited {
                ImageBuildOutcome::TimedOut("no room".to_string())
            } else {
                ImageBuildOutcome::Refused("no room".to_string())
            };
            assert_eq!(output.outcome, said);
            assert!(room.seen.lock().unwrap().is_empty());
        }
    }

    /// An engine that runs a program of its build until `ended`, also when the
    /// build has answered, or its caller has gone away.
    struct LeavingEngine {
        answers: bool,
        runs: std::sync::atomic::AtomicBool,
        ended: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ImageEngine for LeavingEngine {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(EngineMode::Rootless)
        }
        async fn clear(&self) -> Result<(), String> {
            use std::sync::atomic::Ordering::SeqCst;
            if self.runs.load(SeqCst) && !self.ended.load(SeqCst) {
                return Err("a program of the build still runs".to_string());
            }
            Ok(())
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            Ok(())
        }
        async fn build(&self, _build: EngineBuild) -> EngineBuildResult {
            self.runs.store(true, std::sync::atomic::Ordering::SeqCst);
            if self.answers {
                return Engine::built();
            }
            std::future::pending().await
        }
        async fn push(&self, _: &str, _: &str, _: &PublishBinding) -> Result<String, String> {
            unreachable!("no build here has a publish binding")
        }
    }

    /// A step that got the room while the build's program still ran would
    /// take the server past what it lends.
    #[tokio::test(start_paused = true)]
    async fn a_build_keeps_its_room_until_the_engine_has_ended_all_it_ran() {
        use std::sync::atomic::Ordering::SeqCst;
        for answers in [false, true] {
            let fixture = Fixture::new(
                &pinned(),
                Engine::new(EngineMode::Rootless, Engine::built()),
            );
            let engine = Arc::new(LeavingEngine {
                answers,
                runs: Default::default(),
                ended: Default::default(),
            });
            let room = Arc::new(OneRoom::default());
            let host = RunImageBuildUseCase::new(
                "node-7",
                fixture.config.clone(),
                Arc::new(States(None)),
                engine.clone(),
                Arc::new(Sources(fixture.dir.path().to_path_buf())),
                Arc::new(Bindings(None)),
                fixture.networks.clone(),
                fixture.minutes.clone(),
            )
            .with_rooms(Some(room.clone()));

            let answer = tokio::time::timeout(Duration::from_secs(30), host.run(input())).await;
            assert_eq!(answer.is_ok(), answers, "{answer:?}");
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert!(room.held.load(SeqCst), "its program still runs");
            // The next build says so at once.
            let next = host.run(input()).await;
            assert!(refusal(&next).contains("still runs"), "{next:?}");
            assert_eq!(room.asked.lock().unwrap().len(), 1);

            engine.ended.store(true, SeqCst);
            tokio::time::sleep(Duration::from_secs(600)).await;
            assert!(
                !room.held.load(SeqCst),
                "nothing of the build runs any more"
            );
        }
    }

    /// A disk whose free MiB are the next of these at every look, and then the
    /// last of them; `None`: it cannot be read.
    struct Disk(Mutex<std::collections::VecDeque<Option<u64>>>);

    impl crate::domain::disk_reserve::DiskSpace for Disk {
        fn space(&self) -> Option<crate::domain::disk_reserve::Space> {
            let mut looks = self.0.lock().unwrap();
            let free = if looks.len() > 1 {
                looks.pop_front().flatten()
            } else {
                looks[0]
            };
            free.map(|mib| crate::domain::disk_reserve::Space {
                total: 100 * 1_073_741_824,
                available: mib * 1_048_576,
            })
        }
    }

    /// 15 GiB kept free on a disk that shows `looks`.
    fn reserve(looks: &[Option<u64>]) -> Option<Arc<DiskReserve>> {
        let disk = Arc::new(Disk(Mutex::new(looks.iter().copied().collect())));
        Some(Arc::new(DiskReserve::new(15 * 1_073_741_824, disk)))
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_waits_until_the_disk_reserve_is_free_again() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let began = tokio::time::Instant::now();
        let output = fixture
            .use_case()
            .with_disk_reserve(reserve(&[
                Some(10_240),
                Some(10_240),
                Some(16_000),
                Some(20_480),
            ]))
            .run(input())
            .await;
        assert!(
            matches!(output.outcome, ImageBuildOutcome::Built { .. }),
            "{output:?}"
        );
        assert!(
            began.elapsed() >= Duration::from_secs(10),
            "it starts when a tenth more than the reserve is free"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_on_a_host_that_stays_low_on_disk_does_not_start() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let mut bounded = input();
        bounded.timeout = Some(Duration::from_secs(600));
        let output = fixture
            .use_case()
            .with_disk_reserve(reserve(&[Some(10_240)]))
            .run(bounded)
            .await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::TimedOut(s)
                if s.contains("did not start")
                    && s.contains("low on disk space")
                    && s.contains("node-7")),
            "{output:?}"
        );
        assert!(fixture.engine.builds.lock().unwrap().is_empty());
        assert!(
            fixture.minutes.0.lock().unwrap().is_empty(),
            "the wait is not the tenant's to pay"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_disk_that_cannot_be_read_holds_no_build_back() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let output = fixture
            .use_case()
            .with_disk_reserve(reserve(&[None]))
            .run(input())
            .await;
        assert!(
            matches!(output.outcome, ImageBuildOutcome::Built { .. }),
            "{output:?}"
        );
    }

    /// An engine whose build never ends by itself, and that counts how often
    /// it was asked to end what is left of one.
    #[derive(Default)]
    struct EndlessEngine {
        cleared: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl ImageEngine for EndlessEngine {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(EngineMode::Rootless)
        }
        async fn clear(&self) -> Result<(), String> {
            self.cleared
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            Ok(())
        }
        async fn build(&self, _build: EngineBuild) -> EngineBuildResult {
            std::future::pending().await
        }
        async fn push(&self, _: &str, _: &str, _: &PublishBinding) -> Result<String, String> {
            unreachable!("no build here ends")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_build_is_ended_when_the_space_goes_on_falling_under_the_reserve() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        let engine = Arc::new(EndlessEngine::default());
        let host = RunImageBuildUseCase::new(
            "node-7",
            fixture.config.clone(),
            Arc::new(States(None)),
            engine.clone(),
            Arc::new(Sources(fixture.dir.path().to_path_buf())),
            Arc::new(Bindings(None)),
            fixture.networks.clone(),
            fixture.minutes.clone(),
        )
        .with_disk_reserve(reserve(&[
            Some(20_480),
            Some(20_480),
            Some(15_000),
            Some(14_900),
            Some(14_700),
        ]));
        let output = host.run(input()).await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::Failed(s)
                if s.contains("low on disk space") && s.contains("Something else")),
            "{output:?}"
        );
        // Once before the build and once to end it; its place asks once more
        // when it is given back.
        assert!(
            engine.cleared.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "the engine is asked to end the build"
        );
    }

    /// An engine that never answers: when asked to show its limit, or, once
    /// it has built, when asked to push.
    struct SilentEngine {
        shows_its_limit: bool,
    }

    #[async_trait]
    impl ImageEngine for SilentEngine {
        async fn mode(&self) -> Result<EngineMode, String> {
            Ok(EngineMode::Rootless)
        }
        async fn clear(&self) -> Result<(), String> {
            Ok(())
        }
        async fn holds(&self, _limits: BuildLimits) -> Result<(), String> {
            if self.shows_its_limit {
                return Ok(());
            }
            std::future::pending().await
        }
        async fn build(&self, _build: EngineBuild) -> EngineBuildResult {
            Engine::built()
        }
        async fn push(&self, _: &str, _: &str, _: &PublishBinding) -> Result<String, String> {
            std::future::pending().await
        }
    }

    /// Every later build on the host waits for the turn, so what holds it ends
    /// at the state's timeout, whatever the engine does.
    #[tokio::test]
    async fn an_engine_that_never_answers_holds_the_turn_no_longer_than_the_timeout() {
        let fixture = Fixture::new(
            &pinned(),
            Engine::new(EngineMode::Rootless, Engine::built()),
        );
        for (shows_its_limit, said) in [(true, "its push to"), (false, "did not show")] {
            let host = RunImageBuildUseCase::new(
                "node-7",
                fixture.config.clone(),
                Arc::new(States(None)),
                Arc::new(SilentEngine { shows_its_limit }),
                Arc::new(Sources(fixture.dir.path().to_path_buf())),
                Arc::new(Bindings(Some(PublishBinding {
                    registry: "registry.example.com".to_string(),
                    username: "ci".to_string(),
                    password: "not-shown".to_string(),
                    source_tag: None,
                }))),
                fixture.networks.clone(),
                fixture.minutes.clone(),
            );
            // The second one is given the turn the first one held.
            for _ in 0..2 {
                let mut hurried = input();
                hurried.timeout = Some(Duration::from_millis(300));
                let output = tokio::time::timeout(Duration::from_secs(10), host.run(hurried))
                    .await
                    .expect("the build ends at its timeout");
                assert!(
                    matches!(&output.outcome, ImageBuildOutcome::TimedOut(s) if s.contains(said)),
                    "{output:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_build_whose_program_was_killed_names_the_limit_and_the_field_to_raise() {
        let failed = |log: &str| {
            Engine::new(
                EngineMode::Rootless,
                EngineBuildResult::Failed {
                    log: log.to_string(),
                },
            )
        };
        for log in [
            "process didn't exit successfully: `rustc` (signal: 9, SIGKILL: kill)\n",
            "error: building at STEP \"RUN make\": while running runtime: exit status 137\n",
        ] {
            let output = Fixture::new(&pinned(), failed(log))
                .use_case()
                .run(input())
                .await;
            assert!(
                matches!(&output.outcome, ImageBuildOutcome::Failed(s)
                    if s.contains("2 GiB") && s.contains("spec.image_builds.memory")),
                "{output:?}"
            );
        }
        let output = Fixture::new(&pinned(), failed("error: exit status 1\n"))
            .use_case()
            .run(input())
            .await;
        assert!(
            matches!(&output.outcome, ImageBuildOutcome::Failed(s) if !s.contains("GiB")),
            "a failure of another kind does not speak of memory: {output:?}"
        );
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
