// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The containers of an isolated run on an edge host (AEGIS ADR-117, Update
//! of 2026-12-23; zaru ITEM-907): the run's two internal networks, the
//! `aegis nal-forward` sidecar on them, each container, and their removal.
//!
//! The host decides nothing about the network. A container reaches only the
//! sidecar, and the sidecar only the sockets in the run's directory, which
//! [`RunHost::open`] hands to whatever carries them to the orchestrator.
//!
//! A container is given nothing of the host: no path, no engine socket, no
//! credential. Its mounts are volumes of the engine: one made for it and
//! removed with it, one of its run's files, which it only reads, and those
//! that containers of its run share, removed with the run.
//!
//! The run's directory is also the host's record that the run is here. It is
//! made before anything else and removed after everything else, so the
//! directories a daemon finds when it starts name what a dead one left. When
//! they are gone too, the labels do: whatever is made here carries its run
//! and this host ([`RunHost::of_host`]).
//!
//! A service is a container as a step's is, on a service network of its own
//! (Update of 2026-12-30 on services).

mod files;

use self::files::{tree_mount, FilesHere, Taking};
use crate::domain::edge_run::{
    ContainerEnd, ContainerOrder, OrderedShared, RunOrder, ServiceNetworkOrder,
};
use crate::domain::network_layer::{
    RunNetwork, RunNetworkError, RunNetworkKind, RunNetworkProvider,
};
use crate::domain::runtime::{ContainerStepFile, RunEndpoint};
use crate::infrastructure::container_step_runner::{
    capabilities_at_start, capture_attached, step_log_config, with_image_roots, CaptureError,
    CapturedOutput,
};
use crate::infrastructure::network_layer::forwarder::{CONN_SOCKET, CONTROL_SOCKET, DIAL_SOCKET};
use crate::infrastructure::network_layer::nal::PROXY_PORT;
use crate::infrastructure::network_layer::run::SidecarRuntime;
use crate::infrastructure::network_layer::{
    create_contained, endpoint_settings, EngineRunNetworkProvider, EngineSidecars, EDGE_HOST_LABEL,
    OLDEST_DOCKER, RUN_NETWORK_EXECUTION_LABEL,
};
use crate::infrastructure::runtime::{ContainerEngine, AGENT_PIDS_LIMIT};
use bollard::models::{
    ContainerCreateBody, HostConfig, Mount, MountType, MountVolumeOptions, NetworkingConfig,
    VolumeCreateRequest,
};
use bollard::query_parameters::{
    AttachContainerOptions, CreateImageOptions, InspectImageOptions, ListContainersOptions,
    ListVolumesOptions, RemoveContainerOptions, RemoveVolumeOptions, StartContainerOptions,
    UploadToContainerOptions,
};
use bollard::Docker;
use futures::StreamExt;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

/// The label naming the run a container or a volume on this host is of.
pub const EDGE_RUN_LABEL: &str = "aegis.ai/edge-run";

/// How long a started sidecar has to connect.
const SIDECAR_CONNECTS_WITHIN: Duration = Duration::from_secs(30);
/// How long a host has to pull one image, over a person's own connection.
const PULLS_WITHIN: Duration = Duration::from_secs(15 * 60);
/// How long a closing run waits for its stopped containers to be removed by
/// the calls that ran them.
const CONTAINERS_END_WITHIN: Duration = Duration::from_secs(30);
/// How often, and how many times, a removal the engine refused is tried.
const REMOVAL_TRIES: u32 = 4;
const REMOVAL_PAUSE: Duration = Duration::from_millis(500);

const STOPPED: &str = "the container was stopped";

/// The user of a run's sidecar. Root in a rootless engine's namespace is this
/// daemon's own user on the host, who alone may open the run directory's
/// sockets.
const SIDECAR_USER: &str = "0:0";

/// Whether `docker`'s engine runs rootless, by its own word.
///
/// A run's network is internal: no route leads out of it. An engine that runs
/// as root still gives the network an address of the host, and a container
/// reaches what listens there; and root in a container is the host's root. A
/// rootless engine keeps both in a namespace of its own.
async fn is_rootless(docker: &Docker) -> Result<bool, bollard::errors::Error> {
    let options = docker.info().await?.security_options.unwrap_or_default();
    Ok(options
        .iter()
        .any(|option| option.split(',').any(|part| part == "name=rootless")))
}

/// Why `docker`'s engine is given no run's containers, in a sentence, or
/// `None` when it is: it is rootless, and Podman or a Docker that is not older
/// than [`OLDEST_DOCKER`]. An engine that does not say is refused.
pub async fn engine_refusal(docker: &Docker) -> Option<String> {
    match is_rootless(docker).await {
        Ok(true) => {}
        Ok(false) => {
            return Some(
                "this host's container engine runs as root: runs need a rootless one".to_string(),
            )
        }
        Err(e) => {
            return Some(format!(
                "this host's container engine does not say whether it is rootless: {e}"
            ))
        }
    }
    let said = match docker.version().await {
        Ok(version) => serde_json::to_value(&version).unwrap_or_default(),
        Err(e) => {
            return Some(format!(
                "this host's container engine does not say its version: {e}"
            ))
        }
    };
    let version = match ContainerEngine::detect_from_version_payload(&said) {
        ContainerEngine::Podman { .. } => return None,
        ContainerEngine::Docker { version } => version,
        ContainerEngine::Unknown => "of an unknown version".to_string(),
    };
    let major = version
        .split('.')
        .next()
        .and_then(|n| n.parse::<u32>().ok());
    if major.is_some_and(|major| major >= OLDEST_DOCKER) {
        return None;
    }
    Some(format!(
        "this host's container engine is Docker {version}: runs need Docker {OLDEST_DOCKER} or newer, or Podman"
    ))
}

/// A run's sockets on this host, for whatever carries them.
pub struct OpenRun {
    /// The sidecar's control connection. Closing it ends the sidecar.
    pub control: UnixStream,
    /// One connection for each connection or datagram of a container.
    pub conn: UnixListener,
    /// The sidecar's socket for a connection to a peer on the run's service
    /// network.
    pub dial: PathBuf,
}

/// This host's engine, for its tenant's isolated runs.
pub struct RunHost {
    docker: Docker,
    networks: EngineRunNetworkProvider,
    sidecars: EngineSidecars,
    sidecar_image: String,
    root: PathBuf,
    /// The containers and the parts of files taken: each one's run, and what
    /// stops it.
    running: Mutex<HashMap<Uuid, (Uuid, CancellationToken)>>,
    /// The runs that are being removed, for which nothing more is taken.
    /// Looked at and changed with `running` held.
    ending: Mutex<HashSet<Uuid>>,
    /// The files each run was sent.
    files: Mutex<HashMap<Uuid, Arc<FilesHere>>>,
    /// The label with this host's own id; empty until it is known.
    host_label: HashMap<String, String>,
    /// Held while a further service network is made or removed, so that the
    /// removal of one still being made comes after it.
    further: tokio::sync::Mutex<()>,
}

impl RunHost {
    /// The runs of `docker`, their directories under `root`; an error when its
    /// engine is given none ([`engine_refusal`]). `sidecar_image`
    /// is this daemon's own choice and never an order's: that container is
    /// given the run's directory. `socket` is where `docker` listens: on
    /// Podman a run's networks are made through its own API there, as a
    /// node's are, so that a container asks the network layer for names.
    pub async fn new(
        docker: Docker,
        root: PathBuf,
        sidecar_image: String,
        socket: Option<PathBuf>,
    ) -> std::io::Result<Self> {
        if let Some(why) = engine_refusal(&docker).await {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, why));
        }
        tokio::fs::create_dir_all(&root).await?;
        tokio::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).await?;
        Ok(Self {
            networks: EngineRunNetworkProvider::new(docker.clone()).with_podman_api(socket),
            sidecars: EngineSidecars::new(docker.clone()),
            docker,
            sidecar_image,
            root,
            running: Mutex::new(HashMap::new()),
            ending: Mutex::new(HashSet::new()),
            files: Mutex::new(HashMap::new()),
            host_label: HashMap::new(),
            further: tokio::sync::Mutex::new(()),
        })
    }

    /// Label whatever is made here with `host`, this edge host's own id. The
    /// engine may serve another daemon or an orchestrator too, and by this a
    /// daemon knows its own.
    pub fn of_host(mut self, host: &str) -> Self {
        self.host_label = HashMap::from([(EDGE_HOST_LABEL.to_string(), host.to_string())]);
        self.networks = self.networks.labelled(self.host_label.clone());
        self.sidecars = self.sidecars.labelled(self.host_label.clone());
        self
    }

    /// What a container or a volume of `run` is labelled with.
    fn labels(&self, run: Uuid) -> HashMap<String, String> {
        let mut labels = self.host_label.clone();
        labels.insert(EDGE_RUN_LABEL.to_string(), run.to_string());
        labels
    }

    fn dir(&self, run: Uuid) -> PathBuf {
        self.root.join(run.simple().to_string())
    }

    /// Make `order`'s networks and start its sidecar. Whatever was made is
    /// removed again when a part of it fails.
    pub async fn open(&self, order: &RunOrder) -> Result<OpenRun, RunNetworkError> {
        let dir = self.dir(order.run);
        // Not `create_dir_all`: a directory already there is a run already
        // here, and a second order for it must not end in its removal.
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|e| directory_error("create", e))?;
        match self.open_in(order, &dir).await {
            Ok(open) => {
                info!(run = %order.run, "an isolated run's networks are made on this host");
                Ok(open)
            }
            Err(e) => {
                if let Err(left) = self.close(order.run).await {
                    warn!(run = %order.run, error = %left, "a run that did not open left something behind");
                }
                Err(e)
            }
        }
    }

    async fn open_in(&self, order: &RunOrder, dir: &Path) -> Result<OpenRun, RunNetworkError> {
        let only_this_user = |path: PathBuf, mode: u32| async move {
            tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .await
                .map_err(|e| directory_error("restrict", e))
        };
        only_this_user(dir.to_path_buf(), 0o700).await?;
        let control = UnixListener::bind(dir.join(CONTROL_SOCKET))
            .map_err(|e| directory_error("listen on control", e))?;
        let conn = UnixListener::bind(dir.join(CONN_SOCKET))
            .map_err(|e| directory_error("listen on conn", e))?;
        only_this_user(dir.join(CONTROL_SOCKET), 0o600).await?;
        only_this_user(dir.join(CONN_SOCKET), 0o600).await?;
        self.have_sidecar_image()
            .await
            .map_err(RunNetworkError::Runtime)?;

        let steps = self
            .networks
            .create(order.run, RunNetworkKind::Steps, Some(order.steps))
            .await?;
        let services = self
            .networks
            .create(order.run, RunNetworkKind::Services, Some(order.services))
            .await?;
        self.sidecars
            .start(
                order.run,
                &self.sidecar_image,
                SIDECAR_USER,
                dir,
                &steps,
                &services,
            )
            .await?;
        let (control, _) = tokio::time::timeout(SIDECAR_CONNECTS_WITHIN, control.accept())
            .await
            .map_err(|_| {
                RunNetworkError::Runtime(format!(
                    "the run's sidecar did not connect within {}s",
                    SIDECAR_CONNECTS_WITHIN.as_secs()
                ))
            })?
            .map_err(|e| directory_error("accept the sidecar", e))?;
        Ok(OpenRun {
            control,
            conn,
            dial: dir.join(DIAL_SOCKET),
        })
    }

    /// Make `order`'s further service network and join the run's sidecar to
    /// it. One that could not be joined is removed again, and the run stays.
    pub async fn join(&self, order: &ServiceNetworkOrder) -> Result<(), String> {
        let kind = further_network(order.service)?;
        // The run's end waits for this, and then removes what it made.
        let taking = Taking::of(self, order.run)?;
        let _one_at_a_time = self.further.lock().await;
        // An order whose answer was lost may have left one.
        self.remove_service_network(order.run, kind).await?;
        let made = self.make_service_network(order, kind).await;
        let ended = taking.stop.is_cancelled();
        if made.is_err() || ended {
            if let Err(left) = self.remove_service_network(order.run, kind).await {
                warn!(run = %order.run, error = %left, "a service network that was not joined was not removed");
            }
        }
        if ended {
            return Err(is_ending(order.run));
        }
        made.map_err(|e| e.to_string())
    }

    /// Remove the `service`th service network of `run`, whether or not it is
    /// here. The first is removed with the run alone.
    pub async fn leave(&self, run: Uuid, service: u32) -> Result<(), String> {
        let kind = further_network(service)?;
        let _one_at_a_time = self.further.lock().await;
        self.remove_service_network(run, kind).await
    }

    async fn make_service_network(
        &self,
        order: &ServiceNetworkOrder,
        kind: RunNetworkKind,
    ) -> Result<(), RunNetworkError> {
        let subnet = Some(order.subnet);
        let network = self.networks.create(order.run, kind, subnet).await?;
        let sidecar = EngineSidecars::name_for(order.run);
        let address = Some(order.subnet.nal_address());
        self.networks.connect(&network, &sidecar, address).await
    }

    async fn remove_service_network(&self, run: Uuid, kind: RunNetworkKind) -> Result<(), String> {
        let network = RunNetwork {
            name: RunNetwork::name_of(kind, run),
            execution_id: run,
            kind,
            subnet: None,
        };
        // An engine keeps a network that has a member. The sidecar may not be
        // on it, or be gone already.
        let sidecar = EngineSidecars::name_for(run);
        let _ = self.networks.disconnect(&network, &sidecar).await;
        self.remove_network(&network.name).await
    }

    /// Take `order`, or say in a sentence why this host does not. Nothing is
    /// asked of the engine yet, but a stop of the step is heard from here on.
    pub fn accept(self: &Arc<Self>, order: ContainerOrder) -> Result<AcceptedContainer, String> {
        if let Some(why) = order.refusal() {
            return Err(why);
        }
        if !self.dir(order.run).is_dir() {
            return Err(format!("this host has no run {}", order.run));
        }
        if let Some(tree) = &order.tree {
            if !self.has_files(order.run, &tree.sha256) {
                return Err("this host does not have the files the container is to see".to_string());
            }
        }
        let stop = self.begin(order.run, order.step)?;
        Ok(AcceptedContainer {
            host: self.clone(),
            order,
            stop,
        })
    }

    /// Know `id`, a container or a part of the files of `run`, among what
    /// runs here, and answer what stops it. Refused for a run that is being
    /// removed: its removal may already have looked for what this would make.
    fn begin(&self, run: Uuid, id: Uuid) -> Result<CancellationToken, String> {
        let mut running = self.running.lock();
        if self.ending.lock().contains(&run) {
            return Err(is_ending(run));
        }
        if !self.dir(run).is_dir() {
            return Err(format!("this host has no run {run}"));
        }
        // A second call for a step would end by removing the first one's
        // container.
        if running.contains_key(&id) {
            return Err(format!("step {id} is already running here"));
        }
        let stop = CancellationToken::new();
        running.insert(id, (run, stop.clone()));
        Ok(stop)
    }

    /// Stop the container of `step`, if this host has it. The call that runs
    /// it removes it and answers; saying so twice does no harm.
    pub fn stop(&self, step: Uuid) {
        if let Some((_, stop)) = self.running.lock().get(&step) {
            stop.cancel();
        }
    }

    async fn run_to_end(
        &self,
        order: &ContainerOrder,
        stop: &CancellationToken,
    ) -> Result<CapturedOutput, String> {
        // `accept` refused an order whose output cannot be kept to.
        let keep = order
            .output
            .kept()
            .ok_or("the order does not say what to keep of the output")?;
        tokio::select! {
            _ = stop.cancelled() => return Err(STOPPED.to_string()),
            pulled = self.have_image(&order.image) => pulled?,
        }
        // From here to the start no stop is looked at: a request dropped
        // half-way could still make a container after it was looked for.
        let name = container_name(order.step);
        let image_user = self.image_user(order).await;
        let capabilities = capabilities_at_start(order.run_as_user.as_deref(), &image_user);
        if order.volume.is_some() {
            self.docker
                .create_volume(VolumeCreateRequest {
                    name: Some(volume_name(order.step)),
                    labels: Some(self.labels(order.run)),
                    ..Default::default()
                })
                .await
                .map_err(|e| format!("make its volume: {e}"))?;
        }
        for shared in &order.shared {
            // The engine answers with the volume where it has it already.
            self.docker
                .create_volume(VolumeCreateRequest {
                    name: Some(shared_name(order.run, shared.volume)),
                    labels: Some(self.labels(order.run)),
                    ..Default::default()
                })
                .await
                .map_err(|e| format!("make the shared volume at {}: {e}", shared.path))?;
        }
        create_contained(
            &self.docker,
            Some(name.clone()),
            container_body(order, capabilities, self.labels(order.run)),
            Some(&endpoint_of(order)),
        )
        .await
        .map_err(|e| format!("create it: {e}"))?;
        self.place_files(order, &name).await?;
        // Attached before it starts, as a hosted step is: its output is read
        // from the first byte, and its standard input is written there.
        let attached = self
            .docker
            .attach_container(
                &name,
                Some(AttachContainerOptions {
                    stdin: order.stdin.is_some(),
                    stdout: true,
                    stderr: true,
                    stream: true,
                    ..Default::default()
                }),
            )
            .await
            .map_err(|e| format!("attach to it: {e}"))?;
        if stop.is_cancelled() {
            return Err(STOPPED.to_string());
        }
        self.docker
            .start_container(&name, None::<StartContainerOptions>)
            .await
            .map_err(|e| format!("start it: {e}"))?;
        // The input is written beside the reading, within the same limit: a
        // process that never reads it is still stopped at its timeout, and
        // one that ends without reading it all has ended.
        let stdin = order.stdin.as_ref().map(|bytes| bytes.0.as_slice());
        let timeout = order.timeout_secs.map(Duration::from_secs);
        tokio::select! {
            _ = stop.cancelled() => Err(STOPPED.to_string()),
            captured = capture_attached(&self.docker, &name, attached, stdin, timeout, &keep) => {
                captured.map_err(|e| match e {
                    CaptureError::Timeout { timeout_secs } => {
                        format!("it did not end within {timeout_secs}s and was stopped")
                    }
                    CaptureError::Docker(e) => e,
                })
            }
        }
    }

    /// The user the image names, read where the order names none; `None` when
    /// the image could not be read.
    async fn image_user(&self, order: &ContainerOrder) -> Option<Option<String>> {
        if order.run_as_user.is_some() {
            return Some(None);
        }
        let image = self
            .docker
            .inspect_image(&order.image, None::<InspectImageOptions>)
            .await;
        match image {
            Ok(image) => Some(image.config.and_then(|config| config.user)),
            Err(e) => {
                warn!(image = %order.image, error = %e, "could not read the image's user; its container is given no capability");
                None
            }
        }
    }

    /// Pull the sidecar's image unless the engine has it. A daemon does this
    /// before it says it is a runner, so a host's first run does not wait.
    pub async fn have_sidecar_image(&self) -> Result<(), String> {
        self.have_image(&self.sidecar_image).await
    }

    async fn have_image(&self, image: &str) -> Result<(), String> {
        tokio::time::timeout(PULLS_WITHIN, self.pull_if_absent(image))
            .await
            .unwrap_or_else(|_| {
                let minutes = PULLS_WITHIN.as_secs() / 60;
                Err(format!(
                    "image {image} was not pulled within {minutes} minutes"
                ))
            })
    }

    /// Pull `image` unless the engine has it. No credential is sent.
    async fn pull_if_absent(&self, image: &str) -> Result<(), String> {
        if self
            .docker
            .inspect_image(image, None::<InspectImageOptions>)
            .await
            .is_ok()
        {
            return Ok(());
        }
        let mut pull = self.docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(image.to_string()),
                ..Default::default()
            }),
            None,
            None,
        );
        while let Some(progress) = pull.next().await {
            progress.map_err(|e| format!("pull image {image}: {e}"))?;
        }
        Ok(())
    }

    /// Put `order`'s files into the created container, then give its volume
    /// to the user it runs as. In that order: a file below the volume's path
    /// comes with its parent directories, which belong to root.
    async fn place_files(&self, order: &ContainerOrder, name: &str) -> Result<(), String> {
        if !order.files.is_empty() {
            let files: Vec<ContainerStepFile> = order
                .files
                .iter()
                .map(|file| ContainerStepFile {
                    path: file.path.clone(),
                    content: file.content.0.clone(),
                    mode: file.mode,
                })
                .collect();
            let files = with_image_roots(&self.docker, name, &files).await?;
            let archive = crate::infrastructure::runtime::container_files_archive(&files)?;
            self.upload(name, "/", archive).await?;
        }
        if let Some(path) = &order.volume {
            let archive = owned_directory(order.run_as_user.as_deref())
                .map_err(|e| format!("own its volume: {e}"))?;
            self.upload(name, path, archive).await?;
        }
        for shared in order.shared.iter().filter(|shared| !shared.read_only) {
            // The run's steps may run as different users.
            let archive = owned_directory(None)
                .map_err(|e| format!("open the shared volume at {}: {e}", shared.path))?;
            self.upload(name, &shared.path, archive).await?;
        }
        Ok(())
    }

    async fn upload(&self, name: &str, path: &str, archive: Vec<u8>) -> Result<(), String> {
        self.docker
            .upload_to_container(
                name,
                Some(UploadToContainerOptions {
                    path: path.to_string(),
                    ..Default::default()
                }),
                bollard::body_full(archive.into()),
            )
            .await
            .map_err(|e| format!("place files at {path}: {e}"))
    }

    /// End `run`: stop its containers, then remove them, their volumes, its
    /// sidecar and its networks, and last its directory. The directory stays
    /// when any of it could not be removed, so the next start tries again,
    /// and until then nothing is taken for the run.
    pub async fn close(&self, run: Uuid) -> Result<(), String> {
        {
            let running = self.running.lock();
            self.ending.lock().insert(run);
            for (of, stop) in running.values() {
                if *of == run {
                    stop.cancel();
                }
            }
        }
        let waited = Instant::now();
        while self.running.lock().values().any(|(of, _)| *of == run)
            && waited.elapsed() < CONTAINERS_END_WITHIN
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.files.lock().remove(&run);
        let mut tried = 0;
        loop {
            tried += 1;
            match self.remove_all_of(run).await {
                Ok(()) => break,
                Err(e) if tried == REMOVAL_TRIES => return Err(e),
                Err(_) => tokio::time::sleep(REMOVAL_PAUSE).await,
            }
        }
        match tokio::fs::remove_dir_all(self.dir(run)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(directory_error("remove", e).to_string())
            }
            _ => {
                // Without its directory the run is not here at all.
                let _running = self.running.lock();
                self.ending.lock().remove(&run);
                Ok(())
            }
        }
    }

    /// Remove every run a daemon before this one left here: each has a
    /// directory, or something on the engine that is labelled as this host's,
    /// and none has a stream any more. Called before the daemon takes a
    /// command. Answers how many were removed.
    pub async fn remove_left_runs(&self) -> usize {
        let mut left = self.labelled_runs().await;
        match tokio::fs::read_dir(&self.root).await {
            Ok(mut entries) => {
                while let Ok(Some(entry)) = entries.next_entry().await {
                    // A name that is no run's is not this daemon's to remove.
                    if let Some(run) = entry
                        .file_name()
                        .to_str()
                        .and_then(|name| Uuid::try_parse(name).ok())
                    {
                        left.insert(run);
                    }
                }
            }
            Err(e) => warn!(error = %e, "the directory of this host's runs could not be read"),
        }
        let mut removed = 0;
        for run in left {
            match self.close(run).await {
                Ok(()) => {
                    removed += 1;
                    info!(%run, "removed an isolated run an earlier daemon left on this host");
                }
                Err(e) => {
                    warn!(%run, error = %e, "an isolated run an earlier daemon left could not be removed")
                }
            }
        }
        removed
    }

    /// The runs that something on the engine is labelled with beside this
    /// host's own id. What cannot be listed is passed over with a warning.
    async fn labelled_runs(&self) -> HashSet<Uuid> {
        let Some(host) = self.host_label.get(EDGE_HOST_LABEL) else {
            return HashSet::new();
        };
        let of_host = HashMap::from([(
            "label".to_string(),
            vec![format!("{EDGE_HOST_LABEL}={host}")],
        )]);
        let unread = |what: &str, error: bollard::errors::Error| {
            warn!(what, error = %error, "what an earlier daemon left on this host's engine could not all be listed");
        };
        let mut found: Vec<HashMap<String, String>> = Vec::new();
        let containers = self.docker.list_containers(Some(ListContainersOptions {
            all: true,
            filters: Some(of_host.clone()),
            ..Default::default()
        }));
        match containers.await {
            Ok(listed) => found.extend(listed.into_iter().filter_map(|c| c.labels)),
            Err(e) => unread("containers", e),
        }
        let volumes = self.docker.list_volumes(Some(ListVolumesOptions {
            filters: Some(of_host),
        }));
        match volumes.await {
            Ok(listed) => {
                let volumes = listed.volumes.unwrap_or_default();
                found.extend(volumes.into_iter().map(|v| v.labels));
            }
            Err(e) => unread("volumes", e),
        }
        match self.docker.list_networks(None).await {
            Ok(listed) => found.extend(listed.into_iter().filter_map(|n| n.labels)),
            Err(e) => unread("networks", e),
        }
        found
            .iter()
            .filter(|labels| labels.get(EDGE_HOST_LABEL) == Some(host))
            .filter_map(|labels| {
                let run = labels.get(EDGE_RUN_LABEL);
                let run = run.or_else(|| labels.get(RUN_NETWORK_EXECUTION_LABEL))?;
                Uuid::try_parse(run).ok()
            })
            .collect()
    }

    async fn remove_all_of(&self, run: Uuid) -> Result<(), String> {
        let of_run =
            HashMap::from([("label".to_string(), vec![format!("{EDGE_RUN_LABEL}={run}")])]);
        let containers = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(of_run.clone()),
                ..Default::default()
            }))
            .await
            .map_err(|e| format!("list its containers: {e}"))?;
        for container in containers.into_iter().filter_map(|c| c.id) {
            self.remove_container(&container).await?;
        }
        self.remove_container(&EngineSidecars::name_for(run))
            .await?;
        let volumes = self
            .docker
            .list_volumes(Some(ListVolumesOptions {
                filters: Some(of_run),
            }))
            .await
            .map_err(|e| format!("list its volumes: {e}"))?;
        for volume in volumes.volumes.unwrap_or_default() {
            self.remove_volume(&volume.name).await?;
        }
        for kind in [RunNetworkKind::Steps, RunNetworkKind::Services] {
            self.remove_network(&RunNetwork::name_of(kind, run)).await?;
        }
        let networks = self.docker.list_networks(None).await;
        let networks = networks.map_err(|e| format!("list its networks: {e}"))?;
        for network in networks.into_iter().filter_map(|n| n.name) {
            if RunNetwork::service_of(&network, run).is_some_and(|n| n > 1) {
                self.remove_network(&network).await?;
            }
        }
        Ok(())
    }

    async fn remove_network(&self, name: &str) -> Result<(), String> {
        already_gone(self.docker.remove_network(name).await)
            .map_err(|e| format!("remove network {name}: {e}"))
    }

    async fn remove_step(&self, step: Uuid) -> Result<(), String> {
        self.remove_container(&container_name(step)).await?;
        self.remove_volume(&volume_name(step)).await
    }

    async fn remove_container(&self, name: &str) -> Result<(), String> {
        let options = RemoveContainerOptions {
            force: true,
            // The unnamed volumes its image declares go with it.
            v: true,
            ..Default::default()
        };
        already_gone(self.docker.remove_container(name, Some(options)).await)
            .map_err(|e| format!("remove container {name}: {e}"))
    }

    async fn remove_volume(&self, name: &str) -> Result<(), String> {
        already_gone(
            self.docker
                .remove_volume(name, None::<RemoveVolumeOptions>)
                .await,
        )
        .map_err(|e| format!("remove volume {name}: {e}"))
    }
}

/// A container this host took, known to it until this is dropped.
pub struct AcceptedContainer {
    host: Arc<RunHost>,
    order: ContainerOrder,
    stop: CancellationToken,
}

impl AcceptedContainer {
    /// Run the container to its end, then remove it and its volume. Every
    /// way it can fail is in the answer's `error`.
    pub async fn run(self) -> ContainerEnd {
        let began = Instant::now();
        let step = self.order.step;
        let outcome = self.host.run_to_end(&self.order, &self.stop).await;
        if let Err(e) = self.host.remove_step(step).await {
            // The run's end looks for it again, by its label.
            warn!(run = %self.order.run, %step, error = %e, "a container that ended was not removed");
        }
        let duration_ms = began.elapsed().as_millis() as u64;
        match outcome {
            Ok(captured) => ContainerEnd {
                step,
                exit_code: captured.exit_code,
                stdout: captured.stdout.text,
                stderr: captured.stderr.text,
                duration_ms,
                error: None,
            },
            Err(error) => ContainerEnd {
                step,
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
                duration_ms,
                error: Some(error),
            },
        }
    }
}

impl Drop for AcceptedContainer {
    fn drop(&mut self) {
        self.host.running.lock().remove(&self.order.step);
    }
}

fn is_ending(run: Uuid) -> String {
    format!("run {run} is ending on this host")
}

/// The network of a run's `service`th service, where that one comes and goes
/// by itself.
fn further_network(service: u32) -> Result<RunNetworkKind, String> {
    match RunNetworkKind::of_service(service) {
        kind @ RunNetworkKind::FurtherServices(_) => Ok(kind),
        _ => Err("a run's first service network comes and goes with the run".to_string()),
    }
}

fn directory_error(what: &str, e: std::io::Error) -> RunNetworkError {
    RunNetworkError::Runtime(format!("the run's directory on this host: {what}: {e}"))
}

/// A removal's answer, where what is not there is as good as removed.
fn already_gone(answer: Result<(), bollard::errors::Error>) -> Result<(), bollard::errors::Error> {
    match answer {
        Err(bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(()),
        other => other,
    }
}

fn container_name(step: Uuid) -> String {
    format!("aegis-edge-step-{}", step.simple())
}

fn volume_name(step: Uuid) -> String {
    format!("aegis-edge-work-{}", step.simple())
}

fn shared_name(run: Uuid, volume: Uuid) -> String {
    format!("aegis-edge-shared-{}-{}", run.simple(), volume.simple())
}

/// The mount of a volume that containers of `run` share. It begins empty:
/// what an image has at the path is not copied into it.
fn shared_mount(run: Uuid, shared: &OrderedShared) -> Mount {
    Mount {
        typ: Some(MountType::VOLUME),
        source: Some(shared_name(run, shared.volume)),
        target: Some(shared.path.clone()),
        read_only: Some(shared.read_only),
        volume_options: Some(MountVolumeOptions {
            no_copy: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Where `order`'s container is: on its own network of its run.
fn endpoint_of(order: &ContainerOrder) -> RunEndpoint {
    RunEndpoint {
        network: RunNetwork::name_of(order.network(), order.run),
        address: order.address,
        nal_address: order.nal_address,
    }
}

/// The engine's request for `order`'s container, as a hosted one is made: on
/// its own network of its run alone, the network layer its DNS server and
/// proxy, every capability dropped but `capabilities`.
fn container_body(
    order: &ContainerOrder,
    capabilities: Vec<String>,
    labels: HashMap<String, String>,
) -> ContainerCreateBody {
    let network = endpoint_of(order).network;
    // A service that names no command keeps its image's.
    let keeps_command = order.service.is_some() && order.command.is_empty();
    let proxy = format!("http://{}:{PROXY_PORT}", order.nal_address);
    let mut env = order.env.clone();
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.entry(key.to_string()).or_insert_with(|| proxy.clone());
    }
    let takes_stdin = order.stdin.is_some().then_some(true);
    let own = order.volume.as_ref().map(|path| Mount {
        typ: Some(MountType::VOLUME),
        source: Some(volume_name(order.step)),
        target: Some(path.clone()),
        read_only: Some(false),
        ..Default::default()
    });
    let of_run = order.tree.as_ref();
    let of_run = of_run.map(|tree| tree_mount(order.run, &tree.path, true));
    let shared = order.shared.iter();
    let shared = shared.map(|shared| shared_mount(order.run, shared));
    let mounts: Vec<Mount> = own.into_iter().chain(of_run).chain(shared).collect();
    ContainerCreateBody {
        image: Some(order.image.clone()),
        entrypoint: order.entrypoint.clone(),
        cmd: (!keeps_command).then(|| order.command.clone()),
        env: Some(env.iter().map(|(k, v)| format!("{k}={v}")).collect()),
        working_dir: order.workdir.clone(),
        user: order.run_as_user.clone(),
        labels: Some(labels),
        open_stdin: takes_stdin,
        stdin_once: takes_stdin,
        attach_stdin: takes_stdin,
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        tty: Some(false),
        host_config: Some(HostConfig {
            // To a file, so that the log of a container whose stream broke
            // off can be read back whole.
            log_config: Some(step_log_config()),
            network_mode: Some(network.clone()),
            dns: Some(vec![order.nal_address.to_string()]),
            privileged: Some(false),
            cap_drop: Some(vec!["ALL".to_string()]),
            cap_add: Some(capabilities),
            security_opt: Some(vec!["no-new-privileges".to_string()]),
            readonly_rootfs: Some(order.read_only_root_filesystem),
            tmpfs: order
                .read_only_root_filesystem
                .then(|| HashMap::from([("/tmp".to_string(), "size=64m".to_string())])),
            pids_limit: Some(AGENT_PIDS_LIMIT),
            nano_cpus: order.cpu_millis.map(|millis| i64::from(millis) * 1_000_000),
            memory: order
                .memory_bytes
                .map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX)),
            mounts: Some(mounts),
            ..Default::default()
        }),
        networking_config: Some(NetworkingConfig {
            endpoints_config: Some(HashMap::from([(
                network,
                endpoint_settings(Some(order.address)),
            )])),
        }),
        ..Default::default()
    }
}

/// An archive of one directory, `./`, which unpacked at a volume's path gives
/// the volume to `user`. A user given by name, or none, is known only to the
/// image, so the volume, which no other run has, is open to any.
fn owned_directory(user: Option<&str>) -> std::io::Result<Vec<u8>> {
    let ids = user.and_then(|user| {
        let (uid, gid) = user.split_once(':').unwrap_or((user, "0"));
        Some((uid.parse::<u64>().ok()?, gid.parse::<u64>().ok()?))
    });
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(if ids.is_some() { 0o755 } else { 0o777 });
    let (uid, gid) = ids.unwrap_or((0, 0));
    header.set_uid(uid);
    header.set_gid(gid);
    let mut archive = tar::Builder::new(Vec::new());
    archive.append_data(&mut header, "./", std::io::empty())?;
    archive.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::network_layer::NotCreated;

    /// A host asks its engine for a run's container as it makes one, and not
    /// for one with a capability no container of a run is given.
    #[tokio::test]
    async fn a_widened_container_of_a_run_is_not_asked_for() {
        let order: ContainerOrder = serde_json::from_value(serde_json::json!({
            "run": Uuid::new_v4(),
            "step": Uuid::new_v4(),
            "image": format!("ghcr.io/example/agent@sha256:{}", "a".repeat(64)),
            "address": "10.90.0.5",
            "nal_address": "10.90.0.2",
            "output": { "first": 1024, "last": 1024 },
        }))
        .expect("an order");
        let endpoint = endpoint_of(&order);
        // Nothing listens there, so what is asked of it is the engine's error.
        let docker =
            Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
                .unwrap();
        let create = |capability: &str| {
            let body = container_body(&order, vec![capability.to_string()], HashMap::new());
            create_contained(&docker, None, body, Some(&endpoint))
        };

        let asked = create("CHOWN").await;
        assert!(matches!(asked, Err(NotCreated::Engine(_))), "{asked:?}");
        let refused = create("NET_RAW").await;
        assert!(
            matches!(&refused, Err(NotCreated::Widened(what)) if what.contains("NET_RAW")),
            "{refused:?}"
        );
    }
}
