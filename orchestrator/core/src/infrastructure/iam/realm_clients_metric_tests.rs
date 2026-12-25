// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A realm that people sign in to and whose settings name none of its own
//! clients is a metric, not only a log line: `spec.iam.realms` is each
//! process's own, and one without the list takes any client's token.

use std::sync::Arc;

use metrics_exporter_prometheus::PrometheusBuilder;

use super::keycloak_iam_service::{StandardIamService, REALM_TAKES_ANY_CLIENT_METRIC};
use crate::domain::node_config::{IamClaimsConfig, IamConfig, IamRealmConfig};
use crate::infrastructure::event_bus::EventBus;

fn realm(slug: &str, kind: &str, first_party_clients: &[&str]) -> IamRealmConfig {
    let issuer = format!("https://auth.example.com/realms/{slug}");
    IamRealmConfig {
        slug: slug.to_string(),
        jwks_uri: format!("{issuer}/protocol/openid-connect/certs").into(),
        issuer_url: issuer.into(),
        audience: "account".to_string(),
        kind: kind.to_string(),
        first_party_clients: first_party_clients.iter().map(|c| c.to_string()).collect(),
    }
}

/// What a node started with `realms` reports.
fn scrape(realms: Vec<IamRealmConfig>) -> String {
    let recorder = PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        StandardIamService::new(
            &IamConfig {
                realms,
                jwks_cache_ttl_seconds: 300,
                claims: IamClaimsConfig::default(),
                keycloak_admin: None,
                operator_escalation: Default::default(),
            },
            Arc::new(EventBus::new(16)),
        )
        .expect("the settings build")
    });
    handle.render()
}

fn reports(scrape: &str, realm: &str, value: u8) -> bool {
    scrape.contains(&format!(
        "{REALM_TAKES_ANY_CLIENT_METRIC}{{realm=\"{realm}\"}} {value}"
    ))
}

#[test]
fn a_realm_for_people_that_names_no_client_reports_1() {
    let scrape = scrape(vec![
        realm("zaru-consumer", "consumer", &[]),
        realm("tenant-acme", "tenant", &[]),
    ]);
    assert!(reports(&scrape, "zaru-consumer", 1), "{scrape}");
    assert!(reports(&scrape, "tenant-acme", 1), "{scrape}");
}

#[test]
fn a_realm_that_names_its_clients_reports_0() {
    let scrape = scrape(vec![realm("zaru-consumer", "consumer", &["zaru-client"])]);
    assert!(reports(&scrape, "zaru-consumer", 0), "{scrape}");
}

/// The operators' realm takes no registrations, and a realm family's tokens
/// stand as connections only: neither has a list to forget.
#[test]
fn a_realm_with_no_list_to_forget_reports_nothing() {
    let mut family = realm("tenant-*", "tenant", &[]);
    family.issuer_url = "https://auth.example.com/realms/tenant-*".into();
    let scrape = scrape(vec![realm("aegis-system", "system", &[]), family]);
    assert!(!scrape.contains(REALM_TAKES_ANY_CLIENT_METRIC), "{scrape}");
}
