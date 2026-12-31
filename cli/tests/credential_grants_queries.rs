// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The statements the credential store runs to list a person's bindings,
//! counted against a real PostgreSQL (AEGIS ADR-152: a member's core is a
//! WAN round trip from its database, so every statement is about 33 ms).
//!
//! A link between the store's pool and the test PostgreSQL counts the
//! statements the pool runs: each one sends exactly one Bind (`B`) or
//! simple Query (`Q`) message; a ping sends neither.
//!
//! CI starts a PostgreSQL and sets `AEGIS_TEST_POSTGRES_URL` to a database a
//! superuser can connect to. Each test creates its own database there and
//! drops it at the end. In CI (`CI` set) a missing URL fails the test;
//! elsewhere the tests say they were skipped and pass.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use chrono::Utc;
use sqlx::migrate::Migrator;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use aegis_orchestrator_core::domain::credential::{
    CredentialBindingId, CredentialBindingRepository, CredentialMetadata, CredentialProvider,
    CredentialScope, CredentialStatus, CredentialType, GrantTarget, UserCredentialBinding,
};
use aegis_orchestrator_core::domain::secrets::SecretPath;
use aegis_orchestrator_core::domain::tenant::TenantId;
use aegis_orchestrator_core::infrastructure::repositories::postgres_credential::PostgresCredentialBindingRepository;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

const OWNER: &str = "owner-sub";

fn postgres_url() -> Option<String> {
    match std::env::var("AEGIS_TEST_POSTGRES_URL") {
        Ok(url) if !url.is_empty() => Some(url),
        _ if std::env::var_os("CI").is_some() => {
            panic!("AEGIS_TEST_POSTGRES_URL is not set; in CI these tests must reach PostgreSQL")
        }
        _ => {
            eprintln!("skipped: AEGIS_TEST_POSTGRES_URL is not set");
            None
        }
    }
}

struct TestDb {
    server: PgPool,
    name: String,
    options: PgConnectOptions,
    pool: PgPool,
}

impl TestDb {
    async fn create() -> Option<Self> {
        let url = postgres_url()?;
        let server = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("connect to the test PostgreSQL");
        let name = format!("aegis_grants_{}", uuid::Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&server)
            .await
            .expect("create the test database");
        let options: PgConnectOptions = url.parse::<PgConnectOptions>().unwrap().database(&name);
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.clone())
            .await
            .expect("connect to the test database");
        MIGRATOR.run(&pool).await.expect("apply the migrations");
        Some(Self {
            server,
            name,
            options,
            pool,
        })
    }

    async fn remove(self) {
        self.pool.close().await;
        sqlx::query(&format!("DROP DATABASE {} WITH (FORCE)", self.name))
            .execute(&self.server)
            .await
            .expect("drop the test database");
    }
}

/// A TCP link to the test PostgreSQL that counts the statements sent
/// through it.
struct CountingLink {
    addr: SocketAddr,
    statements: Arc<AtomicUsize>,
    accept: tokio::task::JoinHandle<()>,
}

impl CountingLink {
    async fn to(options: &PgConnectOptions) -> Self {
        let target = format!("{}:{}", options.get_host(), options.get_port());
        let upstream = tokio::net::lookup_host(target)
            .await
            .expect("the test database's host resolves")
            .next()
            .expect("the test database has an address");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let statements = Arc::new(AtomicUsize::new(0));
        let counted = statements.clone();
        let accept = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = TcpStream::connect(upstream).await else {
                    continue;
                };
                let (mut client_read, mut client_write) = client.into_split();
                let (mut server_read, mut server_write) = server.into_split();
                let counted = counted.clone();
                tokio::spawn(async move {
                    let mut parser = MessageCounter::default();
                    let mut buffer = vec![0u8; 64 * 1024];
                    while let Ok(n) = client_read.read(&mut buffer).await {
                        if n == 0 {
                            break;
                        }
                        counted.fetch_add(parser.feed(&buffer[..n]), Ordering::SeqCst);
                        if server_write.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
                });
            }
        });
        Self {
            addr,
            statements,
            accept,
        }
    }

    fn options(&self, options: &PgConnectOptions) -> PgConnectOptions {
        options
            .clone()
            .host(&self.addr.ip().to_string())
            .port(self.addr.port())
    }

    fn take(&self) -> usize {
        self.statements.swap(0, Ordering::SeqCst)
    }
}

impl Drop for CountingLink {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// The client's side of the wire protocol: the untyped startup message
/// (after any SSL or GSS request), then typed messages (`type`, `i32` length including itself, body).
#[derive(Default)]
struct MessageCounter {
    started: bool,
    pending: Vec<u8>,
}

impl MessageCounter {
    /// The statements (`B` or `Q` messages) completed by `bytes`.
    fn feed(&mut self, bytes: &[u8]) -> usize {
        self.pending.extend_from_slice(bytes);
        let mut statements = 0;
        loop {
            let header = if self.started { 5 } else { 8 };
            if self.pending.len() < header {
                return statements;
            }
            let at = if self.started { 1 } else { 0 };
            let length = i32::from_be_bytes(self.pending[at..at + 4].try_into().unwrap()) as usize;
            let whole = at + length;
            if self.pending.len() < whole {
                return statements;
            }
            if self.started {
                if matches!(self.pending[0], b'B' | b'Q') {
                    statements += 1;
                }
            } else {
                // An SSLRequest or GSSENCRequest comes before the startup
                // message and is untyped too.
                let code = i32::from_be_bytes(self.pending[4..8].try_into().unwrap());
                self.started = !matches!(code, 80877103 | 80877104);
            }
            self.pending.drain(..whole);
        }
    }
}

fn binding(tenant: &TenantId, label: &str) -> UserCredentialBinding {
    UserCredentialBinding {
        id: CredentialBindingId::new(),
        owner_user_id: OWNER.to_string(),
        tenant_id: tenant.clone(),
        credential_type: CredentialType::Secret,
        provider: CredentialProvider::new("github"),
        secret_path: SecretPath::new("aegis-system", "kv", format!("test/{label}")),
        scope: CredentialScope::Personal,
        status: CredentialStatus::Active,
        metadata: CredentialMetadata {
            label: label.to_string(),
            tags: None,
            service_url: None,
            external_account_id: None,
            oauth_scopes: None,
            mailbox: None,
            reach: None,
            calendar: None,
            credential_template: None,
            secret_replaced_at: None,
            app: None,
        },
        grants: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    }
}

/// Five bindings, each with its own grants (none, one or two), saved.
async fn five_bindings(
    repository: &PostgresCredentialBindingRepository,
    tenant: &TenantId,
) -> Vec<UserCredentialBinding> {
    let mut saved = Vec::new();
    for i in 0..5 {
        let mut b = binding(tenant, &format!("key-{i}"));
        b.created_at = Utc::now() + chrono::Duration::milliseconds(i);
        for _ in 0..(i % 3) {
            b.add_grant(GrantTarget::AllAgents, OWNER.to_string());
        }
        repository.save(&b).await.expect("save a binding");
        saved.push(b);
    }
    saved
}

fn grants_of(bindings: &[UserCredentialBinding]) -> Vec<(CredentialBindingId, usize)> {
    bindings.iter().map(|b| (b.id, b.grants.len())).collect()
}

/// A person's bindings are listed with their grants in two statements,
/// however many bindings there are: one for the bindings, one for every
/// grant of them; each binding still carries its own grants.
#[tokio::test]
async fn a_persons_bindings_are_listed_with_their_grants_in_two_statements() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = TenantId::for_consumer_user(OWNER).unwrap();
    let saved = five_bindings(
        &PostgresCredentialBindingRepository::new(db.pool.clone()),
        &tenant,
    )
    .await;

    let link = CountingLink::to(&db.options).await;
    let counted = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(link.options(&db.options))
        .await
        .expect("connect through the counting link");
    let repository = PostgresCredentialBindingRepository::new(counted.clone());
    link.take();

    let by_owner = repository
        .find_by_owner(&tenant, OWNER)
        .await
        .expect("list the owner's bindings");
    let owner_statements = link.take();
    let by_tenant = repository
        .find_by_tenant(&tenant)
        .await
        .expect("list the tenant's bindings");
    let tenant_statements = link.take();

    counted.close().await;
    db.remove().await;
    assert_eq!(grants_of(&by_owner), grants_of(&saved), "find_by_owner");
    assert_eq!(grants_of(&by_tenant), grants_of(&saved), "find_by_tenant");
    assert_eq!(
        (owner_statements, tenant_statements),
        (2, 2),
        "statements to list 5 bindings by owner and by tenant"
    );
}

/// A team's shared bindings are found in every tenant that holds one, and
/// no personal or other team's binding with them (aa ITEM-103).
#[tokio::test]
async fn a_teams_shared_bindings_are_found_across_tenants() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let repository = PostgresCredentialBindingRepository::new(db.pool.clone());
    let team_id = uuid::Uuid::new_v4();
    let mut shared = Vec::new();
    for (sub, scope) in [
        (OWNER, CredentialScope::Team { team_id }),
        ("another-sub", CredentialScope::Team { team_id }),
        (OWNER, CredentialScope::Personal),
        (
            OWNER,
            CredentialScope::Team {
                team_id: uuid::Uuid::new_v4(),
            },
        ),
    ] {
        let mut b = binding(&TenantId::for_consumer_user(sub).unwrap(), "shared");
        b.owner_user_id = sub.to_string();
        b.scope = scope.clone();
        repository.save(&b).await.expect("save a binding");
        if scope == (CredentialScope::Team { team_id }) {
            shared.push(b.id);
        }
    }
    let found = repository.find_by_team_scope(team_id).await.unwrap();
    db.remove().await;
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|b| shared.contains(&b.id)));
}

/// A person with no bindings is answered in one statement.
#[tokio::test]
async fn no_bindings_take_one_statement() {
    let Some(db) = TestDb::create().await else {
        return;
    };
    let tenant = TenantId::for_consumer_user(OWNER).unwrap();
    let link = CountingLink::to(&db.options).await;
    let counted = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(link.options(&db.options))
        .await
        .expect("connect through the counting link");
    let repository = PostgresCredentialBindingRepository::new(counted.clone());
    link.take();

    let found = repository.find_by_owner(&tenant, OWNER).await.unwrap();
    let statements = link.take();

    counted.close().await;
    db.remove().await;
    assert!(found.is_empty());
    assert_eq!(statements, 1, "statements to list no bindings");
}
