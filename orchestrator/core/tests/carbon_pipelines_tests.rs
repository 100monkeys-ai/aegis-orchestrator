// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! This repository's Carbon pipelines (zaru ITEM-726; Carbon Forge ADR-0216,
//! ADR-0217 D2.2 and D4).
//!
//! `.carbon/pipelines/ci.yaml` is `.github/workflows/pipeline.yml`'s checks
//! translated onto AEGIS: one inline manifest that Carbon Forge dispatches
//! on every cut's and every release's candidate, and on a lane or the trunk
//! only when asked (`on: manual`). These tests read it as the two readers that will run it
//! read it:
//!
//! - the envelope (`name`, `on`, `concurrency`, `spec`) as Carbon Forge's
//!   pipeline reader takes it: exactly these keys, `name` the file's, `spec`
//!   an inline manifest of kind Workflow;
//! - the inline manifest through this orchestrator's own `WorkflowParser`,
//!   the parser an ephemeral version is registered with (AEGIS ADR-173).
//!
//! Each job of every GitHub workflow keeps a state of its own name (the job
//! id in capitals, `-` as `_`), or is named in [`NOT_YET`] with the reason it
//! has none, so a job added to a workflow without its translation fails here.

use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use serde_yaml::{Mapping, Value};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");

/// The GitHub jobs not translated yet, by workflow file and job id, each with
/// the reason.
const NOT_YET: &[(&str, &str, &str)] = &[
    (
        "pipeline.yml",
        "build",
        "the release binary is built only on main and tags: ITEM-726's publish step",
    ),
    (
        "pipeline.yml",
        "build-deploy",
        "publishing the image waits for the cutover (ADR-0229 D2)",
    ),
    (
        "pipeline.yml",
        "model-images",
        "publishing the model images waits for the cutover, as build-deploy does",
    ),
    (
        "pipeline.yml",
        "deploy",
        "becomes a Subworkflow of the registered aegis-deploy workflow at the cutover",
    ),
    (
        "pipeline.yml",
        "record-production",
        "records a deploy GitHub made, with the GitHub run's own identity",
    ),
    ("codeql.yml", "codeql", CODEQL),
    ("crates-publish.yml", "verify", ON_A_TAG),
    ("crates-publish.yml", "package-core", ON_A_TAG),
    ("crates-publish.yml", "publish-core", ON_A_TAG),
    ("crates-publish.yml", "package-swarm", ON_A_TAG),
    ("crates-publish.yml", "publish-swarm", ON_A_TAG),
    ("crates-publish.yml", "package-sdk", ON_A_TAG),
    ("crates-publish.yml", "publish-sdk", ON_A_TAG),
    ("crates-publish.yml", "package-cli", ON_A_TAG),
    ("crates-publish.yml", "publish-cli", ON_A_TAG),
    ("crates-publish.yml", "publish-docs", ON_A_TAG),
    ("crates-publish.yml", "publish-summary", ON_A_TAG),
    ("release.yml", "build-linux", ON_A_TAG),
    ("release.yml", "create-release", ON_A_TAG),
];

const CODEQL: &str = "uploads to GitHub's code scanning: zaru ITEM-719";
const ON_A_TAG: &str =
    "publishes a version tag's crates or release, which stays on GitHub until the cutover";

fn read(path: &str) -> String {
    std::fs::read_to_string(format!("{ROOT}/{path}"))
        .unwrap_or_else(|e| panic!("{path} is not readable: {e}"))
}

fn ci() -> Mapping {
    let doc: Value = serde_yaml::from_str(&read(".carbon/pipelines/ci.yaml"))
        .unwrap_or_else(|e| panic!(".carbon/pipelines/ci.yaml is not YAML: {e}"));
    match doc {
        Value::Mapping(m) => m,
        other => panic!(".carbon/pipelines/ci.yaml is not a mapping: {other:?}"),
    }
}

fn key<'a>(m: &'a Mapping, k: &str) -> Option<&'a Value> {
    m.get(Value::String(k.to_string()))
}

fn spec() -> Mapping {
    match key(&ci(), "spec") {
        Some(Value::Mapping(m)) => m.clone(),
        other => panic!("ci.yaml's spec is not a manifest: {other:?}"),
    }
}

/// The state a GitHub job translates to: its id in capitals, `-` as `_`.
fn state_of_job(job: &str) -> String {
    job.to_uppercase().replace('-', "_")
}

#[test]
fn the_pipelines_are_ci_and_the_formatter() {
    let mut names: Vec<String> = std::fs::read_dir(format!("{ROOT}/.carbon/pipelines"))
        .expect(".carbon/pipelines exists")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, ["ci.yaml", "format.yaml"]);
}

/// A run that a pipeline starts is refused when its workflow writes to Carbon
/// Forge, so the formatter only prints.
#[test]
fn the_formatter_writes_nothing() {
    let format = read(".carbon/pipelines/format.yaml");
    assert!(!format.contains("action: tree_"));
    assert!(format.contains("mount_path: /workspace, read_only: true"));
}

fn format_pipeline() -> Value {
    serde_yaml::from_str(&read(".carbon/pipelines/format.yaml"))
        .unwrap_or_else(|e| panic!(".carbon/pipelines/format.yaml is not YAML: {e}"))
}

/// A landing rule's gate names this pipeline. It runs when a lane changes a
/// Rust file or the toolchain, and its pass holds while the trunk changes
/// neither the lane's own files nor the toolchain.
#[test]
fn the_formatter_runs_on_a_lane_that_changes_what_it_reads() {
    let format = format_pipeline();
    let on = format["on"].as_mapping().expect("on is a mapping");
    let mut events: Vec<&str> = on.keys().map(|k| k.as_str().unwrap()).collect();
    events.sort();
    assert_eq!(events, ["lane.updated", "manual"]);
    let paths: Vec<&str> = format["on"]["lane.updated"]["paths"]
        .as_sequence()
        .expect("lane.updated names its paths")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(paths, ["**/*.rs", "rust-toolchain.toml"]);
    let depends_on: Vec<&str> = format["depends_on"]
        .as_sequence()
        .expect("the file names what its pass depends on")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(depends_on, ["rust-toolchain.toml"]);
    let group = format["concurrency"]["group"].as_str().expect("a group");
    assert!(group.starts_with("aegis-orchestrator-format-"), "{group}");
}

#[test]
fn the_orchestrators_parser_takes_the_formatters_manifest() {
    let yaml = serde_yaml::to_string(&format_pipeline()["spec"]).unwrap();
    WorkflowParser::parse_yaml(&yaml)
        .unwrap_or_else(|e| panic!("the orchestrator's parser refuses format.yaml's spec: {e}"));
}

/// Runs the formatter's step as its container would, in folders of its own,
/// over a tree whose two files are not formatted. `cargo` stands for cargo fmt.
fn run_the_formatter(cargo: &str) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for folder in [
        "bin",
        "src",
        "tmp",
        "workspace/core",
        "workspace/vendor/other",
    ] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    for file in ["core/main.rs", "vendor/other/lib.rs"] {
        std::fs::write(root.join("workspace").join(file), "fn main(){}\n").unwrap();
    }
    let program = root.join("bin/cargo");
    std::fs::write(&program, format!("#!/bin/sh\nset -eu\n{cargo}\n")).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The step's folders become these, each named once before any is filled in.
    let at = |folder: &str| root.join(folder).to_string_lossy().into_owned();
    let script = script_of(&format_pipeline()["spec"]["spec"]["states"]["FORMAT"])
        .replace("/workspace", "@WORKSPACE@")
        .replace("/src", "@SRC@")
        .replace("/tmp", "@TMP@")
        .replace("@WORKSPACE@", &at("workspace"))
        .replace("@SRC@", &at("src"))
        .replace("@TMP@", &at("tmp"));
    let path = std::env::var("PATH").unwrap_or_default();
    std::process::Command::new("sh")
        .arg("-c")
        .arg(script)
        .env("PATH", format!("{}:{path}", at("bin")))
        .output()
        .expect("sh runs")
}

/// What the step prints is what `lanes.import_patch` takes: a tree's file is
/// named `trees/<tree>/<path>`, and a line that begins with `#` is skipped.
/// Another tree's files, under vendor/, are not this tree's to format.
#[test]
fn an_unformatted_file_fails_the_formatter_which_prints_the_patch() {
    let out = run_the_formatter(
        "for f in core/main.rs vendor/other/lib.rs; do\n\
         echo 'fn main() {}' > \"$f\"\n\
         echo \"$PWD/$f\"\n\
         done",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    let patch: Vec<&str> = stdout.lines().filter(|l| !l.starts_with('#')).collect();
    assert_eq!(
        patch,
        [
            "--- a/trees/repos/aegis-orchestrator/core/main.rs",
            "+++ b/trees/repos/aegis-orchestrator/core/main.rs",
            "@@ -1 +1 @@",
            "-fn main(){}",
            "+fn main() {}",
        ],
        "{stderr}"
    );
    assert!(stdout.contains("lanes.import_patch"), "{stdout}");
}

/// rustfmt names a file that another one includes by `#[path]` with `..` in
/// its path. The patch names it as the tree does, and once.
#[test]
fn a_file_named_through_another_folder_is_printed_by_its_own_path() {
    let out = run_the_formatter(
        "mkdir other\n\
         echo 'fn main() {}' > core/main.rs\n\
         echo \"$PWD/other/../core/main.rs\"\n\
         echo \"$PWD/core/main.rs\"",
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    let named: Vec<&str> = stdout.lines().filter(|l| l.starts_with("--- ")).collect();
    assert_eq!(
        named,
        ["--- a/trees/repos/aegis-orchestrator/core/main.rs"],
        "{stdout}{stderr}"
    );
}

#[test]
fn a_formatted_tree_passes_the_formatter() {
    let out = run_the_formatter(":");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Every file is formatted.\n"
    );
}

/// A file the formatter cannot read has not been formatted.
#[test]
fn a_formatter_that_fails_fails_the_step() {
    let out = run_the_formatter("exit 1");
    assert!(!out.status.success());
}

/// Under `set -e` a command in front of `&&` may fail without ending the
/// script. A step whose copy of the tree failed on one file went on in a
/// folder without its files, and failed later with a sentence about another
/// thing (ITEM-566). So the copy stands on a line of its own.
#[test]
fn no_step_copies_its_tree_in_front_of_and() {
    for file in ["ci.yaml", "format.yaml"] {
        let text = read(&format!(".carbon/pipelines/{file}"));
        let hidden: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("cp ") && line.contains("&&"))
            .collect();
        assert!(hidden.is_empty(), "{file}: {hidden:?}");
        assert!(text.contains("\n            cp -a /workspace/. /src/\n"));
    }
}

#[test]
fn the_envelope_is_what_carbon_forge_reads() {
    let ci = ci();
    let mut keys: Vec<String> = ci
        .keys()
        .map(|k| k.as_str().expect("a string key").to_string())
        .collect();
    keys.sort();
    assert_eq!(keys, ["concurrency", "name", "on", "spec"]);
    assert_eq!(key(&ci, "name").and_then(Value::as_str), Some("ci"));
    assert_eq!(
        key(&spec(), "kind").and_then(Value::as_str),
        Some("Workflow"),
        "spec must be an inline AEGIS manifest of kind Workflow"
    );
}

/// One candidate starts the ci of every tree, and a concurrency group's name
/// counts for all of them together: a name that another tree's pipeline also
/// used would let one run cancel the other (zaru ITEM-1341).
#[test]
fn the_concurrency_group_begins_with_the_pipelines_own_name() {
    let ci = ci();
    let group = key(&ci, "concurrency")
        .and_then(|c| c.get("group"))
        .and_then(Value::as_str)
        .expect("ci.yaml names a concurrency group");
    let spec = spec();
    let name = spec["metadata"]["name"].as_str().expect("a name");
    assert_eq!(name, "aegis-orchestrator-ci");
    assert!(
        group.starts_with(&format!("{name}-")),
        "{group} does not begin with {name}-"
    );
}

/// A cut's candidate and a release's start a run, so what is cut or released
/// has been tested. A lane's patch, a landing and the cut itself start none: a
/// lane is run when asked (zaru ITEM-1341). No trigger has a filter.
#[test]
fn only_a_candidate_starts_a_run_by_itself() {
    let on = match key(&ci(), "on") {
        Some(Value::Mapping(m)) => m.clone(),
        other => panic!("ci.yaml's on is not a mapping: {other:?}"),
    };
    let mut events: Vec<&str> = on.keys().map(|k| k.as_str().unwrap()).collect();
    events.sort();
    assert_eq!(events, ["cut.prepared", "manual", "release.prepared"]);
    for (event, filters) in &on {
        let filters = filters.as_mapping().cloned().unwrap_or_default();
        assert!(
            filters.is_empty(),
            "{} filters {:?}: every candidate runs ci",
            event.as_str().unwrap(),
            filters
        );
    }
}

/// The steps run one after another: of every two, one waits for the other.
/// They share one large server with the other trees' runs (zaru ITEM-1341).
#[test]
fn the_steps_run_one_after_another() {
    let spec = spec();
    let states = spec["spec"]["states"].as_mapping().unwrap();
    let mut waits_for = std::collections::BTreeMap::new();
    for name in states.keys() {
        let mut before = std::collections::BTreeSet::new();
        let mut ask = vec![name.as_str().unwrap().to_string()];
        while let Some(state) = ask.pop() {
            let needs = states[state.as_str()]
                .get("needs")
                .and_then(Value::as_sequence)
                .cloned()
                .unwrap_or_default();
            for need in needs {
                let need = need.as_str().unwrap().to_string();
                if before.insert(need.clone()) {
                    ask.push(need);
                }
            }
        }
        waits_for.insert(before.len(), name.as_str().unwrap().to_string());
    }
    // One step waits for none, one for one, one for two and so on.
    assert_eq!(
        waits_for.len(),
        states.len(),
        "steps start together; one of each number waited for: {waits_for:?}"
    );
}

/// `text`, a whole number of `Mi` or `Gi`, in MiB.
fn mebibytes(text: &str) -> u64 {
    let (number, unit) = match text.strip_suffix("Gi") {
        Some(number) => (number, 1024),
        None => (text.strip_suffix("Mi").expect("Mi or Gi"), 1),
    };
    number.parse::<u64>().expect("a whole number") * unit
}

/// A step takes room for itself and its services together, and the large
/// server lends 7 CPUs and 16 GiB: a step that asks for more never starts. The steps
/// run one after another. A step or service that names no size counts as
/// 1 CPU and 2 GiB, so each names its own (zaru ITEM-1939).
#[test]
fn a_step_and_its_services_ask_for_at_most_four_cpus_and_fifteen_gibibytes() {
    let spec = spec();
    for (name, state) in spec["spec"]["states"].as_mapping().unwrap() {
        if state["kind"].as_str() != Some("ContainerRun") {
            continue;
        }
        let services = state
            .get("services")
            .and_then(Value::as_sequence)
            .cloned()
            .unwrap_or_default();
        let (mut cpu, mut memory) = (0, 0);
        for part in std::iter::once(state).chain(&services) {
            let resources = part
                .get("resources")
                .unwrap_or_else(|| panic!("{name:?} has a part without a size: {part:?}"));
            cpu += resources["cpu"].as_u64().expect("a number of millicores");
            memory += mebibytes(resources["memory"].as_str().expect("an amount of memory"));
        }
        assert!(
            cpu <= 4_000 && memory <= 15 * 1024,
            "{name:?} asks for {cpu} millicores and {memory} MiB"
        );
    }
}

/// On 2026-12-26 the compiler of the core's tests took 9 GB with one of 3.5 GB
/// beside it, and one Clippy 6.1 GB. A step's build jobs are what its own
/// memory holds, and cargo's default is one to each processor (zaru ITEM-1939).
#[test]
fn a_steps_build_jobs_fit_its_own_memory() {
    let spec = spec();
    for (name, jobs, gibibytes) in [("TEST", "1", 12), ("CLIPPY", "2", 12), ("DOC", "2", 10)] {
        let state = &spec["spec"]["states"][name];
        assert_eq!(
            state["env"]["CARGO_BUILD_JOBS"].as_str(),
            Some(jobs),
            "{name}"
        );
        let memory = state["resources"]["memory"]
            .as_str()
            .expect("an amount of memory");
        assert!(mebibytes(memory) >= gibibytes * 1024, "{name} has {memory}");
    }
}

/// Keycloak's Java heap may grow to 70% of its container's memory, and it needs
/// about 300 MiB beside the heap. In less than 2 GiB it may be killed late in
/// the run (zaru ITEM-1939).
#[test]
fn keycloak_has_at_least_two_gibibytes() {
    let spec = spec();
    let keycloak = spec["spec"]["states"]["TEST"]["services"]
        .as_sequence()
        .expect("TEST has services")
        .iter()
        .find(|service| service["name"].as_str() == Some("keycloak"))
        .expect("TEST starts Keycloak");
    let memory = keycloak["resources"]["memory"]
        .as_str()
        .expect("an amount of memory");
    assert!(mebibytes(memory) >= 2 * 1024, "Keycloak has {memory}");
}

/// The hours a step waits for room count against the run, and a run that names
/// no limit has six, while the steps' own limits come to almost nine
/// (AEGIS ADR-015, Update of 2026-12-23).
#[test]
fn a_run_may_wait_for_room_for_hours() {
    assert_eq!(spec()["spec"]["timeout"].as_str(), Some("12h"));
}

/// The first lines of every step: the most memory it used, printed at its
/// end; the tree, or it fails, since an empty one could pass and say nothing;
/// and the number of files it sees (zaru ITEM-1341).
#[test]
fn every_step_begins_by_saying_what_it_saw() {
    let first = [
        "set -eu",
        "trap 'echo \"memory-peak $(cat /sys/fs/cgroup/memory.peak || echo unknown)\"' EXIT",
        "[ -n \"$(ls -A /workspace)\" ] || { echo \"the tree is not mounted\"; exit 1; }",
        "echo \"tree-files $(find /workspace ! -type d | wc -l)\"",
    ]
    .join("\n");
    let spec = spec();
    let silent: Vec<&Value> = spec["spec"]["states"]
        .as_mapping()
        .unwrap()
        .iter()
        .filter(|(_, state)| state["kind"].as_str() == Some("ContainerRun"))
        .filter(|(_, state)| !script_of(state).starts_with(&first))
        .map(|(name, _)| name)
        .collect();
    assert!(silent.is_empty(), "{silent:?} do not");
}

/// GitHub's job runs the tests through scripts/ci/run-tests.sh, which fails
/// when a test binary was not run, and then asks who still holds the tests'
/// PostgreSQL, also after a red test. Without the two, a run here could be
/// green where GitHub's is red (zaru ITEM-1939).
#[test]
fn test_runs_the_two_scripts_of_githubs_job() {
    const SERVER: &str = "postgres://postgres@postgres:5432/postgres";
    let spec = spec();
    let test = &spec["spec"]["states"]["TEST"];
    let script = script_of(test);
    let tests = script.find("scripts/ci/run-tests.sh || status=$?");
    // The variable the tests read the server from, by the name TEST gives it.
    let (name, _) = test["env"]
        .as_mapping()
        .expect("TEST has an environment")
        .iter()
        .find(|(_, value)| value.as_str() == Some(SERVER))
        .expect("TEST names the tests' PostgreSQL");
    let name = name.as_str().expect("a variable's name");
    let asks = format!("scripts/ci/held-connections.sh \"${name}\" || status=$?");
    let held = script.find(&asks);
    assert!(tests.is_some() && tests < held, "{script}");
    assert!(script.trim_end().ends_with("exit \"$status\""), "{script}");
}

#[test]
fn the_orchestrators_parser_takes_the_manifest() {
    let yaml = serde_yaml::to_string(&Value::Mapping(spec())).unwrap();
    let workflow = WorkflowParser::parse_yaml(&yaml)
        .unwrap_or_else(|e| panic!("the orchestrator's parser refuses ci.yaml's spec: {e}"));
    assert_eq!(workflow.spec.initial_state.as_str(), "START");
}

/// Every workflow file and its job ids.
fn github_jobs() -> Vec<(String, String)> {
    let mut files: Vec<String> = std::fs::read_dir(format!("{ROOT}/.github/workflows"))
        .expect(".github/workflows exists")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|f| f.ends_with(".yml") || f.ends_with(".yaml"))
        .collect();
    files.sort();
    let mut jobs = Vec::new();
    for file in files {
        let workflow: Value =
            serde_yaml::from_str(&read(&format!(".github/workflows/{file}"))).unwrap();
        for job in workflow["jobs"]
            .as_mapping()
            .unwrap_or_else(|| panic!("{file} has jobs"))
            .keys()
        {
            jobs.push((file.clone(), job.as_str().unwrap().to_string()));
        }
    }
    jobs
}

/// The script of `state`: its command's lines.
fn script_of(state: &Value) -> String {
    let command: Vec<&str> = state["command"]
        .as_sequence()
        .map(|c| c.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    command.join("\n")
}

/// The Debian packages `script` installs.
fn installed_by(script: &str) -> Vec<&str> {
    script
        .lines()
        .filter_map(|line| line.trim().strip_prefix("apt-get install"))
        .flat_map(str::split_whitespace)
        .filter(|word| !word.starts_with('-'))
        .collect()
}

#[test]
fn every_github_job_has_its_state_or_a_reason() {
    let jobs = github_jobs();
    let states = spec()["spec"]["states"]
        .as_mapping()
        .expect("ci.yaml's manifest has states")
        .clone();
    let missing: Vec<String> = jobs
        .iter()
        .filter(|(file, job)| {
            !states.contains_key(Value::String(state_of_job(job)))
                && !NOT_YET.iter().any(|(f, j, _)| f == file && j == job)
        })
        .map(|(file, job)| format!("{file} {job}"))
        .collect();
    assert!(
        missing.is_empty(),
        "GitHub jobs with no state and no reason: {missing:?}"
    );
    for (file, job, _) in NOT_YET {
        assert!(
            jobs.iter().any(|(f, j)| f == file && j == job),
            "NOT_YET names {file} {job}, which .github/workflows has not"
        );
        assert!(
            !states.contains_key(Value::String(state_of_job(job))),
            "{job} is translated now: take it out of NOT_YET"
        );
    }
}

/// The Debian images' apt reads deb.debian.org over http, on port 80, and the
/// `apt-debian` preset admits deb.debian.org on 443 alone, as TLS (AEGIS
/// ADR-169 D5): a state that runs apt-get on such an image points apt at
/// https first, or the network layer refuses every fetch and the state
/// fails (zaru ITEM-1343).
const APT_OVER_HTTPS: &str =
    "sed -i 's|http://deb.debian.org|https://deb.debian.org|g' /etc/apt/sources.list.d/debian.sources";

#[test]
fn apt_fetches_over_https_as_the_apt_debian_preset_admits() {
    let states = spec()["spec"]["states"]
        .as_mapping()
        .expect("ci.yaml's manifest has states")
        .clone();
    let mut refused = Vec::new();
    for (name, state) in &states {
        let name = name.as_str().unwrap_or("?");
        let command: Vec<&str> = state["command"]
            .as_sequence()
            .map(|c| c.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let command = command.join("\n");
        let Some(apt) = command.find("apt-get") else {
            continue;
        };
        match command.find(APT_OVER_HTTPS) {
            Some(https) if https < apt => {}
            _ => refused.push(name.to_string()),
        }
    }
    assert!(
        refused.is_empty(),
        "states that run apt-get before `{APT_OVER_HTTPS}`: {refused:?}"
    );
}

/// The programs the workspace's tests run that the rust image lacks, each
/// with the Debian package that installs it. GitHub's runner had them all;
/// `rust:1-slim-bookworm` has none, so a test that runs one panics there
/// (zaru ITEM-1682).
const TEST_PROGRAMS: &[(&str, &str)] = &[
    ("git", "git"),
    ("openssl", "openssl"),
    ("python3", "python3"),
    ("node", "nodejs"),
    ("sshd and ssh-keygen", "openssh-server"),
    ("kill", "procps"),
    ("psql, for held-connections.sh", "postgresql-client"),
];

#[test]
fn test_installs_every_program_the_tests_run() {
    let script = script_of(&spec()["spec"]["states"]["TEST"]);
    let installed = installed_by(&script);
    let missing: Vec<String> = TEST_PROGRAMS
        .iter()
        .filter(|(_, package)| !installed.contains(package))
        .map(|(program, package)| format!("{program} ({package})"))
        .collect();
    assert!(
        missing.is_empty(),
        "TEST installs no package for: {missing:?}"
    );
}

/// git2's `vendored-openssl` builds OpenSSL from source in a build script,
/// with `perl ./Configure` and `make`. GitHub's runner had both; the rust
/// image has gcc alone, no make, and Debian's perl-base, which lacks the
/// modules Configure loads. So every state that compiles the workspace
/// installs them (zaru ITEM-1343).
#[test]
fn every_state_that_compiles_can_build_the_vendored_openssl() {
    let states = spec()["spec"]["states"]
        .as_mapping()
        .expect("ci.yaml's manifest has states")
        .clone();
    let mut compiling = Vec::new();
    let mut missing = Vec::new();
    for (name, state) in &states {
        let name = name.as_str().unwrap_or("?");
        let script = script_of(state);
        if !["cargo build", "cargo clippy", "cargo doc", "cargo test"]
            .iter()
            .any(|cargo| script.contains(cargo))
        {
            continue;
        }
        compiling.push(name.to_string());
        let installed = installed_by(&script);
        for package in ["make", "perl"] {
            if !installed.contains(&package) {
                missing.push(format!("{name}: {package}"));
            }
        }
    }
    assert_eq!(compiling, ["CLIPPY", "DOC", "TEST", "WRITE_BACK"]);
    assert!(
        missing.is_empty(),
        "states that compile OpenSSL without its build tools: {missing:?}"
    );
}

/// A step runs as root, GitHub's job did not. An sshd started by root exits
/// with "Missing privilege separation directory: /run/sshd" unless that
/// directory exists, and Debian's package leaves it to the init system,
/// which a container has none of. With AEGIS_TEST_SSHD set, every sshd test
/// then fails (zaru ITEM-1343).
#[test]
fn test_makes_the_directory_an_sshd_run_by_root_needs() {
    let script = script_of(&spec()["spec"]["states"]["TEST"]);
    let made = script.find("mkdir -p /run/sshd");
    let tests = script
        .find("scripts/ci/run-tests.sh")
        .expect("TEST runs the tests");
    assert!(
        made.is_some_and(|made| made < tests),
        "TEST does not make /run/sshd before its tests"
    );
}

/// `cargo install` refuses a binary that is already in its root and that its
/// record there does not name. So the audit's own root is cached whole, the
/// record with the binary, never cargo's bin directory alone, or every run
/// after the first fails (zaru ITEM-1343).
#[test]
fn the_audit_tool_is_cached_with_its_install_record() {
    let spec = spec();
    let audit = &spec["spec"]["states"]["RUST_AUDIT"];
    let script = script_of(audit);
    assert!(
        script.contains("cargo install cargo-audit --locked --root /cache/tools"),
        "RUST_AUDIT does not install cargo-audit into a root of its own: {script}"
    );
    let cached: Vec<&str> = audit["cache"]["paths"]
        .as_sequence()
        .map(|p| p.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    assert!(
        cached.contains(&"/cache/tools") && !cached.contains(&"/usr/local/cargo/bin"),
        "RUST_AUDIT does not cache /cache/tools whole: {cached:?}"
    );
}

/// GitHub's audit gives its verdict by cargo-audit's own exit status: red for
/// a vulnerability, green with a printed warning for anything less, on a
/// schedule as on a push. It writes nothing to GitHub, so no setting of the
/// repository, such as issues switched off, can fail it (zaru ITEM-2564).
#[test]
fn githubs_audit_needs_only_to_read_the_tree() {
    let workflow: Value = serde_yaml::from_str(&read(".github/workflows/security.yml")).unwrap();
    let job = &workflow["jobs"]["rust-audit"];
    let granted: Vec<(&str, &str)> = job["permissions"]
        .as_mapping()
        .expect("rust-audit names its permissions")
        .iter()
        .filter_map(|(scope, access)| Some((scope.as_str()?, access.as_str()?)))
        .collect();
    assert_eq!(granted, [("contents", "read")]);

    let steps = job["steps"].as_sequence().expect("rust-audit has steps");
    let actions: Vec<&str> = steps.iter().filter_map(|s| s["uses"].as_str()).collect();
    assert!(
        actions.iter().all(|a| a.starts_with("actions/checkout@")),
        "rust-audit uses an action beside the checkout: {actions:?}"
    );
    let pins = |run: &str| run.contains("sha256sum --check --strict");
    assert!(
        steps.iter().any(|s| s["run"].as_str().is_some_and(pins)),
        "rust-audit does not check the archive it runs"
    );
    let audit = steps.last().expect("rust-audit has a last step");
    assert_eq!(
        audit["run"].as_str().map(str::trim),
        Some("\"$RUNNER_TEMP/bin/cargo-audit\" audit"),
        "rust-audit does not end with the audit's own exit status"
    );
    assert!(audit.get("continue-on-error").is_none());
    assert!(job.get("continue-on-error").is_none());
}

/// A deploy is recorded once it ran, whether or not it then passed, and not
/// when the gate skipped it: a skipped step's outcome is neither. The job that
/// records it is the only one that can speak as this repository, it holds no
/// secret, and it can fail neither the run nor another job.
#[test]
fn a_deploy_is_recorded_by_a_job_of_its_own() {
    let workflow: Value = serde_yaml::from_str(&read(".github/workflows/pipeline.yml")).unwrap();
    let jobs = workflow["jobs"].as_mapping().expect("jobs");

    let deploy = &workflow["jobs"]["deploy"];
    let dispatch = deploy["steps"]
        .as_sequence()
        .expect("deploy has steps")
        .iter()
        .find(|s| s["id"].as_str() == Some("dispatch"))
        .expect("deploy has a step dispatch");
    assert_eq!(
        dispatch["if"].as_str(),
        Some("steps.gate.outputs.deploy == 'true'")
    );
    assert_eq!(
        deploy["outputs"]["deploy"].as_str(),
        Some("${{ steps.dispatch.outcome }}")
    );

    let record = &workflow["jobs"]["record-production"];
    let needs: Vec<&str> = record["needs"]
        .as_sequence()
        .expect("record-production needs the deploy")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(needs, ["deploy"]);
    let when = record["if"].as_str().expect("a condition");
    for part in [
        "!cancelled()",
        "needs.deploy.outputs.deploy == 'success'",
        "needs.deploy.outputs.deploy == 'failure'",
    ] {
        assert!(when.contains(part), "{when} lacks {part}");
    }
    assert_eq!(record["continue-on-error"].as_bool(), Some(true));
    for (name, value) in [
        ("ENVIRONMENT", "production"),
        ("RESULT", "${{ needs.deploy.result }}"),
        ("SHA", "${{ github.sha }}"),
    ] {
        assert_eq!(record["env"][name].as_str(), Some(value), "{name}");
    }
    let steps = record["steps"].as_sequence().expect("steps");
    let last = steps.last().expect("a last step");
    assert_eq!(last["run"].as_str(), Some("scripts/ci/record-deploy.sh"));
    let text = serde_yaml::to_string(record).unwrap();
    assert!(!text.contains("secrets."), "{text}");

    assert!(workflow["permissions"].get("id-token").is_none());
    for (id, job) in jobs {
        let id = id.as_str().expect("a job id");
        let speaks = job
            .get("permissions")
            .is_some_and(|p| p.get("id-token").is_some());
        assert_eq!(speaks, id == "record-production", "{id}");
        let waits = match job.get("needs") {
            Some(Value::Sequence(needs)) => needs.clone(),
            Some(one) => vec![one.clone()],
            None => Vec::new(),
        };
        assert!(
            !waits
                .iter()
                .any(|n| n.as_str() == Some("record-production")),
            "{id} waits for the record"
        );
    }
}

/// TEST's PgBouncer opens connections to its Postgres, so it names it as a
/// peer; without the rule the name does not exist for it and every query
/// through it fails (zaru ITEM-1719).
#[test]
fn the_pgbouncer_service_names_its_postgres_as_a_peer() {
    let spec = spec();
    let services = spec["spec"]["states"]["TEST"]["services"]
        .as_sequence()
        .expect("TEST has services")
        .clone();
    let pgbouncer = services
        .iter()
        .find(|s| s["name"].as_str() == Some("pgbouncer"))
        .expect("TEST runs pgbouncer");
    assert_eq!(pgbouncer["env"]["DB_HOST"].as_str(), Some("postgres"));
    let peer = &pgbouncer["network"]["peers"][0];
    assert_eq!(peer["service"].as_str(), Some("postgres"));
    assert_eq!(peer["ports"][0].as_u64(), Some(5432));
}

/// GitHub's Test job starts two SeaweedFS filers on one PostgreSQL store for
/// the write-back queue's tests. Without a step that does, those tests skip on
/// Carbon and nothing says so (zaru ITEM-726).
#[test]
fn the_write_back_tests_run_against_two_filers_on_one_store() {
    let spec = spec();
    let state = &spec["spec"]["states"]["WRITE_BACK"];
    assert!(
        script_of(state).contains("--test seaweedfs_write_back_e2e"),
        "{state:?}"
    );
    // By the end of its name: a file of the joined program that spells one of
    // these variables out is taken for one that reads it.
    let env = state["env"]
        .as_mapping()
        .expect("WRITE_BACK has an environment");
    let given = |end: &str| {
        env.iter()
            .find(|(name, _)| name.as_str().is_some_and(|name| name.ends_with(end)))
            .and_then(|(_, value)| value.as_str())
    };
    assert_eq!(given("_SEAWEEDFS_WRITE_BACK_E2E"), Some("1"));
    for (end, filer) in [
        ("_SEAWEEDFS_FILER_A", "seaweedfs-a"),
        ("_SEAWEEDFS_FILER_B", "seaweedfs-b"),
    ] {
        assert_eq!(given(end), Some(format!("http://{filer}:8888").as_str()));
        let service = state["services"]
            .as_sequence()
            .expect("WRITE_BACK has services")
            .iter()
            .find(|s| s["name"].as_str() == Some(filer))
            .unwrap_or_else(|| panic!("WRITE_BACK runs no {filer}"));
        assert_eq!(
            service["env"]["WEED_POSTGRES2_HOSTNAME"].as_str(),
            Some("postgres")
        );
        // A name exists for a service only where it names it as a peer.
        assert!(
            service["network"]["peers"]
                .as_sequence()
                .is_some_and(|peers| peers
                    .iter()
                    .any(|peer| peer["service"].as_str() == Some("postgres"))),
            "{filer} cannot reach its store"
        );
    }
}

/// Every image a state or service pulls is ours or our mirror's
/// (scripts/ci/base-images.sh), or a template naming a built image.
#[test]
fn every_image_is_pulled_from_our_registry() {
    fn walk(v: &Value, at: &str, out: &mut Vec<String>) {
        match v {
            Value::Mapping(m) => {
                for (k, v) in m {
                    let k = k.as_str().unwrap_or("?");
                    if k == "image" {
                        if let Some(image) = v.as_str() {
                            if !image.contains("{{") && !image.starts_with("ghcr.io/100monkeys-ai/")
                            {
                                out.push(format!("{at}.{k}: {image}"));
                            }
                        }
                    }
                    walk(v, &format!("{at}.{k}"), out);
                }
            }
            Value::Sequence(s) => {
                for (i, v) in s.iter().enumerate() {
                    walk(v, &format!("{at}[{i}]"), out);
                }
            }
            _ => {}
        }
    }
    let mut refused = Vec::new();
    walk(&Value::Mapping(spec()), "spec", &mut refused);
    assert!(
        refused.is_empty(),
        "images not from ghcr.io/100monkeys-ai/: {refused:?}"
    );
}
