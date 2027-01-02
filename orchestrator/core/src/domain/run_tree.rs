// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A workflow run's Carbon Forge code tree (AEGIS ADR-147)
//!
//! `carbon-forge` works on a Carbon Forge code tree instead of a git
//! repository. A start names it by the dispatch key `trees` (C2): one entry
//! naming its workspace, its path and the revision the run starts from, or
//! the lane or the release it is on. The
//! start materializes that revision into a volume of the run's own, named
//! `tree` and mounted at `/workspace` (C4), and records on the entry the
//! volume and the blob each file was verified against. The run's DIFF,
//! COMMIT and LAND are the interpreter's `tree_diff`, `tree_write` and
//! `tree_land` (C3, C5): the write puts the change on a lane of the run's
//! own, the landing lands that lane after the person's approval.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::domain::execution::ExecutionContexts;
use crate::domain::tenant::TenantId;
use crate::domain::volume::VolumeMount;
use crate::domain::workflow::ActionName;

/// The reserved input key by which a start names its run's tree (C2).
pub const TREES_INPUT_KEY: &str = "trees";

/// The shape a start's `trees` takes (C2).
pub const TREES_SHAPE: &str = "[{workspace, path, revision | lane | release}]";

/// The volume name by which a ContainerRun step mounts its run's tree (C4):
/// the run's, never a declared volume.
pub const RUN_TREE_VOLUME: &str = "tree";

/// Where an agent state of the run sees its tree (C4).
pub const RUN_TREE_MOUNT: &str = "/workspace";

/// The remote MCP server a run's tree lives on, as the node resolves it
/// from `spec.trees.server` and `seal_gateway.remote_servers`
/// ([`RunTreeServer::resolve`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunTreeServer {
    /// The server, by its own name.
    Server(String),
    /// No server could be chosen: the sentence a tree call is refused with.
    Unresolved(String),
}

impl Default for RunTreeServer {
    /// A node with no remote server: no tree server.
    fn default() -> Self {
        Self::resolve(None, &[]).unwrap_or_else(Self::Unresolved)
    }
}

impl RunTreeServer {
    /// [`Self::resolve`] of a node's `spec.trees` and `spec.seal_gateway`.
    pub fn of_config(
        trees: Option<&crate::domain::node_config::TreesConfig>,
        gateway: Option<&crate::domain::node_config::SealGatewayConfig>,
    ) -> anyhow::Result<Self> {
        let servers = match gateway {
            Some(gateway) => gateway.remote_server_entries()?,
            None => Vec::new(),
        };
        let configured = trees.and_then(|trees| trees.server.as_deref());
        Self::resolve(configured, &servers).map_err(anyhow::Error::msg)
    }

    /// The server's own name, if one was chosen.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Server(name) => Some(name),
            Self::Unresolved(_) => None,
        }
    }

    /// The tree server of a node whose `spec.trees.server` is `configured`
    /// and whose `seal_gateway.remote_servers` are `servers`.
    ///
    /// `configured` names an entry, by its name or a former name: that
    /// entry. `configured` names none: `Err`, the reason the daemon does not
    /// start. Unset: the one entry grounded with
    /// [`CARBON_FORGE_GROUND_TOOL`]; with none or several, `Unresolved`, so
    /// a node whose runs use no tree still starts and a tree call is
    /// refused with the sentence naming the setting.
    pub fn resolve(
        configured: Option<&str>,
        servers: &[crate::domain::node_config::RemoteServer],
    ) -> Result<Self, String> {
        if let Some(configured) = configured {
            return servers
                .iter()
                .find(|server| server.is_named(configured))
                .map(|server| Self::Server(server.name.clone()))
                .ok_or_else(|| {
                    let names: Vec<&str> = servers.iter().map(|s| s.name.as_str()).collect();
                    format!(
                        "spec.trees.server names '{configured}', which is no entry of \
                         seal_gateway.remote_servers ({names:?})"
                    )
                });
        }
        let grounded: Vec<&str> = servers
            .iter()
            .filter(|server| server.grounding_tool.as_deref() == Some(CARBON_FORGE_GROUND_TOOL))
            .map(|server| server.name.as_str())
            .collect();
        Ok(match grounded.as_slice() {
            [one] => Self::Server((*one).to_string()),
            [] => Self::Unresolved(format!(
                "This node has no server for workflow trees: set spec.trees.server to the \
                 seal_gateway.remote_servers entry your trees live on (no entry is grounded \
                 with {CARBON_FORGE_GROUND_TOOL})."
            )),
            several => Self::Unresolved(format!(
                "This node has several servers a workflow tree could live on ({}): set \
                 spec.trees.server to the one your trees live on.",
                several.join(", ")
            )),
        })
    }
}

/// The Carbon Forge tool a run's execution token always holds (NN ADR-0179
/// D4, AEGIS ADR-147 Update `execution-token-2026-10-17` X1).
pub const CARBON_FORGE_GROUND_TOOL: &str = "cortex.ground";

/// The Carbon Forge tools a run's start calls to materialize its tree into
/// its volume (C4), when any of its states needs the tree's files (X1).
pub const CARBON_FORGE_MATERIALIZE_TOOLS: &[&str] = &["trees.materialize", "blobs.get"];

/// The Carbon Forge tools each Action state calls (AEGIS ADR-147 Update
/// `execution-token-2026-10-17` X1): the run's declared reach is the union,
/// over the Action states its workflow names, of these rows, with
/// [`CARBON_FORGE_MATERIALIZE_TOOLS`] when it materializes and
/// [`CARBON_FORGE_GROUND_TOOL`]. Deny by default: an action with no row
/// reaches no Carbon Forge tool. The table is this constant, never read from
/// the agent or from the workflow's free text.
pub const CARBON_FORGE_ACTION_TOOLS: &[(ActionName, &[&str])] = &[
    (ActionName::TreeDiff, &["trees.materialize", "blobs.get"]),
    (
        ActionName::TreeWrite,
        &[
            "trees.materialize",
            "lanes.create",
            "trees.put",
            "blobs.put",
            "blobs.upload_begin",
            "blobs.upload_part",
            "blobs.upload_complete",
        ],
    ),
    // AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`: the
    // drift step reads the lane's report, and the landing reads it again for
    // the person's gate before it lands.
    (ActionName::DriftReport, &["symbols.drift"]),
    // ITEM-370: the landing reads its lane for the card before it lands.
    (
        ActionName::TreeLand,
        &["symbols.drift", "lanes.get", "lanes.land"],
    ),
    (ActionName::TreeCut, &["snapshots.cut"]),
    (ActionName::ArchiveRender, &["archives.render"]),
    // ITEM-370: the push reads what the archive holds, and where it goes,
    // for the card and again before it is sent.
    (
        ActionName::ArchivePush,
        &[
            "cuts.list",
            "trees.get",
            "archives.deploy_status",
            "archives.push",
        ],
    ),
    (ActionName::ArchiveDeployWait, &["archives.deploy_status"]),
    // Carbon Forge ADR-0228 D2: an alert raised or resolved in the run's
    // workspace, admitted there only for an execution whose attestation
    // verified.
    (ActionName::AlertRaise, &["alerts.raise"]),
    (ActionName::AlertResolve, &["alerts.resolve"]),
    // AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W6.
    (ActionName::AlertHeartbeat, &["alerts.heartbeat"]),
];

/// The refusal of a start naming a tree on a node that cannot materialize
/// one.
pub const NO_TREE_SERVICE: &str =
    "this node has no Carbon Forge tree service, so a run cannot be given trees";

/// The refusal of a tree step in a run whose tree has no files here.
pub const RUN_HOLDS_NO_TREE: &str = "this run holds no tree";

/// The refusal of a tree step in a run whose start named no tree. It says
/// what a start names.
pub const RUN_NAMES_NO_TREE: &str = "This run holds no tree: a run works on a code tree only when its start names it in `trees`, [{workspace, path, revision | lane | release}].";

/// The reserved input key by which a start names the Carbon Forge workspace
/// of a run that names no tree (AEGIS ADR-147 Update
/// `run-without-a-tree-2026-12-31`, W1).
pub const CARBON_FORGE_INPUT_KEY: &str = "carbon_forge";

/// The shape a start's `carbon_forge` takes (W1).
pub const CARBON_FORGE_SHAPE: &str = "{workspace}";

/// What a run that works on no code names to be given its execution token
/// (W1, W8).
pub const NAMES_A_WORKSPACE: &str = "A run that works on no code names its Carbon Forge workspace: its start with `carbon_forge`, {workspace}, or its manifest with `spec.carbon_forge.workspace`.";

/// What the refusal of an alert step adds in a run that names neither a tree
/// nor a workspace (W6, W8).
pub const ALERTS_NAME_A_WORKSPACE: &str = "An alert needs no tree: the run names its Carbon Forge workspace, its start with `carbon_forge`, {workspace}, or its manifest with `spec.carbon_forge.workspace`.";

/// The refusal of a start naming a workspace on a node with no Carbon Forge
/// server to mint its token at.
pub const NO_WORKSPACE_SERVICE: &str = "this node has no Carbon Forge server, so a run cannot be given a token for the workspace it names";

/// The sentence refusing a `carbon_forge` of any other shape (W1).
pub fn carbon_forge_refusal() -> String {
    format!(
        "carbon_forge must be {CARBON_FORGE_SHAPE}: the one Carbon Forge workspace the run calls, by its slug or its UUID, and nothing else"
    )
}

/// A workspace as a start names it (W1).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedWorkspace {
    workspace: String,
}

/// The workspace a start's `carbon_forge` names, or the refusal of one that
/// does not read.
pub fn parse_requested_workspace(value: &Value) -> Result<String, String> {
    let requested = RequestedWorkspace::deserialize(value).map_err(|_| carbon_forge_refusal())?;
    let workspace = requested.workspace.trim();
    if workspace.is_empty() {
        return Err(carbon_forge_refusal());
    }
    Ok(workspace.to_string())
}

/// The workspace a run's record `input` names in place of a tree, as
/// [`name_workspace`] wrote it; `None` when it names none.
pub fn named_workspace(input: &Value) -> Option<&str> {
    input
        .get(CARBON_FORGE_INPUT_KEY)?
        .get("workspace")?
        .as_str()
        .map(str::trim)
        .filter(|workspace| !workspace.is_empty())
}

/// Write `workspace` into a run's record `input` as the Carbon Forge
/// workspace it names in place of a tree.
pub fn name_workspace(input: &mut Value, workspace: &str) {
    if input.is_null() {
        *input = Value::Object(serde_json::Map::new());
    }
    if let Value::Object(map) = input {
        map.insert(
            CARBON_FORGE_INPUT_KEY.to_string(),
            serde_json::json!({ "workspace": workspace }),
        );
    }
}

/// W1: the one Carbon Forge workspace of a run that names no tree, which its
/// workflow's manifest (`spec.carbon_forge.workspace`) or its start's `input`
/// (`carbon_forge`) names; `None` when neither names one, and for a run that
/// names a tree, which keeps its tree's workspace. The names are compared as
/// written, before anything is asked of Carbon Forge. Refused with the
/// sentence returned are a `carbon_forge` that does not read, a start naming
/// another workspace than its manifest, and a tree in another workspace than
/// the one named beside it.
pub fn run_workspace(manifest: Option<&str>, input: &Value) -> Result<Option<String>, String> {
    let started = input
        .get(CARBON_FORGE_INPUT_KEY)
        .map(parse_requested_workspace)
        .transpose()?;
    let manifest = manifest.map(str::trim).filter(|named| !named.is_empty());
    if let (Some(manifest), Some(started)) = (manifest, started.as_deref()) {
        if manifest != started {
            return Err(format!(
                "This workflow's manifest names the Carbon Forge workspace '{manifest}' and the start names '{started}'. A run calls Carbon Forge in one workspace: name it as the manifest does, or not at all."
            ));
        }
    }
    let named = started.or_else(|| manifest.map(str::to_string));
    let trees = input.get(TREES_INPUT_KEY).and_then(Value::as_array);
    let Some(trees) = trees.filter(|trees| !trees.is_empty()) else {
        return Ok(named);
    };
    let Some(named) = named else {
        return Ok(None);
    };
    for tree in trees {
        let of_tree = tree.get("workspace").and_then(Value::as_str).map(str::trim);
        if let Some(of_tree) = of_tree.filter(|of_tree| *of_tree != named.as_str()) {
            return Err(format!(
                "This run's tree is in the Carbon Forge workspace '{of_tree}' and `carbon_forge` names '{named}'. A run that names a tree calls Carbon Forge in its tree's workspace: name it as the tree does, or not at all."
            ));
        }
    }
    Ok(None)
}

/// The refusal of `trees` given to anything but a workflow's start.
pub const TREES_ARE_A_WORKFLOWS: &str =
    "trees are given to a workflow run at its start, never to an agent execution";

/// The sentence refusing a `trees` of any other shape (C2).
pub fn trees_refusal() -> String {
    format!(
        "trees must be {TREES_SHAPE}: one tree, naming its Carbon Forge workspace, its path, and exactly one of the trunk revision the run starts from, the open lane it starts on and the number of the release it reads"
    )
}

/// A tree as a start names it: its workspace and path, and one of a trunk
/// revision, a lane of the person's own (AEGIS ADR-149 C2) and a release
/// (Carbon SCM R12.11a).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestedTree {
    workspace: String,
    path: String,
    #[serde(default)]
    revision: Option<i64>,
    #[serde(default)]
    lane: Option<String>,
    #[serde(default)]
    release: Option<i64>,
}

/// A run's tree as its record carries it: as named, and once materialized
/// the volume it was materialized into and the blob each file was verified
/// against (C4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunTree {
    pub workspace: String,
    pub path: String,
    /// The trunk revision the run starts from; `None` for a run started on
    /// a lane or on a release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<i64>,
    /// The lane of the person's own the run started on (AEGIS ADR-149 C2);
    /// `None`: the run writes to its own lane, [`tree_lane`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    /// The release the run is on, by its number (Carbon SCM R12.11a). A
    /// release never changes, and it can hold fixes that are not on the
    /// trunk, so it is read as itself and never as its base revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<i64>,
    /// The digest of the files the run's release was sealed with, as Carbon
    /// Forge dispatched the run: every page of the tree is held to it. `None`
    /// for a run that is on no release, or that no pipeline dispatched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_sha256: Option<String>,
    /// The lane's composition hash as its start read it from `lanes.get`,
    /// before the mint and again after the tree: what the run's tree is, and
    /// what Carbon Forge's attested gates compare. For a run dispatched on a
    /// release, the release's content hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition_hash: Option<String>,
    /// What Carbon Forge recorded of the lane with the pipeline run it
    /// dispatched; `None` for a run that is no pipeline's lane run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded: Option<RecordedLane>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blobs: Vec<TreeBlob>,
}

/// A lane as a pipeline's run was recorded on it (Carbon SCM ADR-0044 D1):
/// the trunk revision it is read over, and its own mark. The run's tree is
/// the lane over that revision, so a trunk that moves changes nothing of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedLane {
    /// `None`: the trunk held no such tree.
    pub trunk_revision_id: Option<i64>,
    pub lane_mark: LaneMark,
}

/// A lane's own state, whatever its trunk does (Carbon SCM R5.17): how many
/// rows it holds, how many of them compose, and the last sequence one took.
/// A dropped patch changes only how many compose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneMark {
    pub rows: u64,
    pub live: u64,
    pub sequence: u64,
}

/// One file of a materialized tree, the blob it was verified against, and
/// the git mode it was written with (AEGIS ADR-147 Update
/// `tree-modes-and-links-2026-12-22`, L1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeBlob {
    pub path: String,
    pub sha256: String,
    /// `100755` or `100644`. A run recorded before modes were kept holds
    /// none, and its files read as `100644`.
    #[serde(default = "regular_git_mode")]
    pub mode: String,
}

fn regular_git_mode() -> String {
    "100644".to_string()
}

impl TreeBlob {
    /// The mode the file is written with ([`file_mode_of`]).
    pub fn file_mode(&self) -> u32 {
        file_mode_of(&self.mode)
    }
}

/// The volume file mode of a tree entry's git mode: 0755 for `100755`,
/// else 0644 (AEGIS ADR-036 Update `file-modes-2026-12-22`, M1).
pub fn file_mode_of(git_mode: &str) -> u32 {
    if git_mode == "100755" {
        crate::domain::storage::EXECUTABLE_FILE_MODE
    } else {
        crate::domain::storage::REGULAR_FILE_MODE
    }
}

/// The git mode of a volume file of mode `mode`, as [`file_mode_of`] reads
/// it back.
pub fn git_mode_of(mode: u32) -> &'static str {
    if crate::domain::storage::volume_file_mode(mode)
        == crate::domain::storage::EXECUTABLE_FILE_MODE
    {
        "100755"
    } else {
        "100644"
    }
}

/// A file of a run's tree as its start verified it: its bytes, and the mode
/// the run's record holds for it (AEGIS ADR-147 Update
/// `tree-modes-and-links-2026-12-22`, L4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFile {
    pub bytes: Vec<u8>,
    pub mode: u32,
}

/// The trees a start names (C2): none, or exactly one entry of
/// `{workspace, path, revision}`, `{workspace, path, lane}` or
/// `{workspace, path, release}`; any other shape is refused by
/// [`trees_refusal`]. A materialized entry (one carrying a volume) is the
/// platform's and is never taken from a caller.
pub fn parse_requested_trees(value: &Value) -> Result<Vec<RunTree>, String> {
    let Value::Array(entries) = value else {
        return Err(trees_refusal());
    };
    if entries.len() > 1 {
        return Err(trees_refusal());
    }
    entries
        .iter()
        .map(|entry| {
            let tree: RequestedTree =
                serde_json::from_value(entry.clone()).map_err(|_| trees_refusal())?;
            if tree.workspace.trim().is_empty() || tree.path.trim().is_empty() {
                return Err(trees_refusal());
            }
            match (&tree.revision, &tree.lane, tree.release) {
                (Some(_), None, None) => {}
                (None, Some(lane), None) if !lane.trim().is_empty() => {}
                (None, None, Some(release)) if release > 0 => {}
                _ => return Err(trees_refusal()),
            }
            Ok(RunTree {
                workspace: tree.workspace,
                path: tree.path,
                revision: tree.revision,
                lane: tree.lane,
                release: tree.release,
                manifest_sha256: None,
                composition_hash: None,
                recorded: None,
                volume_id: None,
                blobs: Vec::new(),
            })
        })
        .collect()
}

/// The trees a run's record carries, as its start wrote them.
pub fn parse_run_trees(value: &Value) -> Result<Vec<RunTree>, String> {
    serde_json::from_value(value.clone()).map_err(|_| trees_refusal())
}

/// The lane a run writes its change to (C5): the run's own.
pub fn tree_lane(run: uuid::Uuid) -> String {
    format!("carbon-forge-{run}")
}

impl RunTree {
    /// The lane the run `run` acts on: the one its start named (AEGIS
    /// ADR-149 C2), else its own, [`tree_lane`].
    pub fn lane_of_run(&self, run: uuid::Uuid) -> String {
        self.lane.clone().unwrap_or_else(|| tree_lane(run))
    }

    /// The run's tree as its workflow's templates read it, under
    /// [`TREE_BLACKBOARD_KEY`]: its workspace, path, the lane the run acts
    /// on, the revision or the release it is on, and the composition its
    /// start pinned.
    /// What a `tool_call` on the tree server names its lane by (ADR-167
    /// D12.2: carbon-tree-check approves the lane it checked, at the
    /// composition read before materialisation). Never its volume or blobs.
    pub fn on_blackboard(&self, run: uuid::Uuid) -> Value {
        let mut tree = serde_json::json!({
            "workspace": self.workspace,
            "path": self.path,
            "lane": self.lane_of_run(run),
        });
        if let Some(revision) = self.revision {
            tree["revision"] = revision.into();
        }
        if let Some(release) = self.release {
            tree["release"] = release.into();
        }
        if let Some(composition_hash) = &self.composition_hash {
            tree["composition_hash"] = composition_hash.clone().into();
        }
        tree
    }
}

/// The blackboard key a run's tree is read under by its templates
/// (`{{tree.lane}}`); the platform's, never a caller's.
pub const TREE_BLACKBOARD_KEY: &str = "tree";

/// The refusal of a start on a lane that is not open.
pub fn lane_not_open(lane: &str, status: &str) -> String {
    format!("the lane '{lane}' is {status}, so no run can start on it; name an open lane or a trunk revision")
}

/// The refusal of a start whose lane moved while its tree was read.
pub fn lane_moved(lane: &str, before: &str, after: &str) -> String {
    format!(
        "the lane '{lane}' moved while the run's tree was read: its composition was {before} and is now {after}; nothing was started, start the run again"
    )
}

/// The refusal of a pipeline's run whose lane changed after the run was
/// recorded (Carbon SCM ADR-0044 D4): what the lane held, and what it holds.
pub fn recorded_lane_changed(lane: &str, held: &LaneMark, holds: &LaneMark) -> String {
    let change = if (held.rows, held.sequence) == (holds.rows, holds.sequence) {
        format!(
            "{} of its {} rows were live, and now {} are",
            held.live, held.rows, holds.live
        )
    } else {
        format!(
            "it held {} rows up to sequence {}, and now holds {} up to {}",
            held.rows, held.sequence, holds.rows, holds.sequence
        )
    };
    format!(
        "Lane {lane} changed after this run was recorded: {change}. Nothing was started; run the pipeline again for the lane as it is now."
    )
}

/// Why `page`, an answer of `trees.materialize` about `tree`, is not the
/// release the run is on (Carbon SCM R12.11a): `None` when it is, and for a
/// run on no release. A candidate is read by its number too, and it still
/// changes, so only what was released is taken. Where the run was dispatched
/// with the release's manifest, the page names that manifest.
pub fn release_read_refusal(tree: &RunTree, page: &Value) -> Option<String> {
    let release = tree.release?;
    let path = &tree.path;
    let answered = page.get("release").unwrap_or(&Value::Null);
    let number = answered.get("number").and_then(Value::as_i64);
    if number != Some(release) {
        let number = number.map_or("no release".to_string(), |number| {
            format!("release {number}")
        });
        return Some(format!(
            "This run is on release {release} of {path}, and trees.materialize answered {number}, so its tree was not read."
        ));
    }
    if answered.get("status").and_then(Value::as_str) != Some("released") {
        return Some(format!(
            "Number {release} of {path} is not released, and a run reads a release only once it is made."
        ));
    }
    let sealed = tree.manifest_sha256.as_deref()?;
    let held = page.get("manifest_sha256").and_then(Value::as_str);
    if held == Some(sealed) {
        return None;
    }
    Some(format!(
        "This run was dispatched on release {release} of {path} with the manifest_sha256 {sealed}, and trees.materialize answered {}, so its tree was not read.",
        held.unwrap_or("none")
    ))
}

/// The refusal of a write of a run on a release: its files stand beside the
/// trunk, and written over it they would take back what landed since.
pub fn release_not_written(release: i64) -> String {
    format!(
        "this run is on release {release}, which stands beside the trunk, so its files are not written to a lane; start a run on a trunk revision or on a lane to change the code"
    )
}

/// The refusal of a start whose lane conflicts with the trunk.
pub fn lane_in_conflict(lane: &str, conflict: &serde_json::Value) -> String {
    format!(
        "the lane '{lane}' is in conflict with the trunk ({conflict}); resolve the conflict on the lane, then start the run again"
    )
}

/// The SHA-256 of `bytes`, lowercase hex, as Carbon Forge names a blob.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The refusal of a blob whose bytes do not hash to its entry (C4).
pub fn blob_mismatch(path: &str, expected: &str, actual: &str) -> String {
    format!(
        "the blob of '{path}' does not hash to its entry: the tree names SHA-256 {expected}, its bytes hash to {actual}"
    )
}

/// Why an `image.build` state's `source` is not its run's own tree as the
/// run's start materialized it (AEGIS ADR-174 D3): `None` when it is.
///
/// The source names the run's tree by its path. A run started on a trunk
/// revision builds that revision and no other. A run started on a lane
/// builds the lane's composition its start pinned (AEGIS ADR-149 C2); the
/// revision its source names is the trunk revision that composition was
/// read over, so a change on the lane is built as the lane holds it, never
/// as the trunk does. A run started on a release builds that release: its
/// source names the release's number as its revision, since a release is no
/// revision of the trunk.
pub fn build_source_refusal(
    tree: &RunTree,
    source: &crate::domain::workflow::ImageBuildSource,
) -> Option<String> {
    if source.tree.trim().trim_matches('/') != tree.path.trim_matches('/') {
        return Some(format!(
            "source.tree '{}' is not this run's tree ({}): an image.build builds the tree its run was started on",
            source.tree, tree.path
        ));
    }
    if let Some(release) = tree.release {
        if source.revision.trim().parse::<i64>().ok() == Some(release) {
            return None;
        }
        return Some(format!(
            "source.revision '{}' is not the release this run is on ({release}): an image.build of a run on a release names the release's number as its revision, {{{{input.carbon_pipeline.release}}}} for a pipeline's run",
            source.revision
        ));
    }
    // A lane run builds the lane's composition, whatever trunk revision its
    // source names.
    let revision = tree.revision?;
    if source.revision.trim().parse::<i64>().ok() == Some(revision) {
        return None;
    }
    Some(format!(
        "source.revision '{}' is not the revision this run's tree holds ({revision}): an image.build builds its run's tree as the run's start materialized it",
        source.revision
    ))
}

/// The files of the run's tree a build reads (AEGIS ADR-174 D3): every
/// blob the run's record names (C4), read back from its volume as `files`,
/// refused unless it still hashes to that blob, with the mode the record
/// holds for it. A file the volume holds and the record does not name,
/// written there by a later state, is left out.
pub fn verified_tree_files(
    tree: &RunTree,
    mut files: std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<std::collections::BTreeMap<String, VerifiedFile>, String> {
    if tree.blobs.is_empty() {
        return Err(format!(
            "this run's tree {} names no file its start verified, so an image.build has no source",
            tree.path
        ));
    }
    let mut verified = std::collections::BTreeMap::new();
    for blob in &tree.blobs {
        let Some(bytes) = files.remove(&blob.path) else {
            return Err(format!(
                "'{}' of this run's tree is no longer in its volume",
                blob.path
            ));
        };
        let actual = sha256_hex(&bytes);
        if actual != blob.sha256 {
            return Err(format!(
                "'{}' of this run's tree changed after its start verified it: it was SHA-256 {}, it is {actual} now",
                blob.path, blob.sha256
            ));
        }
        let mode = blob.file_mode();
        verified.insert(blob.path.clone(), VerifiedFile { bytes, mode });
    }
    Ok(verified)
}

/// The blob the run's start verified for the file `path` of its tree (AEGIS
/// ADR-157 Update `host-state-from-the-cut-2026-12-22`, H2), or the sentence
/// refusing a path that leaves the tree or that its record does not name.
pub fn tree_file_blob<'a>(tree: &'a RunTree, path: &str) -> Result<&'a TreeBlob, String> {
    if !inside_tree(path) {
        return Err(format!(
            "'{path}' is not a path inside this run's tree {}: name a file relative to its root",
            tree.path
        ));
    }
    match tree.blobs.iter().find(|blob| blob.path == path) {
        Some(blob) => Ok(blob),
        None => Err(format!(
            "'{path}' is not a file of this run's tree {} as its start verified it",
            tree.path
        )),
    }
}

/// `bytes`, the file of `blob` read back from the run's volume, refused
/// unless they still hash to the blob its start verified.
pub fn verify_tree_file(blob: &TreeBlob, bytes: &[u8]) -> Result<(), String> {
    let actual = sha256_hex(bytes);
    if actual != blob.sha256 {
        return Err(format!(
            "'{}' of this run's tree changed after its start verified it: it was SHA-256 {}, it is {actual} now",
            blob.path, blob.sha256
        ));
    }
    Ok(())
}

/// A path that stays inside its tree: relative, with no empty, `.` or `..`
/// component.
fn inside_tree(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The edge daemon's built-in that writes files of a run's tree into a fresh
/// directory on its host (AEGIS ADR-157 D4, zaru ITEM-729 v14): the
/// orchestrator reads them from the run's verified tree and sends them
/// inside the sealed command, so the host holds no source credential.
pub const HOST_CHECKOUT_TOOL: &str = "host.checkout";

/// The most bytes one `host.checkout` message carries, counted as they are
/// sent (`CheckoutFile::sent_bytes`): under the edge stream's 4 MiB message
/// limit with room for its envelope and seal. A larger checkout goes in
/// parts ([`Checkout::in_parts`]).
pub const CHECKOUT_MAX_BYTES: usize = 3 * 1024 * 1024 + 512 * 1024;

/// The most bytes of file content one checkout carries, over all its parts:
/// the orchestrator holds them in memory while it sends them.
pub const CHECKOUT_TREE_MAX_BYTES: usize = 64 * 1024 * 1024;

/// What a file's mode, digest and field names add to its message.
const CHECKOUT_FILE_OVERHEAD: usize = 512;

/// One file of a `host.checkout`: its path in the tree, its git mode, the
/// SHA-256 of its bytes, and the bytes as base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutFile {
    pub path: String,
    pub mode: String,
    pub sha256: String,
    pub content_base64: String,
}

impl CheckoutFile {
    /// The room this file takes in the message that carries it.
    fn sent_bytes(&self) -> usize {
        self.content_base64.len() + self.path.len() + CHECKOUT_FILE_OVERHEAD
    }
}

/// Which part of a checkout too large for one message this is (AEGIS ADR-157
/// D4, zaru ITEM-818). The daemon gathers the parts of one `id` beside
/// `dest`, and makes `dest` of them at the last when they are the whole set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckoutPart {
    pub id: uuid::Uuid,
    pub first: bool,
    pub last: bool,
    /// The digest of every part's files together.
    pub set_sha256: String,
}

/// A `host.checkout`'s arguments, as the orchestrator builds them from the
/// run's tree: where to write, the user to own it, the files, the digest of
/// the set and the tree they came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Checkout {
    pub dest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub files: Vec<CheckoutFile>,
    pub files_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tree: Option<Value>,
    /// None when this message is the whole checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<CheckoutPart>,
}

/// The digest of a checkout's file set: the SHA-256 of one line
/// `<mode> <sha256> <path>` per file, in path order.
pub fn checkout_digest<'a>(files: impl IntoIterator<Item = (&'a str, &'a str, &'a str)>) -> String {
    let mut files: Vec<(&str, &str, &str)> = files.into_iter().collect();
    files.sort();
    let lines: String = files
        .iter()
        .map(|(path, mode, sha256)| format!("{mode} {sha256} {path}\n"))
        .collect();
    sha256_hex(lines.as_bytes())
}

/// `files` as the messages that carry them, in order, each of whole files
/// and of at most `most` bytes as they are sent. Refused when one file alone
/// is larger than a message.
pub fn files_in_messages(
    files: Vec<CheckoutFile>,
    most: usize,
) -> Result<Vec<Vec<CheckoutFile>>, String> {
    let mut groups: Vec<Vec<CheckoutFile>> = vec![Vec::new()];
    let mut carried = 0;
    for file in files {
        let bytes = file.sent_bytes();
        if bytes > most {
            return Err(format!(
                "'{}' takes {bytes} bytes to send, and one message to an edge carries at most {most}: it cannot be sent",
                file.path
            ));
        }
        if carried + bytes > most {
            groups.push(Vec::new());
            carried = 0;
        }
        carried += bytes;
        if let Some(group) = groups.last_mut() {
            group.push(file);
        }
    }
    Ok(groups)
}

/// Every file of `files` decoded and checked before anything is written: a
/// path inside the tree, mode `100644` or `100755`, and bytes that hash to
/// its SHA-256. Answers each file's path, its file mode and its bytes.
pub fn verified_files(files: &[CheckoutFile]) -> Result<Vec<(String, u32, Vec<u8>)>, String> {
    use base64::Engine as _;
    let mut verified = Vec::with_capacity(files.len());
    for file in files {
        if !inside_tree(&file.path) {
            return Err(format!("'{}' is not a path inside the tree", file.path));
        }
        if file.mode != "100644" && file.mode != "100755" {
            return Err(format!(
                "'{}' has mode {}, not 100644 or 100755",
                file.path, file.mode
            ));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&file.content_base64)
            .map_err(|e| format!("'{}' is not base64: {e}", file.path))?;
        let actual = sha256_hex(&bytes);
        if actual != file.sha256 {
            return Err(format!(
                "'{}' does not hash to its SHA-256: it was sent as {}, its bytes hash to {actual}; nothing was written",
                file.path, file.sha256
            ));
        }
        verified.push((file.path.clone(), file_mode_of(&file.mode), bytes));
    }
    Ok(verified)
}

/// [`checkout_digest`] of `files`.
pub fn files_digest(files: &[CheckoutFile]) -> String {
    checkout_digest(
        files
            .iter()
            .map(|f| (f.path.as_str(), f.mode.as_str(), f.sha256.as_str())),
    )
}

/// The blobs of `tree` a checkout of `paths` sends: each file at a path
/// `paths` names, or under a directory it names, in path order; `.` names the
/// whole tree, its submodules' files included. Refused when a path leaves the
/// tree or names no file its start verified.
pub fn checkout_blobs<'a>(
    tree: &'a RunTree,
    paths: &[String],
) -> Result<Vec<&'a TreeBlob>, String> {
    if paths.is_empty() {
        return Err("a checkout names at least one path of the run's tree".to_string());
    }
    let mut chosen: Vec<&TreeBlob> = Vec::new();
    for path in paths {
        let path = path.trim_end_matches('/');
        let whole = path == ".";
        if !whole && !inside_tree(path) {
            return Err(format!(
                "'{path}' is not a path inside this run's tree {}",
                tree.path
            ));
        }
        let under = format!("{path}/");
        let named: Vec<&TreeBlob> = tree
            .blobs
            .iter()
            .filter(|blob| whole || blob.path == path || blob.path.starts_with(&under))
            .collect();
        if named.is_empty() {
            return Err(format!(
                "'{path}' names no file of this run's tree {} as its start verified it",
                tree.path
            ));
        }
        chosen.extend(named);
    }
    chosen.sort_by(|a, b| a.path.cmp(&b.path));
    chosen.dedup_by(|a, b| a.path == b.path);
    Ok(chosen)
}

impl Checkout {
    /// This checkout as the messages that carry it, in the order to send
    /// them: itself when it fits one, else parts of whole files. Refused when
    /// one file alone is larger than a message.
    pub fn in_parts(self) -> Result<Vec<Checkout>, String> {
        let Checkout {
            dest,
            owner,
            files,
            files_sha256,
            tree,
            part: _,
        } = self;
        let groups = files_in_messages(files, CHECKOUT_MAX_BYTES)?;
        let count = groups.len();
        let id = uuid::Uuid::new_v4();
        Ok(groups
            .into_iter()
            .enumerate()
            .map(|(i, files)| Checkout {
                dest: dest.clone(),
                owner: owner.clone(),
                files_sha256: files_digest(&files),
                files,
                tree: tree.clone(),
                part: (count > 1).then(|| CheckoutPart {
                    id,
                    first: i == 0,
                    last: i + 1 == count,
                    set_sha256: files_sha256.clone(),
                }),
            })
            .collect())
    }

    /// [`verified_files`] of a set whose digest is `files_sha256`; `dest` an
    /// absolute path with no `.` or `..`, and `owner` a plain user name.
    pub fn verified(&self) -> Result<Vec<(String, u32, Vec<u8>)>, String> {
        let dest_ok = self.dest.starts_with('/')
            && self.dest[1..]
                .split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..");
        if !dest_ok {
            return Err(format!(
                "dest '{}' must be an absolute path with no '.' or '..'",
                self.dest
            ));
        }
        if let Some(owner) = &self.owner {
            let owner_ok = !owner.is_empty()
                && owner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
            if !owner_ok {
                return Err(format!("owner {owner:?} is not a user name"));
            }
        }
        if self.files.is_empty() {
            return Err("a checkout carries at least one file".to_string());
        }
        let files = verified_files(&self.files)?;
        let digest = files_digest(&self.files);
        if digest != self.files_sha256 {
            return Err(format!(
                "the files' digest is {digest}, not {}; nothing was written",
                self.files_sha256
            ));
        }
        Ok(files)
    }
}

/// Why a run's tree could not be prepared or mounted.
#[derive(Debug, thiserror::Error)]
pub enum RunTreeError {
    /// A refusal in its own sentence.
    #[error("{0}")]
    Refused(String),
    /// The tree's host did not answer, answered 5xx or is limiting calls:
    /// the same call can succeed later.
    #[error("{0}")]
    Unavailable(String),
    /// A failure of the node.
    #[error("{0}")]
    Failed(String),
}

/// A start whose tree was not copied for [`RunTreeError::Unavailable`], in
/// its sentence (AEGIS ADR-173, Update `retryable-2026-12-23`, X2).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct TreeHostUnavailable(pub String);

/// Where the files of a run's tree are read for an edge host that runs its
/// containers (AEGIS ADR-117, Update of 2026-12-23, item 5): the host is
/// given the files and never a right to read their source.
#[async_trait]
pub trait RunTreeFiles: Send + Sync {
    /// Every file of `run`'s tree, each checked against the blob its start
    /// verified, or why they cannot be sent, in a sentence.
    async fn verified_files_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<CheckoutFile>, String>;
}

/// Where a run's tree is materialized and mounted (C4): the interpreter's
/// tool invocation service, which reaches Carbon Forge through the SEAL
/// gateway as the run's person, with the binding the run's `contexts` chose.
#[async_trait]
pub trait RunTrees: Send + Sync {
    /// AEGIS ADR-149 C2: pin a tree a start names on a lane to that lane's
    /// composition, with the person's binding, before the run's token is
    /// minted: refused unless the lane is open and free of conflict
    /// (`lanes.get`), answered with the `composition_hash` of that same read.
    /// A tree named by a trunk revision is answered as it is.
    async fn pin_lane(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
        tree: RunTree,
    ) -> Result<RunTree, RunTreeError>;

    /// Materialize each of `requested` into a volume `tree` owned by the
    /// workflow execution `run`, every file verified against its SHA-256;
    /// answers the entries with their volume and blobs filled.
    async fn materialize_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
        requested: Vec<RunTree>,
    ) -> Result<Vec<RunTree>, RunTreeError>;

    /// [`RunTrees::materialize_for_run`] for a run the workload `workload`
    /// started, whose token Carbon Forge granted to the issuer (AEGIS
    /// ADR-147 Update `issuer-mint-2026-12-22`): no binding is chosen for
    /// it, and every Carbon Forge read, the lane's recheck after the tree
    /// included, carries that token.
    async fn materialize_for_issued_run(
        &self,
        tenant_id: &TenantId,
        workload: &str,
        run: uuid::Uuid,
        requested: Vec<RunTree>,
    ) -> Result<Vec<RunTree>, RunTreeError> {
        self.materialize_for_run(
            tenant_id,
            Some(workload),
            run,
            &ExecutionContexts::default(),
            requested,
        )
        .await
    }

    /// The files copied and all files of the tree being materialized for
    /// `run` on this node, while one is (zaru ITEM-2054).
    fn copied_files(&self, _run: uuid::Uuid) -> Option<(u64, u64)> {
        None
    }

    /// The mount of the workflow execution `run`'s tree at `mount_point`,
    /// registered for `execution` (an agent state or a step of the run) so
    /// its container reaches the volume as the run's; `None` when the run
    /// holds no tree.
    async fn mount_for_execution(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        execution: crate::domain::execution::ExecutionId,
        mount_point: &str,
        read_only: bool,
    ) -> Result<Option<VolumeMount>, RunTreeError>;

    /// The SHA-256 of each of `paths` the workflow execution `run`'s tree
    /// holds, by path, as its start verified it; a path the tree does not
    /// hold is left out. Refused when the run holds no tree.
    async fn file_digests(
        &self,
        _tenant_id: &TenantId,
        _run: uuid::Uuid,
        _paths: &[String],
    ) -> Result<std::collections::BTreeMap<String, String>, RunTreeError> {
        Err(RunTreeError::Refused(NO_TREE_SERVICE.to_string()))
    }

    /// Forget every registration [`RunTrees::mount_for_execution`] made for
    /// `execution`, once its container ended.
    fn release_execution(&self, execution: crate::domain::execution::ExecutionId);
}

// ============================================================================
// The diff of a run's tree (C3's tree_diff)
// ============================================================================

/// The most lines either side of one file is compared line by line; a
/// longer file is shown as replaced whole.
const DIFF_COMPARED_CELLS: usize = 4_000_000;

/// Lines of context around a change.
const DIFF_CONTEXT: usize = 3;

/// One file's change: its path, its bytes before (`None`: added) and after
/// (`None`: removed).
pub struct FileChange<'a> {
    pub path: &'a str,
    pub before: Option<&'a [u8]>,
    pub after: Option<&'a [u8]>,
}

/// The unified diff of `change`, as `git diff` shows a text file; a file
/// that is not UTF-8 text is named as a binary change.
pub fn unified_diff(change: &FileChange<'_>) -> String {
    let path = change.path;
    let from = if change.before.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".to_string()
    };
    let to = if change.after.is_some() {
        format!("b/{path}")
    } else {
        "/dev/null".to_string()
    };
    let text = |bytes: Option<&[u8]>| match bytes {
        None => Some(String::new()),
        Some(bytes) => std::str::from_utf8(bytes).ok().map(str::to_string),
    };
    let (Some(before), Some(after)) = (text(change.before), text(change.after)) else {
        return format!("Binary files {from} and {to} differ\n");
    };
    let old: Vec<&str> = before.split_inclusive('\n').collect();
    let new: Vec<&str> = after.split_inclusive('\n').collect();
    let mut out = format!("--- {from}\n+++ {to}\n");
    for hunk in hunks(&edits(&old, &new)) {
        out.push_str(&hunk);
    }
    out
}

/// The lines `git diff` writes before a file's change when its mode changed
/// too, or when the file is new and executable; empty otherwise. `before` is
/// `None` for a file added, `after` for one removed.
pub fn mode_diff(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    match (before, after) {
        (Some(before), Some(after)) if before != after => {
            format!("diff --git a/{path} b/{path}\nold mode {before}\nnew mode {after}\n")
        }
        (None, Some(after)) if after == "100755" => {
            format!("diff --git a/{path} b/{path}\nnew file mode {after}\n")
        }
        _ => String::new(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Edit<'a> {
    Same(&'a str),
    Removed(&'a str),
    Added(&'a str),
}

/// The edits turning `old` into `new`: their common head and tail kept,
/// the middle by a longest common subsequence when it is small enough, else
/// replaced whole.
fn edits<'a>(old: &[&'a str], new: &[&'a str]) -> Vec<Edit<'a>> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[head..old.len() - tail], &new[head..new.len() - tail]);
    let mut out: Vec<Edit<'a>> = old[..head].iter().map(|l| Edit::Same(l)).collect();
    if a.len().saturating_mul(b.len()) > DIFF_COMPARED_CELLS {
        out.extend(a.iter().map(|l| Edit::Removed(l)));
        out.extend(b.iter().map(|l| Edit::Added(l)));
    } else {
        // lcs[i][j]: the longest common subsequence of a[i..] and b[j..].
        let width = b.len() + 1;
        let mut lcs = vec![0u32; (a.len() + 1) * width];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                lcs[i * width + j] = if a[i] == b[j] {
                    lcs[(i + 1) * width + j + 1] + 1
                } else {
                    lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            if a[i] == b[j] {
                out.push(Edit::Same(a[i]));
                i += 1;
                j += 1;
            } else if lcs[(i + 1) * width + j] >= lcs[i * width + j + 1] {
                out.push(Edit::Removed(a[i]));
                i += 1;
            } else {
                out.push(Edit::Added(b[j]));
                j += 1;
            }
        }
        out.extend(a[i..].iter().map(|l| Edit::Removed(l)));
        out.extend(b[j..].iter().map(|l| Edit::Added(l)));
    }
    out.extend(old[old.len() - tail..].iter().map(|l| Edit::Same(l)));
    out
}

/// The hunks of `edits`, each with its `@@` header and its context.
fn hunks(edits: &[Edit<'_>]) -> Vec<String> {
    let changed: Vec<usize> = edits
        .iter()
        .enumerate()
        .filter(|(_, e)| !matches!(e, Edit::Same(_)))
        .map(|(i, _)| i)
        .collect();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for index in changed {
        let start = index.saturating_sub(DIFF_CONTEXT);
        let end = (index + DIFF_CONTEXT + 1).min(edits.len());
        match ranges.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => ranges.push((start, end)),
        }
    }
    // The line number each edit starts at, before and after.
    let mut old_line = Vec::with_capacity(edits.len());
    let mut new_line = Vec::with_capacity(edits.len());
    let (mut o, mut n) = (1usize, 1usize);
    for edit in edits {
        old_line.push(o);
        new_line.push(n);
        match edit {
            Edit::Same(_) => {
                o += 1;
                n += 1;
            }
            Edit::Removed(_) => o += 1,
            Edit::Added(_) => n += 1,
        }
    }
    ranges
        .into_iter()
        .map(|(start, end)| {
            let slice = &edits[start..end];
            let old_count = slice
                .iter()
                .filter(|e| !matches!(e, Edit::Added(_)))
                .count();
            let new_count = slice
                .iter()
                .filter(|e| !matches!(e, Edit::Removed(_)))
                .count();
            let at = |line: usize, count: usize| if count == 0 { line - 1 } else { line };
            let mut hunk = format!(
                "@@ -{},{} +{},{} @@\n",
                at(old_line[start], old_count),
                old_count,
                at(new_line[start], new_count),
                new_count
            );
            for edit in slice {
                let (mark, line) = match edit {
                    Edit::Same(line) => (' ', *line),
                    Edit::Removed(line) => ('-', *line),
                    Edit::Added(line) => ('+', *line),
                };
                hunk.push(mark);
                hunk.push_str(line);
                if !line.ends_with('\n') {
                    hunk.push_str("\n\\ No newline at end of file\n");
                }
            }
            hunk
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    mod tree_server {
        use super::super::RunTreeServer;
        use crate::domain::node_config::RemoteServer;

        fn forge(name: &str) -> RemoteServer {
            RemoteServer::grounded_with(name, "cortex.ground")
        }

        #[test]
        fn the_configured_server_is_the_entry_it_names_by_name_or_former_name() {
            let servers = [
                RemoteServer::named("github"),
                forge("my-forge").formerly(["old-forge"]),
                forge("other-forge"),
            ];
            for named in ["my-forge", "old-forge"] {
                assert_eq!(
                    RunTreeServer::resolve(Some(named), &servers),
                    Ok(RunTreeServer::Server("my-forge".to_string())),
                    "{named}"
                );
            }
        }

        #[test]
        fn a_configured_server_naming_no_entry_is_refused_naming_the_setting() {
            let refused = RunTreeServer::resolve(Some("elsewhere"), &[forge("my-forge")])
                .expect_err("a name no entry has is refused");
            assert!(
                refused.contains("spec.trees.server") && refused.contains("elsewhere"),
                "{refused}"
            );
        }

        #[test]
        fn unset_the_one_server_grounded_with_cortex_ground_is_the_tree_server() {
            let servers = [
                RemoteServer::grounded_with("github", "get_me"),
                forge("my-forge"),
            ];
            assert_eq!(
                RunTreeServer::resolve(None, &servers),
                Ok(RunTreeServer::Server("my-forge".to_string()))
            );
        }

        #[test]
        fn unset_with_none_or_several_candidates_no_server_is_chosen_and_the_node_starts() {
            let none = RunTreeServer::resolve(None, &[RemoteServer::named("github")]).unwrap();
            let RunTreeServer::Unresolved(sentence) = &none else {
                panic!("a server was chosen from none: {none:?}");
            };
            assert!(sentence.contains("spec.trees.server"), "{sentence}");

            let several =
                RunTreeServer::resolve(None, &[forge("a-forge"), forge("b-forge")]).unwrap();
            let RunTreeServer::Unresolved(sentence) = &several else {
                panic!("a server was chosen from several: {several:?}");
            };
            assert!(
                sentence.contains("spec.trees.server")
                    && sentence.contains("a-forge")
                    && sentence.contains("b-forge"),
                "{sentence}"
            );
            assert_eq!(RunTreeServer::default().name(), None);
        }
    }

    #[test]
    fn a_start_names_one_tree_by_workspace_path_and_revision() {
        let trees =
            parse_requested_trees(&json!([{ "workspace": "w", "path": "code/x", "revision": 7 }]))
                .unwrap();
        assert_eq!(trees.len(), 1);
        assert_eq!(trees[0].revision, Some(7));
        assert!(parse_requested_trees(&json!([])).unwrap().is_empty());
        for refused in [
            json!({ "workspace": "w", "path": "p", "revision": 1 }),
            json!([{ "workspace": "w", "path": "p" }]),
            json!([{ "workspace": "w", "path": "p", "revision": 1, "volume_id": "v" }]),
            json!([{ "workspace": "", "path": "p", "revision": 1 }]),
            json!([{ "workspace": "w", "path": "p", "revision": 1, "lane": "feature/x" }]),
            json!([{ "workspace": "w", "path": "p", "lane": "" }]),
            json!([{ "workspace": "w", "path": "p", "lane": "feature/x", "composition_hash": "h" }]),
            json!([
                { "workspace": "w", "path": "p", "revision": 1 },
                { "workspace": "w", "path": "q", "revision": 1 }
            ]),
        ] {
            let refusal = parse_requested_trees(&refused).unwrap_err();
            assert!(refusal.contains(TREES_SHAPE), "{refused}: {refusal}");
        }
    }

    /// AEGIS ADR-149 C2: a start may name a lane in place of a revision;
    /// the run acts on that lane, and a run naming none on its own.
    #[test]
    fn a_start_names_one_tree_by_workspace_path_and_lane() {
        let trees = parse_requested_trees(
            &json!([{ "workspace": "w", "path": "code/x", "lane": "feature/x" }]),
        )
        .unwrap();
        assert_eq!(trees[0].revision, None);
        assert_eq!(trees[0].lane.as_deref(), Some("feature/x"));
        assert_eq!(trees[0].composition_hash, None);
        let run = uuid::Uuid::new_v4();
        assert_eq!(trees[0].lane_of_run(run), "feature/x");
        let trunk =
            parse_requested_trees(&json!([{ "workspace": "w", "path": "p", "revision": 1 }]))
                .unwrap();
        assert_eq!(trunk[0].lane_of_run(run), tree_lane(run));
    }

    /// Carbon SCM R12.11a: a start may name a release in place of a revision
    /// or a lane, by its number, and the run's record and its templates name
    /// it.
    #[test]
    fn a_start_names_one_tree_by_workspace_path_and_release() {
        let trees =
            parse_requested_trees(&json!([{ "workspace": "w", "path": "code/x", "release": 3 }]))
                .unwrap();
        let recorded = serde_json::to_value(&trees[0]).unwrap();
        assert_eq!(recorded["release"], json!(3));
        assert_eq!(recorded.get("revision"), None);
        assert_eq!(recorded.get("lane"), None);
        let run = uuid::Uuid::new_v4();
        let read = trees[0].on_blackboard(run);
        assert_eq!(read["release"], json!(3));
        assert_eq!(read["lane"], json!(tree_lane(run)));
        for refused in [
            json!([{ "workspace": "w", "path": "p", "release": 3, "revision": 1 }]),
            json!([{ "workspace": "w", "path": "p", "release": 3, "lane": "feature/x" }]),
            json!([{ "workspace": "w", "path": "p", "release": 0 }]),
            json!([{ "workspace": "w", "path": "p", "release": "3" }]),
            json!([{ "workspace": "w", "path": "p", "release": 3, "manifest_sha256": "m" }]),
        ] {
            let refusal = parse_requested_trees(&refused).unwrap_err();
            assert!(refusal.contains(TREES_SHAPE), "{refused}: {refusal}");
            assert!(refusal.contains("release"), "{refused}: {refusal}");
        }
    }

    /// An image.build of a run on a release names that release, and no
    /// revision passes for it.
    #[test]
    fn a_release_runs_build_names_its_release() {
        let tree = parse_requested_trees(
            &json!([{ "workspace": "w", "path": "repos/app", "release": 3 }]),
        )
        .unwrap()
        .remove(0);
        let source = |revision: &str| crate::domain::workflow::ImageBuildSource {
            tree: "repos/app".to_string(),
            revision: revision.to_string(),
        };
        assert_eq!(build_source_refusal(&tree, &source("3")), None);
        for other in ["4", "8390", ""] {
            let refused = build_source_refusal(&tree, &source(other)).expect(other);
            assert!(refused.contains("release"), "{refused}");
        }
    }

    /// AEGIS ADR-147 Update `execution-token-2026-10-17` X1: the run's
    /// Carbon Forge reach is the constant table's union over the Action
    /// states its workflow names, and nothing else.
    #[test]
    fn execution_token_reach_is_the_table_union_for_carbon_forge_and_carbon_deploy() {
        use crate::domain::execution_token::{action_tools, declared_reach};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        use std::collections::BTreeSet;
        let forge = WorkflowParser::parse_yaml(include_str!(
            "../../../../cli/templates/workflows/carbon-forge.yaml"
        ))
        .unwrap();
        let deploy = WorkflowParser::parse_yaml(include_str!(
            "../../../../cli/templates/workflows/carbon-deploy.yaml"
        ))
        .unwrap();
        let forge_tools: BTreeSet<&str> = [
            "cortex.ground",
            "trees.materialize",
            "blobs.get",
            "lanes.create",
            "trees.put",
            "blobs.put",
            "blobs.upload_begin",
            "blobs.upload_part",
            "blobs.upload_complete",
            "lanes.get",
            "lanes.land",
            "snapshots.cut",
            "symbols.drift",
        ]
        .into();
        assert_eq!(
            declared_reach(&forge, Some("carbon-forge"))
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<&str>>(),
            forge_tools,
            "carbon-forge 1.2.0's declared reach is not the table's union over its Action states"
        );
        let deploy_tools: BTreeSet<&str> = [
            "cortex.ground",
            "archives.render",
            "archives.push",
            "archives.deploy_status",
            "cuts.list",
            "trees.get",
        ]
        .into();
        assert_eq!(
            declared_reach(&deploy, Some("carbon-forge"))
                .iter()
                .map(String::as_str)
                .collect::<BTreeSet<&str>>(),
            deploy_tools,
            "carbon-deploy 1.1.0's declared reach is not the table's union over its Action states"
        );
        // Deny by default: an action with no row reaches no Carbon Forge tool.
        for action in [
            ActionName::UpdateBlackboard,
            ActionName::RepositoryDiff,
            ActionName::RepositoryCommit,
            ActionName::RepositoryLand,
            ActionName::ImageGenerate,
        ] {
            assert!(
                action_tools(action).is_empty(),
                "{action:?} reaches Carbon Forge"
            );
        }
    }

    /// ADR-167 D12: carbon-tree-check gives its verdict with a `tool_call`
    /// on `carbon-forge.lanes.approve`, so the run's execution token is
    /// minted with `lanes.approve` in its reach (X1), read from the
    /// manifest's `tool_call` states naming the node's tree server.
    #[test]
    fn a_tool_call_on_the_tree_server_puts_its_tool_in_the_reach() {
        use crate::domain::execution_token::{declared_reach, tool_call_tools};
        use crate::infrastructure::workflow_parser::WorkflowParser;
        use std::collections::BTreeSet;
        let check = WorkflowParser::parse_yaml(include_str!(
            "../../../../cli/templates/workflows/carbon-tree-check.yaml"
        ))
        .unwrap();
        let reach = declared_reach(&check, Some("carbon-forge"));
        let reach: BTreeSet<&str> = reach.iter().map(String::as_str).collect();
        assert_eq!(
            reach,
            BTreeSet::from([
                "cortex.ground",
                "trees.materialize",
                "blobs.get",
                "lanes.approve"
            ]),
            "carbon-tree-check's token cannot reach the lanes.approve its verdict calls"
        );
        // Another server's tool is not Carbon Forge's: its call goes with
        // the run's binding for that server, never the execution token.
        assert!(
            tool_call_tools(&check, Some("other-forge")).is_empty(),
            "a tool_call on another server widened the run's Carbon Forge reach"
        );
        assert!(
            tool_call_tools(&check, None).is_empty(),
            "a node with no tree server gave a tool_call a Carbon Forge reach"
        );
    }

    /// X1: the reach is read from the manifest as written; a `tool` that is
    /// rendered at run time names nothing the mint can know.
    #[test]
    fn a_templated_tool_call_reaches_nothing() {
        use crate::domain::execution_token::tool_call_tools;
        use crate::infrastructure::workflow_parser::WorkflowParser;
        let workflow = WorkflowParser::parse_yaml(
            r#"apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: templated-tool-call
spec:
  initial_state: CALL
  states:
    CALL:
      kind: Action
      action: tool_call
      args:
        tool: "carbon-forge.{{input.tool}}"
      transitions:
        - condition: on_success
          target: LAND
    LAND:
      kind: Action
      action: tool_call
      args:
        tool: "carbon-forge.lanes.land"
      transitions: []
"#,
        )
        .unwrap();
        assert_eq!(
            tool_call_tools(&workflow, Some("carbon-forge")),
            ["lanes.land".to_string()].into(),
        );
    }

    #[test]
    fn the_diff_of_a_changed_line_shows_it_with_its_context() {
        let diff = unified_diff(&FileChange {
            path: "README.md",
            before: Some(b"a\nb\nc\n"),
            after: Some(b"a\nB\nc\nd\n"),
        });
        assert_eq!(
            diff,
            "--- a/README.md\n+++ b/README.md\n@@ -1,3 +1,4 @@\n a\n-b\n+B\n c\n+d\n"
        );
    }

    #[test]
    fn an_added_and_a_removed_file_are_diffed_against_nothing() {
        let added = unified_diff(&FileChange {
            path: "new.txt",
            before: None,
            after: Some(b"x\n"),
        });
        assert_eq!(added, "--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,1 @@\n+x\n");
        let removed = unified_diff(&FileChange {
            path: "old.txt",
            before: Some(b"x\n"),
            after: None,
        });
        assert_eq!(
            removed,
            "--- a/old.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"
        );
        let binary = unified_diff(&FileChange {
            path: "b.bin",
            before: Some(&[0xff, 0xfe]),
            after: Some(&[0xff]),
        });
        assert_eq!(binary, "Binary files a/b.bin and b/b.bin differ\n");
    }

    mod image_build_source {
        use super::super::{
            build_source_refusal, sha256_hex, verified_tree_files, RunTree, TreeBlob,
        };
        use crate::domain::workflow::ImageBuildSource;
        use std::collections::BTreeMap;

        fn run_tree(revision: Option<i64>, lane: Option<&str>) -> RunTree {
            RunTree {
                workspace: "ws".to_string(),
                path: "repos/app".to_string(),
                revision,
                lane: lane.map(str::to_string),
                release: None,
                manifest_sha256: None,
                composition_hash: lane.map(|_| "c".repeat(64)),
                recorded: None,
                volume_id: Some(uuid::Uuid::nil().to_string()),
                blobs: vec![TreeBlob {
                    path: "docker/Dockerfile".to_string(),
                    sha256: sha256_hex(b"FROM scratch\n"),
                    mode: "100755".to_string(),
                }],
            }
        }

        fn source(tree: &str, revision: &str) -> ImageBuildSource {
            ImageBuildSource {
                tree: tree.to_string(),
                revision: revision.to_string(),
            }
        }

        #[test]
        fn a_trunk_runs_build_reads_its_own_tree_at_its_own_revision() {
            let run = run_tree(Some(8390), None);
            assert_eq!(
                build_source_refusal(&run, &source("repos/app", "8390")),
                None
            );
            let other = build_source_refusal(&run, &source("repos/other", "8390"))
                .expect("another tree is refused");
            assert!(other.contains("not this run's tree"), "{other}");
            let older = build_source_refusal(&run, &source("repos/app", "8389"))
                .expect("another revision is refused");
            assert!(older.contains("8389") && older.contains("8390"), "{older}");
        }

        #[test]
        fn a_lane_runs_build_reads_the_lanes_composition_over_the_trunk_revision_it_names() {
            let run = run_tree(None, Some("app/w/fix"));
            assert_eq!(
                build_source_refusal(&run, &source("repos/app", "8390")),
                None
            );
            assert!(build_source_refusal(&run, &source("repos/other", "8390")).is_some());
        }

        #[test]
        fn a_builds_files_are_the_blobs_its_runs_start_verified() {
            let run = run_tree(Some(1), None);
            let files = BTreeMap::from([
                ("docker/Dockerfile".to_string(), b"FROM scratch\n".to_vec()),
                ("out/written-later".to_string(), b"x".to_vec()),
            ]);
            let verified = verified_tree_files(&run, files).expect("verified");
            assert_eq!(
                verified.keys().cloned().collect::<Vec<String>>(),
                vec!["docker/Dockerfile".to_string()]
            );
            // ITEM-1418: each file keeps the mode the run's record holds
            // (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`, L4).
            assert_eq!(verified["docker/Dockerfile"].mode, 0o755);
            assert_eq!(verified["docker/Dockerfile"].bytes, b"FROM scratch\n");

            let changed = BTreeMap::from([("docker/Dockerfile".to_string(), b"x".to_vec())]);
            let refused =
                verified_tree_files(&run, changed).expect_err("a changed file is refused");
            assert!(refused.contains("docker/Dockerfile"), "{refused}");

            let missing =
                verified_tree_files(&run, BTreeMap::new()).expect_err("a missing file is refused");
            assert!(missing.contains("docker/Dockerfile"), "{missing}");

            let unverified = RunTree {
                blobs: Vec::new(),
                ..run_tree(Some(1), None)
            };
            assert!(verified_tree_files(&unverified, BTreeMap::new()).is_err());
        }

        /// ITEM-1418: a run recorded before modes were kept reads each file
        /// as 0644 (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`).
        #[test]
        fn a_recorded_blob_without_a_mode_is_a_regular_file() {
            let recorded = serde_json::json!({ "path": "a", "sha256": "b" });
            let blob: TreeBlob = serde_json::from_value(recorded).unwrap();
            assert_eq!((blob.mode.as_str(), blob.file_mode()), ("100644", 0o644));
            let executable = TreeBlob {
                mode: "100755".to_string(),
                ..blob
            };
            assert_eq!(executable.file_mode(), 0o755);
        }
    }

    /// AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`, H2: a
    /// deploy reads the HostState file its run's start verified, and no
    /// other: a path outside the tree or one the record does not name is
    /// refused, and so is a file whose bytes changed since.
    #[test]
    fn a_tree_file_is_the_blob_its_runs_start_verified() {
        let yaml = b"kind: HostState\n";
        let tree = RunTree {
            workspace: "w".to_string(),
            path: "repos/deploy".to_string(),
            revision: Some(7),
            lane: None,
            composition_hash: None,
            volume_id: Some("v".to_string()),
            recorded: None,
            release: None,
            manifest_sha256: None,
            blobs: vec![TreeBlob {
                path: "host-states/web-pod.yaml".to_string(),
                sha256: sha256_hex(yaml),
                mode: "100644".to_string(),
            }],
        };
        let blob = tree_file_blob(&tree, "host-states/web-pod.yaml").expect("a verified file");
        assert_eq!(blob.sha256, sha256_hex(yaml));
        assert_eq!(verify_tree_file(blob, yaml), Ok(()));

        let changed = verify_tree_file(blob, b"kind: Other\n").expect_err("changed bytes");
        assert!(
            changed.contains("host-states/web-pod.yaml") && changed.contains(&sha256_hex(yaml)),
            "{changed}"
        );
        for outside in [
            "",
            "/etc/passwd",
            "../x.yaml",
            "host-states/../x",
            "./host-states/web-pod.yaml",
        ] {
            let refused = tree_file_blob(&tree, outside).expect_err(outside);
            assert!(
                refused.contains("not a path inside"),
                "{outside}: {refused}"
            );
        }
        let unnamed = tree_file_blob(&tree, "host-states/db-pod.yaml").expect_err("unnamed");
        assert!(
            unnamed.contains("host-states/db-pod.yaml") && unnamed.contains("repos/deploy"),
            "{unnamed}"
        );
    }

    /// zaru ITEM-729 v14 (AEGIS ADR-157 D4): a checkout sends the files of
    /// the paths it names, each a blob the run's start verified, and the
    /// host refuses any file or set that does not hash to what was sent.
    #[test]
    fn a_checkout_sends_the_named_verified_files_and_refuses_any_other_bytes() {
        use base64::Engine as _;
        let blob = |path: &str, bytes: &[u8]| TreeBlob {
            path: path.to_string(),
            sha256: sha256_hex(bytes),
            mode: "100644".to_string(),
        };
        let tree = RunTree {
            workspace: "w".to_string(),
            path: "repos/deploy".to_string(),
            revision: Some(7),
            lane: None,
            composition_hash: None,
            volume_id: Some("v".to_string()),
            recorded: None,
            release: None,
            manifest_sha256: None,
            blobs: vec![
                blob("Makefile", b"all:\n"),
                blob("scripts/a.sh", b"a\n"),
                blob("scripts/b.sh", b"b\n"),
                blob("scriptsx/c.sh", b"c\n"),
            ],
        };
        let paths = |p: &[&str]| p.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let named: Vec<&str> = checkout_blobs(&tree, &paths(&["scripts/", "Makefile"]))
            .unwrap()
            .into_iter()
            .map(|b| b.path.as_str())
            .collect();
        assert_eq!(named, ["Makefile", "scripts/a.sh", "scripts/b.sh"]);
        assert!(checkout_blobs(&tree, &paths(&["docs"]))
            .unwrap_err()
            .contains("docs"));
        assert!(checkout_blobs(&tree, &paths(&["../x"])).is_err());
        let whole = checkout_blobs(&tree, &paths(&["."])).unwrap();
        assert_eq!(whole.len(), 4, "'.' names the whole tree");
        assert!(checkout_blobs(&tree, &paths(&[])).is_err());

        let file = |path: &str, mode: &str, bytes: &[u8]| CheckoutFile {
            path: path.to_string(),
            mode: mode.to_string(),
            sha256: sha256_hex(bytes),
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        };
        let digest = |files: &[CheckoutFile]| {
            checkout_digest(
                files
                    .iter()
                    .map(|f| (f.path.as_str(), f.mode.as_str(), f.sha256.as_str())),
            )
        };
        let files = vec![
            file("Makefile", "100644", b"all:\n"),
            file("bin/x", "100755", b"x\n"),
        ];
        let checkout = Checkout {
            dest: "/home/aegis/checkouts/cut-1".to_string(),
            owner: Some("aegis".to_string()),
            files_sha256: digest(&files),
            files: files.clone(),
            tree: None,
            part: None,
        };
        let written = checkout.verified().unwrap();
        assert_eq!(written[1], ("bin/x".to_string(), 0o755, b"x\n".to_vec()));
        assert_eq!(
            digest(&files),
            digest(&[files[1].clone(), files[0].clone()]),
            "the digest is of the set, in path order"
        );

        let mut changed = checkout.clone();
        changed.files[0].content_base64 = base64::engine::general_purpose::STANDARD.encode(b"rm\n");
        assert!(changed.verified().unwrap_err().contains("Makefile"));
        let mut moved = checkout.clone();
        moved.files_sha256 = "0".repeat(64);
        assert!(moved.verified().unwrap_err().contains("digest"));
        for dest in ["relative", "/a/../b", "/"] {
            let mut bad = checkout.clone();
            bad.dest = dest.to_string();
            assert!(bad.verified().is_err(), "{dest}");
        }
        let mut owner = checkout.clone();
        owner.owner = Some("aegis; rm".to_string());
        assert!(owner.verified().is_err());
        let mut mode = checkout;
        mode.files[0].mode = "120000".to_string();
        assert!(mode.verified().is_err());
    }

    /// AEGIS ADR-157 D4 (zaru ITEM-818): a tree larger than one message to
    /// an edge goes in parts, each within the stream's 4 MiB as it is sent,
    /// all of one checkout and each naming the whole set's digest. A tree
    /// that fits goes as it always did.
    #[test]
    fn a_checkout_larger_than_a_message_is_sent_in_parts() {
        use base64::Engine as _;
        let checkout = |sizes: &[usize]| {
            let files: Vec<CheckoutFile> = sizes
                .iter()
                .enumerate()
                .map(|(i, size)| {
                    let bytes = vec![b'a' + i as u8; *size];
                    CheckoutFile {
                        path: format!("src/{i}"),
                        mode: "100644".to_string(),
                        sha256: sha256_hex(&bytes),
                        content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                    }
                })
                .collect();
            Checkout {
                dest: "/srv/cut-1".to_string(),
                owner: None,
                files_sha256: files_digest(&files),
                files,
                tree: None,
                part: None,
            }
        };
        let small = checkout(&[10, 20]);
        assert_eq!(small.clone().in_parts().unwrap(), vec![small]);

        let mib = 1024 * 1024;
        let large = checkout(&[mib, mib, mib, mib, 10]);
        let parts = large.clone().in_parts().unwrap();
        assert!(parts.len() > 1);
        let mut files = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            let sent = serde_json::to_vec(part).unwrap().len();
            assert!(sent < 4 * mib - 64 * 1024, "part {i} is {sent} bytes");
            part.verified().unwrap();
            let of = part.part.as_ref().unwrap();
            assert_eq!(of.id, parts[0].part.as_ref().unwrap().id);
            assert_eq!((of.first, of.last), (i == 0, i + 1 == parts.len()));
            assert_eq!(of.set_sha256, large.files_sha256);
            files.extend(part.files.clone());
        }
        assert_eq!(files, large.files);

        let refused = checkout(&[10, 4 * mib]).in_parts().unwrap_err();
        assert!(refused.contains("src/1"), "{refused}");
    }
}
