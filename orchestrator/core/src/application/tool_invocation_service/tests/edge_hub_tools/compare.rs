// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A deploy's `host_state_apply` of a file of its run's tree (AEGIS ADR-157):
//! it compares the file with the hosts before it asks anyone, asks only when
//! something differs or could not be checked, shows the plan on the card, and
//! applies exactly the text that was approved. A file resource may name its
//! text in the same tree.

use super::*;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::application::tool_invocation_service::host_states::HostActionAnswer;
use crate::domain::run_tree::{sha256_hex, TREES_INPUT_KEY};
use crate::domain::tool_approval::{
    RequestPage, ToolApprovalDecision, ToolApprovalId, ToolApprovalRequest,
};
use crate::domain::volume::{StorageClass, Volume, VolumeBackend, VolumeOwnership};

const STATE_FILE: &str = "host-states/web.yaml";
const CONF_FILE: &str = "core/web.conf";
const SECRET_MARKER: &str = "Mk7-host-state-secret-marker";

struct Deploy {
    w: World,
    gate: Arc<ToolApprovalService>,
    /// The enrolled host the states here name.
    host: NodeId,
}

async fn deploy() -> Deploy {
    let gate = approvals();
    let w = world_with(None, Some(gate.clone()));
    let host = edge(&tenant(ALICE), &[]);
    let id = host.node_id;
    w.edges.upsert(&host).await.unwrap();
    Deploy { w, gate, host: id }
}

/// A host on which any resource whose text holds `NEW` differs.
fn answers(_: &str, args: &Value) -> Value {
    let mut changed = 0;
    let resources: Vec<Value> = args["state"]["resources"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let differs = r.to_string().contains("NEW");
            changed += usize::from(differs);
            let status = if differs { "changed" } else { "ok" };
            json!({ "id": r["id"], "kind": r["kind"], "status": status, "diff": "-old +new" })
        })
        .collect();
    json!({ "check": args["check"], "changed": changed, "failed": 0, "resources": resources })
}

fn state_for(target: &str, resources: &str) -> String {
    format!(
        "apiVersion: 100monkeys.ai/v1\nkind: HostState\nmetadata: {{ name: web }}\nspec:\n  \
         target: {target}\n  resources:\n{resources}"
    )
}

fn motd(text: &str) -> String {
    format!("    - {{ id: motd, kind: file, path: /etc/motd, content: \"{text}\" }}\n")
}

/// What a run's tree is, beside its files.
#[derive(Clone, Copy)]
enum On {
    Trunk,
    Lane,
}

impl Deploy {
    fn state(&self, text: &str) -> String {
        state_for(&format!("{{ Node: {} }}", self.host), &motd(text))
    }

    async fn register(&self, yaml: &str) {
        self.w
            .host_states
            .register(&tenant(ALICE), yaml, ALICE)
            .await
            .unwrap();
    }

    async fn active(&self) -> crate::domain::host_state::HostState {
        self.w.host_states.get(&tenant(ALICE), "web").await.unwrap()
    }

    /// Write `text` as the file `path` under the volume root `root`.
    async fn write(&self, root: &str, path: &str, text: &str) {
        let storage = self.w.service.fsal.storage_provider().clone();
        let at = format!("{root}/{path}");
        let (dir, _) = at.rsplit_once('/').unwrap();
        let _ = storage.create_directory(dir).await;
        let file = storage.create_file(&at, 0o644).await.unwrap();
        storage.write_at(&file, 0, text.as_bytes()).await.unwrap();
        storage.close_file(&file).await.unwrap();
    }

    /// The input of a run whose tree holds `files`, as its start recorded
    /// it.
    async fn input(&self, on: On, files: &[(&str, &str)]) -> Value {
        let root = format!("/run-trees/{}", uuid::Uuid::new_v4());
        let volume = Volume::new(
            "tree".to_string(),
            tenant(ALICE),
            StorageClass::persistent(),
            VolumeBackend::HostPath {
                path: root.clone().into(),
            },
            64 * 1024 * 1024,
            VolumeOwnership::persistent(ALICE),
        )
        .unwrap();
        self.w
            .service
            .fsal
            .volume_repository()
            .save(&volume)
            .await
            .unwrap();
        let mut blobs = Vec::new();
        for (path, text) in files {
            self.write(&root, path, text).await;
            blobs.push(json!({ "path": path, "sha256": sha256_hex(text.as_bytes()) }));
        }
        let mut tree = json!({
            "workspace": "w", "path": "repos/deploy", "volume_id": volume.id.0.to_string(),
            "blobs": blobs,
        });
        let mut pipeline = json!({ "tree": "repos/deploy", "run_id": "r-1" });
        match on {
            On::Trunk => tree["revision"] = json!(7),
            On::Lane => {
                tree["lane"] = json!("w-x/change");
                pipeline["lane"] = json!("w-x/change");
            }
        }
        let mut input = json!({ "carbon_pipeline": pipeline });
        input[TREES_INPUT_KEY] = json!([tree]);
        input
    }

    /// A run of Alice's on a tree of `files`.
    async fn run(&self, on: On, files: &[(&str, &str)]) -> uuid::Uuid {
        let input = self.input(on, files).await;
        run_with_input(&self.w, ALICE, input).await
    }

    /// The apply step of `run`, as the worker sends it.
    async fn apply(&self, run: uuid::Uuid) -> HostActionAnswer {
        self.w
            .service
            .run_host_action(
                &tenant(ALICE),
                run,
                Some("APPLY"),
                "host_state_apply",
                &json!({ "name": "web", "path": STATE_FILE }).to_string(),
            )
            .await
    }

    async fn cards(&self) -> Vec<ToolApprovalRequest> {
        self.gate.list_all(None, RequestPage::ALL).await.unwrap()
    }

    /// The card the apply step of `run` waits on.
    async fn card(&self, run: uuid::Uuid) -> ToolApprovalRequest {
        let answer = self.apply(run).await;
        let id = answer.result["approval_pending"]["approval_id"]
            .as_str()
            .unwrap_or_else(|| panic!("nobody was asked: {answer:?}"));
        let id = ToolApprovalId::from_string(id).unwrap();
        self.gate
            .get_for_user(id, &tenant(ALICE), ALICE)
            .await
            .unwrap()
    }

    /// What the run reads of its step once Alice answered its card `yes`.
    async fn yes(&self, card: &ToolApprovalRequest) -> Value {
        let (a, service) = (tenant(ALICE), &self.w.service);
        self.gate
            .decide(card.id, &a, ALICE, ToolApprovalDecision::Once, service)
            .await
            .unwrap();
        let args = json!({ "approval_id": card.id.to_string() }).to_string();
        let run = card.execution_id.0;
        let told = service
            .run_host_action(&a, run, None, "host_action_outcome", &args)
            .await;
        json!({ "ok": told.ok, "result": told.result, "sentence": told.sentence })
    }
}

/// The calls that were applies, not comparisons.
fn applies(sent: &[(String, String, Value)]) -> Vec<&Value> {
    sent.iter()
        .map(|(_, _, args)| args)
        .filter(|args| args["check"] == false)
        .collect()
}

#[tokio::test]
async fn a_deploy_that_changes_nothing_asks_nobody_and_applies_nothing() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    let file = d.state("hi");
    d.register(&file).await;

    let answer = d
        .apply(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;

    drop(guard);
    assert!(answer.ok, "{answer:?}");
    assert_eq!(answer.result["unchanged"], true, "{}", answer.result);
    assert_eq!(answer.result["source"]["path"], STATE_FILE);
    assert_eq!(answer.result["source"]["version"], 1);
    assert_eq!(answer.result["source"]["registered"], false);
    assert!(d.cards().await.is_empty(), "somebody was asked");
    let sent = sent.await.unwrap();
    assert_eq!(sent.len(), 1, "compared once");
    assert!(applies(&sent).is_empty());
    assert_eq!(d.active().await.version, 1);
}

#[tokio::test]
async fn a_deploy_that_changes_something_shows_the_plan_and_a_yes_applies_that_text() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    d.register(&d.state("hi")).await;
    let file = d.state("NEW");

    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    let shown = &card.arguments;
    assert_eq!(shown["manifest_yaml"], file, "the card shows the full text");
    assert_eq!(shown["manifest_sha256"], sha256_hex(file.as_bytes()));
    assert_eq!(shown["plan"]["compared"], true, "{shown}");
    assert_eq!(shown["plan"]["hosts"][0]["host"], d.host.to_string());
    assert_eq!(shown["plan"]["hosts"][0]["differs"][0]["id"], "motd");
    assert!(card.summary.contains("plan: "), "{}", card.summary);
    assert_eq!(d.active().await.version, 1, "nothing is registered yet");

    let done = d.yes(&card).await;
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["result"]["source"]["version"], 2);
    assert_eq!(d.active().await.manifest_yaml, file);
    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(sent[0].2["check"], true, "compared before anyone was asked");
    assert_eq!(applies(&sent).len(), 1);
}

/// [`answers`] of a host that also tells what only a detailed report does.
fn in_detail(tool: &str, args: &Value) -> Value {
    let mut report = answers(tool, args);
    let resources = report["resources"].as_array_mut();
    for told in resources.into_iter().flatten() {
        told["equal"] = json!(["mode"]);
        told["took_ms"] = json!(3);
    }
    report
}

#[tokio::test]
async fn a_deploys_answer_leaves_out_the_detail_nobody_asked_for() {
    let d = deploy().await;
    let (guard, _sent) = hub(&d.w, d.host, in_detail);
    let same = d.state("hi");
    d.register(&same).await;
    let unchanged = d
        .apply(d.run(On::Trunk, &[(STATE_FILE, same.as_str())]).await)
        .await;
    let file = d.state("NEW");
    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    let done = d.yes(&card).await;
    drop(guard);
    for told in [&unchanged.result["compared"], &done["result"]] {
        let resource = &told["hosts"][0]["report"]["resources"][0];
        assert_eq!(resource["id"], "motd", "{told}");
        assert!(resource.get("equal").is_none(), "{told}");
        assert!(resource.get("took_ms").is_none(), "{told}");
    }
}

/// The active version's own text, on a server somebody changed by hand.
#[tokio::test]
async fn a_server_that_drifted_is_asked_about() {
    let d = deploy().await;
    let (guard, _sent) = hub(&d.w, d.host, answers);
    let file = d.state("NEW");
    d.register(&file).await;
    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    assert_eq!(
        card.arguments["plan"]["hosts"][0]["differs"][0]["id"],
        "motd"
    );
    drop(guard);
}

/// A host the target names that is away was not compared, so a person is
/// asked, and the plan names it.
#[tokio::test]
async fn a_host_that_is_away_is_asked_about_by_name() {
    let d = deploy().await;
    let away = edge(&tenant(ALICE), &[]);
    d.w.edges.upsert(&away).await.unwrap();
    let (guard, _sent) = hub(&d.w, d.host, answers);
    let file = state_for("All", &motd("hi"));
    d.register(&file).await;
    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    assert_eq!(
        card.arguments["plan"]["away"],
        json!([away.node_id.to_string()]),
        "{}",
        card.arguments
    );
    drop(guard);
}

/// With no host to reach the comparison cannot be made: the card says why.
#[tokio::test]
async fn a_comparison_that_cannot_be_made_is_asked_about_with_the_reason() {
    let d = deploy().await;
    let file = d.state("hi");
    d.register(&file).await;
    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    let plan = &card.arguments["plan"];
    assert_eq!(plan["compared"], false, "{plan}");
    assert!(
        plan["why"].as_str().is_some_and(|w| !w.is_empty()),
        "{plan}"
    );
}

/// A text nobody approved is compared without its secrets and its commands:
/// neither reaches a host before the yes, and the plan names what it left
/// out.
#[tokio::test]
async fn comparing_a_text_nobody_approved_sends_no_secret_and_no_command() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    d.w.host_states
        .put_secret(
            &tenant(ALICE),
            "web/db",
            [("password".to_string(), SECRET_MARKER.to_string())].into(),
        )
        .await
        .unwrap();
    d.register(&d.state("hi")).await;
    let file = format!(
        "{}    - {{ id: env, kind: file, path: /etc/web.env, content: \"P=((secret.db))\" }}\n    \
         - {{ id: look, kind: command, run: [touch, /run-a], unless: [guard-a] }}\n  \
         secrets: {{ db: \"web/db#password\" }}\n",
        d.state("hi")
    );
    let card = d
        .card(d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await)
        .await;
    let differs = card.arguments["plan"]["hosts"][0]["differs"].to_string();
    assert!(
        differs.contains("env") && differs.contains("look"),
        "{differs}"
    );
    assert!(differs.contains("not checked"), "{differs}");
    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(sent.len(), 1);
    let text = sent[0].2.to_string();
    assert!(
        !text.contains(SECRET_MARKER),
        "a secret left before the yes"
    );
    assert!(
        !text.contains("guard-a") && !text.contains("web.env"),
        "{text}"
    );
}

/// A run on a lane applies no file of its tree: it is refused before a host is
/// compared, and nobody is asked.
#[tokio::test]
async fn a_run_on_a_lane_is_refused_and_reaches_no_host() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    let file = d.state("hi");
    d.register(&file).await;
    let run = d.run(On::Lane, &[(STATE_FILE, file.as_str())]).await;
    let answer = d.apply(run).await;
    assert!(!answer.ok, "{answer:?}");
    let sentence = answer.sentence.unwrap_or_default();
    assert!(sentence.contains("land the lane"), "{sentence}");
    assert!(d.cards().await.is_empty(), "somebody was asked");
    drop(guard);
    assert!(sent.await.unwrap().is_empty());
}

/// A yes is for the text the card showed. If the run's tree gives another
/// when the answer comes, nothing is applied.
#[tokio::test]
async fn a_yes_never_applies_another_text() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    d.register(&d.state("hi")).await;
    let (shown, another) = (d.state("NEW"), d.state("NEW 2"));
    let run = d.run(On::Trunk, &[(STATE_FILE, shown.as_str())]).await;
    let card = d.card(run).await;

    let other = d.input(On::Trunk, &[(STATE_FILE, another.as_str())]).await;
    let mut record =
        d.w.runs
            .find_by_id_for_tenant(&tenant(ALICE), ExecutionId(run))
            .await
            .unwrap()
            .unwrap();
    record.input = other;
    d.w.runs
        .save_for_tenant(&tenant(ALICE), &record)
        .await
        .unwrap();

    let done = d.yes(&card).await;
    assert_eq!(done["ok"], false, "{done}");
    let sentence = done["sentence"].as_str().unwrap_or_default();
    assert!(
        sentence.contains("not the text that was approved"),
        "{done}"
    );
    assert_eq!(d.active().await.version, 1);
    drop(guard);
    assert!(applies(&sent.await.unwrap()).is_empty());
}

/// The step's own arguments never stand for what AEGIS writes on its card.
#[tokio::test]
async fn a_step_cannot_write_its_own_plan() {
    let d = deploy().await;
    d.register(&d.state("hi")).await;
    let file = d.state("NEW");
    let run = d.run(On::Trunk, &[(STATE_FILE, file.as_str())]).await;
    let args = json!({
        "name": "web", "path": STATE_FILE, "manifest_yaml": "x", "manifest_sha256": "x",
        "files": "x", "plan": "nothing differs",
    });
    let answer =
        d.w.service
            .run_host_action(
                &tenant(ALICE),
                run,
                Some("APPLY"),
                "host_state_apply",
                &args.to_string(),
            )
            .await;
    assert!(
        answer.result.get("approval_pending").is_some(),
        "{answer:?}"
    );
    let card = &d.cards().await[0];
    assert_eq!(card.arguments["manifest_yaml"], file);
    assert_eq!(card.arguments["plan"]["compared"], false);
    assert!(card.arguments.get("files").is_none(), "{}", card.arguments);
}

// ── A file resource names its text in the same tree ────────────────────────

impl Deploy {
    fn naming(&self, resource: &str) -> String {
        state_for(
            &format!("{{ Node: {} }}", self.host),
            &format!("    - {{ id: conf, kind: file, path: /etc/web.conf, {resource} }}\n"),
        )
    }
}

#[tokio::test]
async fn a_named_file_is_filled_in_and_the_yes_covers_its_full_text() {
    let d = deploy().await;
    let (guard, sent) = hub(&d.w, d.host, answers);
    d.register(&d.state("hi")).await;
    let conf = "listen 80;\n# NEW \"quoted\"\n";
    let file = d.naming(&format!("content_from: {CONF_FILE}"));
    let run = d
        .run(On::Trunk, &[(STATE_FILE, file.as_str()), (CONF_FILE, conf)])
        .await;

    let card = d.card(run).await;
    assert_eq!(
        card.arguments["files"],
        json!([{ "path": CONF_FILE, "sha256": sha256_hex(conf.as_bytes()) }])
    );
    let shown = card.arguments["manifest_yaml"].as_str().unwrap();
    assert!(shown.contains("listen 80;"), "{shown}");
    assert!(!shown.contains("content_from"), "{shown}");

    let done = d.yes(&card).await;
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["result"]["source"]["files"][0]["path"], CONF_FILE);
    let active = d.active().await;
    assert_eq!(active.manifest_yaml, shown);
    assert_eq!(active.manifest.spec.resources[0]["content"], conf);
    drop(guard);
    let sent = sent.await.unwrap();
    assert_eq!(applies(&sent)[0]["state"]["resources"][0]["content"], conf);

    // The same release again: the filled-in text is the active version's.
    let (guard, _sent) = hub(
        &d.w,
        d.host,
        |_, args| json!({ "check": args["check"], "changed": 0, "failed": 0, "resources": [] }),
    );
    let again = d
        .run(On::Trunk, &[(STATE_FILE, file.as_str()), (CONF_FILE, conf)])
        .await;
    let answer = d.apply(again).await;
    assert_eq!(answer.result["unchanged"], true, "{answer:?}");
    drop(guard);
}

#[tokio::test]
async fn a_name_that_cannot_be_filled_in_is_refused_before_anyone_is_asked() {
    let d = deploy().await;
    d.register(&d.state("hi")).await;
    let long = "x".repeat(300 * 1024);
    for (resource, words) in [
        ("content_from: core/absent.conf", "core/absent.conf"),
        ("content_from: ../web.conf", "../web.conf"),
        (
            "content_from: core/web.conf, content: \"x\"",
            "content or content_from, not both",
        ),
        ("content_from: 7", "content_from must be a path"),
        ("content_from: core/long.conf", "core/long.conf"),
    ] {
        let file = d.naming(resource);
        let files = [
            (STATE_FILE, file.as_str()),
            (CONF_FILE, "x"),
            ("core/long.conf", long.as_str()),
        ];
        let run = d.run(On::Trunk, &files).await;
        let answer = d.apply(run).await;
        assert!(!answer.ok, "{resource}: {answer:?}");
        let sentence = answer.sentence.unwrap_or_default();
        assert!(sentence.contains(words), "{resource}: {sentence}");
    }
    assert!(d.cards().await.is_empty(), "somebody was asked");
}

/// Only a deploy has a tree to read the name from: every other way to
/// register such a manifest is refused with a sentence.
#[test]
fn a_manifest_registered_without_a_tree_holds_its_text_itself() {
    let yaml = state_for(
        "All",
        "    - { id: conf, kind: file, path: /etc/web.conf, content_from: core/web.conf }\n",
    );
    let problems = HostStateService::validate(&yaml).join("; ");
    assert!(problems.contains("content_from"), "{problems}");
    assert!(problems.contains("host_state_apply"), "{problems}");
}
