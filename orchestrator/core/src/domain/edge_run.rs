// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the orchestrator asks of an edge host that runs its tenant's isolated
//! runs (AEGIS ADR-117, Update of 2026-12-23, items 2, 4 and 7; zaru
//! ITEM-907): a run's networks, and one container on one of them, a step's or
//! a service's (Update of 2026-12-30 on services).
//!
//! Both ends read these: the orchestrator writes an order, signed, into a
//! sealed command, and the host refuses one it cannot read. A field this
//! build does not know is refused too, never passed over, so a newer
//! orchestrator's order is not half carried out by an older host.

use crate::domain::network_layer::{RunNetworkKind, Subnet};
use crate::domain::run_tree::{files_digest, files_in_messages, CheckoutFile};
use crate::domain::step_image::is_of_own_store;
use crate::domain::step_output::KeptOutput;
use crate::domain::workflow::ContainerService;
use crate::domain::workspace_secrets::{openings, SecretRef};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashMap};
use std::net::Ipv4Addr;
use uuid::Uuid;

/// Make a run's networks on the host and start its sidecar on them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunOrder {
    pub run: Uuid,
    /// The subnets of the run's step and service networks, from the
    /// orchestrator's pool: its network layer names containers by them.
    #[serde(with = "subnet_text")]
    pub steps: Subnet,
    #[serde(with = "subnet_text")]
    pub services: Subnet,
}

/// Make a further service network of a run on the host and join the run's
/// sidecar to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceNetworkOrder {
    pub run: Uuid,
    /// Which of the run's service networks, from 2 on: the first is made with
    /// the run.
    pub service: u32,
    #[serde(with = "subnet_text")]
    pub subnet: Subnet,
}

/// Run one container of a run on the host.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerOrder {
    pub run: Uuid,
    /// The container's id between the orchestrator and the host, chosen by
    /// the orchestrator, so it can stop a container it has no answer about.
    pub step: Uuid,
    /// For a service, which of the run's service networks it is on, counted
    /// from 1. A step has none and is on the step network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<u32>,
    /// The image, by digest.
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Where the container's own working volume is mounted. The host makes
    /// the volume with the container and removes it with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<String>,
    /// The run's files, which the container sees and cannot change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<OrderedTree>,
    /// The volumes the container shares with others of its run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<OrderedShared>,
    #[serde(default)]
    pub files: Vec<OrderedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<Bytes>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_as_user: Option<String>,
    #[serde(default)]
    pub read_only_root_filesystem: bool,
    /// Thousandths of a CPU.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// The container's address on its network.
    pub address: Ipv4Addr,
    /// The network layer's address on it: the container's DNS server and
    /// proxy.
    pub nal_address: Ipv4Addr,
    /// What the host keeps of the container's output.
    pub output: OrderedOutput,
}

/// The files of a container's run, as [`RunFiles`] brought them to the host.
/// It names nothing of the host's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderedTree {
    /// Their digest, [`RunFiles::tree`]. A host that did not receive them
    /// whole for this same run refuses the order.
    pub sha256: String,
    /// Where the container sees them.
    pub path: String,
}

/// A volume that containers of a run share. The host makes it for the first
/// and removes it with the run. It keeps it by the run and this id, so an
/// order reaches no other run's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderedShared {
    pub volume: Uuid,
    /// Where the container sees it.
    pub path: String,
    pub read_only: bool,
}

/// The most bytes of files one [`RunFiles`] carries, as they are sent. An
/// order is signed as base64 of its JSON, which adds a third, and is to stay
/// under the edge stream's 4 MiB message limit with its command around it.
pub const RUN_FILES_MAX_BYTES: usize = 2 * 1024 * 1024 + 512 * 1024;

/// The files of a run's tree, or a part of them, for the containers of that
/// run on its host.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunFiles {
    /// The run they are of. Every part names it, so that a host puts none
    /// among another run's files.
    pub run: Uuid,
    /// The digest of the whole tree
    /// ([`crate::domain::run_tree::checkout_digest`]).
    pub tree: String,
    pub first: bool,
    pub last: bool,
    pub files: Vec<CheckoutFile>,
}

impl RunFiles {
    /// The digest of `files`, and the parts that carry them to `run`'s host,
    /// in the order to send them.
    pub fn in_parts(run: Uuid, files: Vec<CheckoutFile>) -> Result<(String, Vec<Self>), String> {
        let tree = files_digest(&files);
        let groups = files_in_messages(files, RUN_FILES_MAX_BYTES)?;
        let count = groups.len();
        let part = |(i, files): (usize, Vec<CheckoutFile>)| Self {
            run,
            tree: tree.clone(),
            first: i == 0,
            last: i + 1 == count,
            files,
        };
        let parts = groups.into_iter().enumerate().map(part).collect();
        Ok((tree, parts))
    }
}

impl std::fmt::Debug for RunFiles {
    /// In a log, whose files they are and how many, and not what is in them.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunFiles")
            .field("run", &self.run)
            .field("tree", &self.tree)
            .field("files", &self.files.len())
            .finish_non_exhaustive()
    }
}

/// A file placed in the container before it starts, owned by root.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderedFile {
    pub path: String,
    pub content: Bytes,
    pub mode: u32,
}

/// What a host keeps of each of a container's two streams: what the
/// orchestrator's own runner keeps of a hosted step's
/// ([`KeptOutput`]), so a run reads the same wherever its container ran.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderedOutput {
    /// The most bytes kept of the beginning.
    pub first: u64,
    /// The most bytes kept of the end.
    pub last: u64,
    /// The values that are never kept, each by its reference, `PATH#FIELD`,
    /// which stands in its place. The container is given them anyway, in
    /// its environment, its files or its input.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
}

/// The most a host keeps of either end of a stream.
const MOST_KEPT: u64 = 1024 * 1024;

impl OrderedOutput {
    /// What the orchestrator's own runner would keep, for a host.
    pub fn of(keep: &KeptOutput) -> Self {
        Self {
            first: keep.first as u64,
            last: keep.last as u64,
            secrets: keep
                .secrets
                .iter()
                .map(|(r, v)| (format!("{}#{}", r.path, r.field), v.clone()))
                .collect(),
        }
    }

    /// What the host's reader is given; `None` where a secret's reference is
    /// not one.
    pub fn kept(&self) -> Option<KeptOutput> {
        let secrets = self
            .secrets
            .iter()
            .map(|(reference, value)| Some((SecretRef::parse(reference)?, value.clone())))
            .collect::<Option<HashMap<_, _>>>()?;
        Some(KeptOutput {
            first: usize::try_from(self.first).ok()?,
            last: usize::try_from(self.last).ok()?,
            secrets,
            live: None,
        })
    }
}

/// Bytes, written as base64.
#[derive(Clone, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

/// How a container ended on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerEnd {
    pub step: Uuid,
    /// The exit status; -1 where `error` says why there is none.
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub error: Option<String>,
}

impl std::fmt::Debug for ContainerOrder {
    /// The environment, the files and standard input may hold a secret, so
    /// an order in a log says which it is and no more.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContainerOrder")
            .field("run", &self.run)
            .field("step", &self.step)
            .field("image", &self.image)
            .finish_non_exhaustive()
    }
}

impl ContainerOrder {
    /// Which of its run's networks the container is on, its only one.
    pub fn network(&self) -> RunNetworkKind {
        self.service
            .map_or(RunNetworkKind::Steps, RunNetworkKind::of_service)
    }

    /// What a service is not given, where this order gives it, or `None`.
    fn service_refusal(&self) -> Option<&'static str> {
        if self.service? == 0 {
            return Some("a run's service networks are counted from 1");
        }
        let given_more = self.volume.is_some()
            || self.tree.is_some()
            || !self.shared.is_empty()
            || !self.files.is_empty()
            || self.stdin.is_some()
            || !self.output.secrets.is_empty();
        if given_more {
            return Some("a service is given no volume, no file, no input and no secret");
        }
        let limited = self.cpu_millis.is_some_and(|cpu| cpu > 0)
            && self.memory_bytes.is_some_and(|memory| memory > 0);
        (!limited).then_some("a service runs with a CPU and a memory limit alone")
    }

    /// Why the shared volumes cannot be mounted as ordered, or `None`.
    fn shared_refusal(&self) -> Option<String> {
        fn within(path: &str, of: &str) -> bool {
            path.strip_prefix(of)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        }
        let own = self.volume.as_deref();
        let tree = self.tree.as_ref().map(|tree| tree.path.as_str());
        for (i, shared) in self.shared.iter().enumerate() {
            let path = shared.path.as_str();
            if !is_plain(path) {
                return Some("a shared volume's path is not a plain absolute path".to_string());
            }
            let before = self.shared[..i].iter().map(|other| other.path.as_str());
            let mut mounts = own.into_iter().chain(tree).chain(before);
            let meets = mounts.any(|other| within(path, other) || within(other, path));
            let placed = |file: &OrderedFile| !is_plain(&file.path) || within(&file.path, path);
            if meets || self.files.iter().any(placed) {
                return Some(format!(
                    "the shared volume at {path} is mounted by itself: no other mount meets it and no file is placed in it"
                ));
            }
        }
        None
    }

    /// Why no host may run this, or `None`.
    pub fn refusal(&self) -> Option<String> {
        if !names_its_content(&self.image) {
            return Some(not_pinned(&self.image));
        }
        if let Some(why) = self.service_refusal() {
            return Some(why.to_string());
        }
        if self.volume.as_deref().is_some_and(|path| !is_plain(path)) {
            return Some("the working volume's path is not a plain absolute path".to_string());
        }
        if let Some(tree) = &self.tree {
            if !is_plain(&tree.path) {
                return Some(
                    "the path of the run's files is not a plain absolute path".to_string(),
                );
            }
            let among_them = |path: &str| {
                path.strip_prefix(tree.path.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            let writes = self.volume.as_deref().is_some_and(among_them)
                || self
                    .files
                    .iter()
                    .any(|file| !is_plain(&file.path) || among_them(&file.path));
            if writes {
                return Some(format!(
                    "the run's files at {} are read-only: nothing is mounted or placed among them",
                    tree.path
                ));
            }
        }
        if let Some(why) = self.shared_refusal() {
            return Some(why);
        }
        if self.output.first > MOST_KEPT || self.output.last > MOST_KEPT {
            return Some(format!(
                "a host keeps at most {MOST_KEPT} bytes of either end of an output"
            ));
        }
        if self.output.kept().is_none() {
            // The reference is not quoted: a misplaced value would be.
            return Some("a secret of the order is not named PATH#FIELD".to_string());
        }
        None
    }
}

/// Why no edge host may run `service` beside its state's steps, or `None`
/// (ADR-117, Update of 2026-12-30 on services, items 3, 5 and 6).
pub fn service_refusal(service: &ContainerService) -> Option<String> {
    if is_of_own_store(&service.image) {
        return Some(format!(
            "image {} is in the orchestrator's own store alone",
            service.image
        ));
    }
    if !names_its_content(&service.image) {
        return Some(not_pinned(&service.image));
    }
    if service.registry_credentials.is_some() {
        return Some("a registry's credential is not carried to an edge host yet".to_string());
    }
    let names_secret = |(key, value): (&String, &String)| openings(key) + openings(value) > 0;
    if service.env.iter().any(names_secret) {
        return Some("a service on an edge host is given no secret, and its env names one".into());
    }
    None
}

fn not_pinned(image: &str) -> String {
    format!("image {image} is not pinned: an edge host runs <name>@sha256:<digest> alone")
}

/// Whether `image` is `<name>@sha256:<64 hex digits>`.
fn names_its_content(image: &str) -> bool {
    image.split_once("@sha256:").is_some_and(|(name, digest)| {
        !name.is_empty() && digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
    })
}

/// Whether `path` is absolute, below `/`, with no empty, `.` or `..` part.
fn is_plain(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|below| {
        below
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".."))
    })
}

impl Serialize for Bytes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD
            .decode(text)
            .map(Bytes)
            // The decoder's own message quotes the byte it stopped at.
            .map_err(|_| serde::de::Error::custom("not base64"))
    }
}

mod subnet_text {
    use super::*;

    pub fn serialize<S: Serializer>(subnet: &Subnet, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(subnet)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Subnet, D::Error> {
        Subnet::parse(&String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}
