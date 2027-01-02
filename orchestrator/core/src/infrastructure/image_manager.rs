// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Docker Image Manager (ADR-045)
//!
//! Provides the [`DockerImageManager`] trait and [`StandardDockerImageManager`]
//! implementation for image lifecycle management: pull-policy enforcement,
//! local-cache inspection, and registry credential resolution.
//!
//! ## Phase summary
//!
//! | Phase | Credentials | Implementation |
//! |-------|-------------|----------------|
//! | 1 (current) | Node-config static | [`NodeConfigCredentialResolver`] — matches registry prefix from `aegis-config.yaml` |
//! | 2 (future)  | OpenBao dynamic | `OpenBaoCredentialResolver` — wires vault path per registry |
//!
//! The `credential_resolver` field on [`StandardDockerImageManager`] is the integration
//! point; swapping the resolver for Phase 2 requires no structural changes to `ContainerRuntime`.
//!
//! See ADR-045 (Container Registry & Image Management), ADR-034 (OpenBao Secrets).

use crate::domain::agent::ImagePullPolicy;
use crate::domain::disk_reserve::{no_space_for_pull_sentence, DiskReserve};
use crate::domain::events::PullSource;
use crate::domain::node_config::RegistryCredentials;
use crate::domain::runtime::RuntimeError;
use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::query_parameters::CreateImageOptions;
use bollard::Docker;
use futures::StreamExt;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tracing::{error, info};

/// Total wall-clock budget for `ensure_image`, including registry inspection
/// and full pull stream consumption. Tunable via env var (see below) for tests.
///
/// A slow/unreachable registry is surfaced as `RuntimeError::ImagePullTimeout`
/// after this many seconds rather than blocking the spawn path indefinitely.
pub(crate) const IMAGE_PULL_TIMEOUT_SECS: u64 = 180;

/// Wrap an arbitrary pull future in the standard `IMAGE_PULL_TIMEOUT_SECS`
/// budget, mapping elapsed-deadline into [`RuntimeError::ImagePullTimeout`].
///
/// Extracted as a free function so the timeout semantics can be unit-tested
/// without stubbing the full Bollard `Docker` client.
pub(crate) async fn run_pull_with_timeout<F, T>(
    image: &str,
    timeout_secs: u64,
    fut: F,
) -> Result<T, RuntimeError>
where
    F: std::future::Future<Output = Result<T, RuntimeError>>,
{
    match timeout(Duration::from_secs(timeout_secs), fut).await {
        Ok(inner) => inner,
        Err(_) => {
            error!(
                image = %image,
                timeout_secs = timeout_secs,
                "image pull timed out"
            );
            Err(RuntimeError::ImagePullTimeout {
                image: image.to_string(),
                timeout_secs,
            })
        }
    }
}

/// A pull that failed. A registry that refuses it or has no such image is told
/// in our own words, naming the image; the cause, in the engine's, goes to the
/// log. Any other failure keeps its cause: it is not the reader's to mend.
fn pull_failure(image: &str, cause: &str) -> RuntimeError {
    // The image's own name is no word of the engine's: "localhost" holds "host".
    let registry = image.split('/').next().unwrap_or_default();
    let words = cause
        .replace(image, "")
        .replace(registry, "")
        .to_lowercase();
    let says = |any: &[&str]| any.iter().any(|word| words.contains(word));
    // A registry answers a private image it does not show with a refusal, so
    // the refusal is read first and names both. The engine's own socket
    // refuses with "permission denied", a missing program or host is "not
    // found" too: neither is the registry's answer.
    let refused = says(&["unauthorized", "authentication required"])
        || (says(&["denied"]) && !says(&["permission denied"]));
    let absent = says(&["manifest unknown", "name unknown", "no such image"])
        || (says(&["not found"]) && !says(&["executable", "host"]));
    let told = if refused {
        "the registry refused it. Check that the image exists there, and check the credential it \
         is pulled with"
    } else if absent {
        "the registry has no such image. Check its name, tag and digest"
    } else {
        return RuntimeError::SpawnFailed(format!(
            "Failed to pull image {image}: {}. Run it again; if it fails again, an operator of \
             AEGIS checks the connection of the node it ran on to the registry",
            cause.trim_end_matches('.')
        ));
    };
    error!(image = %image, cause = %cause, "the registry gave no image");
    RuntimeError::Refused(format!("Image {image} was not pulled: {told}"))
}

// ── CredentialResolver ────────────────────────────────────────────────────────

/// Resolves registry credentials for a given image reference.
///
/// Phase 1 implementation: [`NodeConfigCredentialResolver`] (static node-config).
/// Phase 2 will provide an `OpenBaoCredentialResolver` that fetches short-lived
/// tokens from OpenBao (ADR-034).
#[async_trait]
pub trait CredentialResolver: Send + Sync {
    /// Return credentials for the registry that hosts `image`, or `None` for
    /// anonymous access.
    async fn resolve(&self, image: &str) -> Option<RegistryCredentials>;
}

/// Phase 1 credential resolver backed by the static `registry_credentials` list
/// in `aegis-config.yaml` (`NodeConfigSpec::registry_credentials`).
///
/// Matches credentials by comparing the `registry` field with the
/// fully-qualified image reference by whole parts (e.g. `"ghcr.io"` matches
/// `"ghcr.io/myorg/agent:v1.0"`). The first matching entry wins; order in
/// the config file is therefore the priority order.
///
/// Returns `None` for images that match no configured registry, falling through
/// to anonymous pulls.
pub struct NodeConfigCredentialResolver {
    credentials: Vec<RegistryCredentials>,
}

impl NodeConfigCredentialResolver {
    /// Construct a resolver from the node-config credential list.
    pub fn new(credentials: Vec<RegistryCredentials>) -> Self {
        Self { credentials }
    }
}

#[async_trait]
impl CredentialResolver for NodeConfigCredentialResolver {
    async fn resolve(&self, image: &str) -> Option<RegistryCredentials> {
        self.credentials
            .iter()
            .find(|cred| crate::domain::step_image::login_is_for(&cred.registry, image))
            .cloned()
    }
}

// ── DockerImageManager ────────────────────────────────────────────────────────

/// Manages Docker image availability: pull-policy enforcement and cache checks.
///
/// Extracted from inline `ContainerRuntime::spawn()` logic to enable independent
/// testing and Phase 2 credential injection. `ContainerRuntime` calls
/// [`DockerImageManager::ensure_image`] in `spawn()` (ADR-045).
#[async_trait]
pub trait DockerImageManager: Send + Sync {
    /// Ensure `image` is available locally according to `policy`.
    ///
    /// | Policy | Behaviour |
    /// |--------|-----------|
    /// | `Always` | Pull from registry unconditionally. |
    /// | `IfNotPresent` | Use local cache if present; pull only if absent. |
    /// | `Never` | Use local cache only; return `SpawnFailed` if image is absent. |
    ///
    /// Returns [`PullSource::Cached`] when the image was already present and
    /// [`PullSource::Downloaded`] when a network pull was performed.
    ///
    /// `credentials_override` — when `Some`, bypasses the node-config
    /// [`CredentialResolver`] and uses the supplied credentials directly.
    /// Used by [`crate::infrastructure::container_step_runner::ContainerStepRunnerImpl`]
    /// when per-step registry credentials are resolved from OpenBao (ADR-050).
    async fn ensure_image(
        &self,
        image: &str,
        policy: ImagePullPolicy,
        credentials_override: Option<DockerCredentials>,
    ) -> Result<PullSource, RuntimeError>;
}

// ── StandardDockerImageManager ───────────────────────────────────────────────

/// Phase 1 [`DockerImageManager`] implementation.
///
/// Pulls images via the Docker daemon using `bollard`. Credentials are resolved
/// via the injected `CredentialResolver` (Phase 1: [`NodeConfigCredentialResolver`]
/// backed by static node-config; Phase 2: an `OpenBaoCredentialResolver`).
pub struct StandardDockerImageManager {
    docker: Docker,
    credential_resolver: Arc<dyn CredentialResolver>,
    /// The disk space no pull may use, when the node names one.
    disk_reserve: Option<Arc<DiskReserve>>,
}

impl StandardDockerImageManager {
    /// Create an image manager backed by `docker` and the given `credential_resolver`.
    ///
    /// For Phase 1 pass
    /// `Arc::new(NodeConfigCredentialResolver::new(node_config.spec.registry_credentials.clone()))`.
    pub fn new(docker: Docker, credential_resolver: Arc<dyn CredentialResolver>) -> Self {
        Self {
            docker,
            credential_resolver,
            disk_reserve: None,
        }
    }

    /// End a pull that would use `reserve`.
    pub fn with_disk_reserve(mut self, reserve: Option<Arc<DiskReserve>>) -> Self {
        self.disk_reserve = reserve;
        self
    }
}

/// How often the disk is looked at while an image is pulled.
const PULL_LOOKS_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

/// What `pull` answers, ended as soon as `reserve` is used and not begun when
/// it is used already. The engine gives up a pull whose caller goes away.
async fn within_the_reserve(
    image: &str,
    reserve: Option<&DiskReserve>,
    pull: impl std::future::Future<Output = Result<PullSource, RuntimeError>>,
) -> Result<PullSource, RuntimeError> {
    let Some(reserve) = reserve else {
        return pull.await;
    };
    // The first look is made before anything is waited for. An interval's first
    // tick may take a moment, and the pull would begin in it.
    let used = async {
        while !reserve.is_used_now() {
            tokio::time::sleep(PULL_LOOKS_EVERY).await;
        }
    };
    tokio::select! {
        biased;
        () = used => Err(RuntimeError::SpawnFailed(no_space_for_pull_sentence(image))),
        pulled = pull => pulled,
    }
}

#[async_trait]
impl DockerImageManager for StandardDockerImageManager {
    async fn ensure_image(
        &self,
        image: &str,
        policy: ImagePullPolicy,
        credentials_override: Option<DockerCredentials>,
    ) -> Result<PullSource, RuntimeError> {
        let started = Instant::now();
        info!(
            image = %image,
            pull_policy = ?policy,
            "ensure_image entry"
        );

        info!(image = %image, "image_inspect begin");
        let image_exists = self
            .docker
            .inspect_image(
                image,
                None::<bollard::query_parameters::InspectImageOptions>,
            )
            .await
            .is_ok();

        let should_pull = match policy {
            ImagePullPolicy::Always => true,
            ImagePullPolicy::IfNotPresent => {
                if !image_exists {
                    info!(image = %image, cached = false, "image not cached locally");
                }
                !image_exists
            }
            ImagePullPolicy::Never => false,
        };

        if !should_pull {
            if !image_exists && matches!(policy, ImagePullPolicy::Never) {
                return Err(RuntimeError::Refused(format!(
                    "Image {image} not found locally and image_pull_policy is Never"
                )));
            }
            info!(
                image = %image,
                cached = true,
                "image_inspect complete; using cached"
            );
            return Ok(PullSource::Cached);
        }

        // Use the per-call override when provided (ADR-050 per-step registry auth),
        // otherwise fall back to the node-config CredentialResolver (ADR-045).
        // SAFETY: DockerCredentials is passed directly to bollard::Docker::create_image()
        // and is never Debug-logged or included in any log/trace call. The `password` field
        // is a resolved credential used solely for registry authentication.
        let auth = if let Some(override_creds) = credentials_override {
            Some(override_creds)
        } else {
            let credentials = self.credential_resolver.resolve(image).await;
            credentials.map(|cred| {
                // Resolve env:VAR_NAME substitution on the password if present.
                let raw = cred.password.expose();
                let password = if let Some(var) = raw.strip_prefix("env:") {
                    std::env::var(var).unwrap_or_else(|_| raw.to_string())
                } else {
                    raw.to_string()
                };
                DockerCredentials {
                    username: Some(cred.username.clone()),
                    password: Some(password),
                    serveraddress: Some(cred.registry.clone()),
                    ..Default::default()
                }
            })
        };

        info!(image = %image, "image_pull_begin");
        let options = Some(CreateImageOptions {
            from_image: Some(image.to_string()),
            ..Default::default()
        });

        let docker = self.docker.clone();
        let image_owned = image.to_string();
        let pull_fut = async move {
            let mut stream = docker.create_image(options, None, auth);
            let mut last_status: Option<String> = None;
            while let Some(result) = stream.next().await {
                match result {
                    Ok(chunk) => {
                        if let Some(s) = chunk.status.as_ref() {
                            // Deduplicate consecutive identical status strings
                            // to avoid log spam from per-layer progress chunks.
                            if last_status.as_deref() != Some(s.as_str()) {
                                info!(image = %image_owned, status = %s, "pull progress");
                                last_status = Some(s.clone());
                            }
                        }
                    }
                    Err(e) => {
                        return Err(pull_failure(&image_owned, &e.to_string()));
                    }
                }
            }
            Ok(PullSource::Downloaded)
        };

        let pull = run_pull_with_timeout(image, IMAGE_PULL_TIMEOUT_SECS, pull_fut);
        match within_the_reserve(image, self.disk_reserve.as_deref(), pull).await {
            Ok(source) => {
                info!(
                    image = %image,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "Successfully pulled image"
                );
                Ok(source)
            }
            Err(e) => {
                error!(
                    image = %image,
                    error = %e,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "image pull failed"
                );
                Err(e)
            }
        }
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────
//
// These exercise the timeout-wrapping helper directly. Bollard's `Docker`
// is not trait-abstracted in this codebase, so full stubbing of
// `inspect_image` / `create_image` would require a much larger refactor.
// The helper carries the timeout semantics that this commit introduces, so
// unit-testing the helper is sufficient to lock the regression.
#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    /// A pull the registry refused or has no image for is told in our words,
    /// naming the image; any other failure of a pull is not the reader's.
    #[test]
    fn a_failed_pull_says_what_to_do() {
        let image = "ghcr.io/acme/node@sha256:0";
        for (cause, act) in [
            (
                "unauthorized: authentication required",
                "check the credential",
            ),
            ("denied: requested access is denied", "check the credential"),
            (
                "pull access denied for acme/node, repository does not exist",
                "check the credential",
            ),
            ("manifest unknown", "Check its name, tag and digest"),
            ("no such image: not found", "Check its name, tag and digest"),
        ] {
            let RuntimeError::Refused(said) = pull_failure(image, cause) else {
                panic!("{cause}: not told as the reader's to mend");
            };
            let local = "localhost:5000/x:1";
            let named = pull_failure(local, &format!("{local}: {cause}"));
            assert!(matches!(named, RuntimeError::Refused(_)), "{named}");
            assert!(said.contains(image), "{said}");
            assert!(said.contains(act), "{cause}: {said}");
            assert!(!said.contains(cause), "{said}");
        }
        for cause in [
            "connection reset by peer",
            "dial tcp: lookup ghcr.io: no such host",
            "dial unix /run/podman/podman.sock: connect: permission denied",
            "docker-credential-x: executable file not found in $PATH",
        ] {
            let failed = pull_failure(image, cause);
            assert!(
                matches!(failed, RuntimeError::SpawnFailed(_)),
                "{cause}: {failed}"
            );
        }
    }

    #[tokio::test]
    async fn run_pull_with_timeout_returns_ok_when_future_completes() {
        let result: Result<PullSource, RuntimeError> =
            run_pull_with_timeout("repo/img:tag", 5, async { Ok(PullSource::Downloaded) }).await;
        assert!(matches!(result, Ok(PullSource::Downloaded)));
    }

    #[tokio::test]
    async fn run_pull_with_timeout_propagates_inner_error() {
        let result: Result<PullSource, RuntimeError> =
            run_pull_with_timeout("repo/img:tag", 5, async {
                Err(RuntimeError::SpawnFailed("boom".into()))
            })
            .await;
        match result {
            Err(RuntimeError::SpawnFailed(msg)) => assert_eq!(msg, "boom"),
            other => panic!("expected SpawnFailed, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn run_pull_with_timeout_returns_image_pull_timeout_when_pending() {
        // Future never completes; with paused time the timeout fires deterministically.
        let pending_fut = async {
            pending::<()>().await;
            Ok(PullSource::Downloaded)
        };
        let result = run_pull_with_timeout("repo/img:tag", 1, pending_fut).await;
        match result {
            Err(RuntimeError::ImagePullTimeout {
                image,
                timeout_secs,
            }) => {
                assert_eq!(image, "repo/img:tag");
                assert_eq!(timeout_secs, 1);
            }
            other => panic!("expected ImagePullTimeout, got {other:?}"),
        }
    }

    #[test]
    fn image_pull_timeout_default_is_180s() {
        // Lock the production budget so a future change is intentional.
        assert_eq!(IMAGE_PULL_TIMEOUT_SECS, 180);
    }

    /// Free space of 100 GB in all, less at each look.
    struct Falling(std::sync::atomic::AtomicU64);

    impl crate::domain::disk_reserve::DiskSpace for Falling {
        fn space(&self) -> Option<crate::domain::disk_reserve::Space> {
            use std::sync::atomic::Ordering::SeqCst;
            let available = self.0.load(SeqCst);
            self.0
                .store(available.saturating_sub(1_000_000_000), SeqCst);
            Some(crate::domain::disk_reserve::Space {
                total: 100_000_000_000,
                available,
            })
        }
    }

    fn keeps_15_gb(available: u64) -> DiskReserve {
        DiskReserve::new(15_000_000_000, Arc::new(Falling(available.into())))
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_pull_ends_when_it_would_use_up_the_disk_reserve() {
        let reserve = keeps_15_gb(17_000_000_000);
        let began = tokio::time::Instant::now();
        let pulled = within_the_reserve("repo/img:tag", Some(&reserve), pending()).await;
        assert!(began.elapsed() < std::time::Duration::from_secs(5));
        let Err(RuntimeError::SpawnFailed(said)) = pulled else {
            panic!("the pull ends: {pulled:?}");
        };
        assert_eq!(
            said,
            "Image repo/img:tag was not pulled: the server is low on disk space. Run it again later, or use a smaller image."
        );
    }

    #[tokio::test]
    async fn a_pull_is_not_begun_below_the_disk_reserve_and_goes_on_above_it() {
        let begun = std::sync::atomic::AtomicBool::new(false);
        let pull = async {
            begun.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(PullSource::Downloaded)
        };
        let below = keeps_15_gb(14_000_000_000);
        assert!(within_the_reserve("i", Some(&below), pull).await.is_err());
        assert!(!begun.load(std::sync::atomic::Ordering::SeqCst));
        for reserve in [None, Some(keeps_15_gb(50_000_000_000))] {
            let pull = async { Ok(PullSource::Downloaded) };
            let pulled = within_the_reserve("i", reserve.as_ref(), pull).await;
            assert!(matches!(pulled, Ok(PullSource::Downloaded)), "{pulled:?}");
        }
    }

    /// Each pull an engine double was asked for: the image, and the username
    /// and password sent with it.
    type Pulls = Arc<std::sync::Mutex<Vec<(String, Option<(String, String)>)>>>;

    const ASKED: &str = "registry.example.test/acme/agent:1";

    /// The username and password of a pull's `X-Registry-Auth` header.
    fn sent_credentials(headers: &axum::http::HeaderMap) -> Option<(String, String)> {
        use base64::Engine;
        let sent = headers.get("X-Registry-Auth")?.to_str().ok()?;
        let sent = sent
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_");
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(sent)
            .ok()?;
        let json: serde_json::Value = serde_json::from_slice(&json).ok()?;
        Some((
            json["username"].as_str()?.to_string(),
            json["password"].as_str()?.to_string(),
        ))
    }

    /// An image manager over an engine on loopback that holds [`ASKED`] or
    /// not, whose registry answers a pull or refuses it, and the pulls the
    /// engine was asked for.
    async fn manager(
        held: bool,
        registry_answers: bool,
        credentials: Vec<RegistryCredentials>,
    ) -> (StandardDockerImageManager, Pulls) {
        use axum::http::{HeaderMap, StatusCode, Uri};
        let pulls = Pulls::default();
        let seen = pulls.clone();
        let answer = move |uri: Uri, headers: HeaderMap| {
            let seen = seen.clone();
            async move {
                if !uri.path().ends_with("/images/create") {
                    return if held {
                        (StatusCode::OK, "{\"Id\":\"sha256:1\"}")
                    } else {
                        (StatusCode::NOT_FOUND, "{\"message\":\"no such image\"}")
                    };
                }
                let query = uri.query().unwrap_or_default();
                let image = url::form_urlencoded::parse(query.as_bytes())
                    .find(|(name, _)| name == "fromImage")
                    .map(|(_, image)| image.into_owned())
                    .unwrap_or_default();
                let sent = sent_credentials(&headers);
                seen.lock().unwrap().push((image, sent));
                if registry_answers {
                    (StatusCode::OK, "{\"status\":\"Pull complete\"}\n")
                } else {
                    (StatusCode::NOT_FOUND, "{\"message\":\"manifest unknown\"}")
                }
            }
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(answer);
        tokio::spawn(async move { axum::serve(listener, app).await });
        let docker = Docker::connect_with_http(&address, 10, bollard::API_DEFAULT_VERSION).unwrap();
        let resolver = Arc::new(NodeConfigCredentialResolver::new(credentials));
        (StandardDockerImageManager::new(docker, resolver), pulls)
    }

    /// AEGIS DEC-45 clause 1: what each pull policy does with an image the
    /// engine holds and one it does not, when the registry answers and when
    /// it refuses.
    #[tokio::test]
    async fn each_pull_policy_pulls_and_fails_as_it_says() {
        use ImagePullPolicy::{Always, IfNotPresent, Never};
        let cached = Some(PullSource::Cached);
        let downloaded = Some(PullSource::Downloaded);
        // Policy, held by the engine, the registry answers: the source it
        // gives (none: it fails), and how many pulls it asks for.
        let cases = [
            (Always, true, true, downloaded, 1),
            (Always, false, true, downloaded, 1),
            (Always, true, false, None, 1),
            (IfNotPresent, true, false, cached, 0),
            (IfNotPresent, false, true, downloaded, 1),
            (IfNotPresent, false, false, None, 1),
            (Never, true, false, cached, 0),
            (Never, false, true, None, 0),
        ];
        for (policy, held, registry_answers, source, asked) in cases {
            let case = format!("{policy:?}, held {held}, registry answers {registry_answers}");
            let (images, pulls) = manager(held, registry_answers, Vec::new()).await;
            let got = images.ensure_image(ASKED, policy, None).await;
            assert_eq!(got.as_ref().ok().copied(), source, "{case}: {got:?}");
            let pulls = pulls.lock().unwrap();
            assert_eq!(pulls.len(), asked, "{case}: {pulls:?}");
            assert!(pulls.iter().all(|(image, _)| image == ASKED), "{pulls:?}");
        }
    }

    /// A registry's credentials are found by its whole name, and by whole
    /// parts of a path under it.
    #[tokio::test]
    async fn a_registrys_credentials_are_found_by_its_whole_name() {
        let found = |registry: &str, image: &'static str| {
            let resolver = NodeConfigCredentialResolver::new(vec![RegistryCredentials {
                registry: registry.to_string(),
                username: "node".to_string(),
                password: crate::domain::secrets::SensitiveString::new("node-password"),
            }]);
            async move { resolver.resolve(image).await.is_some() }
        };
        for (registry, image) in [
            ("registry.test", "registry.test/acme/app:1"),
            ("registry.test:5000", "registry.test:5000/acme/app:1"),
            ("registry.test/acme", "registry.test/acme/app:1"),
            ("registry.test/acme/app", "registry.test/acme/app:1"),
            ("registry.test/acme/", "registry.test/acme/app@sha256:1"),
        ] {
            assert!(found(registry, image).await, "{registry}: {image}");
        }
        for (registry, image) in [
            ("registry.test", "registry.test.example/acme/app:1"),
            ("registry.test", "registry.test:5000/acme/app:1"),
            ("registry.test:500", "registry.test:5000/acme/app:1"),
            ("registry.test/acme", "registry.test/acme-other/app:1"),
            ("", "registry.test/acme/app:1"),
        ] {
            assert!(!found(registry, image).await, "{registry}: {image}");
        }
    }

    /// AEGIS DEC-45 clause 4: a pull from a private registry carries the
    /// node's credentials for it, or the step's own when the call brings
    /// them; a pull from another registry carries neither.
    #[tokio::test]
    async fn a_pull_carries_the_credentials_of_its_registry_or_of_its_step() {
        let node = || {
            vec![RegistryCredentials {
                registry: "registry.example.test".to_string(),
                username: "node".to_string(),
                password: crate::domain::secrets::SensitiveString::new("node-password"),
            }]
        };
        let sent = |name: &str| Some((name.to_string(), format!("{name}-password")));

        let (images, pulls) = manager(false, true, node()).await;
        images
            .ensure_image(ASKED, ImagePullPolicy::Always, None)
            .await
            .expect("pulled with the node's credentials");
        let step = DockerCredentials {
            username: Some("step".to_string()),
            password: Some("step-password".to_string()),
            ..Default::default()
        };
        images
            .ensure_image(ASKED, ImagePullPolicy::Always, Some(step))
            .await
            .expect("pulled with the step's credentials");
        let elsewhere = "other.example.test/acme/agent:1";
        images
            .ensure_image(elsewhere, ImagePullPolicy::Always, None)
            .await
            .expect("pulled with none");

        assert_eq!(
            *pulls.lock().unwrap(),
            [
                (ASKED.to_string(), sent("node")),
                (ASKED.to_string(), sent("step")),
                (elsewhere.to_string(), None),
            ]
        );
    }
}
