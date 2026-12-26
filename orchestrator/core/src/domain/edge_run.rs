// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What the orchestrator asks of an edge host that runs its tenant's isolated
//! runs (AEGIS ADR-117, Update of 2026-12-23, items 2, 4 and 7; zaru
//! ITEM-907): a run's two networks, and one container on them.
//!
//! Both ends read these: the orchestrator writes an order, signed, into a
//! sealed command, and the host refuses one it cannot read. A field this
//! build does not know is refused too, never passed over, so a newer
//! orchestrator's order is not half carried out by an older host.

use crate::domain::network_layer::Subnet;
use crate::domain::step_output::KeptOutput;
use crate::domain::workspace_secrets::SecretRef;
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

/// Run one container of a run on the host.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerOrder {
    pub run: Uuid,
    /// The container's id between the orchestrator and the host, chosen by
    /// the orchestrator, so it can stop a container it has no answer about.
    pub step: Uuid,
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
    /// The container's address on the run's step network.
    pub address: Ipv4Addr,
    /// The network layer's address on it: the container's DNS server and
    /// proxy.
    pub nal_address: Ipv4Addr,
    /// What the host keeps of the container's output.
    pub output: OrderedOutput,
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
    /// Why no host may run this, or `None`.
    pub fn refusal(&self) -> Option<String> {
        if !names_its_content(&self.image) {
            return Some(format!(
                "image {} is not pinned: an edge host runs <name>@sha256:<digest> alone",
                self.image
            ));
        }
        if self.volume.as_deref().is_some_and(|path| !is_plain(path)) {
            return Some("the working volume's path is not a plain absolute path".to_string());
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
