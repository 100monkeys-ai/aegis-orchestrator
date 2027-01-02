// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # A carbon-forge run's Carbon Forge tree (AEGIS ADR-147)
//!
//! The interpreter's tool invocation service is the run's tree service: at
//! the start it materializes the named revision into a volume `tree` of the
//! run's own, every file verified against its SHA-256 (C4); it mounts that
//! volume for the run's agent states and steps at `/workspace`; and it
//! answers the run's `tree_diff`, `tree_write` and `tree_land` (C3, C5).
//! The write puts the run's tree on a lane of the run's own with
//! `trees.put` and `lane`; the landing lands that lane as one changeset
//! with `lanes.land` once the run's person approved the call
//! `aegis.tree.land` at the gate, as `aegis.git.land` is gated (AEGIS
//! ADR-141 F8). A conflict is answered in Carbon Forge's own sentence.
//!
//! Carbon Forge is reached only through the SEAL gateway's `InvokeTool`,
//! as the run's person, with the credential of the binding the run's
//! `contexts` chose for it (AEGIS ADR-132 H1 to H8), but for two requests
//! that are no tool calls.
//!
//! A run's start reads its tree's files from the signed links the listing
//! gives, where the node names their host (AEGIS ADR-147 Update
//! `tree-by-signed-links-2026-12-23`; [`super::tree_links`]). A file with no
//! link that serves is read with `blobs.get`.
//!
//! The other goes to Carbon Forge itself: a run
//! a workload started has no person, so its token is granted to the issuer
//! at Carbon Forge's token endpoint, the run's SEAL mint attestation the
//! grant's only credential (AEGIS ADR-147 Update `issuer-mint-2026-12-22`).
//! Every tool call the run then makes goes through the gateway carrying
//! that token.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering::Relaxed;

use base64::Engine as _;
use futures::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use super::gateway::{CallCredential, GatewayActing};
use super::storage::GatedLanding;
use super::tree_links::{LinkFailure, TreeLinks};
use super::ToolInvocationService;
use crate::application::git_repo_service::{RepositoryActionAnswer, RepositoryActionError};
use crate::application::nfs_gateway::VolumeRegistration;
use crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED;
use crate::domain::execution::{ExecutionContexts, ExecutionId, CONTEXTS_INPUT_KEY};
use crate::domain::execution_token::{
    issuer_grant_scope, ExecutionToken, ExecutionTokens, PipelineDispatch, RunWorkflow,
    CANDIDATE_REVISION_TOOL, EXECUTION_TOKEN_LIFETIME_SECONDS, ISSUER_GRANT_PATH, JWT_BEARER_GRANT,
    MINT_EXECUTION_TOOL, REVOKE_EXECUTION_TOOL,
};
use crate::domain::fsal::FsalAccessPolicy;
use crate::domain::run_tree::{
    blob_mismatch, checkout_blobs, file_mode_of, git_mode_of, lane_in_conflict, lane_moved,
    lane_not_open, mode_diff, parse_run_trees, recorded_lane_changed, release_not_written,
    release_read_refusal, sha256_hex, unified_diff, CheckoutFile, FileChange, LaneMark, RunTree,
    RunTreeError, RunTreeFiles, RunTrees, TreeBlob, ALERTS_NAME_A_WORKSPACE,
    CHECKOUT_TREE_MAX_BYTES, RUN_HOLDS_NO_TREE, RUN_NAMES_NO_TREE, TREES_INPUT_KEY,
};
use crate::domain::seal_session::{CallerAnswer, SealSessionError};
use crate::domain::secrets::SensitiveString;
use crate::domain::shared_kernel::VolumeId;
use crate::domain::storage::{
    volume_file_mode, FileType, OpenMode, StorageProvider, REGULAR_FILE_MODE,
};
use crate::domain::tenant::TenantId;
use crate::domain::volume::{AccessMode, StorageClass, Volume, VolumeBackend, VolumeMount};
use crate::infrastructure::tool_router::{ARCHIVE_PUSH_TOOL, TREE_LAND_TOOL};

/// How many of a tree's files are read with `blobs.get` at once. These calls
/// count against the run's token, so more would only wait for its limit. The
/// files read from their links are not among them ([`TreeLinks::at_once`]).
const TREE_READERS: usize = 8;

/// A link with no more than this many seconds left is not asked for.
const LINK_SECONDS_LEFT: i64 = 30;

/// The turn the reads of one copy take to wait for Carbon Forge's call
/// limit: while one waits, none starts. Without it each would spend the few
/// calls the others waited for, and none would finish.
type LimitedTurn = tokio::sync::Mutex<()>;

/// The shortest wait before a limited read is made again. The gateway makes
/// three requests of Carbon Forge for one call, each counted, and Carbon
/// Forge asks to wait only until one is free: a shorter wait would spend it
/// on the call's first request and be refused at its second, every time.
const LIMITED_READ_MIN_WAIT: std::time::Duration = std::time::Duration::from_secs(4);

/// The longest one read waits, in all, for Carbon Forge's call limit.
const LIMITED_READ_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

/// The most a blob read or a `blobs.put` carries: Carbon Forge's part.
const PART: usize = 4 * 1024 * 1024;

/// The entries `trees.materialize` is asked for per page.
const MATERIALIZE_PAGE: u64 = 1000;

/// How long a workload-started run's grant at Carbon Forge's token endpoint
/// may take (AEGIS ADR-147 Update `issuer-mint-2026-12-22`).
const ISSUER_GRANT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long after its first try a grant Carbon Forge limits is still sent
/// again. With the last try's [`ISSUER_GRANT_TIMEOUT`] it stays within half
/// the life of the assertion every try carries
/// (`MINT_ATTESTATION_LIFETIME_SECONDS`).
const ISSUER_GRANT_LIMITED_MAX: std::time::Duration = std::time::Duration::from_secs(120);

/// Why one try at a workload-started run's grant gave no token.
struct NotGranted {
    why: RunTreeError,
    /// How long Carbon Forge asked to wait before the same grant is sent
    /// again, when it limited this one and named a time.
    again_after: Option<std::time::Duration>,
}

impl From<RunTreeError> for NotGranted {
    fn from(why: RunTreeError) -> Self {
        Self {
            why,
            again_after: None,
        }
    }
}

/// The refusal of a workload-started run on a node holding no SEAL key to
/// attest it with: its attestation is its grant's only credential.
const NO_ISSUER_KEY: &str = "This node holds no SEAL key to attest a run a workload started, so Carbon Forge cannot grant the run its token.";

/// How long a run's tree volume is kept: a landing may wait days for its
/// person's approval.
const TREE_VOLUME_TTL_HOURS: i64 = 24 * 14;

/// The least a run's tree volume is sized, in MiB; a larger tree gets
/// twice its size.
const TREE_VOLUME_MIN_MB: u64 = 256;

/// The most a tree's diff carries.
const TREE_DIFF_MAX_BYTES: usize = 1024 * 1024;

/// The refusal of a diff larger than [`TREE_DIFF_MAX_BYTES`].
const TREE_DIFF_TOO_LARGE: &str = "the diff is larger than 1 MiB; narrow the change and ask again";

/// The refusal of a write with nothing changed.
const NOTHING_TO_WRITE: &str =
    "nothing to write: the run's tree is as the revision it started from left it";

/// The refusal of `aegis.tree.land` called by anything but a workflow's own
/// landing step.
const TREE_LAND_IS_THE_WORKFLOWS: &str =
    "aegis.tree.land is answered only for a workflow's own landing step";

/// The refusal of `aegis.archive.push` called by anything but a workflow's
/// own push step (AEGIS ADR-149 C2).
const ARCHIVE_PUSH_IS_THE_WORKFLOWS: &str =
    "aegis.archive.push is answered only for a workflow's own push step";

/// A run's cut is named `forge-<execution id>` when its state names none
/// (AEGIS ADR-149 C1): a cut name admits no slash (Carbon Forge
/// `snapshot.ts` CUT_NAME_PATTERN).
const CUT_NAME_DEFAULT_PREFIX: &str = "forge-";

/// The Carbon Forge tool answering a lane's drift report (Carbon Forge
/// ADR-0207; AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`).
const DRIFT_TOOL: &str = "symbols.drift";

/// The findings the landing's approval request carries, in the report's
/// order; the whole report rides the drift step's `diff`.
const DRIFT_FINDINGS_AT_GATE: usize = 10;

/// A drift report's finding classes, in the order its counts name them.
const DRIFT_CLASSES: [&str; 2] = ["seam_changed_without_record", "seam_changed_with_record"];

/// A drift report's counts: its findings of each class, then its pending
/// files (changed files the semantic index cannot answer yet).
fn drift_counts(report: &Value) -> serde_json::Map<String, Value> {
    let findings = report
        .get("findings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut counts = serde_json::Map::new();
    for class in DRIFT_CLASSES {
        let of_class = findings
            .iter()
            .filter(|f| f.get("class").and_then(Value::as_str) == Some(class))
            .count();
        counts.insert(class.to_string(), json!(of_class));
    }
    let pending = report
        .get("pending")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    counts.insert("pending".to_string(), json!(pending));
    counts
}

/// A drift report's counts as one line, the drift step's `branch`:
/// `seam_changed_without_record=<n> seam_changed_with_record=<n> pending=<n>`.
fn drift_counts_line(report: &Value) -> String {
    let counts = drift_counts(report);
    DRIFT_CLASSES
        .into_iter()
        .chain(["pending"])
        .map(|key| {
            let count = counts
                .get(key)
                .map_or_else(|| "0".to_string(), Value::to_string);
            format!("{key}={count}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The drift step's answer: the report's hash as `commit_sha`, its counts
/// by class as `branch` and the whole report as `diff`; `git_ref` stays the
/// tree's path.
fn drift_step_answer(report: &Value, answer: RepositoryActionAnswer) -> RepositoryActionAnswer {
    RepositoryActionAnswer {
        commit_sha: report
            .get("report_sha256")
            .and_then(Value::as_str)
            .map(str::to_string),
        branch: drift_counts_line(report),
        diff: Some(report.to_string()),
        ..answer
    }
}

/// The landing's approval argument `drift`: the report's hash, its counts
/// by class and its first [`DRIFT_FINDINGS_AT_GATE`] findings, what the
/// person reads at the gate before the lane replays onto the trunk.
fn drift_at_gate(report: &Value) -> Value {
    let findings: Vec<Value> = report
        .get("findings")
        .and_then(Value::as_array)
        .map(|findings| {
            findings
                .iter()
                .take(DRIFT_FINDINGS_AT_GATE)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    json!({
        "report_sha256": report.get("report_sha256").cloned().unwrap_or(Value::Null),
        "counts": drift_counts(report),
        "findings": findings,
    })
}

/// How many of a lane's patches, and of its files, the landing's card names;
/// the rest are counted.
const LANE_ROWS_AT_GATE: usize = 50;

/// How many of the workspace's newest cuts are asked for the one the archive
/// holds last. A cut covers the workspace, so the newest may be of no use to
/// this tree's archive.
const CUTS_READ_AT_GATE: usize = 10;

/// What must still stand when an approved archive push is sent. What the
/// remote has may move by itself and is not held.
const PUSH_HELD: [&str; 4] = ["cut", "commit", "remote", "sends"];

/// Who made a lane or a cut, by the user id Carbon Forge answers: the
/// person of the run, or another by that id, for it answers no name.
fn maker(id: Option<&Value>, person: Option<&str>) -> String {
    match id.and_then(Value::as_str) {
        Some(id) if Some(id) == person => "you".to_string(),
        Some(id) => format!("Carbon Forge user {id}"),
        None => "Carbon Forge does not say".to_string(),
    }
}

/// A list as a card shows it: at most [`LANE_ROWS_AT_GATE`] of `rows`, and
/// how many more there are.
fn rows_at_gate(rows: &[String], between: &str) -> String {
    let mut text = rows
        .iter()
        .take(LANE_ROWS_AT_GATE)
        .cloned()
        .collect::<Vec<_>>()
        .join(between);
    if rows.len() > LANE_ROWS_AT_GATE {
        let more = rows.len() - LANE_ROWS_AT_GATE;
        text.push_str(&format!("{between}and {more} more"));
    }
    text
}

/// The live patches of a lane as `lanes.get` answers it: each its number,
/// what it changes and its intent; and the files they change in code trees,
/// counted, each named once.
fn lane_changes(lane: &Value) -> (String, String) {
    let listed = |value: &Value, key: &str| -> Vec<Value> {
        value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut patches = Vec::new();
    let mut files = std::collections::BTreeSet::new();
    for patch in listed(lane, "patches") {
        if patch.get("status").and_then(Value::as_str) != Some("live") {
            continue;
        }
        patches.push(format!(
            "{}. {}: {}",
            patch.get("sequence").cloned().unwrap_or_default(),
            text(&patch, "path"),
            text(&patch, "intent")
        ));
        let Some(delta) = patch.get("delta") else {
            continue;
        };
        for change in listed(delta, "patches") {
            files.insert(text(&change, "entry_path"));
        }
        for change in listed(delta, "upserts") {
            files.insert(text(&change, "path"));
        }
        for path in listed(delta, "removals") {
            let path = path
                .as_str()
                .map_or_else(|| text(&path, "path"), str::to_string);
            files.insert(format!("{path} (removed)"));
        }
    }
    let files: Vec<String> = files.into_iter().collect();
    (
        rows_at_gate(&patches, "\n"),
        format!("{}: {}", files.len(), rows_at_gate(&files, ", ")),
    )
}

/// How often the deploy wait reads `archives.deploy_status` (AEGIS ADR-149
/// C2): each read is one GitHub API call made by Carbon Forge.
const DEPLOY_POLL: std::time::Duration = std::time::Duration::from_secs(15);

/// How long the deploy wait waits for every run to conclude when its
/// `message` names no `timeout_seconds`.
const DEPLOY_WAIT_TIMEOUT_SECONDS: u64 = 1800;

/// How long the deploy wait waits for a first run to appear when its
/// `message` names no `no_run_grace_seconds`; a remote with none by then,
/// and no workflow missing, has no pipeline for the tag, and the wait
/// answers `no_run`.
const DEPLOY_NO_RUN_GRACE_SECONDS: u64 = 300;

/// The refusal of a deploy wait's JSON `message` that does not parse, or
/// parses without its `cut` (AEGIS ADR-149 Update
/// `deploy-wait-arguments-2026-10-17`).
const DEPLOY_WAIT_ARGUMENTS: &str = "archive_deploy_wait takes a cut name, or a JSON object {\"cut\": ..., \"timeout_seconds\": ..., \"no_run_grace_seconds\": ...}; nothing was waited for";

/// The refusal of an alert step whose arguments do not read (Carbon Forge
/// ADR-0228 D5); nothing is sent to Carbon Forge.
const ALERT_ARGUMENTS: &str = "alert_raise takes source, severity, subject and dedupe_key, and optionally link and details (a JSON object); alert_resolve takes source and dedupe_key; alert_heartbeat takes source; nothing was sent";

/// The arguments of an `alert_raise`, `alert_resolve` or `alert_heartbeat`
/// step (Carbon Forge ADR-0228 D5), as Carbon Forge's `alerts.raise`,
/// `alerts.resolve` and `alerts.heartbeat` take them, or `None` for a
/// `message` that does not read.
///
/// The state's arguments ride the step's `message` as one JSON object of
/// strings, since the proto is not changed. An argument the state does not
/// set, or sets empty, is not sent. `details`, a string in the state, is
/// sent as the JSON object it spells; anything else in it does not read.
/// The severity, the lengths and the link are Carbon Forge's to judge,
/// whose refusal the step answers in its own words.
fn alert_arguments(action: &str, message: &str) -> Option<serde_json::Map<String, Value>> {
    let given: serde_json::Map<String, Value> = serde_json::from_str(message).ok()?;
    let (required, optional): (&[&str], &[&str]) = match action {
        "alert_raise" => (
            &["source", "severity", "subject", "dedupe_key"],
            &["link", "details"],
        ),
        "alert_resolve" => (&["source", "dedupe_key"], &[]),
        "alert_heartbeat" => (&["source"], &[]),
        _ => return None,
    };
    let text = |key: &str| {
        given
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
    };
    let mut sent = serde_json::Map::new();
    for key in required {
        sent.insert((*key).to_string(), json!(text(key)?));
    }
    for key in optional {
        let Some(value) = text(key) else { continue };
        let value = if *key == "details" {
            match serde_json::from_str::<Value>(value).ok()? {
                object @ Value::Object(_) => object,
                _ => return None,
            }
        } else {
            json!(value)
        };
        sent.insert((*key).to_string(), value);
    }
    Some(sent)
}

/// The arguments of one `archive_deploy_wait` (AEGIS ADR-149 C2, Update
/// `deploy-wait-arguments-2026-10-17`).
///
/// The wait's arguments ride the step's `message`, since the proto is not
/// changed: a `message` whose first character is `{` is a JSON object with
/// the keys `cut` (required), `timeout_seconds` (optional, default 1800)
/// and `no_run_grace_seconds` (optional, default 300); any other `message`
/// is a bare cut name with both defaults. The two cannot be confused
/// because a cut name cannot start with `{` (Carbon Forge `snapshot.ts`
/// CUT_NAME_PATTERN).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeployWait {
    cut: String,
    timeout_seconds: u64,
    no_run_grace_seconds: u64,
}

impl DeployWait {
    /// The wait a step's `message` names, or `None` for a JSON `message`
    /// that does not parse or names no `cut` (refused with
    /// [`DEPLOY_WAIT_ARGUMENTS`]). A number may be given as a JSON number or
    /// as its decimal string, as a state's `args` carry strings.
    fn of_message(message: &str) -> Option<Self> {
        if !message.starts_with('{') {
            return Some(Self {
                cut: message.to_string(),
                timeout_seconds: DEPLOY_WAIT_TIMEOUT_SECONDS,
                no_run_grace_seconds: DEPLOY_NO_RUN_GRACE_SECONDS,
            });
        }
        let object: serde_json::Map<String, Value> = serde_json::from_str(message).ok()?;
        let cut = object
            .get("cut")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty())?
            .to_string();
        let seconds = |key: &str, default: u64| match object.get(key) {
            None | Some(Value::Null) => Some(default),
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse().ok(),
            Some(_) => None,
        };
        Some(Self {
            cut,
            timeout_seconds: seconds("timeout_seconds", DEPLOY_WAIT_TIMEOUT_SECONDS)?,
            no_run_grace_seconds: seconds("no_run_grace_seconds", DEPLOY_NO_RUN_GRACE_SECONDS)?,
        })
    }
}

/// What one read of `archives.deploy_status` decides, `elapsed` seconds into
/// the wait; `None` while it waits on.
#[derive(Debug, Clone, PartialEq)]
enum DeployVerdict {
    /// Every run of the commit concluded `success` and no workflow is
    /// missing; the first run is named.
    Succeeded(Value),
    /// Every run concluded and this one, the first not `success`, failed.
    Failed(Value),
    /// No run appeared within the grace and none is missing: the remote runs
    /// no pipeline for the tag.
    NoRun,
    /// The timeout passed with this run, the first not concluded `success`,
    /// still unconcluded, or with no run at all.
    TimedOut(Option<Value>),
    /// The timeout passed with no run of these workflows, which the push
    /// should run; every run there is concluded `success`.
    Unreported(Vec<String>),
}

/// The runs of an `archives.deploy_status` answer: its `runs`, none when it
/// answers `none` or no list.
fn deploy_runs(status: &Value) -> Vec<Value> {
    status
        .get("runs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// The workflows the cut's push should run that have no run, as an
/// `archives.deploy_status` answer names them in `missing` (Carbon Forge
/// ADR-0242 D5); none when it names none. Carbon Forge leaves out a workflow
/// the push may rightly skip once the remote has answered, so `expected` is
/// not read here.
fn missing_workflows(status: &Value) -> Vec<String> {
    status
        .get("missing")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|name| name.as_str().map(str::to_owned))
        .collect()
}

fn run_conclusion(run: &Value) -> Option<&str> {
    run.get("conclusion")
        .and_then(Value::as_str)
        .filter(|c| !c.is_empty())
}

fn deploy_verdict(status: &Value, elapsed: u64, wait: &DeployWait) -> Option<DeployVerdict> {
    let runs = deploy_runs(status);
    let missing = missing_workflows(status);
    let timed_out = elapsed >= wait.timeout_seconds;
    if runs.is_empty() && missing.is_empty() {
        if elapsed >= wait.no_run_grace_seconds {
            return Some(DeployVerdict::NoRun);
        }
        return timed_out.then_some(DeployVerdict::TimedOut(None));
    }
    let not_success = runs
        .iter()
        .find(|run| run_conclusion(run) != Some("success"))
        .cloned();
    if runs.iter().all(|run| run_conclusion(run).is_some()) {
        return match not_success {
            Some(failed) => Some(DeployVerdict::Failed(failed)),
            None if missing.is_empty() => Some(DeployVerdict::Succeeded(runs[0].clone())),
            None => timed_out.then_some(DeployVerdict::Unreported(missing)),
        };
    }
    timed_out.then_some(DeployVerdict::TimedOut(not_success))
}

/// A run's `id`, a number or a string, as text.
fn run_id(run: &Value) -> Option<String> {
    match run.get("id")? {
        Value::String(id) => Some(id.clone()),
        Value::Null => None,
        id => Some(id.to_string()),
    }
}

fn run_text<'a>(run: &'a Value, key: &str) -> &'a str {
    run.get(key).and_then(Value::as_str).unwrap_or_default()
}

impl DeployVerdict {
    /// The step's answer: the named run's id rides `commit_sha`, its
    /// conclusion (or `no_run`, or `timed_out`) `branch`, its html_url
    /// `git_ref`, the whole `archives.deploy_status` answer `diff`; a
    /// failure or a timeout answers its sentence.
    fn answer(&self, wait: &DeployWait, status: &Value) -> RepositoryActionAnswer {
        let named =
            |run: &Value, branch: String, sentence: Option<String>| RepositoryActionAnswer {
                commit_sha: run_id(run),
                branch,
                git_ref: run_text(run, "html_url").to_string(),
                diff: Some(status.to_string()),
                sentence,
            };
        let cut = &wait.cut;
        match self {
            DeployVerdict::Succeeded(run) => named(run, "success".to_string(), None),
            DeployVerdict::Failed(run) => {
                let conclusion = run_conclusion(run).unwrap_or_default();
                named(
                    run,
                    conclusion.to_string(),
                    Some(format!(
                        "the deploy run '{}' of cut '{cut}' concluded {conclusion}: {}",
                        run_text(run, "name"),
                        run_text(run, "html_url")
                    )),
                )
            }
            DeployVerdict::NoRun => RepositoryActionAnswer {
                branch: "no_run".to_string(),
                diff: Some(status.to_string()),
                ..RepositoryActionAnswer::default()
            },
            DeployVerdict::TimedOut(Some(run)) => named(
                run,
                "timed_out".to_string(),
                Some(format!(
                    "the deploy run '{}' of cut '{cut}' had not concluded success after {} seconds: {}",
                    run_text(run, "name"),
                    wait.timeout_seconds,
                    run_text(run, "html_url")
                )),
            ),
            DeployVerdict::TimedOut(None) => RepositoryActionAnswer {
                branch: "timed_out".to_string(),
                diff: Some(status.to_string()),
                sentence: Some(format!(
                    "no deploy run of cut '{cut}' appeared on the remote within {} seconds",
                    wait.timeout_seconds
                )),
                ..RepositoryActionAnswer::default()
            },
            DeployVerdict::Unreported(missing) => RepositoryActionAnswer {
                branch: "timed_out".to_string(),
                diff: Some(status.to_string()),
                sentence: Some(format!(
                    "the deploy of cut '{cut}' is not complete: no run of {} was reported within {} seconds",
                    missing.join(", "),
                    wait.timeout_seconds
                )),
                ..RepositoryActionAnswer::default()
            },
        }
    }
}

/// One entry of a tree's revision, as `trees.materialize` answers it.
#[derive(Debug, Clone, Deserialize)]
struct ManifestEntry {
    path: String,
    #[serde(default = "regular_mode")]
    mode: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    commit: Option<String>,
    /// A submodule link's reference, `tree:<workspace>/<path>@<cut>`
    /// (Carbon SCM R3.12).
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    /// The submodule link a file read with `recurse` lies under, the
    /// referenced cut's (Carbon SCM R3.32); `None` for the tree's own.
    #[serde(default)]
    within: Option<String>,
    /// The signed link to its bytes (AEGIS ADR-147 Update
    /// `tree-by-signed-links-2026-12-23`), when the store gives one.
    #[serde(default)]
    url: Option<SignedLink>,
    /// When that link stops serving, as its page names it for all of its
    /// links; `None` when the page names no time.
    #[serde(skip)]
    url_expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A signed link: a secret while it lives, so its `Debug` does not show it.
#[derive(Clone, Deserialize)]
struct SignedLink(String);

impl std::fmt::Debug for SignedLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SignedLink(..)")
    }
}

fn regular_mode() -> String {
    "100644".to_string()
}

impl ManifestEntry {
    /// A file the run's volume holds: a regular or an executable one. A
    /// symlink (its blob is its target) and a submodule link are carried
    /// as the revision has them.
    fn is_file(&self) -> bool {
        matches!(self.mode.as_str(), "100644" | "100755")
    }

    /// A submodule link (Carbon SCM R3.12).
    fn is_link(&self) -> bool {
        self.mode == "160000"
    }

    /// A symbolic link (120000): its blob is its target, and the run's
    /// volume holds what it names instead (AEGIS ADR-147 Update
    /// `tree-modes-and-links-2026-12-22`, L2).
    fn is_symlink(&self) -> bool {
        self.mode == "120000"
    }

    /// The entry as `trees.put` takes it.
    fn put_entry(&self, sha256: Option<&str>) -> Value {
        let mut entry = json!({ "path": self.path, "mode": self.mode });
        if let Some(sha) = sha256.or(self.sha256.as_deref()) {
            entry["sha256"] = json!(sha);
        }
        if let Some(commit) = &self.commit {
            entry["commit"] = json!(commit);
        }
        if let Some(reference) = &self.reference {
            entry["ref"] = json!(reference);
        }
        entry
    }
}

/// The workspace slug a submodule reference names, read as Carbon SCM
/// R3.11 reads `tree:<workspace>/<path>@<cut>`.
fn reference_workspace(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("tree:")?
        .split_once('/')
        .map(|(slug, _)| slug)
        .filter(|slug| !slug.is_empty())
}

/// Whether `path` lies inside one of `manifest`'s submodule links: a file
/// of the tree the link references, not of the run's own tree (ITEM-1112).
fn inside_a_link(manifest: &[ManifestEntry], path: &str) -> bool {
    manifest.iter().filter(|e| e.is_link()).any(|link| {
        path.strip_prefix(link.path.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// The workspace whose blobs hold `entry`: the run tree's own, or the one
/// the reference of the submodule link it lies under names (ITEM-1112).
fn entry_workspace<'a>(
    manifest: &'a [ManifestEntry],
    tree_workspace: &'a str,
    entry: &ManifestEntry,
) -> Result<&'a str, RunTreeError> {
    let Some(within) = &entry.within else {
        return Ok(tree_workspace);
    };
    manifest
        .iter()
        .find(|link| link.is_link() && &link.path == within)
        .and_then(|link| link.reference.as_deref())
        .and_then(reference_workspace)
        .ok_or_else(|| {
            RunTreeError::Refused(format!(
                "the tree's file '{}' is under the submodule link '{within}', which names no tree:<workspace>/<path>@<cut> reference",
                entry.path
            ))
        })
}

/// The most links one path is followed through, as Linux's `MAXSYMLINKS`.
const MAX_LINKS: usize = 40;

/// The most files, and links on the way to them, that a tree's links may
/// stand for together.
const MAX_LINKED_ENTRIES: usize = 50_000;

/// The most bytes of paths written while a tree's links are followed, the
/// paths the linked files come from among them.
const MAX_LINKED_PATH_BYTES: usize = 64 * 1024 * 1024;

/// The most entries a tree and its submodules may list together: twice the
/// 50,000 Carbon SCM lets one tree hold, so any one tree fits beside as many
/// entries again of its submodules.
const MAX_LISTED_ENTRIES: usize = 100_000;

/// The longest target of a link that is read: a path's most on Linux, and
/// the most Carbon SCM R3.31 answers in a listing.
const MAX_TARGET_BYTES: u64 = 4096;

/// The most bytes the targets of a tree's links may come to, each kept once
/// for each link: over 300 for each of [`MAX_LINKED_ENTRIES`] links.
const MAX_TARGETS_BYTES: u64 = 16 * 1024 * 1024;

/// What the links of a tree may still stand for, counted down while they are
/// followed: a link to a directory of links stands for more at every step.
struct LinkRoom {
    entries: usize,
    path_bytes: usize,
    /// The files' own bytes: what the run's volume holds beside the tree.
    bytes: u64,
    bytes_at_first: u64,
}

impl LinkRoom {
    fn beside(manifest: &[ManifestEntry]) -> Self {
        let tree = manifest
            .iter()
            .filter_map(|entry| entry.size)
            .fold(0, u64::saturating_add);
        let least = TREE_VOLUME_MIN_MB * 1024 * 1024;
        let bytes = tree.max(least.saturating_sub(tree));
        Self {
            entries: MAX_LINKED_ENTRIES,
            path_bytes: MAX_LINKED_PATH_BYTES,
            bytes,
            bytes_at_first: bytes,
        }
    }

    fn entry(&mut self) -> Result<(), RunTreeError> {
        let left = self.entries.checked_sub(1);
        self.entries = left.ok_or_else(|| {
            RunTreeError::Refused(format!(
                "the tree's links stand for more than {MAX_LINKED_ENTRIES} files and links; point fewer links at its folders"
            ))
        })?;
        Ok(())
    }

    /// One more file, the path it comes from counted; its size is listed
    /// ([`judge_listing`]).
    fn file(&mut self, entry: &ManifestEntry) -> Result<(), RunTreeError> {
        self.entry()?;
        self.path_kept(&entry.path)?;
        let left = self.bytes.checked_sub(entry.size.unwrap_or(0));
        self.bytes = left.ok_or_else(|| {
            RunTreeError::Refused(format!(
                "the tree's links stand for more than {} bytes of files; point fewer links at its large files and folders",
                self.bytes_at_first
            ))
        })?;
        Ok(())
    }

    /// [`joined`], its bytes counted.
    fn path(&mut self, dir: &str, path: &str) -> Result<String, RunTreeError> {
        let path = joined(dir, path);
        self.path_kept(&path)?;
        Ok(path)
    }

    fn path_kept(&mut self, path: &str) -> Result<(), RunTreeError> {
        let left = self.path_bytes.checked_sub(path.len());
        self.path_bytes = left.ok_or_else(|| {
            RunTreeError::Refused(format!(
                "the tree's links stand for more than {MAX_LINKED_PATH_BYTES} bytes of paths; point fewer links at its folders, or shorten their files' paths"
            ))
        })?;
        Ok(())
    }
}

/// Add `listed`, a page of a tree's listing, to the `entries` read before it.
/// More than [`MAX_LISTED_ENTRIES`] together are refused, and no further page
/// is asked for.
fn take_listed(
    entries: &mut Vec<ManifestEntry>,
    listed: Vec<ManifestEntry>,
) -> Result<(), SealSessionError> {
    if entries.len().saturating_add(listed.len()) > MAX_LISTED_ENTRIES {
        let sentence = format!(
            "the tree and its submodules hold more than {MAX_LISTED_ENTRIES} entries together; start the run on a tree with fewer or smaller submodules"
        );
        return Err(SealSessionError::InvalidArguments(sentence.clone())
            .answered(CallerAnswer::RemoteToolError(sentence)));
    }
    entries.extend(listed);
    Ok(())
}

/// Judge a tree by its listing, before any blob of it is read: each file and
/// link has a size, and the links' targets are no longer than
/// [`MAX_TARGET_BYTES`] each and [`MAX_TARGETS_BYTES`] together.
fn judge_listing(manifest: &[ManifestEntry]) -> Result<(), RunTreeError> {
    let mut targets_left = MAX_TARGETS_BYTES;
    for entry in manifest.iter().filter(|e| e.is_file() || e.is_symlink()) {
        let Some(size) = entry.size else {
            return Err(RunTreeError::Refused(format!(
                "the tree's listing gives no size for '{}', so nothing was read; start the run again, and if it is refused again, write that entry to the tree anew",
                entry.path
            )));
        };
        if !entry.is_symlink() {
            continue;
        }
        if size > MAX_TARGET_BYTES {
            return Err(RunTreeError::Refused(format!(
                "the tree's link '{}' has a target of {size} bytes, and the most is {MAX_TARGET_BYTES}; give the link a shorter target",
                entry.path
            )));
        }
        targets_left = targets_left.checked_sub(size).ok_or_else(|| {
            RunTreeError::Refused(format!(
                "the targets of the tree's links come to more than {MAX_TARGETS_BYTES} bytes together; give the tree fewer links, or shorter targets"
            ))
        })?;
    }
    Ok(())
}

/// The tree path that the link at `link`, whose target is `target`, names:
/// the target resolved against the link's directory. `None` when it leaves
/// the tree: an absolute target, or `..` above the tree's root.
fn link_target(link: &str, target: &str) -> Option<String> {
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').collect();
    parts.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// `path` under `dir`, either of them empty.
fn joined(dir: &str, path: &str) -> String {
    match (dir.is_empty(), path.is_empty()) {
        (true, _) => path.to_string(),
        (_, true) => dir.to_string(),
        _ => format!("{dir}/{path}"),
    }
}

/// What the link `link` stands for in the tree of `entries` (AEGIS ADR-147 Update
/// `tree-modes-and-links-2026-12-22`, L2, L3): each file it is written as,
/// by its path under the link's own (empty for the link itself), with the
/// entry whose bytes and mode it takes. `targets` holds each link's target
/// and `followed` the links on the way to this one. A link that leaves the
/// tree, names nothing in it, or loops is refused, naming it and its
/// target; so is a tree whose links stand for more than `room` holds.
fn follow_link<'a>(
    entries: &BTreeMap<&'a str, &'a ManifestEntry>,
    targets: &BTreeMap<String, String>,
    link: &ManifestEntry,
    followed: &mut Vec<String>,
    room: &mut LinkRoom,
) -> Result<Vec<(String, &'a ManifestEntry)>, RunTreeError> {
    use std::ops::Bound;
    let target = targets
        .get(&link.path)
        .map(String::as_str)
        .unwrap_or_default();
    let refused = |why: &str| {
        RunTreeError::Refused(format!(
            "the tree's link '{}' points at '{target}', which {why}",
            link.path
        ))
    };
    if followed.contains(&link.path) || followed.len() >= MAX_LINKS {
        return Err(refused("loops"));
    }
    let Some(named) = link_target(&link.path, target) else {
        return Err(refused("leaves the tree"));
    };
    room.entry()?;
    followed.push(link.path.clone());
    let mut files = Vec::new();
    match entries.get(named.as_str()).copied() {
        Some(entry) if entry.is_file() => {
            room.file(entry)?;
            files.push((String::new(), entry));
        }
        Some(entry) if entry.is_symlink() => {
            files = follow_link(entries, targets, entry, followed, room)?;
        }
        Some(_) => return Err(refused("is a submodule link")),
        None => {
            let under = format!("{named}/");
            let after = (Bound::Excluded(under.as_str()), Bound::Unbounded);
            for (path, entry) in entries.range::<str, _>(after) {
                let Some(rest) = path.strip_prefix(under.as_str()) else {
                    break;
                };
                if entry.is_file() {
                    room.file(entry)?;
                    files.push((room.path("", rest)?, *entry));
                } else if entry.is_symlink() {
                    for (below, file) in follow_link(entries, targets, entry, followed, room)? {
                        files.push((room.path(rest, &below)?, file));
                    }
                } else {
                    room.entry()?;
                }
            }
        }
    }
    followed.pop();
    if files.is_empty() {
        return Err(refused("names nothing in the tree"));
    }
    Ok(files)
}

/// Each file the run's tree is written as, by its path in the volume, with
/// the entry whose bytes and mode it takes: every file of `manifest` at its
/// own path, and every link dereferenced (AEGIS ADR-147 Update
/// `tree-modes-and-links-2026-12-22`, L1 to L3).
fn tree_files<'a>(
    manifest: &'a [ManifestEntry],
    targets: &BTreeMap<String, String>,
) -> Result<Vec<(String, &'a ManifestEntry)>, RunTreeError> {
    let mut files = Vec::new();
    let mut entries = BTreeMap::new();
    for entry in manifest {
        entries.entry(entry.path.as_str()).or_insert(entry);
    }
    let mut room = LinkRoom::beside(manifest);
    for entry in manifest {
        if entry.is_file() {
            files.push((entry.path.clone(), entry));
        } else if entry.is_symlink() {
            for (under, file) in follow_link(&entries, targets, entry, &mut Vec::new(), &mut room)?
            {
                files.push((room.path(&entry.path, &under)?, file));
            }
        }
    }
    Ok(files)
}

/// Whether `path` is one of `manifest`'s symlinks or lies under one: a path
/// materialize wrote by dereferencing the link (AEGIS ADR-147 Update
/// `tree-modes-and-links-2026-12-22`, L2).
fn at_a_symlink(manifest: &[ManifestEntry], path: &str) -> bool {
    manifest.iter().filter(|e| e.is_symlink()).any(|link| {
        let rest = path.strip_prefix(link.path.as_str());
        rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// The paths of `files` that are a link's dereferenced copy still holding
/// what the run's start wrote there: the link's, not the run's change.
fn link_copies(
    manifest: &[ManifestEntry],
    tree: &RunTree,
    files: &BTreeMap<String, Vec<u8>>,
) -> std::collections::BTreeSet<String> {
    let mut copies = std::collections::BTreeSet::new();
    for (path, bytes) in files {
        let wrote = tree.blobs.iter().find(|blob| &blob.path == path);
        if at_a_symlink(manifest, path) && wrote.is_some_and(|b| b.sha256 == sha256_hex(bytes)) {
            copies.insert(path.clone());
        }
    }
    copies
}

/// The git mode of a file the run leaves in its volume with the mode `held`:
/// its tree's `entry`'s own while `held` is still the mode the run's start
/// wrote it with, as `started` records, else the one a step gave it. A run
/// recorded before modes were kept wrote every file 0644.
fn git_mode_left(entry: Option<&ManifestEntry>, started: Option<&TreeBlob>, held: u32) -> String {
    let started = started.map_or(REGULAR_FILE_MODE, TreeBlob::file_mode);
    match entry {
        Some(entry) if volume_file_mode(held) == started => entry.mode.clone(),
        _ => git_mode_of(held).to_string(),
    }
}

/// The files of `tree` as the run's start recorded them, by path.
fn started_files(tree: &RunTree) -> BTreeMap<&str, &TreeBlob> {
    tree.blobs
        .iter()
        .map(|blob| (blob.path.as_str(), blob))
        .collect()
}

/// The sentence a run's write is refused with when it changed a link's
/// dereferenced copy: the link is the tree's, and its target is the file
/// to change (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`, L2).
fn link_changed(path: &str) -> String {
    format!(
        "the run changed '{path}', which its tree holds as a link; change the file the link points at instead"
    )
}

/// A run's tree as its own steps act on it.
struct TreeOfRun {
    run: uuid::Uuid,
    person: String,
    acting: GatewayActing,
    tree: RunTree,
    /// The volume the tree was materialized into; `None` for a tree named
    /// and not materialized (AEGIS ADR-149 C2).
    volume_id: Option<VolumeId>,
}

/// The sentence a tree step answers for a refusal its person can act on:
/// Carbon Forge's own error, or no usable credential for it. `None`: a
/// failure of the node.
fn step_refusal(e: &SealSessionError) -> Option<String> {
    fn of(answer: &CallerAnswer) -> Option<String> {
        match answer {
            CallerAnswer::RemoteToolError(message)
            | CallerAnswer::CredentialBindingRequired { message }
            | CallerAnswer::CredentialRejected { message } => Some(message.clone()),
            CallerAnswer::Needs { answer, .. } => of(answer),
            _ => None,
        }
    }
    match e {
        SealSessionError::Answered { answer, .. } => of(answer),
        _ => None,
    }
}

/// Whether Carbon Forge was asked and did not answer, answered 5xx or is
/// limiting calls, so that the same call can succeed later. A gateway that
/// was not reached, or that gave no code, says nothing of Carbon Forge.
fn host_unavailable(e: &SealSessionError) -> bool {
    match e {
        SealSessionError::UpstreamUnavailable(_) => true,
        SealSessionError::Answered { answer, .. } => matches!(
            answer,
            CallerAnswer::RemoteRateLimited { .. } | CallerAnswer::RemoteUnreachable(_)
        ),
        _ => false,
    }
}

/// Why `what`, a call to Carbon Forge for a run's tree or token, failed.
fn tree_call_failed(what: &str, e: &SealSessionError) -> RunTreeError {
    if let Some(sentence) = step_refusal(e) {
        return RunTreeError::Refused(sentence);
    }
    let sentence = format!("{what} failed: {e}");
    if host_unavailable(e) {
        RunTreeError::Unavailable(sentence)
    } else {
        RunTreeError::Failed(sentence)
    }
}

/// The lane's own mark in `tool`'s `answer` about the lane `lane`, or the
/// sentence saying that it holds none.
fn answered_mark(answer: &Value, tool: &str, lane: &str) -> Result<LaneMark, String> {
    answer
        .get("lane_mark")
        .and_then(|mark| serde_json::from_value(mark.clone()).ok())
        .ok_or_else(|| format!("{tool} on the lane '{lane}' answered no lane_mark that reads"))
}

/// Why a run's tree was not read, from the call that failed.
fn refused_or_failed(e: SealSessionError) -> RunTreeError {
    tree_call_failed("materializing the run's tree", &e)
}

/// A file of a run's tree to copy: the blob `sha256`, read in `workspace`
/// and named `entry` by the tree, written at `path` with `mode`.
struct FileCopy {
    path: String,
    entry: String,
    sha256: String,
    mode: String,
    workspace: String,
}

impl FileCopy {
    /// The file as the run's record names it.
    fn into_blob(self) -> TreeBlob {
        TreeBlob {
            path: self.path,
            sha256: self.sha256,
            mode: self.mode,
        }
    }
}

/// How long Carbon Forge asked to wait, when it refused a call for its call
/// limit alone.
fn limited_for(e: &SealSessionError) -> Option<std::time::Duration> {
    match e {
        SealSessionError::Answered {
            answer:
                CallerAnswer::RemoteRateLimited {
                    retry_after_seconds,
                    ..
                },
            ..
        } => Some(
            std::time::Duration::from_secs(retry_after_seconds.unwrap_or(0))
                .max(LIMITED_READ_MIN_WAIT),
        ),
        _ => None,
    }
}

/// Carbon Forge's own error text, when the server refused the call.
fn remote_tool_error(e: &SealSessionError) -> Option<&str> {
    match e {
        SealSessionError::Answered {
            answer: CallerAnswer::RemoteToolError(message),
            ..
        } => Some(message),
        _ => None,
    }
}

/// The tool's own answer out of the server's `tools/call` result: Nuclear
/// Notes answers its JSON as the text of the result's content; a result
/// marked `isError` is the server's error.
fn tool_answer(result: Value) -> Result<Value, SealSessionError> {
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|content| {
            content
                .iter()
                .find_map(|item| item.get("text").and_then(Value::as_str))
        })
        .map(str::to_string);
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        let message = text.unwrap_or_else(|| "the tool answered an error".to_string());
        return Err(SealSessionError::InvalidArguments(message.clone())
            .answered(CallerAnswer::RemoteToolError(message)));
    }
    match text {
        Some(text) => Ok(serde_json::from_str(&text).unwrap_or(Value::String(text))),
        None => Ok(result),
    }
}

/// A volume's root as its storage provider names it, as a step's copy of
/// its run's attachments is written (AEGIS ADR-143 S4).
fn volume_root(volume: &Volume) -> Result<String, String> {
    match &volume.backend {
        VolumeBackend::HostPath { path } => {
            Ok(path.to_string_lossy().trim_end_matches('/').to_string())
        }
        VolumeBackend::SeaweedFS { remote_path, .. } => {
            Ok(remote_path.trim_end_matches('/').to_string())
        }
        VolumeBackend::OpenDal { .. } => Ok(format!(
            "/aegis/opendal/volumes/{}/{}",
            volume.tenant_id, volume.id
        )),
        VolumeBackend::Seal { .. } => {
            Err("a run's tree needs a volume on this node's storage".to_string())
        }
    }
}

/// A tree path that stays inside its volume: relative, with no empty,
/// `.` or `..` component.
fn safe_tree_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// Every file under `root`, by its path relative to it, with its bytes.
async fn read_volume(
    storage: &dyn StorageProvider,
    root: &str,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut files = BTreeMap::new();
    let mut pending = vec![String::new()];
    while let Some(dir) = pending.pop() {
        let at = if dir.is_empty() {
            root.to_string()
        } else {
            format!("{root}/{dir}")
        };
        let entries = storage
            .readdir(&at)
            .await
            .map_err(|e| format!("the run's tree could not be listed at '{dir}': {e}"))?;
        for entry in entries {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let path = if dir.is_empty() {
                entry.name.clone()
            } else {
                format!("{dir}/{}", entry.name)
            };
            match entry.file_type {
                FileType::Directory => pending.push(path),
                FileType::File => {
                    let bytes = read_file(storage, &format!("{root}/{path}")).await?;
                    files.insert(path, bytes);
                }
                FileType::Symlink => {}
            }
        }
    }
    Ok(files)
}

/// The whole of the file at `path`.
async fn read_file(storage: &dyn StorageProvider, path: &str) -> Result<Vec<u8>, String> {
    let failed =
        |e: crate::domain::storage::StorageError| format!("'{path}' could not be read: {e}");
    let handle = storage
        .open_file(path, OpenMode::ReadOnly)
        .await
        .map_err(failed)?;
    let mut bytes = Vec::new();
    let read = async {
        loop {
            let chunk = storage
                .read_at(&handle, bytes.len() as u64, PART)
                .await
                .map_err(failed)?;
            if chunk.is_empty() {
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok::<(), String>(())
    }
    .await;
    let _ = storage.close_file(&handle).await;
    read.map(|()| bytes)
}

/// Write `bytes` as the new file `path` with `mode`.
async fn write_file(
    storage: &dyn StorageProvider,
    path: &str,
    bytes: bytes::Bytes,
    mode: u32,
) -> Result<(), String> {
    storage
        .write_new_file(path, mode, bytes)
        .await
        .map_err(|e| format!("'{path}' could not be written: {e}"))
}

impl ToolInvocationService {
    /// Call `tool` of Carbon Forge in `workspace` for the run `run`, as
    /// `acting`: the tool's own answer, or the refusal.
    async fn carbon_forge(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        tool: &str,
        mut args: Value,
    ) -> Result<Value, SealSessionError> {
        if let Value::Object(map) = &mut args {
            map.insert("workspace".to_string(), json!(workspace));
        }
        let result = self
            .invoke_remote_tool_for_run(
                run,
                tenant_id,
                acting,
                self.run_tree_server_or_refusal()?,
                tool,
                args,
            )
            .await?;
        tool_answer(result)
    }

    /// [`Self::carbon_forge`] for a read of the run's tree, which is one call
    /// a file: a read refused for Carbon Forge's call limit waits as long as
    /// it was asked to and is made again (zaru ITEM-1781). A read changes
    /// nothing, so making it again is safe.
    #[allow(clippy::too_many_arguments)]
    async fn carbon_forge_read(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        tool: &str,
        args: Value,
        turn: &LimitedTurn,
    ) -> Result<Value, SealSessionError> {
        let mut waited = std::time::Duration::ZERO;
        loop {
            drop(turn.lock().await);
            let read = self
                .carbon_forge(run, tenant_id, acting, workspace, tool, args.clone())
                .await;
            let wait = match &read {
                Err(e) => limited_for(e),
                Ok(_) => None,
            };
            let Some(wait) = wait.filter(|wait| waited + *wait <= LIMITED_READ_MAX_WAIT) else {
                return read;
            };
            tracing::debug!(
                workflow_execution_id = %run,
                tool = %tool,
                wait_secs = wait.as_secs(),
                "Carbon Forge is limiting the run's calls; the read waits"
            );
            let _turn = turn.lock().await;
            tokio::time::sleep(wait).await;
            waited += wait;
        }
    }

    /// The Carbon Forge user the run's execution token acts as: the owner
    /// of the run's lane (X5). `None` when the run holds no token, whose
    /// call is then refused.
    async fn run_lane_owner(&self, tenant_id: &TenantId, tree: &TreeOfRun) -> Option<String> {
        let source = self.tool_credentials.as_ref()?;
        match source
            .execution_token(tenant_id, &tree.person, tree.run)
            .await
        {
            Ok(token) => token.map(|token| token.user_id),
            Err(e) => {
                tracing::warn!(
                    workflow_execution_id = %tree.run,
                    error = %e,
                    "The run's execution token could not be read for its lane's owner"
                );
                None
            }
        }
    }

    /// Call `tool` of Carbon Forge for the run `run` with the binding its
    /// `contexts` chose: only to ground and mint its execution token
    /// (ADR-147 Update `execution-token-2026-10-17` X2), and to read the
    /// revision a candidate holds before a candidate's mint (ADR-167 D12,
    /// Update of 2026-12-21).
    async fn carbon_forge_with_binding(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tool: &str,
        args: Value,
    ) -> Result<Value, SealSessionError> {
        let result = self
            .invoke_remote_tool_with_binding_for_run(
                run,
                tenant_id,
                acting,
                self.run_tree_server_or_refusal()?,
                tool,
                args,
            )
            .await?;
        tool_answer(result)
    }

    /// Call `tool` of Carbon Forge for the run `run` carrying `carries`: the
    /// binding its `contexts` chose, or the run's own token where Carbon
    /// Forge granted it to the issuer for a run a workload started, which
    /// has no binding (AEGIS ADR-147 Update `issuer-mint-2026-12-22`).
    async fn carbon_forge_carrying(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tool: &str,
        args: Value,
        carries: CallCredential,
    ) -> Result<Value, SealSessionError> {
        let server = self.run_tree_server_or_refusal()?;
        let result = match carries {
            // A token is given back by `revoke_execution_token` alone; any
            // other call with the binding is an ordinary one.
            CallCredential::Binding | CallCredential::BindingToRevoke => {
                self.invoke_remote_tool_with_binding_for_run(
                    run, tenant_id, acting, server, tool, args,
                )
                .await?
            }
            CallCredential::ExecutionToken => {
                self.invoke_remote_tool_for_run(run, tenant_id, acting, server, tool, args)
                    .await?
            }
        };
        tool_answer(result)
    }

    /// Revoke the execution token `token_id` of the run `run` with its
    /// binding (X4): a child holds only its declared tools, and
    /// `tokens.revoke_execution` is not one of them.
    async fn revoke_execution_token(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        token_id: &str,
    ) {
        let revoked = async {
            let server = self.run_tree_server_or_refusal()?;
            tool_answer(
                self.revoke_execution_token_for_run(run, tenant_id, acting, server, token_id)
                    .await?,
            )
        };
        match revoked.await {
            Ok(_) => tracing::info!(
                workflow_execution_id = %run,
                token_id = %token_id,
                "A run's execution token was revoked"
            ),
            Err(e) => tracing::warn!(
                workflow_execution_id = %run,
                token_id = %token_id,
                error = %e,
                "A run's execution token could not be revoked; its expiry ends it"
            ),
        }
    }

    /// The entries of `tree`'s revision, of its release (Carbon SCM R12.11a),
    /// or of the trunk composed with its lane now (AEGIS ADR-149 C2), every
    /// page of them. A lane in conflict
    /// with the trunk is refused in its own sentence, as Carbon Forge's.
    /// With `recurse`, each submodule link's referenced cut follows it, its
    /// files under the link's path marked `within` it (Carbon SCM R3.32).
    async fn tree_manifest(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tree: &RunTree,
        recurse: bool,
    ) -> Result<Vec<ManifestEntry>, SealSessionError> {
        let turn = LimitedTurn::default();
        let mut entries = Vec::new();
        let mut from = Some(0);
        while let Some(offset) = from {
            let (listed, next) = self
                .tree_page(run, tenant_id, acting, tree, recurse, offset, &turn)
                .await?;
            take_listed(&mut entries, listed)?;
            from = next;
        }
        Ok(entries)
    }

    /// The page of [`Self::tree_manifest`] at `offset`, and the next page's
    /// offset when there is one.
    #[allow(clippy::too_many_arguments)]
    async fn tree_page(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tree: &RunTree,
        recurse: bool,
        offset: u64,
        turn: &LimitedTurn,
    ) -> Result<(Vec<ManifestEntry>, Option<u64>), SealSessionError> {
        let mut args = json!({
            "path_or_id": tree.path,
            "limit": MATERIALIZE_PAGE,
        });
        if recurse {
            args["recurse"] = json!(true);
        }
        match (&tree.lane, tree.release, tree.revision) {
            (Some(lane), _, _) => args["lane"] = json!(lane),
            (None, Some(release), _) => args["release"] = json!(release),
            (None, None, Some(revision)) => args["revision_id"] = json!(revision),
            (None, None, None) => {}
        }
        // Carbon SCM ADR-0044 D3: a recorded lane is read over the trunk it
        // was recorded with; null is a trunk that held no such tree.
        if let Some(recorded) = &tree.recorded {
            args["trunk_revision_id"] = json!(recorded.trunk_revision_id);
        }
        if offset > 0 {
            args["offset"] = json!(offset);
        }
        let page = self
            .carbon_forge_read(
                run,
                tenant_id,
                acting,
                &tree.workspace,
                "trees.materialize",
                args,
                turn,
            )
            .await?;
        if let Some(sentence) = release_read_refusal(tree, &page) {
            return Err(SealSessionError::InvalidArguments(sentence.clone())
                .answered(CallerAnswer::RemoteToolError(sentence)));
        }
        if let Some(lane) = &tree.lane {
            // Carbon SCM ADR-0044 D4: a recorded lane is held to its own mark,
            // and not to its composition, which also names the lane's other
            // trees as they are now. Its mark is judged before a conflict: a
            // patch that came since can make one.
            if let (Some(recorded), None) = (&tree.recorded, &tree.volume_id) {
                let holds = answered_mark(&page, "trees.materialize", lane)
                    .map_err(SealSessionError::InternalError)?;
                if holds != recorded.lane_mark {
                    let sentence = recorded_lane_changed(lane, &recorded.lane_mark, &holds);
                    return Err(SealSessionError::InvalidArguments(sentence.clone())
                        .answered(CallerAnswer::RemoteToolError(sentence)));
                }
            }
            if let Some(conflict) = page.get("conflict").filter(|c| !c.is_null()) {
                let sentence = lane_in_conflict(lane, conflict);
                return Err(SealSessionError::InvalidArguments(sentence.clone())
                    .answered(CallerAnswer::RemoteToolError(sentence)));
            }
            // AEGIS ADR-149 C2: while the start copies the tree, every page is
            // read at the pinned composition. Once the tree has its volume the
            // run's own writes move the lane, so no later read is held to it.
            if let (Some(pinned), None, None) =
                (&tree.composition_hash, &tree.recorded, &tree.volume_id)
            {
                let read = page
                    .get("composition_hash")
                    .and_then(Value::as_str)
                    .filter(|hash| !hash.is_empty())
                    .ok_or_else(|| {
                        SealSessionError::InternalError(format!(
                            "trees.materialize on the lane '{lane}' answered no composition_hash"
                        ))
                    })?;
                if read != pinned {
                    let sentence = lane_moved(lane, pinned, read);
                    return Err(SealSessionError::InvalidArguments(sentence.clone())
                        .answered(CallerAnswer::RemoteToolError(sentence)));
                }
            }
        }
        let mut listed: Vec<ManifestEntry> = serde_json::from_value(
            page.get("entries").cloned().unwrap_or(json!([])),
        )
        .map_err(|e| {
            SealSessionError::InternalError(format!(
                "trees.materialize answered entries that do not read: {e}"
            ))
        })?;
        let url_expires_at = page
            .get("url_expires_at")
            .and_then(Value::as_str)
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .map(|at| at.with_timezone(&chrono::Utc));
        for entry in &mut listed {
            entry.url_expires_at = url_expires_at;
        }
        let next = page
            .get("next_offset")
            .and_then(Value::as_u64)
            .filter(|next| *next > offset && !listed.is_empty());
        Ok((listed, next))
    }

    /// The copies of trees under way, by run.
    fn tree_copies(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<uuid::Uuid, (u64, u64)>> {
        self.tree_copies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// One more file of `run`'s tree is copied.
    fn count_copied(&self, run: uuid::Uuid) {
        if let Some((copied, _)) = self.tree_copies().get_mut(&run) {
            *copied += 1;
        }
    }

    /// Copy those of `files` whose signed link serves into the run's tree
    /// volume at `root`, and answer their paths (AEGIS ADR-147 Update
    /// `tree-by-signed-links-2026-12-23`, S2 to S5). The links are those of
    /// `manifest`, the listing the volume was sized by. Where some of them had
    /// a time and did not serve, the tree is listed once more for the files
    /// still missing, and each page's links are read before the next page is
    /// asked for. Bytes that are not their entry's refuse the run.
    #[allow(clippy::too_many_arguments)]
    async fn copy_from_links(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        storage: &dyn StorageProvider,
        root: &str,
        tree: &RunTree,
        manifest: &[ManifestEntry],
        files: &[FileCopy],
        turn: &LimitedTurn,
    ) -> Result<BTreeSet<String>, RunTreeError> {
        let Some(links) = self.tree_links.get() else {
            return Ok(BTreeSet::new());
        };
        let mut wanted: BTreeMap<&str, Vec<&FileCopy>> = BTreeMap::new();
        for file in files {
            wanted.entry(&file.sha256).or_default().push(file);
        }
        // A store that does not answer once is asked for nothing more: each
        // file would wait as long.
        let silent = std::sync::atomic::AtomicBool::new(false);
        let (mut copied, mut failures) = self
            .read_links(
                run,
                storage,
                root,
                links,
                manifest,
                false,
                &mut wanted,
                &silent,
            )
            .await?;
        let had_a_time = manifest.iter().any(|entry| entry.url_expires_at.is_some());
        if had_a_time && !failures.is_empty() && !silent.load(Relaxed) {
            failures.clear();
            let mut from = Some(0);
            while let Some(offset) = from {
                if wanted.is_empty() || silent.load(Relaxed) {
                    break;
                }
                let (listed, next) = self
                    .tree_page(run, tenant_id, acting, tree, true, offset, turn)
                    .await
                    .map_err(refused_or_failed)?;
                let (more, failed) = self
                    .read_links(
                        run,
                        storage,
                        root,
                        links,
                        &listed,
                        true,
                        &mut wanted,
                        &silent,
                    )
                    .await?;
                copied.extend(more);
                failures.extend(failed);
                from = next;
            }
        }
        if let Some(first) = failures.first() {
            tracing::warn!(
                workflow_execution_id = %run,
                files = failures.len(),
                first = ?first,
                "Files of a run's tree were not read from their links; each is read with blobs.get"
            );
        }
        Ok(copied)
    }

    /// Read the links of `entries` that hold one of the `wanted` files, by
    /// its SHA-256, and write each file at its path under `root`. Answers the
    /// paths written, which are no longer wanted, and why each other link did
    /// not serve. A link near the end of its time is not asked for, unless it
    /// was `just_listed`: then this node's clock is not asked.
    #[allow(clippy::too_many_arguments)]
    async fn read_links<'a>(
        &self,
        run: uuid::Uuid,
        storage: &dyn StorageProvider,
        root: &str,
        links: &TreeLinks,
        entries: &[ManifestEntry],
        just_listed: bool,
        wanted: &mut BTreeMap<&'a str, Vec<&'a FileCopy>>,
        silent: &std::sync::atomic::AtomicBool,
    ) -> Result<(BTreeSet<String>, Vec<LinkFailure>), RunTreeError> {
        let mut asked: BTreeSet<&'a str> = BTreeSet::new();
        let mut page = Vec::new();
        for entry in entries {
            let (Some(sha256), Some(size), Some(link)) =
                (entry.sha256.as_deref(), entry.size, &entry.url)
            else {
                continue;
            };
            let Some(url) = links.admitted(&link.0) else {
                continue;
            };
            let Some((&held, files)) = wanted.get_key_value(sha256) else {
                continue;
            };
            if asked.insert(held) {
                let until = entry.url_expires_at.filter(|_| !just_listed);
                page.push((held, url, size, until, files.clone()));
            }
        }
        // Each read is made before any is awaited: a closure over borrowed
        // files, held across an await, is not general enough for `Send`.
        let reads: Vec<_> = page
            .into_iter()
            .map(|(held, url, size, until, files)| async move {
                // Held until the file is written: its bytes are in memory.
                let _room = links.room_for(size).await;
                if silent.load(Relaxed) {
                    return Ok((held, Err(LinkFailure::NoAnswer)));
                }
                let soon = chrono::Utc::now() + chrono::Duration::seconds(LINK_SECONDS_LEFT);
                if until.is_some_and(|until| until <= soon) {
                    return Ok((held, Err(LinkFailure::Expired)));
                }
                let read = match links.reader().read(&url, size).await {
                    Ok(read) => read,
                    Err(failure) => {
                        if failure == LinkFailure::NoAnswer {
                            silent.store(true, Relaxed);
                        }
                        return Ok((held, Err(failure)));
                    }
                };
                let actual = sha256_hex(&read);
                let content = bytes::Bytes::from(read);
                let mut paths = Vec::new();
                for file in files {
                    if actual != file.sha256 {
                        return Err(RunTreeError::Refused(blob_mismatch(
                            &file.entry,
                            &file.sha256,
                            &actual,
                        )));
                    }
                    write_file(
                        storage,
                        &format!("{root}/{}", file.path),
                        content.clone(),
                        file_mode_of(&file.mode),
                    )
                    .await
                    .map_err(RunTreeError::Failed)?;
                    self.count_copied(run);
                    paths.push(file.path.clone());
                }
                Ok((held, Ok(paths)))
            })
            .collect();
        let read: Vec<(&'a str, Result<Vec<String>, LinkFailure>)> = futures::stream::iter(reads)
            .buffer_unordered(links.files_at_once())
            .try_collect()
            .await?;
        let mut copied = BTreeSet::new();
        let mut failures = Vec::new();
        for (held, answer) in read {
            match answer {
                Ok(paths) => {
                    wanted.remove(held);
                    copied.extend(paths);
                }
                Err(failure) => failures.push(failure),
            }
        }
        Ok((copied, failures))
    }

    /// `lanes.get`'s answer about the lane `lane` now, or the fields of it in
    /// `fields`, refused unless the lane is open. Read carrying `carries`:
    /// the person's binding (AEGIS ADR-149 C2), or the token Carbon Forge
    /// granted the issuer for a workload's run (AEGIS ADR-147 Update
    /// `issuer-mint-2026-12-22`). Each read is timed in the run's start span.
    #[allow(clippy::too_many_arguments)]
    async fn open_lane(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        lane: &str,
        fields: Option<&[&str]>,
        carries: CallCredential,
    ) -> Result<Value, RunTreeError> {
        let mut args = json!({ "workspace": workspace, "label": lane });
        if let Some(fields) = fields {
            args["fields"] = json!(fields);
        }
        let started = std::time::Instant::now();
        let got = self
            .carbon_forge_carrying(run, tenant_id, acting, "lanes.get", args, carries)
            .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        tracing::info!(
            workflow_execution_id = %run,
            lane = %lane,
            elapsed_ms,
            "A run's lane was read"
        );
        let got = got.map_err(|e| tree_call_failed("reading the run's lane", &e))?;
        let status = got
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if status != "open" {
            return Err(RunTreeError::Refused(lane_not_open(lane, status)));
        }
        Ok(got)
    }

    /// Carbon SCM ADR-0044 D4: the lane `lane` is open and holds what
    /// `recorded` says it held when its run was recorded, or the run is
    /// refused. What the trunk did since refuses nothing, a conflict with it
    /// included.
    #[allow(clippy::too_many_arguments)]
    async fn recorded_lane_stands(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        lane: &str,
        recorded: &LaneMark,
        carries: CallCredential,
    ) -> Result<(), RunTreeError> {
        let fields: &[&str] = &["status", "lane_mark"];
        let got = self
            .open_lane(
                run,
                tenant_id,
                acting,
                workspace,
                lane,
                Some(fields),
                carries,
            )
            .await?;
        let holds = answered_mark(&got, "lanes.get", lane).map_err(RunTreeError::Failed)?;
        if &holds != recorded {
            let changed = recorded_lane_changed(lane, recorded, &holds);
            return Err(RunTreeError::Refused(changed));
        }
        Ok(())
    }

    /// The composition hash of the lane `lane` now, refused unless the lane is
    /// open and free of conflict ([`Self::open_lane`]).
    ///
    /// `lanes.get` answers the lane's status, conflicts and composition
    /// together. `lanes.export` answers the same hash and builds the lane's
    /// whole diff for it, which on a large lane outlasts the gateway's limit
    /// (zaru ITEM-2487).
    async fn open_lane_composition(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        lane: &str,
        carries: CallCredential,
    ) -> Result<String, RunTreeError> {
        let got = self
            .open_lane(run, tenant_id, acting, workspace, lane, None, carries)
            .await?;
        let Some(conflicts) = got.get("conflicts").and_then(Value::as_array) else {
            return Err(RunTreeError::Failed(format!(
                "Carbon Forge's lanes.get of the lane '{lane}' answered no list of conflicts"
            )));
        };
        if !conflicts.is_empty() {
            let sentence = lane_in_conflict(lane, &got["conflicts"]);
            return Err(RunTreeError::Refused(sentence));
        }
        got.get("composition_hash")
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                RunTreeError::Failed(format!(
                    "Carbon Forge's lanes.get of the lane '{lane}' answered no composition_hash"
                ))
            })
    }

    /// The bytes of the blob `sha256`, read part by part.
    async fn blob_bytes(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        sha256: &str,
        turn: &LimitedTurn,
    ) -> Result<Vec<u8>, SealSessionError> {
        let mut bytes = Vec::new();
        loop {
            let mut args = json!({ "sha256": sha256, "length": PART });
            if !bytes.is_empty() {
                args["offset"] = json!(bytes.len());
            }
            let part = self
                .carbon_forge_read(run, tenant_id, acting, workspace, "blobs.get", args, turn)
                .await?;
            let chunk = base64::engine::general_purpose::STANDARD
                .decode(
                    part.get("content_base64")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                )
                .map_err(|e| {
                    SealSessionError::InternalError(format!(
                        "blobs.get answered content that is not base64: {e}"
                    ))
                })?;
            let eof = part.get("eof").and_then(Value::as_bool).unwrap_or(true);
            let empty = chunk.is_empty();
            bytes.extend_from_slice(&chunk);
            if eof || empty {
                break;
            }
        }
        Ok(bytes)
    }

    /// Store `bytes` as a blob, verified against `sha256`: in one call up to
    /// a part, else by an upload session of parts.
    async fn put_blob(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        sha256: &str,
        bytes: &[u8],
    ) -> Result<(), SealSessionError> {
        let encode = |part: &[u8]| base64::engine::general_purpose::STANDARD.encode(part);
        if bytes.len() <= PART {
            self.carbon_forge(
                run,
                tenant_id,
                acting,
                workspace,
                "blobs.put",
                json!({ "content_base64": encode(bytes), "sha256": sha256 }),
            )
            .await?;
            return Ok(());
        }
        let begun = self
            .carbon_forge(
                run,
                tenant_id,
                acting,
                workspace,
                "blobs.upload_begin",
                json!({ "sha256": sha256, "byte_size": bytes.len() }),
            )
            .await?;
        if begun.get("deduped").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        let upload_id = begun
            .get("upload_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                SealSessionError::InternalError(
                    "blobs.upload_begin answered no upload_id".to_string(),
                )
            })?
            .to_string();
        for (index, part) in bytes.chunks(PART).enumerate() {
            self.carbon_forge(
                run,
                tenant_id,
                acting,
                workspace,
                "blobs.upload_part",
                json!({
                    "upload_id": upload_id,
                    "part_number": index + 1,
                    "content_base64": encode(part),
                }),
            )
            .await?;
        }
        self.carbon_forge(
            run,
            tenant_id,
            acting,
            workspace,
            "blobs.upload_complete",
            json!({ "upload_id": upload_id }),
        )
        .await?;
        Ok(())
    }

    /// Materialize `tree` into a new volume `tree` owned by the workflow
    /// execution `run`: each file of its revision read with `blobs.get`,
    /// refused unless its bytes hash to its entry, and written at its path.
    /// Each submodule link's files are the referenced cut's, at the commit
    /// the tree pins, written under the link's path and read in the
    /// workspace its reference names (Carbon SCM R1.1, R3.12, R3.32), as a
    /// checkout with its submodules holds them (ITEM-1112).
    async fn materialize_tree(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        acting: &GatewayActing,
        tree: RunTree,
        carries: CallCredential,
    ) -> Result<RunTree, RunTreeError> {
        let volumes = &self
            .user_volume_service
            .as_ref()
            .ok_or_else(|| {
                RunTreeError::Failed("this node has no volume service for a run's tree".to_string())
            })?
            .volume_service;
        let manifest = self
            .tree_manifest(run, tenant_id, acting, &tree, true)
            .await
            .map_err(refused_or_failed)?;
        if let Some(entry) = manifest.iter().find(|e| !safe_tree_path(&e.path)) {
            return Err(RunTreeError::Refused(format!(
                "the tree names the path '{}', which does not stay inside its volume",
                entry.path
            )));
        }
        judge_listing(&manifest)?;
        let total: u64 = manifest.iter().filter_map(|e| e.size).sum();
        let began = std::time::Instant::now();
        tracing::info!(
            workflow_execution_id = %run,
            tree = %tree.path,
            entries = manifest.len(),
            bytes = total,
            "A run's tree is being copied"
        );
        let size_mb = (total.saturating_mul(2))
            .div_ceil(1024 * 1024)
            .max(TREE_VOLUME_MIN_MB);
        let volume_id = volumes
            .create_volume(
                crate::domain::run_tree::RUN_TREE_VOLUME.to_string(),
                tenant_id.clone(),
                StorageClass::ephemeral_hours(TREE_VOLUME_TTL_HOURS),
                size_mb,
                crate::domain::volume::VolumeOwnership::workflow(run),
            )
            .await
            .map_err(|e| {
                RunTreeError::Failed(format!("the run's tree volume was not made: {e}"))
            })?;
        let turn = LimitedTurn::default();
        let filled = async {
            let volume = volumes.get_volume(volume_id).await.map_err(|e| {
                RunTreeError::Failed(format!("the run's tree volume was not found: {e}"))
            })?;
            let root = volume_root(&volume).map_err(RunTreeError::Failed)?;
            let storage = self.fsal.storage_provider().as_ref();
            // Each link's target, read from its blob and verified as a
            // file's is (AEGIS ADR-147 Update
            // `tree-modes-and-links-2026-12-22`, L2).
            let mut targets = BTreeMap::new();
            for link in manifest.iter().filter(|e| e.is_symlink()) {
                let Some(expected) = link.sha256.as_deref() else {
                    continue;
                };
                let workspace = entry_workspace(&manifest, &tree.workspace, link)?;
                let bytes = self
                    .verified_blob(
                        run, tenant_id, acting, workspace, &link.path, expected, &turn,
                    )
                    .await?;
                targets.insert(
                    link.path.clone(),
                    String::from_utf8_lossy(&bytes).into_owned(),
                );
            }
            // Every file at its own path and every link as what it names,
            // each with its mode (L1 to L3).
            let mut files = Vec::new();
            for (path, entry) in tree_files(&manifest, &targets)? {
                let Some(expected) = entry.sha256.as_deref() else {
                    continue;
                };
                files.push(FileCopy {
                    path,
                    entry: entry.path.clone(),
                    sha256: expected.to_string(),
                    mode: entry.mode.clone(),
                    workspace: entry_workspace(&manifest, &tree.workspace, entry)?.to_string(),
                });
            }
            self.tree_copies().insert(run, (0, files.len() as u64));
            let from_links = if manifest.iter().any(|entry| self.has_usable_link(entry)) {
                self.copy_from_links(
                    run, tenant_id, acting, storage, &root, &tree, &manifest, &files, &turn,
                )
                .await?
            } else {
                BTreeSet::new()
            };
            let (root, turn) = (&root, &turn);
            let copies = files.into_iter().map(|file| {
                let copied = from_links.contains(&file.path);
                async move {
                    if copied {
                        return Ok(file.into_blob());
                    }
                    self.copy_file(run, tenant_id, acting, storage, root, file, turn)
                        .await
                }
            });
            let blobs: Vec<TreeBlob> = futures::stream::iter(copies)
                .buffered(TREE_READERS)
                .try_collect()
                .await?;
            // AEGIS ADR-149 C2: the lane read is still open at the
            // composition pinned before the mint, or the start is refused. A
            // recorded lane is held to its own mark.
            if let (Some(lane), Some(recorded)) = (&tree.lane, &tree.recorded) {
                self.recorded_lane_stands(
                    run,
                    tenant_id,
                    acting,
                    &tree.workspace,
                    lane,
                    &recorded.lane_mark,
                    carries,
                )
                .await?;
            } else if let (Some(lane), Some(before)) = (&tree.lane, &tree.composition_hash) {
                let after = self
                    .open_lane_composition(run, tenant_id, acting, &tree.workspace, lane, carries)
                    .await?;
                if &after != before {
                    return Err(RunTreeError::Refused(lane_moved(lane, before, &after)));
                }
            }
            Ok(RunTree {
                volume_id: Some(volume_id.0.to_string()),
                blobs,
                ..tree
            })
        }
        .await;
        self.tree_copies().remove(&run);
        tracing::info!(
            workflow_execution_id = %run,
            entries = manifest.len(),
            copied = filled.is_ok(),
            elapsed_ms = began.elapsed().as_millis() as u64,
            "The copy of a run's tree ended"
        );
        if filled.is_err() {
            if let Err(e) = volumes.delete_volume(volume_id).await {
                tracing::warn!(volume_id = %volume_id, error = %e, "A run's tree volume was not removed after its materialization failed");
            }
        }
        filled
    }

    /// Copy `file` into the run's tree volume at `root`, its bytes verified.
    #[allow(clippy::too_many_arguments)]
    async fn copy_file(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        storage: &dyn StorageProvider,
        root: &str,
        file: FileCopy,
        turn: &LimitedTurn,
    ) -> Result<TreeBlob, RunTreeError> {
        let bytes = self
            .verified_blob(
                run,
                tenant_id,
                acting,
                &file.workspace,
                &file.entry,
                &file.sha256,
                turn,
            )
            .await?;
        write_file(
            storage,
            &format!("{root}/{}", file.path),
            bytes.into(),
            file_mode_of(&file.mode),
        )
        .await
        .map_err(RunTreeError::Failed)?;
        self.count_copied(run);
        Ok(file.into_blob())
    }

    /// Whether `entry`'s link is one this node reads.
    fn has_usable_link(&self, entry: &ManifestEntry) -> bool {
        match (self.tree_links.get(), &entry.url) {
            (Some(links), Some(link)) => links.admitted(&link.0).is_some(),
            _ => false,
        }
    }

    /// The bytes of the blob `expected` of the tree's entry `path`, read in
    /// `workspace` and verified against that SHA-256 (C4).
    #[allow(clippy::too_many_arguments)]
    async fn verified_blob(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        workspace: &str,
        path: &str,
        expected: &str,
        turn: &LimitedTurn,
    ) -> Result<Vec<u8>, RunTreeError> {
        let bytes = self
            .blob_bytes(run, tenant_id, acting, workspace, expected, turn)
            .await
            .map_err(refused_or_failed)?;
        let actual = sha256_hex(&bytes);
        if actual != expected {
            return Err(RunTreeError::Refused(blob_mismatch(
                path, expected, &actual,
            )));
        }
        Ok(bytes)
    }

    /// The tree the workflow run `run` holds, read from its record in
    /// `tenant_id`: `Err` of `Ok` a refusal's sentence.
    async fn tree_of_run(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Result<TreeOfRun, String>, RepositoryActionError> {
        let executions =
            self.workflow_execution_repo
                .as_ref()
                .ok_or(RepositoryActionError::NotConfigured(
                    "the workflow execution store",
                ))?;
        let execution = executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| RepositoryActionError::Failed(e.to_string()))?
            .ok_or(RepositoryActionError::RunNotFound(run))?;
        let trees = match execution.input.get(TREES_INPUT_KEY) {
            None => Vec::new(),
            Some(value) => match parse_run_trees(value) {
                Ok(trees) => trees,
                Err(sentence) => return Ok(Err(sentence)),
            },
        };
        // The first tree materialized into a volume, else the first named
        // (AEGIS ADR-149 C2: a tree bound by its name alone).
        let volume_of = |tree: &RunTree| {
            tree.volume_id
                .as_deref()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .map(VolumeId)
        };
        let Some(tree) = trees
            .iter()
            .find(|tree| volume_of(tree).is_some())
            .or_else(|| trees.first())
            .cloned()
        else {
            return Ok(Err(RUN_NAMES_NO_TREE.to_string()));
        };
        let volume_id = volume_of(&tree);
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        // Carbon Forge ADR-0198, Update of 2026-10-21, R3 step 1: each
        // server the run chose for, by its own name.
        let contexts =
            self.remote_tool_former_names
                .execution_contexts(ExecutionContexts::from_value(
                    execution.input.get(CONTEXTS_INPUT_KEY),
                ));
        Ok(Ok(TreeOfRun {
            run,
            acting: Self::run_acting(
                Some(person.as_str()),
                Some(execution.workflow_id.as_uuid()),
                contexts,
            ),
            person,
            tree,
            volume_id,
        }))
    }

    /// The Carbon Forge workspace the run `run` names in place of a tree
    /// (AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`, W1), read from
    /// its record in `tenant_id`, with who its own steps act for there;
    /// `None` when it names none.
    async fn workspace_of_run(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Option<(GatewayActing, String)>, RepositoryActionError> {
        let executions =
            self.workflow_execution_repo
                .as_ref()
                .ok_or(RepositoryActionError::NotConfigured(
                    "the workflow execution store",
                ))?;
        let execution = executions
            .find_by_id_for_tenant(tenant_id, ExecutionId(run))
            .await
            .map_err(|e| RepositoryActionError::Failed(e.to_string()))?
            .ok_or(RepositoryActionError::RunNotFound(run))?;
        let Some(workspace) = crate::domain::run_tree::named_workspace(&execution.input) else {
            return Ok(None);
        };
        let person = execution.initiating_user_sub.clone().unwrap_or_default();
        let contexts =
            self.remote_tool_former_names
                .execution_contexts(ExecutionContexts::from_value(
                    execution.input.get(CONTEXTS_INPUT_KEY),
                ));
        let acting = Self::run_acting(
            Some(person.as_str()),
            Some(execution.workflow_id.as_uuid()),
            contexts,
        );
        Ok(Some((acting, workspace.to_string())))
    }

    /// Carbon Forge ADR-0228 D2, D5; AEGIS ADR-147 Update
    /// `run-without-a-tree-2026-12-31` W6: an alert raised or resolved, or a
    /// heartbeat sent, in `workspace` with the run's execution token, never
    /// gated. The alert's key rides `ref`, the outcome (raised, repeated,
    /// resolved or not_open) `branch`, and Carbon Forge's whole answer
    /// `diff`. Nothing open to resolve is an outcome, not a refusal. The
    /// step's arguments name no workspace: it is the run's.
    #[allow(clippy::too_many_arguments)]
    async fn alert_step(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        acting: &GatewayActing,
        workspace: &str,
        action: &str,
        message: Option<&str>,
        answer: RepositoryActionAnswer,
    ) -> Result<RepositoryActionAnswer, RepositoryActionError> {
        let Some(arguments) = message.and_then(|m| alert_arguments(action, m)) else {
            return Ok(RepositoryActionAnswer {
                sentence: Some(ALERT_ARGUMENTS.to_string()),
                ..answer
            });
        };
        let tool = match action {
            "alert_raise" => "alerts.raise",
            "alert_resolve" => "alerts.resolve",
            _ => "alerts.heartbeat",
        };
        let text_of = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_default()
        };
        let sent = self
            .carbon_forge(
                run,
                tenant_id,
                acting,
                workspace,
                tool,
                Value::Object(arguments),
            )
            .await;
        match sent {
            Ok(answered) => {
                tracing::info!(
                    workflow_execution_id = %run,
                    tool = %tool,
                    result = %answered.get("result").cloned().unwrap_or_default(),
                    "A run called an alert tool in its workspace"
                );
                Ok(RepositoryActionAnswer {
                    git_ref: answered
                        .get("alert")
                        .map(|alert| text_of(alert, "key"))
                        .unwrap_or_default(),
                    branch: text_of(&answered, "result"),
                    diff: Some(answered.to_string()),
                    ..answer
                })
            }
            Err(e) => match step_refusal(&e) {
                Some(sentence) => Ok(RepositoryActionAnswer {
                    sentence: Some(sentence),
                    ..answer
                }),
                None => Err(RepositoryActionError::Failed(e.to_string())),
            },
        }
    }

    /// The volume the run's tree was materialized into: a tree named and not
    /// materialized has no files (AEGIS ADR-149 C2).
    fn volume_of(tree: &TreeOfRun) -> Result<VolumeId, RepositoryActionError> {
        tree.volume_id
            .ok_or_else(|| RepositoryActionError::Failed(RUN_HOLDS_NO_TREE.to_string()))
    }

    /// The run's tree volume's files.
    async fn files_of(
        &self,
        volume_id: VolumeId,
    ) -> Result<BTreeMap<String, Vec<u8>>, RepositoryActionError> {
        let root = self.root_of(volume_id).await?;
        read_volume(self.fsal.storage_provider().as_ref(), &root)
            .await
            .map_err(RepositoryActionError::Failed)
    }

    /// The mode each of `files` has in the run's tree volume.
    async fn modes_of(
        &self,
        volume_id: VolumeId,
        files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<BTreeMap<String, u32>, RepositoryActionError> {
        let root = self.root_of(volume_id).await?;
        let root = &root;
        let storage = self.fsal.storage_provider().as_ref();
        let paths: Vec<String> = files.keys().cloned().collect();
        let reads = paths.into_iter().map(|path| async move {
            match storage.stat(&format!("{root}/{path}")).await {
                Ok(held) => Ok((path, held.mode)),
                Err(e) => Err(RepositoryActionError::Failed(format!(
                    "the mode of '{path}' could not be read: {e}"
                ))),
            }
        });
        futures::stream::iter(reads)
            .buffer_unordered(TREE_READERS)
            .try_collect()
            .await
    }

    /// The root of the run's tree volume, as its storage provider names it.
    async fn root_of(&self, volume_id: VolumeId) -> Result<String, RepositoryActionError> {
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| RepositoryActionError::Failed(e.to_string()))?
            .ok_or_else(|| {
                RepositoryActionError::Failed(format!(
                    "the run's tree volume {} was not found",
                    volume_id
                ))
            })?;
        volume_root(&volume).map_err(RepositoryActionError::Failed)
    }

    /// The file `path` of the run `run`'s tree as its start materialized and
    /// verified it (AEGIS ADR-157 Update `host-state-from-the-cut-2026-12-22`,
    /// H2): read back from its volume and refused unless the run's record
    /// names it and it still hashes to that blob. Answers the run's tree and
    /// the file's bytes, or the refusal's sentence.
    pub(super) async fn verified_run_tree_file(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        path: &str,
    ) -> Result<(RunTree, Vec<u8>), String> {
        let tree = match self.tree_of_run(tenant_id, run).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Err(sentence),
            Err(e) => return Err(format!("the run's tree could not be read: {e}")),
        };
        let volume_id = Self::volume_of(&tree).map_err(|e| e.to_string())?;
        let blob = crate::domain::run_tree::tree_file_blob(&tree.tree, path)?;
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("the run's tree volume {volume_id} was not found"))?;
        let root = volume_root(&volume)?;
        let at = format!("{root}/{path}");
        let bytes = read_file(self.fsal.storage_provider().as_ref(), &at).await?;
        crate::domain::run_tree::verify_tree_file(blob, &bytes)?;
        Ok((tree.tree.clone(), bytes))
    }

    /// The arguments of a `host.checkout` of the run `run` (AEGIS ADR-157 D4,
    /// zaru ITEM-729 v14): the files of the run's tree the step's `paths`
    /// name, each read back from its volume and checked against the blob its
    /// start verified, with their modes and the digest of the set, so the
    /// host writes the cut without holding a source credential. Every file is
    /// read and checked before any is sent, and a set too large for one
    /// message comes back as the parts to send in order. `step` is
    /// the step's own `args`: `paths`, `dest` and an optional `owner`; it
    /// never carries files.
    pub(super) async fn run_tree_checkout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        step: &Value,
    ) -> Result<Vec<Value>, String> {
        use crate::domain::run_tree::{files_digest, Checkout};
        let step = step
            .as_object()
            .ok_or("host.checkout's args must be a JSON object of paths, dest and owner")?;
        if let Some(key) = step
            .keys()
            .find(|k| !["paths", "dest", "owner"].contains(&k.as_str()))
        {
            return Err(format!(
                "host.checkout takes paths, dest and owner; '{key}' is not one: its files are the run's tree's, never a step's"
            ));
        }
        let paths: Vec<String> = match step.get("paths") {
            Some(Value::Array(paths)) => paths
                .iter()
                .map(|p| p.as_str().map(str::to_string))
                .collect::<Option<_>>()
                .ok_or("host.checkout's paths must be strings")?,
            _ => return Err("host.checkout needs paths, a list of the tree's paths".to_string()),
        };
        let dest = step
            .get("dest")
            .and_then(Value::as_str)
            .ok_or("host.checkout needs dest, the directory it writes")?
            .to_string();
        let owner = step
            .get("owner")
            .and_then(Value::as_str)
            .map(str::to_string);
        let (tree, files) = self.files_to_send(tenant_id, run, &paths).await?;
        let checkout = Checkout {
            dest,
            owner,
            files_sha256: files_digest(&files),
            files,
            tree: Some(json!({
                "workspace": tree.workspace,
                "path": tree.path,
                "revision": tree.revision,
                "lane": tree.lane,
                "release": tree.release,
                "composition_hash": tree.composition_hash,
            })),
            part: None,
        };
        checkout
            .in_parts()?
            .iter()
            .map(|part| serde_json::to_value(part).map_err(|e| e.to_string()))
            .collect()
    }

    /// The files of the run `run`'s tree at `paths`, as a host is sent them,
    /// and the tree they are of: each read back from its volume and checked
    /// against the blob its start verified. Refused where they are more than
    /// is sent to a host.
    async fn files_to_send(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        paths: &[String],
    ) -> Result<(RunTree, Vec<CheckoutFile>), String> {
        let tree = match self.tree_of_run(tenant_id, run).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Err(sentence),
            Err(e) => return Err(format!("the run's tree could not be read: {e}")),
        };
        let volume_id = Self::volume_of(&tree).map_err(|e| e.to_string())?;
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("the run's tree volume {volume_id} was not found"))?;
        let root = volume_root(&volume)?;
        let mut files = Vec::new();
        let mut total = 0;
        for blob in checkout_blobs(&tree.tree, paths)? {
            let at = format!("{root}/{}", blob.path);
            let bytes = read_file(self.fsal.storage_provider().as_ref(), &at).await?;
            crate::domain::run_tree::verify_tree_file(blob, &bytes)?;
            total += bytes.len();
            if total > CHECKOUT_TREE_MAX_BYTES {
                return Err(format!(
                    "the files of the run's tree to send pass {CHECKOUT_TREE_MAX_BYTES} bytes, \
                     the most a host is sent: name fewer paths, or use a smaller tree"
                ));
            }
            files.push(CheckoutFile {
                path: blob.path.clone(),
                mode: blob.mode.clone(),
                sha256: blob.sha256.clone(),
                content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            });
        }
        Ok((tree.tree, files))
    }

    /// One of carbon-forge's own steps on the run's tree (AEGIS ADR-147 C3,
    /// C5): `tree_diff` (the run's change against the revision it started
    /// from), `tree_write` (the run's tree to a lane of its own, with
    /// `message` as its intent), `drift_report` (that lane's drift report,
    /// advice only, Update `drift-report-at-the-gate-2026-10-23`) or
    /// `tree_land` (that lane landed as one changeset, through the person's
    /// approval, the drift report shown at the gate). The answer's `branch` is
    /// the run's lane, its `git_ref` the tree's path and its `commit_sha` the
    /// landed changeset; a refusal answers its sentence.
    pub(super) async fn run_tree_action(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        action: &str,
        message: Option<&str>,
    ) -> Result<RepositoryActionAnswer, RepositoryActionError> {
        let alert = matches!(action, "alert_raise" | "alert_resolve" | "alert_heartbeat");
        let tree = match self.tree_of_run(tenant_id, run).await? {
            Ok(tree) => tree,
            // AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W1, W6: an
            // alert step of a run that names a workspace and no tree goes to
            // that workspace.
            Err(sentence) if alert => {
                let named = self.workspace_of_run(tenant_id, run).await?;
                let Some((acting, workspace)) = named else {
                    return Ok(RepositoryActionAnswer::refused(format!(
                        "{sentence} {ALERTS_NAME_A_WORKSPACE}"
                    )));
                };
                let answer = RepositoryActionAnswer::default();
                return self
                    .alert_step(tenant_id, run, &acting, &workspace, action, message, answer)
                    .await;
            }
            Err(sentence) => return Ok(RepositoryActionAnswer::refused(sentence)),
        };
        let answer = RepositoryActionAnswer {
            branch: tree.tree.lane_of_run(run),
            git_ref: tree.tree.path.clone(),
            ..RepositoryActionAnswer::default()
        };
        let refused_or_failed =
            |e: SealSessionError, answer: RepositoryActionAnswer| match step_refusal(&e) {
                Some(sentence) => Ok(RepositoryActionAnswer {
                    sentence: Some(sentence),
                    ..answer
                }),
                None => Err(RepositoryActionError::Failed(e.to_string())),
            };
        if matches!(action, "tree_diff" | "tree_write") && tree.volume_id.is_none() {
            return Ok(RepositoryActionAnswer {
                sentence: Some(RUN_HOLDS_NO_TREE.to_string()),
                ..answer
            });
        }
        let string_of =
            |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
        match action {
            "tree_diff" => match self.tree_diff(tenant_id, &tree).await? {
                Ok(diff) if diff.len() > TREE_DIFF_MAX_BYTES => Ok(RepositoryActionAnswer {
                    sentence: Some(TREE_DIFF_TOO_LARGE.to_string()),
                    ..answer
                }),
                Ok(diff) => Ok(RepositoryActionAnswer {
                    diff: Some(diff),
                    ..answer
                }),
                Err(e) => refused_or_failed(e, answer),
            },
            "tree_write" => {
                let message = message
                    .filter(|m| !m.trim().is_empty())
                    .ok_or(RepositoryActionError::NoMessage)?;
                match self.tree_write(tenant_id, &tree, message).await? {
                    Ok(None) => Ok(answer),
                    Ok(Some(sentence)) => Ok(RepositoryActionAnswer {
                        sentence: Some(sentence),
                        ..answer
                    }),
                    Err(e) => refused_or_failed(e, answer),
                }
            }
            // AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`: the
            // lane's drift report, advice and never a refusal: its hash rides
            // `commit_sha`, its counts by class `branch` and the whole report
            // `diff`; a refusal or a failure rides `sentence`, and the run
            // goes on either way.
            "drift_report" => Ok(match self.drift_report(tenant_id, &tree).await {
                Ok(report) => drift_step_answer(&report, answer),
                Err(sentence) => RepositoryActionAnswer {
                    branch: String::new(),
                    sentence: Some(sentence),
                    ..answer
                },
            }),
            // AEGIS ADR-149 C1: the landed run becomes a cut, named by the
            // state's `cut` (the step's message) or `forge-<execution id>`;
            // the cut rides `git_ref` and its snapshot `commit_sha`.
            "tree_cut" => {
                let name = message
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{CUT_NAME_DEFAULT_PREFIX}{run}"));
                match self.tree_cut(tenant_id, &tree, &name).await {
                    Ok(cut) => Ok(RepositoryActionAnswer {
                        commit_sha: string_of(&cut, "snapshot_id"),
                        git_ref: string_of(&cut, "cut").unwrap_or(name),
                        ..answer
                    }),
                    Err(e) => refused_or_failed(e, answer),
                }
            }
            // AEGIS ADR-149 C2: the cut rendered into the tree's git archive
            // and tagged; its commit rides `commit_sha`, its tag `git_ref`,
            // its snapshot `branch`, and the render's own answer `diff`.
            "archive_render" => {
                let cut = message
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .ok_or(RepositoryActionError::NoMessage)?;
                match self.archive_render(tenant_id, &tree, cut).await {
                    Ok(rendered) => Ok(RepositoryActionAnswer {
                        commit_sha: string_of(&rendered, "commit_sha1"),
                        branch: string_of(&rendered, "snapshot_id").unwrap_or_default(),
                        git_ref: rendered
                            .get("tag")
                            .and_then(|tag| string_of(tag, "name"))
                            .unwrap_or_default(),
                        diff: Some(rendered.to_string()),
                        ..answer
                    }),
                    Err(e) => refused_or_failed(e, answer),
                }
            }
            // AEGIS ADR-149 C2: the archive's push, a crossing of the
            // boundary, after the person's approval; its job rides
            // `commit_sha`, its remote `git_ref`, whether it queued `branch`.
            "archive_push" => {
                let execution_id = ExecutionId(run);
                // ITEM-370: what is sent and where, for the person to read.
                let arguments = match self.archive_at_gate(tenant_id, &tree).await {
                    Ok(shown) => shown,
                    Err(e) => return refused_or_failed(e, answer),
                };
                let pushed = match self
                    .land_at_gate(
                        tenant_id,
                        execution_id,
                        &tree.person,
                        ARCHIVE_PUSH_TOOL,
                        arguments.clone(),
                        || {
                            self.archive_push_for_interpreter(
                                tenant_id,
                                execution_id,
                                &tree.person,
                                &arguments,
                            )
                        },
                    )
                    .await?
                {
                    GatedLanding::Landed(pushed) => pushed,
                    GatedLanding::NotApproved(sentence) => {
                        return Ok(RepositoryActionAnswer {
                            sentence: Some(sentence),
                            ..answer
                        })
                    }
                };
                let queued = pushed.get("queued").and_then(Value::as_bool);
                Ok(RepositoryActionAnswer {
                    commit_sha: string_of(&pushed, "job_id"),
                    git_ref: string_of(&pushed, "remote").unwrap_or_default(),
                    branch: match queued {
                        Some(true) => "queued".to_string(),
                        Some(false) => "not queued".to_string(),
                        None => String::new(),
                    },
                    diff: pushed
                        .get("sentence")
                        .is_none()
                        .then(|| pushed.to_string()),
                    sentence: string_of(&pushed, "sentence"),
                })
            }
            // AEGIS ADR-149 C2: the deploy run on the remote waited for; see
            // [`DeployWait`] for how its arguments ride `message`.
            "archive_deploy_wait" => {
                let message = message
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .ok_or(RepositoryActionError::NoMessage)?;
                let Some(wait) = DeployWait::of_message(message) else {
                    return Ok(RepositoryActionAnswer {
                        sentence: Some(DEPLOY_WAIT_ARGUMENTS.to_string()),
                        ..answer
                    });
                };
                match self.archive_deploy_wait(tenant_id, &tree, &wait).await {
                    Ok((status, verdict)) => Ok(verdict.answer(&wait, &status)),
                    Err(e) => refused_or_failed(e, answer),
                }
            }
            // Carbon Forge ADR-0228 D2, D5: an alert raised or resolved, or a
            // heartbeat sent, in the workspace of the run's tree
            // ([`Self::alert_step`]).
            "alert_raise" | "alert_resolve" | "alert_heartbeat" => {
                self.alert_step(
                    tenant_id,
                    run,
                    &tree.acting,
                    &tree.tree.workspace,
                    action,
                    message,
                    answer,
                )
                .await
            }
            "tree_land" => {
                let message = message
                    .filter(|m| !m.trim().is_empty())
                    .ok_or(RepositoryActionError::NoMessage)?;
                let execution_id = ExecutionId(run);
                // AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`:
                // the person reads the lane's drift at the gate, before it
                // replays onto the trunk; a refused or failed read is shown
                // as its sentence and never refuses the landing.
                let drift = match self.drift_report(tenant_id, &tree).await {
                    Ok(report) => drift_at_gate(&report),
                    Err(sentence) => json!({ "sentence": sentence }),
                };
                // ITEM-370: the lane as it stands, for the person to read, and
                // its composition, the only one the landing lands.
                let mut arguments = match self.lane_at_gate(tenant_id, &tree).await {
                    Ok(shown) => shown,
                    Err(e) => return refused_or_failed(e, answer),
                };
                arguments["intent"] = json!(message);
                arguments["drift"] = drift;
                let landed = match self
                    .land_at_gate(
                        tenant_id,
                        execution_id,
                        &tree.person,
                        TREE_LAND_TOOL,
                        arguments.clone(),
                        || {
                            self.tree_land_for_interpreter(
                                tenant_id,
                                execution_id,
                                &tree.person,
                                &arguments,
                            )
                        },
                    )
                    .await?
                {
                    GatedLanding::Landed(landed) => landed,
                    GatedLanding::NotApproved(sentence) => {
                        return Ok(RepositoryActionAnswer {
                            sentence: Some(sentence),
                            ..answer
                        })
                    }
                };
                Ok(RepositoryActionAnswer {
                    commit_sha: landed
                        .get("changeset_id")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    sentence: landed
                        .get("sentence")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    ..answer
                })
            }
            other => Ok(RepositoryActionAnswer {
                sentence: Some(format!(
                    "unknown tree action '{other}': expected tree_diff, tree_write, drift_report, tree_land, tree_cut, archive_render, archive_push, archive_deploy_wait, alert_raise, alert_resolve or alert_heartbeat"
                )),
                ..answer
            }),
        }
    }

    /// The run's change against its revision, as unified diffs of each file
    /// added, changed or removed, in path order, a changed mode named before
    /// its file's lines.
    async fn tree_diff(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
    ) -> Result<Result<String, SealSessionError>, RepositoryActionError> {
        let manifest = match self
            .tree_manifest(tree.run, tenant_id, &tree.acting, &tree.tree, false)
            .await
        {
            Ok(manifest) => manifest,
            Err(e) => return Ok(Err(e)),
        };
        let mut files = self.files_of(Self::volume_of(tree)?).await?;
        files.retain(|path, _| !inside_a_link(&manifest, path));
        // A link's copy holding what the start wrote is the link's (L2).
        let copies = link_copies(&manifest, &tree.tree, &files);
        files.retain(|path, _| !copies.contains(path));
        let modes = self.modes_of(Self::volume_of(tree)?, &files).await?;
        let started = started_files(&tree.tree);
        let before: BTreeMap<&str, &ManifestEntry> = manifest
            .iter()
            .filter(|e| e.is_file())
            .map(|e| (e.path.as_str(), e))
            .collect();
        let mut paths: Vec<&str> = files.keys().map(String::as_str).collect();
        paths.extend(before.keys().filter(|p| !files.contains_key(**p)));
        paths.sort_unstable();
        paths.dedup();
        let mut diff = String::new();
        for path in paths {
            let after = files.get(path);
            let entry = before.get(path).copied();
            let mode = modes
                .get(path)
                .map(|held| git_mode_left(entry, started.get(path).copied(), *held));
            diff.push_str(&mode_diff(
                path,
                entry.map(|e| e.mode.as_str()),
                mode.as_deref(),
            ));
            let old = entry.and_then(|e| e.sha256.as_deref());
            if let (Some(after), Some(old)) = (after, old) {
                if sha256_hex(after) == old {
                    continue;
                }
            }
            let old_bytes = match old {
                Some(sha) => match self
                    .blob_bytes(
                        tree.run,
                        tenant_id,
                        &tree.acting,
                        &tree.tree.workspace,
                        sha,
                        &LimitedTurn::default(),
                    )
                    .await
                {
                    Ok(bytes) => Some(bytes),
                    Err(e) => return Ok(Err(e)),
                },
                None => None,
            };
            diff.push_str(&unified_diff(&FileChange {
                path,
                before: old_bytes.as_deref(),
                after: after.map(Vec::as_slice),
            }));
            if diff.len() > TREE_DIFF_MAX_BYTES {
                break;
            }
        }
        Ok(Ok(diff))
    }

    /// The run's tree written to its own lane (AEGIS ADR-147 C5): each file
    /// added or changed stored as a blob, the lane made, and the tree's full
    /// list of entries put on it, each file with the mode the run left it
    /// ([`git_mode_left`]), with `message` as the intent; the trunk is
    /// not written. `Some` of a refusal's sentence when nothing changed, and
    /// for a run on a release.
    async fn tree_write(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
        message: &str,
    ) -> Result<Result<Option<String>, SealSessionError>, RepositoryActionError> {
        if let Some(release) = tree.tree.release {
            return Ok(Ok(Some(release_not_written(release))));
        }
        let manifest = match self
            .tree_manifest(tree.run, tenant_id, &tree.acting, &tree.tree, false)
            .await
        {
            Ok(manifest) => manifest,
            Err(e) => return Ok(Err(e)),
        };
        // A submodule's files are its own tree's: the write keeps the link
        // as the revision has it and never names a path inside it (Carbon
        // SCM R3.13).
        let mut files = self.files_of(Self::volume_of(tree)?).await?;
        files.retain(|path, _| !inside_a_link(&manifest, path));
        // A link's dereferenced copy is the link's, kept as the revision
        // has it; a run that changed one is refused (AEGIS ADR-147 Update
        // `tree-modes-and-links-2026-12-22`, L2).
        let copies = link_copies(&manifest, &tree.tree, &files);
        files.retain(|path, _| !copies.contains(path));
        if let Some(path) = files.keys().find(|path| at_a_symlink(&manifest, path)) {
            return Ok(Ok(Some(link_changed(path))));
        }
        let modes = self.modes_of(Self::volume_of(tree)?, &files).await?;
        let started = started_files(&tree.tree);
        let by_path: BTreeMap<&str, &ManifestEntry> =
            manifest.iter().map(|e| (e.path.as_str(), e)).collect();
        let mut entries: BTreeMap<String, Value> = BTreeMap::new();
        let mut changed = false;
        for (path, bytes) in &files {
            let sha = sha256_hex(bytes);
            let entry = by_path.get(path.as_str()).copied().filter(|e| e.is_file());
            let held = modes.get(path).copied().unwrap_or(REGULAR_FILE_MODE);
            let mode = git_mode_left(entry, started.get(path.as_str()).copied(), held);
            changed |= entry.is_some_and(|e| e.mode != mode);
            if entry.and_then(|e| e.sha256.as_deref()) != Some(sha.as_str()) {
                changed = true;
                if let Err(e) = self
                    .put_blob(
                        tree.run,
                        tenant_id,
                        &tree.acting,
                        &tree.tree.workspace,
                        &sha,
                        bytes,
                    )
                    .await
                {
                    return Ok(Err(e));
                }
            }
            entries.insert(
                path.clone(),
                json!({ "path": path, "mode": mode, "sha256": sha }),
            );
        }
        for entry in &manifest {
            if entries.contains_key(&entry.path) {
                continue;
            }
            if entry.is_file() {
                // A file the run removed.
                changed = true;
            } else {
                entries.insert(entry.path.clone(), entry.put_entry(None));
            }
        }
        if !changed {
            return Ok(Ok(Some(NOTHING_TO_WRITE.to_string())));
        }
        let lane = tree.tree.lane_of_run(tree.run);
        // NN ADR-0193 L7, ADR-147 Update `execution-token-2026-10-17` X5:
        // lanes.create names the run's lane's owner, its person, the Carbon
        // Forge user its execution token acts as. A lane the run's start
        // named (AEGIS ADR-149 C2) is the person's and already open: the
        // write goes onto it and nothing is created.
        if tree.tree.lane.is_none() {
            let mut create = json!({ "label": lane });
            if let Some(owner) = self.run_lane_owner(tenant_id, tree).await {
                create["owner"] = json!(owner);
            }
            if let Err(e) = self
                .carbon_forge(
                    tree.run,
                    tenant_id,
                    &tree.acting,
                    &tree.tree.workspace,
                    "lanes.create",
                    create,
                )
                .await
            {
                // A lane a write of this run made already is written to again.
                if remote_tool_error(&e).is_none() {
                    return Ok(Err(e));
                }
            }
        }
        let put = self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "trees.put",
                json!({
                    "path": tree.tree.path,
                    "entries": entries.into_values().collect::<Vec<_>>(),
                    "intent": message,
                    "lane": lane,
                }),
            )
            .await;
        Ok(put.map(|written| {
            let sequence = written.get("sequence").cloned().unwrap_or_default();
            tracing::info!(
                workflow_execution_id = %tree.run,
                lane = %lane,
                tree = %tree.tree.path,
                sequence = %sequence,
                "A run's tree was written to its lane"
            );
            None
        }))
    }

    /// The landing itself, for the workflow execution `execution_id`'s own
    /// step and its person `person` only (AEGIS ADR-147 C5): what
    /// `aegis.tree.land` runs once the person approved. Lands the run's own
    /// lane with the stored call's intent as one changeset and answers its
    /// id; Carbon Forge's refusal (a conflict with the trunk among them) is
    /// answered in its own words under `sentence`, nothing landed.
    pub(super) async fn tree_land_for_interpreter(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        person: &str,
        arguments: &Value,
    ) -> Result<Value, SealSessionError> {
        let not_the_workflows =
            || SealSessionError::InvalidArguments(TREE_LAND_IS_THE_WORKFLOWS.to_string());
        let tree = match self.tree_of_run(tenant_id, execution_id.0).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Ok(json!({ "sentence": sentence })),
            Err(RepositoryActionError::RunNotFound(_)) => return Err(not_the_workflows()),
            Err(e) => return Err(SealSessionError::InternalError(e.to_string())),
        };
        if tree.person.is_empty() || tree.person != person {
            return Err(not_the_workflows());
        }
        let intent = arguments
            .get("intent")
            .and_then(Value::as_str)
            .filter(|intent| !intent.trim().is_empty())
            .ok_or_else(|| {
                SealSessionError::InvalidArguments("a landing needs its intent".to_string())
            })?;
        let lane = tree.tree.lane_of_run(tree.run);
        let mut land = json!({ "label": lane, "intent": intent, "dry_run": false });
        // ITEM-370: the composition its person read; Carbon Forge refuses the
        // lane when it changed since.
        if let Some(shown) = arguments.get("composition_hash") {
            land["expected_composition_hash"] = shown.clone();
        }
        match self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "lanes.land",
                land,
            )
            .await
        {
            Ok(landed) => {
                let changeset_id = landed.get("changeset_id").cloned().unwrap_or_default();
                tracing::info!(
                    workflow_execution_id = %tree.run,
                    lane = %lane,
                    tree = %tree.tree.path,
                    changeset_id = %changeset_id,
                    "A run's lane was landed"
                );
                Ok(json!({
                    "changeset_id": changeset_id,
                    "lane": lane,
                    "tree": tree.tree.path,
                }))
            }
            Err(e) => match step_refusal(&e) {
                Some(sentence) => Ok(json!({ "sentence": sentence, "lane": lane })),
                None => Err(e),
            },
        }
    }
}

impl ToolInvocationService {
    /// What landing the run's lane lands, as its person reads it (ITEM-370):
    /// the lane, who made it, its patches and files, and its composition.
    /// Carbon Forge names no author of a single patch.
    async fn lane_at_gate(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
    ) -> Result<Value, SealSessionError> {
        let label = tree.tree.lane_of_run(tree.run);
        let lane = self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "lanes.get",
                json!({ "label": label }),
            )
            .await?;
        let composition = lane
            .get("composition_hash")
            .and_then(Value::as_str)
            .filter(|hash| !hash.is_empty())
            .ok_or_else(|| {
                SealSessionError::InternalError(format!(
                    "Carbon Forge's lanes.get of the lane '{label}' answered no composition_hash"
                ))
            })?;
        let person = self.run_lane_owner(tenant_id, tree).await;
        let (patches, files) = lane_changes(&lane);
        Ok(json!({
            "tree": tree.tree.path,
            "lane": label,
            "made_by": maker(lane.get("created_by"), person.as_deref()),
            "patches": patches,
            "files": files,
            "composition_hash": composition,
        }))
    }

    /// What pushing the archive of the run's tree sends, as its person reads
    /// it (ITEM-370): the newest cut the archive holds, its commit, the
    /// remote, and what goes there. Carbon Forge's push names no commit: it
    /// sends the archive's `main` and tags as they then are.
    async fn archive_at_gate(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
    ) -> Result<Value, SealSessionError> {
        let read = |tool: &'static str, args: Value| {
            self.carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                tool,
                args,
            )
        };
        let path = &tree.tree.path;
        let cuts = read("cuts.list", json!({ "limit": CUTS_READ_AT_GATE })).await?;
        let mut held = None;
        let mut refused = None;
        for cut in cuts
            .get("cuts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = cut.get("name").and_then(Value::as_str).unwrap_or_default();
            match read(
                "archives.deploy_status",
                json!({ "tree": path, "cut": name }),
            )
            .await
            {
                Ok(status) => {
                    held = Some((name, cut, status));
                    break;
                }
                // The archive does not hold this cut, or has no remote: the
                // next one is asked, and the first refusal is the answer
                // when none is held.
                Err(e) if step_refusal(&e).is_some() => {
                    refused.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        let Some((name, cut, status)) = held else {
            return Err(refused.unwrap_or_else(|| {
                SealSessionError::InternalError(format!(
                    "Carbon Forge answered no cut the archive of '{path}' could hold"
                ))
            }));
        };
        let of = |at: &str| status.pointer(at).and_then(Value::as_str);
        let (Some(commit), Some(remote)) = (of("/commit_id"), of("/remote")) else {
            return Err(SealSessionError::InternalError(format!(
                "Carbon Forge's archives.deploy_status of the cut '{name}' named no commit or no remote"
            )));
        };
        let entry = read("trees.get", json!({ "path_or_id": path, "limit": 1 })).await?;
        let lanes = entry
            .pointer("/archive_remote/lanes")
            .and_then(Value::as_str)
            .unwrap_or("off");
        let mut sends = format!("main at {commit}, and the tag of every cut the archive holds");
        if lanes != "off" {
            sends.push_str("; also the open lanes, as branches, as they are when it runs");
        }
        let person = self.run_lane_owner(tenant_id, tree).await;
        Ok(json!({
            "tree": path,
            "cut": name,
            "cut_made": cut.get("created_at").cloned().unwrap_or_default(),
            "made_by": maker(cut.get("created_by"), person.as_deref()),
            "commit": commit,
            "remote": remote,
            "remote_has": of("/push_job/pushed_sha").unwrap_or("nothing this archive has pushed"),
            "sends": sends,
        }))
    }

    /// The drift report of the run's lane on the run's tree (Carbon Forge
    /// ADR-0207, AEGIS ADR-147 Update `drift-report-at-the-gate-2026-10-23`):
    /// `symbols.drift` through the run's own execution token, as the
    /// landing calls `lanes.land`. Answers Carbon Forge's report, or the
    /// sentence of its refusal or of the call's failure: never an error,
    /// since the report advises and never ends the run.
    async fn drift_report(&self, tenant_id: &TenantId, tree: &TreeOfRun) -> Result<Value, String> {
        let lane = tree.tree.lane_of_run(tree.run);
        match self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                DRIFT_TOOL,
                json!({ "lane": lane, "tree": tree.tree.path }),
            )
            .await
        {
            Ok(report) => {
                tracing::info!(
                    workflow_execution_id = %tree.run,
                    lane = %lane,
                    tree = %tree.tree.path,
                    report_sha256 = %report.get("report_sha256").cloned().unwrap_or_default(),
                    counts = %drift_counts_line(&report),
                    "A run's lane's drift report was read"
                );
                Ok(report)
            }
            Err(e) => {
                let sentence = step_refusal(&e).unwrap_or_else(|| e.to_string());
                tracing::warn!(
                    workflow_execution_id = %tree.run,
                    lane = %lane,
                    tree = %tree.tree.path,
                    sentence = %sentence,
                    "A run's lane's drift report was not read; the run goes on"
                );
                Err(sentence)
            }
        }
    }

    /// The cut of the run's tree's workspace (AEGIS ADR-149 C1): a snapshot
    /// of its every entity's current revision, named `name`. Answers
    /// Carbon Forge's own answer, the snapshot's header and its `cut`.
    async fn tree_cut(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
        name: &str,
    ) -> Result<Value, SealSessionError> {
        let cut = self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "snapshots.cut",
                json!({ "name": name }),
            )
            .await?;
        tracing::info!(
            workflow_execution_id = %tree.run,
            tree = %tree.tree.path,
            cut = %name,
            snapshot_id = %cut.get("snapshot_id").cloned().unwrap_or_default(),
            "A run's workspace was cut"
        );
        Ok(cut)
    }

    /// The render of the cut `cut` of the run's tree into its git archive
    /// (AEGIS ADR-149 C2): the cut's revision rendered, main moved to it
    /// fast-forward only and tagged `nn/<cut>`. Answers Carbon Forge's own
    /// answer.
    async fn archive_render(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
        cut: &str,
    ) -> Result<Value, SealSessionError> {
        let rendered = self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "archives.render",
                json!({ "tree": tree.tree.path, "cut": cut }),
            )
            .await?;
        tracing::info!(
            workflow_execution_id = %tree.run,
            tree = %tree.tree.path,
            cut = %cut,
            commit_sha1 = %rendered.get("commit_sha1").cloned().unwrap_or_default(),
            "A run's cut was rendered into its tree's git archive"
        );
        // AEGIS ADR-174 D6, Update of 2026-12-22: the archive commit is kept
        // for the run, so a build host pushing the run's images tags them
        // with it.
        if let (Some(renders), Some(commit)) = (
            self.run_archive_renders.as_ref(),
            rendered.get("commit_sha1").and_then(Value::as_str),
        ) {
            if let Err(e) = renders
                .record(tenant_id, tree.run, &tree.tree.path, cut, commit)
                .await
            {
                tracing::warn!(
                    workflow_execution_id = %tree.run,
                    error = %e,
                    "a run's archive commit was not recorded; its images are pushed by digest alone"
                );
            }
        }
        Ok(rendered)
    }

    /// Keep each run's archive commit in `renders` when its `archive_render`
    /// step renders its cut (AEGIS ADR-174 D6, Update of 2026-12-22).
    pub fn with_run_archive_renders(
        mut self,
        renders: std::sync::Arc<dyn crate::domain::publish_binding::RunArchiveRenders>,
    ) -> Self {
        self.run_archive_renders = Some(renders);
        self
    }

    /// The wait for the deploy runs on the remote of the pushed cut (AEGIS
    /// ADR-149 C2): `archives.deploy_status` of the tree and the cut read
    /// every [`DEPLOY_POLL`] until every run of the tag's commit has a
    /// conclusion and no workflow is missing, a run failed with every run
    /// concluded, no run appeared within `no_run_grace_seconds` and none is
    /// missing, or `timeout_seconds` passed. Answers the last read and its verdict.
    async fn archive_deploy_wait(
        &self,
        tenant_id: &TenantId,
        tree: &TreeOfRun,
        wait: &DeployWait,
    ) -> Result<(Value, DeployVerdict), SealSessionError> {
        let started = tokio::time::Instant::now();
        loop {
            let status = self
                .carbon_forge(
                    tree.run,
                    tenant_id,
                    &tree.acting,
                    &tree.tree.workspace,
                    "archives.deploy_status",
                    json!({ "tree": tree.tree.path, "cut": wait.cut }),
                )
                .await?;
            if let Some(verdict) = deploy_verdict(&status, started.elapsed().as_secs(), wait) {
                tracing::info!(
                    workflow_execution_id = %tree.run,
                    tree = %tree.tree.path,
                    cut = %wait.cut,
                    verdict = ?verdict,
                    "A run's deploy on the remote was waited for"
                );
                return Ok((status, verdict));
            }
            tokio::time::sleep(DEPLOY_POLL).await;
        }
    }

    /// The push itself, for the workflow execution `execution_id`'s own step
    /// and its person `person` only (AEGIS ADR-149 C2): what
    /// `aegis.archive.push` runs once the person approved. Queues the push
    /// of the run's tree's git archive to its remote and answers the job;
    /// Carbon Forge's refusal (no remote, no rendered cut, a role short of
    /// the workspace's admin) is answered in its own words under
    /// `sentence`, nothing queued.
    pub(super) async fn archive_push_for_interpreter(
        &self,
        tenant_id: &TenantId,
        execution_id: ExecutionId,
        person: &str,
        arguments: &Value,
    ) -> Result<Value, SealSessionError> {
        let not_the_workflows =
            || SealSessionError::InvalidArguments(ARCHIVE_PUSH_IS_THE_WORKFLOWS.to_string());
        let tree = match self.tree_of_run(tenant_id, execution_id.0).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Ok(json!({ "sentence": sentence })),
            Err(RepositoryActionError::RunNotFound(_)) => return Err(not_the_workflows()),
            Err(e) => return Err(SealSessionError::InternalError(e.to_string())),
        };
        if tree.person.is_empty() || tree.person != person {
            return Err(not_the_workflows());
        }
        if arguments.get("tree").and_then(Value::as_str) != Some(tree.tree.path.as_str()) {
            return Err(not_the_workflows());
        }
        // ITEM-370: only what the card showed is sent. A call stored before
        // cards showed it names no commit and is sent as before.
        if arguments.get("commit").is_some() {
            let refusal = match self.archive_at_gate(tenant_id, &tree).await {
                Ok(now) if PUSH_HELD.iter().all(|k| now.get(k) == arguments.get(k)) => None,
                Ok(_) => Some(CHANGED_SINCE_APPROVED.to_string()),
                Err(e) => Some(step_refusal(&e).ok_or(e)?),
            };
            if let Some(sentence) = refusal {
                return Ok(json!({ "sentence": sentence, "tree": tree.tree.path }));
            }
        }
        match self
            .carbon_forge(
                tree.run,
                tenant_id,
                &tree.acting,
                &tree.tree.workspace,
                "archives.push",
                json!({ "tree": tree.tree.path }),
            )
            .await
        {
            Ok(pushed) => {
                tracing::info!(
                    workflow_execution_id = %tree.run,
                    tree = %tree.tree.path,
                    job_id = %pushed.get("job_id").cloned().unwrap_or_default(),
                    queued = %pushed.get("queued").cloned().unwrap_or_default(),
                    "A run's tree's git archive push was queued"
                );
                Ok(pushed)
            }
            Err(e) => match step_refusal(&e) {
                Some(sentence) => Ok(json!({ "sentence": sentence, "tree": tree.tree.path })),
                None => Err(e),
            },
        }
    }
}

/// What a run's mint needs from Carbon Forge's grounding of the run's
/// workspace: its instance, the workspace's id and the person's user id.
fn grounded_ids(ground: &Value) -> Option<(String, String, String)> {
    let id = |value: &Value| value.as_str().map(str::to_string);
    Some((
        id(&ground["instance"]["id"])?,
        id(&ground["you"]["currentWorkspace"]["id"])?,
        id(&ground["you"]["userId"])?,
    ))
}

impl ToolInvocationService {
    /// Carbon Forge ADR-0222 D3, D5: the SEAL mint attestation of the run
    /// `run` of `workflow` on `tree`, signed with this node's SEAL key and
    /// addressed to the origin the tree server's grounding `ground` names.
    ///
    /// A run checking `candidate` is attested by the candidate, with no lane
    /// or composition (ADR-167 D12, Update of 2026-12-21).
    ///
    /// `None`, and the run is minted for without one, when:
    /// - this node holds no SEAL key for it;
    /// - the run checks no candidate and is not pinned to a lane's
    ///   composition: a run on a trunk revision works on a lane of its own
    ///   that does not exist yet, so there is no composition to attest.
    ///   With `alerts`, the run's workflow names an alert tool, and such a
    ///   run is attested by its tree and its own lane with no composition,
    ///   so that Carbon Forge takes its alert; it approves nothing (AEGIS
    ///   ADR-147 Update `run-without-a-tree-2026-12-31`, W5);
    /// - the grounding names no `origin`, so the attestation has no
    ///   audience. This is logged once per process, not per run.
    #[allow(clippy::too_many_arguments)]
    async fn mint_attestation(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        tree: &RunTree,
        candidate: Option<&str>,
        alerts: bool,
        ground: &Value,
    ) -> Result<Option<String>, RunTreeError> {
        let (lane, composition_hash) = match (candidate, &tree.lane, &tree.composition_hash) {
            (Some(_), _, _) => (None, None),
            (None, Some(lane), Some(composition_hash)) => {
                (Some(lane.clone()), Some(composition_hash.clone()))
            }
            (None, None, _) if alerts => (Some(tree.lane_of_run(run)), None),
            (None, _, _) => return Ok(None),
        };
        self.sign_attestation(
            tenant_id,
            run,
            workflow,
            Some(tree.path.as_str()),
            lane,
            composition_hash,
            candidate,
            ground,
        )
        .await
    }

    /// The SEAL mint attestation of the run `run` of `workflow`, naming
    /// `tree`, `lane`, `composition_hash` and `candidate` as given, signed
    /// with this node's SEAL key and addressed to the origin the grounding
    /// `ground` names. A run that names a workspace and no tree names none of
    /// the four (AEGIS ADR-147 Update `run-without-a-tree-2026-12-31`, W4).
    /// `None` when this node holds no SEAL key for it, or the grounding
    /// names no `origin`.
    #[allow(clippy::too_many_arguments)]
    async fn sign_attestation(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        tree: Option<&str>,
        lane: Option<String>,
        composition_hash: Option<String>,
        candidate: Option<&str>,
        ground: &Value,
    ) -> Result<Option<String>, RunTreeError> {
        let Some(issuer) = &self.mint_attestation_issuer else {
            return Ok(None);
        };
        let Some(origin) = ground
            .get("origin")
            .and_then(Value::as_str)
            .filter(|origin| !origin.is_empty())
        else {
            if !self
                .unattested_server_logged
                .swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                tracing::warn!(
                    server = self.run_tree_server().unwrap_or_default(),
                    "The tree server's grounding names no origin, so its runs are minted for \
                     without a SEAL mint attestation and satisfy no gate"
                );
            }
            return Ok(None);
        };
        let mut claims = crate::application::ports::MintAttestationClaims {
            iss: None,
            aud: origin.to_string(),
            iat: None,
            exp: None,
            jti: uuid::Uuid::new_v4().to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            exec_id: run.to_string(),
            workflow_id: workflow.id.clone(),
            workflow_version: workflow.version.clone(),
            tree: tree.map(str::to_string),
            lane,
            composition_hash,
            candidate: candidate.map(str::to_string),
            pipeline_run: None,
        };
        issuer
            .sign_mint_attestation(&mut claims)
            .await
            .map(Some)
            .map_err(|e| {
                RunTreeError::Failed(format!("signing the run's mint attestation failed: {e}"))
            })
    }

    /// The origin of the Carbon Forge deployment the run tree server is
    /// (`spec.trees.origin`, by default `https://carbonforge.dev`): where a
    /// workload-started run's token is granted, and the audience of its
    /// attestation (AEGIS ADR-147 Update `issuer-mint-2026-12-22`). Only an
    /// `https` origin, or `http` to this host, is used: the attestation is
    /// the grant's only credential.
    fn tree_origin(&self) -> Result<String, RunTreeError> {
        let configured = self
            .tree_origin
            .as_deref()
            .unwrap_or(crate::domain::workload_identity::CARBON_FORGE_ISSUER);
        let refused = || {
            RunTreeError::Refused(format!(
                "spec.trees.origin is '{configured}', which is not the https origin of a Carbon Forge deployment."
            ))
        };
        let url = url::Url::parse(configured).map_err(|_| refused())?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        let secure = url.scheme() == "https" || (url.scheme() == "http" && loopback);
        if !secure || url.path() != "/" || url.query().is_some() {
            return Err(refused());
        }
        Ok(url.origin().ascii_serialization())
    }

    /// The SEAL mint attestation a workload-started run's grant asserts
    /// (Carbon Forge ADR-0222 D3 and its Update `issuer-mint-2026-12-22`):
    /// addressed to the tree server's origin, naming the pipeline run Carbon
    /// Forge dispatched, and naming a lane run by the lane and composition
    /// it was dispatched at, a candidate run by its candidate, and any other
    /// run by its own lane with no composition.
    async fn issuer_assertion(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        dispatch: &PipelineDispatch,
        tree: &RunTree,
        candidate: Option<&str>,
    ) -> Result<String, RunTreeError> {
        let Some(issuer) = &self.mint_attestation_issuer else {
            return Err(RunTreeError::Refused(NO_ISSUER_KEY.to_string()));
        };
        let (lane, composition_hash) = match (candidate, &tree.lane) {
            (Some(_), _) => (None, None),
            (None, Some(lane)) => (Some(lane.clone()), tree.composition_hash.clone()),
            (None, None) => (Some(tree.lane_of_run(run)), None),
        };
        let mut claims = crate::application::ports::MintAttestationClaims {
            iss: None,
            aud: self.tree_origin()?,
            iat: None,
            exp: None,
            jti: uuid::Uuid::new_v4().to_string(),
            tenant_id: tenant_id.as_str().to_string(),
            exec_id: run.to_string(),
            workflow_id: workflow.id.clone(),
            workflow_version: workflow.version.clone(),
            tree: Some(tree.path.clone()),
            lane,
            composition_hash,
            candidate: candidate.map(str::to_string),
            pipeline_run: Some(dispatch.run_id.clone()),
        };
        let signed = issuer.sign_mint_attestation(&mut claims).await;
        signed.map_err(|e| {
            RunTreeError::Failed(format!("signing the run's mint attestation failed: {e}"))
        })
    }

    /// A workload-started run's token from Carbon Forge ([`Self::ask_grant`]).
    /// A grant Carbon Forge limits, naming the seconds to wait, granted
    /// nothing and did not use its assertion up: it waits that long and is
    /// sent again as it was, for [`ISSUER_GRANT_LIMITED_MAX`] at most. The
    /// run waits here because its start may have been answered already, and
    /// then nobody starts it again. No other failure is tried again here.
    async fn issuer_grant(
        &self,
        run: uuid::Uuid,
        workspace: &str,
        assertion: &str,
        scope: &[String],
    ) -> Result<Value, RunTreeError> {
        let began = tokio::time::Instant::now();
        loop {
            let refused = match self.ask_grant(workspace, assertion, scope).await {
                Ok(granted) => return Ok(granted),
                Err(refused) => refused,
            };
            let Some(wait) = refused
                .again_after
                .filter(|wait| began.elapsed().saturating_add(*wait) <= ISSUER_GRANT_LIMITED_MAX)
            else {
                return Err(refused.why);
            };
            tracing::info!(
                workflow_execution_id = %run,
                wait_secs = wait.as_secs(),
                "Carbon Forge is limiting the grant of the run's token; the run waits"
            );
            tokio::time::sleep(wait).await;
        }
    }

    /// Ask Carbon Forge's token endpoint once for a workload-started run's
    /// token (Carbon Forge ADR-0222 Update `issuer-mint-2026-12-22`): RFC
    /// 7523's JWT bearer grant, `assertion` its only credential, for
    /// `workspace`, `scope` and a day. A refusal is Carbon Forge's own
    /// sentence; no answer, a 5xx and a 429 can pass.
    async fn ask_grant(
        &self,
        workspace: &str,
        assertion: &str,
        scope: &[String],
    ) -> Result<Value, NotGranted> {
        let endpoint = format!("{}{ISSUER_GRANT_PATH}", self.tree_origin()?);
        let lifetime = EXECUTION_TOKEN_LIFETIME_SECONDS.to_string();
        let scope = scope.join(" ");
        let form = [
            ("grant_type", JWT_BEARER_GRANT),
            ("assertion", assertion),
            ("workspace_id", workspace),
            ("scope", scope.as_str()),
            ("lifetime_seconds", lifetime.as_str()),
        ];
        let error = |passes: bool, sentence: String| {
            if passes {
                RunTreeError::Unavailable(sentence)
            } else {
                RunTreeError::Failed(sentence)
            }
        };
        let failed = |passes: bool, e: reqwest::Error| {
            error(
                passes,
                format!("asking Carbon Forge for the run's token failed: {e}"),
            )
        };
        let response = reqwest::Client::new()
            .post(&endpoint)
            .timeout(ISSUER_GRANT_TIMEOUT)
            .form(&form)
            .send()
            .await
            .map_err(|e| failed(!e.is_builder(), e))?;
        let status = response.status();
        let limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        let passes = limited || status.is_server_error();
        // Never sooner than a second, whatever it names.
        let again_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .filter(|_| limited)
            .and_then(|seconds| seconds.to_str().ok()?.trim().parse::<u64>().ok())
            .map(|seconds| std::time::Duration::from_secs(seconds.max(1)));
        let answer: Value = response
            .json()
            .await
            .map_err(|e| failed(passes || !e.is_decode(), e))?;
        if status.is_success() {
            return Ok(answer);
        }
        let sentence = answer
            .get("error_description")
            .and_then(Value::as_str)
            .filter(|sentence| !sentence.is_empty());
        match sentence {
            Some(sentence) if limited => Err(NotGranted {
                why: RunTreeError::Unavailable(sentence.to_string()),
                again_after,
            }),
            Some(sentence) if status.is_client_error() => {
                Err(RunTreeError::Refused(sentence.to_string()).into())
            }
            _ => Err(NotGranted {
                why: error(
                    passes,
                    format!("Carbon Forge answered the run's token grant with {status}"),
                ),
                again_after,
            }),
        }
    }

    /// A workload-started run's lane read again with the token granted to
    /// the issuer (AEGIS ADR-147 Update `issuer-mint-2026-12-22`): refused
    /// unless it is open and holds what it held when the run was recorded;
    /// where the dispatch names no such mark, unless it is composed as Carbon
    /// Forge dispatched the run, the composition its start was pinned to
    /// (ADR-149 C2).
    async fn repin_lane(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tree: &RunTree,
        lane: &str,
    ) -> Result<(), RunTreeError> {
        if let Some(recorded) = &tree.recorded {
            return self
                .recorded_lane_stands(
                    run,
                    tenant_id,
                    acting,
                    &tree.workspace,
                    lane,
                    &recorded.lane_mark,
                    CallCredential::ExecutionToken,
                )
                .await;
        }
        let composition = self
            .open_lane_composition(
                run,
                tenant_id,
                acting,
                &tree.workspace,
                lane,
                CallCredential::ExecutionToken,
            )
            .await?;
        let Some(pinned) = &tree.composition_hash else {
            return Err(RunTreeError::Failed(format!(
                "the run's lane '{lane}' was pinned to no composition"
            )));
        };
        if pinned != &composition {
            let moved = lane_moved(lane, pinned, &composition);
            return Err(RunTreeError::Refused(moved));
        }
        Ok(())
    }

    /// Each of `requested` materialized for the run `run` as `acting`, the
    /// lane's recheck after the tree carrying `carries`.
    async fn materialize_each(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        acting: &GatewayActing,
        requested: Vec<RunTree>,
        carries: CallCredential,
    ) -> Result<Vec<RunTree>, RunTreeError> {
        let mut filled = Vec::with_capacity(requested.len());
        for tree in requested {
            let tree = self
                .materialize_tree(tenant_id, run, acting, tree, carries)
                .await?;
            tracing::info!(
                workflow_execution_id = %run,
                tree = %tree.path,
                revision = ?tree.revision,
                lane = ?tree.lane,
                release = ?tree.release,
                composition_hash = ?tree.composition_hash,
                volume_id = ?tree.volume_id,
                blobs = %serde_json::to_string(&tree.blobs).unwrap_or_default(),
                "A run's tree was materialized"
            );
            filled.push(tree);
        }
        Ok(filled)
    }

    /// ADR-167 D12, Update of 2026-12-21: the attestation says what ran. A
    /// run checking `candidate` is minted for it only when its tree is a
    /// revision, the one Carbon Forge answers the candidate holds of the
    /// run's tree (`trees.get` with `snapshot_id`, read with the person's
    /// binding). Otherwise it is refused, naming both revisions: it would
    /// approve a candidate it never checked. A workload's run reads it
    /// carrying the token granted to the issuer, after the grant (AEGIS
    /// ADR-147 Update `issuer-mint-2026-12-22`).
    async fn confirm_candidate_revision(
        &self,
        run: uuid::Uuid,
        tenant_id: &TenantId,
        acting: &GatewayActing,
        tree: &RunTree,
        candidate: &str,
        carries: CallCredential,
    ) -> Result<(), RunTreeError> {
        let (Some(revision), None) = (tree.revision, &tree.lane) else {
            return Err(RunTreeError::Refused(format!(
                "This run checks candidate {candidate}, so its tree is the revision the candidate holds of {}, named by revision, never a lane.",
                tree.path
            )));
        };
        let read = self
            .carbon_forge_carrying(
                run,
                tenant_id,
                acting,
                CANDIDATE_REVISION_TOOL,
                json!({
                    "workspace": tree.workspace,
                    "path_or_id": tree.path,
                    "snapshot_id": candidate,
                    "limit": 1,
                }),
                carries,
            )
            .await
            .map_err(|e| {
                tree_call_failed(
                    &format!("reading the revision candidate {candidate} holds"),
                    &e,
                )
            })?;
        let Some(held) = read.get("revision_id").and_then(Value::as_i64) else {
            return Err(RunTreeError::Failed(format!(
                "Carbon Forge's read of {} in candidate {candidate} named no revision",
                tree.path
            )));
        };
        if held != revision {
            return Err(RunTreeError::Refused(format!(
                "This run checks candidate {candidate}, which holds revision {held} of {}, and its tree is revision {revision}: it would approve a candidate it never checked.",
                tree.path
            )));
        }
        Ok(())
    }
}

impl ToolInvocationService {
    /// X2, X3: mint a run's execution token with `arguments` through the
    /// binding `acting` chose, and keep the child's secret in `source` keyed
    /// by the run. A child that cannot be kept is revoked at once.
    #[allow(clippy::too_many_arguments)]
    async fn mint_and_keep(
        &self,
        source: &dyn crate::application::credential_service::ToolCredentialSource,
        tenant_id: &TenantId,
        person: &str,
        run: uuid::Uuid,
        acting: &GatewayActing,
        arguments: Value,
        user_id: String,
        tools: usize,
    ) -> Result<(), RunTreeError> {
        let minted = self
            .carbon_forge_with_binding(run, tenant_id, acting, MINT_EXECUTION_TOOL, arguments)
            .await
            .map_err(|e| tree_call_failed("minting the run's execution token", &e))?;
        let (Some(token_id), Some(secret)) = (
            minted.get("token_id").and_then(Value::as_str),
            minted.get("secret").and_then(Value::as_str),
        ) else {
            return Err(RunTreeError::Failed(
                "Carbon Forge's mint answered no token id or secret".to_string(),
            ));
        };
        let token = ExecutionToken {
            token_id: token_id.to_string(),
            secret: SensitiveString::new(secret),
            user_id,
        };
        drop(minted);
        if let Err(e) = source
            .store_execution_token(tenant_id, person, run, &token)
            .await
        {
            self.revoke_execution_token(run, tenant_id, acting, &token.token_id)
                .await;
            return Err(RunTreeError::Failed(format!(
                "keeping the run's execution token failed: {e}"
            )));
        }
        tracing::info!(
            workflow_execution_id = %run,
            token_id = %token.token_id,
            tools,
            "A run's execution token was minted"
        );
        Ok(())
    }
}

#[async_trait::async_trait]
impl ExecutionTokens for ToolInvocationService {
    /// `spec.trees.server` as this node resolved it, the server `tool_call`
    /// reaches with the run's execution token.
    fn tree_server(&self) -> Option<String> {
        self.run_tree_server().map(str::to_string)
    }

    /// X2, X3: ground the run's workspace and mint its execution token with
    /// the binding its `contexts` chose, then keep the child's secret in the
    /// secret store keyed by the run. A child that cannot be kept is
    /// revoked at once.
    async fn mint_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        contexts: &ExecutionContexts,
        tree: &RunTree,
        candidate: Option<&str>,
        tools: &[&str],
    ) -> Result<(), RunTreeError> {
        if let crate::domain::run_tree::RunTreeServer::Unresolved(sentence) = &self.run_tree_server
        {
            return Err(RunTreeError::Refused(sentence.clone()));
        }
        let Some(person) = person.filter(|p| !p.is_empty()) else {
            return Err(RunTreeError::Refused(
                "This run has no recorded person, so it cannot be given an execution token for Carbon Forge."
                    .to_string(),
            ));
        };
        let source = self.tool_credentials.as_ref().ok_or_else(|| {
            RunTreeError::Failed(
                "this node has no credential source to keep a run's execution token".to_string(),
            )
        })?;
        let refused_or_failed =
            |what: &'static str| move |e: SealSessionError| tree_call_failed(what, &e);
        let acting = Self::run_acting(
            Some(person),
            None,
            self.remote_tool_former_names
                .execution_contexts(contexts.clone()),
        );
        let ground = self
            .carbon_forge_with_binding(
                run,
                tenant_id,
                &acting,
                crate::domain::run_tree::CARBON_FORGE_GROUND_TOOL,
                json!({ "workspace": tree.workspace }),
            )
            .await
            .map_err(refused_or_failed("grounding the run's workspace"))?;
        let Some((instance_id, workspace_id, user_id)) = grounded_ids(&ground) else {
            return Err(RunTreeError::Failed(format!(
                "Carbon Forge's grounding of the workspace '{}' named no instance, workspace or user",
                tree.workspace
            )));
        };
        let mut arguments = json!({
            "execution_id": run,
            "instance_id": instance_id,
            "workspace_id": workspace_id,
            "tools": tools,
            "lifetime_seconds": EXECUTION_TOKEN_LIFETIME_SECONDS,
        });
        // ADR-167 D12, Update of 2026-12-21: a run checking a candidate is
        // minted for the candidate, once its tree is shown to be the
        // revision the candidate holds; any other run for its tree and lane.
        match candidate {
            Some(candidate) => {
                self.confirm_candidate_revision(
                    run,
                    tenant_id,
                    &acting,
                    tree,
                    candidate,
                    CallCredential::Binding,
                )
                .await?;
                arguments["candidate"] = Value::String(candidate.to_string());
            }
            None => {
                arguments["tree_path"] = Value::String(tree.path.clone());
                arguments["lane_label"] = Value::String(tree.lane_of_run(run));
            }
        }
        // AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W5: a run
        // whose workflow names an alert tool.
        let alerts = tools.iter().any(|tool| tool.starts_with("alerts."));
        if let Some(attestation) = self
            .mint_attestation(tenant_id, run, workflow, tree, candidate, alerts, &ground)
            .await?
        {
            arguments["attestation"] = Value::String(attestation);
        }
        self.mint_and_keep(
            &**source,
            tenant_id,
            person,
            run,
            &acting,
            arguments,
            user_id,
            tools.len(),
        )
        .await
    }

    /// AEGIS ADR-147 Update `run-without-a-tree-2026-12-31` W2 to W4: ground
    /// `workspace` and mint the run's token for it and `tools` alone, with
    /// the binding its `contexts` chose. The mint names no tree, lane or
    /// candidate, and carries the run's attestation, which names none
    /// either.
    async fn mint_for_workspace_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        contexts: &ExecutionContexts,
        workspace: &str,
        tools: &[&str],
    ) -> Result<(), RunTreeError> {
        if let crate::domain::run_tree::RunTreeServer::Unresolved(sentence) = &self.run_tree_server
        {
            return Err(RunTreeError::Refused(sentence.clone()));
        }
        let Some(person) = person.filter(|p| !p.is_empty()) else {
            return Err(RunTreeError::Refused(
                "This run has no recorded person, so it cannot be given an execution token for Carbon Forge."
                    .to_string(),
            ));
        };
        let source = self.tool_credentials.as_ref().ok_or_else(|| {
            RunTreeError::Failed(
                "this node has no credential source to keep a run's execution token".to_string(),
            )
        })?;
        let acting = Self::run_acting(
            Some(person),
            None,
            self.remote_tool_former_names
                .execution_contexts(contexts.clone()),
        );
        let ground = self
            .carbon_forge_with_binding(
                run,
                tenant_id,
                &acting,
                crate::domain::run_tree::CARBON_FORGE_GROUND_TOOL,
                json!({ "workspace": workspace }),
            )
            .await
            .map_err(|e| tree_call_failed("grounding the run's workspace", &e))?;
        let Some((instance_id, workspace_id, user_id)) = grounded_ids(&ground) else {
            return Err(RunTreeError::Failed(format!(
                "Carbon Forge's grounding of the workspace '{workspace}' named no instance, workspace or user"
            )));
        };
        let mut arguments = json!({
            "execution_id": run,
            "instance_id": instance_id,
            "workspace_id": workspace_id,
            "tools": tools,
            "lifetime_seconds": EXECUTION_TOKEN_LIFETIME_SECONDS,
        });
        let attestation = self
            .sign_attestation(tenant_id, run, workflow, None, None, None, None, &ground)
            .await?;
        if let Some(attestation) = attestation {
            arguments["attestation"] = Value::String(attestation);
        }
        self.mint_and_keep(
            &**source,
            tenant_id,
            person,
            run,
            &acting,
            arguments,
            user_id,
            tools.len(),
        )
        .await
    }

    /// X4: revoke the run's execution token with its binding and delete its
    /// secret; a run that holds none has nothing to release.
    async fn release_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
    ) {
        let (Some(person), Some(source)) = (
            person.filter(|p| !p.is_empty()),
            self.tool_credentials.as_ref(),
        ) else {
            return;
        };
        let token = match source.execution_token(tenant_id, person, run).await {
            Ok(Some(token)) => token,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(
                    workflow_execution_id = %run,
                    error = %e,
                    "A run's execution token could not be read to release it; its expiry ends it"
                );
                return;
            }
        };
        let acting = Self::run_acting(
            Some(person),
            None,
            self.remote_tool_former_names
                .execution_contexts(contexts.clone()),
        );
        self.revoke_execution_token(run, tenant_id, &acting, &token.token_id)
            .await;
        if let Err(e) = source.delete_execution_token(tenant_id, person, run).await {
            tracing::warn!(
                workflow_execution_id = %run,
                error = %e,
                "A run's execution token's secret could not be deleted"
            );
        }
    }

    /// AEGIS ADR-147 Update `issuer-mint-2026-12-22`: a run a workload
    /// started has no person, so no binding mints its token. The run's SEAL
    /// mint attestation, naming the pipeline run Carbon Forge dispatched, is
    /// the assertion of an RFC 7523 grant at Carbon Forge's token endpoint,
    /// and the token granted to the issuer is kept as a minted one is. With
    /// it, a lane run's lane is read again, refused unless still open at
    /// the composition Carbon Forge dispatched it at, and a candidate run's
    /// tree is shown to be the candidate's revision. A refusal after the
    /// grant revokes the token.
    async fn grant_for_workload_run(
        &self,
        tenant_id: &TenantId,
        workload: &str,
        run: uuid::Uuid,
        workflow: &RunWorkflow,
        dispatch: &PipelineDispatch,
        tree: &RunTree,
        candidate: Option<&str>,
        tools: &[&str],
    ) -> Result<(), RunTreeError> {
        if let crate::domain::run_tree::RunTreeServer::Unresolved(sentence) = &self.run_tree_server
        {
            return Err(RunTreeError::Refused(sentence.clone()));
        }
        let source = self.tool_credentials.as_ref().ok_or_else(|| {
            RunTreeError::Failed(
                "this node has no credential source to keep a run's execution token".to_string(),
            )
        })?;
        let scope = issuer_grant_scope(tools, tree.lane.is_some(), candidate.is_some())
            .map_err(RunTreeError::Refused)?;
        let signed = self
            .issuer_assertion(tenant_id, run, workflow, dispatch, tree, candidate)
            .await?;
        let granted = self
            .issuer_grant(run, &tree.workspace, &signed, &scope)
            .await?;
        let (Some(token_id), Some(secret), Some(user_id)) = (
            granted.get("token_id").and_then(Value::as_str),
            granted.get("access_token").and_then(Value::as_str),
            granted.get("user_id").and_then(Value::as_str),
        ) else {
            return Err(RunTreeError::Failed(
                "Carbon Forge's grant answered no token id, access token or user id".to_string(),
            ));
        };
        let token = ExecutionToken {
            token_id: token_id.to_string(),
            secret: SensitiveString::new(secret),
            user_id: user_id.to_string(),
        };
        drop(granted);
        if let Err(e) = source
            .store_execution_token(tenant_id, workload, run, &token)
            .await
        {
            return Err(RunTreeError::Failed(format!(
                "keeping the run's execution token failed, so its expiry ends it: {e}"
            )));
        }
        let acting = Self::run_acting(Some(workload), None, ExecutionContexts::default());
        let checked = match (candidate, &tree.lane) {
            (Some(candidate), _) => {
                self.confirm_candidate_revision(
                    run,
                    tenant_id,
                    &acting,
                    tree,
                    candidate,
                    CallCredential::ExecutionToken,
                )
                .await
            }
            (None, Some(lane)) => self.repin_lane(run, tenant_id, &acting, tree, lane).await,
            (None, None) => Ok(()),
        };
        if let Err(refusal) = checked {
            self.release_issued_for_run(tenant_id, workload, run).await;
            return Err(refusal);
        }
        tracing::info!(
            workflow_execution_id = %run,
            token_id = %token.token_id,
            tools = scope.len(),
            "A workload-started run's execution token was granted to the issuer"
        );
        Ok(())
    }

    /// X4 for a token Carbon Forge granted to the issuer: no binding minted
    /// it, so it revokes itself (`tokens.revoke_execution` is in its grant),
    /// and its secret is deleted. Its expiry bounds a revoke that does not
    /// arrive.
    async fn release_issued_for_run(&self, tenant_id: &TenantId, workload: &str, run: uuid::Uuid) {
        let Some(source) = self.tool_credentials.as_ref() else {
            return;
        };
        let token = match source.execution_token(tenant_id, workload, run).await {
            Ok(Some(token)) => token,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(
                    workflow_execution_id = %run,
                    error = %e,
                    "A run's execution token could not be read to release it; its expiry ends it"
                );
                return;
            }
        };
        let acting = Self::run_acting(Some(workload), None, ExecutionContexts::default());
        match self
            .carbon_forge_carrying(
                run,
                tenant_id,
                &acting,
                REVOKE_EXECUTION_TOOL,
                json!({ "token_id": token.token_id }),
                CallCredential::ExecutionToken,
            )
            .await
        {
            Ok(_) => tracing::info!(
                workflow_execution_id = %run,
                "A workload-started run's execution token revoked itself"
            ),
            Err(e) => tracing::warn!(
                workflow_execution_id = %run,
                error = %e,
                "A workload-started run's token could not revoke itself; its expiry ends it"
            ),
        }
        if let Err(e) = source
            .delete_execution_token(tenant_id, workload, run)
            .await
        {
            tracing::warn!(
                workflow_execution_id = %run,
                error = %e,
                "A run's execution token's secret could not be deleted"
            );
        }
    }
}

#[async_trait::async_trait]
impl RunTrees for ToolInvocationService {
    async fn pin_lane(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
        tree: RunTree,
    ) -> Result<RunTree, RunTreeError> {
        let Some(lane) = tree.lane.clone() else {
            return Ok(tree);
        };
        if let crate::domain::run_tree::RunTreeServer::Unresolved(sentence) = &self.run_tree_server
        {
            return Err(RunTreeError::Refused(sentence.clone()));
        }
        let acting = Self::run_acting(
            person,
            None,
            self.remote_tool_former_names
                .execution_contexts(contexts.clone()),
        );
        let composition = self
            .open_lane_composition(
                run,
                tenant_id,
                &acting,
                &tree.workspace,
                &lane,
                CallCredential::Binding,
            )
            .await?;
        tracing::info!(
            workflow_execution_id = %run,
            lane = %lane,
            composition_hash = %composition,
            "A run's lane was pinned to its composition"
        );
        Ok(RunTree {
            composition_hash: Some(composition),
            ..tree
        })
    }

    async fn materialize_for_run(
        &self,
        tenant_id: &TenantId,
        person: Option<&str>,
        run: uuid::Uuid,
        contexts: &ExecutionContexts,
        requested: Vec<RunTree>,
    ) -> Result<Vec<RunTree>, RunTreeError> {
        let acting = Self::run_acting(
            person,
            None,
            self.remote_tool_former_names
                .execution_contexts(contexts.clone()),
        );
        self.materialize_each(tenant_id, run, &acting, requested, CallCredential::Binding)
            .await
    }

    async fn materialize_for_issued_run(
        &self,
        tenant_id: &TenantId,
        workload: &str,
        run: uuid::Uuid,
        requested: Vec<RunTree>,
    ) -> Result<Vec<RunTree>, RunTreeError> {
        let acting = Self::run_acting(Some(workload), None, ExecutionContexts::default());
        self.materialize_each(
            tenant_id,
            run,
            &acting,
            requested,
            CallCredential::ExecutionToken,
        )
        .await
    }

    fn copied_files(&self, run: uuid::Uuid) -> Option<(u64, u64)> {
        self.tree_copies().get(&run).copied()
    }

    async fn mount_for_execution(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        execution: ExecutionId,
        mount_point: &str,
        read_only: bool,
    ) -> Result<Option<VolumeMount>, RunTreeError> {
        let tree = match self.tree_of_run(tenant_id, run).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(_)) | Err(RepositoryActionError::RunNotFound(_)) => return Ok(None),
            Err(e) => return Err(RunTreeError::Failed(e.to_string())),
        };
        let Some(volume_id) = tree.volume_id else {
            return Ok(None);
        };
        let volume = self
            .fsal
            .volume_repository()
            .find_by_id(volume_id)
            .await
            .map_err(|e| RunTreeError::Failed(e.to_string()))?
            .ok_or_else(|| {
                RunTreeError::Failed(format!("the run's tree volume {} was not found", volume_id))
            })?;
        let access = if read_only {
            AccessMode::ReadOnly
        } else {
            AccessMode::ReadWrite
        };
        let mount = volume.to_mount(std::path::PathBuf::from(mount_point), access);
        self.volume_registry.register(VolumeRegistration {
            volume_id: mount.volume_id,
            execution_id: execution,
            workflow_execution_id: Some(run),
            run_repository: None,
            container_uid: 1000,
            container_gid: 1000,
            policy: FsalAccessPolicy {
                read: vec!["/**".to_string()],
                write: if read_only {
                    Vec::new()
                } else {
                    vec!["/**".to_string()]
                },
            },
            mount_point: mount.mount_point.clone(),
            remote_path: mount.remote_path.clone(),
        });
        Ok(Some(mount))
    }

    async fn file_digests(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        paths: &[String],
    ) -> Result<BTreeMap<String, String>, RunTreeError> {
        let tree = match self.tree_of_run(tenant_id, run).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Err(RunTreeError::Refused(sentence)),
            Err(e) => return Err(RunTreeError::Failed(e.to_string())),
        };
        Ok(tree
            .tree
            .blobs
            .into_iter()
            .filter(|blob| paths.contains(&blob.path))
            .map(|blob| (blob.path, blob.sha256))
            .collect())
    }

    fn release_execution(&self, execution: ExecutionId) {
        self.volume_registry.deregister_execution(execution);
    }
}

/// The files an edge host is sent for a run's containers (AEGIS ADR-117,
/// Update of 2026-12-23, item 5): the run's whole tree.
#[async_trait::async_trait]
impl RunTreeFiles for ToolInvocationService {
    async fn verified_files_of(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
    ) -> Result<Vec<CheckoutFile>, String> {
        let whole = [".".to_string()];
        let (_, files) = self.files_to_send(tenant_id, run, &whole).await?;
        Ok(files)
    }
}

/// An image build's source on this host (AEGIS ADR-174 D3): the run's own
/// tree as its start materialized and verified it, read back from its
/// volume, written into a checkout of the build's own. A lane run's build
/// reads the lane's composition, never the trunk's.
#[async_trait::async_trait]
impl crate::application::run_image_build::BuildSources for ToolInvocationService {
    async fn checkout(
        &self,
        tenant_id: &TenantId,
        run: uuid::Uuid,
        source: &crate::domain::workflow::ImageBuildSource,
    ) -> Result<crate::application::run_image_build::SourceCheckout, String> {
        use crate::domain::run_tree::{build_source_refusal, verified_tree_files};
        let tree = match self.tree_of_run(tenant_id, run).await {
            Ok(Ok(tree)) => tree,
            Ok(Err(sentence)) => return Err(sentence),
            Err(e) => return Err(format!("the run's tree could not be read: {e}")),
        };
        if let Some(sentence) = build_source_refusal(&tree.tree, source) {
            return Err(sentence);
        }
        let volume_id = Self::volume_of(&tree).map_err(|e| e.to_string())?;
        let files = self.files_of(volume_id).await.map_err(|e| e.to_string())?;
        let files = verified_tree_files(&tree.tree, files)?;
        tracing::info!(
            workflow_execution_id = %run,
            tree = %tree.tree.path,
            revision = ?tree.tree.revision,
            lane = ?tree.tree.lane,
            release = ?tree.tree.release,
            composition_hash = ?tree.tree.composition_hash,
            files = files.len(),
            "An image build's source is the run's tree"
        );
        crate::application::run_image_build::SourceCheckout::written(run, files).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nuclear_notes_answer_is_the_text_of_its_result() {
        let answer = tool_answer(json!({
            "content": [{ "type": "text", "text": "{\"changeset_id\":\"c\"}" }]
        }))
        .unwrap();
        assert_eq!(answer, json!({ "changeset_id": "c" }));
        let error = tool_answer(json!({
            "content": [{ "type": "text", "text": "Lane x has 1 conflict(s)" }],
            "isError": true
        }))
        .unwrap_err();
        assert_eq!(remote_tool_error(&error), Some("Lane x has 1 conflict(s)"));
        assert_eq!(tool_answer(json!({ "a": 1 })).unwrap(), json!({ "a": 1 }));
    }

    /// What the deploy wait answers of `status` after `elapsed` seconds, or
    /// `None` while it waits on.
    fn deploy_answer(status: Value, elapsed: u64) -> Option<RepositoryActionAnswer> {
        let wait = DeployWait::of_message("v1.2").unwrap();
        deploy_verdict(&status, elapsed, &wait).map(|verdict| verdict.answer(&wait, &status))
    }

    /// ITEM-688: while Carbon Forge names a workflow in `missing`, the wait
    /// goes on whatever the runs there say, past the grace for a first run
    /// too, and at its limit it fails naming the workflow.
    #[test]
    fn a_deploy_with_a_missing_workflow_is_waited_for_and_never_succeeds() {
        let succeeded = json!([{ "id": 1, "name": "ci", "conclusion": "success" }]);
        for runs in [succeeded, json!([])] {
            let status = json!({ "runs": runs, "missing": ["publish", "docs"] });
            for elapsed in [
                0,
                DEPLOY_NO_RUN_GRACE_SECONDS,
                DEPLOY_WAIT_TIMEOUT_SECONDS - 1,
            ] {
                let answer = deploy_answer(status.clone(), elapsed);
                assert!(
                    answer.is_none(),
                    "the wait ended after {elapsed} seconds with {status}: {answer:?}"
                );
            }
            let answer = deploy_answer(status.clone(), DEPLOY_WAIT_TIMEOUT_SECONDS)
                .expect("the wait ends at its limit");
            let sentence = answer.sentence.clone().unwrap_or_default();
            assert!(
                sentence.contains("publish") && sentence.contains("docs"),
                "the missing workflows are not named with {status}: {answer:?}"
            );
            assert_eq!(answer.branch, "timed_out", "{answer:?}");
        }
    }

    /// ITEM-688: a run that failed ends the wait at once, whatever is
    /// missing; an empty `missing` reads as an answer without one, so a
    /// workflow the push rightly skips, which Carbon Forge leaves out of
    /// `missing`, holds nothing up.
    #[test]
    fn a_failed_run_or_nothing_missing_ends_the_deploy_wait() {
        let run = |conclusion: &str| json!([{ "id": 1, "name": "ci", "conclusion": conclusion }]);
        let failed = deploy_answer(json!({ "runs": run("failure"), "missing": ["docs"] }), 0)
            .expect("a failed run ends the wait");
        assert_eq!(failed.branch, "failure", "{failed:?}");
        for status in [
            json!({ "runs": run("success") }),
            json!({
                "runs": run("success"),
                "expected": [{ "workflow": "docs", "always": false }],
                "missing": []
            }),
        ] {
            let answer = deploy_answer(status, 0).expect("every run succeeded");
            assert_eq!(
                (answer.sentence.as_deref(), answer.branch.as_str()),
                (None, "success"),
                "{answer:?}"
            );
        }
    }

    fn entry(path: &str, mode: &str) -> ManifestEntry {
        let entry = json!({ "path": path, "mode": mode });
        serde_json::from_value(entry).unwrap()
    }

    /// ITEM-1418: a link's target is resolved against the link's directory;
    /// one that is absolute or climbs above the tree's root leaves the tree.
    #[test]
    fn a_links_target_is_resolved_against_its_directory() {
        for (link, target, named) in [
            ("CLAUDE.md", "AGENTS.md", Some("AGENTS.md")),
            ("docs/run", "../scripts/./run.sh", Some("scripts/run.sh")),
            ("a/b/c", "../../d", Some("d")),
            ("escape", "../etc/passwd", None),
            ("a/escape", "../../etc", None),
            ("abs", "/etc/passwd", None),
        ] {
            assert_eq!(
                link_target(link, target).as_deref(),
                named,
                "{link} -> {target}"
            );
        }
    }

    /// ITEM-1418: each file is written at its own path and each link as
    /// what it names in the tree: a file, a link to a file, or a directory
    /// whose files go under the link's path; a submodule link is neither
    /// (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`, L2).
    #[test]
    fn a_tree_is_written_as_its_files_and_its_links_dereferenced() {
        let manifest = vec![
            entry("AGENTS.md", "100644"),
            entry("CLAUDE.md", "120000"),
            entry("bin/run.sh", "100755"),
            entry("run", "120000"),
            entry("again", "120000"),
            entry("tools", "120000"),
            entry("vendor/proto", "160000"),
        ];
        let targets = BTreeMap::from([
            ("CLAUDE.md".to_string(), "AGENTS.md".to_string()),
            ("run".to_string(), "bin/run.sh".to_string()),
            ("again".to_string(), "run".to_string()),
            ("tools".to_string(), "./bin".to_string()),
        ]);

        let files = tree_files(&manifest, &targets).unwrap();
        let written: Vec<(&str, &str)> = files
            .iter()
            .map(|(path, entry)| (path.as_str(), entry.path.as_str()))
            .collect();

        assert_eq!(
            written,
            vec![
                ("AGENTS.md", "AGENTS.md"),
                ("CLAUDE.md", "AGENTS.md"),
                ("bin/run.sh", "bin/run.sh"),
                ("run", "bin/run.sh"),
                ("again", "bin/run.sh"),
                ("tools/run.sh", "bin/run.sh"),
            ]
        );
    }

    fn refusal(links: &[(&str, &str)]) -> String {
        let mut manifest = vec![entry("README.md", "100644")];
        manifest.extend(links.iter().map(|(link, _)| entry(link, "120000")));
        let targets: BTreeMap<String, String> = links
            .iter()
            .map(|(link, target)| (link.to_string(), target.to_string()))
            .collect();
        match tree_files(&manifest, &targets) {
            Err(RunTreeError::Refused(sentence)) => sentence,
            other => panic!("{links:?} was not refused: {other:?}"),
        }
    }

    /// ITEM-1418: a link that leaves the tree, names nothing in it, or
    /// loops is refused with a sentence naming the link and its target
    /// (AEGIS ADR-147 Update `tree-modes-and-links-2026-12-22`, L3).
    #[test]
    fn a_link_leaving_the_tree_dangling_or_looping_is_refused() {
        assert_eq!(
            refusal(&[("up", "../README.md")]),
            "the tree's link 'up' points at '../README.md', which leaves the tree"
        );
        assert_eq!(
            refusal(&[("gone", "missing.md")]),
            "the tree's link 'gone' points at 'missing.md', which names nothing in the tree"
        );
        assert_eq!(
            refusal(&[("a", "b"), ("b", "a")]),
            "the tree's link 'a' points at 'b', which loops"
        );
    }

    /// `levels` directories, each with two links to the next, and a file in
    /// the last: its links stand for the file twice as often at each level.
    fn doubling(levels: usize) -> (Vec<ManifestEntry>, BTreeMap<String, String>) {
        let mut manifest = vec![entry(&format!("d{levels}/f"), "100644")];
        let mut targets = BTreeMap::new();
        for level in 0..levels {
            for name in ["a", "b"] {
                let link = format!("d{level}/{name}");
                manifest.push(entry(&link, "120000"));
                targets.insert(link, format!("../d{}", level + 1));
            }
        }
        (manifest, targets)
    }

    fn refused_for(manifest: &[ManifestEntry], targets: &BTreeMap<String, String>) -> String {
        match tree_files(manifest, targets) {
            Err(RunTreeError::Refused(sentence)) => sentence,
            Err(other) => panic!("not refused but {other:?}"),
            Ok(files) => panic!("not refused: {} files", files.len()),
        }
    }

    /// The links of a tree stand for only so many files, counted while they
    /// are followed.
    #[test]
    fn the_links_of_a_tree_stand_for_only_so_many_files() {
        let (manifest, targets) = doubling(3);
        let files = tree_files(&manifest, &targets).unwrap();
        assert_eq!(files.len(), 1 + 2 + 4 + 8);
        assert!(files.iter().any(|(path, _)| path == "d0/a/b/a/f"));

        let (manifest, targets) = doubling(16);
        let refused = refused_for(&manifest, &targets);
        assert!(refused.contains("50000 files"), "{refused}");
    }

    /// They stand for no more bytes than the run's volume holds beside the
    /// tree itself, and for paths of only so many bytes.
    #[test]
    fn the_links_of_a_tree_stand_for_only_so_many_bytes() {
        let links_to = |target: &str, n: usize| -> BTreeMap<String, String> {
            let link = |i| (format!("l{i}"), target.to_string());
            (0..n).map(link).collect()
        };
        let with_links = |mut manifest: Vec<ManifestEntry>, targets: &BTreeMap<String, String>| {
            manifest.extend(targets.keys().map(|link| entry(link, "120000")));
            manifest
        };
        let mut large = entry("large", "100644");
        large.size = Some(100 * 1024 * 1024);
        let targets = links_to("large", 1);
        assert!(tree_files(&with_links(vec![large.clone()], &targets), &targets).is_ok());
        let targets = links_to("large", 2);
        let refused = refused_for(&with_links(vec![large], &targets), &targets);
        assert!(refused.contains("bytes of files"), "{refused}");

        let long = |i: usize| entry(&format!("d/{i:04}{}", "x".repeat(4000)), "100644");
        let files: Vec<ManifestEntry> = (0..2000).map(long).collect();
        let targets = links_to("d", 2);
        assert!(tree_files(&with_links(files.clone(), &targets), &targets).is_ok());
        let targets = links_to("d", 5);
        let refused = refused_for(&with_links(files, &targets), &targets);
        assert!(refused.contains("bytes of paths"), "{refused}");
    }

    /// The path a linked file comes from is kept with each file written, so
    /// it counts too, however short the links' own names are.
    #[test]
    fn the_paths_linked_files_come_from_are_counted() {
        let linked = |links: usize| {
            let long = "x".repeat(1024 * 1024);
            let mut manifest = vec![entry(&long, "100644"), entry("s", "120000")];
            let mut targets = BTreeMap::from([("s".to_string(), long)]);
            for i in 0..links {
                let link = format!("l{i}");
                manifest.push(entry(&link, "120000"));
                targets.insert(link, "s".to_string());
            }
            (manifest, targets)
        };
        let (manifest, targets) = linked(50);
        assert_eq!(tree_files(&manifest, &targets).unwrap().len(), 52);
        let (manifest, targets) = linked(70);
        let refused = refused_for(&manifest, &targets);
        assert!(refused.contains("bytes of paths"), "{refused}");
    }

    fn sized(path: &str, mode: &str, size: u64) -> ManifestEntry {
        ManifestEntry {
            size: Some(size),
            ..entry(path, mode)
        }
    }

    fn listing_refused(manifest: &[ManifestEntry]) -> String {
        match judge_listing(manifest) {
            Err(RunTreeError::Refused(sentence)) => sentence,
            other => panic!("the listing was not refused: {other:?}"),
        }
    }

    /// A link's target is as long as a path may be, by its listed size.
    #[test]
    fn a_link_with_a_target_longer_than_a_path_is_refused_by_its_listing() {
        let within = [
            sized("README.md", "100644", 5000),
            sized("l", "120000", 4096),
            entry("vendor/proto", "160000"),
        ];
        assert!(judge_listing(&within).is_ok());
        let refused = listing_refused(&[sized("l", "120000", 4097)]);
        assert!(
            refused.contains("'l'") && refused.contains("4096"),
            "{refused}"
        );
    }

    #[test]
    fn a_file_or_a_link_listed_with_no_size_is_refused() {
        for mode in ["100644", "100755", "120000"] {
            let refused = listing_refused(&[entry("unsized", mode)]);
            assert!(refused.contains("'unsized'"), "{mode}: {refused}");
        }
    }

    /// The targets kept are counted together, once for each link.
    #[test]
    fn the_targets_of_a_trees_links_are_counted_together() {
        let mut links: Vec<ManifestEntry> = (0..4096)
            .map(|i| sized(&format!("l{i}"), "120000", 4096))
            .collect();
        assert!(judge_listing(&links).is_ok());
        links.push(sized("last", "120000", 1));
        let refused = listing_refused(&links);
        assert!(refused.contains("16777216 bytes"), "{refused}");
    }

    /// A tree's entries and its submodules' are counted as each page comes.
    #[test]
    fn the_entries_of_a_tree_and_its_submodules_are_counted_page_by_page() {
        let page = |link: usize, files: usize| -> Vec<ManifestEntry> {
            let file = |i| entry(&format!("m{link}/{i}"), "100644");
            (0..files).map(file).collect()
        };
        let mut entries = Vec::new();
        for link in 0..10 {
            assert!(take_listed(&mut entries, page(link, 10_000)).is_ok());
        }
        let Err(refused) = take_listed(&mut entries, page(10, 1)) else {
            panic!("not refused: {} entries", entries.len());
        };
        let refused = step_refusal(&refused).expect("a sentence for the run's person");
        assert!(refused.contains("100000 entries"), "{refused}");
        assert_eq!(entries.len(), 100_000);
    }

    #[test]
    fn a_tree_path_stays_inside_its_volume() {
        for path in ["README.md", "a/b/c.rs", ".github/workflows/ci.yml"] {
            assert!(safe_tree_path(path), "{path}");
        }
        for path in ["", "/etc/passwd", "a/../b", "./a", "a//b", ".."] {
            assert!(!safe_tree_path(path), "{path}");
        }
    }
}
