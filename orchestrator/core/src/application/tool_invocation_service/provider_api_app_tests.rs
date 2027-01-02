//! A connection that holds an App's key (AEGIS ADR-157, Update of 2026-12-30,
//! R12): how it is stored and replaced, who may use it, the short-lived tokens
//! fetched with it, and the plan or apply that names it.
//!
//! The key is made for each run of the tests, and the provider's address for
//! tokens is a stand-in on this machine.

use super::*;
use crate::application::credential_service::{
    AppKey, AppTokenCall, CredentialActor, CredentialError, CredentialManagementService,
    OwnerKeyValue, StoreApiKeyCommand, StoreAppConnection, ToolCallActor, ToolCredentialSource,
};
use crate::domain::app_connection::{AppConnection, AppSettings};
use crate::domain::execution::ContextChoice;
use crate::domain::mcp::ToolInputContract;
use crate::domain::secrets::{DomainDynamicSecret, SecretStore, SecretsError};
use crate::domain::tool_approval::{
    ToolApprovalPolicy, ToolApprovalPolicyEffect, ToolApprovalPolicyId, ToolApprovalRepository,
};
use crate::domain::vault_audit::VaultAction;
use crate::infrastructure::repositories::postgres_tool_approval::InMemoryToolApprovalRepository;
use crate::infrastructure::repositories::postgres_vault_audit::InMemoryVaultAuditSink;
use mockito::Matcher;
use std::collections::BTreeMap;

pub(super) const ADDRESS: &str = "/app/installations/22/access_tokens";

fn key() -> SensitiveString {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let key = KEY.get_or_init(|| {
        use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
        rsa::RsaPrivateKey::new(&mut rsa::rand_core::OsRng, 2048)
            .unwrap()
            .to_pkcs1_pem(LineEnding::LF)
            .unwrap()
            .to_string()
    });
    SensitiveString::new(key.as_str())
}

/// A cluster's store and vault, which every member reads.
struct Shared {
    bindings: Arc<Bindings>,
    secrets: Arc<TestSecretStore>,
}

impl Shared {
    fn new() -> Self {
        Self {
            bindings: Arc::new(Bindings::default()),
            secrets: Arc::new(TestSecretStore::new()),
        }
    }

    /// One member, which fetches tokens at `address`.
    fn member(&self, address: &str) -> Vault {
        let event_bus = Arc::new(EventBus::new(64));
        let secrets = Arc::new(SecretsManager::from_store(
            self.secrets.clone(),
            event_bus.clone(),
        ));
        let service = service(self.bindings.clone(), &secrets, address);
        Vault {
            service: Arc::new(service),
            bindings: self.bindings.clone(),
            secrets,
            team: TeamNow::of(&[USER]),
        }
    }
}

fn service(
    bindings: Arc<dyn CredentialBindingRepository>,
    secrets: &Arc<SecretsManager>,
    address: &str,
) -> StandardCredentialManagementService {
    StandardCredentialManagementService::new(
        bindings,
        secrets.clone(),
        Arc::new(EventBus::new(64)),
        Arc::new(OAuthProviderRegistry::new()),
    )
    .with_app_token_address(address)
}

fn tenant() -> TenantId {
    TenantId::for_consumer_user(USER).unwrap()
}

fn the_key(app: &str, installation: &str) -> AppKey {
    AppKey {
        app_id: app.into(),
        installation_id: installation.into(),
        private_key: key(),
    }
}

/// `USER`'s connection of the App `app` in the installation `installation`.
pub(super) async fn store(
    vault: &Vault,
    label: &str,
    app: &str,
    installation: &str,
) -> anyhow::Result<UserCredentialBinding> {
    vault
        .service
        .store_app_connection(StoreAppConnection {
            owner_user_id: USER.into(),
            tenant_id: tenant(),
            label: label.into(),
            key: the_key(app, installation),
        })
        .await
}

/// The provider answers a request for the right `right` on pages with `token`,
/// which ends in `seconds`.
pub(super) async fn answers(
    server: &mut mockito::ServerGuard,
    right: &str,
    token: &str,
    seconds: i64,
) -> mockito::Mock {
    answering(server, right, token, seconds)
        .create_async()
        .await
}

fn answering(
    server: &mut mockito::ServerGuard,
    right: &str,
    token: &str,
    seconds: i64,
) -> mockito::Mock {
    let ends = chrono::Utc::now() + chrono::Duration::seconds(seconds);
    server
        .mock("POST", ADDRESS)
        .match_body(Matcher::Json(json!({ "permissions": { "pages": right } })))
        .with_status(201)
        .with_body(
            json!({
                "token": token,
                "expires_at": ends.to_rfc3339(),
                "permissions": { "pages": right },
            })
            .to_string(),
        )
}

async fn token(vault: &Vault, app: &AppConnection, right: &str) -> Result<String, String> {
    let rights = BTreeMap::from([("pages".to_string(), right.to_string())]);
    vault
        .service
        .app_token(&AppTokenCall {
            tenant_id: &tenant(),
            user_id: USER,
            agent_id: AgentId::new(),
            run: None,
            app,
            rights: &rights,
            repository: None,
        })
        .await
        .map(|token| token.expose().to_string())
}

async fn only_app(vault: &Vault) -> AppConnection {
    let mut apps = vault
        .service
        .app_connections(&tenant(), USER)
        .await
        .unwrap();
    assert_eq!(apps.len(), 1, "{apps:?}");
    apps.remove(0)
}

/// A node whose platform registration names an App's connection; its reads
/// answer `status`.
pub(super) async fn node(address: &str, status: u32) -> Hosting {
    Hosting::with_vault(
        hosting("github-app", status, None),
        registration(Some("github-app")),
        STATE,
        Shared::new().member(address),
    )
    .await
}

pub(super) fn handed(call: &PbCallApiOperationRequest) -> String {
    let handed = call.credential.clone().expect("a connection");
    assert_eq!(handed.provider, "github-app");
    handed.credential.unwrap().value
}

fn naming(app: &UserCredentialBinding) -> Value {
    json!({ "connection": app.id.0.to_string() })
}

// ── The token ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_token_is_signed_for_kept_and_fetched_again_before_it_ends() {
    let signed: Arc<StdMutex<Vec<String>>> = Arc::default();
    let seen = signed.clone();
    let mut server = mockito::Server::new_async().await;
    let ends = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    let fetched = server
        .mock("POST", ADDRESS)
        .with_status(201)
        .with_body_from_request(move |request| {
            let header = request.header("authorization")[0].to_str().unwrap();
            seen.lock().unwrap().push(header.to_string());
            json!({ "token": "a-token", "expires_at": ends, "permissions": { "pages": "read" } })
                .to_string()
                .into_bytes()
        })
        .expect(1)
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    store(&vault, "The App", "11", "22").await.unwrap();
    let app = only_app(&vault).await;
    for _ in 0..2 {
        assert_eq!(token(&vault, &app, "read").await.unwrap(), "a-token");
    }
    fetched.assert_async().await;

    let signed = signed.lock().unwrap().remove(0);
    let signed = signed.strip_prefix("Bearer ").unwrap();
    let header = jsonwebtoken::decode_header(signed).unwrap();
    assert_eq!(header.alg, jsonwebtoken::Algorithm::RS256);
    let claims = {
        use base64::Engine as _;
        let middle = signed.split('.').nth(1).unwrap();
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(middle)
            .unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()
    };
    assert_eq!(claims["iss"], "11");
    let ahead = claims["exp"].as_i64().unwrap() - chrono::Utc::now().timestamp();
    assert!((1..=600).contains(&ahead), "{ahead}");

    // One that ends within the minute is not used again.
    let mut server = mockito::Server::new_async().await;
    let fetched = answering(&mut server, "read", "a-short-token", 30)
        .expect(2)
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    store(&vault, "The App", "11", "22").await.unwrap();
    let app = only_app(&vault).await;
    for _ in 0..2 {
        token(&vault, &app, "read").await.unwrap();
    }
    fetched.assert_async().await;
}

/// The bytes a subscriber wrote.
#[derive(Clone, Default)]
struct Written(Arc<StdMutex<Vec<u8>>>);

impl std::io::Write for Written {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_refused_exchange_tells_its_status_and_neither_key_nor_token() {
    let written = Written::default();
    let writer = written.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    let _default = tracing::subscriber::set_default(subscriber);

    let mut server = mockito::Server::new_async().await;
    let refused = server
        .mock("POST", ADDRESS)
        .with_status(422)
        .with_body("the provider's own words")
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    let app = only_app(&vault).await;
    let why = token(&vault, &app, "read").await.unwrap_err();
    assert!(why.contains("422"), "{why}");
    assert!(!why.contains("own words"), "{why}");
    refused.remove_async().await;
    answers(&mut server, "read", "a-token-nobody-reads", 3600).await;
    token(&vault, &app, "read").await.unwrap();

    let line = key().expose().lines().nth(3).unwrap().to_string();
    let log = String::from_utf8_lossy(&written.0.lock().unwrap()).to_string();
    let record = serde_json::to_string(&stored).unwrap();
    for text in [&why, &log, &record, &format!("{app:?}")] {
        assert!(!text.contains(&line));
        assert!(!text.contains("a-token-nobody-reads"));
    }
}

/// A plan's token only reads, also right after an apply.
#[tokio::test]
async fn a_token_is_kept_for_the_rights_it_was_asked_for() {
    let mut server = mockito::Server::new_async().await;
    let write = answering(&mut server, "write", "a-writing-token", 3600)
        .expect(1)
        .create_async()
        .await;
    let read = answering(&mut server, "read", "a-reading-token", 3600)
        .expect(1)
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    store(&vault, "The App", "11", "22").await.unwrap();
    let app = only_app(&vault).await;
    for _ in 0..2 {
        assert_eq!(
            token(&vault, &app, "write").await.unwrap(),
            "a-writing-token"
        );
        assert_eq!(
            token(&vault, &app, "read").await.unwrap(),
            "a-reading-token"
        );
    }
    write.assert_async().await;
    read.assert_async().await;
}

/// What one member does to a connection ends the token another one holds.
#[tokio::test]
async fn another_member_uses_no_token_of_a_replaced_or_removed_connection() {
    let mut server = mockito::Server::new_async().await;
    let fetched = answering(&mut server, "read", "a-token", 3600)
        .expect(2)
        .create_async()
        .await;
    let shared = Shared::new();
    let (one, other) = (shared.member(&server.url()), shared.member(&server.url()));
    let id = store(&one, "The App", "11", "22").await.unwrap().id;
    let app = only_app(&other).await;
    token(&other, &app, "read").await.unwrap();
    let replaced = one
        .service
        .replace_app_connection(USER, &tenant(), &id, the_key("11", "22"))
        .await
        .unwrap();
    assert!(replaced.is_some());
    token(&other, &app, "read").await.unwrap();
    fetched.assert_async().await;

    // Another installation is not the one that was named.
    one.service
        .replace_app_connection(USER, &tenant(), &id, the_key("11", "33"))
        .await
        .unwrap();
    assert!(token(&other, &app, "read").await.is_err());
    let owner = CredentialActor::User {
        user_id: USER.into(),
        tenant_id: tenant(),
    };
    one.service.revoke_binding(&owner, &id).await.unwrap();
    assert!(token(&other, &app, "read").await.is_err());
    fetched.assert_async().await;
}

/// The provider adds the reading of metadata to every token by itself. A token
/// whose rights it does not say may do anything the App may.
#[tokio::test]
async fn a_token_with_more_rights_than_asked_for_is_not_used() {
    for (given, used) in [
        (json!({ "pages": "read" }), true),
        (json!({ "pages": "read", "metadata": "read" }), true),
        (json!({ "pages": "write" }), false),
        (json!({ "pages": "read", "contents": "read" }), false),
        (json!({ "pages": "read", "metadata": "write" }), false),
        (Value::Null, false),
    ] {
        let mut server = mockito::Server::new_async().await;
        let ends = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
        let answer = json!({ "token": "a-token", "expires_at": ends, "permissions": given });
        server
            .mock("POST", ADDRESS)
            .with_status(201)
            .with_body(answer.to_string())
            .create_async()
            .await;
        let vault = Shared::new().member(&server.url());
        store(&vault, "The App", "11", "22").await.unwrap();
        let app = only_app(&vault).await;
        assert_eq!(token(&vault, &app, "read").await.is_ok(), used, "{given}");
    }
}

/// A node whose objects are repositories: the path of each operation takes
/// `owner` and `field`, and the kind says that they name the repository.
async fn repositories(address: &str, state: &str, field: &str) -> Hosting {
    let mut registration = registration(Some("github-app"));
    let kind = registration["kinds"][0].as_object_mut().unwrap();
    kind.remove("no_repository");
    kind.insert("repository".into(), json!(field));
    kind.insert("repository_owner".into(), json!("owner"));
    kind.insert("identity".into(), json!(["owner", field]));
    kind["shape"]["object"]["slug"] = json!({ "$field": field });
    let stub = hosting("github-app", 404, None);
    for operation in &mut stub.api.lock().unwrap().operations {
        operation.path_parameters = vec!["owner".into(), field.into()];
    }
    Hosting::with_vault(stub, registration, state, Shared::new().member(address)).await
}

/// The provider answers a request for the repository `name` alone with `token`
/// and with what `given` says of it.
async fn answers_for(
    server: &mut mockito::ServerGuard,
    name: &str,
    token: &str,
    given: &Value,
) -> mockito::Mock {
    let ends = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut answer = json!({
        "token": token,
        "expires_at": ends.to_rfc3339(),
        "permissions": { "pages": "read" },
    });
    let given = given.as_object().unwrap().clone();
    answer.as_object_mut().unwrap().extend(given);
    server
        .mock("POST", ADDRESS)
        .match_body(Matcher::Json(
            json!({ "permissions": { "pages": "read" }, "repositories": [name] }),
        ))
        .with_status(201)
        .with_body(answer.to_string())
        .expect(1)
        .create_async()
        .await
}

/// A state for one repository is planned with a token for that one alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_is_planned_with_a_token_for_no_other() {
    let one = STATE.replace("site: web", "repo: web");
    let of =
        |owner: &str, name: &str| json!({ "name": name, "full_name": format!("{owner}/{name}") });
    let selected =
        |all: Vec<Value>| json!({ "repository_selection": "selected", "repositories": all });
    let alone = |name: &str| selected(vec![of("acme", name)]);
    for (given, used) in [
        (alone("web"), true),
        // The provider's names have no case.
        (selected(vec![of("Acme", "Web")]), true),
        (alone("api"), false),
        // One of that name in the account the App is installed in.
        (selected(vec![of("other", "web")]), false),
        (selected(vec![json!({ "name": "web" })]), false),
        (selected(vec![of("acme", "web"), of("acme", "api")]), false),
        (json!({ "repository_selection": "all" }), false),
        (json!({}), false),
    ] {
        let mut server = mockito::Server::new_async().await;
        let fetched = answers_for(&mut server, "web", "a-token", &given).await;
        let t = repositories(&server.url(), &one, "repo").await;
        let app = store(&t.vault, "The App", "11", "22").await.unwrap();
        let plan = t.act("plan", naming(&app)).await;
        fetched.assert_async().await;
        assert_eq!(plan["failed"] == 0, used, "{given}: {plan}");
        assert_eq!(t.calls().len(), usize::from(used), "{given}");
    }

    // Nor is a token that is kept for one of them used for another.
    let mut server = mockito::Server::new_async().await;
    answers_for(&mut server, "web", "the-token-for-web", &alone("web")).await;
    answers_for(&mut server, "api", "the-token-for-api", &alone("api")).await;
    let both = one + "    - { id: api, kind: site, owner: acme, repo: api, plan: small }\n";
    let t = repositories(&server.url(), &both, "repo").await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let plan = t.act("plan", naming(&app)).await;
    let tokens: Vec<String> = t.calls().iter().map(handed).collect();
    assert_eq!(tokens, ["the-token-for-web", "the-token-for-api"], "{plan}");

    // Whatever the field is called that names it.
    let mut server = mockito::Server::new_async().await;
    let fetched = answers_for(&mut server, "web", "a-token", &alone("web")).await;
    let named = STATE.replace("site: web", "name: web");
    let t = repositories(&server.url(), &named, "name").await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let plan = t.act("plan", naming(&app)).await;
    fetched.assert_async().await;
    assert_eq!(plan["failed"], 0, "{plan}");
}

/// Who says yes reads that a token reaches more than the state's object.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_says_when_a_token_is_for_every_repository() {
    const EVERY: &str = "web: the App's token is for every repository the App is installed on";
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-reading-token", 3600).await;
    let t = node(&server.url(), 404).await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let card = t.card_of(naming(&app)).await.unwrap();
    let lines = card["plan"].as_array().unwrap();
    let said = lines.iter().filter(|line| line.as_str() == Some(EVERY));
    assert_eq!(said.count(), 1, "{card}");

    let mut server = mockito::Server::new_async().await;
    let alone = json!({
        "repository_selection": "selected",
        "repositories": [{ "name": "web", "full_name": "acme/web" }],
    });
    answers_for(&mut server, "web", "a-token", &alone).await;
    let t = repositories(
        &server.url(),
        &STATE.replace("site: web", "repo: web"),
        "repo",
    )
    .await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let card = t.card_of(naming(&app)).await.unwrap();
    assert!(
        !card["plan"].to_string().contains("every repository"),
        "{card}"
    );
}

/// A person's own apply, outside of any run, uses the key too.
#[tokio::test]
async fn each_use_of_an_apps_key_leaves_a_row_in_the_vaults_audit() {
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-token", 3600).await;
    let audit = Arc::new(InMemoryVaultAuditSink::new());
    let mut vault = Shared::new().member(&server.url());
    vault.service = Arc::new(
        service(vault.bindings.clone(), &vault.secrets, &server.url())
            .with_vault_audit(audit.clone()),
    );
    let id = store(&vault, "The App", "11", "22").await.unwrap().id;
    let app = only_app(&vault).await;
    token(&vault, &app, "read").await.unwrap();
    let rows = audit.rows().await;
    let used: Vec<_> = rows
        .iter()
        .filter(|row| row.after_state["outcome"] == "answered")
        .collect();
    assert_eq!(used.len(), 1, "{rows:?}");
    assert_eq!(used[0].actor_id, USER);
    assert!(used[0].target_resource.contains(&id.0.to_string()));
    assert!(used[0].after_state.get("execution_id").is_none());
}

/// What becomes of a connection while a call stores a change of it.
#[derive(Clone, Copy, PartialEq)]
enum Meanwhile {
    /// It is revoked after the first save of its replacement.
    Revoked,
    /// Its key is replaced for the installation 44, just after it was read.
    Replaced,
    /// It is renamed after the first save of its replacement.
    Renamed,
    /// It is for the installation 44 after the first save of its replacement.
    Overtaken,
    /// The last save of its replacement is made, and its answer is lost.
    NotAnswered,
    /// No row can be written.
    NotSaved,
    /// The choice made after the first save of its replacement cannot be ended
    /// at once.
    NotEnded,
}

/// The store as that call sees it.
struct Changing {
    all: Arc<Bindings>,
    what: Meanwhile,
    saves: std::sync::atomic::AtomicUsize,
    read: std::sync::atomic::AtomicBool,
    /// The paths in the vault whose delete is owed.
    owed: StdMutex<Vec<String>>,
    audit: Arc<InMemoryVaultAuditSink>,
    /// A standing choice that is made after the first save of a replacement.
    always: StdMutex<Option<(Arc<InMemoryToolApprovalRepository>, ToolApprovalPolicy)>>,
}

impl Changing {
    /// Put it between `vault` and its bindings.
    fn put(vault: &mut Vault, what: Meanwhile) -> Arc<Self> {
        let store = Arc::new(Self {
            all: vault.bindings.clone(),
            what,
            saves: Default::default(),
            read: Default::default(),
            owed: Default::default(),
            audit: Arc::new(InMemoryVaultAuditSink::new()),
            always: Default::default(),
        });
        vault.service = Arc::new(
            service(store.clone(), &vault.secrets, "http://127.0.0.1:1")
                .with_vault_audit(store.audit.clone()),
        );
        store
    }

    /// How many replaced keys the audit names.
    async fn replaced_keys(&self) -> usize {
        let rows = self.audit.rows().await;
        rows.iter()
            .filter(|row| row.action == VaultAction::BindingRotated && row.actor_id == USER)
            .count()
    }
}

#[async_trait]
impl CredentialBindingRepository for Changing {
    async fn save(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        anyhow::ensure!(self.what != Meanwhile::NotSaved, "no database");
        self.all.save(binding).await?;
        // The first save stored it, the second one begins the replacement.
        let before = self.saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let second = before == 1;
        if second {
            let always = self.always.lock().unwrap().take();
            if let Some((choices, always)) = always {
                choices.insert_policy(&always).await.unwrap();
                let fails = self.what == Meanwhile::NotEnded;
                choices
                    .next_revoke_fails
                    .store(fails, std::sync::atomic::Ordering::SeqCst);
            }
        }
        anyhow::ensure!(
            self.what != Meanwhile::NotAnswered || before != 2,
            "no answer in time"
        );
        let mut other = binding.clone();
        other.updated_at += chrono::Duration::milliseconds(1);
        match self.what {
            Meanwhile::Revoked if second => self.all.delete(&binding.id).await?,
            Meanwhile::Renamed if second => {
                other.metadata.label = "Renamed".into();
                self.all.save(&other).await?;
            }
            Meanwhile::Overtaken if second => {
                other.metadata.app = Some(AppSettings::checked("11", "44").unwrap());
                self.all.save(&other).await?;
            }
            _ => {}
        }
        Ok(())
    }
    async fn find_by_id(
        &self,
        id: &CredentialBindingId,
    ) -> anyhow::Result<Option<UserCredentialBinding>> {
        let found = self.all.find_by_id(id).await?;
        let first = !self.read.swap(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(mut other) = found
            .clone()
            .filter(|_| first && self.what == Meanwhile::Replaced)
        {
            other.metadata.app = Some(AppSettings::checked("11", "44").unwrap());
            other.updated_at += chrono::Duration::milliseconds(1);
            self.all.save(&other).await?;
        }
        Ok(found)
    }
    async fn prepare_secret(
        &self,
        at: &SecretPath,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<bool> {
        self.owed.lock().unwrap().push(at.path().to_string());
        Ok(true)
    }
    async fn add(&self, binding: &UserCredentialBinding) -> anyhow::Result<()> {
        self.save(binding).await?;
        let mut owed = self.owed.lock().unwrap();
        owed.retain(|path| path != binding.secret_path.path());
        Ok(())
    }
    async fn owe_unnamed(&self, id: &CredentialBindingId, at: &SecretPath) -> anyhow::Result<bool> {
        let row = self.all.find_by_id(id).await?;
        let named = row.is_some_and(|row| row.secret_path.path() == at.path());
        if !named {
            self.owed.lock().unwrap().push(at.path().to_string());
        }
        Ok(!named)
    }
    async fn find_by_owner(
        &self,
        tenant_id: &TenantId,
        owner: &str,
    ) -> anyhow::Result<Vec<UserCredentialBinding>> {
        self.all.find_by_owner(tenant_id, owner).await
    }
    async fn find_active_grants_for_target(
        &self,
        _: &TenantId,
        _: &str,
        _: &CredentialProvider,
        _: &GrantTarget,
    ) -> anyhow::Result<Vec<CredentialGrant>> {
        Ok(Vec::new())
    }
    async fn delete(&self, id: &CredentialBindingId) -> anyhow::Result<()> {
        self.all.delete(id).await
    }
    async fn save_oauth_state(
        &self,
        _: &str,
        _: &CredentialBindingId,
        _: &str,
        _: &str,
    ) -> anyhow::Result<()> {
        anyhow::bail!("not exercised")
    }
    async fn find_oauth_state(&self, _: &str) -> anyhow::Result<Option<OAuthPendingState>> {
        Ok(None)
    }
    async fn delete_oauth_state(&self, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn delete_expired_oauth_states(
        &self,
        _: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<u64> {
        Ok(0)
    }
}

#[tokio::test]
async fn a_connection_revoked_while_its_key_is_replaced_stays_revoked() {
    let shared = Shared::new();
    let mut vault = shared.member("http://127.0.0.1:1");
    Changing::put(&mut vault, Meanwhile::Revoked);
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    let replaced = vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "22"))
        .await
        .unwrap();
    assert!(replaced.is_none());
    assert!(shared.bindings.0.read().await.is_empty());
    // Nor does the new key stay behind.
    let path = &stored.secret_path;
    let left = vault
        .secrets
        .read_secret(
            &path.effective_mount(),
            path.path(),
            &AccessContext::system("wire-test"),
        )
        .await;
    assert!(left.is_err());
}

/// Of two replacements at once the one that was stored first stands, and the
/// other is told so.
#[tokio::test]
async fn a_replacement_is_stored_only_over_the_connection_it_read() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    Changing::put(&mut vault, Meanwhile::Replaced);
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    let refused = vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .expect_err("it was replaced meanwhile");
    assert!(
        matches!(
            refused.downcast_ref::<CredentialError>(),
            Some(CredentialError::ChangedMeanwhile)
        ),
        "{refused}"
    );
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.metadata.app.unwrap().installation_id, "44");
}

/// A new name does not cost the person the key they have just given.
#[tokio::test]
async fn a_connection_renamed_while_its_key_is_replaced_keeps_both() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    let changing = Changing::put(&mut vault, Meanwhile::Renamed);
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    let replaced = vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .expect("only its name changed")
        .expect("it is still there");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .unwrap();
    for binding in [&replaced, &kept] {
        assert_eq!(binding.metadata.label, "Renamed");
        let app = binding.metadata.app.as_ref().unwrap();
        assert_eq!(app.installation_id, "33");
    }
    assert_eq!(changing.replaced_keys().await, 1);
}

/// The key is in the vault although the other change stands: the person is told
/// so, and the audit names it.
#[tokio::test]
async fn a_new_key_without_its_installation_is_told_and_audited() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    let changing = Changing::put(&mut vault, Meanwhile::Overtaken);
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    let told = vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .expect_err("it is for another installation meanwhile");
    assert!(
        told.to_string().starts_with("The new key is in the vault"),
        "{told}"
    );
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.metadata.app.unwrap().installation_id, "44");
    assert_eq!(changing.replaced_keys().await, 1);
}

/// A vault that keeps what it is given and whose answer is lost: it fails, or
/// where `waits`, it never comes.
struct AnswerLost {
    kept: TestSecretStore,
    waits: bool,
}

impl AnswerLost {
    fn vault(waits: bool) -> Arc<SecretsManager> {
        let kept = TestSecretStore::new();
        Arc::new(SecretsManager::from_store(
            Arc::new(Self { kept, waits }),
            Arc::new(EventBus::new(64)),
        ))
    }
}

/// `act`, which is to end by itself however long the vault takes.
async fn ended<T>(act: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(120), act)
        .await
        .expect("it still waits for the vault")
}

#[async_trait]
impl SecretStore for AnswerLost {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError> {
        self.kept.read(engine, path).await
    }
    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError> {
        self.kept.write(engine, path, secret).await?;
        if self.waits {
            std::future::pending::<()>().await;
        }
        Err(SecretsError::ConfigError("no answer in time".into()))
    }
    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError> {
        self.kept.generate_dynamic(engine, role).await
    }
    async fn renew_lease(
        &self,
        lease: &str,
        increment: std::time::Duration,
    ) -> Result<std::time::Duration, SecretsError> {
        self.kept.renew_lease(lease, increment).await
    }
    async fn revoke_lease(&self, lease: &str) -> Result<(), SecretsError> {
        self.kept.revoke_lease(lease).await
    }
    async fn transit_sign(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.kept.transit_sign(key, data).await
    }
    async fn transit_verify(
        &self,
        key: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError> {
        self.kept.transit_verify(key, data, signature).await
    }
    async fn transit_encrypt(&self, key: &str, data: &[u8]) -> Result<String, SecretsError> {
        self.kept.transit_encrypt(key, data).await
    }
    async fn transit_decrypt(&self, key: &str, data: &str) -> Result<Vec<u8>, SecretsError> {
        self.kept.transit_decrypt(key, data).await
    }
}

/// Whether the vault holds the key is not known then, and no row names it.
#[tokio::test(start_paused = true)]
async fn a_key_whose_write_was_not_answered_is_owed_a_delete() {
    for waits in [false, true] {
        let mut vault = Shared::new().member("http://127.0.0.1:1");
        vault.secrets = AnswerLost::vault(waits);
        let changing = Changing::put(&mut vault, Meanwhile::NotSaved);
        ended(store(&vault, "The App", "11", "22"))
            .await
            .expect_err("the vault did not answer");
        let owed = changing.owed.lock().unwrap().clone();
        assert_eq!(owed.len(), 1, "{waits}: {owed:?}");
        assert!(owed[0].contains(USER), "{waits}: {owed:?}");
    }
}

/// Nor is it when a key is replaced, and the connection may be gone by then.
#[tokio::test(start_paused = true)]
async fn a_replaced_key_whose_write_was_not_answered_is_owed_a_delete_and_audited() {
    for waits in [false, true] {
        let mut vault = Shared::new().member("http://127.0.0.1:1");
        let changing = Changing::put(&mut vault, Meanwhile::Revoked);
        let stored = store(&vault, "The App", "11", "22").await.unwrap();
        let secrets = AnswerLost::vault(waits);
        vault.service = Arc::new(
            service(changing.clone(), &secrets, "http://127.0.0.1:1")
                .with_vault_audit(changing.audit.clone()),
        );
        let (here, key) = (tenant(), the_key("11", "33"));
        let replaced = vault
            .service
            .replace_app_connection(USER, &here, &stored.id, key);
        ended(replaced).await.expect_err("the vault did not answer");
        let owed = changing.owed.lock().unwrap().clone();
        assert_eq!(owed, [stored.secret_path.path().to_string()], "{waits}");
        assert_eq!(changing.replaced_keys().await, 1, "{waits}");
        let rows = changing.audit.rows().await;
        let row = rows
            .iter()
            .find(|row| row.action == VaultAction::BindingRotated)
            .unwrap();
        assert_eq!(row.after_state["outcome"], "unknown", "{waits}: {row:?}");
    }
}

/// The key goes to the vault before the row that names it.
#[tokio::test]
async fn a_key_whose_connection_could_not_be_stored_is_owed_a_delete() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    let changing = Changing::put(&mut vault, Meanwhile::NotSaved);
    store(&vault, "The App", "11", "22")
        .await
        .expect_err("no row was written");
    let owed = changing.owed.lock().unwrap().clone();
    assert_eq!(owed.len(), 1, "{owed:?}");
    assert!(owed[0].contains(USER), "{owed:?}");
}

/// `USER`'s "always" for an apply that names `binding`.
fn an_always(binding: CredentialBindingId) -> ToolApprovalPolicy {
    ToolApprovalPolicy {
        id: ToolApprovalPolicyId::new(),
        tenant_id: tenant(),
        user_sub: USER.to_string(),
        tool_name: "aegis.provider_state.apply".to_string(),
        binding_id: Some(binding.0.to_string()),
        profile_id: None,
        effect: ToolApprovalPolicyEffect::Allow,
        created_at: chrono::Utc::now(),
        created_by: USER.to_string(),
        revoked_at: None,
    }
}

/// The new installation is stored although the person reads a failure.
#[tokio::test]
async fn a_replacement_without_an_answer_ends_the_standing_choices_too() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    let changing = Changing::put(&mut vault, Meanwhile::NotAnswered);
    let choices = Arc::new(InMemoryToolApprovalRepository::new());
    assert!(vault.service.set_approval_policies(choices.clone()));
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    *changing.always.lock().unwrap() = Some((choices.clone(), an_always(stored.id)));
    vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .expect_err("the last save was not answered");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.metadata.app.unwrap().installation_id, "33");
    assert!(changing.always.lock().unwrap().is_none(), "none was made");
    let standing = choices.list_active_policies(&tenant(), USER).await.unwrap();
    assert!(standing.is_empty(), "{standing:?}");
}

/// The connection is moved, and an "always" for where it was still stands. The
/// person reads a failure and gives the same key again.
#[tokio::test]
async fn a_second_try_ends_the_standing_choices_that_the_first_could_not() {
    let mut vault = Shared::new().member("http://127.0.0.1:1");
    let changing = Changing::put(&mut vault, Meanwhile::NotEnded);
    let choices = Arc::new(InMemoryToolApprovalRepository::new());
    assert!(vault.service.set_approval_policies(choices.clone()));
    let stored = store(&vault, "The App", "11", "22").await.unwrap();
    *changing.always.lock().unwrap() = Some((choices.clone(), an_always(stored.id)));
    vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .expect_err("the choices could not be ended");
    let kept = vault
        .bindings
        .find_by_id(&stored.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.metadata.app.unwrap().installation_id, "33");
    let standing = choices.list_active_policies(&tenant(), USER).await.unwrap();
    assert_eq!(standing.len(), 1, "{standing:?}");

    vault
        .service
        .replace_app_connection(USER, &tenant(), &stored.id, the_key("11", "33"))
        .await
        .unwrap()
        .expect("it is still there");
    let standing = choices.list_active_policies(&tenant(), USER).await.unwrap();
    assert!(standing.is_empty(), "{standing:?}");
}

/// Every replacement ends them, one for the same installation too: it may be
/// the second try of one that moved the connection and could not end them.
#[tokio::test]
async fn a_replaced_key_ends_the_standing_choices_of_its_connection() {
    let vault = Shared::new().member("http://127.0.0.1:1");
    let policies = Arc::new(InMemoryToolApprovalRepository::new());
    assert!(vault.service.set_approval_policies(policies.clone()));
    let id = store(&vault, "The App", "11", "22").await.unwrap().id;
    let other = store(&vault, "Another", "11", "22").await.unwrap().id;
    policies.insert_policy(&an_always(other)).await.unwrap();
    for installation in ["22", "33"] {
        policies.insert_policy(&an_always(id)).await.unwrap();
        vault
            .service
            .replace_app_connection(USER, &tenant(), &id, the_key("11", installation))
            .await
            .unwrap();
        let standing = policies
            .list_active_policies(&tenant(), USER)
            .await
            .unwrap();
        assert_eq!(standing.len(), 1, "{installation}: {standing:?}");
        assert_eq!(standing[0].binding_id, Some(other.0.to_string()));
    }
}

#[tokio::test]
async fn an_id_is_digits_and_a_redirect_is_not_followed() {
    let mut elsewhere = mockito::Server::new_async().await;
    let never = elsewhere
        .mock("POST", Matcher::Any)
        .expect(0)
        .create_async()
        .await;
    let mut server = mockito::Server::new_async().await;
    server
        .mock("POST", ADDRESS)
        .with_status(307)
        .with_header("location", &format!("{}/taken", elsewhere.url()))
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    for bad in ["1/../2", "", "12a", " 1", "123456789012345678901"] {
        for (app, installation) in [("11", bad), (bad, "22")] {
            let refused = store(&vault, "The App", app, installation)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    refused.downcast_ref::<CredentialError>(),
                    Some(CredentialError::InvalidAppConnection(_))
                ),
                "{bad}: {refused}"
            );
        }
    }
    assert!(vault.bindings.0.read().await.is_empty());

    store(&vault, "The App", "11", "22").await.unwrap();
    let app = only_app(&vault).await;
    let why = token(&vault, &app, "read").await.unwrap_err();
    assert!(why.contains("307"), "{why}");
    never.assert_async().await;
}

#[tokio::test]
async fn a_text_that_is_no_key_is_not_stored_and_not_told() {
    let vault = Shared::new().member("http://127.0.0.1:1");
    let mut wrong = the_key("11", "22");
    wrong.private_key = SensitiveString::new("no key, but private");
    let refused = vault
        .service
        .store_app_connection(StoreAppConnection {
            owner_user_id: USER.into(),
            tenant_id: tenant(),
            label: "The App".into(),
            key: wrong,
        })
        .await
        .unwrap_err();
    assert!(!refused.to_string().contains("but private"), "{refused}");
    assert!(vault.bindings.0.read().await.is_empty());
}

// ── Who may use and change it ─────────────────────────────────────────────

#[tokio::test]
async fn no_general_way_stores_replaces_shares_or_reads_an_apps_key() {
    let vault = Shared::new().member("http://127.0.0.1:1");
    let service = &vault.service;
    let only = |refused: anyhow::Error| {
        assert!(
            matches!(
                refused.downcast_ref::<CredentialError>(),
                Some(CredentialError::AppConnectionOnly)
            ),
            "{refused}"
        );
    };
    for (provider, credential_type) in [
        ("github-app", CredentialType::Secret),
        ("github", CredentialType::App),
    ] {
        let by_the_general_route = StoreApiKeyCommand {
            owner_user_id: USER.into(),
            tenant_id: tenant(),
            provider: CredentialProvider::new(provider),
            label: "The App".into(),
            scope: CredentialScope::Personal,
            api_key_value: SensitiveString::new("a value"),
            credential_type,
        };
        only(
            service
                .store_api_key(by_the_general_route)
                .await
                .unwrap_err(),
        );
    }

    let app = store(&vault, "The App", "11", "22").await.unwrap();
    assert_eq!(app.scope, CredentialScope::Personal);
    let before = vault.stored(app.id).await;
    let owner = CredentialActor::User {
        user_id: USER.into(),
        tenant_id: tenant(),
    };
    for actor in [owner.clone(), CredentialActor::Operator { may_write: true }] {
        let value = SensitiveString::new("another");
        only(
            service
                .rotate_credential(&actor, &app.id, value)
                .await
                .unwrap_err(),
        );
        only(
            service
                .add_grant(&actor, &app.id, GrantTarget::AllAgents, USER.into())
                .await
                .unwrap_err(),
        );
    }
    assert!(matches!(
        service
            .owner_key_value(USER, &tenant(), &app.id)
            .await
            .unwrap(),
        OwnerKeyValue::NotReadable(_)
    ));
    let others = service
        .replace_app_connection(
            "user-2",
            &TenantId::for_consumer_user("user-2").unwrap(),
            &app.id,
            the_key("11", "33"),
        )
        .await
        .unwrap();
    assert!(others.is_none(), "another person replaced it");
    assert_eq!(vault.stored(app.id).await, before);
}

/// One stored in a person's own workspace is none in a team's, and one stored
/// in a team's is none in their own: who wants it in both stores it in both.
#[tokio::test]
async fn an_apps_connection_serves_only_the_workspace_it_is_stored_in() {
    let mut server = mockito::Server::new_async().await;
    let fetched = answering(&mut server, "read", "a-token", 3600)
        .expect(0)
        .create_async()
        .await;
    let vault = Shared::new().member(&server.url());
    let service = &vault.service;
    let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
    for (stored_in, elsewhere) in [(tenant(), team.clone()), (team, tenant())] {
        let stored = service
            .store_app_connection(StoreAppConnection {
                owner_user_id: USER.into(),
                tenant_id: stored_in.clone(),
                label: "The App".into(),
                key: the_key("11", "22"),
            })
            .await
            .unwrap();
        let here = service.app_connections(&stored_in, USER).await.unwrap();
        assert_eq!(here.len(), 1, "{here:?}");
        assert_eq!(here[0].id, stored.id);
        let there = service.app_connections(&elsewhere, USER).await.unwrap();
        assert!(there.is_empty(), "{there:?}");

        let rights = BTreeMap::from([("pages".to_string(), "read".to_string())]);
        let token = service
            .app_token(&AppTokenCall {
                tenant_id: &elsewhere,
                user_id: USER,
                agent_id: AgentId::new(),
                run: None,
                app: &here[0],
                rights: &rights,
                repository: None,
            })
            .await;
        assert!(token.is_err());
        let replaced = service
            .replace_app_connection(USER, &elsewhere, &stored.id, the_key("11", "33"))
            .await
            .unwrap();
        assert!(replaced.is_none(), "it was replaced from elsewhere");
        let owner = CredentialActor::User {
            user_id: USER.into(),
            tenant_id: stored_in,
        };
        service.revoke_binding(&owner, &stored.id).await.unwrap();
    }
    fetched.assert_async().await;
}

/// Each use asks for the team and the membership, one with a token that is
/// kept too.
#[tokio::test]
async fn a_connection_in_a_team_serves_while_the_team_and_its_person_are_active() {
    use crate::application::connections_of_a_call_tests::CHANGES;
    let mut server = mockito::Server::new_async().await;
    let fetched = answering(&mut server, "read", "a-token", 3600)
        .expect(1)
        .create_async()
        .await;
    let mut vault = Shared::new().member(&server.url());
    let team_now = TeamNow::of(&[USER]);
    vault.service = Arc::new(
        service(vault.bindings.clone(), &vault.secrets, &server.url())
            .with_team_members(team_now.clone(), team_now.clone()),
    );
    let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
    vault
        .service
        .store_app_connection(StoreAppConnection {
            owner_user_id: USER.into(),
            tenant_id: team.clone(),
            label: "The App".into(),
            key: the_key("11", "22"),
        })
        .await
        .unwrap();
    let app = vault
        .service
        .app_connections(&team, USER)
        .await
        .unwrap()
        .remove(0);
    let changed = CHANGES
        .into_iter()
        .flat_map(|change| [(Some(change), "read"), (Some(change), "write")]);
    for (change, right) in std::iter::once((None, "read")).chain(changed) {
        if let Some(change) = change {
            team_now.apply(change, USER);
        }
        let rights = BTreeMap::from([("pages".to_string(), right.to_string())]);
        let token = vault
            .service
            .app_token(&AppTokenCall {
                tenant_id: &team,
                user_id: USER,
                agent_id: AgentId::new(),
                run: None,
                app: &app,
                rights: &rights,
                repository: None,
            })
            .await;
        match token {
            Ok(_) => assert!(change.is_none(), "{change:?}: {right}"),
            Err(why) => assert!(
                change.is_some() && why.contains("active member"),
                "{change:?}: {right}: {why}"
            ),
        }
    }
    fetched.assert_async().await;
}

/// It is the newest and nothing is chosen, or it is chosen: no other call
/// finds it.
#[tokio::test]
async fn an_apps_connection_serves_no_other_call() {
    let vault = Shared::new().member("http://127.0.0.1:1");
    let tenant = tenant();
    let app = store(&vault, "The App", "11", "22").await.unwrap();
    let service = &vault.service;
    for server in ["github-app", "github", "imap", "caldav"] {
        let offered = service.context_bindings(&tenant, USER, server).await;
        assert!(offered.unwrap().is_empty(), "{server}");
        assert!(service
            .own_server_credential(&tenant, USER, server)
            .await
            .unwrap()
            .is_none());
        assert!(service
            .own_mcp_handover(&tenant, USER, server, Some(app.id))
            .await
            .unwrap()
            .is_none());
        for context in [ContextChoice::NotGiven, ContextChoice::Binding(app.id)] {
            let actor = ToolCallActor {
                tenant_id: &tenant,
                user_id: USER,
                agent_id: AgentId::new(),
                workflow_id: None,
                context,
            };
            let handed = service.tool_server_credential(&actor, server).await;
            assert!(handed.unwrap().is_none(), "{server}");
        }
    }
    // Nor is it offered to a profile.
    use crate::application::profile_service::ProfileBindingSource;
    let all: Arc<dyn CredentialManagementService> = vault.service.clone();
    assert!(all.owner_bindings(&tenant, USER).await.unwrap().is_empty());
}

// ── The plan and the apply that name it ───────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plan_names_the_apps_connection_itself_or_sends_nothing() {
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-reading-token", 3600).await;
    answers(&mut server, "write", "a-writing-token", 3600).await;
    let t = node(&server.url(), 404).await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    t.h.choose("github-app", app.id);
    for args in [json!({}), json!({ "connection": uuid::Uuid::new_v4() })] {
        let plan = t.act("plan", args).await;
        let why = plan["error"].as_str().unwrap();
        assert!(why.contains("The App"), "{why}");
        assert!(why.contains(&app.id.0.to_string()), "{why}");
    }
    assert!(t.calls().is_empty(), "{:?}", t.calls());

    let apply = t.act("apply", naming(&app)).await;
    assert_eq!(apply["changed"], 1, "{apply}");
    let plan = t.act("plan", naming(&app)).await;
    assert_eq!(plan["connection"]["label"], "The App", "{plan}");
    let calls = t.calls();
    let tokens: Vec<String> = calls.iter().map(handed).collect();
    // What an apply looks up is looked up with its own token.
    assert_eq!(
        tokens,
        ["a-writing-token", "a-writing-token", "a-reading-token"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_provider_that_takes_no_apps_connection_refuses_one() {
    let t = Hosting::with_vault(
        hosting(PROVIDER, 404, None),
        registration(Some(PROVIDER)),
        STATE,
        Shared::new().member("http://127.0.0.1:1"),
    )
    .await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let plan = t.act("plan", naming(&app)).await;
    assert!(plan.get("error").is_some(), "{plan}");
    // Before a person is asked, or a standing yes for the App would count.
    assert!(t.card_of(naming(&app)).await.is_err());
    assert!(t.calls().is_empty());
}

/// The card names the connection, and a standing yes is kept for it alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_and_a_standing_yes_are_for_the_connection_named() {
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-reading-token", 3600).await;
    let t = node(&server.url(), 404).await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    assert!(t.card_of(json!({})).await.is_err());
    let mut args = naming(&app);
    args["app"] = json!("Another App");
    let card = t.card_of(args).await.unwrap();
    let contract = ToolInputContract::approval_contract("aegis.provider_state.apply");
    assert_eq!(contract.binding_of(&card), Some(app.id.0.to_string()));
    let shown = contract.summarize("aegis.provider_state.apply", &card);
    for part in ["The App", "11", "22", "would create"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(!shown.contains("Another App"), "{shown}");
    // An apply through any other provider names none.
    assert_eq!(contract.binding_of(&json!({ "name": "sites" })), None);
}

/// An "always" is for the App and the installation its card showed, and who
/// gave one that was not kept reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_always_is_kept_for_the_app_and_installation_of_its_card() {
    use crate::application::tool_approval_service::ToolApprovalService;
    use crate::domain::tool_approval::{
        ToolApprovalDecision, ToolApprovalId, ToolApprovalRequest, ToolApprovalStatus,
    };
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-reading-token", 3600).await;
    answers(&mut server, "write", "a-writing-token", 3600).await;
    for (installation, kept) in [("22", 1), ("33", 0)] {
        let t = node(&server.url(), 404).await;
        let app = store(&t.vault, "The App", "11", "22").await.unwrap();
        let card = t.card_of(naming(&app)).await.unwrap();
        t.vault
            .service
            .replace_app_connection(USER, &t.h.tenant, &app.id, the_key("11", installation))
            .await
            .unwrap();
        let request = ToolApprovalRequest {
            key_scopes: None,
            id: ToolApprovalId::new(),
            tenant_id: t.h.tenant.clone(),
            user_sub: USER.to_string(),
            execution_id: t.h.execution,
            agent_id: t.h.agent_id,
            tool_name: "aegis.provider_state.apply".to_string(),
            arguments: card,
            summary: String::new(),
            binding_id: Some(app.id.0.to_string()),
            security_context_name: CONTEXT.to_string(),
            conversation_id: None,
            schedule_id: None,
            schedule_name: None,
            profile_id: None,
            profile_bounds: Vec::new(),
            contexts: None,
            workload_initiator: None,
            policy_id: None,
            admitted_by: None,
            precondition: None,
            status: ToolApprovalStatus::Pending,
            created_at: chrono::Utc::now(),
            decided_at: None,
            decided_by: None,
            result: None,
            error: None,
        };
        let choices = Arc::new(InMemoryToolApprovalRepository::new());
        choices.insert_request(&request).await.unwrap();
        let decided = ToolApprovalService::new(choices.clone(), Arc::new(EventBus::new(64)))
            .decide_acknowledging(
                request.id,
                &t.h.tenant,
                USER,
                ToolApprovalDecision::Always,
                true,
                &t.h.service,
            )
            .await
            .unwrap();
        let standing = choices
            .list_active_policies(&t.h.tenant, USER)
            .await
            .unwrap();
        assert_eq!(standing.len(), kept, "{installation}: {standing:?}");
        let told = json!([decided.result, decided.error]).to_string();
        assert_eq!(told.contains("was not kept"), kept == 0, "{told}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_apply_uses_the_app_and_installation_of_its_card() {
    let mut server = mockito::Server::new_async().await;
    answers(&mut server, "read", "a-reading-token", 3600).await;
    answers(&mut server, "write", "a-writing-token", 3600).await;
    let t = node(&server.url(), 404).await;
    let app = store(&t.vault, "The App", "11", "22").await.unwrap();
    let other = store(&t.vault, "The other App", "11", "22").await.unwrap();
    let card = t.card_of(naming(&app)).await.unwrap();
    let looked = t.calls().len();
    let replace = |installation: &'static str| {
        t.vault.service.replace_app_connection(
            USER,
            &t.h.tenant,
            &app.id,
            the_key("11", installation),
        )
    };

    let mut through_another = card.clone();
    through_another["connection"] = json!(other.id.0.to_string());
    let answer = t.act("apply", through_another).await;
    assert!(answer.get("error").is_some(), "{answer}");
    replace("33").await.unwrap();
    let answer = t.act("apply", card.clone()).await;
    assert!(answer.get("error").is_some(), "{answer}");
    assert_eq!(t.calls().len(), looked);

    // A new key of the same App and installation is no change.
    replace("22").await.unwrap();
    let answer = t.act("apply", card).await;
    assert_eq!(answer["changed"], 1, "{answer}");
}
