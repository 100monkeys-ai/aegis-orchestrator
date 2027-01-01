// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! AEGIS ADR-174 D6, Update of 2026-12-22: a Carbon tree's publish binding,
//! the rules it meets, the runs it serves and the store that keeps it.

use super::*;
use serde_json::json;

const INSTANCE: &str = "df0d384a-f539-45ae-b790-2bf477b472b0";
const WORKSPACE: &str = "845fa621-43df-4561-a9af-2fd85e7d4644";
const TREE: &str = "8c44e100-2bd2-4804-bace-6d5520584440";

fn tenant() -> TenantId {
    TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap()
}

fn spec() -> PublishBindingSpec {
    serde_json::from_value(json!({
        "name": "nuclear-notes",
        "instance_id": INSTANCE,
        "workspace_id": WORKSPACE,
        "tree_id": TREE,
        "registry": "ghcr.io/100monkeys-ai",
        "destination_prefix": "nuclear-notes/",
        "vault_path": "ci/ghcr",
    }))
    .unwrap()
}

fn sub(pipeline: &str) -> String {
    format!(
        "carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{TREE}:pipeline:{pipeline}"
    )
}

fn record(spec: PublishBindingSpec) -> PublishBindingRecord {
    PublishBindingRecord {
        id: uuid::Uuid::new_v4(),
        tenant_id: tenant(),
        spec,
        revision: 1,
        created_by: "person".into(),
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

#[test]
fn a_well_formed_binding_is_accepted_and_names_its_trees_workload_subject() {
    let spec = spec();
    validate_publish_binding(&spec).expect("accepted");
    assert_eq!(spec.status, RegistryStatus::Active);
    assert_eq!(
        spec.subject(),
        format!("carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{TREE}")
    );
}

#[test]
fn a_binding_carries_no_credential_and_no_unknown_field() {
    let mut with_password = serde_json::to_value(spec()).unwrap();
    with_password["password"] = json!("ghp_not-here");
    assert!(serde_json::from_value::<PublishBindingSpec>(with_password).is_err());
    let shown = serde_json::to_value(spec()).unwrap();
    assert_eq!(shown["vault_path"], "ci/ghcr");
    assert!(shown.get("username").is_none());
    assert!(shown.get("password").is_none());
}

#[test]
fn a_registry_with_a_scheme_credentials_a_path_tail_or_capitals_is_refused() {
    for registry in [
        "https://ghcr.io/100monkeys-ai",
        "user:pass@ghcr.io/100monkeys-ai",
        "ghcr.io/100monkeys-ai/",
        "GHCR.io/100monkeys-ai",
        "ghcr.io//100monkeys-ai",
        "ghcr/100monkeys-ai",
        "ghcr.io/100monkeys ai",
        "",
    ] {
        let mut s = spec();
        s.registry = registry.to_string();
        let refused = validate_publish_binding(&s);
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("registry")),
            "{registry:?}: {refused:?}"
        );
    }
    for registry in [
        "registry.example",
        "ghcr.io/100monkeys-ai",
        "localhost:5000/ci",
    ] {
        let mut s = spec();
        s.registry = registry.to_string();
        validate_publish_binding(&s).unwrap_or_else(|e| panic!("{registry}: {e}"));
    }
}

#[test]
fn a_destination_prefix_must_be_a_relative_path_ending_in_a_slash() {
    for prefix in [
        "nuclear-notes",
        "/nuclear-notes/",
        "../nuclear-notes/",
        "nuclear-notes/../x/",
        "nuclear-notes//",
        "Nuclear-Notes/",
        "",
        "/",
    ] {
        let mut s = spec();
        s.destination_prefix = prefix.to_string();
        let refused = validate_publish_binding(&s);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.contains("destination_prefix")),
            "{prefix:?}: {refused:?}"
        );
    }
}

#[test]
fn a_vault_path_leaving_the_workspaces_secrets_or_naming_a_field_is_refused() {
    for path in [
        "/ci/ghcr",
        "../other/ghcr",
        "ci/../../x",
        "ci/ghcr#password",
        "",
        "ci//ghcr",
    ] {
        let mut s = spec();
        s.vault_path = path.to_string();
        let refused = validate_publish_binding(&s);
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("vault_path")),
            "{path:?}: {refused:?}"
        );
    }
}

#[test]
fn a_binding_must_name_its_tree_by_ids() {
    let mut s = spec();
    s.tree_id = uuid::Uuid::nil();
    assert!(validate_publish_binding(&s).is_err());
    let mut s = spec();
    s.name = "no spaces".into();
    assert!(validate_publish_binding(&s).is_err());
}

/// The binding serves the runs of its tree's pipelines, and no other
/// subject: not another tree's, not the archive job's.
#[test]
fn a_binding_serves_only_its_trees_pipeline_runs() {
    let spec = spec();
    assert!(spec.serves(&sub("deploy")));
    assert!(spec.serves(&sub("ci")));
    for other in [
        format!("carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{TREE}:archive-push"),
        format!("carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{TREE}:pipeline:"),
        format!(
            "carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:11111111-1111-1111-1111-111111111111:pipeline:deploy"
        ),
        format!("carbon-forge:instance:{INSTANCE}:workspace:{WORKSPACE}:tree:{TREE}0:pipeline:deploy"),
        "repo:100monkeys-ai/nuclear-notes:ref:refs/heads/main".to_string(),
    ] {
        assert!(!spec.serves(&other), "{other}");
    }
}

#[test]
fn a_binding_admits_only_destinations_under_its_prefix() {
    let spec = spec();
    assert!(spec.admits("nuclear-notes/app"));
    assert!(spec.admits("/nuclear-notes/embedder/"));
    for other in [
        "nuclear-notes",
        "nuclear-notes/",
        "nuclear-notes-evil/app",
        "zaru/app",
    ] {
        assert!(!spec.admits(other), "{other}");
    }
}

/// A binding that names its images instead of a folder (Update of
/// 2026-12-24, zaru ITEM-1436).
fn by_name(tree: &str, images: &[&str]) -> Result<PublishBindingSpec, serde_json::Error> {
    serde_json::from_value(json!({
        "name": format!("images-{}", &tree[..4]),
        "instance_id": INSTANCE,
        "workspace_id": WORKSPACE,
        "tree_id": tree,
        "registry": "ghcr.io/100monkeys-ai",
        "images": images,
        "vault_path": "github/ghcr-write",
    }))
}

/// The credential may write every image of the registry, so this check is
/// the only wall: a name is matched whole, never as a beginning.
#[test]
fn an_image_is_admitted_by_its_whole_name_only() {
    let spec = by_name(TREE, &["aegis-runtime", "aegis-git"]).expect("read");
    validate_publish_binding(&spec).expect("accepted");
    for named in ["aegis-runtime", "aegis-git", "/aegis-git/"] {
        assert!(spec.admits(named), "{named}");
    }
    for other in [
        "aegis-runtime-x",
        "aegis-runtime/x",
        "aegis-runtime:latest",
        "aegis-runtim",
        "x/aegis-runtime",
        "aegis-cortex",
        "Aegis-Runtime",
        "",
        "/",
    ] {
        assert!(!spec.admits(other), "{other:?}");
    }
    let bound = vec![record(spec)];
    let refused = choose_publish_binding(&bound, &sub("ci"), "aegis-cortex").unwrap_err();
    assert!(refused.contains("aegis-runtime"), "{refused}");
}

/// A list with nothing in it allows nothing, and is refused when it is put.
#[test]
fn an_empty_list_allows_nothing() {
    let spec = by_name(TREE, &[]).expect("read");
    for destination in ["aegis-runtime", "nuclear-notes/app", "x", ""] {
        assert!(!spec.admits(destination), "{destination:?}");
    }
    let refused = validate_publish_binding(&spec).unwrap_err();
    assert!(refused.contains("allows nothing"), "{refused}");
}

#[test]
fn a_binding_names_images_or_a_folder_and_never_both() {
    let mut both = by_name(TREE, &["aegis-runtime"]).expect("read");
    both.destination_prefix = "nuclear-notes/".into();
    assert!(validate_publish_binding(&both).is_err());
    for bad in [
        "aegis-runtime/",
        "/aegis-runtime",
        "aegis-runtime:latest",
        "aegis-runtime@sha256:00",
        "aegis-*",
        "../aegis-runtime",
        "Aegis-Runtime",
        "",
    ] {
        let spec = by_name(TREE, &["aegis-git", bad]).expect("read");
        let refused = validate_publish_binding(&spec);
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("images")),
            "{bad:?}: {refused:?}"
        );
    }
    let twice = by_name(TREE, &["aegis-git", "aegis-git"]).expect("read");
    assert!(validate_publish_binding(&twice).is_err());
}

/// On a registry whose first folder is an owner, that folder holds every
/// image the owner has.
#[test]
fn a_folder_is_never_everything_an_owner_has() {
    let mut whole = spec();
    whole.registry = "ghcr.io".into();
    whole.destination_prefix = "100monkeys-ai/".into();
    let refused = validate_publish_binding(&whole).unwrap_err();
    assert!(refused.contains("every image"), "{refused}");
    whole.destination_prefix = "100monkeys-ai/nuclear-notes/".into();
    validate_publish_binding(&whole).expect("one folder of the owner's");
}

/// None for a subject no active binding serves; the one binding for a
/// served subject and an admitted destination; a refusal naming the
/// prefixes for a served subject whose destination none admits.
#[test]
fn the_binding_chosen_for_a_run_is_its_trees_for_an_admitted_destination() {
    let bound = vec![record(spec())];
    assert_eq!(
        choose_publish_binding(&bound, &sub("deploy"), "nuclear-notes/app")
            .unwrap()
            .map(|b| b.spec.name.as_str()),
        Some("nuclear-notes")
    );
    assert!(
        choose_publish_binding(&bound, "repo:acme/app", "nuclear-notes/app")
            .unwrap()
            .is_none()
    );
    let refused = choose_publish_binding(&bound, &sub("deploy"), "zaru/app").unwrap_err();
    assert!(refused.contains("zaru/app"), "{refused}");
    assert!(refused.contains("nuclear-notes/"), "{refused}");

    let mut disabled = spec();
    disabled.status = RegistryStatus::Disabled;
    assert!(
        choose_publish_binding(&[record(disabled)], &sub("deploy"), "nuclear-notes/app")
            .unwrap()
            .is_none()
    );

    let mut twin = spec();
    twin.name = "twin".into();
    let both = vec![record(spec()), record(twin)];
    let refused = choose_publish_binding(&both, &sub("deploy"), "nuclear-notes/app").unwrap_err();
    assert!(refused.contains("twin"), "{refused}");
}

#[test]
fn a_source_tag_is_a_full_git_commit_id() {
    let sha1 = "89abcdef0123456789abcdef0123456789abcdef";
    assert_eq!(source_tag(sha1).as_deref(), Some(sha1));
    let sha256 = "a".repeat(64);
    assert_eq!(source_tag(&sha256).as_deref(), Some(sha256.as_str()));
    for bad in [
        "",
        "89abcdef",
        "89ABCDEF0123456789abcdef0123456789abcdef",
        "main",
        "v1.2.3",
    ] {
        assert_eq!(source_tag(bad), None, "{bad}");
    }
}

/// A put creates the binding at revision 1, a second moves it on, a delete
/// removes it; each change is audited with the record before and after.
#[tokio::test]
async fn each_change_is_audited_with_the_record_before_and_after() {
    let repo = InMemoryPublishBindingRepository::new();
    let t = tenant();
    let first = repo.put(&t, &spec(), "alice").await.unwrap();
    assert!(first.before.is_none());
    assert_eq!(first.after.as_ref().unwrap().revision, 1);
    let mut moved = spec();
    moved.destination_prefix = "nn/".into();
    let second = repo.put(&t, &moved, "alice").await.unwrap();
    assert_eq!(second.after.as_ref().unwrap().revision, 2);
    assert_eq!(repo.list(&t).await.unwrap().len(), 1);
    let other = TenantId::new("t-00000000-0000-0000-0000-000000000000").unwrap();
    assert!(repo.list(&other).await.unwrap().is_empty());
    assert!(repo.find(&other, "nuclear-notes").await.unwrap().is_none());
    let deleted = repo.delete(&t, "nuclear-notes", "alice").await.unwrap();
    assert!(deleted.is_some());
    assert!(repo
        .delete(&t, "nuclear-notes", "alice")
        .await
        .unwrap()
        .is_none());

    let rows = repo.audit_rows();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].action, PUBLISH_BINDING_PUT_ACTION);
    assert_eq!(
        rows[1].before_state.as_ref().unwrap()["destination_prefix"],
        "nuclear-notes/"
    );
    assert_eq!(
        rows[1].after_state.as_ref().unwrap()["destination_prefix"],
        "nn/"
    );
    assert_eq!(rows[2].action, PUBLISH_BINDING_DELETED_ACTION);
    assert!(rows[2].after_state.is_none());
    assert!(rows[2].target_resource.starts_with("publish-binding:"));
}

/// The archive commit a run's render answered is kept for that run alone.
#[tokio::test]
async fn a_runs_archive_renders_are_kept_for_that_run() {
    let renders = InMemoryRunArchiveRenders::new();
    let t = tenant();
    let run = uuid::Uuid::new_v4();
    let commit = "89abcdef0123456789abcdef0123456789abcdef";
    renders
        .record(&t, run, "repos/nuclear-notes", "v1", commit)
        .await
        .unwrap();
    renders
        .record(&t, run, "repos/nuclear-notes", "v1", commit)
        .await
        .unwrap();
    assert_eq!(
        renders.commits(&t, run).await.unwrap(),
        vec![commit.to_string()]
    );
    assert!(renders
        .commits(&t, uuid::Uuid::new_v4())
        .await
        .unwrap()
        .is_empty());
    let other = TenantId::new("t-00000000-0000-0000-0000-000000000000").unwrap();
    assert!(renders.commits(&other, run).await.unwrap().is_empty());
}
