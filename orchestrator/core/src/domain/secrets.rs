// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Secrets Domain Types (BC-11, ADR-034)
//!
//! Domain-layer value objects and entities for the Secrets & Identity Management
//! bounded context. See AGENTS.md §BC-11 and ADR-034.
//!
//! ## Key Types
//!
//! | Type | Role |
//! |------|------|
//! | [`SensitiveString`] | Credential wrapper: `Debug` prints `[REDACTED]`; there is no `Display` |
//! | [`SensitiveUrl`] | Connection URL that prints without its user info or secret query parameters |
//! | [`SensitiveBytes`] | Key material held as bytes, redacted in `Debug` |
//! | [`SecretPath`] | Namespace-aware structured path value object |
//! | [`AccessContext`] | Audit metadata for every secret access operation |
//! | [`DomainDynamicSecret`] | Short-lived credential entity with TTL lifecycle methods |

use crate::domain::agent::AgentId;
use crate::domain::execution::ExecutionId;
use crate::domain::shared_kernel::{TenantId, CONSUMER_SLUG};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use thiserror::Error;

// ---------------------------------------------------------------------------
// SensitiveString — credential wrapper that prevents accidental logging
// ---------------------------------------------------------------------------

/// A `String` wrapper that prevents accidental credential exposure in logs and
/// error messages.
///
/// `Debug` emits `[REDACTED]` regardless of the inner value. There is no
/// `Display`: a secret has no display form, so `format!("{}", secret)`,
/// `secret.to_string()` and `%secret` in a log macro do not compile, and a
/// site that needs the value must call [`SensitiveString::expose`], at an
/// intentional, audited point of use (e.g. env-var injection into an MCP
/// server process).
///
/// ## Design Rationale
///
/// Named `expose()` rather than implementing `Deref<Target = str>` to make
/// credential access sites visually obvious during code review. Any call to
/// `.expose()` is an intentional act that reviewers can grep for.
///
/// Serialises and deserialises as the bare string, so a wire or storage field
/// can hold one without changing its format. In the redacted view
/// ([`to_redacted_json`]) it serialises as its reference when it is one and
/// as `[REDACTED]` otherwise. Equality is constant-time.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct SensitiveString(String);

/// In a schema it is the text it is written as.
impl schemars::JsonSchema for SensitiveString {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "SensitiveString".to_string()
    }

    fn json_schema(generator: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

impl Serialize for SensitiveString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if in_redacted_view() {
            serializer.serialize_str(secret_reference(&self.0).unwrap_or(REDACTED))
        } else {
            serializer.serialize_str(&self.0)
        }
    }
}

impl SensitiveString {
    /// Construct a new `SensitiveString`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Access the inner value at an intentional, audited injection point.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Consume `self` and return the inner `String` at an intentional injection point.
    pub fn expose_owned(self) -> String {
        self.0
    }

    /// Whether the secret equals `candidate`, compared in constant time so the
    /// time taken does not tell a caller how much of a guess was right.
    pub fn matches(&self, candidate: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), candidate.as_bytes())
    }

    /// Whether the secret is the empty string.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Constant-time equality of two byte strings. The lengths are compared
/// first; a length is not treated as secret.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

impl PartialEq for SensitiveString {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for SensitiveString {}

impl From<String> for SensitiveString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SensitiveString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl std::fmt::Debug for SensitiveString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[REDACTED]")
    }
}

// A secret has no display form. This fails to compile if `Display` is ever
// implemented for `SensitiveString` or `SensitiveBytes`: with it, the trait below has two
// candidate impls and the path is ambiguous (the technique behind
// `static_assertions::assert_not_impl_any!`).
const _: fn() = || {
    trait AmbiguousIfDisplay<A> {
        fn some_item() {}
    }
    impl<T: ?Sized> AmbiguousIfDisplay<()> for T {}
    struct Invalid;
    impl<T: ?Sized + std::fmt::Display> AmbiguousIfDisplay<Invalid> for T {}
    let _ = <SensitiveString as AmbiguousIfDisplay<_>>::some_item;
    let _ = <SensitiveBytes as AmbiguousIfDisplay<_>>::some_item;
};

// ---------------------------------------------------------------------------
// SensitiveBytes — key material held as bytes
// ---------------------------------------------------------------------------

/// Key material held as bytes (an HMAC key, a seed) that must not reach logs.
///
/// The byte counterpart of [`SensitiveString`], with the same properties:
/// `Debug` prints `[REDACTED]`, [`SensitiveBytes::expose`] is the one way to
/// read the bytes, serde is transparent (the form of a `Vec<u8>`), and
/// equality is constant-time. In the redacted view ([`to_redacted_json`]) it
/// serialises as `[REDACTED]`.
#[derive(Clone, Default, Deserialize)]
#[serde(transparent)]
pub struct SensitiveBytes(Vec<u8>);

impl Serialize for SensitiveBytes {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if in_redacted_view() {
            serializer.serialize_str(REDACTED)
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl SensitiveBytes {
    /// Construct a new `SensitiveBytes`.
    pub fn new(value: impl Into<Vec<u8>>) -> Self {
        Self(value.into())
    }

    /// Access the bytes at an intentional, audited point of use.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for SensitiveBytes {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(&self.0, &other.0)
    }
}

impl Eq for SensitiveBytes {}

impl From<Vec<u8>> for SensitiveBytes {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

impl std::fmt::Debug for SensitiveBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[REDACTED]")
    }
}

// ---------------------------------------------------------------------------
// SensitiveUrl — connection URL wrapper that prints itself redacted
// ---------------------------------------------------------------------------

/// Query parameter names whose values are redacted when a URL is rendered for
/// output. A parameter is redacted when its lower-cased name *contains* any of
/// these, so `sslpassword` and `X-Api-Key` are covered.
const SENSITIVE_QUERY_PARAMS: &[&str] = &[
    "api_key",
    "apikey",
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "auth",
    "authorization",
    "access_token",
    "refresh_token",
    "client_secret",
    "client_id",
    "credential",
    "credentials",
    "session",
    "session_id",
    "private_key",
    "signing_key",
    "signature",
    "sig",
];

/// What [`redact_url`] prints for a value it cannot read as a URL. The value
/// itself is never printed, because a string that is not a URL may be a
/// credential put in the wrong field.
pub(crate) const UNPARSEABLE_URL: &str = "[unparseable-url]";

/// Renders a URL for output with its credentials removed.
///
/// Scheme, host, port and path are kept. User info, whether a password, a
/// token carried as the user name, or both, is replaced by `[REDACTED]`. The
/// value of every query parameter named in `SENSITIVE_QUERY_PARAMS` is
/// replaced by `[REDACTED]`; other parameters are kept. The fragment is
/// dropped.
///
/// A value with no `://` is read as `[user:password@]host:port` (the form of
/// a Temporal address or a bare DSN authority) and printed without the user
/// info. Anything that is neither is printed as `[unparseable-url]`, and so is
/// an address that can be read as naming two hosts.
pub fn redact_url(raw: &str) -> String {
    let raw = raw.trim();
    let with_scheme = raw.contains("://");
    // `[user:password@]host:port` is read through a scheme that has an
    // authority, then printed without that scheme.
    let read = if with_scheme {
        raw.to_string()
    } else {
        format!("tcp://{raw}")
    };
    if names_two_hosts(&read) {
        return UNPARSEABLE_URL.to_string();
    }
    match url::Url::parse(&read) {
        Ok(parsed) if with_scheme || (parsed.host_str().is_some() && parsed.port().is_some()) => {
            render_redacted(&parsed, with_scheme)
        }
        _ => UNPARSEABLE_URL.to_string(),
    }
}

fn render_redacted(parsed: &url::Url, with_scheme: bool) -> String {
    let mut out = String::new();
    if with_scheme {
        out.push_str(parsed.scheme());
        out.push_str("://");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        out.push_str("[REDACTED]@");
    }
    if let Some(host) = parsed.host_str() {
        out.push_str(host);
    }
    if let Some(port) = parsed.port() {
        out.push(':');
        out.push_str(&port.to_string());
    }
    let path = parsed.path();
    if with_scheme || path != "/" {
        out.push_str(path);
    }
    let pairs: Vec<String> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let key_lower = k.to_lowercase();
            if SENSITIVE_QUERY_PARAMS.iter().any(|s| key_lower.contains(s)) {
                format!("{k}=[REDACTED]")
            } else {
                format!("{k}={v}")
            }
        })
        .collect();
    if !pairs.is_empty() {
        out.push('?');
        out.push_str(&pairs.join("&"));
    }
    out
}

/// A connection URL (database DSN, service endpoint) that may carry a
/// credential in its user info or query string.
///
/// `Display` and `Debug` both print the URL through [`redact_url`], so a
/// `tracing::info!(url = %url, ..)` or a `{url:?}` on a struct holding one is
/// safe by construction. [`SensitiveUrl::expose`] returns the raw value and is
/// called only where the URL is handed to the client that connects with it.
///
/// Serialises and deserialises as the bare string, so a configuration field
/// can hold one without changing its file format. In the redacted view
/// ([`to_redacted_json`]) it serialises as its reference when it is one and
/// through [`redact_url`] otherwise.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct SensitiveUrl(String);

/// In a schema it is the text it is written as.
impl schemars::JsonSchema for SensitiveUrl {
    fn is_referenceable() -> bool {
        false
    }

    fn schema_name() -> String {
        "SensitiveUrl".to_string()
    }

    fn json_schema(generator: &mut schemars::gen::SchemaGenerator) -> schemars::schema::Schema {
        String::json_schema(generator)
    }
}

impl Serialize for SensitiveUrl {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if in_redacted_view() {
            match secret_reference(&self.0) {
                Some(reference) => serializer.serialize_str(reference),
                None => serializer.serialize_str(&self.redacted()),
            }
        } else {
            serializer.serialize_str(&self.0)
        }
    }
}

impl SensitiveUrl {
    /// Construct a new `SensitiveUrl`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Access the raw URL at an intentional, audited connection point.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The URL as it may appear in any output: user info removed and secret
    /// query parameters replaced.
    pub fn redacted(&self) -> String {
        redact_url(&self.0)
    }
}

impl From<String> for SensitiveUrl {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SensitiveUrl {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl std::fmt::Debug for SensitiveUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SensitiveUrl")
            .field(&self.redacted())
            .finish()
    }
}

impl std::fmt::Display for SensitiveUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.redacted())
    }
}

// ---------------------------------------------------------------------------
// RedactedUrl — a URL as a published record carries it
// ---------------------------------------------------------------------------

/// A URL as an event, or any other record that is published, carries it.
///
/// User info is dropped when the value is made, and so are the values of
/// secret query parameters (the rule of [`redact_url`]); nothing else of the
/// URL can be held, so nothing else can be serialised. A value read back
/// through serde is made the same way. An SSH address written
/// `user@host:path` keeps `host:path`, up to a '?' or a '#'. Of one that can
/// be read as naming two hosts, nothing is held.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct RedactedUrl(String);

impl RedactedUrl {
    /// Make one from a raw URL, dropping any user info.
    pub fn new(raw: &str) -> Self {
        Self(without_user_info(raw))
    }

    /// The URL as held: with no user info.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether what stands where `raw` has its host can be a part of the user
/// info: an '@' follows, behind a '?', a '#' or a '\', at the first of which
/// whoever parses an address ends its host; or, in an address with a scheme,
/// an '@' follows in the path and [`host_can_be_user_info`].
pub(crate) fn names_two_hosts(raw: &str) -> bool {
    if raw
        .split_once(['?', '#', '\\'])
        .is_some_and(|(_, rest)| rest.contains('@'))
    {
        return true;
    }
    let Some((scheme, rest)) = raw.split_once("://") else {
        return false;
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return false;
    };
    path.contains('@') && host_can_be_user_info(scheme, authority)
}

/// Whether, in an address with an '@' in its path, what stands before the
/// path can be a part of the user info: its host has no dot, or it has none
/// where a web address needs one, whose readers then take it from the path.
/// `before` ends with the scheme; `authority` stands between "://" and the
/// path.
pub(crate) fn host_can_be_user_info(before: &str, authority: &str) -> bool {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host);
    if !host.is_empty() {
        return !host.contains('.');
    }
    let scheme = before
        .rsplit(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap_or(before);
    ["https", "http", "ftp"]
        .iter()
        .any(|web| scheme.eq_ignore_ascii_case(web))
}

fn without_user_info(raw: &str) -> String {
    let raw = raw.trim();
    if names_two_hosts(raw) {
        return UNPARSEABLE_URL.to_string();
    }
    if raw.contains("://") {
        match url::Url::parse(raw) {
            Ok(mut parsed) => {
                // Clearing either cannot fail on a URL that has a host, and
                // one that has none has no user info.
                let _ = parsed.set_password(None);
                let _ = parsed.set_username("");
                redact_url(parsed.as_str())
            }
            Err(_) => UNPARSEABLE_URL.to_string(),
        }
    } else {
        // An SSH address has no query and no fragment: what looks like one can
        // hold a secret under any name.
        let place = raw.split(['?', '#']).next().unwrap_or(raw);
        let shown = place.rsplit_once('@').map_or(place, |(_, rest)| rest);
        shown.to_string()
    }
}

impl<'de> Deserialize<'de> for RedactedUrl {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::new(&raw))
    }
}

impl From<&SensitiveUrl> for RedactedUrl {
    fn from(value: &SensitiveUrl) -> Self {
        Self::new(value.expose())
    }
}

impl std::fmt::Debug for RedactedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RedactedUrl").field(&self.0).finish()
    }
}

impl std::fmt::Display for RedactedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// The redacted view — a value as it may be shown to someone who must not see
// a secret
// ---------------------------------------------------------------------------

/// What a literal secret is shown as in the redacted view.
const REDACTED: &str = "[REDACTED]";

thread_local! {
    /// Set while [`to_redacted_json`] serialises on this thread. Serialising
    /// is synchronous, so nothing else runs on the thread meanwhile.
    static REDACTED_VIEW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn in_redacted_view() -> bool {
    REDACTED_VIEW.with(std::cell::Cell::get)
}

/// Serialise `value` to JSON in the form that may be shown to a reader who
/// must not see a secret, such as an agent and its model provider.
///
/// Every value of a secret type ([`SensitiveString`], [`SensitiveUrl`],
/// [`SensitiveBytes`]) is shown as its reference when it is one (see
/// [`secret_reference`]) and never as a literal: a string or bytes as
/// `[REDACTED]`, a URL through [`redact_url`]. The decision is made by the
/// type, wherever the value sits, so a field of a secret type added later is
/// covered without being named here. Everything else serialises as usual.
pub fn to_redacted_json<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<serde_json::Value> {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            REDACTED_VIEW.with(|flag| flag.set(self.0));
        }
    }
    let _restore = Restore(REDACTED_VIEW.with(|flag| flag.replace(true)));
    serde_json::to_value(value)
}

/// Whether `segment` is one name of a secret's path as a person, an agent or
/// a manifest writes it: ASCII letters, digits, `_`, `-` and `.`, and not
/// empty, `.` or `..`.
pub fn is_path_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Refuse a text the secret store must not be asked for: an engine, a path, a
/// role or a key name is segments separated by `/`, none empty, `.` or `..`,
/// each of the characters a store path is made of today and that a URL
/// carries unchanged: those of [`is_path_segment`] and `:`, `@`, `+`, `=`,
/// `,` and `~`, which a machine's subject may hold. The refusal does not
/// repeat the text.
pub fn check_store_path(text: &str) -> Result<(), SecretsError> {
    let is_store_segment = |segment: &str| {
        !matches!(segment, "" | "." | "..")
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_-.:@+=,~".contains(c))
    };
    if text.split('/').all(is_store_segment) {
        Ok(())
    } else {
        Err(SecretsError::InvalidPath(
            "an engine, a path, a role or a key name is names separated by '/', of letters, digits and _-.:@+=,~, none empty, '.' or '..'"
                .to_string(),
        ))
    }
}

/// The value as a reference to where a secret is kept, when it is one.
///
/// Two forms are references, the two the orchestrator resolves:
/// `env:NAME`, where `NAME` is an environment variable name (letters,
/// digits and `_`, not starting with a digit), and `secret:path`, where the
/// path has at least two segments of letters, digits, `_`, `-` and `.`,
/// separated by `/`, optionally followed by `#field`. Anything else is a
/// literal, and a literal may be a secret.
pub fn secret_reference(raw: &str) -> Option<&str> {
    fn is_env_name(name: &str) -> bool {
        let mut chars = name.chars();
        matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }
    fn is_store_path(path: &str) -> bool {
        let (path, field) = match path.split_once('#') {
            Some((path, field)) => (path, Some(field)),
            None => (path, None),
        };
        path.split('/').count() >= 2
            && path.split('/').all(is_path_segment)
            && field.is_none_or(is_path_segment)
    }
    let is_reference = match raw.split_once(':') {
        Some(("env", name)) => is_env_name(name),
        Some(("secret", path)) => is_store_path(path),
        _ => false,
    };
    is_reference.then_some(raw)
}

// ---------------------------------------------------------------------------
// SecretPath — namespace-aware path value object (ADR-034 §SecretPath)
// ---------------------------------------------------------------------------

/// Namespace-aware, structured identifier for a secret location in the
/// orchestrator's configured secret backend.
///
/// Encodes `{namespace}/{mount_point}/{path}` as a validated value object.
/// Use [`SecretPath::full_path`] to get the canonical string representation.
///
/// ## Per-Tenant Namespace Routing (ADR-056 §Wave 3)
///
/// When `tenant_id` is `Some(tid)` and `!tid.is_system()`, the effective KV engine
/// mount is prefixed with `tenant-{slug}/` to route the operation into the tenant's
/// dedicated OpenBao namespace. System-tier secrets (`tenant_id` is `None` or
/// `is_system()`) continue to use the global namespace from the startup config.
///
/// Use [`SecretPath::effective_mount`] to obtain the correctly-routed engine mount
/// string when calling the secret store.
///
/// ## Built only by its constructors
///
/// The fields are private. A value is made by [`SecretPath::new`],
/// [`SecretPath::for_tenant`] or serde, which builds it as those do, and is
/// read through its accessors, so no code can move a person's or a team's
/// path outside its own prefix after construction (zaru ITEM-1484; Jeshua's
/// answer to Q-46).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "SecretPathRecord")]
pub struct SecretPath {
    /// Backend namespace (e.g. `"aegis-system"`, `"tenant-acme"`).
    namespace: String,
    /// Engine mount point (e.g. `"kv"`, `"transit"`).
    mount_point: String,
    /// Path within the mount (e.g. `"mcp-tools/gmail"`).
    path: String,
    /// Optional tenant owning this secret. When set to a non-system tenant,
    /// read/write operations are routed to the tenant's OpenBao namespace.
    tenant_id: Option<TenantId>,
}

/// A [`SecretPath`] as serde reads it (a stored binding, a queued event),
/// before its constructors build it.
#[derive(Deserialize)]
struct SecretPathRecord {
    namespace: String,
    mount_point: String,
    path: String,
    tenant_id: Option<TenantId>,
}

impl From<SecretPathRecord> for SecretPath {
    /// A tenant's record is built by [`SecretPath::for_tenant`], so its path
    /// is put back under the tenant's own prefix and its namespace is the
    /// tenant's; a record with no tenant is a system path, as
    /// [`SecretPath::new`] makes it. A well-formed record reads back unchanged.
    fn from(record: SecretPathRecord) -> Self {
        match record.tenant_id {
            Some(tenant) => SecretPath::for_tenant(tenant, record.mount_point, record.path),
            None => SecretPath::new(record.namespace, record.mount_point, record.path),
        }
    }
}

impl SecretPath {
    /// Construct a `SecretPath` without tenant routing (system / global secrets).
    pub fn new(
        namespace: impl Into<String>,
        mount_point: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            mount_point: mount_point.into(),
            path: path.into(),
            tenant_id: None,
        }
    }

    /// Construct a `SecretPath` scoped to a specific tenant (ADR-056).
    ///
    /// A person's tenant (`u-<hex>`) and a team's tenant (`t-<id>`) keep
    /// their secrets in the realm's shared mount, each under its own prefix,
    /// `users/<tenant>/` or `teams/<tenant>/`. That prefix is added here, and
    /// a `.` or `..` segment after it is encoded, so no caller can name a
    /// path outside its own tenant's (zaru ITEM-1484; Jeshua's answer to
    /// Q-46: keep the shared namespace and enforce the prefix).
    pub fn for_tenant(
        tenant_id: TenantId,
        mount_point: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        let namespace = if tenant_id.is_system() {
            "aegis-system".to_string()
        } else {
            tenant_namespace(&tenant_id)
        };
        let path: String = path.into();
        let own = if tenant_id.is_team() {
            Some(format!("teams/{}/", tenant_id.as_str()))
        } else if tenant_id.as_str().starts_with("u-") {
            Some(format!("users/{}/", tenant_id.as_str()))
        } else {
            None
        };
        // Idempotent: a stored path read back (the credential repository
        // keeps `path` as written) already carries the prefix, and every
        // caller that names a person's path today names it under the prefix,
        // so no stored path moves.
        let path = match own {
            Some(own) => {
                let rest = path.strip_prefix(own.as_str()).unwrap_or(&path);
                format!("{own}{}", confine_dot_segments(rest))
            }
            None => path,
        };
        Self {
            namespace: namespace.clone(),
            mount_point: mount_point.into(),
            path,
            tenant_id: Some(tenant_id),
        }
    }

    /// Returns the engine mount string to pass to the secret store.
    ///
    /// When the path carries a non-system tenant, the mount is prefixed with
    /// the tenant's namespace (see `tenant_namespace`): `tenant-{slug}/`
    /// for an organisation or a team, and the realm's `tenant-zaru-consumer/`
    /// for a person's tenant (`u-<hex>`).
    ///
    /// System or unscoped paths return the bare `mount_point`.
    pub fn effective_mount(&self) -> String {
        match &self.tenant_id {
            Some(tid) if !tid.is_system() => {
                format!("{}/{}", tenant_namespace(tid), self.mount_point)
            }
            _ => self.mount_point.clone(),
        }
    }

    /// Returns the fully-qualified canonical path: `namespace/mount_point/path`.
    pub fn full_path(&self) -> String {
        format!("{}/{}/{}", self.namespace, self.mount_point, self.path)
    }

    /// The backend namespace (e.g. `"aegis-system"`, `"tenant-acme"`).
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The engine mount point (e.g. `"kv"`, `"transit"`); see
    /// [`SecretPath::effective_mount`] for the mount to call the store with.
    pub fn mount_point(&self) -> &str {
        &self.mount_point
    }

    /// The path within the mount; for a person or a team it is under the
    /// tenant's own `users/<tenant>/` or `teams/<tenant>/` prefix.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The tenant owning this secret, if any.
    pub fn tenant_id(&self) -> Option<&TenantId> {
        self.tenant_id.as_ref()
    }
}

/// `rest` with each `.` and `..` segment percent-encoded: it then names a key
/// of that literal name and cannot climb out of the prefix it is put under.
fn confine_dot_segments(rest: &str) -> String {
    rest.split('/')
        .map(|seg| match seg {
            "." => "%2E",
            ".." => "%2E%2E",
            other => other,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The secret-store namespace a non-system tenant's secrets live in.
///
/// A person's tenant (`u-<hex>`, ADR-097) keeps its secrets in its realm's
/// mount, `tenant-zaru-consumer` (ADR-056: "Consumer user secrets reside in
/// `tenant-zaru-consumer/`."; ADR-125 Update): no mount is made per person,
/// and the path inside it carries the tenant and the user
/// (`users/<tenant>/<user>/...`). A team's tenant (`t-<id>`) is of the same
/// realm and keeps its secrets there too, under `teams/<tenant>/`, which
/// [`SecretPath::for_tenant`] adds. Every other tenant uses `tenant-{slug}`.
fn tenant_namespace(tenant_id: &TenantId) -> String {
    if tenant_id.as_str().starts_with("u-") || tenant_id.is_team() {
        format!("tenant-{CONSUMER_SLUG}")
    } else {
        format!("tenant-{}", tenant_id.as_str())
    }
}

impl std::fmt::Display for SecretPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.full_path())
    }
}

// ---------------------------------------------------------------------------
// AccessContext — audit metadata for every secret access (ADR-034 §AccessContext)
// ---------------------------------------------------------------------------

/// Audit metadata attached to every secret access call.
///
/// Provides the who/when/why columns required for compliance audit trails
/// (ADR-034 §Consequences → SOC 2 / HIPAA / GDPR).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessContext {
    /// Orchestrator node identifier.
    pub orchestrator_id: String,
    /// Optional: execution that triggered this access.
    pub execution_id: Option<ExecutionId>,
    /// Optional: agent on whose behalf the access is made.
    pub agent_id: Option<AgentId>,
    /// Wall-clock timestamp at which the access was initiated.
    pub requested_at: DateTime<Utc>,
}

impl AccessContext {
    /// Create an `AccessContext` for a specific agent execution.
    pub fn for_execution(
        orchestrator_id: impl Into<String>,
        execution_id: ExecutionId,
        agent_id: AgentId,
    ) -> Self {
        Self {
            orchestrator_id: orchestrator_id.into(),
            execution_id: Some(execution_id),
            agent_id: Some(agent_id),
            requested_at: Utc::now(),
        }
    }

    /// Create an `AccessContext` for orchestrator-level system access (no agent context).
    pub fn system(orchestrator_id: impl Into<String>) -> Self {
        Self {
            orchestrator_id: orchestrator_id.into(),
            execution_id: None,
            agent_id: None,
            requested_at: Utc::now(),
        }
    }
}

// ---------------------------------------------------------------------------
// DomainDynamicSecret — dynamic credential entity with TTL lifecycle
// ---------------------------------------------------------------------------

/// A short-lived credential generated by the configured dynamic secrets engine.
///
/// Carries [`SensitiveString`]-wrapped values and provides TTL lifecycle
/// methods ([`DomainDynamicSecret::is_expired`], [`DomainDynamicSecret::remaining_ttl`])
/// so callers can decide whether to renew before use.
///
/// See ADR-034 §Dynamic Secrets and AGENTS.md §BC-11.
#[derive(Debug, Clone)]
pub struct DomainDynamicSecret {
    /// Backend lease identifier (used for renewal and revocation).
    pub lease_id: String,
    /// Credential key-value pairs (e.g. `"username"` / `"password"`).
    /// Values are wrapped in [`SensitiveString`] to prevent accidental logging.
    pub values: HashMap<String, SensitiveString>,
    /// Duration granted by the secret backend for this lease.
    pub lease_duration: Duration,
    /// Whether the lease is eligible for renewal.
    pub renewable: bool,
    /// Monotonic clock time at which this secret was created locally.
    pub created_at: Instant,
}

// ---------------------------------------------------------------------------
// SecretStore Port + Error
// ---------------------------------------------------------------------------

/// Errors for Secrets & Identity operations (BC-11).
#[derive(Debug, Error)]
pub enum SecretsError {
    #[error("Secret not found: {path}")]
    SecretNotFound { path: String },

    #[error("Secret store connection error: {0}")]
    ConnectionError(String),

    #[error("Invalid secret path: {0}")]
    InvalidPath(String),

    #[error("Invalid configuration: {0}")]
    ConfigError(String),

    #[error("Dynamic secret error: {0}")]
    DynamicSecretError(String),

    #[error("Transit operation error: {0}")]
    TransitError(String),

    #[error("Credential resolution error: {0}")]
    CredentialResolutionError(String),
}

/// How many single Transit decrypts [`SecretStore::transit_decrypt_batch`]'s
/// default keeps in flight at once.
pub const TRANSIT_DECRYPT_CONCURRENCY: usize = 8;

/// A KV secret as one version of it stands: its fields and that version's
/// number.
#[derive(Debug, Clone)]
pub struct VersionedSecret {
    pub values: HashMap<String, SensitiveString>,
    /// The KV v2 version the fields were read at.
    pub version: u64,
}

/// Domain/application-owned secret storage abstraction (ADR-034).
///
/// Implementations in infrastructure map these calls to concrete backends
/// such as a vault adapter or in-memory test doubles.
#[async_trait]
pub trait SecretStore: Send + Sync {
    async fn read(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<HashMap<String, SensitiveString>, SecretsError>;

    async fn write(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
    ) -> Result<(), SecretsError>;

    async fn generate_dynamic(
        &self,
        engine: &str,
        role: &str,
    ) -> Result<DomainDynamicSecret, SecretsError>;

    async fn renew_lease(
        &self,
        lease_id: &str,
        increment: Duration,
    ) -> Result<Duration, SecretsError>;

    async fn revoke_lease(&self, lease_id: &str) -> Result<(), SecretsError>;

    async fn transit_sign(&self, key_name: &str, data: &[u8]) -> Result<String, SecretsError>;

    async fn transit_verify(
        &self,
        key_name: &str,
        data: &[u8],
        signature: &str,
    ) -> Result<bool, SecretsError>;

    async fn transit_encrypt(
        &self,
        key_name: &str,
        plaintext: &[u8],
    ) -> Result<String, SecretsError>;

    async fn transit_decrypt(
        &self,
        key_name: &str,
        ciphertext: &str,
    ) -> Result<Vec<u8>, SecretsError>;

    /// Decrypt several ciphertexts sealed under one Transit key, answered in
    /// their order; one that fails fails the whole call.
    ///
    /// A store that can open them in one round trip overrides this (the
    /// production `OpenBaoSecretStore` sends Transit's `batch_input`). The
    /// default opens them [`TRANSIT_DECRYPT_CONCURRENCY`] at a time through
    /// [`SecretStore::transit_decrypt`], so no caller has to open a list one
    /// by one.
    async fn transit_decrypt_batch(
        &self,
        key_name: &str,
        ciphertexts: &[String],
    ) -> Result<Vec<Vec<u8>>, SecretsError> {
        let mut opened = Vec::with_capacity(ciphertexts.len());
        for chunk in ciphertexts.chunks(TRANSIT_DECRYPT_CONCURRENCY) {
            let mut in_flight = Vec::with_capacity(chunk.len());
            for ciphertext in chunk {
                in_flight.push(self.transit_decrypt(key_name, ciphertext));
            }
            opened.extend(futures::future::try_join_all(in_flight).await?);
        }
        Ok(opened)
    }

    /// Create an OpenBao namespace for tenant isolation (ADR-056).
    ///
    /// Default implementation is a no-op (test/dev stores do not model namespaces).
    /// The production `OpenBaoSecretStore` overrides this to POST to `/v1/sys/namespaces/{name}`.
    async fn create_namespace(&self, name: &str) -> Result<(), SecretsError> {
        let _ = name;
        Ok(())
    }

    /// Delete an OpenBao namespace (rollback / deprovisioning).
    ///
    /// Default implementation is a no-op.
    async fn delete_namespace(&self, name: &str) -> Result<(), SecretsError> {
        let _ = name;
        Ok(())
    }

    /// Delete the secret at `engine/path` from the KV store: with every
    /// version and its metadata, so it is neither read nor listed. A secret
    /// that is not there is already deleted.
    ///
    /// The default refuses, so a store that cannot delete never answers a
    /// delete it did not make. The production `OpenBaoSecretStore` and the
    /// in-memory stores override it.
    async fn delete(&self, engine: &str, path: &str) -> Result<(), SecretsError> {
        let _ = (engine, path);
        Err(SecretsError::ConfigError(
            "this secret store does not delete secrets".to_string(),
        ))
    }

    /// The current version of the secret at `engine/path`, with its KV v2
    /// version number, read in one request so the two always agree.
    ///
    /// The default refuses, so a store that keeps no versions never answers
    /// one it made up. The production `OpenBaoSecretStore` and the
    /// in-memory `TestSecretStore` override it.
    async fn read_versioned(
        &self,
        engine: &str,
        path: &str,
    ) -> Result<VersionedSecret, SecretsError> {
        let _ = (engine, path);
        Err(SecretsError::ConfigError(
            "this secret store does not read versions".to_string(),
        ))
    }

    /// Write `secret` at `engine/path` only if its KV v2 version is still
    /// `version`, the one [`SecretStore::read_versioned`] answered (0: only
    /// if nothing is there). False, and nothing written, when it is not: a
    /// writer in another process came first.
    ///
    /// The default refuses, as [`SecretStore::read_versioned`]'s does.
    async fn write_if_version(
        &self,
        engine: &str,
        path: &str,
        secret: HashMap<String, SensitiveString>,
        version: u64,
    ) -> Result<bool, SecretsError> {
        let _ = (engine, path, secret, version);
        Err(SecretsError::ConfigError(
            "this secret store does not write by version".to_string(),
        ))
    }

    /// The paths directly under `prefix` in the KV v2 engine `engine`, as
    /// OpenBao's KV v2 metadata `LIST` answers them (AEGIS ADR-150 V8): each
    /// is `prefix` (with a trailing `/` added when it is not empty and has
    /// none) followed by one key, a key ending in `/` being a folder; sorted,
    /// no value and no field name. A prefix nothing is under answers an
    /// empty list.
    ///
    /// The default lists nothing and refuses, so a store that cannot list is
    /// never read as an empty one. The production `OpenBaoSecretStore` and
    /// the in-memory stores override it.
    async fn list(&self, engine: &str, prefix: &str) -> Result<Vec<String>, SecretsError> {
        let _ = (engine, prefix);
        Err(SecretsError::ConfigError(
            "this secret store does not list paths".to_string(),
        ))
    }
}

/// `prefix` as the folder a KV v2 `LIST` names: empty, or ending in `/`.
pub fn kv_list_folder(prefix: &str) -> String {
    if prefix.is_empty() || prefix.ends_with('/') {
        prefix.to_string()
    } else {
        format!("{prefix}/")
    }
}

/// The answer of a KV v2 `LIST` of `prefix` over a store holding `paths`
/// (each a path within one engine), as [`SecretStore::list`] gives it: the
/// folder followed by each key one level under it, a deeper path given as
/// its first folder (ending in `/`), each once, sorted. In-memory stores
/// list their maps with it.
pub fn kv_list_level<'a>(paths: impl IntoIterator<Item = &'a str>, prefix: &str) -> Vec<String> {
    let folder = kv_list_folder(prefix);
    let mut listed: Vec<String> = paths
        .into_iter()
        .filter_map(|path| path.strip_prefix(folder.as_str()))
        .filter(|rest| !rest.is_empty())
        .map(|rest| match rest.find('/') {
            Some(slash) => format!("{folder}{}", &rest[..=slash]),
            None => format!("{folder}{rest}"),
        })
        .collect();
    listed.sort();
    listed.dedup();
    listed
}

impl DomainDynamicSecret {
    /// Returns `true` if the lease TTL has elapsed since `created_at`.
    pub fn is_expired(&self) -> bool {
        self.created_at.elapsed() >= self.lease_duration
    }

    /// Returns the remaining TTL, saturating at [`Duration::ZERO`] if already expired.
    pub fn remaining_ttl(&self) -> Duration {
        let elapsed = self.created_at.elapsed();
        self.lease_duration.saturating_sub(elapsed)
    }
}

#[cfg(test)]
mod tests {

    /// `RedactedUrl` holds no user info however it is made (from a raw URL,
    /// from a `SensitiveUrl`, read back through serde), in every URL form,
    /// and keeps the address.
    #[test]
    fn redacted_url_never_holds_user_info() {
        let cases = [
            (
                "https://u:Mk7pw@git.example.invalid/o/r.git",
                "https://git.example.invalid/o/r.git",
            ),
            (
                "https://Mk7tok@git.example.invalid/o/r.git",
                "https://git.example.invalid/o/r.git",
            ),
            (
                "http://u:Mk7pw@127.0.0.1:8080/r.git",
                "http://127.0.0.1:8080/r.git",
            ),
            ("git@github.com:o/r.git", "github.com:o/r.git"),
            (
                "https://git.example.invalid/o/r.git",
                "https://git.example.invalid/o/r.git",
            ),
        ];
        for (raw, expected) in cases {
            let made = RedactedUrl::new(raw);
            let from_sensitive = RedactedUrl::from(&SensitiveUrl::new(raw));
            let read_back: RedactedUrl =
                serde_json::from_str(&serde_json::to_string(raw).unwrap()).unwrap();
            for (how, value) in [
                ("new", &made),
                ("from", &from_sensitive),
                ("serde", &read_back),
            ] {
                assert_eq!(value.as_str(), expected, "{how}: {raw}");
                let shown = format!(
                    "{value} {value:?} {}",
                    serde_json::to_string(value).unwrap()
                );
                assert!(
                    !shown.contains("Mk7"),
                    "{how}: user info survived for {raw}"
                );
            }
        }
    }
    use super::*;

    // ── The redacted view ────────────────────────────────────────────────────

    /// An address with an '@' behind a '?', a '#' or a '\' can be read as
    /// naming two hosts: a published record holds none of it. An '@' in the
    /// path is kept.
    #[test]
    fn redacted_url_keeps_no_address_that_names_two_hosts() {
        const KEPT: &str = "https://git.example.invalid/o/r@v1.git?ref=main";
        for (raw, expected) in [
            ("https://Mk7?x@h.example/o/r.git", UNPARSEABLE_URL),
            ("https://Mk7#x@h.example/o/r.git", UNPARSEABLE_URL),
            ("https://Mk7\\x@h.example/o/r.git", UNPARSEABLE_URL),
            ("git@h.example:o/r.git?x=y@Mk7", UNPARSEABLE_URL),
            (KEPT, KEPT),
        ] {
            let read_back: RedactedUrl =
                serde_json::from_str(&serde_json::to_string(raw).unwrap()).unwrap();
            assert_eq!(RedactedUrl::new(raw).as_str(), expected, "new: {raw}");
            assert_eq!(read_back.as_str(), expected, "serde: {raw}");
        }
    }

    /// In an address with a scheme, a host without a dot before an '@' in the
    /// path can be a part of the user info, and so can the path itself where
    /// a web address has no host.
    #[test]
    fn redacted_url_keeps_nothing_when_the_host_can_be_user_info() {
        for raw in [
            "https://Mk7/x@h.example/o/r.git",
            "https://u:Mk7/x@h.example/o/r.git",
            "https:///Mk7@h.example/o/r.git",
            "HTTP:///u:Mk7@h.example/o/r.git",
            "https://:443/Mk7@h.example/o/r.git",
        ] {
            assert_eq!(RedactedUrl::new(raw).as_str(), UNPARSEABLE_URL, "{raw}");
        }
        let plain = "file:///srv/o/r@v1.git";
        assert_eq!(RedactedUrl::new(plain).as_str(), plain);
    }

    /// An SSH address has no query and no fragment, so what looks like one is
    /// not shown.
    #[test]
    fn redacted_url_keeps_the_host_and_the_path_of_an_ssh_address() {
        for raw in [
            "git@h.example:o/r.git",
            "git@h.example:o/r.git?token=Mk7",
            "git@h.example:o/r.git?any=Mk7",
            "git@h.example:o/r.git#Mk7",
        ] {
            let made = RedactedUrl::new(raw);
            assert_eq!(made.as_str(), "h.example:o/r.git", "{raw}");
        }
    }

    /// A log line holds none of an address that a published record holds
    /// nothing of.
    #[test]
    fn redact_url_shows_no_address_that_names_two_hosts() {
        for raw in [
            "https://Mk7?x@h.example/o/r.git",
            "https://Mk7#x@h.example/o/r.git",
            "https://Mk7\\x@h.example/o/r.git",
            "https://Mk7/x@h.example/o/r.git",
            "postgres://u:1/Mk7@db.internal/aegis",
            "Mk7:1?x@db.internal:5432",
            "u:1/Mk7@db.internal:5432",
        ] {
            assert_eq!(redact_url(raw), UNPARSEABLE_URL, "{raw}");
            let logged = SensitiveUrl::new(raw).to_string();
            assert_eq!(logged, UNPARSEABLE_URL, "{raw}");
        }
        for raw in [
            "https://h.example/o/r@v1.git?ref=main",
            "postgres://db.internal:5432/aegis?sslmode=require",
            "http://localhost:8888/a/b",
        ] {
            assert_eq!(redact_url(raw), raw);
        }
    }

    /// A value of a secret type is shown as its reference when it is one and
    /// never as a literal, wherever it sits: a field, an option, a list or a
    /// map. The decision is made by the type, so a field of a secret type
    /// added later is covered without being named anywhere.
    #[test]
    fn redacted_view_shows_references_and_no_literal_of_any_secret_type() {
        #[derive(Serialize)]
        struct Inner {
            token: SensitiveString,
            key: SensitiveBytes,
        }
        #[derive(Serialize)]
        struct Holder {
            plain: SensitiveString,
            optional: Option<SensitiveString>,
            listed: Vec<SensitiveString>,
            mapped: std::collections::BTreeMap<String, SensitiveString>,
            nested: Inner,
            url: SensitiveUrl,
            url_reference: SensitiveUrl,
            env_reference: SensitiveString,
            store_reference: SensitiveString,
            not_a_reference: SensitiveString,
            name: String,
        }
        let holder = Holder {
            plain: SensitiveString::new("Mk9-plain"),
            optional: Some(SensitiveString::new("Mk9-optional")),
            listed: vec![SensitiveString::new("Mk9-listed")],
            mapped: [("k".to_string(), SensitiveString::new("Mk9-mapped"))]
                .into_iter()
                .collect(),
            nested: Inner {
                token: SensitiveString::new("Mk9-nested"),
                key: SensitiveBytes::new(b"Mk9-bytes".to_vec()),
            },
            url: SensitiveUrl::new("https://u:Mk9-url@db.example.invalid/x?token=Mk9-query"),
            url_reference: SensitiveUrl::new("env:DATABASE_URL"),
            env_reference: SensitiveString::new("env:STRIPE_SECRET_KEY"),
            store_reference: SensitiveString::new("secret:aegis-system/kv/stripe#key"),
            not_a_reference: SensitiveString::new("env:Mk9 has spaces"),
            name: "kept".to_string(),
        };

        let shown = to_redacted_json(&holder).expect("serialises");
        let text = shown.to_string();
        assert!(
            !text.contains("Mk9"),
            "the redacted view holds a literal secret: {text}"
        );
        assert_eq!(shown["plain"], "[REDACTED]");
        assert_eq!(shown["mapped"]["k"], "[REDACTED]");
        assert_eq!(shown["nested"]["key"], "[REDACTED]");
        assert_eq!(
            shown["url"],
            "https://[REDACTED]@db.example.invalid/x?token=[REDACTED]"
        );
        assert_eq!(shown["url_reference"], "env:DATABASE_URL");
        assert_eq!(shown["env_reference"], "env:STRIPE_SECRET_KEY");
        assert_eq!(
            shown["store_reference"],
            "secret:aegis-system/kv/stripe#key"
        );
        assert_eq!(shown["name"], "kept");

        // The ordinary form is unchanged: a configuration file written back
        // still holds its values.
        let ordinary = serde_json::to_value(&holder)
            .expect("serialises")
            .to_string();
        assert!(
            ordinary.contains("Mk9-plain") && ordinary.contains("Mk9-url"),
            "the ordinary form lost a value"
        );
    }

    // ── SensitiveString ──────────────────────────────────────────────────────

    #[test]
    fn sensitive_string_redacts_in_debug() {
        let s = SensitiveString::new("super-secret-api-key");
        assert_eq!(format!("{s:?}"), "[REDACTED]");
    }

    #[test]
    fn sensitive_string_expose_returns_value() {
        let s = SensitiveString::new("my-token");
        assert_eq!(s.expose(), "my-token");
    }

    #[test]
    fn sensitive_string_expose_owned_consumes() {
        let s = SensitiveString::new("token-xyz");
        assert_eq!(s.expose_owned(), "token-xyz");
    }

    #[test]
    fn sensitive_string_equality_compares_by_value() {
        let a = SensitiveString::new("token-abc");
        let b = SensitiveString::new("token-abc");
        let c = SensitiveString::new("token-xyz");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, SensitiveString::new("token-ab"));
        assert_ne!(a, SensitiveString::new("token-abcd"));
    }

    #[test]
    fn sensitive_string_matches_only_the_exact_value() {
        let s = SensitiveString::new("token-abc");
        assert!(s.matches("token-abc"));
        for wrong in ["token-abd", "token-ab", "token-abcd", "", "TOKEN-ABC"] {
            assert!(!s.matches(wrong), "matched {wrong:?}");
        }
        assert!(SensitiveString::new("").matches(""));
    }

    /// The serialised form is the bare string, byte for byte, in both
    /// directions. The fixture was the output of the derived newtype
    /// serialisation before `#[serde(transparent)]` was written down.
    #[test]
    fn sensitive_string_serialises_as_the_bare_string() {
        const FIXTURE: &str = r#"{"k":"Mk7-sensitive-string-marker"}"#;
        #[derive(Serialize, Deserialize)]
        struct Holder {
            k: SensitiveString,
        }
        let held: Holder = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(held.k.expose(), "Mk7-sensitive-string-marker");
        assert_eq!(serde_json::to_string(&held).unwrap(), FIXTURE);
        let from: SensitiveString = String::from("a").into();
        assert_eq!(from, "a".into());
    }

    // ── SensitiveBytes ───────────────────────────────────────────────────────

    #[test]
    fn sensitive_bytes_redacts_in_debug_and_keeps_its_bytes() {
        let key = SensitiveBytes::new(b"Mk7-sensitive-bytes-marker".to_vec());
        assert_eq!(format!("{key:?}"), "[REDACTED]");
        assert_eq!(key.expose(), b"Mk7-sensitive-bytes-marker");
        assert_eq!(
            key,
            SensitiveBytes::from(b"Mk7-sensitive-bytes-marker".to_vec())
        );
        assert_ne!(
            key,
            SensitiveBytes::new(b"Mk7-sensitive-bytes-marke".to_vec())
        );
    }

    #[test]
    fn sensitive_bytes_serialises_as_a_byte_vector() {
        let key = SensitiveBytes::new(vec![1u8, 2, 255]);
        let json = serde_json::to_string(&key).unwrap();
        assert_eq!(json, serde_json::to_string(&vec![1u8, 2, 255]).unwrap());
        assert_eq!(serde_json::from_str::<SensitiveBytes>(&json).unwrap(), key);
    }

    // ── SensitiveUrl ─────────────────────────────────────────────────────────

    /// Marker password: any appearance of it, raw or percent-encoded, in a
    /// rendered URL is a leaked credential.
    const MARKER: &str = "Mk7-redaction-marker";

    /// Assert that neither `Display` nor `Debug` of `raw` carries the marker
    /// (raw or percent-encoded) or the extra `forbidden` fragments, and that
    /// both carry every `kept` fragment. Collects every failure before
    /// panicking so one run reports all of them.
    fn assert_rendered(raw: &str, forbidden: &[&str], kept: &[&str]) -> Vec<String> {
        let url = SensitiveUrl::new(raw);
        let mut failures = Vec::new();
        for (how, text) in [("Display", format!("{url}")), ("Debug", format!("{url:?}"))] {
            for bad in std::iter::once(&MARKER).chain(forbidden.iter()) {
                if text.contains(bad) {
                    failures.push(format!("{how} of {raw:?} carries {bad:?}: {text}"));
                }
            }
            for good in kept {
                if !text.contains(good) {
                    failures.push(format!("{how} of {raw:?} lost {good:?}: {text}"));
                }
            }
        }
        failures
    }

    #[test]
    fn sensitive_url_display_and_debug_never_carry_the_credential() {
        let cases: Vec<(String, Vec<&str>, Vec<&str>)> = vec![
            // Plain password in user info.
            (
                format!("postgres://aegis:{MARKER}@db.internal:5432/aegis"),
                vec![],
                vec!["postgres://", "db.internal:5432", "/aegis"],
            ),
            // Percent-encoded password containing `@` and `:`.
            (
                format!("postgres://aegis:p%40ss%3A{MARKER}@db.internal:5432/aegis"),
                vec!["p%40ss", "p@ss"],
                vec!["db.internal:5432", "/aegis"],
            ),
            // Raw `@` and `:` inside the password: the last `@` ends user info.
            (
                format!("postgres://aegis:p@ss:{MARKER}@db.internal:5432/aegis"),
                vec!["p@ss", "p%40ss"],
                vec!["db.internal:5432", "/aegis"],
            ),
            // IPv6 host.
            (
                format!("postgres://aegis:{MARKER}@[::1]:5432/aegis"),
                vec![],
                vec!["[::1]:5432", "/aegis"],
            ),
            // A token carried as the user name, with no password.
            (
                format!("https://{MARKER}@git.example.com/org/repo.git"),
                vec![],
                vec!["git.example.com", "/org/repo.git"],
            ),
            // A secret in the query string; the harmless parameter survives.
            (
                format!("postgres://db.internal:5432/aegis?sslmode=require&password={MARKER}"),
                vec![],
                vec!["db.internal:5432", "sslmode=require"],
            ),
            // No scheme: `user:password@host:port`.
            (
                format!("aegis:{MARKER}@db.internal:5432"),
                vec![],
                vec!["db.internal:5432"],
            ),
        ];
        let mut failures = Vec::new();
        for (raw, forbidden, kept) in &cases {
            failures.extend(assert_rendered(raw, forbidden, kept));
        }
        assert!(
            failures.is_empty(),
            "SensitiveUrl rendered a credential or lost the address:\n{}",
            failures.join("\n")
        );
    }

    #[test]
    fn sensitive_url_keeps_a_url_that_carries_no_credential() {
        let mut failures = Vec::new();
        for (raw, expected) in [
            (
                "postgres://db.internal:5432/aegis",
                "postgres://db.internal:5432/aegis",
            ),
            ("http://[::1]:50056", "http://[::1]:50056/"),
            (
                "https://example.com/page?q=hello",
                "https://example.com/page?q=hello",
            ),
            ("127.0.0.1:7233", "127.0.0.1:7233"),
            ("temporal:7233", "temporal:7233"),
        ] {
            let url = SensitiveUrl::new(raw);
            let display = format!("{url}");
            if display != expected {
                failures.push(format!(
                    "Display of {raw:?} is {display:?}, expected {expected:?}"
                ));
            }
            let debug = format!("{url:?}");
            let expected_debug = format!("SensitiveUrl({expected:?})");
            if debug != expected_debug {
                failures.push(format!(
                    "Debug of {raw:?} is {debug}, expected {expected_debug}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn sensitive_url_refuses_to_render_what_it_cannot_parse() {
        let url = SensitiveUrl::new(format!("not a url {MARKER}"));
        assert_eq!(format!("{url}"), "[unparseable-url]");
        assert!(!format!("{url:?}").contains(MARKER));
    }

    #[test]
    fn sensitive_url_expose_and_serde_keep_the_raw_value() {
        let raw = format!("postgres://aegis:{MARKER}@db.internal:5432/aegis");
        let url = SensitiveUrl::new(raw.clone());
        assert_eq!(url.expose(), raw);
        let json = serde_json::to_string(&url).unwrap();
        assert_eq!(json, serde_json::to_string(&raw).unwrap());
        let back: SensitiveUrl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, url);
    }

    // ── SecretPath ───────────────────────────────────────────────────────────

    #[test]
    fn secret_path_full_path() {
        let path = SecretPath::new("aegis-system", "kv", "mcp-tools/gmail");
        assert_eq!(path.full_path(), "aegis-system/kv/mcp-tools/gmail");
        assert_eq!(format!("{path}"), "aegis-system/kv/mcp-tools/gmail");
    }

    // ── DomainDynamicSecret ──────────────────────────────────────────────────

    #[test]
    fn domain_dynamic_secret_is_expired_after_ttl() {
        let secret = DomainDynamicSecret {
            lease_id: "lease-001".to_string(),
            values: HashMap::new(),
            lease_duration: Duration::from_millis(1),
            renewable: false,
            created_at: Instant::now(),
        };
        std::thread::sleep(Duration::from_millis(5));
        assert!(secret.is_expired());
        assert_eq!(secret.remaining_ttl(), Duration::ZERO);
    }

    #[test]
    fn domain_dynamic_secret_not_expired_when_fresh() {
        let secret = DomainDynamicSecret {
            lease_id: "lease-002".to_string(),
            values: HashMap::new(),
            lease_duration: Duration::from_secs(300),
            renewable: true,
            created_at: Instant::now(),
        };
        assert!(!secret.is_expired());
        assert!(secret.remaining_ttl() > Duration::ZERO);
    }

    #[cfg(test)]
    mod team_namespace_tests {
        use super::*;

        /// A team's secrets live in its realm's mount under its own prefix,
        /// which the orchestrator's policy grants (`teams/*`); a path it names
        /// cannot leave that prefix by construction.
        #[test]
        fn a_teams_secret_is_under_its_own_prefix_in_the_realm_mount() {
            let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
            let p = SecretPath::for_tenant(team, "kv", "host-states/api");
            assert_eq!(p.effective_mount(), "tenant-zaru-consumer/kv");
            assert_eq!(
                p.path,
                "teams/t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d/host-states/api"
            );
            let again = SecretPath::for_tenant(
                TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap(),
                "kv",
                p.path.clone(),
            );
            assert_eq!(
                again.path, p.path,
                "a stored path read back is not prefixed twice"
            );
            let person = TenantId::new("u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6").unwrap();
            let q =
                SecretPath::for_tenant(person, "kv", "users/u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6/x");
            assert_eq!(q.path, "users/u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6/x");
        }

        /// A person's secrets live under their own `users/<tenant>/`, added
        /// here as a team's `teams/<tenant>/` is (zaru ITEM-1484, Q-46): a
        /// path that omits it, or names another person's, stays inside it.
        #[test]
        fn a_persons_path_cannot_leave_its_own_prefix() {
            let alice = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
            let bob = "u-0b6c2f4e9a1d4c7e8f3a2b1c0d9e8f7a";
            let p = SecretPath::for_tenant(TenantId::new(alice).unwrap(), "kv", "secrets/x");
            assert_eq!(p.effective_mount(), "tenant-zaru-consumer/kv");
            assert_eq!(p.path, format!("users/{alice}/secrets/x"));
            let cross = SecretPath::for_tenant(
                TenantId::new(alice).unwrap(),
                "kv",
                format!("users/{bob}/credentials/c"),
            );
            assert!(
                cross.path.starts_with(&format!("users/{alice}/")),
                "a person's path named another person's: {}",
                cross.path
            );
            assert_ne!(cross.path, format!("users/{bob}/credentials/c"));
        }

        /// A team's path that names another team's stays inside its own.
        #[test]
        fn a_teams_path_cannot_name_another_teams() {
            let a = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
            let b = "t-0b6c2f4e-9a1d-4c7e-8f3a-2b1c0d9e8f7a";
            let p = SecretPath::for_tenant(TenantId::new(a).unwrap(), "kv", format!("teams/{b}/x"));
            assert!(p.path.starts_with(&format!("teams/{a}/")), "{}", p.path);
        }

        /// A `.` or `..` segment cannot climb out of the prefix, for a person
        /// or a team (as `registry_secret_location` already refuses them).
        #[test]
        fn a_dot_segment_cannot_climb_out_of_the_prefix() {
            let alice = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
            let team = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
            for (tenant, own, rel) in [
                (
                    alice,
                    format!("users/{alice}/"),
                    format!("users/{alice}/../u-other/x"),
                ),
                (
                    alice,
                    format!("users/{alice}/"),
                    "../../teams/t-other/x".to_string(),
                ),
                (team, format!("teams/{team}/"), "../t-other/./x".to_string()),
            ] {
                let p = SecretPath::for_tenant(TenantId::new(tenant).unwrap(), "kv", rel.clone());
                assert!(p.path.starts_with(&own), "{rel} -> {}", p.path);
                assert!(
                    !p.path.split('/').any(|s| s == ".." || s == "."),
                    "{rel} kept a dot segment: {}",
                    p.path
                );
            }
        }

        /// No public way to obtain a `SecretPath` yields a person's or a
        /// team's path outside its own prefix: a value read back through
        /// serde (a stored binding, a queued event) is built as `for_tenant`
        /// builds it, so a record naming another person's or team's path, or
        /// climbing out with `..`, stays inside the tenant's own prefix
        /// (zaru ITEM-1484 follow-up: the fields are private, the
        /// constructors are the only way in).
        #[test]
        fn a_deserialized_path_cannot_leave_its_tenants_prefix() {
            let alice = "u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6";
            let bob = "u-0b6c2f4e9a1d4c7e8f3a2b1c0d9e8f7a";
            let team = "t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d";
            for (tenant, own, path) in [
                (
                    alice,
                    format!("users/{alice}/"),
                    format!("users/{bob}/credentials/c"),
                ),
                (
                    alice,
                    format!("users/{alice}/"),
                    format!("users/{alice}/../{bob}/c"),
                ),
                (
                    team,
                    format!("teams/{team}/"),
                    "teams/t-other/x".to_string(),
                ),
            ] {
                let record = serde_json::json!({
                    "namespace": "tenant-zaru-consumer",
                    "mount_point": "kv",
                    "path": path,
                    "tenant_id": tenant,
                });
                let p: SecretPath = serde_json::from_value(record).unwrap();
                let full = p.full_path();
                let inner = full
                    .strip_prefix("tenant-zaru-consumer/kv/")
                    .unwrap_or_else(|| panic!("{path} left the realm mount: {full}"));
                assert!(inner.starts_with(&own), "{path} -> {full}");
                assert!(
                    !inner.split('/').any(|s| s == ".." || s == "."),
                    "{path} kept a dot segment: {full}"
                );
            }
        }

        /// A well-formed path survives a serde round trip unchanged, so a
        /// stored binding reads back as it was written.
        #[test]
        fn a_well_formed_path_round_trips_through_serde() {
            let alice = TenantId::new("u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6").unwrap();
            for p in [
                SecretPath::for_tenant(alice, "kv", "credentials/c"),
                SecretPath::new("aegis-system", "kv", "openai/key"),
            ] {
                let back: SecretPath =
                    serde_json::from_value(serde_json::to_value(&p).unwrap()).unwrap();
                assert_eq!(back, p);
            }
        }
    }
}

#[cfg(test)]
#[path = "secrets_policy_tests.rs"]
mod policy_tests;
