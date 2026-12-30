// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every enrollment token the relay gives out is recorded with who asked, in
//! which workspace and by which door, and one that cannot be recorded is not
//! given out.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use aegis_orchestrator_core::domain::edge_enrollment::{EnrollmentIssueLog, BEARER_DOOR};
use aegis_orchestrator_core::domain::iam::AegisRole;
use aegis_orchestrator_core::domain::node_config::NodeConfigManifest;
use aegis_orchestrator_core::domain::secrets::{
    DomainDynamicSecret, SecretStore, SecretsError, SensitiveString,
};
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::node_cluster_service_server::NodeClusterService;
use aegis_orchestrator_core::infrastructure::aegis_cluster_proto::{
    IssueEnrollmentTokenRequest, IssueEnrollmentTokenResponse,
};
use aegis_orchestrator_core::infrastructure::edge::PgEnrollmentIssueLog;
use aegis_orchestrator_core::infrastructure::event_bus::EventBus;
use aegis_orchestrator_core::infrastructure::secrets_manager::SecretsManager;
use base64::Engine as _;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

use super::{build_relay_cluster, RelayCluster};
use crate::daemon::handlers::test_support::{identity_provider, operator};
use crate::daemon::migrations::MIGRATOR;

/// A Transit that signs in OpenBao's form.
struct Transit;

#[async_trait::async_trait]
impl SecretStore for Transit {
    async fn read(
        &self,
        _: &str,
        _: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        unimplemented!()
    }
    async fn write(
        &self,
        _: &str,
        _: &str,
        _: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        unimplemented!()
    }
    async fn generate_dynamic(
        &self,
        _: &str,
        _: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        unimplemented!()
    }
    async fn renew_lease(&self, _: &str, _: Duration) -> Result<Duration, SecretsError> {
        unimplemented!()
    }
    async fn revoke_lease(&self, _: &str) -> Result<(), SecretsError> {
        unimplemented!()
    }
    async fn transit_sign(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        Ok("vault:v1:c2lnbmF0dXJl".to_string())
    }
    async fn transit_verify(&self, _: &str, _: &[u8], _: &str) -> Result<bool, SecretsError> {
        unimplemented!()
    }
    async fn transit_encrypt(&self, _: &str, _: &[u8]) -> Result<String, SecretsError> {
        unimplemented!()
    }
    async fn transit_decrypt(&self, _: &str, _: &str) -> Result<Vec<u8>, SecretsError> {
        unimplemented!()
    }
}

/// An operator asks the relay over `pool` for a token for the machine `web-1`.
async fn ask(pool: &PgPool) -> Result<IssueEnrollmentTokenResponse, tonic::Status> {
    let RelayCluster { handler, .. } = build_relay_cluster(
        &NodeConfigManifest::default(),
        pool,
        &SecretsManager::from_store(Arc::new(Transit), Arc::new(EventBus::new(16))),
        &Some(identity_provider(&[(
            "operator",
            operator(AegisRole::Admin),
            "openid node:register",
        )])),
        "127.0.0.1:0",
    );
    let mut request = tonic::Request::new(IssueEnrollmentTokenRequest {
        issued_to: "web-1".to_string(),
    });
    request.metadata_mut().insert(
        "authorization",
        "Bearer operator".parse().expect("a header value"),
    );
    handler
        .issue_enrollment_token(request)
        .await
        .map(tonic::Response::into_inner)
}

#[tokio::test]
async fn a_token_that_cannot_be_recorded_is_not_given_out() {
    let nowhere = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy("postgres://aegis@aegis-enrollment-test.invalid:5432/aegis")
        .expect("a well-formed URL builds a lazy pool");
    let refused = ask(&nowhere).await.expect_err("no record, no token");
    assert_eq!(refused.code(), tonic::Code::Unavailable, "{refused}");
    assert!(refused.message().contains("recorded"), "{refused}");
}

/// Against a real PostgreSQL. CI sets `AEGIS_TEST_POSTGRES_URL`; elsewhere
/// the test says it was skipped and passes.
#[tokio::test]
async fn an_issued_token_is_recorded_with_who_asked_and_by_which_door() {
    let url = match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => url,
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI this test must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            return;
        }
    };
    let server = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect to the test PostgreSQL");
    let name = format!("aegis_enrollment_issue_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&server)
        .await
        .expect("create the test database");
    let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .expect("connect to the test database");
    MIGRATOR.run(&pool).await.expect("apply every migration");

    let issued = ask(&pool).await.expect("a recorded token is given out");
    let claims = issued.token.split('.').nth(1).expect("a JWT");
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .expect("base64 claims");
    let claims: serde_json::Value = serde_json::from_slice(&claims).expect("JSON claims");
    assert_eq!(claims["sub"], "web-1", "the name typed for the machine");
    assert_eq!(
        claims["issued_by"],
        serde_json::json!({ "caller": operator(AegisRole::Admin).sub, "door": BEARER_DOOR }),
        "the caller the relay verified"
    );

    let log = PgEnrollmentIssueLog::new(pool.clone());
    let issues = log.list(&TenantId::system(), 10).await.expect("the list");
    assert_eq!(issues.len(), 1, "{issues:?}");
    assert_eq!(issues[0].issued_by, operator(AegisRole::Admin).sub);
    assert_eq!(issues[0].door, BEARER_DOOR);
    assert_eq!(issues[0].machine_name, "web-1");
    let elsewhere = TenantId::for_consumer_user("someone-else").expect("a tenant");
    assert!(
        log.list(&elsewhere, 10).await.expect("the list").is_empty(),
        "another workspace reads none of it"
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&server)
        .await
        .expect("drop the test database");
}
