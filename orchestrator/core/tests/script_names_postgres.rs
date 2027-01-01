// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A saved script's name is unique for each person in a workspace (AEGIS
//! ADR-110 §D7): two members of a team each keep a script of the same name,
//! and one member's second active script of a name is refused, by the service
//! and by the database itself.
//!
//! Every migration, in a PostgreSQL database of its own, through PgBouncer
//! in transaction mode (`test_db`: `AEGIS_TEST_POSTGRES_URL` and
//! `AEGIS_TEST_PGBOUNCER_URL`; without them it does nothing and says so,
//! and in CI it fails).

use std::sync::Arc;

use aegis_orchestrator_core::application::script_service::{
    CreateScriptCommand, ScriptService, ScriptServiceError, UpdateScriptCommand,
};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::script::{Script, ScriptRepository};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::repositories::PostgresScriptRepository;
use sqlx::PgPool;

#[path = "../src/infrastructure/repositories/test_db.rs"]
mod test_db;
use test_db::TestDb;

async fn team(pool: &PgPool) -> TenantId {
    sqlx::query(
        "INSERT INTO tenants (slug, display_name, keycloak_realm, openbao_namespace) \
         VALUES ('t-team', 't-team', 't-team', 't-team')",
    )
    .execute(pool)
    .await
    .unwrap();
    TenantId::from_string("t-team").unwrap()
}

fn service(pool: &PgPool) -> ScriptService {
    ScriptService::new(
        Arc::new(PostgresScriptRepository::new(pool.clone())),
        Arc::new(EventBus::new(64)),
    )
}

fn named(tenant: &TenantId, owner: &str, name: &str) -> CreateScriptCommand {
    CreateScriptCommand {
        tenant_id: tenant.clone(),
        created_by: owner.to_string(),
        zaru_tier: ZaruTier::Pro,
        name: name.to_string(),
        description: String::new(),
        code: format!("return '{owner}';"),
        tags: Vec::new(),
    }
}

fn renamed(name: &str) -> UpdateScriptCommand {
    UpdateScriptCommand {
        name: name.to_string(),
        description: String::new(),
        code: "return 2;".to_string(),
        tags: Vec::new(),
    }
}

#[tokio::test]
async fn two_members_of_a_team_each_keep_a_script_of_the_same_name() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let team = team(&db.pool).await;
    let scripts = service(&db.pool);

    let alices = scripts
        .create(named(&team, "alice", "report"))
        .await
        .expect("the first script of the name");
    let bobs = scripts
        .create(named(&team, "bob", "report"))
        .await
        .expect("another member's script of the same name");

    for (owner, own) in [("alice", &alices), ("bob", &bobs)] {
        let list = scripts.list(&team, owner).await.unwrap();
        assert_eq!(list.len(), 1, "{owner} lists only their own");
        assert_eq!(list[0].id, own.id, "{owner} lists their own");
        let second = scripts.create(named(&team, owner, "report")).await;
        assert!(
            matches!(second, Err(ScriptServiceError::DuplicateName)),
            "{owner}'s second script of the name: {second:?}"
        );
    }
    db.drop().await;
}

#[tokio::test]
async fn a_script_is_renamed_to_a_colleagues_name_but_not_to_ones_own_second() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let team = team(&db.pool).await;
    let scripts = service(&db.pool);
    scripts
        .create(named(&team, "alice", "report"))
        .await
        .unwrap();
    scripts.create(named(&team, "bob", "kept")).await.unwrap();
    let draft = scripts.create(named(&team, "bob", "draft")).await.unwrap();

    let own = scripts
        .update(&draft.id, &team, "bob", renamed("kept"))
        .await;
    assert!(
        matches!(own, Err(ScriptServiceError::DuplicateName)),
        "a name bob uses already: {own:?}"
    );
    let updated = scripts
        .update(&draft.id, &team, "bob", renamed("report"))
        .await
        .expect("a name only a colleague uses");
    assert_eq!((updated.name.as_str(), updated.version), ("report", 2));
    db.drop().await;
}

/// Wait until a statement in this database waits for another transaction.
async fn until_one_waits(pool: &PgPool) {
    for _ in 0..500 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the save never waited for the other one");
}

/// Another save of alice's under `name`, written and not yet committed: the
/// service's own look does not see it.
async fn a_save_under_way(
    pool: &PgPool,
    team: &TenantId,
    name: &str,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut other = pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO scripts (tenant_id, created_by, name, code) \
         VALUES ($1, 'alice', $2, 'return 1;')",
    )
    .bind(team.as_str())
    .bind(name)
    .execute(&mut *other)
    .await
    .unwrap();
    other
}

/// Of two saves of one name by one person at the same moment, the one that
/// comes second is told that the name is taken, as it is a moment later: a
/// new script and a renamed one alike.
#[tokio::test]
async fn the_later_of_two_saves_at_the_same_moment_is_a_duplicate_name() {
    let Some(db) = TestDb::migrated_direct().await else {
        return;
    };
    let team = team(&db.pool).await;
    let scripts = Arc::new(service(&db.pool));
    let draft = scripts
        .create(named(&team, "alice", "draft"))
        .await
        .unwrap();

    let other = a_save_under_way(&db.pool, &team, "report").await;
    let creating = tokio::spawn({
        let (scripts, team) = (scripts.clone(), team.clone());
        async move { scripts.create(named(&team, "alice", "report")).await }
    });
    until_one_waits(&db.pool).await;
    other.commit().await.unwrap();
    let created = creating.await.unwrap();

    let other = a_save_under_way(&db.pool, &team, "summary").await;
    let renaming = tokio::spawn({
        let (scripts, team, id) = (scripts.clone(), team.clone(), draft.id);
        async move {
            scripts
                .update(&id, &team, "alice", renamed("summary"))
                .await
        }
    });
    until_one_waits(&db.pool).await;
    other.commit().await.unwrap();
    let updated = renaming.await.unwrap();

    let kept = scripts.get(&draft.id, &team, "alice").await.unwrap();
    let versions = scripts
        .list_versions(&draft.id, &team, "alice")
        .await
        .unwrap();
    db.drop().await;
    assert!(
        matches!(created, Err(ScriptServiceError::DuplicateName)),
        "a new script: {created:?}"
    );
    assert!(
        matches!(updated, Err(ScriptServiceError::DuplicateName)),
        "a renamed script: {updated:?}"
    );
    assert_eq!((kept.name.as_str(), kept.version), ("draft", 1));
    assert_eq!(versions.len(), 1, "the refused rename left a version");
}

/// Past the service's own look, the database holds the rule: a person's
/// second active script of a name is refused. A deleted script gives its
/// name back.
#[tokio::test]
async fn the_database_refuses_a_persons_second_active_script_of_a_name() {
    let Some(db) = TestDb::migrated().await else {
        return;
    };
    let team = team(&db.pool).await;
    let repo = PostgresScriptRepository::new(db.pool.clone());
    let script = |owner: &str| {
        Script::new(
            team.clone(),
            owner.to_string(),
            "report".to_string(),
            String::new(),
            "return 1;".to_string(),
            Vec::new(),
        )
        .unwrap()
    };

    let first = script("alice");
    repo.save(&first).await.expect("the first");
    repo.save(&script("bob"))
        .await
        .expect("another person's of the same name");
    let second = script("alice");
    repo.save(&second)
        .await
        .expect_err("one person's second active script of the name");

    repo.soft_delete(&first.id, &team).await.unwrap();
    repo.save(&second)
        .await
        .expect("the name is free once the first is deleted");
    db.drop().await;
}
