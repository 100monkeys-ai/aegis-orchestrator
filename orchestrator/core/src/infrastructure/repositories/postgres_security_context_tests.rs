// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # The orchestrator's security contexts in PostgreSQL (AEGIS DEC-168 C2)
//!
//! CLAUSE-350: "The orchestrator persists contexts across a restart. A
//! context removed from `aegis-config.yaml` is removed at the next start. A
//! tenant's context is invisible to another tenant."
//!
//! Each test runs against a database of its own ([`TestDb`]); outside CI
//! without the harness it does nothing and says so.

use crate::domain::node_config::{ClosedContext, SharedContexts};
use crate::domain::security_context::repository::SecurityContextRepository;
use crate::domain::security_context::{Capability, SecurityContext, SecurityContextMetadata};
use crate::domain::shared_kernel::TenantId;
use crate::infrastructure::repositories::postgres_security_context::{
    ConfigSyncReport, ContextSource, PostgresSecurityContextRepository,
};
use crate::infrastructure::repositories::test_db::TestDb;

fn context(name: &str, tool_pattern: &str) -> SecurityContext {
    SecurityContext {
        name: name.to_string(),
        description: format!("{name} for the test"),
        capabilities: vec![Capability {
            tool_pattern: tool_pattern.to_string(),
            path_allowlist: None,
            command_allowlist: None,
            subcommand_allowlist: Some(
                [("npm".to_string(), vec!["install".to_string()])]
                    .into_iter()
                    .collect(),
            ),
            domain_allowlist: Some(vec!["example.com".to_string()]),
            max_response_size: Some(4096),
            rate_limit: None,
            max_concurrent: Some(2),
            env_var_denylist: Some(vec!["VENDOR_*".to_string()]),
        }],
        deny_list: vec!["fs.delete".to_string()],
        metadata: SecurityContextMetadata {
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            version: 1,
        },
    }
}

fn tenant(slug: &str) -> TenantId {
    TenantId::from_realm_slug(slug).expect("a tenant slug")
}

fn closed(name: &str) -> ClosedContext {
    ClosedContext {
        name: name.to_string(),
        reason: "the layer cannot be read".to_string(),
    }
}

fn names(contexts: Vec<SecurityContext>) -> Vec<String> {
    contexts.into_iter().map(|context| context.name).collect()
}

/// A context declared in `aegis-config.yaml` is read back, whole, by a new
/// repository over the same database: the orchestrator's next start.
#[tokio::test]
async fn a_config_context_survives_a_restart() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let first = PostgresSecurityContextRepository::new(db.pool.clone());
    first
        .sync_config(
            &[context("zaru-free", "web.*"), context("zaru-pro", "fs.*")],
            SharedContexts::Whole,
        )
        .await
        .expect("the start's sync");
    drop(first);

    let restarted = PostgresSecurityContextRepository::new(db.pool.clone());
    let found = restarted
        .find_by_name("zaru-free")
        .await
        .expect("a read")
        .expect("zaru-free survives the restart");
    let declared = context("zaru-free", "web.*");
    assert_eq!(found.capabilities, declared.capabilities);
    assert_eq!(found.deny_list, declared.deny_list);
    assert_eq!(found.description, declared.description);
    assert_eq!(
        names(restarted.list_all().await.expect("a list")),
        ["zaru-free", "zaru-pro"]
    );
    assert_eq!(
        restarted
            .source_of(None, "zaru-free")
            .await
            .expect("a read"),
        Some(ContextSource::Config)
    );
    db.drop().await;
}

/// A context no longer declared is gone at the next start; one still
/// declared keeps its row, and its version moves only when its definition
/// changes.
#[tokio::test]
async fn a_context_removed_from_config_is_removed_at_the_next_start() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresSecurityContextRepository::new(db.pool.clone());
    repo.sync_config(
        &[context("zaru-free", "web.*"), context("zaru-pro", "fs.*")],
        SharedContexts::Whole,
    )
    .await
    .expect("the first start");

    let report = repo
        .sync_config(&[context("zaru-free", "web.*")], SharedContexts::Whole)
        .await
        .expect("the next start");
    assert_eq!(
        report,
        ConfigSyncReport {
            written: vec![],
            removed: vec!["zaru-pro".to_string()],
        }
    );
    assert!(repo
        .find_by_name("zaru-pro")
        .await
        .expect("a read")
        .is_none());
    let kept = repo
        .find_by_name("zaru-free")
        .await
        .expect("a read")
        .expect("still declared");
    assert_eq!(kept.metadata.version, 1, "unchanged, it keeps its version");

    repo.sync_config(&[context("zaru-free", "mail.*")], SharedContexts::Whole)
        .await
        .expect("a changed definition");
    let changed = repo
        .find_by_name("zaru-free")
        .await
        .expect("a read")
        .expect("still declared");
    assert_eq!(changed.capabilities[0].tool_pattern, "mail.*");
    assert_eq!(changed.metadata.version, 2);
    db.drop().await;
}

/// A context this node could not read is not in its declared list. Its row
/// stays for the other nodes, and this node refuses it with the reason.
#[tokio::test]
async fn a_context_closed_here_keeps_its_row_and_is_refused_here() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let other_node = PostgresSecurityContextRepository::new(db.pool.clone());
    other_node
        .sync_config(
            &[
                context("npm-only", "cmd.run"),
                context("zaru-free", "web.*"),
            ],
            SharedContexts::Whole,
        )
        .await
        .expect("the other node's start");

    let this_node =
        PostgresSecurityContextRepository::new(db.pool.clone()).closing(vec![closed("npm-only")]);
    let report = this_node
        .sync_config(&[context("zaru-free", "web.*")], SharedContexts::Whole)
        .await
        .expect("this node's start");
    assert_eq!(report, ConfigSyncReport::default());

    let refused = this_node
        .find_by_name("npm-only")
        .await
        .expect_err("closed here");
    assert_eq!(
        refused.downcast_ref::<ClosedContext>(),
        Some(&closed("npm-only"))
    );
    let refused = this_node
        .find_for_tenant(&tenant("acme"), "npm-only")
        .await
        .expect_err("closed here for every tenant");
    assert!(refused.is::<ClosedContext>());
    assert_eq!(
        names(this_node.list_all().await.expect("a list")),
        ["zaru-free"]
    );
    assert!(
        other_node
            .find_by_name("npm-only")
            .await
            .expect("a read")
            .is_some(),
        "the row is still there"
    );
    db.drop().await;
}

/// A start that does not know every name of the set removes nothing, and one
/// that could not read the set changes nothing.
#[tokio::test]
async fn a_set_not_read_whole_removes_no_row() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresSecurityContextRepository::new(db.pool.clone());
    repo.sync_config(
        &[context("zaru-free", "web.*"), context("zaru-pro", "fs.*")],
        SharedContexts::Whole,
    )
    .await
    .expect("the first start");

    let report = repo
        .sync_config(&[context("zaru-free", "mail.*")], SharedContexts::InPart)
        .await
        .expect("a start that read a part");
    assert_eq!(
        report,
        ConfigSyncReport {
            written: vec!["zaru-free".to_string()],
            removed: vec![],
        }
    );

    let report = repo
        .sync_config(&[context("zaru-free", "*")], SharedContexts::Unread)
        .await
        .expect("a start that read nothing");
    assert_eq!(report, ConfigSyncReport::default());
    let kept = repo
        .find_by_name("zaru-free")
        .await
        .expect("a read")
        .expect("still stored");
    assert_eq!(kept.capabilities[0].tool_pattern, "mail.*");
    assert_eq!(
        names(repo.list_all().await.expect("a list")),
        ["zaru-free", "zaru-pro"]
    );
    db.drop().await;
}

/// A tenant's own context is read by that tenant alone. Another tenant, the
/// global lookup and the global list never see it, and the start's sync
/// never removes it.
#[tokio::test]
async fn a_tenant_context_is_invisible_to_another_tenant() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresSecurityContextRepository::new(db.pool.clone());
    repo.sync_config(&[context("zaru-free", "web.*")], SharedContexts::Whole)
        .await
        .expect("the start's sync");
    let (a, b) = (tenant("acme"), tenant("globex"));
    repo.save_tenant_context(&a, context("deploy-docs", "cmd.run"))
        .await
        .expect("tenant A's own context");

    assert!(repo
        .find_for_tenant(&a, "deploy-docs")
        .await
        .expect("a read")
        .is_some());
    assert!(
        repo.find_for_tenant(&b, "deploy-docs")
            .await
            .expect("a read")
            .is_none(),
        "tenant B never reads tenant A's context"
    );
    assert!(repo
        .find_by_name("deploy-docs")
        .await
        .expect("a read")
        .is_none());
    assert_eq!(names(repo.list_all().await.expect("a list")), ["zaru-free"]);
    assert_eq!(
        names(repo.list_for_tenant(&b).await.expect("a list")),
        ["zaru-free"],
        "B sees the globals only"
    );
    assert!(
        repo.find_for_tenant(&b, "zaru-free")
            .await
            .expect("a read")
            .is_some(),
        "a tenant resolves a global"
    );

    repo.sync_config(&[], SharedContexts::Whole)
        .await
        .expect("a start with no contexts");
    assert!(
        repo.find_for_tenant(&a, "deploy-docs")
            .await
            .expect("a read")
            .is_some(),
        "the sync never removes a tenant's context"
    );
    db.drop().await;
}

/// A tenant's own context may not use a reserved global prefix or a global's
/// name, so it cannot stand in for its tier context (DEC-168 Q1).
#[tokio::test]
async fn a_tenant_context_never_takes_a_global_name_or_prefix() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo =
        PostgresSecurityContextRepository::new(db.pool.clone()).closing(vec![closed("npm-only")]);
    repo.sync_config(&[context("ops-shared", "web.*")], SharedContexts::Whole)
        .await
        .expect("the start's sync");
    let a = tenant("acme");
    for name in [
        "zaru-free",
        "aegis-system-x",
        "aegis-tenant-user",
        "ops-shared",
        "npm-only",
    ] {
        assert!(
            repo.save_tenant_context(&a, context(name, "*"))
                .await
                .is_err(),
            "{name} is refused for a tenant"
        );
    }
    db.drop().await;
}

/// A name the configuration takes after a tenant did is the global's from
/// then on, in the lookup and in the list.
#[tokio::test]
async fn a_later_global_wins_over_a_tenants_older_context() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let repo = PostgresSecurityContextRepository::new(db.pool.clone());
    let a = tenant("acme");
    repo.save_tenant_context(&a, context("docs", "*"))
        .await
        .expect("the name is free");
    repo.sync_config(&[context("docs", "web.*")], SharedContexts::Whole)
        .await
        .expect("the start's sync");

    let found = repo
        .find_for_tenant(&a, "docs")
        .await
        .expect("a read")
        .expect("both have it");
    assert_eq!(found.capabilities[0].tool_pattern, "web.*");
    let listed = repo.list_for_tenant(&a).await.expect("a list");
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0].capabilities[0].tool_pattern, "web.*");
    db.drop().await;
}
