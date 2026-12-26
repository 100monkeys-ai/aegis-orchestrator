// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0

//! External web tool adapter (Path 2: SEAL External).

use crate::application::ports::{ExternalWebToolPort, WebFetchRequest, WebSearchRequest};
use crate::application::tool_invocation_service::ToolInvocationResult;
use crate::domain::seal_session::SealSessionError;
use crate::domain::security_context::SecurityContext;
use async_trait::async_trait;
use std::time::Duration;
use tracing::{debug, info, warn};

use super::log_sanitizer::sanitize_url;

const MAX_SEARCH_RESULTS: u32 = 20;

/// The most bytes of a response body `web.fetch` reads; the rest is dropped
/// and the result says `truncated`.
const MAX_FETCH_BODY_BYTES: usize = 5 * 1024 * 1024;

/// The most characters of content `web.fetch` returns to the caller, after
/// conversion. A tool result is copied into the execution's context, its
/// trajectory and the LLM request, so it must stay small whatever the page.
const MAX_FETCH_CONTENT_CHARS: usize = 200_000;

/// The most levels of nesting of a page that is converted to Markdown,
/// counted in the parsed document: `html`, `body` and the text are levels
/// too.
const MAX_CONVERT_DEPTH: usize = 128;

/// The most bytes of a page that is converted to Markdown, counted after
/// what is never shown (scripts, styles, comments) is taken out.
const MAX_CONVERT_BYTES: usize = 1024 * 1024;

/// The most `<` of a page that is converted to Markdown, counted as above.
const MAX_CONVERT_TAGS: usize = 80_000;

/// What stands before the HTML of a page past one of the limits above.
const UNCONVERTED_PAGE_NOTE: &str = "[AEGIS] This page is too large or too deeply nested to convert to Markdown, so its HTML follows.\n\n";

/// The most redirects one `web.fetch` follows. Each hop is admitted again
/// before it is requested (zaru ITEM-1520).
const MAX_FETCH_REDIRECTS: usize = 10;

/// The answer of a [`FetchResolver`].
pub type ResolveFuture = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::io::Result<Vec<std::net::SocketAddr>>> + Send>,
>;

/// Resolves a host name and port to the addresses a fetch may connect to.
pub type FetchResolver = std::sync::Arc<dyn Fn(String, u16) -> ResolveFuture + Send + Sync>;

/// How a fetch finds the addresses of a host, and which addresses it never
/// connects to (zaru ITEM-1520).
#[derive(Clone)]
struct FetchNetwork {
    resolver: FetchResolver,
    address_forbidden: fn(std::net::IpAddr) -> bool,
}

impl FetchNetwork {
    /// The system resolver, and the guard a webhook delivery and an
    /// http_check have (ADR-103 D2, ITEM-1473, ITEM-1690): loopback,
    /// private, link-local (the cloud metadata address), CGNAT, multicast,
    /// reserved and documentation addresses, and their IPv4-mapped and NAT64
    /// forms, are never connected to.
    fn system() -> Self {
        let resolver: FetchResolver = std::sync::Arc::new(|host: String, port: u16| {
            let answer: ResolveFuture = Box::pin(async move {
                Ok::<Vec<std::net::SocketAddr>, std::io::Error>(
                    tokio::net::lookup_host((host.as_str(), port))
                        .await?
                        .collect(),
                )
            });
            answer
        });
        Self {
            resolver,
            address_forbidden: crate::application::output_handler_service::webhook_ip_is_forbidden,
        }
    }
}

/// Why a fetch did not answer: refused before a request, or failed.
enum FetchFailure {
    Refused(String),
    Failed(String),
}

impl From<String> for FetchFailure {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// Maximum number of attempts for a Brave Search request when the upstream
/// returns a transient failure (HTTP 429 / 5xx). The first attempt counts
/// as attempt 1, so total attempts (initial + retries) equals this value.
const BRAVE_MAX_ATTEMPTS: u32 = 3;

/// Base backoff in milliseconds between Brave Search retries. The delay
/// before retry `n` (1-indexed) is `BRAVE_RETRY_BACKOFF_MS * 2^(n-1)`.
const BRAVE_RETRY_BACKOFF_MS: u64 = 250;

/// Computes the exponential backoff delay (in milliseconds) before the next
/// Brave Search retry given the just-completed `attempt` (1-indexed).
///
/// Uses `saturating_pow` and `saturating_mul` so that an overly large
/// `attempt` value can never overflow — the result simply saturates at
/// `u64::MAX` rather than wrapping or panicking. A bit-shift `1u64 << N`
/// would be undefined behaviour for `N >= 64`; this form is safe for any
/// `u32` input.
pub(super) fn brave_retry_backoff_ms(attempt: u32) -> u64 {
    let exp = 2u64.saturating_pow(attempt.saturating_sub(1));
    BRAVE_RETRY_BACKOFF_MS.saturating_mul(exp)
}

pub struct ReqwestWebToolAdapter {
    api_key: Option<String>,
    brave_base_url: String,
    network: FetchNetwork,
}

impl ReqwestWebToolAdapter {
    pub fn new(api_key: Option<String>) -> Self {
        Self {
            api_key,
            brave_base_url: "https://api.search.brave.com".to_string(),
            network: FetchNetwork::system(),
        }
    }

    pub fn unconfigured() -> Self {
        Self::new(None)
    }

    #[cfg(test)]
    pub fn with_base_url(api_key: Option<String>, base_url: String) -> Self {
        Self {
            api_key,
            brave_base_url: base_url,
            network: FetchNetwork::system(),
        }
    }

    /// The adapter with its resolver and address guard replaced (tests).
    #[cfg(test)]
    fn with_network(
        mut self,
        resolver: FetchResolver,
        address_forbidden: fn(std::net::IpAddr) -> bool,
    ) -> Self {
        self.network = FetchNetwork {
            resolver,
            address_forbidden,
        };
        self
    }

    /// The adapter fetching from a local mock server (tests): the system
    /// resolver, and no address refused.
    #[cfg(test)]
    fn allowing_internal_addresses(self) -> Self {
        let resolver = FetchNetwork::system().resolver;
        self.with_network(resolver, |_| false)
    }
}

#[derive(serde::Deserialize)]
struct BraveSearchResponse {
    web: Option<BraveWebResults>,
}

#[derive(serde::Deserialize)]
struct BraveWebResults {
    results: Vec<BraveResult>,
}

#[derive(serde::Deserialize)]
struct BraveResult {
    title: String,
    url: String,
    description: Option<String>,
}

#[async_trait]
impl ExternalWebToolPort for ReqwestWebToolAdapter {
    async fn search(
        &self,
        request: WebSearchRequest,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        let api_key = match &self.api_key {
            Some(k) => k.clone(),
            None => {
                return Err(SealSessionError::ConfigurationError(
                    "web.search is not configured: add api_key to the web.search entry in spec.builtin_dispatchers (e.g. api_key: \"env:BRAVE_SEARCH_API_KEY\")".into(),
                ))
            }
        };

        let count = request.max_results.min(MAX_SEARCH_RESULTS);
        let url = format!("{}/res/v1/web/search", self.brave_base_url);

        let client = reqwest::Client::new();

        // Retry transient upstream failures (HTTP 429, 5xx, transport errors)
        // with exponential backoff. Permanent failures (4xx other than 429)
        // are surfaced immediately. Per ADR-005 a transient external-service
        // error MUST be classified as recoverable so the inner loop can
        // continue (see `classify_seal_error`).
        let mut last_transient_err: Option<SealSessionError> = None;
        let mut response_opt = None;
        for attempt in 1..=BRAVE_MAX_ATTEMPTS {
            let send_result = client
                .get(&url)
                .query(&[("q", &request.query), ("count", &count.to_string())])
                .header("Accept", "application/json")
                .header("X-Subscription-Token", &api_key)
                .send()
                .await;

            match send_result {
                Err(e) => {
                    // Transport-level failure: retryable.
                    last_transient_err = Some(SealSessionError::UpstreamUnavailable(format!(
                        "web.search request failed (attempt {attempt}/{BRAVE_MAX_ATTEMPTS}): {e}"
                    )));
                }
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        response_opt = Some(resp);
                        break;
                    }
                    if status.as_u16() == 429 || status.is_server_error() {
                        // Transient — eligible for retry.
                        last_transient_err = Some(SealSessionError::UpstreamUnavailable(format!(
                            "web.search Brave API returned {status} (attempt {attempt}/{BRAVE_MAX_ATTEMPTS})"
                        )));
                    } else {
                        // Permanent client error (e.g. 401 invalid key, 400
                        // bad request) — do not retry. Surface as
                        // UpstreamUnavailable so the LLM sees the failure
                        // class without it being mislabeled as a SEAL
                        // signature problem.
                        return Err(SealSessionError::UpstreamUnavailable(format!(
                            "web.search Brave API returned {status}"
                        )));
                    }
                }
            }

            if attempt < BRAVE_MAX_ATTEMPTS {
                let backoff = brave_retry_backoff_ms(attempt);
                warn!(
                    attempt,
                    backoff_ms = backoff,
                    "web.search transient failure — retrying"
                );
                tokio::time::sleep(Duration::from_millis(backoff)).await;
            }
        }

        let response = match response_opt {
            Some(r) => r,
            None => {
                return Err(last_transient_err.unwrap_or_else(|| {
                    SealSessionError::UpstreamUnavailable(
                        "web.search exhausted retries with no recorded error".to_string(),
                    )
                }));
            }
        };

        let brave_resp: BraveSearchResponse = response.json().await.map_err(|e| {
            // Log details for operators, but surface a generic message to the
            // caller so internal struct field names / response shape don't
            // leak through SealSessionError into LLM-visible output.
            warn!(error = %e, "web.search response parse failed");
            SealSessionError::UpstreamUnavailable("web.search response parse failed".to_string())
        })?;

        let results: Vec<serde_json::Value> = brave_resp
            .web
            .map(|w| w.results)
            .unwrap_or_default()
            .into_iter()
            .map(|r| {
                serde_json::json!({
                    "title": r.title,
                    "url": r.url,
                    "snippet": r.description.unwrap_or_default(),
                    "source": "Brave"
                })
            })
            .collect();

        Ok(ToolInvocationResult::Direct(serde_json::json!({
            "status": "success",
            "query": request.query,
            "engine": "Brave",
            "result_count": results.len(),
            "results": results
        })))
    }

    async fn fetch(
        &self,
        request: WebFetchRequest,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        self.fetch_under(request, None).await
    }

    async fn fetch_under(
        &self,
        request: WebFetchRequest,
        hop_policy: Option<&SecurityContext>,
    ) -> Result<ToolInvocationResult, SealSessionError> {
        if !request.url.starts_with("http://") && !request.url.starts_with("https://") {
            return Err(SealSessionError::InvalidArguments(format!(
                "Invalid URL: {}. Must start with http:// or https://",
                request.url
            )));
        }

        match perform_fetch(
            &self.network,
            &request.url,
            Duration::from_secs(request.timeout_secs),
            request.follow_redirects,
            hop_policy,
        )
        .await
        {
            Ok((status, is_html, body, body_truncated)) => {
                let to_markdown = request.to_markdown && is_html;
                // html2md is synchronous and CPU-bound: off the async workers.
                let (content, content_format) = tokio::task::spawn_blocking(move || {
                    if to_markdown {
                        html_to_markdown_or_fallback(&body)
                    } else if is_html {
                        (body, "html")
                    } else {
                        (body, "text")
                    }
                })
                .await
                .map_err(|e| {
                    SealSessionError::UpstreamUnavailable(format!(
                        "Web fetch failed: content conversion did not finish: {e}"
                    ))
                })?;
                let (content, content_truncated) = truncate_chars(content, MAX_FETCH_CONTENT_CHARS);
                let truncated = body_truncated || content_truncated;
                if truncated {
                    warn!(
                        url = %sanitize_url(&request.url),
                        body_truncated,
                        content_truncated,
                        "web.fetch result cut to its size caps"
                    );
                }

                Ok(ToolInvocationResult::Direct(serde_json::json!({
                    "status": "success",
                    "url": request.url,
                    "http_status": status,
                    "content_length": content.len(),
                    "content_format": content_format,
                    "truncated": truncated,
                    "content": content
                })))
            }
            Err(FetchFailure::Refused(e)) => Err(SealSessionError::InvalidArguments(format!(
                "Web fetch refused: {e}"
            ))),
            Err(FetchFailure::Failed(e)) => Err(SealSessionError::UpstreamUnavailable(format!(
                "Web fetch failed: {e}"
            ))),
        }
    }
}

/// Where one hop of a `web.fetch` may go (zaru ITEM-1520): an http or https
/// URL, admitted by the call's security context when one is given (its
/// `domain_allowlist`, as the dispatch admitted the first URL), whose host
/// is, or resolves once to, public addresses only. Answers the host and the
/// addresses the hop is pinned to, or the refusal.
async fn fetch_destination(
    network: &FetchNetwork,
    url: &reqwest::Url,
    hop_policy: Option<&SecurityContext>,
) -> Result<(String, Vec<std::net::SocketAddr>), FetchFailure> {
    let shown = sanitize_url(url.as_str());
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FetchFailure::Refused(format!(
            "{shown}: only http and https URLs are fetched"
        )));
    }
    if let Some(policy) = hop_policy {
        policy
            .evaluate("web.fetch", &serde_json::json!({ "url": url.as_str() }))
            .map_err(|violation| {
                FetchFailure::Refused(format!(
                    "{shown} is not admitted by the call's security context: {violation:?}"
                ))
            })?;
    }
    let host = url
        .host_str()
        .ok_or_else(|| FetchFailure::Refused(format!("{shown} names no host")))?
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| FetchFailure::Refused(format!("{shown} names no port")))?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<std::net::SocketAddr> = match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => vec![std::net::SocketAddr::new(ip, port)],
        Err(_) => (network.resolver)(bare.to_string(), port)
            .await
            .map_err(|e| FetchFailure::Failed(format!("{host} did not resolve: {e}")))?,
    };
    if addrs.is_empty() {
        return Err(FetchFailure::Failed(format!(
            "{host} resolved to no address"
        )));
    }
    if let Some(internal) = addrs
        .iter()
        .find(|addr| (network.address_forbidden)(addr.ip()))
    {
        return Err(FetchFailure::Refused(format!(
            "{host} is {}, an internal address (loopback, private, link-local or reserved)",
            internal.ip()
        )));
    }
    Ok((host, addrs))
}

/// One `web.fetch`: each hop's destination is checked by
/// [`fetch_destination`] and its connection pinned to the addresses checked,
/// so a second resolution cannot move it inward; redirects are followed here,
/// at most [`MAX_FETCH_REDIRECTS`], never by the client (zaru ITEM-1520).
/// `timeout` bounds each hop.
async fn perform_fetch(
    network: &FetchNetwork,
    url: &str,
    timeout: Duration,
    follow_redirects: bool,
    hop_policy: Option<&SecurityContext>,
) -> Result<(u16, bool, String, bool), FetchFailure> {
    info!("Web fetch requested: {}", sanitize_url(url));
    debug!("Fetching: {}", sanitize_url(url));

    let mut target = reqwest::Url::parse(url)
        .map_err(|e| FetchFailure::Refused(format!("{} is not a URL: {e}", sanitize_url(url))))?;
    let mut redirects = 0;
    let response = loop {
        let (host, addrs) = fetch_destination(network, &target, hop_policy).await?;
        let client = reqwest::Client::builder()
            .user_agent("AEGIS Orchestrator WebFetch/1.0")
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(&host, &addrs)
            .build()
            .map_err(|e| format!("Failed to create HTTP client: {e}"))?;
        let response = client
            .get(target.clone())
            .send()
            .await
            .map_err(|e| format!("Request failed: {e}"))?;
        if !follow_redirects || !response.status().is_redirection() {
            break response;
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
        else {
            break response;
        };
        if redirects == MAX_FETCH_REDIRECTS {
            return Err(FetchFailure::Failed(format!(
                "more than {MAX_FETCH_REDIRECTS} redirects"
            )));
        }
        redirects += 1;
        target = target
            .join(location)
            .map_err(|e| FetchFailure::Refused(format!("a redirect names no valid URL: {e}")))?;
        debug!("Following redirect to {}", sanitize_url(target.as_str()));
    };

    let status = response.status().as_u16();
    let is_html = response
        .headers()
        .get("content-type")
        .and_then(|ct| ct.to_str().ok())
        .map(|ct| ct.contains("text/html"))
        .unwrap_or(false);

    let mut response = response;
    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Failed to read response body: {e}"))?
    {
        let room = MAX_FETCH_BODY_BYTES - bytes.len();
        if chunk.len() >= room {
            bytes.extend_from_slice(&chunk[..room]);
            truncated = chunk.len() > room;
            if truncated {
                break;
            }
        } else {
            bytes.extend_from_slice(&chunk);
        }
    }
    let body = String::from_utf8_lossy(&bytes).into_owned();

    Ok((status, is_html, body, truncated))
}

/// `content` cut to at most `max_chars` characters (on a char boundary), with
/// a note saying so; and whether it was cut.
fn truncate_chars(content: String, max_chars: usize) -> (String, bool) {
    match content.char_indices().nth(max_chars) {
        None => (content, false),
        Some((end, _)) => {
            let mut cut = content[..end].to_string();
            cut.push_str(&format!(
                "\n\n[AEGIS] The page's content was longer than {max_chars} characters and was cut here."
            ));
            (cut, true)
        }
    }
}

/// Convert HTML to Markdown via `html2md`, falling back to the original HTML
/// when conversion produces empty output from non-empty input.
///
/// `html2md` silently emits an empty string for HTML it cannot meaningfully
/// represent (e.g. pages whose visible content is entirely inside `<script>`
/// or `<style>` blocks). Returning empty content to the caller hides the
/// fact that real bytes were fetched. When this happens we log a warning,
/// preserve the original HTML, and report `content_format: "html"` so
/// downstream consumers can adapt.
///
/// A page past [`fits_conversion`] is not converted: its HTML comes back
/// behind one sentence that says so.
///
/// Returns `(content, content_format)` where `content_format` is one of
/// `"markdown"` or `"html"`.
pub(super) fn html_to_markdown_or_fallback(html: &str) -> (String, &'static str) {
    if html.trim().is_empty() {
        return (html.to_string(), "html");
    }
    let cleaned = strip_non_visible_tags(html);
    if !fits_conversion(&cleaned) {
        warn!("HTML page is past the limits of the Markdown conversion; returning its HTML");
        return (format!("{UNCONVERTED_PAGE_NOTE}{html}"), "html");
    }
    let markdown = html2md::parse_html(&cleaned);
    if markdown.trim().is_empty() {
        warn!("HTML to Markdown conversion produced empty output; returning original HTML content");
        (html.to_string(), "html")
    } else {
        (markdown, "markdown")
    }
}

/// Whether `html`, as [`strip_non_visible_tags`] leaves it, is within the
/// limits of a page that is converted.
fn fits_conversion(html: &str) -> bool {
    html.len() <= MAX_CONVERT_BYTES
        && html.bytes().filter(|byte| *byte == b'<').count() <= MAX_CONVERT_TAGS
        && page_depth(html) <= MAX_CONVERT_DEPTH
}

/// How many levels the document `html` parses to has, read as `html2md`
/// reads it: the same parser, the same options.
fn page_depth(html: &str) -> usize {
    use html5ever::tendril::TendrilSink;
    use markup5ever_rcdom::{Handle, RcDom};

    let dom =
        html5ever::parse_document(RcDom::default(), html5ever::ParseOpts::default()).one(html);
    let mut deepest = 0;
    let mut waiting: Vec<(Handle, usize)> = vec![(dom.document.clone(), 0)];
    while let Some((node, depth)) = waiting.pop() {
        deepest = deepest.max(depth);
        for child in node.children.borrow().iter() {
            waiting.push((child.clone(), depth + 1));
        }
    }
    deepest
}

/// Rewrite inline formatting plainly: bold, italic, struck and code text keep
/// their tag without its attributes, and formatting Markdown does not have
/// becomes a span. The text is kept.
fn plain_formatting(html: &str) -> String {
    use std::sync::OnceLock;
    static UNUSED_RE: OnceLock<regex::Regex> = OnceLock::new();
    static KEPT_RE: OnceLock<regex::Regex> = OnceLock::new();
    let unused = UNUSED_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)<(/?)(?:big|font|nobr|small|tt|u)(?:[\s/][^>]*)?>")
            .expect("static regex compiles")
    });
    let kept = KEPT_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)<(b|code|em|i|s|strike|strong)[\s/][^>]*>")
            .expect("static regex compiles")
    });
    let stage1 = unused.replace_all(html, "<${1}span>");
    kept.replace_all(&stage1, "<${1}>").into_owned()
}

/// Strip `<script>` and `<style>` blocks (and their contents) from an HTML
/// string before markdown conversion. Recent versions of the `html2md` crate
/// will otherwise extract the raw JS/CSS body verbatim, polluting the
/// extracted markdown with code that was never visible to a human reader.
///
/// We also strip HTML comments because `html2md` occasionally emits them
/// inline and they are never useful in extracted-content contexts.
///
/// This is intentionally a regex-based pass rather than a full HTML parse:
/// the orchestrator does not pull in `scraper`/`html5ever` and the fetch
/// path is already lossy (we ultimately hand the result to `html2md`).
/// `(?is)` enables case-insensitive matching with `.` matching newlines,
/// which is required to span multi-line script/style bodies.
fn strip_non_visible_tags(html: &str) -> String {
    use std::sync::OnceLock;
    static SCRIPT_RE: OnceLock<regex::Regex> = OnceLock::new();
    static STYLE_RE: OnceLock<regex::Regex> = OnceLock::new();
    static COMMENT_RE: OnceLock<regex::Regex> = OnceLock::new();

    let script = SCRIPT_RE.get_or_init(|| {
        regex::Regex::new(r"(?is)<script\b[^>]*>.*?</script\s*>").expect("static regex compiles")
    });
    let style = STYLE_RE.get_or_init(|| {
        regex::Regex::new(r"(?is)<style\b[^>]*>.*?</style\s*>").expect("static regex compiles")
    });
    let comment = COMMENT_RE
        .get_or_init(|| regex::Regex::new(r"(?s)<!--.*?-->").expect("static regex compiles"));

    let stage1 = script.replace_all(html, "");
    let stage2 = style.replace_all(&stage1, "");
    let stage3 = comment.replace_all(&stage2, "");
    plain_formatting(&flatten_tables(&stage3))
}

/// Rewrite table markup as plain blocks before `html2md` sees it: each row a
/// paragraph, each cell a span followed by a space, every other table element
/// a div. `html2md` pads a table's columns to their widest cell, and a nested
/// table is a cell whose width is the padded width of the table inside it, so
/// its output grows about tenfold per level of nesting (2026-11-26: a 19 KB
/// bizapedia.com page made it allocate 9.5 GB, and the production
/// orchestrator was OOM-killed three times). No cap after the conversion can
/// help, because the allocation happens inside it. The text is kept; only
/// the table layout is lost, and nothing downstream needs it.
fn flatten_tables(html: &str) -> String {
    use std::sync::OnceLock;
    static CELL_OPEN_RE: OnceLock<regex::Regex> = OnceLock::new();
    static CELL_CLOSE_RE: OnceLock<regex::Regex> = OnceLock::new();
    static ROW_RE: OnceLock<regex::Regex> = OnceLock::new();
    static BLOCK_RE: OnceLock<regex::Regex> = OnceLock::new();
    let cell_open = CELL_OPEN_RE
        .get_or_init(|| regex::Regex::new(r"(?i)<t[dh]\b[^>]*>").expect("static regex compiles"));
    let cell_close = CELL_CLOSE_RE
        .get_or_init(|| regex::Regex::new(r"(?i)</t[dh]\s*>").expect("static regex compiles"));
    let row = ROW_RE
        .get_or_init(|| regex::Regex::new(r"(?i)<(/?)tr\b[^>]*>").expect("static regex compiles"));
    let block = BLOCK_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)<(/?)(?:table|thead|tbody|tfoot|caption|colgroup|col)\b[^>]*>")
            .expect("static regex compiles")
    });
    let stage1 = cell_open.replace_all(html, "<span>");
    let stage2 = cell_close.replace_all(&stage1, "</span> ");
    let stage3 = row.replace_all(&stage2, "<${1}p>");
    block.replace_all(&stage3, "<${1}div>").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression test: prior implementation used `1u64 << (attempt - 1)`,
    /// which is undefined behaviour for `attempt - 1 >= 64` and would also
    /// underflow at `attempt == 0`. The current implementation must
    /// saturate gracefully at the upper edge and never panic for any
    /// `u32` input, including 0 and the full 64+ range.
    #[test]
    fn test_brave_retry_backoff_ms_does_not_overflow() {
        // attempt = 1 → base * 2^0 = base
        assert_eq!(brave_retry_backoff_ms(1), BRAVE_RETRY_BACKOFF_MS);
        // attempt = 2 → base * 2
        assert_eq!(brave_retry_backoff_ms(2), BRAVE_RETRY_BACKOFF_MS * 2);
        // attempt = 3 → base * 4
        assert_eq!(brave_retry_backoff_ms(3), BRAVE_RETRY_BACKOFF_MS * 4);

        // attempt = 0 must not panic from underflow on `attempt - 1`.
        // saturating_sub yields 0, so 2^0 = 1, returning the base value.
        assert_eq!(brave_retry_backoff_ms(0), BRAVE_RETRY_BACKOFF_MS);

        // Exercise the full 0..=64 range. The original `1u64 << N` form
        // is UB at N >= 64; this loop must complete without panicking
        // for every value.
        for attempt in 0u32..=64 {
            let _ = brave_retry_backoff_ms(attempt);
        }

        // At attempt = 64, 2^63 multiplied by 250 saturates to u64::MAX.
        assert_eq!(brave_retry_backoff_ms(64), u64::MAX);
        // And well beyond u32::MAX-style edges, still saturated.
        assert_eq!(brave_retry_backoff_ms(u32::MAX), u64::MAX);
    }

    #[tokio::test]
    async fn test_search_without_api_key_returns_error_not_empty_results() {
        let adapter = ReqwestWebToolAdapter::unconfigured();
        let result = adapter
            .search(WebSearchRequest {
                query: "rust async".to_string(),
                max_results: 5,
            })
            .await;
        assert!(
            result.is_err(),
            "search without API key must return Err, not Ok with empty results"
        );
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("web.search is not configured"),
            "error must guide the operator: {err}"
        );
    }

    #[tokio::test]
    async fn test_search_maps_brave_response_to_results() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"web":{"results":[
                {"title":"Rust Async Book","url":"https://rust-lang.github.io/async-book/","description":"The async book"},
                {"title":"Tokio Docs","url":"https://tokio.rs","description":"Tokio async runtime"}
            ]}}"#,
            )
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("test-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "rust async".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_ok(), "expected Ok: {:?}", result);
        if let Ok(ToolInvocationResult::Direct(v)) = result {
            assert_eq!(v["result_count"], 2);
            assert_eq!(v["results"][0]["title"], "Rust Async Book");
            assert_eq!(
                v["results"][0]["url"],
                "https://rust-lang.github.io/async-book/"
            );
            assert_eq!(v["results"][0]["snippet"], "The async book");
            assert_eq!(v["results"][0]["source"], "Brave");
        }
    }

    #[tokio::test]
    async fn test_search_brave_api_error_returns_err() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(401)
            .with_body(r#"{"message":"Invalid API key"}"#)
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("bad-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "test".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_err(), "non-2xx must return Err");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("401"), "error must include status code: {err}");
    }

    // -----------------------------------------------------------------------
    // Regression: Bug 1 — Brave HTTP 429 (or any upstream HTTP failure) MUST
    // NOT be reported as a SEAL "Signature verification failed" error.
    // Prior to the fix, web_tools.rs wrapped every upstream failure (transport
    // error, non-2xx, JSON parse error) in
    // `SealSessionError::SignatureVerificationFailed`, which both produced a
    // misleading error message AND caused the inner-loop classifier to mark
    // the failure as Fatal (terminating the inner loop).
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_search_brave_429_is_not_reported_as_signature_failure() {
        let mut server = mockito::Server::new_async().await;
        // 429 returned by every attempt — the retry path should also produce
        // an UpstreamUnavailable error, never a signature-verification one.
        let _mock = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(429)
            .with_body(r#"{"message":"Too Many Requests"}"#)
            .expect_at_least(1)
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("test-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "Zion National Park Angels Landing hike".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_err(), "429 must surface as Err");
        let err = result.unwrap_err();
        // Bug 1 assertion: the displayed string MUST NOT contain
        // "Signature verification failed".
        let err_str = err.to_string();
        assert!(
            !err_str.contains("Signature verification"),
            "429 must not be reported as signature verification failure, got: {err_str}"
        );
        // The error variant MUST be UpstreamUnavailable so the inner-loop
        // classifier routes it to Recoverable (not Fatal).
        assert!(
            matches!(err, SealSessionError::UpstreamUnavailable(_)),
            "429 must be UpstreamUnavailable, got: {err:?}"
        );
        assert!(
            err_str.contains("429"),
            "error must include the upstream status: {err_str}"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: 429 from Brave should be retried with backoff before
    // surfacing as an error. If the upstream becomes available on a retry,
    // the call must succeed.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_search_brave_429_is_retried_then_succeeds() {
        let mut server = mockito::Server::new_async().await;
        // First call: 429. Second call: 200.
        let mock_429 = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(429)
            .with_body(r#"{"message":"Too Many Requests"}"#)
            .expect(1)
            .create_async()
            .await;
        let mock_ok = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"web":{"results":[{"title":"OK","url":"https://x","description":"d"}]}}"#,
            )
            .expect(1)
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("test-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "test".to_string(),
                max_results: 5,
            })
            .await;
        assert!(
            result.is_ok(),
            "429 followed by 200 must succeed via retry: {:?}",
            result
        );
        mock_429.assert_async().await;
        mock_ok.assert_async().await;
    }

    // -----------------------------------------------------------------------
    // Regression: a transport-level failure (e.g. unreachable host) MUST
    // also surface as UpstreamUnavailable, never as a signature failure.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn test_search_transport_error_is_upstream_unavailable() {
        // Point at a port that's not listening. reqwest will fail with a
        // connection error after a short timeout.
        let adapter = ReqwestWebToolAdapter::with_base_url(
            Some("test-key".to_string()),
            // Reserved test port range, nothing listening.
            "http://127.0.0.1:1".to_string(),
        );
        let result = adapter
            .search(WebSearchRequest {
                query: "test".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_err(), "transport failure must return Err");
        let err = result.unwrap_err();
        assert!(
            matches!(err, SealSessionError::UpstreamUnavailable(_)),
            "transport failure must be UpstreamUnavailable, got: {err:?}"
        );
        assert!(
            !err.to_string().contains("Signature verification"),
            "transport failure must not mention signature verification: {err}"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: a malformed JSON body from Brave MUST surface as a generic
    // UpstreamUnavailable error whose message is exactly
    // "web.search response parse failed" — no serde field names, no byte
    // offsets, no struct shape. Detailed parse errors get logged at warn
    // level for operator debugging.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn web_search_parse_error_does_not_leak_serde_details() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            // Malformed JSON — missing closing brace, wrong types.
            .with_body(r#"{"web": {"results": "not-an-array""#)
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("test-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "test".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_err(), "malformed JSON must return Err");
        let err = result.unwrap_err();
        assert!(
            matches!(err, SealSessionError::UpstreamUnavailable(_)),
            "parse failure must be UpstreamUnavailable, got: {err:?}"
        );
        let err_str = match &err {
            SealSessionError::UpstreamUnavailable(s) => s.clone(),
            _ => unreachable!(),
        };
        assert_eq!(
            err_str, "web.search response parse failed",
            "error string must be exactly the generic message — no leaked serde details: got {err_str:?}"
        );
        // Defence-in-depth: ensure no common serde detail leaks even if the
        // generic string above were ever modified.
        for needle in [
            "line ",
            "column ",
            "expected",
            "BraveSearchResponse",
            "BraveWebResults",
            "BraveResult",
            "missing field",
            "invalid type",
        ] {
            assert!(
                !err_str.contains(needle),
                "error must not leak serde detail {needle:?}: {err_str}"
            );
        }
    }

    /// 2026-11-25/26: three OOM kills of production's orchestrator, each a
    /// `web.fetch` whose converted page was megabytes. The result handed back
    /// must stay within the caps whatever the page.
    #[tokio::test]
    async fn web_fetch_result_stays_within_its_caps() {
        let mut server = mockito::Server::new_async().await;
        let cell = "y".repeat(300);
        let row = format!(
            "<tr><td><table><tr><td>{cell}</td><td>z</td></tr></table></td><td>w</td></tr>"
        );
        let page = format!(
            "<html><body><table>{}</table></body></html>",
            row.repeat(4_000)
        );
        let _m = server
            .mock("GET", "/big")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(page.clone())
            .create_async()
            .await;
        let adapter =
            ReqwestWebToolAdapter::with_base_url(None, server.url()).allowing_internal_addresses();
        let result = adapter
            .fetch(WebFetchRequest {
                url: format!("{}/big", server.url()),
                to_markdown: true,
                follow_redirects: false,
                timeout_secs: 30,
            })
            .await
            .expect("fetch succeeds");
        let ToolInvocationResult::Direct(value) = result else {
            panic!("a direct result");
        };
        let content = value["content"].as_str().expect("content");
        assert!(
            page.len() > MAX_FETCH_CONTENT_CHARS,
            "the page is over the cap"
        );
        assert!(
            content.chars().count() <= MAX_FETCH_CONTENT_CHARS + 200,
            "content is {} characters",
            content.chars().count()
        );
        assert_eq!(value["truncated"], true);
        assert!(content.ends_with("and was cut here."));
    }

    /// 2026-11-26: html2md's output grows about tenfold per level of table
    /// nesting; six levels (under 1 KB of HTML) made 19.7 MB before tables
    /// were flattened, and a real page made it allocate 9.5 GB.
    #[test]
    fn web_fetch_nested_tables_convert_small_and_keep_their_text() {
        let mut html = "x".repeat(80);
        for _ in 0..6 {
            html = format!(
                "<table><tr><td>{html}</td><td>{}</td></tr><tr><td>a</td><td>b</td></tr></table>",
                "y".repeat(40)
            );
        }
        let html = format!("<html><body>{html}</body></html>");
        let (md, fmt) = html_to_markdown_or_fallback(&html);
        assert_eq!(fmt, "markdown");
        assert!(md.len() < 10_000, "nested tables made {} bytes", md.len());
        assert!(md.contains(&"x".repeat(80)), "the innermost text survives");
        assert!(md.contains(&"y".repeat(40)), "the cell text survives");
    }

    #[test]
    fn web_fetch_flatten_tables_rewrites_table_markup_only() {
        let out = flatten_tables(
            r#"<TABLE class="t"><thead><tr><th>H</th></tr></thead><tbody><tr><td colspan="2">C</td></tr></tbody></TABLE><p>keep</p><tdx>"#,
        );
        assert_eq!(
            out,
            "<div><div><p><span>H</span> </p></div><div><p><span>C</span> </p></div></div><p>keep</p><tdx>"
        );
    }

    #[test]
    fn web_fetch_plain_formatting_drops_attributes_and_keeps_the_text() {
        let out = plain_formatting(
            r#"<B class="x">b</B><i/>i</i><FONT size="2">f</FONT><u>u</u><b-tag a="1">t</b-tag><body id="m"><strong>s</strong>"#,
        );
        assert_eq!(
            out,
            r#"<B>b</B><i>i</i><span>f</span><span>u</span><b-tag a="1">t</b-tag><body id="m"><strong>s</strong>"#
        );
    }

    /// A page of `levels` levels: `html`, `body`, the elements and the text.
    fn nested_page(levels: usize) -> String {
        let tags = ["div", "blockquote", "ul", "li", "section"];
        let elements: Vec<&str> = tags.iter().copied().cycle().take(levels - 3).collect();
        let open: String = elements.iter().map(|tag| format!("<{tag}>")).collect();
        let close: String = elements
            .iter()
            .rev()
            .map(|tag| format!("</{tag}>"))
            .collect();
        format!("<html><body>{open}innermost{close}</body></html>")
    }

    /// A page at the limit converts, also on a small thread.
    #[test]
    fn web_fetch_converts_a_page_at_the_nesting_limit() {
        let page = nested_page(MAX_CONVERT_DEPTH);
        assert_eq!(page_depth(&page), MAX_CONVERT_DEPTH);
        let (content, format) = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || html_to_markdown_or_fallback(&page))
            .expect("the thread starts")
            .join()
            .expect("the page converts");
        assert_eq!(format, "markdown");
        assert!(content.contains("innermost"), "{content}");
    }

    #[test]
    fn web_fetch_gives_the_html_of_a_page_past_the_nesting_limit() {
        for page in [nested_page(MAX_CONVERT_DEPTH + 1), "<span>".repeat(200)] {
            let (content, format) = html_to_markdown_or_fallback(&page);
            assert_eq!(format, "html");
            assert_eq!(content, format!("{UNCONVERTED_PAGE_NOTE}{page}"));
        }
    }

    #[test]
    fn web_fetch_nesting_is_counted_as_it_is_parsed() {
        for page in [
            "<div></span>".repeat(200),
            "<div><!--></div>-->".repeat(200),
            r#"<div title="</div>">"#.repeat(200),
            "<div><textarea></div></textarea>".repeat(200),
        ] {
            let depth = page_depth(&strip_non_visible_tags(&page));
            assert!(depth > 200, "{depth}: {page}");
        }
    }

    #[test]
    fn web_fetch_gives_the_html_of_a_page_past_the_size_limits() {
        for page in [
            "<p>word</p>".repeat(MAX_CONVERT_TAGS / 2 + 1),
            format!("<p>{}</p>", "word ".repeat(MAX_CONVERT_BYTES / 5 + 1)),
        ] {
            let (content, format) = html_to_markdown_or_fallback(&page);
            assert_eq!(format, "html");
            assert!(content.starts_with(UNCONVERTED_PAGE_NOTE));
        }
    }

    #[test]
    fn web_fetch_formatting_counts_for_few_levels() {
        let bold: String = (0..40).map(|n| format!("<b id=\"{n}\"></p><p>")).collect();
        let depth = page_depth(&strip_non_visible_tags(&format!("<p>{bold}word")));
        assert!(depth < 12, "{depth}");
    }

    #[test]
    fn web_fetch_truncates_content_on_a_char_boundary() {
        let (same, cut) = truncate_chars("héllo".to_string(), 5);
        assert_eq!((same.as_str(), cut), ("héllo", false));
        let (short, cut) = truncate_chars("ééééé".to_string(), 2);
        assert!(cut);
        assert!(short.starts_with("éé\n\n[AEGIS] "), "{short}");
        assert!(short.contains("longer than 2 characters"));
    }

    // -----------------------------------------------------------------------
    // Regression: html2md silently emits an empty string for some valid HTML
    // (e.g. content entirely inside <script> tags). The fetch path must
    // detect this case and fall back to the original HTML so callers do not
    // receive empty content for pages that returned real bytes.
    // -----------------------------------------------------------------------
    #[test]
    fn web_fetch_html_to_markdown_fallback_on_empty_conversion() {
        // Empty input → empty html (no fallback drama, format is "html").
        let (content, fmt) = html_to_markdown_or_fallback("");
        assert_eq!(content, "");
        assert_eq!(fmt, "html");

        // Whitespace-only input → treated as empty.
        let (content, fmt) = html_to_markdown_or_fallback("   \n  ");
        assert_eq!(fmt, "html", "whitespace-only must short-circuit to html");
        assert!(content.trim().is_empty());

        // Valid HTML with real content → markdown.
        let html = "<h1>Hello</h1><p>world</p>";
        let (content, fmt) = html_to_markdown_or_fallback(html);
        assert_eq!(fmt, "markdown");
        assert!(
            !content.trim().is_empty(),
            "valid HTML must produce non-empty markdown"
        );

        // Script-only HTML must NOT leak its JS body into the extracted
        // markdown. After stripping <script> blocks the body is empty, so
        // the conversion collapses to empty and the fallback path triggers,
        // preserving the original HTML and reporting content_format = "html".
        let script_only = "<script>var x = 1;</script>";
        let stripped = strip_non_visible_tags(script_only);
        assert!(
            stripped.trim().is_empty(),
            "strip_non_visible_tags must remove <script> blocks entirely; got {stripped:?}"
        );
        let (content, fmt) = html_to_markdown_or_fallback(script_only);
        assert_eq!(
            fmt, "html",
            "fallback must report html when conversion is empty"
        );
        assert_eq!(
            content, script_only,
            "fallback must preserve the original HTML byte-for-byte"
        );
    }

    /// Regression: the previous implementation handed raw HTML to
    /// `html2md::parse_html`, which (on the current dependency version)
    /// extracts `<script>` and `<style>` bodies verbatim. The fix strips
    /// those tags before conversion so JS/CSS source never appears in the
    /// extracted markdown — even when the surrounding page has visible
    /// content that prevents the empty-output fallback from kicking in.
    #[test]
    fn web_fetch_html_to_markdown_strips_script_and_style_bodies() {
        let html = "<style>.x { color: red; }</style>\
                    <script>alert('pwn');var leaked = 1;</script>\
                    <h1>Visible Title</h1><p>Visible body.</p>\
                    <script>var more = 2;</script>";
        let (content, fmt) = html_to_markdown_or_fallback(html);
        assert_eq!(fmt, "markdown", "page has visible content → markdown");
        assert!(
            !content.contains("alert"),
            "JS body must not leak into extracted markdown: {content}"
        );
        assert!(
            !content.contains("var leaked"),
            "JS variable declarations must not appear: {content}"
        );
        assert!(
            !content.contains("var more"),
            "trailing script bodies must also be stripped: {content}"
        );
        assert!(
            !content.contains("color: red"),
            "CSS rules must not leak into extracted markdown: {content}"
        );
        assert!(
            content.contains("Visible Title"),
            "visible content must survive the strip: {content}"
        );
    }

    /// Regression: HTML comments must not leak into extracted markdown.
    #[test]
    fn web_fetch_html_to_markdown_strips_html_comments() {
        let html = "<h1>Title</h1><!-- secret tracking pixel --><p>body</p>";
        let (content, _fmt) = html_to_markdown_or_fallback(html);
        assert!(
            !content.contains("secret tracking pixel"),
            "HTML comments must be stripped: {content}"
        );
    }

    // -----------------------------------------------------------------------
    // Regression: the web.fetch JSON response MUST include a content_format
    // field so callers can distinguish HTML from converted Markdown.
    // -----------------------------------------------------------------------
    #[tokio::test]
    async fn web_fetch_response_includes_content_format() {
        use crate::application::ports::{ExternalWebToolPort, WebFetchRequest};

        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/page")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body("<h1>Title</h1><p>body text</p>")
            .create_async()
            .await;

        let adapter = ReqwestWebToolAdapter::unconfigured().allowing_internal_addresses();
        let url = format!("{}/page", server.url());
        let result = adapter
            .fetch(WebFetchRequest {
                url: url.clone(),
                timeout_secs: 5,
                follow_redirects: true,
                to_markdown: true,
            })
            .await;
        assert!(result.is_ok(), "fetch must succeed: {:?}", result);
        if let Ok(ToolInvocationResult::Direct(v)) = result {
            assert!(
                v.get("content_format").is_some(),
                "response must include content_format field: {v}"
            );
            assert_eq!(
                v["content_format"], "markdown",
                "HTML page with to_markdown=true must report markdown: {v}"
            );
        }
    }

    #[tokio::test]
    async fn test_search_brave_null_web_returns_empty_ok() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/res/v1/web/search")
            .match_query(mockito::Matcher::Any)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"web":null}"#)
            .create_async()
            .await;

        let adapter =
            ReqwestWebToolAdapter::with_base_url(Some("test-key".to_string()), server.url());
        let result = adapter
            .search(WebSearchRequest {
                query: "obscure query".to_string(),
                max_results: 5,
            })
            .await;
        assert!(result.is_ok(), "null web field must be Ok: {:?}", result);
        if let Ok(ToolInvocationResult::Direct(v)) = result {
            assert_eq!(v["result_count"], 0);
        }
    }

    /// Whether `result` is web.fetch's refusal of an internal address
    /// (zaru ITEM-1520): an invalid-arguments answer that says so, never
    /// the failure of a connection that was attempted.
    fn refused_as_internal(result: &Result<ToolInvocationResult, SealSessionError>) -> bool {
        matches!(
            result,
            Err(SealSessionError::InvalidArguments(message))
                if message.contains("an internal address")
        )
    }

    /// zaru ITEM-1520: the production adapter refuses a loopback URL, in
    /// each of its forms and by name, before any request is made. Before
    /// the fix it connected (port 1 refuses) and answered the connection's
    /// failure, so a listening internal service would have been read.
    #[tokio::test]
    async fn web_fetch_refuses_a_loopback_url_before_any_request() {
        let adapter = ReqwestWebToolAdapter::unconfigured();
        for url in [
            "http://127.0.0.1:1/",
            "http://[::1]:1/",
            "http://[::ffff:127.0.0.1]:1/",
            "http://localhost:1/",
        ] {
            let result = adapter
                .fetch(WebFetchRequest {
                    url: url.to_string(),
                    to_markdown: false,
                    follow_redirects: true,
                    timeout_secs: 5,
                })
                .await;
            assert!(refused_as_internal(&result), "{url}: {result:?}");
        }
    }

    /// A resolver answering each named host with its addresses; a name it
    /// does not hold does not resolve. No query leaves the test.
    fn stub_resolver(answers: Vec<(&'static str, Vec<std::net::SocketAddr>)>) -> FetchResolver {
        let answers: std::collections::HashMap<String, Vec<std::net::SocketAddr>> = answers
            .into_iter()
            .map(|(host, addrs)| (host.to_string(), addrs))
            .collect();
        std::sync::Arc::new(move |host: String, _port: u16| {
            let found = answers.get(&host).cloned();
            let answer: ResolveFuture = Box::pin(async move {
                found.ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::NotFound, format!("{host}: no stub"))
                })
            });
            answer
        })
    }

    /// The real guard, except that 127.0.0.1 (the mock server) stands in
    /// for a public address.
    fn only_the_mock_server_is_public(ip: std::net::IpAddr) -> bool {
        ip != std::net::IpAddr::from([127, 0, 0, 1])
            && crate::application::output_handler_service::webhook_ip_is_forbidden(ip)
    }

    fn fetch_of(url: String) -> WebFetchRequest {
        WebFetchRequest {
            url,
            to_markdown: false,
            follow_redirects: true,
            timeout_secs: 5,
        }
    }

    fn mock_address(server: &mockito::Server) -> std::net::SocketAddr {
        server
            .host_with_port()
            .parse()
            .expect("the mock server listens on an IP address")
    }

    /// zaru ITEM-1520: a host whose name resolves to a private, link-local
    /// (the cloud metadata address), loopback, unique-local, IPv4-mapped or
    /// CGNAT address, or to a public and a private one, is refused before
    /// any connection is made.
    #[tokio::test]
    async fn web_fetch_refuses_a_host_that_resolves_inward() {
        let addr = |text: &str| -> std::net::SocketAddr { text.parse().unwrap() };
        let inward: Vec<(&'static str, Vec<std::net::SocketAddr>)> = vec![
            ("private.test", vec![addr("10.1.2.3:80")]),
            ("metadata.test", vec![addr("169.254.169.254:80")]),
            ("loopback.test", vec![addr("[::1]:80")]),
            ("ula.test", vec![addr("[fd00::1]:80")]),
            ("mapped.test", vec![addr("[::ffff:192.168.0.1]:80")]),
            ("cgnat.test", vec![addr("100.64.0.1:80")]),
            (
                "mixed.test",
                vec![addr("93.184.216.34:80"), addr("10.0.0.1:80")],
            ),
        ];
        let adapter = ReqwestWebToolAdapter::unconfigured().with_network(
            stub_resolver(inward.clone()),
            crate::application::output_handler_service::webhook_ip_is_forbidden,
        );
        for (host, addrs) in inward {
            let result = adapter.fetch(fetch_of(format!("http://{host}/"))).await;
            assert!(
                refused_as_internal(&result),
                "{host} -> {addrs:?}: {result:?}"
            );
        }
    }

    /// zaru ITEM-1520: a public URL that redirects to an internal address,
    /// by name or as a literal, is refused at that hop; the internal path is
    /// never requested.
    #[tokio::test]
    async fn web_fetch_refuses_a_redirect_to_an_internal_address() {
        let mut server = mockito::Server::new_async().await;
        let public = mock_address(&server);
        let port = public.port();
        let to_name = server
            .mock("GET", "/to-name")
            .with_status(302)
            .with_header("location", &format!("http://inside.test:{port}/secret"))
            .create_async()
            .await;
        let to_literal = server
            .mock("GET", "/to-literal")
            .with_status(301)
            .with_header("location", &format!("http://10.0.0.1:{port}/secret"))
            .create_async()
            .await;
        let secret = server
            .mock("GET", "/secret")
            .with_status(200)
            .with_body("internal")
            .expect(0)
            .create_async()
            .await;
        let adapter = ReqwestWebToolAdapter::unconfigured().with_network(
            stub_resolver(vec![
                ("public.test", vec![public]),
                (
                    "inside.test",
                    vec![std::net::SocketAddr::from(([10, 0, 0, 7], port))],
                ),
            ]),
            only_the_mock_server_is_public,
        );
        for path in ["/to-name", "/to-literal"] {
            let result = adapter
                .fetch(fetch_of(format!("http://public.test:{port}{path}")))
                .await;
            assert!(refused_as_internal(&result), "{path}: {result:?}");
        }
        to_name.assert_async().await;
        to_literal.assert_async().await;
        secret.assert_async().await;
    }

    /// zaru ITEM-1520: every redirect hop is admitted by the call's security
    /// context, as the first URL is: a hop within its `domain_allowlist` is
    /// followed, a hop off it is refused and never requested.
    #[tokio::test]
    async fn web_fetch_admits_every_redirect_hop_by_the_calls_context() {
        use crate::domain::security_context::{
            Capability, SecurityContext, SecurityContextMetadata,
        };
        let mut server = mockito::Server::new_async().await;
        let address = mock_address(&server);
        let port = address.port();
        let _within = server
            .mock("GET", "/within")
            .with_status(302)
            .with_header("location", &format!("http://public.test:{port}/landing"))
            .create_async()
            .await;
        let _landing = server
            .mock("GET", "/landing")
            .with_status(200)
            .with_body("landed")
            .create_async()
            .await;
        let _off = server
            .mock("GET", "/off")
            .with_status(302)
            .with_header("location", &format!("http://elsewhere.test:{port}/away"))
            .create_async()
            .await;
        let away = server
            .mock("GET", "/away")
            .with_status(200)
            .expect(0)
            .create_async()
            .await;
        let context = SecurityContext {
            name: "zaru-free".to_string(),
            description: "web.fetch of public.test only".to_string(),
            capabilities: vec![Capability {
                tool_pattern: "web.fetch".to_string(),
                path_allowlist: None,
                command_allowlist: None,
                subcommand_allowlist: None,
                domain_allowlist: Some(vec!["public.test".to_string()]),
                max_response_size: None,
                rate_limit: None,
                max_concurrent: None,
                env_var_denylist: None,
            }],
            deny_list: vec![],
            metadata: SecurityContextMetadata {
                created_at: chrono::Utc::now(),
                updated_at: chrono::Utc::now(),
                version: 1,
            },
        };
        let adapter = ReqwestWebToolAdapter::unconfigured().with_network(
            stub_resolver(vec![
                ("public.test", vec![address]),
                ("elsewhere.test", vec![address]),
            ]),
            only_the_mock_server_is_public,
        );

        let followed = adapter
            .fetch_under(
                fetch_of(format!("http://public.test:{port}/within")),
                Some(&context),
            )
            .await;
        let Ok(ToolInvocationResult::Direct(value)) = &followed else {
            panic!("a redirect within the allowlist is followed: {followed:?}");
        };
        assert_eq!(value["content"], "landed");

        let refused = adapter
            .fetch_under(
                fetch_of(format!("http://public.test:{port}/off")),
                Some(&context),
            )
            .await;
        assert!(
            matches!(
                &refused,
                Err(SealSessionError::InvalidArguments(message))
                    if message.contains("elsewhere.test") && message.contains("security context")
            ),
            "{refused:?}"
        );
        away.assert_async().await;
    }
}
