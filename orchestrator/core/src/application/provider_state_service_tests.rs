// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The provider state service resolves each state's provider through the
//! workspace's registrations (AEGIS ADR-157 D11, the Update of 2026-12-07).

use super::*;
use crate::domain::provider_registration::{
    InMemoryProviderRegistrationRepository, ProviderCall, ProviderRegistrationSpec,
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
        p.iter().any(|x| x.contains("not a provider registered")),
        "{p:?}"
    );

    svc.save_provider(&a, labels("gh-labels"), "alice")
        .await
        .unwrap();
    assert!(svc.validate(&a, LABELS).await.is_empty());
    let state = svc.register(&a, LABELS, "alice").await.unwrap();

    let p = svc.validate(&b, LABELS).await;
    assert!(
        p.iter().any(|x| x.contains("not a provider registered")),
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
    let (server, calls) = svc.calls(&a, &state, true).await.unwrap();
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

/// A state registered while its registration had a kind is refused at the
/// run once the registration no longer has it.
#[tokio::test]
async fn a_run_revalidates_against_the_registration_as_it_stands() {
    let svc = service();
    let a = tenant("a");
    svc.save_provider(&a, labels("gh-labels"), "alice")
        .await
        .unwrap();
    let state = svc.register(&a, LABELS, "alice").await.unwrap();
    let mut changed = labels("gh-labels");
    changed.kinds[0].kind = "tag".into();
    svc.save_provider(&a, changed, "alice").await.unwrap();
    assert!(matches!(
        svc.calls(&a, &state, true).await,
        Err(ProviderStateError::Invalid(_))
    ));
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
    match svc.calls(&a, &state, true).await {
        Err(ProviderStateError::Unavailable(reason)) => assert!(
            reason.contains("((platform.trust_bundle))") && reason.contains("spec.platform"),
            "{reason}"
        ),
        other => panic!("no platform CA, no trust bundle: {other:?}"),
    }

    let svc = svc.with_platform_values(PlatformValues::with_trust_bundle(ROOT.into()));
    let (_, calls) = svc.calls(&a, &state, true).await.unwrap();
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
            .any(|x| x.contains("((platform.ca_key)) names no platform value")),
        "{p:?}"
    );
}
