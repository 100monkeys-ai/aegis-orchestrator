// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! This repository's Carbon pipelines (zaru ITEM-726; Carbon Forge ADR-0216,
//! ADR-0217 D2.2 and D4).
//!
//! `.carbon/pipelines/ci.yaml` is `.github/workflows/pipeline.yml`'s checks
//! translated onto AEGIS: one inline manifest that Carbon Forge dispatches
//! on every landing and every cut, and on a lane only when asked (`on:
//! manual`), never on each of its patches. These tests read it as the
//! two readers that will run it read it:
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
    ("security.yml", "codeql", CODEQL),
    ("crates-publish.yml", "verify", ON_A_TAG),
    ("crates-publish.yml", "publish-core", ON_A_TAG),
    ("crates-publish.yml", "publish-swarm", ON_A_TAG),
    ("crates-publish.yml", "publish-sdk", ON_A_TAG),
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

/// A lane's patch starts no run: a lane is run when asked, once it is ready
/// to land (Jeshua, 2026-12-23, zaru ITEM-1341). No trigger has a filter.
#[test]
fn every_lane_landing_and_cut_starts_a_run() {
    let on = match key(&ci(), "on") {
        Some(Value::Mapping(m)) => m.clone(),
        other => panic!("ci.yaml's on is not a mapping: {other:?}"),
    };
    let mut events: Vec<&str> = on.keys().map(|k| k.as_str().unwrap()).collect();
    events.sort();
    assert_eq!(events, ["cut.taken", "lane.landed", "manual"]);
    for (event, filters) in &on {
        let filters = filters.as_mapping().cloned().unwrap_or_default();
        assert!(
            filters.is_empty(),
            "{} filters {:?}: every landing and cut runs ci",
            event.as_str().unwrap(),
            filters
        );
    }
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
    assert_eq!(compiling, ["CLIPPY", "DOC", "TEST"]);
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
    let tests = script.find("cargo test").expect("TEST runs cargo test");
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
