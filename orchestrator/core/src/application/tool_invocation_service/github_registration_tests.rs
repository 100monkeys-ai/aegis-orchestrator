// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The platform's GitHub registration as its migration seeds it, through a
//! plan and an apply (AEGIS ADR-157, Update of 2026-12-30), with the API text
//! the gateway is given.
//!
//! GitHub is a stand-in that knows methods and addresses alone. An operation
//! reaches it by the method and the path the text gives it, filled as the
//! gateway fills them, so a wrong name in the migration or a wrong path in the
//! text shows here.

use super::*;
use crate::application::credential_service::{
    AppKey, CredentialManagementService, StoreAppConnection,
};
use crate::application::provider_state_service::ProviderStateService;
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
use crate::domain::provider_state::InMemoryProviderStateRepository;
use mockito::Matcher;

/// A copy of the text; `cli/tests/github_provider_registration.rs` holds it to
/// the one the deployment gives the gateway.
const TEXT: &str = include_str!("../../../../../cli/tests/data/github-1.yaml");
const MIGRATIONS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../cli/migrations");

const GROUPS: &str = "/orgs/acme/actions/runner-groups";
const GROUP: &str = "/orgs/acme/actions/runner-groups/7";
const REPOSITORIES: &str = "/orgs/acme/actions/runner-groups/7/repositories";
const WORKFLOW: &str = "acme/web/.github/workflows/deploy.yml@refs/heads/main";
const STATE: &str = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: runner-groups }\nspec:\n  provider: github\n  resources:\n    - { id: deploy, kind: runner_group, org: acme, name: deploy, repositories: [web], workflows: ['acme/web/.github/workflows/deploy.yml@refs/heads/main'] }\n";

/// The JSON between `open` and `close` in the migration, whatever number it
/// has.
fn seeded(open: &str, close: &str) -> Value {
    let file = std::fs::read_dir(MIGRATIONS)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.to_string_lossy()
                .ends_with("_github_provider_registration.sql")
        })
        .expect("the migration that seeds GitHub");
    let sql = std::fs::read_to_string(file).unwrap();
    let (_, rest) = sql.split_once(&format!("'{open}")).unwrap();
    let (inner, _) = rest.split_once(&format!("{close}'::jsonb")).unwrap();
    serde_json::from_str(&format!("{open}{inner}{close}")).unwrap()
}

/// Each operation of the text: its name, its method and its path.
fn operations() -> Vec<(String, String, String)> {
    let text: Value = serde_yaml::from_str(TEXT).unwrap();
    let mut all = Vec::new();
    for (path, methods) in text["paths"].as_object().unwrap() {
        for (method, operation) in methods.as_object().unwrap() {
            let id = operation["operationId"].as_str().unwrap();
            all.push((id.to_string(), method.to_uppercase(), path.clone()));
        }
    }
    all
}

/// The names in braces in `path`.
fn named_in(path: &str) -> Vec<String> {
    path.split('/')
        .filter_map(|part| part.strip_prefix('{')?.strip_suffix('}'))
        .map(str::to_string)
        .collect()
}

/// `path` filled from `args`, which keep what it does not take.
fn address(path: &str, args: &mut Value) -> String {
    let mut filled = path.to_string();
    for name in named_in(path) {
        let value = args.as_object_mut().unwrap().remove(&name);
        let value = match value.expect("a value for the path") {
            Value::String(text) => text,
            other => other.to_string(),
        };
        filled = filled.replace(&format!("{{{name}}}"), &value);
    }
    filled
}

fn repository(name: &str) -> Option<Value> {
    let id = match name {
        "web" => 21,
        "docs" => 22,
        "old" => 23,
        _ => return None,
    };
    Some(json!({ "id": id, "name": name, "full_name": format!("acme/{name}") }))
}

/// GitHub with one group of ours, on the second page of its groups.
struct GitHub {
    group: Value,
    admitted: Vec<Value>,
    /// How many groups, and how many repositories of ours, are counted and not
    /// listed.
    unlisted: (usize, usize),
    /// Every request that writes: its method and address, and its body.
    written: Vec<(String, Value)>,
}

impl GitHub {
    /// A group that admits two repositories too many, and every workflow.
    fn wide() -> Self {
        Self {
            group: json!({
                "id": 7, "name": "deploy", "visibility": "selected", "default": false,
                "inherited": false, "allows_public_repositories": false,
                "restricted_to_workflows": false, "selected_workflows": [],
            }),
            admitted: ["docs", "old", "web"]
                .map(|name| repository(name).unwrap())
                .to_vec(),
            unlisted: (0, 0),
            written: Vec::new(),
        }
    }

    fn answer(&mut self, method: &str, address: &str, body: &Value) -> (u32, Option<Value>) {
        if method != "GET" {
            self.written
                .push((format!("{method} {address}"), body.clone()));
        }
        // GitHub gives 30 entries a page unless it is asked for up to 100.
        let page = (body["page"].as_u64(), body["per_page"].as_u64());
        match (method, address) {
            ("GET", GROUPS) => {
                let groups = match page {
                    (Some(1), Some(100)) => vec![json!({ "id": 1, "name": "Default" })],
                    (Some(2), Some(100)) => vec![self.group.clone()],
                    _ => vec![],
                };
                let count = 2 + self.unlisted.0;
                let body = json!({ "total_count": count, "runner_groups": groups });
                (200, Some(body))
            }
            ("GET", GROUP) => (200, Some(self.group.clone())),
            ("PATCH", GROUP) => {
                for (field, value) in body.as_object().unwrap() {
                    self.group[field] = value.clone();
                }
                (200, Some(self.group.clone()))
            }
            ("GET", REPOSITORIES) => {
                let admitted = match page {
                    (Some(1), Some(100)) => self.admitted.clone(),
                    _ => vec![],
                };
                let count = self.admitted.len() + self.unlisted.1;
                let body = json!({ "total_count": count, "repositories": admitted });
                (200, Some(body))
            }
            ("PUT", REPOSITORIES) => {
                let ids = body["selected_repository_ids"].as_array().unwrap();
                self.admitted = ["docs", "old", "web"]
                    .into_iter()
                    .filter_map(repository)
                    .filter(|repository| ids.contains(&repository["id"]))
                    .collect();
                (204, None)
            }
            ("GET", other) => match other.strip_prefix("/repos/acme/").and_then(repository) {
                Some(repository) => (200, Some(repository)),
                None => (404, None),
            },
            _ => (404, None),
        }
    }
}

/// A node with the seeded registration, the state saved and an App connected.
struct Node {
    stub: StubGateway,
    h: Harness,
    github: Arc<StdMutex<GitHub>>,
    app: CredentialBindingId,
    _tls: Tls,
}

impl Node {
    async fn new(github: GitHub, tokens: &str) -> Self {
        let github = Arc::new(StdMutex::new(github));
        let stub = StubGateway::new(vec![], Answer::Result("{}".into()));
        let (provider, all) = (github.clone(), operations());
        *stub.api.lock().unwrap() = StubApi {
            provider: "github-app".into(),
            operations: all
                .iter()
                .map(|(id, method, path)| ApiOperation {
                    operation_id: id.clone(),
                    method: method.clone(),
                    path_parameters: named_in(path),
                })
                .collect(),
            keeper: Some(Arc::new(move |call: &PbCallApiOperationRequest| {
                let (_, method, path) = all
                    .iter()
                    .find(|(id, _, _)| *id == call.operation_id)
                    .expect("an operation of the text");
                let mut args = serde_json::from_str(&call.parameters_json).unwrap();
                let address = address(path, &mut args);
                provider.lock().unwrap().answer(method, &address, &args)
            })),
            ..StubApi::default()
        };

        let event_bus = Arc::new(EventBus::new(64));
        let credentials = Arc::new(
            StandardCredentialManagementService::new(
                Arc::new(Bindings::default()),
                Arc::new(SecretsManager::from_store(
                    Arc::new(TestSecretStore::new()),
                    event_bus.clone(),
                )),
                event_bus,
                Arc::new(OAuthProviderRegistry::new()),
            )
            .with_app_token_address(tokens),
        );
        let (url, tls, shutdown) = serve_tls(stub.clone()).await;
        std::mem::forget(shutdown);
        let mut h = harness(Setup {
            ca: Some(tls.ca_path.clone()),
            credentials: Some(credentials.clone()),
            ..Setup::gateway(&url)
        })
        .await;
        let registration = json!({
            "name": "github", "connection": "github-app",
            "kinds": seeded("[", "]"), "rights": seeded("{", "}"),
        });
        let states = Arc::new(ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                serde_json::from_value(registration).unwrap(),
            ])),
        ));
        states.register(&h.tenant, STATE, USER).await.unwrap();
        h.service = h.service.with_provider_state_service(states);
        let app = credentials
            .store_app_connection(StoreAppConnection {
                owner_user_id: USER.into(),
                tenant_id: h.tenant.clone(),
                label: "The App".into(),
                key: AppKey {
                    app_id: "11".into(),
                    installation_id: "22".into(),
                    private_key: key(),
                },
            })
            .await
            .unwrap();
        Self {
            stub,
            h,
            github,
            app: app.id,
            _tls: tls,
        }
    }

    async fn act(&self, act: &str) -> Value {
        let person = UserIdentity {
            sub: USER.to_string(),
            realm_slug: "zaru-consumer".to_string(),
            email: None,
            email_verified: false,
            name: None,
            identity_kind: IdentityKind::ConsumerUser {
                zaru_tier: ZaruTier::Pro,
                tenant_id: self.h.tenant.clone(),
            },
        };
        let scope = TenantScope::new(self.h.tenant.clone(), person.identity_kind.clone());
        let mut args = json!({ "name": "runner-groups", "connection": self.app.0.to_string() });
        match self
            .h
            .service
            .invoke_aegis_provider_state_tool(
                &format!("aegis.provider_state.{act}"),
                &mut args,
                self.h.execution,
                self.h.agent_id,
                Some(&person),
                &scope,
                None,
            )
            .await
        {
            Ok(ToolInvocationResult::Direct(report)) => report,
            other => panic!("{act} answered {other:?}"),
        }
    }

    /// The calls the gateway received since the last look: whether each may
    /// only read, and the token it carried.
    fn calls(&self) -> Vec<(bool, String)> {
        std::mem::take(&mut self.stub.api.lock().unwrap().calls)
            .into_iter()
            .map(|call| {
                let handed = call.credential.expect("a connection");
                assert_eq!(handed.provider, "github-app");
                (call.read_only, handed.credential.unwrap().value)
            })
            .collect()
    }
}

/// A key made for this run of the tests.
fn key() -> SensitiveString {
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    let key = rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048).unwrap();
    SensitiveString::new(key.to_pkcs1_pem(LineEnding::LF).unwrap().as_str())
}

/// The provider's answer to a request for exactly the rights `rights`, which
/// says that the token has these: one with more is not used.
async fn token(server: &mut mockito::ServerGuard, rights: &Value, token: &str) {
    let ends = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let answer = json!({ "token": token, "expires_at": ends, "permissions": rights });
    server
        .mock("POST", "/app/installations/22/access_tokens")
        .match_body(Matcher::Json(json!({ "permissions": rights })))
        .with_status(201)
        .with_body(answer.to_string())
        .create_async()
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seeded_registration_narrows_a_runner_group_and_finds_it_in_place() {
    let mut server = mockito::Server::new_async().await;
    let rights = seeded("{", "}");
    token(&mut server, &rights["read"], "a-reading-token").await;
    token(&mut server, &rights["write"], "a-writing-token").await;
    let node = Node::new(GitHub::wide(), &server.url()).await;

    let plan = node.act("plan").await;
    assert_eq!(plan["resources"][0]["status"], "changed", "{plan}");
    let diff = plan["resources"][0]["diff"].as_str().unwrap();
    for part in [
        "found as id 7",
        "would change repositories: remove docs (id 22), old (id 23)",
        "would set restricted_to_workflows from false to true",
        // A name that is more than a plain word stands in quotes.
        &format!("would change selected_workflows: add \"{WORKFLOW}\""),
    ] {
        assert!(diff.contains(part), "{part}: {diff}");
    }
    // Nothing else differs, so nothing else is told.
    for part in ["visibility", "allows_public", "leaves out", "not checked"] {
        assert!(!diff.contains(part), "{part}: {diff}");
    }
    assert!(node.github.lock().unwrap().written.is_empty());
    let calls = node.calls();
    assert!(!calls.is_empty());
    for call in calls {
        assert_eq!(call, (true, "a-reading-token".to_string()));
    }

    let apply = node.act("apply").await;
    assert_eq!(apply["changed"], 1, "{apply}");
    assert_eq!(apply["failed"], 0, "{apply}");
    // The repositories first: a run that ends between the two leaves the group
    // narrower than it was.
    assert_eq!(
        node.github.lock().unwrap().written,
        [
            (
                format!("PUT {REPOSITORIES}"),
                json!({ "selected_repository_ids": [21] })
            ),
            (
                format!("PATCH {GROUP}"),
                json!({
                    "name": "deploy", "visibility": "selected",
                    "allows_public_repositories": false, "restricted_to_workflows": true,
                    "selected_workflows": [WORKFLOW],
                })
            ),
        ]
    );
    for (_, token) in node.calls() {
        assert_eq!(token, "a-writing-token");
    }

    let again = node.act("plan").await;
    assert_eq!(again["resources"][0]["status"], "ok", "{again}");
}

/// An entry that is counted and not listed would go without its name in the
/// plan, so neither a plan nor an apply goes on without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seeded_registration_changes_nothing_by_a_list_that_is_not_whole() {
    let mut server = mockito::Server::new_async().await;
    let rights = seeded("{", "}");
    token(&mut server, &rights["read"], "a-reading-token").await;
    token(&mut server, &rights["write"], "a-writing-token").await;
    for (unlisted, why) in [
        ((1, 0), "counts 3 entries and lists 2"),
        ((0, 1), "counts 4 entries and lists 3"),
    ] {
        let github = GitHub {
            unlisted,
            ..GitHub::wide()
        };
        let node = Node::new(github, &server.url()).await;
        for act in ["plan", "apply"] {
            let report = node.act(act).await;
            assert_eq!(report["failed"], 1, "{act}: {report}");
            let diff = report["resources"][0]["diff"].as_str().unwrap();
            assert!(diff.contains(why), "{act}: {report}");
        }
        assert!(node.github.lock().unwrap().written.is_empty(), "{why}");
    }
}

/// A group open to all, or to public repositories, is closed by the values the
/// registration fixes, though the state names neither.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_seeded_registration_closes_a_group_that_was_opened() {
    let mut server = mockito::Server::new_async().await;
    let rights = seeded("{", "}");
    token(&mut server, &rights["read"], "a-reading-token").await;
    let mut github = GitHub::wide();
    github.group["visibility"] = json!("all");
    github.group["allows_public_repositories"] = json!(true);
    let node = Node::new(github, &server.url()).await;
    let plan = node.act("plan").await;
    let diff = plan["resources"][0]["diff"].as_str().unwrap();
    for part in [
        "visibility from \"all\" to \"selected\"",
        "allows_public_repositories from true to false",
    ] {
        assert!(diff.contains(part), "{part}: {diff}");
    }
}
