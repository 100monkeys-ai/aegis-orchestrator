// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The provider state service resolves each state's provider through the
//! workspace's registrations (AEGIS ADR-157 D11, the Update of 2026-12-07).

use super::*;
use crate::domain::provider_api::{ApiCatalogue, ApiDescription, ApiOperation, ApiOwner};
use crate::domain::provider_registration::{
    InMemoryProviderRegistrationRepository, KindVia, ProviderCall, ProviderRegistrationSpec,
};
use crate::domain::provider_state::InMemoryProviderStateRepository;
use serde_json::json;

fn cloudflare() -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "cloudflare", "server": "cloudflare",
        "kinds": [{ "kind": "dns_record", "mode": "code", "tool": "execute", "generator": "cloudflare" }],
    }))
    .unwrap()
}

fn labels(name: &str) -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": name, "server": "github-ab12cd34",
        "kinds": [{ "kind": "label", "mode": "tools", "identity": ["owner", "repo", "name"],
                    "read": "get_label", "create": "create_label", "update": "update_label" }],
    }))
    .unwrap()
}

fn service() -> ProviderStateService {
    ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
            cloudflare(),
        ])),
    )
}

fn tenant(n: &str) -> TenantId {
    TenantId::new(format!("t-{n}")).unwrap()
}

const DNS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: zaru-dns }
spec:
  provider: cloudflare
  resources:
    - { id: api, kind: dns_record, zone: myzaru.com, type: CNAME, name: api.myzaru.com, content: lb.myzaru.com }
"#;

const LABELS: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: repo-labels }
spec:
  provider: gh-labels
  resources:
    - { id: bug, kind: label, owner: acme, repo: web, name: bug, color: d73a4a }
"#;

#[tokio::test]
async fn every_workspace_validates_against_the_platform_cloudflare_registration() {
    let svc = service();
    assert!(svc.validate(&tenant("a"), DNS).await.is_empty());
    assert!(svc.validate(&tenant("b"), DNS).await.is_empty());
    svc.register(&tenant("a"), DNS, "alice").await.unwrap();
}

#[tokio::test]
async fn a_workspace_registration_is_invisible_to_another_workspace() {
    let svc = service();
    let (a, b) = (tenant("a"), tenant("b"));
    let p = svc.validate(&a, LABELS).await;
    assert!(
        p.iter()
            .any(|x| x.contains("must name a provider registered")),
        "{p:?}"
    );

    svc.save_provider(&a, labels("gh-labels"), "alice")
        .await
        .unwrap();
    assert!(svc.validate(&a, LABELS).await.is_empty());
    let state = svc.register(&a, LABELS, "alice").await.unwrap();

    let p = svc.validate(&b, LABELS).await;
    assert!(
        p.iter()
            .any(|x| x.contains("must name a provider registered")),
        "{p:?}"
    );
    assert!(matches!(
        svc.register(&b, LABELS, "bob").await,
        Err(ProviderStateError::Invalid(_))
    ));
    assert!(matches!(
        svc.get_provider(&b, "gh-labels").await,
        Err(ProviderStateError::NotFound(_))
    ));

    // The run resolves the server and the tools through the registration.
    let (server, calls) = svc.calls(&a, &state, None, false).await.unwrap();
    assert_eq!(server, "github-ab12cd34");
    let ProviderCall::Converge(c) = &calls[0].1 else {
        panic!("expected a converge call")
    };
    assert_eq!(c.read, "get_label");
}

#[tokio::test]
async fn a_workspace_cannot_take_or_remove_a_platform_registration() {
    let svc = service();
    let a = tenant("a");
    assert!(matches!(
        svc.save_provider(&a, labels("cloudflare"), "alice").await,
        Err(ProviderStateError::Conflict(_))
    ));
    assert!(matches!(
        svc.remove_provider(&a, "cloudflare").await,
        Err(ProviderStateError::Forbidden(_))
    ));
    let invalid = ProviderRegistrationSpec {
        kinds: Vec::new(),
        ..labels("gh-labels")
    };
    assert!(matches!(
        svc.save_provider(&a, invalid, "alice").await,
        Err(ProviderStateError::Invalid(_))
    ));
}

const API: &str = "5b0f7a52-3c1d-4e6f-8a9b-0c1d2e3f4a5b";

/// The gateway's word: the workspace `a` stored the API, nobody else did.
struct OneApi;

#[async_trait::async_trait]
impl ApiCatalogue for OneApi {
    async fn describe(
        &self,
        tenant: &TenantId,
        api: uuid::Uuid,
        owner: ApiOwner,
    ) -> Result<ApiDescription, String> {
        if tenant.as_str() != "t-a" || owner != ApiOwner::Workspace {
            return Err(format!("No API '{api}' is stored here."));
        }
        let operation = |id: &str, method: &str| ApiOperation {
            id: id.into(),
            method: method.into(),
            path_parameters: vec!["site".into()],
        };
        Ok(ApiDescription {
            operations: vec![operation("get", "GET"), operation("put", "PUT")],
            provider: None,
        })
    }
}

fn sites(read: &str) -> ProviderRegistrationSpec {
    serde_json::from_value(json!({
        "name": "sites",
        "kinds": [{ "kind": "site", "mode": "tools", "api": API, "identity": ["site"],
                    "read": read, "create": "put" }],
    }))
    .unwrap()
}

fn refusal(answer: Result<ProviderRegistration, ProviderStateError>) -> String {
    match answer {
        Err(ProviderStateError::Invalid(problems)) => problems.join("; "),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_registration_names_only_an_api_its_workspace_stored() {
    let svc = service();
    let (a, b) = (tenant("a"), tenant("b"));
    // Nothing to ask: not stored unchecked.
    assert!(matches!(
        svc.save_provider(&a, sites("get"), "alice").await,
        Err(ProviderStateError::Unavailable(_))
    ));
    let catalogue: Arc<dyn ApiCatalogue> = Arc::new(OneApi);
    assert!(svc.set_api_catalogue(Arc::downgrade(&catalogue)));

    svc.save_provider(&a, sites("get"), "alice").await.unwrap();
    let p = refusal(svc.save_provider(&b, sites("get"), "bob").await);
    assert!(p.contains("No API"), "{p}");
    let p = refusal(svc.save_provider(&a, sites("list"), "alice").await);
    assert!(p.contains("no operation"), "{p}");
    let mut named = sites("get");
    named.connection = Some("github".into());
    let p = refusal(svc.save_provider(&a, named, "alice").await);
    assert!(p.contains("connection"), "{p}");
    // None of the refused ones took the place of the stored one.
    let stored = svc.get_provider(&a, "sites").await.unwrap();
    assert_eq!(stored.spec, sites("get"));
}

const SITES: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: sites }
spec:
  provider: sites
  resources:
    - { id: web, kind: site, site: web, plan: small }
"#;

/// A plan through a workspace's own registration keeps the rule for its
/// tools, and a changed operation asks for the approval again.
#[tokio::test]
async fn an_api_of_a_workspace_is_read_only_after_an_approved_apply() {
    let svc = service();
    let a = tenant("a");
    let catalogue: Arc<dyn ApiCatalogue> = Arc::new(OneApi);
    assert!(svc.set_api_catalogue(Arc::downgrade(&catalogue)));
    svc.save_provider(&a, sites("get"), "alice").await.unwrap();
    let state = svc.register(&a, SITES, "alice").await.unwrap();
    let waits =
        |calls: &[(String, ProviderCall)]| matches!(calls[0].1, ProviderCall::NotChecked(_));

    // Neither the plain way nor the way of an own server skips it.
    let (_, plan) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert!(waits(&plan), "{plan:?}");
    let (_, plan) = svc
        .calls_on_own_server(&a, &state, Some("alice"), true)
        .await
        .unwrap();
    assert!(waits(&plan), "{plan:?}");

    let (server, apply) = svc.calls(&a, &state, Some("alice"), false).await.unwrap();
    svc.record_apply(&a, "alice", "sites", state.version, &server, &apply)
        .await
        .unwrap();
    let (_, plan) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert!(!waits(&plan), "{plan:?}");

    let mut changed = sites("get");
    changed.description = Some("the same calls".into());
    svc.save_provider(&a, changed.clone(), "alice")
        .await
        .unwrap();
    let (_, plan) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert!(!waits(&plan), "a description is no rule: {plan:?}");
    let KindVia::Tools { update, .. } = &mut changed.kinds[0].via else {
        panic!("a tools kind")
    };
    *update = Some("put".into());
    svc.save_provider(&a, changed, "alice").await.unwrap();
    let (_, plan) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert!(!waits(&plan), "the state keeps its version: {plan:?}");
    let state = svc.register(&a, SITES, "alice").await.unwrap();
    let (_, plan) = svc.calls(&a, &state, Some("alice"), true).await.unwrap();
    assert!(waits(&plan), "{plan:?}");
}

#[tokio::test]
async fn a_registration_in_use_cannot_be_removed() {
    let svc = service();
    let a = tenant("a");
    svc.save_provider(&a, labels("gh-labels"), "alice")
        .await
        .unwrap();
    svc.register(&a, LABELS, "alice").await.unwrap();
    match svc.remove_provider(&a, "gh-labels").await {
        Err(ProviderStateError::Conflict(s)) => assert!(s.contains("repo-labels"), "{s}"),
        other => panic!("expected a conflict, got {other:?}"),
    }
    svc.archive(&a, "repo-labels").await.unwrap();
    svc.remove_provider(&a, "gh-labels").await.unwrap();
    assert!(matches!(
        svc.remove_provider(&a, "gh-labels").await,
        Err(ProviderStateError::NotFound(_))
    ));
}

/// A changed mapping changes nothing that a stored state does: it takes effect
/// for a state once that is stored again (ADR-157 M11).
#[tokio::test]
async fn a_state_keeps_the_registration_it_was_stored_with() {
    let svc = service();
    let a = tenant("a");
    svc.save_provider(&a, labels("gh-labels"), "alice")
        .await
        .unwrap();
    let state = svc.register(&a, LABELS, "alice").await.unwrap();
    let before = svc.calls(&a, &state, None, false).await.unwrap();

    let mut moved = labels("gh-labels");
    moved.server = "github-ef56ab78".into();
    svc.save_provider(&a, moved, "bob").await.unwrap();
    assert_eq!(svc.calls(&a, &state, None, false).await.unwrap(), before);
    let again = svc.register(&a, LABELS, "alice").await.unwrap();
    let (server, _) = svc.calls(&a, &again, None, false).await.unwrap();
    assert_eq!(server, "github-ef56ab78");

    // One whose kind is gone goes on as it was, and is not stored again.
    let mut renamed = labels("gh-labels");
    renamed.kinds[0].kind = "tag".into();
    svc.save_provider(&a, renamed, "bob").await.unwrap();
    assert_eq!(svc.calls(&a, &state, None, false).await.unwrap(), before);
    assert!(matches!(
        svc.register(&a, LABELS, "alice").await,
        Err(ProviderStateError::Invalid(_))
    ));
}

const POLICY: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: pool-health }
spec:
  provider: cloudflare
  account_id: 7a1b2c3d4e5f60718293a4b5c6d7e8f9
  resources:
    - { id: vm, kind: lb_pool, name: pool-a, origins: [ { name: a, address: 192.0.2.1 } ] }
    - id: mail
      kind: notification_policy
      name: pool a
      alert_type: load_balancing_health_alert
      filters: { pools: [vm], new_health: [Unhealthy], event_source: [pool] }
      mechanisms: { email: [ { id: "((platform.alert_receiver))" } ] }
"#;

fn policies(name: &str) -> ProviderRegistrationSpec {
    let kinds = ["lb_pool", "notification_policy"].map(|kind| {
        json!({ "kind": kind, "mode": "code", "tool": "execute", "generator": "cloudflare" })
    });
    serde_json::from_value(json!({ "name": name, "server": name, "kinds": kinds })).unwrap()
}

fn policy_service() -> ProviderStateService {
    ProviderStateService::new(
        Arc::new(InMemoryProviderStateRepository::default()),
        Arc::new(InMemoryProviderRegistrationRepository::with_platform(vec![
            policies("cloudflare"),
        ])),
    )
}

/// The alert receiver is filled in for the workspace it was set for, in a
/// plan and an apply; any other workspace is answered as if it were not set.
#[tokio::test]
async fn the_alert_receiver_is_filled_in_for_its_own_workspace() {
    let (a, b) = (tenant("a"), tenant("b"));
    let unset = policy_service();
    let set = policy_service().with_platform_values(
        PlatformValues::default().with_alert_receiver(a.clone(), "ops@example.com".into()),
    );
    for check in [true, false] {
        let mut answers = Vec::new();
        for (svc, workspace) in [(&unset, &a), (&unset, &b), (&set, &b)] {
            let state = svc.register(workspace, POLICY, "alice").await.unwrap();
            match svc.calls(workspace, &state, None, check).await {
                Err(ProviderStateError::Unavailable(reason)) => answers.push(reason),
                other => panic!("check {check}: {other:?}"),
            }
        }
        assert_eq!(answers[0], answers[1]);
        assert_eq!(answers[0], answers[2]);

        let state = set.register(&a, POLICY, "alice").await.unwrap();
        let (_, calls) = set.calls(&a, &state, None, check).await.unwrap();
        let code = |i: usize| match &calls[i].1 {
            ProviderCall::Execute { args, .. } => args["code"].as_str().unwrap().to_string(),
            other => panic!("{other:?}"),
        };
        assert!(
            code(1).contains(r#"{"id":"ops@example.com"}"#),
            "{}",
            code(1)
        );
        assert!(!code(0).contains("ops@example.com"));
        assert!(!state.manifest_yaml.contains("ops@example.com"));
        assert_eq!(
            set.hide(&a, "no such address: ops@example.com".into()),
            "no such address: ((platform.alert_receiver))"
        );
    }
}

/// Only a provider of the platform is given it, never one a workspace has
/// registered, whichever workspace asks.
#[tokio::test]
async fn a_workspaces_own_provider_is_not_given_the_alert_receiver() {
    let a = tenant("a");
    let svc = policy_service().with_platform_values(
        PlatformValues::default().with_alert_receiver(a.clone(), "ops@example.com".into()),
    );
    let own = POLICY.replace("provider: cloudflare", "provider: mine");
    for workspace in [&a, &tenant("b")] {
        svc.save_provider(workspace, policies("mine"), "alice")
            .await
            .unwrap();
        let p = svc.validate(workspace, &own).await;
        assert_eq!(
            p,
            ["((platform.alert_receiver)) is given only to a provider of the platform"]
        );
    }
}

/// A state names the platform root as `((platform.trust_bundle))` and the
/// run declares it in place (AEGIS ADR-171); an orchestrator with no
/// platform CA refuses the run, and a name that is no platform value is
/// refused at registration.
#[tokio::test]
async fn a_state_naming_the_trust_bundle_is_run_with_the_platform_root() {
    const ROOT: &str = "-----BEGIN CERTIFICATE-----\nplatform-root\n-----END CERTIFICATE-----\n";
    const BUNDLE: &str = r#"
apiVersion: 100monkeys.ai/v1
kind: ProviderState
metadata: { name: platform-trust }
spec:
  provider: kube
  resources:
    - { id: bundle, kind: label, owner: aegis, repo: platform, name: ca.pem, color: "((platform.trust_bundle))" }
"#;
    let a = tenant("a");
    let svc = service();
    svc.save_provider(&a, labels("kube"), "alice")
        .await
        .unwrap();
    let state = svc.register(&a, BUNDLE, "alice").await.unwrap();
    match svc.calls(&a, &state, None, true).await {
        Err(ProviderStateError::Unavailable(reason)) => assert!(
            reason.contains("((platform.trust_bundle))") && reason.contains("spec.platform"),
            "{reason}"
        ),
        other => panic!("no platform CA, no trust bundle: {other:?}"),
    }

    let svc = svc.with_platform_values(PlatformValues::with_trust_bundle(ROOT.into()));
    let (_, calls) = svc.calls(&a, &state, None, false).await.unwrap();
    let ProviderCall::Converge(c) = &calls[0].1 else {
        panic!("expected a converge call")
    };
    assert_eq!(c.declared["color"], ROOT);
    assert_eq!(
        state.manifest.spec.resources[0]["color"], "((platform.trust_bundle))",
        "the stored state keeps the placeholder"
    );

    let p = svc
        .validate(
            &a,
            &BUNDLE.replace("platform.trust_bundle", "platform.ca_key"),
        )
        .await;
    assert!(
        p.iter()
            .any(|x| x.contains("a ((platform.NAME)) that is no platform value")),
        "{p:?}"
    );
}

// ─── The confirmed reads of an own server's registration ─────────────────────

mod confirmed_reads {
    use super::*;
    use crate::domain::provider_read_confirmation::{
        InMemoryReadConfirmationRepository, OwnServer, ReadGrant, READS_CONFIRMED_ACTION,
        READS_ENDED_ACTION,
    };
    use uuid::Uuid;

    const CARD: Uuid = Uuid::from_u128(7);

    fn own() -> OwnServer {
        OwnServer {
            binding_id: Uuid::from_u128(2),
            label: "Work".into(),
            address: "https://mcp.example.com/".into(),
            template: None,
            secret_replaced_at: None,
        }
    }

    fn confirming() -> (
        ProviderStateService,
        Arc<InMemoryReadConfirmationRepository>,
    ) {
        let store = Arc::new(InMemoryReadConfirmationRepository::default());
        (service().with_read_confirmations(store.clone()), store)
    }

    async fn granted(svc: &ProviderStateService, t: &TenantId) -> ReadGrant {
        let registration = svc.get_provider(t, "gh-labels").await.unwrap();
        ReadGrant::of(&registration, own()).unwrap()
    }

    async fn stands(svc: &ProviderStateService, t: &TenantId, sub: &str) -> bool {
        let grant = granted(svc, t).await;
        svc.reads_confirmed(t, sub, &grant).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn a_yes_is_one_persons_and_nobody_elses() {
        let (svc, _) = confirming();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        assert!(!stands(&svc, &a, "alice").await, "nothing is confirmed yet");

        let grant = granted(&svc, &a).await;
        svc.confirm_reads(&a, "alice", &grant, CARD).await.unwrap();
        assert!(stands(&svc, &a, "alice").await);
        assert!(!stands(&svc, &a, "bob").await);
        let elsewhere = svc.reads_confirmed(&tenant("b"), "alice", &grant).await;
        assert!(elsewhere.unwrap().is_none());
    }

    #[tokio::test]
    async fn what_the_server_is_sent_is_compared_as_it_is_stored_now() {
        let (svc, _) = confirming();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        let mut grant = granted(&svc, &a).await;
        svc.confirm_reads(&a, "alice", &grant, CARD).await.unwrap();
        grant.own.address = "https://other.example.com/".into();
        let moved = svc.reads_confirmed(&a, "alice", &grant).await.unwrap();
        assert!(moved.is_none(), "the address is not the one confirmed");
    }

    /// A changed mapping ends the yes, and putting the old one back does not
    /// bring it back.
    #[tokio::test]
    async fn a_changed_registration_ends_the_yes_for_good() {
        let (svc, store) = confirming();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        let grant = granted(&svc, &a).await;
        svc.confirm_reads(&a, "alice", &grant, CARD).await.unwrap();

        let mut described = labels("gh-labels");
        described.description = Some("Labels".into());
        svc.save_provider(&a, described, "bob").await.unwrap();
        assert!(stands(&svc, &a, "alice").await, "nothing it covers changed");

        let mut changed = labels("gh-labels");
        changed.server = "other-ab12cd34".into();
        svc.save_provider(&a, changed, "bob").await.unwrap();
        assert!(!stands(&svc, &a, "alice").await);
        svc.save_provider(&a, labels("gh-labels"), "bob")
            .await
            .unwrap();
        assert!(!stands(&svc, &a, "alice").await);

        let log = store.log();
        assert_eq!(log[0].0, READS_CONFIRMED_ACTION);
        assert_eq!((log[1].0, log[1].1.as_str()), (READS_ENDED_ACTION, "bob"));
    }

    #[tokio::test]
    async fn a_registration_made_again_starts_without_a_yes() {
        let (svc, _) = confirming();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        let grant = granted(&svc, &a).await;
        svc.confirm_reads(&a, "alice", &grant, CARD).await.unwrap();
        svc.remove_provider(&a, "gh-labels").await.unwrap();
        assert!(svc
            .list_read_confirmations(&a, "alice")
            .await
            .unwrap()
            .is_empty());
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        assert!(!stands(&svc, &a, "alice").await);
    }

    #[tokio::test]
    async fn a_person_takes_back_only_their_own_yes() {
        let (svc, _) = confirming();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        let grant = granted(&svc, &a).await;
        svc.confirm_reads(&a, "alice", &grant, CARD).await.unwrap();
        let id = svc.list_read_confirmations(&a, "alice").await.unwrap()[0].id;
        assert!(matches!(
            svc.withdraw_reads(&a, "bob", id).await,
            Err(ProviderStateError::NotFound(_))
        ));
        assert!(stands(&svc, &a, "alice").await);
        svc.withdraw_reads(&a, "alice", id).await.unwrap();
        assert!(!stands(&svc, &a, "alice").await);
    }

    /// Without a store there is no yes to find and none to give.
    #[tokio::test]
    async fn a_node_without_the_store_confirms_nothing() {
        let svc = service();
        let a = tenant("a");
        svc.save_provider(&a, labels("gh-labels"), "alice")
            .await
            .unwrap();
        let grant = granted(&svc, &a).await;
        assert!(matches!(
            svc.confirm_reads(&a, "alice", &grant, CARD).await,
            Err(ProviderStateError::Unavailable(_))
        ));
        assert!(!stands(&svc, &a, "alice").await);
    }
}

/// A plan calls the `read` tool of a kind and nothing else of it, so a tool
/// that also writes is not one (aegis-architecture ITEM-522).
#[tokio::test]
async fn a_read_tool_that_also_writes_is_refused() {
    let svc = service();
    for write in ["create", "update", "delete"] {
        let mut registration = serde_json::to_value(labels("gh-labels")).unwrap();
        registration["kinds"][0][write] = json!("get_label");
        let spec = serde_json::from_value(registration).unwrap();
        match svc.save_provider(&tenant("a"), spec, "alice").await {
            Err(ProviderStateError::Invalid(p)) => {
                assert_eq!(p.len(), 1, "{write}: {p:?}");
                let said = "kinds[0]: the read tool also creates";
                assert!(p[0].starts_with(said), "{write}: {p:?}");
                // The place is told, never what stands there.
                assert!(!p[0].contains("get_label"), "{write}: {p:?}");
            }
            other => panic!("{write} was stored: {other:?}"),
        }
    }
}
