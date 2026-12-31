// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Model steps: a `ContainerRun` whose `image` is `model:<class>/<name>`,
//! resolved through the runtime registry's `spec.models` (ADR-143 M3 to M6,
//! S1, S2, G1).
//!
//! - The registry refuses a model image named without a digest when it loads,
//!   and `resolve_model` answers a `model:` reference or refuses an unknown one.
//! - The parser checks a `model:` reference's form and gives a model step no
//!   network: it declares no `network` block, and one that does is refused
//!   (AEGIS ADR-169 D1).
//! - Resolution replaces the reference with the registry's pinned image.
//! - The built-in `transcribe-audio` parses and resolves; each whisper image's
//!   tag in the stack template is the one its Dockerfile's versions give for
//!   one of the builds `pipeline.yml` publishes (the default build, and the
//!   speaker-turn build of ADR-143's Update S8).

use aegis_orchestrator_core::domain::runtime_registry::StandardRuntimeRegistry;
use aegis_orchestrator_core::domain::workflow::{StateKind, StateName, Workflow};
use aegis_orchestrator_core::infrastructure::workflow_parser::WorkflowParser;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DIGEST: &str = "sha256:5f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn registry_yaml(models: &str) -> String {
    format!(
        r#"
apiVersion: aegis.ai/v1
kind: RuntimeRegistry
metadata:
  name: test-registry
spec:
  registry_url: docker.io
  runtimes:
    python:
      "3.11":
        image: "python:3.11-slim"
  models:
{models}
"#
    )
}

fn whisper_registry() -> StandardRuntimeRegistry {
    let models = format!(
        r#"    speech-to-text:
      whisper-base:
        image: "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@{DIGEST}"
        description: "Speech to text"
        resources:
          cpu: 2000
          memory: "1Gi"
          timeout: "10m"
      whisper-small-en-tdrz:
        image: "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-small.en-tdrz@{DIGEST}"
        description: "Speech to text with speaker turns"
        resources:
          cpu: 2000
          memory: "2Gi"
          timeout: "10m""#
    );
    StandardRuntimeRegistry::from_yaml_str(&registry_yaml(&models))
        .expect("a registry whose model is pinned by digest loads")
}

fn model_workflow(network_line: &str) -> String {
    format!(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Workflow
metadata:
  name: model-step-test
  version: "1.0.0"
spec:
  initial_state: TRANSCRIBE
  states:
    TRANSCRIBE:
      kind: ContainerRun
      name: "Transcribe"
      image: "model:speech-to-text/whisper-base"
      command: ["transcribe", "/input/a.wav", "--out", "/output/transcript.txt"]
{network_line}
      transitions:
        - condition: exit_code_zero
          target: DONE
        - condition: exit_code_non_zero
          target: FAILED
    DONE:
      kind: Action
      action: update_blackboard
      args:
        note: "echo done"
      transitions: []
    FAILED:
      kind: Action
      action: update_blackboard
      args:
        note: "echo failed"
      transitions: []
"#
    )
}

fn container_state(workflow: &Workflow, state: &str) -> StateKind {
    workflow.spec.states[&StateName::new(state).unwrap()]
        .kind
        .clone()
}

/// M4: a model image without an `@sha256:` digest is refused at load.
#[test]
fn a_model_image_without_a_digest_is_refused_at_load() {
    let models = r#"    speech-to-text:
      whisper-base:
        image: "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base""#;
    let result = StandardRuntimeRegistry::from_yaml_str(&registry_yaml(models));
    assert_eq!(
        result.map(|_| ()).map_err(|e| e.to_string()),
        Err("model 'speech-to-text/whisper-base' must name its image by digest".to_string())
    );
}

/// M4: a digest that is not 64 hexadecimal characters is no digest.
#[test]
fn a_model_image_with_a_malformed_digest_is_refused_at_load() {
    let models = r#"    speech-to-text:
      whisper-base:
        image: "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@sha256:digest-filled-later""#;
    let result = StandardRuntimeRegistry::from_yaml_str(&registry_yaml(models));
    assert_eq!(
        result.map(|_| ()).map_err(|e| e.to_string()),
        Err("model 'speech-to-text/whisper-base' must name its image by digest".to_string())
    );
}

/// M4: a reference with a digest and no tag is refused: the image is named by
/// a tag and a digest.
#[test]
fn a_model_image_with_a_digest_and_no_tag_is_refused_at_load() {
    let models = format!(
        r#"    speech-to-text:
      whisper-base:
        image: "ghcr.io/100monkeys-ai/aegis-model-whisper@{DIGEST}""#
    );
    let result = StandardRuntimeRegistry::from_yaml_str(&registry_yaml(&models));
    assert_eq!(
        result.map(|_| ()).map_err(|e| e.to_string()),
        Err("model 'speech-to-text/whisper-base' must name its image by digest".to_string())
    );
}

/// M4: `resolve_model` answers a `model:` reference with the pinned entry.
#[test]
fn resolve_model_answers_the_pinned_entry() {
    let entry = whisper_registry()
        .resolve_model("model:speech-to-text/whisper-base")
        .expect("the model resolves");
    assert_eq!(
        entry.image,
        format!("ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@{DIGEST}")
    );
    let resources = entry.resources.expect("the entry carries resources");
    assert_eq!(resources.timeout, Some(Duration::from_secs(600)));
}

/// M6: an unknown model is refused with the registry's list.
#[test]
fn resolve_model_refuses_an_unknown_model() {
    let refusal = whisper_registry()
        .resolve_model("model:speech-to-text/whisper-large")
        .map(|_| ())
        .map_err(|e| e.to_string());
    assert_eq!(
        refusal,
        Err(
            "unknown model 'speech-to-text/whisper-large'; the models are speech-to-text/whisper-base, speech-to-text/whisper-small-en-tdrz"
                .to_string()
        )
    );
}

/// M5, ADR-169 D1: a model step declares no network, so it has none.
#[test]
fn a_model_step_has_no_network() {
    let workflow = WorkflowParser::parse_yaml(&model_workflow("")).expect("the model step parses");
    match container_state(&workflow, "TRANSCRIBE") {
        StateKind::ContainerRun { network, image, .. } => {
            assert_eq!(network, None);
            assert_eq!(image, "model:speech-to-text/whisper-base");
        }
        other => panic!("expected a ContainerRun, got {other:?}"),
    }
}

/// M5, ADR-169 D1: a model step declaring a network is refused at parse.
#[test]
fn a_model_step_with_a_network_is_refused() {
    let refusal = WorkflowParser::parse_yaml(&model_workflow(
        "      network:\n        egress:\n          - host: huggingface.co\n            ports: [443]\n            protocol: tls",
    ))
    .map(|_| ())
    .map_err(|e| e.to_string());
    let message = refusal.expect_err("a model step with a network is refused");
    assert!(
        message.contains("a model step runs with no network; remove its network block"),
        "refusal was: {message}"
    );
}

/// A `model:` reference that is not `model:<class>/<name>` is refused at parse.
#[test]
fn a_malformed_model_reference_is_refused() {
    let yaml =
        model_workflow("").replace("model:speech-to-text/whisper-base", "model:whisper-base");
    let message = WorkflowParser::parse_yaml(&yaml)
        .map(|_| ())
        .expect_err("a malformed model reference is refused")
        .to_string();
    assert!(
        message.contains("a model image is named model:<class>/<name>, not 'model:whisper-base'"),
        "refusal was: {message}"
    );
}

/// M3, M4: resolution replaces the reference with the pinned image, and the
/// registry's resources apply to a state that sets none.
#[test]
fn resolution_gives_the_step_the_pinned_image_and_the_models_resources() {
    let mut workflow =
        WorkflowParser::parse_yaml(&model_workflow("")).expect("the model step parses");
    workflow
        .resolve_model_images(Some(&whisper_registry()))
        .expect("the model step resolves");
    match container_state(&workflow, "TRANSCRIBE") {
        StateKind::ContainerRun {
            image,
            resources,
            network,
            ..
        } => {
            assert_eq!(
                image,
                format!(
                    "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@{DIGEST}"
                )
            );
            let resources = resources.expect("the model's resources apply");
            assert_eq!(resources.cpu, Some(2000));
            assert_eq!(resources.memory.as_deref(), Some("1Gi"));
            assert_eq!(resources.timeout, Some(Duration::from_secs(600)));
            // M5: the resolved step carries an explicit deny-all, so the
            // workflow's spec.network never reaches it (aa ITEM-17).
            assert_eq!(
                network,
                Some(Box::new(
                    aegis_orchestrator_core::domain::network_policy::NetworkPolicy::deny_all()
                ))
            );
        }
        other => panic!("expected a ContainerRun, got {other:?}"),
    }
}

/// M6: resolution of an unknown model is refused with M6's sentence.
#[test]
fn resolution_refuses_an_unknown_model() {
    let yaml = model_workflow("").replace("whisper-base", "whisper-large");
    let mut workflow = WorkflowParser::parse_yaml(&yaml).expect("the form is right");
    let message = workflow
        .resolve_model_images(Some(&whisper_registry()))
        .expect_err("an unknown model is refused")
        .to_string();
    assert!(
        message.contains(
            "unknown model 'speech-to-text/whisper-large'; the models are speech-to-text/whisper-base"
        ),
        "refusal was: {message}"
    );
}

/// M6: with no registry, a model image is refused with M6's sentence and an
/// empty list.
#[test]
fn resolution_without_a_registry_refuses_a_model_image() {
    let mut workflow =
        WorkflowParser::parse_yaml(&model_workflow("")).expect("the model step parses");
    let message = workflow
        .resolve_model_images(None)
        .expect_err("no registry, no model")
        .to_string();
    assert!(
        message.contains("unknown model 'speech-to-text/whisper-base'; the models are none"),
        "refusal was: {message}"
    );
}

/// S2: the built-in `transcribe-audio` parses, is labelled built-in, and
/// resolves against a registry carrying the whisper model.
#[test]
fn transcribe_audio_template_parses_and_resolves() {
    let yaml =
        std::fs::read_to_string(repo_root().join("cli/templates/workflows/transcribe-audio.yaml"))
            .expect("the transcribe-audio template exists");
    let mut workflow = WorkflowParser::parse_yaml(&yaml).expect("the template parses");
    assert_eq!(workflow.metadata.name, "transcribe-audio");
    assert_eq!(
        workflow.metadata.labels.get("builtin").map(String::as_str),
        Some("true")
    );
    workflow
        .resolve_model_images(Some(&whisper_registry()))
        .expect("the template's model step resolves");
    // S8b: two model steps, the base model and the speaker-turn model.
    let mut model_steps: Vec<String> = workflow
        .spec
        .states
        .values()
        .filter_map(|state| match &state.kind {
            StateKind::ContainerRun { image, .. } => Some(image.clone()),
            _ => None,
        })
        .collect();
    model_steps.sort();
    assert_eq!(
        model_steps,
        vec![
            format!("ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@{DIGEST}"),
            format!(
                "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-small.en-tdrz@{DIGEST}"
            ),
        ]
    );

    // The stack template's own registry resolves it to the published image.
    let template_registry = StandardRuntimeRegistry::from_file(
        repo_root().join("cli/templates/stack/runtime-registry.yaml"),
    )
    .expect("the stack template's registry loads");
    let mut workflow = WorkflowParser::parse_yaml(&yaml).expect("the template parses");
    workflow
        .resolve_model_images(Some(&template_registry))
        .expect("the template's model step resolves in the stack registry");
    let mut images: Vec<String> = workflow
        .spec
        .states
        .values()
        .filter_map(|state| match &state.kind {
            StateKind::ContainerRun { image, .. } => Some(image.clone()),
            _ => None,
        })
        .collect();
    images.sort();
    assert_eq!(
        images,
        vec![
            "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-base@sha256:7ef552f84197b3c6a03efe059254e95517a05cf949e3454c04a9336a5090c88f".to_string(),
            "ghcr.io/100monkeys-ai/aegis-model-whisper:whisper-cpp-1.9.4-small.en-tdrz@sha256:bc770238d3b881d0ba9baa35ca9583241563c8677e566a0999b4bed4b6aba0c7".to_string(),
        ]
    );
}

/// One whisper image `pipeline.yml` builds and publishes: the
/// `WHISPER_MODEL` it builds (its step's `env`, else the Dockerfile's
/// default), its step's `env`, and its run script.
struct WhisperBuild {
    model: String,
    env: std::collections::BTreeMap<String, String>,
    run: String,
}

fn dockerfile_arg(dockerfile: &str, name: &str) -> String {
    dockerfile
        .lines()
        .find_map(|line| line.strip_prefix(&format!("ARG {name}=")))
        .unwrap_or_else(|| panic!("the Dockerfile names no {name}"))
        .to_string()
}

/// Every step of `pipeline.yml` that builds `docker/Dockerfile.model-whisper`.
fn whisper_builds() -> Vec<WhisperBuild> {
    let dockerfile =
        std::fs::read_to_string(repo_root().join("docker/Dockerfile.model-whisper")).unwrap();
    let pipeline: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(repo_root().join(".github/workflows/pipeline.yml")).unwrap(),
    )
    .unwrap();
    let mut builds = Vec::new();
    for (_, job) in pipeline["jobs"].as_mapping().unwrap() {
        let Some(steps) = job["steps"].as_sequence() else {
            continue;
        };
        for step in steps {
            let Some(run) = step["run"].as_str() else {
                continue;
            };
            if !run.contains("docker/Dockerfile.model-whisper") {
                continue;
            }
            let env: std::collections::BTreeMap<String, String> = step["env"]
                .as_mapping()
                .map(|m| {
                    m.iter()
                        .map(|(k, v)| {
                            (
                                k.as_str().unwrap().to_string(),
                                v.as_str().unwrap_or_default().to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let model = env
                .get("WHISPER_MODEL")
                .cloned()
                .unwrap_or_else(|| dockerfile_arg(&dockerfile, "WHISPER_MODEL"));
            builds.push(WhisperBuild {
                model,
                env,
                run: run.to_string(),
            });
        }
    }
    builds
}

/// The version tag `pipeline.yml` gives a whisper build:
/// `whisper-cpp-<WHISPER_CPP_VERSION>-<its WHISPER_MODEL>`.
fn whisper_tag(model: &str) -> String {
    let dockerfile =
        std::fs::read_to_string(repo_root().join("docker/Dockerfile.model-whisper")).unwrap();
    format!(
        "whisper-cpp-{}-{}",
        dockerfile_arg(&dockerfile, "WHISPER_CPP_VERSION"),
        model
    )
}

/// S1, M4, S8a: each whisper entry of the stack template names a tag
/// `whisper-cpp-<WHISPER_CPP_VERSION>-<WHISPER_MODEL>` that
/// `docker/Dockerfile.model-whisper`'s versions give for one of the builds
/// `pipeline.yml` publishes, with the digest of that publish; the
/// Dockerfile's default build is one of them.
#[test]
fn each_template_whisper_tag_is_the_dockerfiles_versions_for_its_build() {
    let dockerfile =
        std::fs::read_to_string(repo_root().join("docker/Dockerfile.model-whisper")).unwrap();
    let published: Vec<String> = whisper_builds()
        .iter()
        .map(|build| whisper_tag(&build.model))
        .collect();
    assert!(
        published.contains(&whisper_tag(&dockerfile_arg(&dockerfile, "WHISPER_MODEL"))),
        "pipeline.yml does not publish the Dockerfile's default build: {published:?}"
    );
    let template =
        std::fs::read_to_string(repo_root().join("cli/templates/stack/runtime-registry.yaml"))
            .unwrap();
    let named: Vec<String> = template
        .lines()
        .filter_map(|line| {
            line.split("ghcr.io/100monkeys-ai/aegis-model-whisper:")
                .nth(1)
        })
        .map(|rest| rest.split(['@', '"']).next().unwrap().to_string())
        .collect();
    assert!(!named.is_empty(), "the template names no whisper image");
    for tag in &named {
        assert!(
            published.contains(tag),
            "the template names {tag}, which pipeline.yml does not publish: {published:?}"
        );
    }
}

/// S8a: `pipeline.yml` builds and pushes the speaker-turn image beside the
/// first, from the same Dockerfile, with the tinydiarize model's name, its
/// sha256 and its location at the pinned revision as build arguments, under
/// the tag `whisper-cpp-1.9.4-small.en-tdrz`.
#[test]
fn the_pipeline_publishes_the_tdrz_tag_with_its_build_arguments() {
    let builds = whisper_builds();
    let tdrz = builds
        .iter()
        .find(|build| build.model == "small.en-tdrz")
        .unwrap_or_else(|| {
            panic!(
                "pipeline.yml builds no small.en-tdrz whisper image; it builds {:?}",
                builds.iter().map(|b| b.model.as_str()).collect::<Vec<_>>()
            )
        });
    assert_eq!(whisper_tag(&tdrz.model), "whisper-cpp-1.9.4-small.en-tdrz");
    assert_eq!(
        tdrz.env.get("WHISPER_MODEL_SHA256").map(String::as_str),
        Some("ceac3ec06d1d98ef71aec665283564631055fd6129b79d8e1be4f9cc33cc54b4")
    );
    assert_eq!(
        tdrz.env.get("WHISPER_MODEL_URL").map(String::as_str),
        Some("https://huggingface.co/akashmjn/tinydiarize-whisper.cpp/resolve/d44ba793fc67e509623a88a409723311fa677744/ggml-small.en-tdrz.bin")
    );
    for arg in [
        r#"--build-arg WHISPER_MODEL="$WHISPER_MODEL""#,
        r#"--build-arg WHISPER_MODEL_SHA256="$WHISPER_MODEL_SHA256""#,
        r#"--build-arg WHISPER_MODEL_URL="$WHISPER_MODEL_URL""#,
        r#"version_tag="whisper-cpp-${engine_version}-${WHISPER_MODEL}""#,
        r#"podman push --digestfile"#,
    ] {
        assert!(
            tdrz.run.contains(arg),
            "the small.en-tdrz build's script lacks {arg}"
        );
    }
}

/// A model image that fails to build holds up no deploy of the core (ci
/// 51322446175): no job the `deploy` job needs, directly or through another,
/// builds one.
#[test]
fn the_deploy_job_waits_for_no_model_image() {
    let pipeline: serde_yaml::Value = serde_yaml::from_str(
        &std::fs::read_to_string(repo_root().join(".github/workflows/pipeline.yml")).unwrap(),
    )
    .unwrap();
    let mut waiting = vec!["deploy".to_string()];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(name) = waiting.pop() {
        if !seen.insert(name.clone()) {
            continue;
        }
        let job = &pipeline["jobs"][name.as_str()];
        assert!(job.is_mapping(), "pipeline.yml has no job {name}");
        for need in job["needs"].as_sequence().into_iter().flatten() {
            waiting.push(need.as_str().unwrap().to_string());
        }
        for step in job["steps"].as_sequence().into_iter().flatten() {
            let run = step["run"].as_str().unwrap_or_default();
            assert!(
                !run.contains("docker/Dockerfile.model-whisper"),
                "the core's deploy waits for job {name}, which builds a model image"
            );
        }
    }
    assert!(seen.len() > 2, "the deploy job needs nothing: {seen:?}");
}

fn pipeline() -> serde_yaml::Value {
    serde_yaml::from_str(
        &std::fs::read_to_string(repo_root().join(".github/workflows/pipeline.yml")).unwrap(),
    )
    .unwrap()
}

/// The jobs whose steps push an image built from `dockerfile`.
fn publishers_of(pipeline: &serde_yaml::Value, dockerfile: &str) -> Vec<String> {
    let mut jobs = Vec::new();
    for (name, job) in pipeline["jobs"].as_mapping().unwrap() {
        for step in job["steps"].as_sequence().into_iter().flatten() {
            let run = step["run"].as_str().unwrap_or_default();
            if run.contains(dockerfile) && run.contains("podman push") {
                jobs.push(name.as_str().unwrap().to_string());
            }
        }
    }
    jobs
}

/// PgBouncer's image is named by digest where it is used, so a deploy of the
/// core never uses the one its own run pushes and does not wait for it (zaru
/// ITEM-1893). The document renderer's and the git step's are named by their
/// version's tag, so a core that names a new version is deployed only once
/// that image is there.
#[test]
fn the_deploy_job_waits_for_the_images_named_by_tag_and_no_other() {
    let pipeline = pipeline();
    let needs = pipeline["jobs"]["deploy"]["needs"].as_sequence().unwrap();
    let waits_for = |jobs: &[String]| {
        assert_eq!(jobs.len(), 1, "published once: {jobs:?}");
        needs
            .iter()
            .any(|need| need.as_str() == Some(jobs[0].as_str()))
    };
    for (dockerfile, waits) in [
        ("docker/Dockerfile.pgbouncer", false),
        ("docker/Dockerfile.document-renderer", true),
        ("docker/Dockerfile.git", true),
    ] {
        let jobs = publishers_of(&pipeline, dockerfile);
        assert_eq!(waits_for(&jobs), waits, "{dockerfile}, pushed by {jobs:?}");
    }
}

/// The Test job's services start beside the build of the tests, which takes
/// ten minutes, and are waited for before a test runs (zaru ITEM-1893).
#[test]
fn the_test_jobs_services_start_while_the_tests_compile() {
    let pipeline = pipeline();
    let steps = pipeline["jobs"]["test"]["steps"].as_sequence().unwrap();
    let position = |name: &str| {
        steps
            .iter()
            .position(|step| step["name"].as_str() == Some(name))
            .unwrap_or_else(|| panic!("the Test job has no step {name:?}"))
    };
    let build = position("Build the tests");
    let mut waited: Vec<String> = Vec::new();
    for (step, name) in [
        ("Start Keycloak", "keycloak"),
        ("Start PgBouncer", "pgbouncer"),
        ("Start SeaweedFS", "seaweedfs"),
    ] {
        let at = position(step);
        assert!(at < build, "{step} comes after the build");
        let shell = steps[at]["shell"].as_str().unwrap_or_default();
        let wanted = format!("scripts/ci/in-background.sh start {name} {{0}}");
        assert!(
            shell.ends_with(&wanted),
            "{step} holds up the build: shell {shell:?}"
        );
        waited.push(name.to_string());
    }
    let wait = position("Wait for the services");
    assert!(build < wait && wait < position("Run tests"));
    let wanted = format!("scripts/ci/in-background.sh wait {}", waited.join(" "));
    assert_eq!(
        steps[wait]["run"].as_str().map(str::trim),
        Some(wanted.as_str())
    );
}

/// G1, M4: the whisper image is a CPU build whose base is pinned by digest and
/// whose engine source and weights are checked by `sha256sum -c`.
#[test]
fn the_whisper_dockerfile_is_pinned_and_cpu_only() {
    let dockerfile =
        std::fs::read_to_string(repo_root().join("docker/Dockerfile.model-whisper")).unwrap();
    let lower = dockerfile.to_lowercase();
    assert!(!lower.contains("cuda"), "the image names cuda");
    assert!(!lower.contains("nvidia"), "the image names nvidia");
    assert!(
        dockerfile
            .lines()
            .any(|line| line.starts_with("ARG BASE_IMAGE=") && line.contains("@sha256:")),
        "the base is not pinned by digest"
    );
    assert!(
        dockerfile.matches("sha256sum -c").count() >= 2,
        "the engine source and the weights are not both checked"
    );
}

/// M5 (aa ITEM-17): a model step runs with no network whatever the
/// workflow's `spec.network` admits. A model step declares no `network`
/// block of its own, so before this it inherited the workflow's policy
/// (`NetworkPolicy::for_state`, `(Some(workflow), None)`) and ran with egress
/// beside the person's attachments.
#[test]
fn a_model_step_runs_with_no_network_under_a_workflow_that_admits_egress() {
    use aegis_orchestrator_core::application::temporal_mapper::TemporalWorkflowMapper;
    use aegis_orchestrator_core::domain::tenant::TenantId;

    let yaml = model_workflow("").replace(
        "spec:\n  initial_state: TRANSCRIBE",
        "spec:\n  network:\n    egress:\n      - host: api.example.com\n        protocol: tls\n        ports: [443]\n  initial_state: TRANSCRIBE",
    );
    let mut workflow = WorkflowParser::parse_yaml(&yaml)
        .expect("a workflow with spec.network and a model step parses");
    assert!(
        workflow.spec.network.is_some(),
        "the test's workflow declares spec.network"
    );
    workflow
        .resolve_model_images(Some(&whisper_registry()))
        .expect("the model step resolves");
    let definition =
        TemporalWorkflowMapper::to_temporal_definition(&workflow, &TenantId::consumer())
            .expect("the workflow maps");
    let transcribe = &definition.states["TRANSCRIBE"];
    assert_eq!(
        transcribe.container_run_network, None,
        "the model step was sent to the worker with the workflow's egress: {:?}",
        transcribe.container_run_network
    );
}
