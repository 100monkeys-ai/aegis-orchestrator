// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! What a deploy's `host_state_apply` of a file of its run's tree does
//! before anyone is asked (AEGIS ADR-157): it reads the full text, compares
//! it with the hosts, and answers at once when nothing differs. Otherwise its
//! card shows that text and the plan, and a yes applies that text alone.

use super::host_states::{arg_json, string_vars, tree_source, wants_detail, HostActionAnswer};
use super::unlanded_runs::Unlanded;
use super::*;
use crate::application::host_state_service::{Comparison, HostStateError, HostStatePrincipal};
use crate::domain::deploy_environment::RunOrigin;
use crate::domain::host_state::{
    files_named, manifest_from_tree, manifest_sha256, named_text, with_named_texts, HostStatePin,
};
use crate::domain::run_tree::{sha256_hex, RunTree};
use crate::domain::shared_kernel::TenantId;
use crate::domain::workflow::WorkflowExecution;
use serde_json::{json, Map};

/// What AEGIS alone writes on the card of an apply of the run's tree's file.
/// A step that gives one has it removed.
const WRITTEN_HERE: [&str; 5] = [
    "version",
    "manifest_yaml",
    "manifest_sha256",
    "files",
    "plan",
];

/// The most characters of one resource's diff a card shows, and the most
/// resources of one host.
const DIFF_CHARS: usize = 600;
const SHOWN_RESOURCES: usize = 50;

/// The HostState a step's `path` and `vars` give, read from its run's tree.
pub(super) struct TreeState {
    tree: RunTree,
    path: String,
    file_sha256: String,
    /// The files a `content_from` filled in, each by its path and SHA-256.
    files: Vec<Value>,
    /// The manifest an apply registers: its full text.
    pub(super) yaml: String,
}

impl TreeState {
    /// Refuses, when the step carries the digest of the text a person said
    /// yes to, any other text.
    pub(super) fn check_approved(&self, args: &Map<String, Value>) -> Result<(), String> {
        match args.get("manifest_sha256").and_then(Value::as_str) {
            Some(approved) if approved != manifest_sha256(&self.yaml) => Err(format!(
                "'{}' of the run's tree is not the text that was approved; nothing was applied",
                self.path
            )),
            _ => Ok(()),
        }
    }

    /// What the step's answer records of what it applied, or found applied.
    pub(super) fn source(
        &self,
        cut: Option<String>,
        pin: &HostStatePin,
        registered: bool,
    ) -> Value {
        let mut source = tree_source(
            &self.tree,
            cut,
            &self.path,
            &self.file_sha256,
            pin,
            registered,
        );
        if !self.files.is_empty() {
            source["files"] = json!(self.files);
        }
        source
    }
}

/// What the comparison leaves the step to do.
pub(super) enum Compared {
    /// It is done, or refused: nobody is asked.
    Answer(HostActionAnswer),
    /// A person is asked, with these arguments on the card.
    Ask(Map<String, Value>),
}

/// A comparison as a card shows it: for each host what differs, the hosts
/// that were not reached, and why one did not answer.
fn plan_of(comparison: &Comparison) -> Value {
    let hosts: Vec<Value> = comparison
        .run
        .hosts
        .iter()
        .map(|h| {
            let resources = h.report.as_ref().and_then(|r| r["resources"].as_array());
            let differs: Vec<Value> = resources
                .into_iter()
                .flatten()
                .filter(|r| r["status"] != "ok")
                .take(SHOWN_RESOURCES)
                .map(|r| {
                    let diff = r["diff"].as_str().unwrap_or_default();
                    json!({
                        "id": r["id"],
                        "status": r["status"],
                        "diff": diff.chars().take(DIFF_CHARS).collect::<String>(),
                    })
                })
                .collect();
            let mut host = json!({ "host": h.node_id, "ok": h.ok, "differs": differs });
            if let Some(error) = &h.error {
                host["error"] = json!(error);
            }
            host
        })
        .collect();
    json!({
        "compared": true,
        "hosts": hosts,
        "away": comparison.away,
        "skipped": comparison.run.skipped,
    })
}

/// Whether the files of `run`, whose tree is `tree`, are landed work: the
/// trunk's or a cut's, not a lane's, a prepared cut's or a proposed change's.
fn is_landed(run: &WorkflowExecution, tree: &RunTree) -> bool {
    tree.lane.is_none()
        && tree.revision.is_some()
        && Unlanded::of_run(run).is_none()
        && !matches!(RunOrigin::of_input(&run.input), RunOrigin::Candidate)
}

fn not_compared(why: impl Into<String>) -> Value {
    json!({ "compared": false, "why": why.into() })
}

impl ToolInvocationService {
    /// The HostState `name` as the file `path` of the run's tree gives it:
    /// the file as the run's start verified it, each `content_from` filled in
    /// from the same tree the same way, with the step's `vars` set.
    pub(super) async fn host_state_of_tree(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        name: &str,
        path: &str,
        args: &Map<String, Value>,
    ) -> Result<TreeState, String> {
        let vars = match arg_json(args, "vars") {
            None => Default::default(),
            Some(vars) => string_vars(&vars).ok_or("`vars` must be a JSON object of strings")?,
        };
        let (tree, bytes) = self.verified_run_tree_file(tenant, run, path).await?;
        let file_sha256 = sha256_hex(&bytes);
        let mut texts = std::collections::BTreeMap::new();
        let mut files = Vec::new();
        for named in files_named(path, &bytes)? {
            let (_, bytes) = self.verified_run_tree_file(tenant, run, &named).await?;
            files.push(json!({ "path": named, "sha256": sha256_hex(&bytes) }));
            texts.insert(named.clone(), named_text(&named, bytes)?);
        }
        let written = if texts.is_empty() {
            bytes
        } else {
            with_named_texts(&bytes, &texts)?.into_bytes()
        };
        Ok(TreeState {
            yaml: manifest_from_tree(name, path, &written, &vars)?,
            tree,
            path: path.to_string(),
            file_sha256,
            files,
        })
    }

    /// Compare a deploy's apply before its gate. Any other action, and an
    /// apply naming no `path`, asks as it is.
    pub(super) async fn compare_before_asking(
        &self,
        tenant: &TenantId,
        run: &WorkflowExecution,
        action: &str,
        mut args: Map<String, Value>,
        principal: &HostStatePrincipal,
    ) -> Compared {
        let given = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_string);
        let (Some(name), Some(path)) = (given("name"), given("path")) else {
            return Compared::Ask(args);
        };
        let Some(service) = self
            .host_state_service
            .as_ref()
            .filter(|_| action == "host_state_apply")
        else {
            return Compared::Ask(args);
        };
        for key in WRITTEN_HERE {
            args.remove(key);
        }
        let refused = |sentence: String| Compared::Answer(HostActionAnswer::refused(sentence));
        let detailed = match wants_detail(args.get("verbosity")) {
            Ok(detailed) => detailed,
            Err(sentence) => return refused(sentence),
        };
        let state = match self
            .host_state_of_tree(tenant, run.id.0, &name, &path, &args)
            .await
        {
            Ok(state) => state,
            Err(sentence) => return refused(sentence),
        };
        args.insert("manifest_yaml".into(), json!(state.yaml));
        args.insert(
            "manifest_sha256".into(),
            json!(manifest_sha256(&state.yaml)),
        );
        if !state.files.is_empty() {
            args.insert("files".into(), json!(state.files));
        }
        let plan = if !is_landed(run, &state.tree) {
            not_compared("this run is not of landed work, so no host was asked")
        } else {
            match service.compare(tenant, &name, &state.yaml, principal).await {
                Ok(comparison) => match comparison.active.as_ref() {
                    Some(pin) if comparison.is_same() => {
                        let cut = self.cut_of_run(tenant, run.id.0).await;
                        let mut compared = comparison.run.clone();
                        if !detailed {
                            compared = compared.without_detail();
                        }
                        return Compared::Answer(HostActionAnswer {
                            ok: true,
                            result: json!({
                                "unchanged": true,
                                "summary": format!(
                                    "nothing differs on {} hosts from version {} of {name}; nothing was applied and nobody was asked",
                                    comparison.run.hosts.len(),
                                    pin.version
                                ),
                                "compared": compared,
                                "source": state.source(cut, pin, false),
                            }),
                            sentence: None,
                        });
                    }
                    _ => plan_of(&comparison),
                },
                Err(e @ (HostStateError::NotFound(_) | HostStateError::Invalid(_))) => {
                    return refused(e.to_string())
                }
                Err(e) => not_compared(e.to_string()),
            }
        };
        args.insert("plan".into(), plan);
        Compared::Ask(args)
    }
}
