// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The edge daemon release this node serves: its own executable
//! (AEGIS ADR-157 D10, Update of 2026-12-10).
//!
//! The edge daemon a host runs is the same `aegis` executable as the
//! orchestrator's core (the platform's daemons were copied out of the core
//! container). CI builds that executable from `main` for every commit, so
//! the running orchestrator is itself a release built from a commit, and it
//! serves it here:
//!
//! - `GET /v1/edge/daemon-releases/self` answers `{ url, path, sha256,
//!   size, commit }`, the `release` that `aegis.edge.daemon.release` and
//!   `aegis.edge.spoke.bootstrap` take;
//! - `GET /v1/edge/daemon-releases/self/{sha256}` answers the executable's
//!   bytes, only when `{sha256}` is this executable's SHA-256, and 404
//!   otherwise, so a URL always names the same bytes.
//!
//! Both are unauthenticated: a hub fetches a release with a plain `GET`
//! and checks its SHA-256 before anything is installed, and the executable
//! is the public AGPL build. Neither writes anything.
//!
//! The limit, by construction: a node serves only the build it runs. An
//! older or newer daemon is never served here.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use tokio::io::AsyncReadExt;
use tokio::sync::OnceCell;

/// The route answering the release; the bytes are at `{SELF_PATH}/{sha256}`.
pub(crate) const SELF_PATH: &str = "/v1/edge/daemon-releases/self";

/// The commit CI built this executable from (`AEGIS_BUILD_COMMIT` at build
/// time); `None` for a local build.
pub(crate) const BUILD_COMMIT: Option<&str> = option_env!("AEGIS_BUILD_COMMIT");

/// An executable served as a release, its digest computed once.
pub(crate) struct SelfRelease {
    path: PathBuf,
    commit: Option<String>,
    digest: OnceCell<(String, u64)>,
}

impl SelfRelease {
    pub(crate) fn new(path: PathBuf, commit: Option<String>) -> Self {
        Self {
            path,
            commit,
            digest: OnceCell::new(),
        }
    }

    /// The running executable. On Linux `/proc/self/exe` opens the inode
    /// this process runs, even if the file at its path has been replaced,
    /// so the bytes served are always the ones running.
    pub(crate) fn running() -> Self {
        let path = if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/exe")
        } else {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/proc/self/exe"))
        };
        Self::new(path, BUILD_COMMIT.map(str::to_string))
    }

    async fn digest(&self) -> std::io::Result<&(String, u64)> {
        self.digest
            .get_or_try_init(|| async {
                use sha2::{Digest, Sha256};
                let mut file = tokio::fs::File::open(&self.path).await?;
                let mut hasher = Sha256::new();
                let mut buf = vec![0u8; 1 << 20];
                let mut size = 0u64;
                loop {
                    let n = file.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                    size += n as u64;
                }
                Ok((hex::encode(hasher.finalize()), size))
            })
            .await
    }
}

/// The router serving `release`; mounted outside every authentication
/// requirement (the paths are exempt in the IAM and tenant layers).
pub(crate) fn daemon_release_router(release: Arc<SelfRelease>) -> Router {
    Router::new()
        .route(SELF_PATH, get(describe))
        .route(&format!("{SELF_PATH}/{{sha256}}"), get(download))
        .with_state(release)
}

fn unavailable(e: std::io::Error) -> Response {
    tracing::error!(error = %e, "the running executable could not be read");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": "release_unavailable",
            "message": "this node cannot read its own executable",
        })),
    )
        .into_response()
}

/// The public host the request reached, as the proxy in front forwards it.
fn public_host(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))?
        .to_str()
        .ok()?
        .split(',')
        .next()?
        .trim()
        .to_string();
    let valid = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
    valid.then_some(host)
}

async fn describe(State(release): State<Arc<SelfRelease>>, headers: HeaderMap) -> Response {
    let (sha256, size) = match release.digest().await {
        Ok(d) => d,
        Err(e) => return unavailable(e),
    };
    let path = format!("{SELF_PATH}/{sha256}");
    // A release is fetched over https only (`DaemonRelease::problems`).
    let url = public_host(&headers).map(|h| format!("https://{h}{path}"));
    Json(serde_json::json!({
        "url": url,
        "path": path,
        "sha256": sha256,
        "size": size,
        "commit": release.commit,
    }))
    .into_response()
}

async fn download(
    State(release): State<Arc<SelfRelease>>,
    Path(requested): Path<String>,
) -> Response {
    let (sha256, size) = match release.digest().await {
        Ok(d) => d,
        Err(e) => return unavailable(e),
    };
    if !requested.eq_ignore_ascii_case(sha256) {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "release_not_served",
                "message": "this node serves only the release it runs",
                "sha256": sha256,
            })),
        )
            .into_response();
    }
    let file = match tokio::fs::File::open(&release.path).await {
        Ok(f) => f,
        Err(e) => return unavailable(e),
    };
    let stream = futures::stream::unfold(file, |mut file| async move {
        let mut buf = vec![0u8; 64 * 1024];
        match file.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(bytes::Bytes::from(buf)), file))
            }
            Err(e) => Some((Err(e), file)),
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, *size)
        .header(header::CACHE_CONTROL, "public, max-age=31536000, immutable")
        .body(Body::from_stream(stream))
        .expect("static headers are valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use tower::ServiceExt;

    const BYTES: &[u8] = b"\x7fELF not really an executable";

    fn sha(bytes: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(bytes))
    }

    fn router_for(bytes: &[u8]) -> (Router, tempfile::NamedTempFile) {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        let release = SelfRelease::new(file.path().to_path_buf(), Some("abc1234".into()));
        (daemon_release_router(Arc::new(release)), file)
    }

    async fn body(resp: Response) -> Vec<u8> {
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn describes_the_executable_as_a_release_with_its_sha256_and_commit() {
        let (app, _file) = router_for(BYTES);
        let resp = app
            .oneshot(
                Request::get(SELF_PATH)
                    .header("host", "api.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        let digest = sha(BYTES);
        assert_eq!(v["sha256"], digest);
        assert_eq!(v["size"], BYTES.len());
        assert_eq!(v["commit"], "abc1234");
        assert_eq!(v["path"], format!("{SELF_PATH}/{digest}"));
        assert_eq!(
            v["url"],
            format!("https://api.example.com{SELF_PATH}/{digest}")
        );
    }

    #[tokio::test]
    async fn the_url_names_the_forwarded_host_and_is_always_https() {
        let (app, _file) = router_for(BYTES);
        let resp = app
            .oneshot(
                Request::get(SELF_PATH)
                    .header("host", "10.0.0.5:8088")
                    .header("x-forwarded-host", "api.myzaru.com")
                    .header("x-forwarded-proto", "http")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        assert_eq!(
            v["url"],
            format!("https://api.myzaru.com{SELF_PATH}/{}", sha(BYTES))
        );
    }

    #[tokio::test]
    async fn a_malformed_host_gives_no_url() {
        let (app, _file) = router_for(BYTES);
        let resp = app
            .oneshot(
                Request::get(SELF_PATH)
                    .header("host", "evil.com/x?y")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        assert!(v["url"].is_null());
        assert_eq!(v["sha256"], sha(BYTES));
    }

    #[tokio::test]
    async fn serves_the_exact_bytes_at_its_own_sha256() {
        let (app, _file) = router_for(BYTES);
        let resp = app
            .oneshot(
                Request::get(format!("{SELF_PATH}/{}", sha(BYTES).to_uppercase()))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert_eq!(
            resp.headers()[header::CONTENT_LENGTH],
            BYTES.len().to_string().as_str()
        );
        assert_eq!(body(resp).await, BYTES);
    }

    #[tokio::test]
    async fn any_other_sha256_is_not_served() {
        let (app, _file) = router_for(BYTES);
        let other = sha(b"an older release");
        let resp = app
            .oneshot(
                Request::get(format!("{SELF_PATH}/{other}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let v: serde_json::Value = serde_json::from_slice(&body(resp).await).unwrap();
        assert_eq!(v["error"], "release_not_served");
        assert_eq!(v["sha256"], sha(BYTES));
    }

    #[tokio::test]
    async fn a_large_executable_is_served_whole() {
        let big: Vec<u8> = (0..(3 * 1024 * 1024 + 17)).map(|i| (i % 251) as u8).collect();
        let (app, _file) = router_for(&big);
        let resp = app
            .oneshot(
                Request::get(format!("{SELF_PATH}/{}", sha(&big)))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body(resp).await, big);
    }

    #[tokio::test]
    async fn the_running_executable_is_readable_and_hashes() {
        // The test binary itself stands in for the daemon.
        let release = SelfRelease::running();
        let (digest, size) = release.digest().await.unwrap();
        assert_eq!(digest.len(), 64);
        assert!(*size > 0);
    }

    #[tokio::test]
    async fn the_served_bytes_pass_the_hubs_own_check() {
        // The hub refuses a release whose SHA-256 differs (fetch_release);
        // what this route serves must pass that same check.
        let (app, _file) = router_for(BYTES);
        let digest = sha(BYTES);
        let resp = app
            .oneshot(
                Request::get(format!("{SELF_PATH}/{digest}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = body(resp).await;
        assert!(crate::daemon::edge_hub::verify_release(bytes, &digest).is_ok());
    }
}
