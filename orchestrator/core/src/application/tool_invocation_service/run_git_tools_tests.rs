// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A run's git tools on the tool path (AEGIS ADR-136 G7, G7a to G7c, G8,
//! G8a, G13a, G13b): the four tools listed and offered, the label resolved
//! against the run's repositories, the run's own commit, status and push on
//! the binding it holds, the answers, the rows published, and no part of the
//! credential in any of them.
//!
//! The run's repository is a binding of a SeaweedFS-shaped volume, cloned
//! and worked by the git step's own script run by the host's shell
//! (`HostShellRunner`), from a git server that demands a password
//! (`GitTestServer`); the password sits in the binding's URL, where the
//! clone path takes it as the credential.
//!
//! | Scenario | Test |
//! |---|---|
//! | The tools and their schemas | `the_four_git_tools_are_listed_with_schemas_declaring_repository_and_binding_id` |
//! | Offered to an agent naming them | `an_agent_naming_the_git_tools_with_an_admitting_context_is_offered_them` |
//! | A label the run did not mount | `a_label_the_run_did_not_mount_is_refused_and_no_binding_id_is_read` |
//! | No label, one repository | `a_call_naming_no_repository_in_a_one_repository_run_answers_that_repository` |
//! | No label, two repositories | `a_call_naming_no_repository_in_a_two_repository_run_is_refused_with_the_labels` |
//! | Commit, and the clean tree | `the_run_commits_on_the_binding_it_holds_and_a_clean_tree_answers_its_sentence` |
//! | Status | `status_answers_the_work_branch_clean_or_changed_and_its_head` |
//! | Push, and the credential | `the_run_pushes_only_its_work_branch_and_no_part_of_the_token_is_anywhere` |
//! | A push waits for its person | `a_push_waits_for_its_person_and_the_remote_does_not_change` |
//! | A non-fast-forward | `a_push_the_remote_refuses_as_not_a_fast_forward_answers_its_sentence_and_pushes_nothing` |
//! | A gated push's card | `a_gated_pushs_card_shows_the_commits_it_sends_and_sends_those` |
//! | A commit after the card | `an_approved_push_whose_branch_moved_after_the_card_pushes_nothing` |
//! | The person as author (G5d) | `a_commit_inside_a_run_started_by_a_person_with_a_name_and_email_is_authored_as_them` |
//! | No person's name, as before (G5d) | `a_run_started_with_no_identity_commits_as_before` |
//! | The address in the events | `each_git_calls_event_names_the_address_the_call_used` |
//! | A clone's credential, in a run | `a_clone_in_a_run_takes_only_the_github_connection_the_run_chose` |
//! | The run's own choice | `a_clone_in_a_run_goes_on_with_the_github_connection_the_run_chose` |
//! | The run's own choice, on another host | `a_clone_in_a_run_takes_the_runs_github_connection_only_to_github_com` |
//! | A clone outside a run, as before | `a_persons_own_clone_outside_a_run_takes_their_credential` |
//! | The run's container (Carbon Forge DEC-34, clause 2) | `a_runs_container_is_given_no_part_of_the_credential_its_push_uses` |
//! | What that test reads is the container's | `a_value_a_manifest_puts_in_its_environment_is_seen_in_the_container` |

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock as StdRwLock};

use async_trait::async_trait;
use futures::Stream;
use serde_json::{json, Value};
use std::pin::Pin;

use crate::application::agent::AgentLifecycleService;
use crate::application::correlated_activity_stream::normalize_domain_event;
use crate::application::execution::{ExecutionService, StandardExecutionService};
use crate::application::git_clone_executor::{
    EphemeralCliEngine, EphemeralCliPaths, GitCloneExecutor,
};
use crate::application::git_repo_service::{GitRepoService, PersonProfiles, RunRepositories};
use crate::application::git_test_server::{
    files_holding, holds_any_part_of, GitTestServer, HostShellRunner,
};
use crate::application::nfs_gateway::NfsVolumeRegistry;
use crate::application::tool_approval_service::ToolApprovalService;
use crate::application::tool_invocation_service::{ToolInvocationResult, ToolInvocationService};
use crate::application::user_volume_service::UserVolumeService;
use crate::application::volume_manager::VolumeService;
use crate::domain::agent::{Agent, AgentId, AgentManifest, AgentStatus, VolumeSpec};
use crate::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialGrant, CredentialMetadata,
    CredentialProvider, CredentialScope, CredentialStatus, CredentialType, GrantTarget,
    OAuthPendingState, UserCredentialBinding,
};
use crate::domain::events::{ExecutionEvent, StorageEvent};
use crate::domain::execution::{Execution, ExecutionId, ExecutionInput, Iteration};
use crate::domain::fsal::{AegisFSAL, EventPublisher};
use crate::domain::git_repo::{
    default_work_branch, CloneStrategy, GitRef, GitRepoBinding, GitRepoBindingId,
    GitRepoBindingRepository, GitRepoStatus, RunRepository,
};
use crate::domain::repository::{AgentVersion, RepositoryError, VolumeRepository};
use crate::domain::runtime::{ContainerStepRunner, InstanceId};
use crate::domain::seal_session::{CallerAnswer, SealSessionError};
use crate::domain::secrets::{SecretPath, SecretStore, SensitiveString};
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::SecurityContext;
use crate::domain::shared_kernel::{TenantId, VolumeId};
use crate::domain::tool_approval::{
    ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
};
use crate::domain::volume::{
    AccessMode, FilerEndpoint, StorageClass, Volume, VolumeBackend, VolumeMount, VolumeOwnership,
};
use crate::infrastructure::event_bus::{DomainEvent, EventBus, EventReceiver};
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::InMemoryVolumeRepository;
use crate::infrastructure::seal::middleware::SealMiddleware;
use crate::infrastructure::seal::session_repository::InMemorySealSessionRepository;
use crate::infrastructure::secrets_manager::{SecretsManager, TestSecretStore};
use crate::infrastructure::security_context::InMemorySecurityContextRepository;
use crate::infrastructure::storage::LocalHostStorageProvider;
use crate::infrastructure::tool_router::ToolRouter;

const CONTEXT: &str = "git-tools-test-context";
const USER: &str = "git-tools-user";
const GIT_USER: &str = "x-access-token";
const LABEL: &str = "app";
const NOT_ONE: &str = "repository 'other' is not one of this run's repositories";
const CLEAN: &str = "nothing to commit: working tree is clean";
/// A credential of `USER`'s, and one the tests never store.
const CONNECTION: &str = "4f6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
const OTHER_CONNECTION: &str = "5a6b1c1e-2d3a-4b5c-8d7e-9f0a1b2c3d4e";
const NO_GITHUB_CHOSEN: &str = "This run has no profile that names your GitHub. Choose a profile that names it, then start the run again.";
const NOT_THE_RUNS: &str = "The credential named for this repository is not one this run chose.";
const GITHUB_ONLY: &str = "A GitHub credential is used only for a repository on github.com; this repository is on another host.";

/// A password no other value in the test resembles.
fn token() -> String {
    format!("Zt9{}", uuid::Uuid::new_v4().simple())
}

// ---------------------------------------------------------------------------
// The catalogue
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_four_git_tools_are_listed_with_schemas_declaring_repository_and_binding_id() {
    let router = ToolRouter::new(ToolRouter::builtin_dispatchers());
    let tools = router.list_tools().await.unwrap();
    let mut wrong = Vec::new();
    for (name, extra, required) in [
        ("aegis.git.status", None, Vec::<&str>::new()),
        ("aegis.git.diff", Some("staged"), vec![]),
        ("aegis.git.commit", Some("message"), vec!["message"]),
        ("aegis.git.push", None, vec![]),
    ] {
        let Some(tool) = tools.iter().find(|t| t.name == name) else {
            wrong.push(format!("{name} is not listed"));
            continue;
        };
        let properties = &tool.input_schema["properties"];
        for key in ["repository", "binding_id"] {
            if !properties[key].is_object() {
                wrong.push(format!("{name} does not declare `{key}`"));
            }
        }
        if let Some(extra) = extra {
            if !properties[extra].is_object() {
                wrong.push(format!("{name} does not declare `{extra}`"));
            }
        }
        for forbidden in ["ref", "remote"] {
            if properties.get(forbidden).is_some() {
                wrong.push(format!("{name} declares `{forbidden}`"));
            }
        }
        let declared: Vec<&str> = tool.input_schema["required"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if declared != required {
            wrong.push(format!("{name} requires {declared:?}, not {required:?}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("; "));
}

#[tokio::test]
async fn an_agent_naming_the_git_tools_with_an_admitting_context_is_offered_them() {
    let harness = Harness::new(None).await;
    let offered = harness
        .service
        .get_available_tools_for_agent_run(
            &harness.tenant,
            harness.agent_id,
            harness.execution,
            CONTEXT,
        )
        .await
        .expect("the agent's tools are listed");
    let names: Vec<&str> = offered.iter().map(|t| t.name.as_str()).collect();
    let missing: Vec<&str> = [
        "aegis.git.status",
        "aegis.git.diff",
        "aegis.git.commit",
        "aegis.git.push",
    ]
    .into_iter()
    .filter(|name| !names.contains(name))
    .collect();
    assert!(
        missing.is_empty(),
        "the agent was not offered {missing:?}; it was offered {names:?}"
    );
}

// ---------------------------------------------------------------------------
// Inside a run
// ---------------------------------------------------------------------------

/// A label the run did not mount is refused, and a `binding_id` is never
/// read inside a run: a call naming only a `binding_id` the run was never
/// given answers the run's own repository (AEGIS ADR-136 G7, ADR-141's
/// Update of 2026-10-15, clause (3)).
#[tokio::test]
async fn a_label_the_run_did_not_mount_is_refused_and_no_binding_id_is_read() {
    let harness = Harness::new(None).await;
    let mut wrong = Vec::new();
    for tool in [
        "aegis.git.status",
        "aegis.git.diff",
        "aegis.git.commit",
        "aegis.git.push",
    ] {
        let other = harness
            .call(
                tool,
                json!({"repository": "other", "message": "m", "binding_id": harness.binding.0.to_string()}),
            )
            .await;
        if told(&other) != NOT_ONE {
            wrong.push(format!("{tool} with label `other`: {}", told(&other)));
        }
    }
    // A binding id the run was never given: were it read, the call would be
    // refused as a binding not found; it answers the run's own repository.
    let elsewhere = || json!({"binding_id": uuid::Uuid::new_v4().to_string(), "message": "m"});
    let status = harness.call("aegis.git.status", elsewhere()).await;
    match &status {
        Ok(ToolInvocationResult::Direct(v)) if v["repository"] == json!(LABEL) => {}
        other => wrong.push(format!(
            "aegis.git.status by binding_id alone: {}",
            told(other)
        )),
    }
    let diff = harness.call("aegis.git.diff", elsewhere()).await;
    if !matches!(&diff, Ok(ToolInvocationResult::Direct(v)) if v["diff"].is_string()) {
        wrong.push(format!(
            "aegis.git.diff by binding_id alone: {}",
            told(&diff)
        ));
    }
    let commit = harness.call("aegis.git.commit", elsewhere()).await;
    if told(&commit) != CLEAN {
        wrong.push(format!(
            "aegis.git.commit by binding_id alone: {}",
            told(&commit)
        ));
    }
    let push = harness.call("aegis.git.push", elsewhere()).await;
    match &push {
        Ok(ToolInvocationResult::Direct(v)) if v["branch"] == json!(harness.branch) => {}
        other => wrong.push(format!(
            "aegis.git.push by binding_id alone: {}",
            told(other)
        )),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A run holding one repository answers a git call that names none as if
/// its label had been named, for each of the four tools (ADR-141's Update of
/// 2026-10-15, clause (1)).
#[tokio::test]
async fn a_call_naming_no_repository_in_a_one_repository_run_answers_that_repository() {
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let harness = Harness::new(Some((&server, &secret))).await;
    let mut wrong = Vec::new();

    let named = harness
        .call("aegis.git.status", json!({"repository": LABEL}))
        .await;
    for args in [json!({}), json!({"repository": ""})] {
        let status = harness.call("aegis.git.status", args.clone()).await;
        match (&status, &named) {
            (Ok(ToolInvocationResult::Direct(v)), Ok(ToolInvocationResult::Direct(n)))
                if v == n && v["repository"] == json!(LABEL) => {}
            _ => wrong.push(format!(
                "aegis.git.status {args}: {}, not as named: {}",
                told(&status),
                told(&named)
            )),
        }
    }

    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    git(&harness.tree(), &["add", "CHANGE.md"]);
    let named = harness
        .call(
            "aegis.git.diff",
            json!({"repository": LABEL, "staged": true}),
        )
        .await;
    let diff = harness
        .call("aegis.git.diff", json!({"staged": true}))
        .await;
    match (&diff, &named) {
        (Ok(ToolInvocationResult::Direct(v)), Ok(ToolInvocationResult::Direct(n)))
            if v == n && v["diff"].as_str().unwrap_or_default().contains("CHANGE.md") => {}
        _ => wrong.push(format!(
            "aegis.git.diff {{}}: {}, not as named: {}",
            told(&diff),
            told(&named)
        )),
    }

    let committed = harness
        .call("aegis.git.commit", json!({"message": "m"}))
        .await;
    let sha = match &committed {
        Ok(ToolInvocationResult::Direct(v)) => v["commit_sha"].as_str().unwrap_or("").to_string(),
        other => {
            wrong.push(format!("aegis.git.commit {{message}}: {}", told(other)));
            String::new()
        }
    };
    if !sha.is_empty() && git(&harness.tree(), &["rev-parse", "HEAD"]) != sha {
        wrong.push(format!("aegis.git.commit answered {sha}, not HEAD"));
    }

    let pushed = harness.call("aegis.git.push", json!({})).await;
    match &pushed {
        Ok(ToolInvocationResult::Direct(v))
            if *v == json!({"branch": harness.branch, "remote_url": server.url()}) =>
        {
            let remote = remote_heads(&server, &secret);
            if remote.get(&format!("refs/heads/{}", harness.branch)) != Some(&sha) {
                wrong.push(format!(
                    "the work branch is not on the remote at {sha}: {remote:?}"
                ));
            }
        }
        other => wrong.push(format!("aegis.git.push {{}}: {}", told(other))),
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A run holding two repositories refuses a git call that names none, with
/// the run's labels in its order (ADR-141's Update of 2026-10-15, clause
/// (2)).
#[tokio::test]
async fn a_call_naming_no_repository_in_a_two_repository_run_is_refused_with_the_labels() {
    let harness = Harness::new_also(&["lib"]).await;
    let refused = harness.call("aegis.git.status", json!({})).await;
    assert_eq!(
        told(&refused),
        "name one of this run's repositories by its label: app, lib",
        "a call naming no repository in a run of two"
    );
    let named = harness
        .call("aegis.git.status", json!({"repository": LABEL}))
        .await;
    assert_eq!(
        direct(&named)["repository"],
        json!(LABEL),
        "a run of two still answers a label it holds"
    );
}

#[tokio::test]
async fn the_run_commits_on_the_binding_it_holds_and_a_clean_tree_answers_its_sentence() {
    let mut harness = Harness::new(None).await;
    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    let committed = harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "the run's change"}),
        )
        .await;
    let sha = match &committed {
        Ok(ToolInvocationResult::Direct(v)) => v["commit_sha"].as_str().unwrap_or("").to_string(),
        other => panic!(
            "the run's commit on the binding it holds failed: {}",
            told(other)
        ),
    };
    assert_eq!(sha.len(), 40, "the commit answered {committed:?}");
    assert_eq!(
        git(&harness.tree(), &["rev-parse", "HEAD"]),
        sha,
        "HEAD is not the commit answered"
    );
    assert_eq!(
        git(&harness.tree(), &["symbolic-ref", "--short", "HEAD"]),
        harness.branch,
        "the commit is not on the work branch"
    );
    let rows = harness.rows();
    let expected = format!(
        "Committed {sha} on branch {} of repository {LABEL} as User",
        harness.branch
    );
    assert!(
        rows.iter()
            .any(|(kind, line)| kind == "repository_committed" && *line == expected),
        "no row `{expected}` among {rows:?}"
    );

    let again = harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "nothing"}),
        )
        .await;
    match &again {
        Err(SealSessionError::Answered {
            answer: CallerAnswer::Conflict(sentence),
            ..
        }) if sentence == CLEAN => {}
        other => panic!("a clean tree answered {}, not `{CLEAN}`", told(other)),
    }
}

/// AEGIS ADR-136 G5d: a commit inside a run started by a person whose
/// profile has a name and an email is authored "name <email>", on a volume
/// (the git step) and on a host directory (libgit2), and its row names them.
#[tokio::test]
async fn a_commit_inside_a_run_started_by_a_person_with_a_name_and_email_is_authored_as_them() {
    let mut wrong = Vec::new();
    for host in [false, true] {
        let arm = if host { "host directory" } else { "volume" };
        let mut harness =
            Harness::new_with(None, host, Some(("Ada Lovelace", "ada@example.com"))).await;
        std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
        let committed = harness
            .call(
                "aegis.git.commit",
                json!({"repository": LABEL, "message": "the person's change"}),
            )
            .await;
        let sha = direct(&committed)["commit_sha"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let author = git(&harness.tree(), &["log", "-1", "--format=%an <%ae>"]);
        if author != "Ada Lovelace <ada@example.com>" {
            wrong.push(format!("on a {arm} the commit is authored `{author}`"));
        }
        let expected = format!(
            "Committed {sha} on branch {} of repository {LABEL} as Ada Lovelace",
            harness.branch
        );
        let rows = harness.rows();
        if !rows
            .iter()
            .any(|(kind, line)| kind == "repository_committed" && *line == expected)
        {
            wrong.push(format!("on a {arm} no row `{expected}` among {rows:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "the run's commit is not authored as its person: {wrong:?}"
    );
}

/// AEGIS ADR-136 G5d: a run whose person has no name and email to read
/// commits as before, "User <user@aegis.local>".
#[tokio::test]
async fn a_run_started_with_no_identity_commits_as_before() {
    let mut harness = Harness::new(None).await;
    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    let committed = harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "the run's change"}),
        )
        .await;
    let sha = direct(&committed)["commit_sha"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        git(&harness.tree(), &["log", "-1", "--format=%an <%ae>"]),
        "User <user@aegis.local>",
        "a run with no person's name and email does not commit as before"
    );
    let expected = format!(
        "Committed {sha} on branch {} of repository {LABEL} as User",
        harness.branch
    );
    let rows = harness.rows();
    assert!(
        rows.iter()
            .any(|(kind, line)| kind == "repository_committed" && *line == expected),
        "no row `{expected}` among {rows:?}"
    );
}

#[tokio::test]
async fn status_answers_the_work_branch_clean_or_changed_and_its_head() {
    let harness = Harness::new(None).await;
    let head = git(&harness.tree(), &["rev-parse", "HEAD"]);
    let clean = harness
        .call("aegis.git.status", json!({"repository": LABEL}))
        .await;
    assert_eq!(
        direct(&clean),
        json!({"repository": LABEL, "branch": harness.branch, "status": "clean", "last_commit_sha": head}),
        "the status of a clean tree"
    );
    std::fs::write(harness.tree().join("NEW.md"), "new\n").unwrap();
    let changed = harness
        .call("aegis.git.status", json!({"repository": LABEL}))
        .await;
    assert_eq!(
        direct(&changed)["status"],
        json!("changed"),
        "the status of a changed tree: {changed:?}"
    );
}

/// AEGIS ADR-136 G4a, G7: a child of the run's agent, and a child of that
/// child, work on the repository that their run holds. The records are as the
/// database answers them, each naming only its parent.
#[tokio::test]
async fn an_execution_below_the_runs_agent_works_on_the_runs_repository() {
    let mut harness = Harness::new(None).await;
    let first = harness
        .service
        .execution_service
        .get_execution_unscoped(harness.execution)
        .await
        .unwrap();
    let below = |above: &Execution| {
        let mut child =
            Execution::new_child(harness.agent_id, above.input.clone(), 1, above).unwrap();
        child.hierarchy.path = vec![child.id];
        child.hierarchy.depth = 1;
        child
    };
    let second = below(&first);
    let third = below(&second);
    let calling = [("a child", second.id), ("a child's child", third.id)];
    harness.service.execution_service = Arc::new(Executions {
        given: HashMap::from([(first.id, first), (second.id, second), (third.id, third)]),
        started: std::sync::OnceLock::new(),
    });
    for (who, id) in calling {
        harness.execution = id;
        let status = harness
            .call("aegis.git.status", json!({"repository": LABEL}))
            .await;
        match &status {
            Ok(ToolInvocationResult::Direct(v)) if v["repository"] == json!(LABEL) => {}
            other => panic!("{who} of the run's agent was answered: {}", told(other)),
        }
    }
}

#[tokio::test]
async fn the_run_pushes_only_its_work_branch_and_no_part_of_the_token_is_anywhere() {
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let mut harness = Harness::new(Some((&server, &secret))).await;
    // A second local branch the push must not send.
    git(&harness.tree(), &["branch", "not-for-the-remote"]);
    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    let committed = harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "the run's change"}),
        )
        .await;
    let sha = direct(&committed)["commit_sha"]
        .as_str()
        .unwrap()
        .to_string();
    let pushed = harness
        .call(
            "aegis.git.push",
            json!({"repository": LABEL, "ref": "main", "remote": "elsewhere"}),
        )
        .await;
    assert_eq!(
        direct(&pushed),
        json!({"branch": harness.branch, "remote_url": server.url()}),
        "the push's answer"
    );
    let remote = remote_heads(&server, &secret);
    assert_eq!(
        remote.get(&format!("refs/heads/{}", harness.branch)),
        Some(&sha),
        "the work branch is not on the remote at the run's commit: {remote:?}"
    );
    assert_eq!(
        remote.get("refs/heads/main"),
        Some(&server.head()),
        "main moved"
    );
    assert!(
        !remote.contains_key("refs/heads/not-for-the-remote"),
        "a branch other than the work branch was pushed: {remote:?}"
    );

    let events = harness.events();
    let branch_url = format!(
        "{}/tree/{}",
        server.url().trim_end_matches(".git"),
        harness.branch
    );
    let expected = format!(
        "Pushed branch {} of repository {LABEL} to {branch_url}",
        harness.branch
    );
    let lines: Vec<String> = events
        .iter()
        .map(|e| normalize_domain_event(e, None).message)
        .collect();
    assert!(
        lines.contains(&expected),
        "no row `{expected}` among {lines:?}"
    );
    let mut holding = Vec::new();
    for (what, text) in [
        ("the commit's result", format!("{committed:?}")),
        ("the push's result", format!("{pushed:?}")),
        ("the events", format!("{events:?}")),
        (
            "the events' rows",
            serde_json::to_string(
                &events
                    .iter()
                    .map(|e| normalize_domain_event(e, None))
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        ),
    ] {
        if holds_any_part_of(&text, &secret) {
            holding.push(what);
        }
    }
    assert!(holding.is_empty(), "the token is in {holding:?}");
}

/// The event of each git call that reached the remote names the address the
/// call used, for a tree on a volume and on a host directory, and holds no
/// part of the credential.
#[tokio::test]
async fn each_git_calls_event_names_the_address_the_call_used() {
    for host in [false, true] {
        let arm = if host { "host directory" } else { "volume" };
        let secret = token();
        let server = GitTestServer::start(GIT_USER, &secret);
        let mut harness = Harness::new_on(Some((&server, &secret)), host).await;
        std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
        for (tool, args) in [
            (
                "aegis.git.commit",
                json!({"repository": LABEL, "message": "the run's change"}),
            ),
            ("aegis.git.push", json!({"repository": LABEL})),
        ] {
            harness
                .call(tool, args)
                .await
                .unwrap_or_else(|e| panic!("{tool} on a {arm}: {e:?}"));
        }
        let repositories = harness.service.git_repo_service.clone().unwrap();
        repositories.release_run(harness.execution.0);
        repositories
            .refresh_repo(&harness.binding, &harness.tenant, USER)
            .await
            .unwrap_or_else(|e| panic!("the refresh on a {arm}: {e}"));

        let events = harness.events();
        let address_in = |act: &str| {
            events.iter().find_map(|event| {
                let stored = match event {
                    DomainEvent::GitRepo(event) => serde_json::to_value(event),
                    DomainEvent::Execution(event) => serde_json::to_value(event),
                    _ => return None,
                };
                Some(stored.unwrap().get(act)?["remote_used"].clone())
            })
        };
        let mut acts = vec!["PushCompleted", "RepositoryPushed", "RefreshCompleted"];
        if !host {
            // The host directory's tree is cloned by the test itself.
            acts.push("CloneCompleted");
        }
        for act in acts {
            assert_eq!(
                address_in(act),
                Some(json!(server.url())),
                "{act} on a {arm}"
            );
        }
        assert!(
            !holds_any_part_of(&format!("{events:?}"), &secret),
            "an event on a {arm} holds the credential"
        );
    }
}

#[tokio::test]
async fn a_push_waits_for_its_person_and_the_remote_does_not_change() {
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let mut harness = Harness::new(Some((&server, &secret))).await;
    // A person who has made no standing choice.
    let approvals = ToolApprovalService::new(
        Arc::new(InMemoryToolApprovalRepository::new()),
        Arc::new(EventBus::new(64)),
    );
    harness.service = harness.service.with_tool_approvals(Arc::new(approvals));
    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "the run's change"}),
        )
        .await
        .expect("the run's commit");
    let before = remote_heads(&server, &secret);
    let pushed = harness
        .call("aegis.git.push", json!({"repository": LABEL}))
        .await;
    assert_eq!(
        direct(&pushed)["status"],
        json!("approval_pending"),
        "the push did not wait: {pushed:?}"
    );
    assert_eq!(
        remote_heads(&server, &secret),
        before,
        "the remote changed before the person answered"
    );
}

#[tokio::test]
async fn a_push_the_remote_refuses_as_not_a_fast_forward_answers_its_sentence_and_pushes_nothing() {
    for host in [false, true] {
        refused_push_on(host).await;
    }
}

/// A non-fast-forward over HTTP, on a volume (the step) or on a host
/// directory (libgit2, whose remote answers the refusal per reference).
async fn refused_push_on(host: bool) {
    let arm = if host { "host directory" } else { "volume" };
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let harness = Harness::new_on(Some((&server, &secret)), host).await;
    // The remote's copy of the work branch gains a commit the run does not
    // have.
    let other = tempfile::tempdir().unwrap();
    let url = with_user_info(&server.url(), &secret);
    git(other.path(), &["clone", "--quiet", &url, "c"]);
    let clone = other.path().join("c");
    git(&clone, &["checkout", "-b", &harness.branch]);
    std::fs::write(clone.join("THEIRS.md"), "theirs\n").unwrap();
    git(&clone, &["add", "THEIRS.md"]);
    git(&clone, &["commit", "-m", "theirs"]);
    git(&clone, &["push", "--quiet", "origin", &harness.branch]);
    let theirs = git(&clone, &["rev-parse", "HEAD"]);

    std::fs::write(harness.tree().join("OURS.md"), "ours\n").unwrap();
    harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": "ours"}),
        )
        .await
        .unwrap_or_else(|e| panic!("{arm}: the run's commit: {e:?}"));
    let pushed = harness
        .call("aegis.git.push", json!({"repository": LABEL}))
        .await;
    let sentence = format!(
        "the remote branch '{}' has commits this run does not have; nothing was pushed",
        harness.branch
    );
    match &pushed {
        Err(SealSessionError::Answered {
            answer: CallerAnswer::Conflict(told),
            ..
        }) if *told == sentence => {}
        other => panic!(
            "{arm}: the refused push answered {}, not `{sentence}`",
            told(other)
        ),
    }
    assert_eq!(
        remote_heads(&server, &secret).get(&format!("refs/heads/{}", harness.branch)),
        Some(&theirs),
        "{arm}: the remote's branch moved"
    );
}

// ---------------------------------------------------------------------------
// A clone's credential
// ---------------------------------------------------------------------------

/// Inside a run, a clone naming a credential takes the GitHub connection
/// the run's `contexts` chose and no other: anything else is refused, no
/// repository is made and the address is not called.
#[tokio::test]
async fn a_clone_in_a_run_takes_only_the_github_connection_the_run_chose() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "https://localhost:{}/o/r.git",
        listener.local_addr().unwrap().port()
    );
    let mut wrong = Vec::new();
    for (chose, contexts, provider, sentence) in [
        ("nothing", None, "github", NO_GITHUB_CHOSEN),
        (
            "no GitHub connection",
            Some(json!({ "github": null })),
            "github",
            NO_GITHUB_CHOSEN,
        ),
        (
            "another GitHub connection",
            Some(json!({ "github": OTHER_CONNECTION })),
            "github",
            NOT_THE_RUNS,
        ),
        (
            "it for another server",
            Some(json!({ "nuclear-notes": CONNECTION })),
            "nuclear-notes",
            NO_GITHUB_CHOSEN,
        ),
    ] {
        let harness = Harness::choosing(contexts).await;
        harness.connection(provider, true).await;
        let cloned = harness
            .call(
                "aegis.git.clone",
                json!({ "repo_url": url, "label": "r", "credential_binding_id": CONNECTION }),
            )
            .await;
        if told(&cloned) != sentence {
            wrong.push(format!("a run that chose {chose}: {}", told(&cloned)));
        }
        let made = harness.bindings.bindings.read().unwrap().len();
        if made != 1 {
            wrong.push(format!(
                "a run that chose {chose} holds {made} repositories, not its own one"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if listener.accept().is_ok() {
            wrong.push(format!("a run that chose {chose} called the address"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The GitHub connection the run chose is the clone's credential, and the
/// clone goes on. Its token is not stored here, so the clone ends when it
/// is read and no host is called.
#[tokio::test]
async fn a_clone_in_a_run_goes_on_with_the_github_connection_the_run_chose() {
    let harness =
        Harness::choosing(Some(json!({ "github": [OTHER_CONNECTION, CONNECTION] }))).await;
    harness.connection("github", false).await;
    let cloned = harness
        .call(
            "aegis.git.clone",
            json!({
                "repo_url": "https://github.com/o/r.git",
                "label": "r",
                "credential_binding_id": CONNECTION
            }),
        )
        .await;
    assert_eq!(
        direct(&cloned)["credential_binding_id"],
        json!(CONNECTION),
        "the clone did not take the connection the run chose"
    );
    harness.assert_clone_went_on().await;
}

/// The GitHub connection the run chose is for github.com alone: a clone
/// naming it for an address on another host is refused, no repository is
/// made and the address is not called.
#[tokio::test]
async fn a_clone_in_a_run_takes_the_runs_github_connection_only_to_github_com() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!(
        "https://localhost:{}/o/r.git",
        listener.local_addr().unwrap().port()
    );
    let harness = Harness::choosing(Some(json!({ "github": CONNECTION }))).await;
    harness.connection("github", true).await;
    let cloned = harness
        .call(
            "aegis.git.clone",
            json!({ "repo_url": url, "label": "r", "credential_binding_id": CONNECTION }),
        )
        .await;
    // A clone that was started calls the address from a task of its own.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let called = listener.accept().is_ok();
    let made = harness.bindings.bindings.read().unwrap().len();
    assert_eq!(told(&cloned), GITHUB_ONLY);
    assert_eq!(made, 1, "the run holds a repository beside its own one");
    assert!(!called, "the address was called");
}

/// A clone made by a person's own session, whose execution has no record,
/// takes any active credential of theirs, as before.
#[tokio::test]
async fn a_persons_own_clone_outside_a_run_takes_their_credential() {
    let harness = Harness::choosing(None).await;
    harness.connection("github", false).await;
    let kind = crate::domain::iam::IdentityKind::ConsumerUser {
        zaru_tier: crate::domain::iam::ZaruTier::Pro,
        tenant_id: harness.tenant.clone(),
    };
    let person = crate::domain::iam::UserIdentity {
        sub: USER.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: kind.clone(),
    };
    let mut args = json!({
        "repo_url": "https://github.com/o/r.git",
        "label": "r",
        "credential_binding_id": CONNECTION
    });
    let cloned = harness
        .service
        .try_dispatch_aegis_tool(
            "aegis.git.clone",
            &mut args,
            ExecutionId::new(),
            harness.agent_id,
            0,
            &[],
            &security_context(),
            Some(&person),
            &crate::domain::iam::TenantScope::new(harness.tenant.clone(), kind),
            None,
            None,
            &crate::domain::execution::ProfileChain::default(),
            None,
        )
        .await
        .expect("the clone tool is dispatched");
    assert_eq!(
        direct(&cloned)["credential_binding_id"],
        json!(CONNECTION),
        "a person's own clone did not take their credential"
    );
    harness.assert_clone_went_on().await;
}

// ---------------------------------------------------------------------------
// A clone's git_ref
// ---------------------------------------------------------------------------

/// An address nothing answers at, so a clone that is started ends at once.
const NOBODY_ANSWERS: &str = "https://localhost:1/o/r.git";

/// A `git_ref` the clone tool cannot read is refused with the form it takes,
/// and no repository is made: it does not become `main`.
#[tokio::test]
async fn a_clone_whose_git_ref_cannot_be_read_is_refused_and_makes_nothing() {
    let harness = Harness::choosing(None).await;
    let mut wrong = Vec::new();
    for git_ref in [
        json!({"type": "branch", "value": "develop"}),
        json!({"kind": "Branch", "value": "develop"}),
        json!({"kind": "branch"}),
        json!({"kind": "tag", "value": 1}),
        json!({"kind": "branch", "value": " "}),
        json!({"Branch": "develop"}),
        json!("develop"),
        json!({}),
    ] {
        let cloned = harness
            .call(
                "aegis.git.clone",
                json!({ "repo_url": NOBODY_ANSWERS, "label": "r", "git_ref": git_ref }),
            )
            .await;
        let answer = told(&cloned);
        if answer
            != "'git_ref' cannot be read: it is {\"kind\": \"branch\", \"value\": \"<name>\"}, \
                and 'kind' is \"branch\", \"tag\" or \"commit\"; nothing was cloned"
        {
            wrong.push(format!("{git_ref}: {answer}"));
        }
        let made = harness.bindings.bindings.read().unwrap().len();
        if made != 1 {
            wrong.push(format!(
                "{git_ref}: the person holds {made} repositories, not the run's one"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Each form the clone tool takes is the repository's own ref.
#[tokio::test]
async fn a_clone_takes_the_branch_tag_or_commit_its_git_ref_names() {
    for (git_ref, kept) in [
        (
            json!({"kind": "branch", "value": "develop"}),
            json!({"Branch": "develop"}),
        ),
        (
            json!({"kind": "tag", "value": "v1.0.0"}),
            json!({"Tag": "v1.0.0"}),
        ),
        (
            json!({"kind": "commit", "value": "0123abc"}),
            json!({"Commit": "0123abc"}),
        ),
    ] {
        let harness = Harness::choosing(None).await;
        let cloned = harness
            .call(
                "aegis.git.clone",
                json!({ "repo_url": NOBODY_ANSWERS, "label": "r", "git_ref": git_ref }),
            )
            .await;
        assert_eq!(direct(&cloned)["git_ref"], kept, "{git_ref}");
    }
}

// ---------------------------------------------------------------------------
// At the approval gate (AEGIS ADR-126, ADR-151)
// ---------------------------------------------------------------------------

type Gate = crate::application::tool_approval_service::ToolApprovalService;
type GateRows =
    crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;

/// `aegis.git.push` waiting for its person on this harness's node, with the
/// gate and its rows.
fn gating_pushes(mut harness: Harness) -> (Harness, Arc<Gate>, Arc<GateRows>) {
    let rows = Arc::new(GateRows::new());
    let gate = Arc::new(Gate::new(rows.clone(), Arc::new(EventBus::new(64))));
    harness.service.tool_router = Arc::new(
        ToolRouter::new(ToolRouter::builtin_dispatchers()).with_tool_capabilities(&[
            crate::domain::node_config::ToolCapabilityConfig {
                tool_pattern: "aegis.git.push".to_string(),
                requires_approval: true,
                binding_argument: None,
                version_argument: None,
                approval_summary: None,
            },
        ]),
    );
    harness.service = harness.service.with_tool_approvals(gate.clone());
    (harness, gate, rows)
}

/// The one call the gate holds for `USER`.
async fn held(
    rows: &GateRows,
    tenant: &TenantId,
) -> crate::domain::tool_approval::ToolApprovalRequest {
    use crate::domain::tool_approval::ToolApprovalRepository;
    let mut held = rows
        .list_requests_for_user(
            tenant,
            USER,
            false,
            None,
            crate::domain::tool_approval::RequestPage::ALL,
            crate::domain::tool_approval::RequestFields::Whole,
        )
        .await
        .unwrap();
    assert_eq!(held.len(), 1, "the gate holds {} calls", held.len());
    held.remove(0)
}

/// The run commits one file named `name` with `message`; its commit.
async fn commits(harness: &Harness, name: &str, message: &str) -> String {
    std::fs::write(harness.tree().join(name), "a line\n").unwrap();
    let committed = harness
        .call(
            "aegis.git.commit",
            json!({"repository": LABEL, "message": message}),
        )
        .await;
    direct(&committed)["commit_sha"]
        .as_str()
        .expect("a commit")
        .to_string()
}

#[tokio::test]
async fn a_gated_pushs_card_shows_the_commits_it_sends_and_sends_those() {
    for host in [false, true] {
        let secret = token();
        let server = GitTestServer::start(GIT_USER, &secret);
        let (harness, gate, rows) =
            gating_pushes(Harness::new_on(Some((&server, &secret)), host).await);
        let one = commits(&harness, "ONE.md", "Add the first file").await;
        let two = commits(&harness, "TWO.md", "Add the second file").await;
        // A tree that claims the second commit has no first one: the push
        // sends both, so the card must show both.
        git(&harness.tree(), &["replace", "--graft", &two, "HEAD~2"]);

        // What the model says of the commits is not what the card shows.
        let asked = harness
            .call(
                "aegis.git.push",
                json!({"repository": LABEL, "commits": "nothing much", "head": "0"}),
            )
            .await;
        assert_eq!(direct(&asked)["status"], "approval_pending", "host: {host}");
        let row = held(&rows, &harness.tenant).await;
        for shown in [
            format!("repository: {LABEL}"),
            format!("branch: {}", harness.branch),
            format!("{} Add the first file", &one[..12]),
            format!("{} Add the second file (", &two[..12]),
            format!("head: {two}"),
        ] {
            assert!(
                row.summary.contains(&shown),
                "host: {host}: the card does not show `{shown}`: {}",
                row.summary
            );
        }
        for hidden in ["nothing much", secret.as_str()] {
            assert!(!row.summary.contains(hidden), "the card shows `{hidden}`");
        }
        assert_eq!(row.arguments["head"], json!(two), "host: {host}");

        let decided = gate
            .decide(
                row.id,
                &harness.tenant,
                USER,
                crate::domain::tool_approval::ToolApprovalDecision::Once,
                &harness.service,
            )
            .await
            .expect("the answer is taken");
        assert_eq!(decided.error, None, "host: {host}");
        assert_eq!(
            remote_heads(&server, &secret).get(&format!("refs/heads/{}", harness.branch)),
            Some(&two),
            "host: {host}: the remote does not hold the commits shown"
        );
    }
}

/// Inside a run no remote is read, so the card names the one the push goes
/// to, not the caller's words.
#[tokio::test]
async fn a_gated_pushs_card_names_the_remote_it_goes_to() {
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let (harness, _gate, rows) = gating_pushes(Harness::new(Some((&server, &secret))).await);
    commits(&harness, "ONE.md", "Add the first file").await;
    let remote = "origin\nbranch: another\ncommits: 1 since the run began";
    let asked = harness
        .call(
            "aegis.git.push",
            json!({"repository": LABEL, "remote": remote}),
        )
        .await;
    assert_eq!(direct(&asked)["status"], "approval_pending");
    let row = held(&rows, &harness.tenant).await;
    assert_eq!(row.arguments["remote"], json!("origin"));
    assert!(!row.summary.contains("another"), "{}", row.summary);
}

/// A gated push that names no last commit was shown to nobody.
#[tokio::test]
async fn a_gated_push_that_names_no_commit_is_refused() {
    use crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED;
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let (harness, _gate, _rows) = gating_pushes(Harness::new(Some((&server, &secret))).await);
    commits(&harness, "ONE.md", "Add the first file").await;
    let kind = crate::domain::iam::IdentityKind::ConsumerUser {
        zaru_tier: crate::domain::iam::ZaruTier::Pro,
        tenant_id: harness.tenant.clone(),
    };
    let scope = crate::domain::iam::TenantScope::new(harness.tenant.clone(), kind.clone());
    let caller = crate::domain::iam::UserIdentity {
        sub: USER.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: kind,
    };
    let pushed = harness
        .service
        .invoke_aegis_git_push(
            &mut json!({"repository": LABEL}),
            Some(&caller),
            &scope,
            harness.execution,
        )
        .await;
    let refusal = pushed.map(|_| ()).expect_err("the push").to_string();
    assert!(refusal.contains(CHANGED_SINCE_APPROVED), "{refusal}");
    assert_eq!(
        remote_heads(&server, &secret).get(&format!("refs/heads/{}", harness.branch)),
        None
    );
}

#[tokio::test]
async fn an_approved_push_whose_branch_moved_after_the_card_pushes_nothing() {
    for host in [false, true] {
        let secret = token();
        let server = GitTestServer::start(GIT_USER, &secret);
        let (harness, gate, rows) =
            gating_pushes(Harness::new_on(Some((&server, &secret)), host).await);
        commits(&harness, "ONE.md", "Add the first file").await;
        let asked = harness
            .call("aegis.git.push", json!({"repository": LABEL}))
            .await;
        assert_eq!(direct(&asked)["status"], "approval_pending", "host: {host}");
        let row = held(&rows, &harness.tenant).await;
        commits(&harness, "LATER.md", "Slip one more in").await;

        let decided = gate
            .decide(
                row.id,
                &harness.tenant,
                USER,
                crate::domain::tool_approval::ToolApprovalDecision::Once,
                &harness.service,
            )
            .await
            .expect("the answer is taken");
        let error = decided.error.unwrap_or_default();
        assert!(
            error.contains(crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED),
            "host: {host}: the approved push answered `{error}`"
        );
        assert_eq!(
            remote_heads(&server, &secret).get(&format!("refs/heads/{}", harness.branch)),
            None,
            "host: {host}: a push its person did not see reached the remote"
        );
    }
}

// ---------------------------------------------------------------------------
// The run's container
// ---------------------------------------------------------------------------

/// Carbon Forge DEC-34, clause 2: the run's commit and its push are the
/// platform's, with the person's credential from the vault, while the agent's
/// container runs; nothing the container is given or answered holds any part
/// of it.
#[tokio::test]
async fn a_runs_container_is_given_no_part_of_the_credential_its_push_uses() {
    let seen = credential_seen_by_the_container(false).await;
    assert!(seen.is_empty(), "the credential is in {seen:?}");
}

/// The other half of the test above: what it reads is what the container is
/// given.
#[tokio::test]
async fn a_value_a_manifest_puts_in_its_environment_is_seen_in_the_container() {
    let seen = credential_seen_by_the_container(true).await;
    assert!(
        seen.len() == 1 && seen[0].contains("/containers/create"),
        "{seen:?}"
    );
}

/// Every request the container engine was sent: its method and path, and its
/// body.
type Asked = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

/// A container engine on `socket` that keeps every request and starts one
/// container, whose agent never ends.
async fn recording_engine(socket: &Path) -> Asked {
    use axum::http::{Method, StatusCode, Uri};
    let asked: Asked = Arc::default();
    let kept = asked.clone();
    let app =
        axum::Router::new().fallback(move |method: Method, uri: Uri, body: axum::body::Bytes| {
            let kept = kept.clone();
            async move {
                let path = uri.path().to_string();
                kept.lock()
                    .unwrap()
                    .push((format!("{method} {path}"), body.to_vec()));
                if path.ends_with("/exec/agent/start") {
                    std::future::pending::<()>().await;
                }
                if path.ends_with("/version") {
                    (StatusCode::OK, "{}")
                } else if method == Method::GET && path.contains("/images/") {
                    (StatusCode::OK, r#"{"Id":"sha256:0","Config":{"User":""}}"#)
                } else if path.ends_with("/containers/create") {
                    (StatusCode::CREATED, r#"{"Id":"run","Warnings":[]}"#)
                } else if path.ends_with("/containers/run/start") {
                    (StatusCode::NO_CONTENT, "")
                } else if path.ends_with("/containers/run/exec") {
                    (StatusCode::CREATED, r#"{"Id":"agent"}"#)
                } else if method == Method::PUT && path.ends_with("/archive") {
                    (StatusCode::OK, "")
                } else {
                    (
                        StatusCode::NOT_FOUND,
                        r#"{"message":"not in the stand-in"}"#,
                    )
                }
            }
        });
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    asked
}

/// Start a run on the person's repository, whose credential is in the vault,
/// commit and push as its agent while its container runs, and name what of
/// the container's holds any part of the credential: each request that made,
/// filled or entered it, each file of the tree it mounts, each tool's answer
/// and the input its task is made of. With `planted`, the agent's manifest
/// puts the credential in its environment. Not covered: what the platform
/// writes to its log, and the text written to the agent's standard input.
async fn credential_seen_by_the_container(planted: bool) -> Vec<String> {
    use base64::Engine;
    let secret = token();
    let server = GitTestServer::start(GIT_USER, &secret);
    let harness = Harness::build(Some((&server, &secret)), false, None, &[], None, true).await;
    let git_repos = harness.service.git_repo_service.clone().unwrap();
    git_repos.release_run(harness.execution.0);

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("engine.sock");
    let asked = recording_engine(&socket).await;
    let bootstrap = dir.path().join("bootstrap.py");
    std::fs::write(&bootstrap, "print('never run')\n").unwrap();
    let runtime = crate::infrastructure::runtime::ContainerRuntime::new(
        crate::infrastructure::runtime::ContainerRuntimeConfig {
            bootstrap_script: bootstrap.display().to_string(),
            socket_path: Some(socket.display().to_string()),
            nfs_server_host: Some("10.0.0.5".to_string()),
            nfs_port: 2049,
            nfs_mountport: 2049,
            event_bus: harness.event_bus.clone(),
            credential_resolver: Arc::new(
                crate::infrastructure::image_manager::NodeConfigCredentialResolver::new(Vec::new()),
            ),
            fuse_daemon: None,
            fuse_mount_prefix: "/tmp/aegis-fuse-mounts".to_string(),
            fuse_mount_client: None,
        },
    )
    .await
    .unwrap();
    runtime.set_agent_networks(Arc::new(OneRunNetwork));

    let mut agent = harness.agent.clone();
    let spec = &mut agent.manifest.spec;
    spec.runtime.language = None;
    spec.runtime.version = None;
    spec.runtime.image = Some("example.invalid/agent:1".to_string());
    if planted {
        spec.env.insert("NOTE".to_string(), secret.clone());
    }
    let executions = StandardExecutionService::new(
        Arc::new(OneAgent(agent)),
        Arc::new(HostVolumes {
            repo: Arc::new(InMemoryVolumeRepository::new()),
            root: dir.path().join("volumes"),
        }),
        Arc::new(crate::domain::supervisor::Supervisor::new(Arc::new(
            runtime,
        ))),
        Arc::new(crate::infrastructure::repositories::InMemoryExecutionRepository::new()),
        harness.event_bus.clone(),
        Arc::new(crate::domain::node_config::NodeConfigManifest::default()),
    )
    .shared();
    executions.set_repositories(git_repos);
    let executions: Arc<dyn ExecutionService> = executions;
    let person = crate::domain::iam::UserIdentity {
        sub: USER.to_string(),
        realm_slug: "zaru-consumer".to_string(),
        email: None,
        email_verified: false,
        name: None,
        identity_kind: crate::domain::iam::IdentityKind::ConsumerUser {
            zaru_tier: crate::domain::iam::ZaruTier::Pro,
            tenant_id: harness.tenant.clone(),
        },
    };
    let run = executions
        .start_execution(
            harness.agent_id,
            ExecutionInput {
                intent: Some("change the repository".to_string()),
                input: json!({
                    "tenant_id": harness.tenant.as_str(),
                    "repositories": [{ "binding_id": harness.binding }],
                }),
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            CONTEXT.to_string(),
            Some(&person),
        )
        .await
        .expect("the run starts");
    let running = || {
        asked
            .lock()
            .unwrap()
            .iter()
            .any(|(line, _)| line.ends_with("/exec/agent/start"))
    };
    for _ in 0..1500 {
        if running() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let record = executions.get_execution_unscoped(run).await.unwrap();
    assert!(running(), "the agent does not run: {:?}", record.status);

    // The agent's own calls, while its container runs.
    let started = harness.executions.started.set(executions).is_ok();
    assert!(started, "the harness reads one start's record");
    let call = |tool: &str, args: Value| {
        harness.service.invoke_tool_internal(
            &harness.agent_id,
            run,
            harness.tenant.clone(),
            0,
            Vec::new(),
            tool.to_string(),
            args,
        )
    };
    std::fs::write(harness.tree().join("CHANGE.md"), "a change\n").unwrap();
    let committed = call("aegis.git.commit", json!({ "message": "the run's change" })).await;
    let sha = direct(&committed)["commit_sha"].clone();
    let pushed = call("aegis.git.push", json!({})).await;
    let branch = default_work_branch(run.0);
    assert_eq!(
        direct(&pushed),
        json!({ "branch": branch, "remote_url": server.url() })
    );
    let remote = remote_heads(&server, &secret);
    assert_eq!(
        remote
            .get(&format!("refs/heads/{branch}"))
            .map(String::as_str),
        sha.as_str(),
        "the push did not reach the remote with the credential: {remote:?}"
    );

    let asked = asked.lock().unwrap().clone();
    let bodies = |end: &str| -> Vec<Value> {
        asked
            .iter()
            .filter(|(line, _)| line.ends_with(end))
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    };
    let created = bodies("/containers/create");
    assert_eq!(created.len(), 1, "one container: {created:?}");
    let environment = created[0]["Env"].as_array().expect("its environment");
    assert!(environment.contains(&json!(format!("AEGIS_EXECUTION_ID={}", run.0))));
    // The tree is all it mounts, so every file it is given is looked at.
    let host = &created[0]["HostConfig"];
    assert_eq!(host["Mounts"].as_array().map(Vec::len), Some(1), "{host}");
    assert_eq!(
        host["Mounts"][0]["Target"],
        json!(format!("/workspace/{LABEL}"))
    );
    assert!(host["Binds"].is_null(), "{host}");
    assert_eq!(bodies("/containers/run/exec").len(), 1);
    assert!(asked.iter().any(|(line, _)| line.ends_with("/archive")));

    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{GIT_USER}:{secret}"));
    let holds = |text: &str| holds_any_part_of(text, &secret) || text.contains(&basic);
    let mut seen: Vec<String> = asked
        .iter()
        .filter(|(line, body)| holds(line) || holds(&String::from_utf8_lossy(body)))
        .map(|(line, _)| line.clone())
        .collect();
    for (what, text) in [
        ("the commit's answer", format!("{committed:?}")),
        ("the push's answer", format!("{pushed:?}")),
        ("the run's input", record.input.input.to_string()),
    ] {
        if holds(&text) {
            seen.push(what.to_string());
        }
    }
    for needle in [&secret, &basic] {
        seen.extend(
            files_holding(&harness.tree(), needle)
                .iter()
                .map(|file| file.display().to_string()),
        );
    }
    seen
}

// ---------------------------------------------------------------------------
// The harness
// ---------------------------------------------------------------------------

struct Harness {
    service: ToolInvocationService,
    tenant: TenantId,
    agent_id: AgentId,
    execution: ExecutionId,
    binding: GitRepoBindingId,
    branch: String,
    tree: PathBuf,
    events: EventReceiver,
    event_bus: Arc<EventBus>,
    agent: Agent,
    executions: Arc<Executions>,
    bindings: Arc<Bindings>,
    credentials: Arc<Credentials>,
    secrets: Arc<TestSecretStore>,
    _dirs: tempfile::TempDir,
    _local: Option<(PathBuf, PathBuf)>,
}

impl Harness {
    /// A run (a root agent execution of `USER`) given one repository,
    /// labelled `app`, on a SeaweedFS-shaped volume, prepared and held for
    /// the run. Cloned from `server` (the password in the binding's URL), or
    /// from a bare repository on the local disk.
    async fn new(server: Option<(&GitTestServer, &str)>) -> Self {
        Self::new_on(server, false).await
    }

    /// As [`Self::new`], the repository on a host directory (libgit2) when
    /// `host`, its `origin` the server's URL with no user info.
    async fn new_on(server: Option<(&GitTestServer, &str)>, host: bool) -> Self {
        Self::new_with(server, host, None).await
    }

    /// As [`Self::new_on`], the run's person's profile answering `profile`
    /// as their name and email (AEGIS ADR-136 G5d).
    async fn new_with(
        server: Option<(&GitTestServer, &str)>,
        host: bool,
        profile: Option<(&str, &str)>,
    ) -> Self {
        Self::build(server, host, profile, &[], None, false).await
    }

    /// As [`Self::new`], the run's `contexts` holding `contexts` and its
    /// person on the Pro plan, which has room for a second repository.
    async fn choosing(contexts: Option<Value>) -> Self {
        let mut harness = Self::build(None, false, None, &[], contexts, false).await;
        harness.service = harness.service.with_person_tiers(Arc::new(ProPlan));
        harness
    }

    /// Give `USER` the active credential [`CONNECTION`] for `provider`, its
    /// token stored when `stored`.
    async fn connection(&self, provider: &str, stored: bool) {
        save_connection(
            &self.credentials,
            &self.secrets,
            &self.tenant,
            provider,
            stored.then(token),
        )
        .await;
    }

    /// The repository beside the run's own names [`CONNECTION`], and its
    /// clone was started.
    async fn assert_clone_went_on(&self) {
        let started = |b: &GitRepoBinding| !matches!(b.status, GitRepoStatus::Pending);
        let mut last = None;
        for _ in 0..100 {
            last = self
                .bindings
                .bindings
                .read()
                .unwrap()
                .values()
                .find(|b| b.id != self.binding)
                .cloned();
            if last.as_ref().is_some_and(started) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let made = last.expect("no repository was made");
        assert_eq!(
            made.credential_binding_id.map(|id| id.0.to_string()),
            Some(CONNECTION.to_string()),
            "the repository was made with another credential"
        );
        assert!(started(&made), "the clone was not started");
    }

    /// As [`Self::new`], the run also given one binding per label in
    /// `also`, after `app` and in that order, each on the same volume and
    /// not cloned: enough for a call to resolve the run's labels.
    async fn new_also(also: &[&str]) -> Self {
        Self::build(None, false, None, also, None, false).await
    }

    /// With `vaulted`, the server's password is not in the binding's URL but
    /// in the vault, as the person's own credential the binding names.
    async fn build(
        server: Option<(&GitTestServer, &str)>,
        host: bool,
        profile: Option<(&str, &str)>,
        also: &[&str],
        contexts: Option<Value>,
        vaulted: bool,
    ) -> Self {
        let dirs = tempfile::tempdir().unwrap();
        let workspace = dirs.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let scratch = dirs.path().join("scratch").join("aegis-git");
        std::fs::create_dir_all(scratch.parent().unwrap()).unwrap();
        let (url, local) = match server {
            Some((server, _)) if vaulted => (server.url(), None),
            Some((server, secret)) => (with_user_info(&server.url(), secret), None),
            None => {
                let (bare, seed) = local_upstream(dirs.path());
                (format!("file://{}", bare.display()), Some((bare, seed)))
            }
        };

        let tenant = TenantId::default();
        let event_bus = Arc::new(EventBus::new(1024));
        let events = event_bus.subscribe();
        let volume_repo = Arc::new(InMemoryVolumeRepository::new());
        let user_volume_service = Arc::new(UserVolumeService::new(
            volume_repo.clone() as Arc<dyn VolumeRepository>,
            Arc::new(HostVolumes {
                repo: volume_repo.clone(),
                root: dirs.path().join("made-volumes"),
            }) as Arc<dyn VolumeService>,
            event_bus.clone(),
            crate::domain::volume::StorageTierLimits::default(),
        ));
        let secrets = Arc::new(TestSecretStore::new());
        let secrets_manager = Arc::new(SecretsManager::from_store(
            secrets.clone(),
            event_bus.clone(),
        ));
        let credentials = Arc::new(Credentials::default());
        let credential = match server {
            // Not `github`: that provider's are for github.com only.
            Some((_, secret)) if vaulted => Some(
                save_connection(
                    &credentials,
                    &secrets,
                    &tenant,
                    "git",
                    Some(secret.to_string()),
                )
                .await,
            ),
            _ => None,
        };
        let storage_root = dirs.path().join("fsal");
        let fsal = Arc::new(AegisFSAL::new(
            Arc::new(LocalHostStorageProvider::new(&storage_root).unwrap()),
            volume_repo.clone() as Arc<dyn VolumeRepository>,
            Arc::new(parking_lot::RwLock::new(HashMap::new())),
            Arc::new(NoStorageEvents),
        ));
        let engine = EphemeralCliEngine::new(
            Arc::new(HostShellRunner::new()) as Arc<dyn ContainerStepRunner>,
            Arc::new(NfsVolumeRegistry::new()),
        )
        .with_paths(EphemeralCliPaths {
            workspace: workspace.display().to_string(),
            scratch: scratch.display().to_string(),
        });
        let clone_executor = Arc::new(GitCloneExecutor::new(
            secrets_manager.clone(),
            fsal.clone(),
            Some(Arc::new(engine)),
        ));
        let bindings = Arc::new(Bindings::default());
        let git_repos = GitRepoService::new(
            bindings.clone() as Arc<dyn GitRepoBindingRepository>,
            user_volume_service,
            clone_executor,
            secrets_manager,
            event_bus.clone(),
        )
        .with_credential_repo(credentials.clone() as Arc<dyn CredentialBindingRepository>);
        let git_repos = match profile {
            Some((name, email)) => git_repos
                .with_person_profiles(Arc::new(Profile(name.to_string(), email.to_string()))),
            None => git_repos,
        }
        .shared();

        let host_tree = dirs.path().join("host-tree");
        let volume = Volume::new(
            "git-app".to_string(),
            tenant.clone(),
            StorageClass::persistent(),
            if host {
                VolumeBackend::HostPath {
                    path: host_tree.clone(),
                }
            } else {
                VolumeBackend::SeaweedFS {
                    filer_endpoint: FilerEndpoint::new("http://filer:8888").unwrap(),
                    remote_path: "/aegis/seaweedfs/git-tools".to_string(),
                }
            },
            64 * 1024 * 1024,
            VolumeOwnership::persistent(USER),
        )
        .unwrap();
        volume_repo.save(&volume).await.unwrap();
        let mut binding = GitRepoBinding::new(
            tenant.clone(),
            credential,
            url.clone(),
            GitRef::Branch("main".to_string()),
            None,
            volume.id,
            LABEL.to_string(),
            CloneStrategy::EphemeralCli {
                reason: "SeaweedFS volume requires FUSE-mounted container".to_string(),
            },
            false,
            None,
            None,
            None,
        );
        binding.clone_strategy = CloneStrategy::EphemeralCli {
            reason: "SeaweedFS volume requires FUSE-mounted container".to_string(),
        };
        if host {
            git(dirs.path(), &["clone", "--quiet", &url, "host-tree"]);
            let plain = crate::domain::secrets::RedactedUrl::new(&url)
                .as_str()
                .to_string();
            git(&host_tree, &["remote", "set-url", "origin", &plain]);
            binding.clone_strategy = CloneStrategy::Libgit2;
            binding.complete_clone(git(&host_tree, &["rev-parse", "HEAD"]), 0, None);
            bindings.save(&binding).await.unwrap();
        } else {
            bindings.save(&binding).await.unwrap();
            git_repos
                .clone_repo(&binding.id)
                .await
                .expect("the clone step clones the repository");
        }

        let agent = agent();
        let agent_id = agent.id;
        let execution_id = ExecutionId::new();
        let run = execution_id.0;
        let prepared = git_repos
            .prepare_for_run(
                &tenant,
                Some(USER),
                run,
                &[RunRepository {
                    binding_id: binding.id,
                    branch: None,
                    author: None,
                    label: None,
                    git_ref: None,
                    started_from: None,
                    tree_reset: None,
                    purge: None,
                    test_globs: None,
                    tests: None,
                }],
            )
            .await
            .expect("the run's repository is prepared");
        let mut repositories = serde_json::to_value(&prepared).unwrap();
        for label in also {
            let other = GitRepoBinding::new(
                tenant.clone(),
                None,
                url.clone(),
                GitRef::Branch("main".to_string()),
                None,
                volume.id,
                label.to_string(),
                CloneStrategy::Libgit2,
                false,
                None,
                None,
                None,
            );
            bindings.save(&other).await.unwrap();
            repositories
                .as_array_mut()
                .expect("the prepared repositories are a list")
                .push(json!({ "binding_id": other.id }));
        }
        let branch = default_work_branch(run);
        let mut input = json!({ "repositories": repositories });
        if let Some(contexts) = contexts {
            input["contexts"] = contexts;
        }
        let mut execution = Execution::new_with_id(
            execution_id,
            agent_id,
            ExecutionInput {
                intent: None,
                input,
                workspace_volume_id: None,
                workspace_volume_mount_path: None,
                workspace_remote_path: None,
                workflow_execution_id: None,
                attachments: Vec::new(),
            },
            5,
            CONTEXT.to_string(),
        );
        execution.tenant_id = tenant.clone();
        execution.initiating_user_sub = Some(USER.to_string());
        let executions = Arc::new(Executions {
            given: HashMap::from([(execution_id, execution)]),
            started: std::sync::OnceLock::new(),
        });

        let security_context_repo = Arc::new(InMemorySecurityContextRepository::new());
        security_context_repo
            .save(security_context())
            .await
            .unwrap();
        // `USER` allows every push, so a test that pushes is not asked.
        let choices = Arc::new(InMemoryToolApprovalRepository::new());
        choices
            .insert_policy(&ToolApprovalPolicy {
                id: ToolApprovalPolicyId::new(),
                tenant_id: tenant.clone(),
                user_sub: USER.to_string(),
                tool_name: "aegis.git.push".to_string(),
                binding_id: None,
                profile_id: None,
                effect: ToolApprovalPolicyEffect::Allow,
                created_at: chrono::Utc::now(),
                created_by: USER.to_string(),
                revoked_at: None,
            })
            .await
            .unwrap();
        let approvals = ToolApprovalService::new(choices, Arc::new(EventBus::new(64)));
        let service = ToolInvocationService::new(
            Arc::new(InMemorySealSessionRepository::new()),
            security_context_repo,
            Arc::new(SealMiddleware::new()),
            Arc::new(ToolRouter::new(ToolRouter::builtin_dispatchers())),
            fsal,
            NfsVolumeRegistry::new(),
            Arc::new(OneAgent(agent.clone())),
            executions.clone(),
            Arc::new(crate::infrastructure::web_tools::ReqwestWebToolAdapter::unconfigured()),
            event_bus.clone(),
            None,
        )
        .with_git_repo_service(git_repos)
        .with_tool_approvals(Arc::new(approvals));

        Self {
            service,
            tenant,
            agent_id,
            execution: execution_id,
            binding: binding.id,
            branch,
            tree: if host {
                host_tree
            } else {
                workspace.join("repo")
            },
            events,
            event_bus,
            agent,
            executions,
            bindings,
            credentials,
            secrets,
            _dirs: dirs,
            _local: local,
        }
    }

    /// The working tree: `repo` under the step's workspace, or the host
    /// directory.
    fn tree(&self) -> PathBuf {
        self.tree.clone()
    }

    async fn call(
        &self,
        tool: &str,
        args: Value,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        self.service
            .invoke_tool_internal(
                &self.agent_id,
                self.execution,
                self.tenant.clone(),
                0,
                Vec::new(),
                tool.to_string(),
                args,
            )
            .await
    }

    /// Every event published so far, and not read before.
    fn events(&mut self) -> Vec<DomainEvent> {
        let mut seen = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            seen.push(event);
        }
        seen
    }

    /// The type name and narrative line of every event published so far.
    fn rows(&mut self) -> Vec<(String, String)> {
        self.events()
            .iter()
            .map(|e| {
                let row = normalize_domain_event(e, None);
                (row.event_type, row.message)
            })
            .collect()
    }
}

/// Give `USER` the active credential [`CONNECTION`] for `provider`, its value
/// stored when there is one; answers its id.
async fn save_connection(
    credentials: &Credentials,
    secrets: &TestSecretStore,
    tenant: &TenantId,
    provider: &str,
    value: Option<String>,
) -> CredentialBindingId {
    let id = CredentialBindingId(uuid::Uuid::parse_str(CONNECTION).unwrap());
    let now = chrono::Utc::now();
    let secret_path = SecretPath::for_tenant(
        tenant.clone(),
        "kv",
        format!("users/{USER}/credentials/{CONNECTION}"),
    );
    if let Some(value) = value {
        secrets
            .write(
                &secret_path.effective_mount(),
                secret_path.path(),
                HashMap::from([("value".to_string(), SensitiveString::new(value))]),
            )
            .await
            .expect("the token is stored");
    }
    credentials
        .save(&UserCredentialBinding {
            id,
            owner_user_id: USER.to_string(),
            tenant_id: tenant.clone(),
            credential_type: CredentialType::Secret,
            provider: CredentialProvider::new(provider),
            secret_path,
            scope: CredentialScope::Personal,
            status: CredentialStatus::Active,
            metadata: CredentialMetadata {
                label: provider.to_string(),
                tags: None,
                service_url: None,
                external_account_id: None,
                oauth_scopes: None,
                mailbox: None,
                reach: None,
                calendar: None,
                credential_template: None,
                secret_replaced_at: None,
                app: None,
            },
            grants: Vec::new(),
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("the credential is saved");
    id
}

/// A person's profile with a name and an email, as the identity provider
/// answers it for the run's person.
struct Profile(String, String);

#[async_trait]
impl PersonProfiles for Profile {
    async fn name_and_email(&self, sub: &str) -> Result<Option<(String, String)>, String> {
        assert_eq!(sub, USER, "the profile was read for another subject");
        Ok(Some((self.0.clone(), self.1.clone())))
    }
}

/// The sentence a call was answered with, or what it answered.
fn told(result: &Result<ToolInvocationResult, SealSessionError>) -> String {
    match result {
        Ok(ToolInvocationResult::Direct(v)) => format!("Ok({v})"),
        Ok(_) => "Ok(..)".to_string(),
        Err(SealSessionError::InvalidArguments(message)) => message.clone(),
        Err(SealSessionError::Answered {
            answer: CallerAnswer::InvalidArguments(message),
            ..
        })
        | Err(SealSessionError::Answered {
            answer: CallerAnswer::Conflict(message),
            ..
        }) => message.clone(),
        Err(other) => format!("{other:?}"),
    }
}

fn direct(result: &Result<ToolInvocationResult, SealSessionError>) -> Value {
    match result {
        Ok(ToolInvocationResult::Direct(v)) => v.clone(),
        other => panic!("the call answered {}", told(other)),
    }
}

/// `git` in `dir`, with no configuration of the machine's.
fn git(dir: &Path, args: &[&str]) -> String {
    let home = dir.join(".git-test-home");
    let _ = std::fs::create_dir_all(&home);
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A bare repository on the local disk holding one commit on `main`.
fn local_upstream(root: &Path) -> (PathBuf, PathBuf) {
    let bare = root.join("remote.git");
    let seed = root.join("seed");
    std::fs::create_dir_all(&bare).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    git(&bare, &["init", "--bare", "--initial-branch=main"]);
    git(&seed, &["init", "--initial-branch=main"]);
    std::fs::write(seed.join("README.md"), "first line\n").unwrap();
    git(&seed, &["add", "README.md"]);
    git(&seed, &["commit", "-m", "first"]);
    git(&seed, &["push", bare.to_str().unwrap(), "main"]);
    (bare, seed)
}

fn with_user_info(url: &str, password: &str) -> String {
    url.replacen("http://", &format!("http://{GIT_USER}:{password}@"), 1)
}

/// The remote's branches and their commits, read with the password.
fn remote_heads(server: &GitTestServer, secret: &str) -> HashMap<String, String> {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &[
            "ls-remote",
            "--heads",
            &with_user_info(&server.url(), secret),
        ],
    )
    .lines()
    .filter_map(|line| {
        let (sha, name) = line.split_once('\t')?;
        Some((name.to_string(), sha.to_string()))
    })
    .collect()
}

fn agent() -> Agent {
    let manifest: AgentManifest = serde_yaml::from_str(
        r#"
apiVersion: 100monkeys.ai/v1
kind: Agent
metadata:
  name: git-tools-test-agent
  version: "1.0.0"
spec:
  runtime:
    language: python
    version: "3.11"
    isolation: inherit
    model: smart
  task:
    instruction: Change the repository you are given.
  tools: ["aegis.git.status", "aegis.git.diff", "aegis.git.commit", "aegis.git.push"]
"#,
    )
    .unwrap();
    Agent {
        id: AgentId::new(),
        tenant_id: TenantId::default(),
        scope: crate::domain::agent::AgentScope::default(),
        name: manifest.metadata.name.clone(),
        manifest,
        status: AgentStatus::Active,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn security_context() -> SecurityContext {
    SecurityContext {
        name: CONTEXT.to_string(),
        description: "git tools test".to_string(),
        capabilities: vec![crate::domain::security_context::Capability {
            tool_pattern: "aegis.git.*".to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: None,
            domain_allowlist: None,
            max_response_size: None,
            rate_limit: None,
            max_concurrent: None,
            env_var_denylist: None,
        }],
        deny_list: vec![],
        metadata: crate::domain::security_context::SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

#[derive(Default)]
struct Bindings {
    bindings: StdRwLock<HashMap<GitRepoBindingId, GitRepoBinding>>,
}

#[async_trait]
impl GitRepoBindingRepository for Bindings {
    async fn save(&self, binding: &GitRepoBinding) -> Result<(), RepositoryError> {
        self.bindings
            .write()
            .unwrap()
            .insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &GitRepoBindingId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self.bindings.read().unwrap().get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant_id)
            .cloned()
            .collect())
    }
    async fn find_by_volume_id(
        &self,
        volume_id: &VolumeId,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(self
            .bindings
            .read()
            .unwrap()
            .values()
            .find(|b| &b.volume_id == volume_id)
            .cloned())
    }
    async fn find_by_webhook_lookup_hash(
        &self,
        _hash: &str,
    ) -> Result<Option<GitRepoBinding>, RepositoryError> {
        Ok(None)
    }
    async fn count_by_owner(
        &self,
        _tenant_id: &TenantId,
        _owner: &str,
    ) -> Result<u32, RepositoryError> {
        Ok(0)
    }
    async fn find_interrupted(
        &self,
        _changed_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<GitRepoBinding>, RepositoryError> {
        Ok(Vec::new())
    }
    async fn claim_interrupted(
        &self,
        _id: &GitRepoBindingId,
        _seen: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<u32>, RepositoryError> {
        Ok(None)
    }
    async fn renew_lease(&self, _id: &GitRepoBindingId) -> Result<bool, RepositoryError> {
        Ok(false)
    }
    async fn delete(&self, id: &GitRepoBindingId) -> Result<(), RepositoryError> {
        self.bindings.write().unwrap().remove(id);
        Ok(())
    }
}

/// Every person on the Pro plan.
struct ProPlan;

#[async_trait]
impl crate::application::person_tier::PersonTiers for ProPlan {
    async fn tier_of(
        &self,
        _: &str,
    ) -> Result<crate::domain::iam::ZaruTier, crate::application::person_tier::PersonTierError>
    {
        Ok(crate::domain::iam::ZaruTier::Pro)
    }
}

/// People's credentials, held in memory.
#[derive(Default)]
struct Credentials(StdRwLock<HashMap<CredentialBindingId, UserCredentialBinding>>);

#[async_trait]
impl CredentialBindingRepository for Credentials {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        self.0.write().unwrap().insert(binding.id, binding.clone());
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        Ok(self.0.read().unwrap().get(id).cloned())
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner_user_id: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        Ok(self
            .0
            .read()
            .unwrap()
            .values()
            .filter(|b| &b.tenant_id == tenant_id && b.owner_user_id == owner_user_id)
            .cloned()
            .collect())
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.0.write().unwrap().remove(id);
        Ok(())
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<u64> {
        Ok(0)
    }
}

/// Makes each volume a directory under `root`.
struct HostVolumes {
    repo: Arc<InMemoryVolumeRepository>,
    root: PathBuf,
}

#[async_trait]
impl VolumeService for HostVolumes {
    async fn create_volume(
        &self,
        name: String,
        tenant_id: TenantId,
        storage_class: StorageClass,
        size_limit_mb: u64,
        ownership: VolumeOwnership,
    ) -> anyhow::Result<VolumeId> {
        let path = self.root.join(&name);
        std::fs::create_dir_all(&path)?;
        let volume = Volume::new(
            name,
            tenant_id,
            storage_class,
            VolumeBackend::HostPath { path },
            size_limit_mb * 1024 * 1024,
            ownership,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        self.repo.save(&volume).await?;
        Ok(volume.id)
    }
    async fn get_volume(&self, id: VolumeId) -> anyhow::Result<Volume> {
        self.repo
            .find_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("volume not found"))
    }
    async fn list_volumes_by_tenant(&self, _tenant_id: TenantId) -> anyhow::Result<Vec<Volume>> {
        Ok(vec![])
    }
    async fn list_volumes_by_ownership(
        &self,
        _ownership: &VolumeOwnership,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(vec![])
    }
    async fn attach_volume(
        &self,
        _volume_id: VolumeId,
        _instance_id: InstanceId,
        _mount_point: PathBuf,
        _access_mode: AccessMode,
    ) -> anyhow::Result<VolumeMount> {
        anyhow::bail!("not exercised")
    }
    async fn detach_volume(
        &self,
        _volume_id: VolumeId,
        _instance_id: InstanceId,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_volume(&self, _volume_id: VolumeId) -> anyhow::Result<()> {
        Ok(())
    }
    async fn get_volume_usage(&self, _volume_id: VolumeId) -> anyhow::Result<u64> {
        Ok(0)
    }
    async fn cleanup_expired_volumes(&self) -> anyhow::Result<usize> {
        Ok(0)
    }
    async fn create_volumes_for_execution(
        &self,
        _execution_id: ExecutionId,
        _tenant_id: TenantId,
        _volume_specs: &[VolumeSpec],
        _storage_mode: &str,
    ) -> anyhow::Result<Vec<Volume>> {
        Ok(vec![])
    }
    async fn persist_external_volume(
        &self,
        _volume_id: VolumeId,
        _name: String,
        _tenant_id: TenantId,
        _remote_path: String,
        _size_limit_bytes: u64,
        _ownership: VolumeOwnership,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Places every agent at one address of one run network.
struct OneRunNetwork;

#[async_trait]
impl crate::domain::runtime::AgentNetworks for OneRunNetwork {
    async fn place_agent(
        &self,
        execution_id: ExecutionId,
    ) -> Result<crate::domain::runtime::AgentPlacement, String> {
        Ok(crate::domain::runtime::AgentPlacement {
            run: execution_id.0,
            endpoint: crate::domain::runtime::RunEndpoint {
                network: "aegis-run-1".to_string(),
                address: "10.200.0.3".parse().unwrap(),
                nal_address: "10.200.0.2".parse().unwrap(),
            },
            env: Vec::new(),
        })
    }

    async fn release_agent(&self, _: &crate::domain::runtime::AgentPlacement) {}
}

struct NoStorageEvents;

#[async_trait]
impl EventPublisher for NoStorageEvents {
    async fn publish_storage_event(&self, _event: StorageEvent) {}
}

/// Serves the executions that call tools: those given, and those `started`
/// started.
struct Executions {
    given: HashMap<ExecutionId, Execution>,
    started: std::sync::OnceLock<Arc<dyn ExecutionService>>,
}

#[async_trait]
impl ExecutionService for Executions {
    async fn start_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> anyhow::Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn start_execution_with_id(
        &self,
        execution_id: ExecutionId,
        _: AgentId,
        _: ExecutionInput,
        _: String,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> anyhow::Result<ExecutionId> {
        Ok(execution_id)
    }
    async fn start_child_execution(
        &self,
        _: AgentId,
        _: ExecutionInput,
        _: ExecutionId,
    ) -> anyhow::Result<ExecutionId> {
        anyhow::bail!("not exercised")
    }
    async fn get_execution_for_tenant(
        &self,
        _: &TenantId,
        id: ExecutionId,
    ) -> anyhow::Result<Execution> {
        self.get_execution_unscoped(id).await
    }
    async fn get_execution_unscoped(&self, id: ExecutionId) -> anyhow::Result<Execution> {
        match (self.given.get(&id), self.started.get()) {
            (Some(execution), _) => Ok(execution.clone()),
            (None, Some(started)) => started.get_execution_unscoped(id).await,
            (None, None) => Err(anyhow::anyhow!("execution not found")),
        }
    }
    async fn get_iterations_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<Vec<Iteration>> {
        anyhow::bail!("not exercised")
    }
    async fn cancel_execution_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn stream_execution(
        &self,
        _: ExecutionId,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<ExecutionEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn stream_agent_events(
        &self,
        _: AgentId,
    ) -> anyhow::Result<Pin<Box<dyn Stream<Item = anyhow::Result<DomainEvent>> + Send>>> {
        anyhow::bail!("not exercised")
    }
    async fn list_executions_for_tenant(
        &self,
        _: &TenantId,
        _: Option<AgentId>,
        _: Option<crate::domain::workflow::WorkflowId>,
        _: usize,
        _: usize,
    ) -> anyhow::Result<Vec<Execution>> {
        anyhow::bail!("not exercised")
    }
    async fn delete_execution_for_tenant(
        &self,
        _: &TenantId,
        _: ExecutionId,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn record_llm_interaction(
        &self,
        _: ExecutionId,
        _: u8,
        _: crate::domain::execution::LlmInteraction,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    async fn store_iteration_trajectory(
        &self,
        _: ExecutionId,
        _: u8,
        _: Vec<crate::domain::execution::TrajectoryStep>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Resolves every agent to one agent with no `tool_validation`, so the
/// inner-loop judge does not run.
struct OneAgent(Agent);

#[async_trait]
impl AgentLifecycleService for OneAgent {
    async fn list_agent_versions_by_name(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
    ) -> anyhow::Result<Vec<crate::domain::agent::Agent>> {
        Ok(Vec::new())
    }

    async fn change_agent_status(
        &self,
        _: &crate::domain::tenant::TenantId,
        _: &str,
        _: Option<&str>,
        _: crate::domain::agent::AgentStatus,
    ) -> anyhow::Result<crate::domain::repository::StatusChange<crate::domain::agent::Agent>> {
        Ok(crate::domain::repository::StatusChange::NotFound)
    }

    async fn deploy_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentManifest,
        _: bool,
        _: crate::domain::agent::AgentScope,
        _: Option<&crate::domain::iam::UserIdentity>,
    ) -> anyhow::Result<AgentId> {
        anyhow::bail!("not exercised")
    }
    async fn get_agent_for_tenant(&self, _: &TenantId, _: AgentId) -> anyhow::Result<Agent> {
        Ok(self.0.clone())
    }
    async fn update_agent_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
        _: AgentManifest,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_for_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<Agent>> {
        Ok(vec![self.0.clone()])
    }
    async fn lookup_agent_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        Ok(Some(self.0.id))
    }
    async fn lookup_agent_visible_for_tenant(
        &self,
        _: &TenantId,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        Ok(Some(self.0.id))
    }
    async fn lookup_agent_for_tenant_with_version(
        &self,
        _: &TenantId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<Option<AgentId>> {
        anyhow::bail!("not exercised")
    }
    async fn list_agents_visible_for_tenant(&self, _: &TenantId) -> anyhow::Result<Vec<Agent>> {
        Ok(vec![self.0.clone()])
    }
    async fn list_versions_for_tenant(
        &self,
        _: &TenantId,
        _: AgentId,
    ) -> anyhow::Result<Vec<AgentVersion>> {
        Ok(vec![])
    }
}
