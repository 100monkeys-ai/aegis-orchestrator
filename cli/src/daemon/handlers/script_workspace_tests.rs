// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A script request that names a team's workspace acts in that workspace,
//! and one that names none acts in the person's own (AEGIS ADR-110 §D7,
//! ADR-111).
//!
//! Every route of [`scripts_router`] is driven over HTTP through the
//! daemon's real authentication stack, over scripts kept in memory.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use reqwest::Method;
use serde_json::{json, Value};

use aegis_orchestrator_core::application::script_service::{CreateScriptCommand, ScriptService};
use aegis_orchestrator_core::domain::iam::ZaruTier;
use aegis_orchestrator_core::domain::repository::RepositoryError;
use aegis_orchestrator_core::domain::script::{
    Script, ScriptId, ScriptRepository, ScriptVersionSummary,
};
use aegis_orchestrator_core::domain::script_tier_limits::ScriptTierLimits;
use aegis_orchestrator_core::domain::team::Team;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;

use super::{scripts_router, ScriptsState};
use crate::daemon::handlers::workspace_test_support::{
    call, own_workspace, serve_in_a_team, MEMBER,
};

/// Scripts in memory, each with its present version alone as its history.
#[derive(Default)]
struct Scripts(RwLock<HashMap<ScriptId, Script>>);

impl Scripts {
    fn active(&self, matches: impl Fn(&Script) -> bool) -> Vec<Script> {
        self.0
            .read()
            .values()
            .filter(|s| s.deleted_at.is_none() && matches(s))
            .cloned()
            .collect()
    }

    /// The names of the active scripts kept in `tenant`, whoever made them.
    fn names_in(&self, tenant: &TenantId) -> Vec<String> {
        let mut names: Vec<String> = self
            .active(|s| &s.tenant_id == tenant)
            .into_iter()
            .map(|s| s.name)
            .collect();
        names.sort();
        names
    }
}

#[async_trait]
impl ScriptRepository for Scripts {
    async fn save(&self, script: &Script) -> Result<(), RepositoryError> {
        self.0.write().insert(script.id, script.clone());
        Ok(())
    }

    async fn find_by_id(
        &self,
        id: &ScriptId,
        tenant_id: &TenantId,
    ) -> Result<Option<Script>, RepositoryError> {
        Ok(self
            .active(|s| &s.id == id && &s.tenant_id == tenant_id)
            .pop())
    }

    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        created_by: &str,
    ) -> Result<Vec<Script>, RepositoryError> {
        Ok(self.active(|s| &s.tenant_id == tenant_id && s.created_by == created_by))
    }

    async fn find_by_name(
        &self,
        tenant_id: &TenantId,
        created_by: &str,
        name: &str,
    ) -> Result<Option<Script>, RepositoryError> {
        Ok(self
            .active(|s| {
                &s.tenant_id == tenant_id && s.created_by == created_by && s.name == name
            })
            .pop())
    }

    async fn list_versions(
        &self,
        id: &ScriptId,
        tenant_id: &TenantId,
    ) -> Result<Vec<ScriptVersionSummary>, RepositoryError> {
        Ok(self
            .active(|s| &s.id == id && &s.tenant_id == tenant_id)
            .into_iter()
            .map(|s| ScriptVersionSummary {
                version: s.version,
                updated_at: s.updated_at,
                updated_by: s.created_by,
            })
            .collect())
    }

    async fn get_version(
        &self,
        id: &ScriptId,
        tenant_id: &TenantId,
        version: u32,
    ) -> Result<Option<Script>, RepositoryError> {
        Ok(self
            .active(|s| &s.id == id && &s.tenant_id == tenant_id && s.version == version)
            .pop())
    }

    async fn soft_delete(
        &self,
        id: &ScriptId,
        tenant_id: &TenantId,
    ) -> Result<(), RepositoryError> {
        if let Some(script) = self.0.write().get_mut(id) {
            if &script.tenant_id == tenant_id {
                script.soft_delete();
            }
        }
        Ok(())
    }

    async fn count_by_owner(
        &self,
        tenant_id: &TenantId,
        created_by: &str,
    ) -> Result<u32, RepositoryError> {
        Ok(self
            .active(|s| &s.tenant_id == tenant_id && s.created_by == created_by)
            .len() as u32)
    }
}

struct Served {
    base: String,
    team: Team,
    service: Arc<ScriptService>,
    scripts: Arc<Scripts>,
}

async fn serve_scripts() -> Served {
    let scripts = Arc::new(Scripts::default());
    let service = Arc::new(ScriptService::new(
        scripts.clone() as Arc<dyn ScriptRepository>,
        Arc::new(EventBus::new(64)),
    ));
    let (base, team) = serve_in_a_team(
        scripts_router(ScriptsState {
            service: Some(service.clone()),
        }),
        "script:read script:write",
    )
    .await;
    Served {
        base,
        team,
        service,
        scripts,
    }
}

impl Served {
    /// A script of `MEMBER`'s, kept in `tenant`.
    async fn script_in(&self, tenant: &TenantId, name: &str) -> Script {
        self.service
            .create(CreateScriptCommand {
                tenant_id: tenant.clone(),
                created_by: MEMBER.to_string(),
                zaru_tier: ZaruTier::Enterprise,
                name: name.to_string(),
                description: String::new(),
                code: "return 1;".to_string(),
                tags: Vec::new(),
            })
            .await
            .expect("a script is created")
    }
}

fn body(name: &str) -> Value {
    json!({ "name": name, "code": "return 2;" })
}

struct Route {
    name: &'static str,
    method: Method,
    path: String,
    body: Option<Value>,
    /// What it answers for a script it finds.
    found: u16,
}

/// The routes that name one script, the one that deletes it last.
fn routes_of(id: &ScriptId) -> Vec<Route> {
    let path = format!("/v1/scripts/{}", id.0);
    vec![
        Route {
            name: "read",
            method: Method::GET,
            path: path.clone(),
            body: None,
            found: 200,
        },
        Route {
            name: "update",
            method: Method::PUT,
            path: path.clone(),
            body: Some(body("changed")),
            found: 200,
        },
        Route {
            name: "delete",
            method: Method::DELETE,
            path,
            body: None,
            found: 204,
        },
    ]
}

fn is_not_found(status: u16, answer: &Value) -> bool {
    status == 404 && answer["error"] == "script not found"
}

/// Each route that names a script finds a team's only when the request names
/// that team, and the person's own only when it names none.
#[tokio::test]
async fn each_route_finds_a_script_only_in_the_workspace_the_request_names() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    let own = own_workspace();
    let mut failures = Vec::new();
    for (whose, kept_in, named, other) in [
        ("the team's", &team, Some(&team), None),
        ("the person's own", &own, None, Some(&team)),
    ] {
        let script = served.script_in(kept_in, "kept").await;
        for route in routes_of(&script.id) {
            let (status, answer) = call(
                &served.base,
                "member",
                other,
                route.method,
                &route.path,
                route.body,
            )
            .await;
            if !is_not_found(status, &answer) {
                failures.push(format!(
                    "{}: {whose} script was reached from the other workspace: {status} {answer}",
                    route.name
                ));
            }
        }
        // As it was, whatever a route in the other workspace did to it.
        served.scripts.save(&script).await.unwrap();
        for route in routes_of(&script.id) {
            let (status, answer) = call(
                &served.base,
                "member",
                named,
                route.method,
                &route.path,
                route.body,
            )
            .await;
            if status != route.found {
                failures.push(format!(
                    "{}: {whose} script was not reached in its own workspace: {status} {answer}",
                    route.name
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A script is made in the workspace the request names, and in the person's
/// own when it names none; the same name is free in each.
#[tokio::test]
async fn a_script_is_made_in_the_workspace_the_request_names() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    for (named, kept_in) in [(Some(&team), &team), (None, &own_workspace())] {
        let (status, answer) = call(
            &served.base,
            "member",
            named,
            Method::POST,
            "/v1/scripts",
            Some(body("made")),
        )
        .await;
        assert_eq!(status, 201, "naming {named:?}: {answer}");
        assert_eq!(answer["tenant_id"], kept_in.as_str(), "naming {named:?}");
        assert_eq!(served.scripts.names_in(kept_in), ["made"]);
    }
}

/// The list is that of the workspace the request names.
#[tokio::test]
async fn the_list_is_that_of_the_workspace_the_request_names() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    served.script_in(&team, "team-one").await;
    served.script_in(&team, "team-two").await;
    served.script_in(&own_workspace(), "mine").await;
    let mut failures = Vec::new();
    for (named, expected) in [
        (Some(&team), vec!["team-one", "team-two"]),
        (None, vec!["mine"]),
    ] {
        let (status, list) = call(
            &served.base,
            "member",
            named,
            Method::GET,
            "/v1/scripts",
            None,
        )
        .await;
        let mut names: Vec<&str> = list
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["name"].as_str()).collect())
            .unwrap_or_default();
        names.sort_unstable();
        if status != 200 || names != expected {
            failures.push(format!(
                "naming {named:?}: expected {expected:?}, got {status} {list}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The plan's number of scripts is counted in each workspace by itself: a
/// person whose own is full still makes one in the team's.
#[tokio::test]
async fn the_plans_number_of_scripts_is_counted_in_each_workspace() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    let most = ScriptTierLimits::for_tier(ZaruTier::Pro)
        .max_scripts
        .expect("Pro has a limit");
    for n in 0..most {
        served
            .script_in(&own_workspace(), &format!("script-{n}"))
            .await;
    }
    for (named, expected) in [(None, 422), (Some(&team), 201)] {
        let (status, answer) = call(
            &served.base,
            "member",
            named,
            Method::POST,
            "/v1/scripts",
            Some(body("one-more")),
        )
        .await;
        assert_eq!(status, expected, "naming {named:?}: {answer}");
    }
}

/// A script is its maker's: another member of the same team reaches it by no
/// route, has an empty list, and it is kept as it was.
#[tokio::test]
async fn another_member_reaches_only_their_own_scripts() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    let script = served.script_in(&team, "kept").await;
    let mut failures = Vec::new();
    for route in routes_of(&script.id) {
        let (status, answer) = call(
            &served.base,
            "second",
            Some(&team),
            route.method,
            &route.path,
            route.body,
        )
        .await;
        if !is_not_found(status, &answer) {
            failures.push(format!("{}: {status} {answer}", route.name));
        }
    }
    let (status, list) = call(
        &served.base,
        "second",
        Some(&team),
        Method::GET,
        "/v1/scripts",
        None,
    )
    .await;
    if status != 200 || list != json!([]) {
        failures.push(format!("list: expected none, got {status} {list}"));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(served.scripts.names_in(&team), ["kept"]);
}

/// A script's name is its maker's: another member of the same team makes one
/// of the same name, and a member's own second of it is refused.
#[tokio::test]
async fn two_members_of_a_team_each_make_a_script_of_the_same_name() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    for (person, expected) in [("member", 201), ("second", 201), ("member", 409)] {
        let (status, answer) = call(
            &served.base,
            person,
            Some(&team),
            Method::POST,
            "/v1/scripts",
            Some(body("report")),
        )
        .await;
        assert_eq!(status, expected, "{person}: {answer}");
    }
    assert_eq!(served.scripts.names_in(&team), ["report", "report"]);
}

/// A person who is no member of the team is refused 403 on every route that
/// names it, and nothing is made or changed there.
#[tokio::test]
async fn a_non_member_is_refused_on_every_route_that_names_the_team() {
    let served = serve_scripts().await;
    let team = served.team.tenant_id.clone();
    let script = served.script_in(&team, "kept").await;
    let mut routes = routes_of(&script.id);
    for (name, method, body) in [
        ("list", Method::GET, None),
        ("create", Method::POST, Some(body("added"))),
    ] {
        routes.push(Route {
            name,
            method,
            path: "/v1/scripts".to_string(),
            body,
            found: 403,
        });
    }
    let mut failures = Vec::new();
    for route in routes {
        let (status, answer) = call(
            &served.base,
            "outsider",
            Some(&team),
            route.method,
            &route.path,
            route.body,
        )
        .await;
        if status != 403 || answer["error"] != "not_a_team_member" {
            failures.push(format!("{}: {status} {answer}", route.name));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(served.scripts.names_in(&team), ["kept"]);
}
