//! A provider kind mapped to a REST API stored at the gateway (AEGIS ADR-157,
//! Update of 2026-12-30), from the tool a person calls to the request the
//! gateway receives.

use super::*;
use crate::application::provider_state_service::ProviderStateService;
use crate::domain::iam::{IdentityKind, TenantScope, UserIdentity, ZaruTier};
use crate::domain::provider_registration::InMemoryProviderRegistrationRepository;
use crate::domain::provider_state::InMemoryProviderStateRepository;
use crate::infrastructure::seal_gateway_proto::RegistrationOwner;

#[path = "provider_api_app_tests.rs"]
mod apps;
#[path = "provider_api_object_tests.rs"]
mod objects;
#[path = "provider_api_workflow_tests.rs"]
mod workflow_steps;

const API: &str = "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b";
const PROVIDER: &str = "hosting";
const STATE: &str = "apiVersion: 100monkeys.ai/v1\nkind: ProviderState\nmetadata: { name: sites }\nspec:\n  provider: hosting\n  resources:\n    - { id: web, kind: site, owner: acme, site: web, plan: small }\n";

fn registration(connection: Option<&str>) -> Value {
    let mut registration = json!({
        "name": PROVIDER,
        "kinds": [{
            "kind": "site", "mode": "tools", "api": API, "identity": ["owner", "site"],
            "read": "sites/get", "create": "sites/create", "update": "sites/update",
            "shape": {
                "object": { "slug": { "$field": "site" }, "plan": { "$field": "plan" } },
                "absent": { "status": 404 },
            },
        }],
    });
    if let Some(connection) = connection {
        registration["connection"] = json!(connection);
    }
    if connection == Some("github-app") {
        registration["kinds"][0]["no_repository"] = json!(true);
        registration["rights"] = json!({
            "read": { "pages": "read" },
            "write": { "pages": "write" },
        });
    }
    registration
}

/// The stub with that API, whose reads answer `status` and `body`.
fn hosting(provider: &str, status: u32, body: Option<Value>) -> StubGateway {
    let stub = StubGateway::new(vec![], Answer::Result("{}".into()));
    *stub.api.lock().unwrap() = StubApi {
        provider: provider.into(),
        operations: [
            ("sites/get", "GET", vec!["owner", "site"]),
            ("sites/create", "POST", vec!["owner"]),
            ("sites/update", "PATCH", vec!["owner", "site"]),
        ]
        .into_iter()
        .map(|(id, method, path)| ApiOperation {
            operation_id: id.into(),
            method: method.into(),
            path_parameters: path.into_iter().map(str::to_string).collect(),
        })
        .collect(),
        read: (status, body.map(|body| body.to_string())),
        ..StubApi::default()
    };
    stub
}

struct Hosting {
    stub: StubGateway,
    h: Harness,
    vault: Vault,
    states: Arc<ProviderStateService>,
    _tls: Tls,
}

impl Hosting {
    /// A node whose platform offers `registration`, with the state saved.
    async fn new(stub: StubGateway, registration: Value) -> Self {
        Self::with_state(stub, registration, STATE).await
    }

    async fn with_state(stub: StubGateway, registration: Value, state: &str) -> Self {
        let vault = Vault::new("https://token.example.test/token");
        Self::with_vault(stub, registration, state, vault).await
    }

    async fn with_vault(stub: StubGateway, registration: Value, state: &str, vault: Vault) -> Self {
        let (url, tls, shutdown) = serve_tls(stub.clone()).await;
        std::mem::forget(shutdown);
        let mut h = harness(Setup {
            ca: Some(tls.ca_path.clone()),
            credentials: Some(vault.service.clone()),
            ..Setup::gateway(&url)
        })
        .await;
        let states = Arc::new(ProviderStateService::new(
            Arc::new(InMemoryProviderStateRepository::default()),
            Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
                serde_json::from_value(registration).unwrap(),
            ])),
        ));
        states.register(&h.tenant, state, USER).await.unwrap();
        h.service = h.service.with_provider_state_service(states.clone());
        Self {
            stub,
            h,
            vault,
            states,
            _tls: tls,
        }
    }

    async fn connect(&self, user: &str, value: &str) -> CredentialBindingId {
        let fields = [("value", value)];
        self.vault
            .bind(
                &self.h.tenant,
                user,
                PROVIDER,
                CredentialType::Secret,
                &fields,
                &[],
            )
            .await
    }

    async fn act(&self, act: &str, mut args: Value) -> Value {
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
        args["name"] = json!("sites");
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
            Ok(ToolInvocationResult::Direct(record)) => record,
            other => panic!("{act} answered {other:?}"),
        }
    }

    /// The arguments an apply is stored with at the approval gate.
    async fn card(&self) -> Value {
        self.card_of(json!({})).await.unwrap()
    }

    /// The same for an apply with `args`, or why it is refused before a
    /// person is asked.
    async fn card_of(&self, args: Value) -> Result<Value, String> {
        let mut card = args;
        card["name"] = json!("sites");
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
        let (service, tenant) = (&self.h.service, &self.h.tenant);
        service
            .show_state_to_apply("aegis.provider_state.apply", tenant, &mut card)
            .await?;
        let acting = service
            .gateway_acting(
                self.h.agent_id,
                self.h.execution,
                tenant,
                Some(&person),
                None,
            )
            .await;
        service
            .show_plan_to_apply(tenant, self.h.execution.0, &acting, &mut card)
            .await?;
        Ok(card)
    }

    fn calls(&self) -> Vec<PbCallApiOperationRequest> {
        self.stub.api.lock().unwrap().calls.clone()
    }
}

/// The chosen connection is handed over with its provider, a plan only reads
/// and says so, and an apply writes the difference to the object's address.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kind_of_an_api_is_read_and_written_with_the_chosen_connection() {
    let there = json!({ "id": 7, "slug": "web", "plan": "large" });
    let t = Hosting::new(
        hosting(PROVIDER, 200, Some(there)),
        registration(Some(PROVIDER)),
    )
    .await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.connect(USER, "newer-value").await;
    t.h.choose(PROVIDER, chosen);

    let plan = t.act("plan", json!({})).await;
    assert_eq!(
        plan["resources"][0]["diff"], "would set plan from \"large\" to \"small\"",
        "{plan}"
    );
    let read = t.calls().remove(0);
    assert_eq!(t.calls().len(), 1);
    assert_eq!(read.operation_id, "sites/get");
    assert_eq!(read.api_spec_id, API);
    assert!(read.read_only);
    assert_eq!(read.registration_owner(), RegistrationOwner::Platform);
    let handed = read.credential.expect("the connection");
    assert_eq!(handed.provider, PROVIDER);
    assert_eq!(handed.credential.unwrap().value, "chosen-value");

    let apply = t.act("apply", json!({})).await;
    assert_eq!(apply["resources"][0]["status"], "changed", "{apply}");
    let calls = t.calls();
    let write = &calls[2];
    assert_eq!(write.operation_id, "sites/update");
    assert!(!write.read_only && calls[1].read_only);
    let sent: Value = serde_json::from_str(&write.parameters_json).unwrap();
    assert_eq!(
        sent,
        json!({ "owner": "acme", "site": "web", "slug": "web", "plan": "small" })
    );
}

/// The newest is never taken: a refusal names what would fit instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_connection_of_the_persons_own_chosen_nothing_is_sent() {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let mine = t.connect(USER, "mine-value").await;
    let plan = t.act("plan", json!({})).await;
    let why = plan["resources"][0]["diff"].as_str().unwrap();
    assert_eq!(plan["failed"], 1, "{plan}");
    assert!(why.contains(&mine.0.to_string()), "{why}");

    let colleagues = t.connect("user-2", "colleagues-value").await;
    t.h.choose(PROVIDER, colleagues);
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 1, "{plan}");
    assert!(t.calls().is_empty(), "{:?}", t.calls());
}

/// A connection that is named in the call is not taken from a run's choice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apps_connection_is_not_taken_from_a_runs_choice() {
    let t = Hosting::new(
        hosting("github-app", 404, None),
        registration(Some("github-app")),
    )
    .await;
    let fields = [("value", "an-apps-value")];
    let app = t
        .vault
        .bind(
            &t.h.tenant,
            USER,
            "github-app",
            CredentialType::Secret,
            &fields,
            &[],
        )
        .await;
    t.h.choose("github-app", app);
    let plan = t.act("plan", json!({})).await;
    assert!(plan.get("error").is_some(), "{plan}");
    // Nor is a key that was stored under that name in another way.
    let named = json!({ "connection": app.0.to_string() });
    let plan = t.act("plan", named).await;
    assert!(plan.get("error").is_some(), "{plan}");
    assert!(t.calls().is_empty(), "{:?}", t.calls());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_missing_is_created_and_a_failure_creates_nothing() {
    for (status, calls) in [(404, 2), (401, 1), (403, 1), (429, 1), (500, 1), (302, 1)] {
        let t = Hosting::new(
            hosting(PROVIDER, status, None),
            registration(Some(PROVIDER)),
        )
        .await;
        let chosen = t.connect(USER, "chosen-value").await;
        t.h.choose(PROVIDER, chosen);
        let apply = t.act("apply", json!({})).await;
        assert_eq!(t.calls().len(), calls, "{status}: {apply}");
        if status == 404 {
            assert_eq!(t.calls()[1].operation_id, "sites/create");
            let plan = t.act("plan", json!({})).await;
            let said = plan["resources"][0]["diff"].as_str().unwrap();
            assert!(said.contains("or not visible to this connection"), "{said}");
        } else {
            let why = apply["resources"][0]["diff"].as_str().unwrap();
            assert!(why.contains(&status.to_string()), "{why}");
        }
    }
}

/// What is stored is checked again at the call, also a row put there by hand.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_is_checked_at_each_call_too() {
    // A platform registration that names no connection.
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(None)).await;
    let plan = t.act("plan", json!({})).await;
    assert!(plan.to_string().contains("connection"), "{plan}");
    assert!(t.calls().is_empty());

    // An API of another provider than the registration's.
    let t = Hosting::new(hosting("another", 404, None), registration(Some(PROVIDER))).await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.h.choose(PROVIDER, chosen);
    let plan = t.act("plan", json!({})).await;
    assert_eq!(plan["failed"], 1, "{plan}");
    assert!(t.calls().is_empty());
}

/// A yes to an apply covers all of its state, so its card names what it has no
/// plan for too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_names_each_resource_it_has_no_plan_for() {
    let mut registration = registration(Some(PROVIDER));
    registration["server"] = json!("alarms");
    registration["kinds"].as_array_mut().unwrap().push(json!({
        "kind": "alarm", "mode": "tools", "identity": ["name"],
        "read": "alarm.get", "create": "alarm.create", "update": "alarm.update",
    }));
    let state = STATE.to_string() + "    - { id: bell, kind: alarm, name: bell }\n";
    let t = Hosting::with_state(hosting(PROVIDER, 404, None), registration, &state).await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.h.choose(PROVIDER, chosen);
    let card = t.card().await;
    let plan = card["plan"].as_array().unwrap();
    assert_eq!(plan.len(), 2, "{plan:?}");
    assert_eq!(
        plan[1].as_str(),
        Some("bell: not planned: written through server alarms")
    );
}

/// The calls of a platform's API carry a connection of the person's, which the
/// card names and its yes is for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_yes_covers_the_connection_the_calls_of_an_api_carry() {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let chosen = t.connect(USER, "chosen-value").await;
    let other = t.connect(USER, "other-value").await;
    t.h.choose(PROVIDER, chosen);
    let card = t.card().await;
    let named = card["credential"].as_str().unwrap();
    assert!(!named.starts_with("none"), "{card}");
    let looked = t.calls().len();

    t.h.choose(PROVIDER, other);
    let refused = t.act("apply", card.clone()).await;
    assert_eq!(
        refused["error"],
        crate::application::tools::builtin_calendar::CHANGED_SINCE_APPROVED,
        "{refused}"
    );
    assert_eq!(t.calls().len(), looked);

    t.h.choose(PROVIDER, chosen);
    let applied = t.act("apply", card).await;
    assert_eq!(applied["changed"], 1, "{applied}");
}

/// A yes is to the calls its card was made for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approved_apply_makes_only_the_calls_it_was_approved_for() {
    let t = Hosting::new(hosting(PROVIDER, 404, None), registration(Some(PROVIDER))).await;
    let chosen = t.connect(USER, "chosen-value").await;
    t.h.choose(PROVIDER, chosen);
    let card = t.card().await;
    let state = t.states.get(&t.h.tenant, "sites").await.unwrap();
    assert_eq!(card["version"], state.version);
    let looked = t.calls().len();

    let mut other = card.clone();
    other["_approved_calls"] = json!("0".repeat(64));
    let mut unsaid = card.clone();
    unsaid.as_object_mut().unwrap().remove("_approved_calls");
    let mut unplanned = card.clone();
    unplanned
        .as_object_mut()
        .unwrap()
        .remove("_approved_objects");
    for refused in [other, unsaid, unplanned] {
        let answer = t.act("apply", refused).await;
        assert!(answer.get("error").is_some(), "{answer}");
    }
    assert_eq!(t.calls().len(), looked);
    let answer = t.act("apply", card).await;
    assert_eq!(answer["changed"], 1, "{answer}");
}
