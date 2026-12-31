// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! A person's, team's, or tenant's own remote MCP server (AEGIS ADR-137 R1–R2,
//! ADR-158 R14–R15). The binding is a row of `credential_bindings`. The secret
//! is OpenBao field `value`. The template is metadata, not a secret.

use crate::domain::credential::{
    CredentialBindingId, CredentialStatus, CredentialType, UserCredentialBinding,
};
use crate::domain::node_config::RemoteServer;
use crate::domain::secrets::SensitiveString;
use crate::domain::shared_kernel::TenantId;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// What the orchestrator asks the gateway to list before it stores a server.
#[derive(Debug, Clone)]
pub struct OwnMcpListRequest {
    pub server: String,
    pub server_url: String,
    pub headers: Vec<(String, String)>,
}

/// A listing that did not yield tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnMcpListFailure {
    Refused { code: String, text: String },
    Unreachable,
}

/// One tool an own server lists: its name as the platform calls it
/// (`<server>.<tool>`) and the server's description of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnMcpTool {
    pub name: String,
    pub description: String,
}

/// Lists one own server's tools through the SEAL gateway (ADR-137 R7).
/// The gateway dials `server_url` and sends `headers`. It does not read
/// OpenBao.
#[async_trait]
pub trait OwnMcpListing: Send + Sync {
    async fn list_own_server(
        &self,
        request: &OwnMcpListRequest,
    ) -> Result<Vec<OwnMcpTool>, OwnMcpListFailure>;
}

/// Which act an own server's listing serves. Each refusal sentence opens
/// with what was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnMcpStage {
    /// `POST /v1/credentials/mcp-servers`: nothing is stored.
    Store,
    /// `POST /v1/credentials/{id}/rotate`: the stored token or secret is
    /// kept.
    Replace,
    /// `PATCH /v1/credentials/{id}`: the stored settings are kept.
    Edit,
    /// `GET /v1/credentials/{id}/tools`: nothing is listed.
    List,
}

impl OwnMcpStage {
    /// The opening of every refusal sentence of this stage.
    pub fn lead(&self) -> &'static str {
        match self {
            Self::Store => "The server was not stored",
            Self::Replace => "The credential was not replaced",
            Self::Edit => "The server's settings were not saved",
            Self::List => "The server's tools were not listed",
        }
    }
}

/// What `POST /v1/credentials/mcp-servers` refuses before anything is stored
/// or dialled. The sentence is the one a person reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnMcpRefusal {
    /// 422 with [`Self::sentence`].
    Unprocessable(String),
    /// The gateway refused the server's listing with an ADR-137 R6 `code`
    /// (`CREDENTIAL_REJECTED`, `RATE_LIMIT_EXCEEDED`, ...): 422 with the
    /// sentence and the code, which the vault and chat keep
    /// (own-servers-antifragile (c)).
    ListingRefused { sentence: String, code: String },
    /// 403. Nothing is stored.
    Forbidden,
    /// The gateway could not be reached. 502. Nothing is stored.
    GatewayUnreachable(OwnMcpStage),
    /// No such binding, or one the caller may not reach: answered exactly
    /// as the other by-id routes answer a binding that does not exist.
    NotFound,
    /// The binding store or the secret store could not be read or
    /// written. 503. Nothing changed.
    Unavailable,
    /// The server was changed or deleted while this change of it was made. 409
    /// `changed_meanwhile`. The other change stands.
    ChangedMeanwhile,
    /// The person's tier holds no more credentials (ADR-078 SD5): 403
    /// `tier_limit` with the sentence. Nothing is stored or dialled.
    TierLimit(String),
}

impl OwnMcpRefusal {
    pub fn sentence(&self) -> String {
        match self {
            Self::Unprocessable(sentence)
            | Self::ListingRefused { sentence, .. }
            | Self::TierLimit(sentence) => sentence.clone(),
            Self::Forbidden => FORBIDDEN.to_string(),
            Self::GatewayUnreachable(stage) => gateway_unreachable(*stage),
            Self::NotFound => NOT_FOUND.to_string(),
            Self::Unavailable => UNAVAILABLE.to_string(),
            Self::ChangedMeanwhile => CHANGED_MEANWHILE.to_string(),
        }
    }

    /// The refusal of a stored server's credential when it is used, which
    /// names the server and where its person changes it.
    pub fn of_stored_server(self, label: &str, family: &str) -> Self {
        match self {
            Self::Unprocessable(sentence) => Self::Unprocessable(format!(
                "The server '{label}' ({family}) was not called: {sentence} Change it on the server's page in the Vault."
            )),
            other => other,
        }
    }
}

impl std::fmt::Display for OwnMcpRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.sentence())
    }
}

impl std::error::Error for OwnMcpRefusal {}

pub const FORBIDDEN: &str = "Only a tenant administrator, or an administrator of that team, can add a server for a team or a tenant.";

pub const NOT_FOUND: &str = "Credential binding not found";

pub const UNAVAILABLE: &str = "The vault could not be read right now. Try again in a moment.";

/// A change of a credential that lost to another one.
pub const CHANGED_MEANWHILE: &str =
    "This credential was changed or deleted meanwhile. Look at it again before you change it.";

/// An edit of a binding that is not an own MCP server.
pub const NOT_AN_OWN_SERVER: &str =
    "This credential is not an MCP server of your own; only an MCP server's settings are edited here.";

/// A team's server moved out of the team, with its credential, by someone
/// other than the person who added it, or by that person once they no longer
/// administer the team.
pub const ONLY_ITS_OWNER_MOVES_IT_OUT: &str =
    "Only the person who added this server can move it out of the team, and only while they administer that team.";

/// A server moved into or out of a team that is suspended.
pub const TEAM_SUSPENDED: &str =
    "This team is suspended; a server is moved into or out of it once it is active again.";

/// A template put on a server whose stored credential is a token, with no
/// secret JSON sent beside it.
pub const TEMPLATE_NEEDS_SECRET: &str =
    "The secret must be a JSON object holding the keys the template places; paste it with the template.";

pub fn gateway_unreachable(stage: OwnMcpStage) -> String {
    format!(
        "{}: the platform could not reach its gateway to list the server's tools.",
        stage.lead()
    )
}

pub const EMPTY_TOKEN: &str =
    "Paste the token the server gave you; a server that needs no token cannot be added yet.";

/// The most headers and query parameters a template places. Known servers ask
/// for one to four.
pub const MAX_PLACEMENTS: usize = 16;

/// The longest name of a placement, in bytes.
pub const MAX_PLACEMENT_NAME_BYTES: usize = 256;

/// The longest value of one header or query parameter once the secret is
/// placed, in bytes. Web servers commonly take 8 KiB to 16 KiB in one header
/// line. The SEAL gateway holds a handed call to the same sizes.
pub const MAX_PLACED_VALUE_BYTES: usize = 16 * 1024;

/// The most bytes one call hands over in all: the names and values of its
/// headers, and the address with the template's query parameters. The SEAL
/// gateway holds a call to the same total.
pub const MAX_HANDED_TOTAL_BYTES: usize = 32 * 1024;

/// Holds `headers` and `dial_url`, the address the gateway dials, to
/// [`MAX_HANDED_TOTAL_BYTES`]. One token and an address cannot reach it.
pub fn check_handed_total(
    headers: &[(String, String)],
    dial_url: &str,
) -> Result<(), OwnMcpRefusal> {
    let in_headers: usize = headers
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum();
    if in_headers + dial_url.len() > MAX_HANDED_TOTAL_BYTES {
        return Err(OwnMcpRefusal::Unprocessable(format!(
            "The template's headers and query parameters are, with the address, longer than {MAX_HANDED_TOTAL_BYTES} bytes, the most that is sent; take out the ones the server does not need, or use a shorter secret."
        )));
    }
    Ok(())
}

fn too_many_placements_refusal(count: usize) -> String {
    format!(
        "The template places {count} headers and query parameters, and at most {MAX_PLACEMENTS} are sent; take out the ones the server does not need."
    )
}

fn placed_value_refusal(name: &str) -> String {
    format!(
        "The template's value for '{name}' is longer than {MAX_PLACED_VALUE_BYTES} bytes, the most that is sent; use a shorter pattern or secret."
    )
}

fn token_size_refusal() -> String {
    format!(
        "Paste the token the server gave you, and nothing else; at most {MAX_PLACED_VALUE_BYTES} bytes are sent, 'Bearer ' included."
    )
}

pub const EMPTY_LABEL: &str = "Give the server a label you will recognise in the context list.";

pub const URL_REFUSAL: &str =
    "The server's address must be an https address on port 443, with no user or password in it.";

/// R8. `<name>` is the server's name.
pub fn binding_required_sentence(name: &str) -> String {
    format!("This tool needs your own server '{name}', chosen for this conversation or run.")
}

pub fn name_refusal(name: &str) -> String {
    format!(
        "The server's name must be 1 to 40 lowercase letters, digits and hyphens; its tools are called {name}-<scope id>.<tool>."
    )
}

// ---------------------------------------------------------------------------
// Tool families (AEGIS ADR-137 Update 2026-12-05 N1 to N3)
// ---------------------------------------------------------------------------

/// The length of a scope's short id.
pub const SHORT_ID_LEN: usize = 8;

/// Between an own server's name and its scope's short id. A hyphen, the
/// one separator the SEAL gateway admits in a server's name.
pub const FAMILY_SEPARATOR: char = '-';

/// The id that owns an own server's scope (N1): the person's user id for a
/// personal server, the team's tenant id (`t-<team id>`) for a team server,
/// the tenant id for a tenant server.
pub fn scope_owner_id(
    scope: &crate::domain::credential::CredentialScope,
    owner_user_id: &str,
    tenant_id: &crate::domain::shared_kernel::TenantId,
) -> String {
    use crate::domain::credential::CredentialScope;
    match scope {
        CredentialScope::Personal => owner_user_id.to_string(),
        CredentialScope::Team { team_id } => format!("t-{team_id}"),
        CredentialScope::Tenant => tenant_id.as_str().to_string(),
    }
}

/// A scope's short id (N1, N2): the first [`SHORT_ID_LEN`] hex characters
/// of its owner id, read past a `t-` or `u-` prefix and its hyphens, as a
/// git commit's short sha. An id that does not begin with that many hex
/// characters (a slug tenant) takes them from the SHA-256 of the id.
pub fn short_id(owner_id: &str) -> String {
    let bare = owner_id
        .strip_prefix("t-")
        .or_else(|| owner_id.strip_prefix("u-"))
        .unwrap_or(owner_id);
    let hex: String = bare
        .chars()
        .filter(|c| *c != '-')
        .take(SHORT_ID_LEN)
        .collect();
    if hex.len() == SHORT_ID_LEN && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return hex.to_ascii_lowercase();
    }
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(owner_id.as_bytes()))[..SHORT_ID_LEN].to_string()
}

/// An own server's tool family (N1): its name, then its scope's short id.
/// Always, never only on a collision, so adding a server in another scope
/// renames no one's tools.
pub fn own_family(name: &str, short: &str) -> String {
    format!("{name}{FAMILY_SEPARATOR}{short}")
}

/// The name a family carries, given its scope's short id.
pub fn own_name_of<'a>(family: &'a str, short: &str) -> &'a str {
    family
        .strip_suffix(short)
        .and_then(|rest| rest.strip_suffix(FAMILY_SEPARATOR))
        .unwrap_or(family)
}

/// The name an own server's binding carries: its provider (the family)
/// without its scope's short id.
pub fn binding_own_name(binding: &crate::domain::credential::UserCredentialBinding) -> String {
    let owner = scope_owner_id(&binding.scope, &binding.owner_user_id, &binding.tenant_id);
    own_name_of(binding.provider.as_str(), &short_id(&owner)).to_string()
}

/// The name an own server is to take in its scope, and what is needed to say
/// whether it is free there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnServerName {
    pub name: String,
    /// The [`scope_owner_id`] of its scope.
    pub owner: String,
    pub tenant_id: TenantId,
    /// The binding that takes the name, when it is stored already.
    pub except: Option<CredentialBindingId>,
    /// This node's remote servers, whose bindings are no own servers.
    pub remote_servers: Vec<RemoteServer>,
}

impl OwnServerName {
    /// The tool family it takes (N1).
    pub fn family(&self) -> String {
        own_family(&self.name, &short_id(&self.owner))
    }

    /// What the providers of every server it is held to end with: those of
    /// its own scope, and of a scope with the same short id.
    pub fn suffix(&self) -> String {
        format!("{FAMILY_SEPARATOR}{}", short_id(&self.owner))
    }

    /// Refused when another scope's servers carry the same short id (N2), or
    /// this scope already has a server of the name in the tenant (N3).
    /// `others` are the bindings whose provider ends with [`Self::suffix`]. A
    /// person's own server has one short id in every workspace, and the same
    /// name in another workspace is another server (Zaru ADR-0085 S5).
    pub fn check(&self, others: &[UserCredentialBinding]) -> Result<(), OwnMcpRefusal> {
        let short = short_id(&self.owner);
        let family = self.family();
        for other in others {
            let own_server = other.credential_type == CredentialType::Secret
                && other.metadata.service_url.is_some()
                && !self
                    .remote_servers
                    .iter()
                    .any(|server| server.is_named(other.provider.as_str()));
            if Some(other.id) == self.except
                || other.status != CredentialStatus::Active
                || !own_server
            {
                continue;
            }
            let owner = scope_owner_id(&other.scope, &other.owner_user_id, &other.tenant_id);
            if short_id(&owner) != short {
                // Its name merely ends like this short id.
                continue;
            }
            if owner != self.owner {
                return Err(OwnMcpRefusal::Unprocessable(short_id_clash_refusal(&short)));
            }
            if other.tenant_id == self.tenant_id && other.provider.as_str() == family {
                return Err(OwnMcpRefusal::Unprocessable(duplicate_name_refusal(
                    &self.name,
                    &other.metadata.label,
                )));
            }
        }
        Ok(())
    }
}

/// N3: a second server of one name in one scope.
pub fn duplicate_name_refusal(name: &str, existing_label: &str) -> String {
    format!(
        "This scope already has a server named '{name}' ('{existing_label}'); choose another name."
    )
}

/// N2: another scope's short id is the same.
pub fn short_id_clash_refusal(short: &str) -> String {
    format!(
        "Another scope's servers already carry the short id {short}, so this server's tools could not be told from theirs. It was not added."
    )
}

/// N4: a tool's description as the model reads it, naming the server by its
/// label and by its full name.
pub fn own_tool_description(label: &str, family: &str, description: &str) -> String {
    if description.is_empty() {
        format!("[{label}, server {family}]")
    } else {
        format!("[{label}, server {family}] {description}")
    }
}

pub fn reserved_refusal(name: &str) -> String {
    format!("'{name}' is already the name of a tool family on this platform; choose another.")
}

pub fn listing_refused(stage: OwnMcpStage, host: &str, code: &str, text: &str) -> String {
    format!(
        "{}: listing its tools at {host} was refused ({code}): {text}",
        stage.lead()
    )
}

pub fn listing_empty(stage: OwnMcpStage, host: &str) -> String {
    format!("{}: {host} lists no tools for this token.", stage.lead())
}

/// A template places `{{key}}` and the secret JSON holds no `key`: the
/// sentence names the placeholder as the template wrote it.
pub fn missing_key_refusal(key: &str) -> String {
    format!("The template places '{{{{{key}}}}}', and the secret has no such key.")
}

/// One placement of a credential template (ADR-158 R15). Exactly one of
/// `header` and `query` is set. `value` is a pattern whose `{{placeholders}}`
/// are keys of the secret JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialPlacement {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub value: String,
}

/// The non-secret template stored as `metadata.credential_template`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialTemplate {
    pub apply: Vec<CredentialPlacement>,
}

/// Headers and the dial URL for one call. The secret JSON is not here.
#[derive(Debug, Clone)]
pub struct OwnMcpHandover {
    pub binding_id: crate::domain::credential::CredentialBindingId,
    /// The server's label, which the model reads beside its full name (N4).
    pub label: String,
    pub server_url: String,
    pub headers: Vec<(String, String)>,
    /// The record the address and the headers were made from. It holds no
    /// secret, so a yes to a server is compared with it before the call.
    pub stored: crate::domain::provider_read_confirmation::OwnServer,
}

/// What a successful check of the body is ready to store and to hand the
/// gateway. `secret_value` is OpenBao field `value` and is never returned
/// by a route.
#[derive(Debug)]
pub struct PreparedOwnMcp {
    pub name: String,
    pub label: String,
    pub url: String,
    pub host: String,
    /// OpenBao field `value`: the token, or the secret JSON. `Debug` prints
    /// `[REDACTED]`.
    pub secret_value: SensitiveString,
    pub headers: Vec<(String, String)>,
    /// Query parameters appended to `url` for the dial only. The stored
    /// `service_url` stays `url`.
    pub query: Vec<(String, String)>,
    pub template: Option<CredentialTemplate>,
}

impl PreparedOwnMcp {
    /// The address the gateway dials: `url`, plus the template's query
    /// placements.
    pub fn dial_url(&self) -> String {
        if self.query.is_empty() {
            return self.url.clone();
        }
        let mut url = match url::Url::parse(&self.url) {
            Ok(url) => url,
            Err(_) => return self.url.clone(),
        };
        {
            let mut pairs = url.query_pairs_mut();
            for (name, value) in &self.query {
                pairs.append_pair(name, value);
            }
        }
        url.to_string()
    }
}

/// Check the body of `POST /v1/credentials/mcp-servers` (ADR-137 R2, ADR-158
/// R15). `reserved` is the platform's tool families, `imap`, and
/// `seal_gateway.remote_servers`. Nothing here dials or stores.
pub fn prepare_own_mcp(
    name: &str,
    label: &str,
    url: &str,
    token: Option<&str>,
    template: Option<&CredentialTemplate>,
    secret: Option<&Map<String, Value>>,
    reserved: &[String],
) -> Result<PreparedOwnMcp, OwnMcpRefusal> {
    if !valid_name(name) {
        return Err(OwnMcpRefusal::Unprocessable(name_refusal(name)));
    }
    if reserved.iter().any(|family| family == name) {
        return Err(OwnMcpRefusal::Unprocessable(reserved_refusal(name)));
    }
    let label = label.trim();
    if label.is_empty() {
        return Err(OwnMcpRefusal::Unprocessable(EMPTY_LABEL.to_string()));
    }
    let host =
        https_host(url).ok_or_else(|| OwnMcpRefusal::Unprocessable(URL_REFUSAL.to_string()))?;

    let (secret_value, headers, query, stored_template) = match template {
        None => {
            let token = token.unwrap_or("");
            if token.is_empty() {
                return Err(OwnMcpRefusal::Unprocessable(EMPTY_TOKEN.to_string()));
            }
            (
                SensitiveString::new(token),
                vec![bearer_header(token)?],
                Vec::new(),
                None,
            )
        }
        Some(template) => {
            if template.apply.is_empty() || !template_has_placeholder(template) {
                return Err(OwnMcpRefusal::Unprocessable(EMPTY_TOKEN.to_string()));
            }
            let secret =
                secret.ok_or_else(|| OwnMcpRefusal::Unprocessable(EMPTY_TOKEN.to_string()))?;
            let secret_strings = string_secret(secret)?;
            let (headers, query) = substitute(template, &secret_strings)?;
            let secret_value = serde_json::to_string(secret).map_err(|_| {
                OwnMcpRefusal::Unprocessable(
                    "The secret must be a JSON object of text values.".to_string(),
                )
            })?;
            (
                SensitiveString::new(secret_value),
                headers,
                query,
                Some(template.clone()),
            )
        }
    };

    let prepared = PreparedOwnMcp {
        name: name.to_string(),
        label: label.to_string(),
        url: url.to_string(),
        host,
        secret_value,
        headers,
        query,
        template: stored_template,
    };
    check_handed_total(&prepared.headers, &prepared.dial_url())?;
    Ok(prepared)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn https_host(url: &str) -> Option<String> {
    if url.len() > 2048 {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    // `https:///mcp` parses as a host with no authority in the text.
    let after_scheme = url.trim().trim_start_matches("https://");
    if after_scheme.is_empty() || after_scheme.starts_with('/') {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_string();
    if host.is_empty() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    if port != 443 {
        return None;
    }
    Some(host)
}

fn template_has_placeholder(template: &CredentialTemplate) -> bool {
    template
        .apply
        .iter()
        .any(|placement| placeholder_keys(&placement.value).next().is_some())
}

fn string_secret(secret: &Map<String, Value>) -> Result<BTreeMap<String, String>, OwnMcpRefusal> {
    let mut out = BTreeMap::new();
    for (key, value) in secret {
        let Some(text) = value.as_str() else {
            return Err(OwnMcpRefusal::Unprocessable(
                "Each value in the secret must be text.".to_string(),
            ));
        };
        out.insert(key.clone(), text.to_string());
    }
    Ok(out)
}

/// The headers and the query parameters a template produced. Neither holds
/// the secret JSON.
pub type SubstitutedCredential = (Vec<(String, String)>, Vec<(String, String)>);

/// The header of a server whose credential is one token.
pub fn bearer_header(token: &str) -> Result<(String, String), OwnMcpRefusal> {
    let value = format!("Bearer {token}");
    if value.len() > MAX_PLACED_VALUE_BYTES {
        return Err(OwnMcpRefusal::Unprocessable(token_size_refusal()));
    }
    Ok(("Authorization".to_string(), value))
}

/// Substitute `{{key}}` with the secret's text for that key. No other
/// substitution. The JSON object itself is not a header value. Held to
/// [`MAX_PLACEMENTS`], [`MAX_PLACEMENT_NAME_BYTES`] and
/// [`MAX_PLACED_VALUE_BYTES`], for a server being stored and for a stored one.
pub fn substitute(
    template: &CredentialTemplate,
    secret: &BTreeMap<String, String>,
) -> Result<SubstitutedCredential, OwnMcpRefusal> {
    if template.apply.len() > MAX_PLACEMENTS {
        return Err(OwnMcpRefusal::Unprocessable(too_many_placements_refusal(
            template.apply.len(),
        )));
    }
    let mut headers = Vec::new();
    let mut query = Vec::new();
    for placement in &template.apply {
        match (&placement.header, &placement.query) {
            (Some(name), None) => {
                check_field_name(name)?;
                let value = apply_pattern(name, &placement.value, secret)?;
                if value.chars().any(|c| c == '\r' || c == '\n') {
                    return Err(OwnMcpRefusal::Unprocessable(
                        "A header value must not contain a line break.".to_string(),
                    ));
                }
                headers.push((name.clone(), value));
            }
            (None, Some(name)) => {
                check_field_name(name)?;
                let value = apply_pattern(name, &placement.value, secret)?;
                query.push((name.clone(), value));
            }
            _ => {
                return Err(OwnMcpRefusal::Unprocessable(
                    "Each template placement names a header or a query parameter, and not both."
                        .to_string(),
                ));
            }
        }
    }
    Ok((headers, query))
}

fn check_field_name(name: &str) -> Result<(), OwnMcpRefusal> {
    if name.is_empty() || name.chars().any(|c| c.is_control() || c == ':' || c == ' ') {
        return Err(OwnMcpRefusal::Unprocessable(
            "A template placement's name must be a single token.".to_string(),
        ));
    }
    if name.len() > MAX_PLACEMENT_NAME_BYTES {
        return Err(OwnMcpRefusal::Unprocessable(format!(
            "A template placement's name is longer than {MAX_PLACEMENT_NAME_BYTES} bytes; use the header or query parameter the server documents."
        )));
    }
    Ok(())
}

/// `pattern` with the secret placed, for the placement `name`. It stops at
/// the first byte past [`MAX_PLACED_VALUE_BYTES`], so a pattern that places a
/// key many times is not built whole.
fn apply_pattern(
    name: &str,
    pattern: &str,
    secret: &BTreeMap<String, String>,
) -> Result<String, OwnMcpRefusal> {
    let mut out = String::new();
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            let rest = &pattern[i + 2..];
            let Some(end) = rest.find("}}") else {
                return Err(OwnMcpRefusal::Unprocessable(
                    "The template has a placeholder this platform does not substitute.".to_string(),
                ));
            };
            let key = rest[..end].trim();
            if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(OwnMcpRefusal::Unprocessable(
                    "The template has a placeholder this platform does not substitute.".to_string(),
                ));
            }
            let Some(value) = secret.get(key) else {
                return Err(OwnMcpRefusal::Unprocessable(missing_key_refusal(key)));
            };
            out.push_str(value);
            i += 2 + end + 2;
        } else {
            let ch = pattern[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        if out.len() > MAX_PLACED_VALUE_BYTES {
            return Err(OwnMcpRefusal::Unprocessable(placed_value_refusal(name)));
        }
    }
    Ok(out)
}

fn placeholder_keys(pattern: &str) -> impl Iterator<Item = &str> {
    pattern.match_indices("{{").filter_map(move |(at, _)| {
        let rest = &pattern[at + 2..];
        let end = rest.find("}}")?;
        let key = rest[..end].trim();
        if key.is_empty() {
            None
        } else {
            Some(key)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reserved() -> Vec<String> {
        [
            "aegis",
            "fs",
            "cmd",
            "web",
            "mail",
            "imap",
            "github",
            "nuclear-notes",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }

    fn prepare(
        name: &str,
        label: &str,
        url: &str,
        token: Option<&str>,
    ) -> Result<PreparedOwnMcp, OwnMcpRefusal> {
        prepare_own_mcp(name, label, url, token, None, None, &reserved())
    }

    #[test]
    fn a_scopes_short_id_is_its_owner_ids_first_eight_hex_characters() {
        assert_eq!(short_id("d7f81700-35d3-49b6-b237-c391ccc19035"), "d7f81700");
        assert_eq!(
            short_id("t-465fa94f-36a6-464b-b82d-88f2bc07b03e"),
            "465fa94f"
        );
        assert_eq!(short_id("u-d7f8170035d349b6b237c391ccc19035"), "d7f81700");
        assert_eq!(short_id("D7F81700-35d3"), "d7f81700");
        // A slug has no hex prefix: its short id is fixed, and as long.
        let slug = short_id("zaru-consumer");
        assert_eq!(slug.len(), SHORT_ID_LEN);
        assert!(slug.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(slug, short_id("zaru-consumer"));
    }

    #[test]
    fn a_family_is_the_name_and_the_scopes_short_id_and_gives_the_name_back() {
        use crate::domain::credential::CredentialScope;
        use crate::domain::shared_kernel::TenantId;
        let tenant = TenantId::from_string("u-d7f8170035d349b6b237c391ccc19035").unwrap();
        let team = uuid::Uuid::parse_str("465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let personal = scope_owner_id(
            &CredentialScope::Personal,
            "d7f81700-35d3-49b6-b237-c391ccc19035",
            &tenant,
        );
        let team_owner = scope_owner_id(&CredentialScope::Team { team_id: team }, "x", &tenant);
        assert_eq!(team_owner, "t-465fa94f-36a6-464b-b82d-88f2bc07b03e");
        assert_eq!(
            own_family("stripe", &short_id(&personal)),
            "stripe-d7f81700"
        );
        assert_eq!(
            own_family("stripe-live", &short_id(&team_owner)),
            "stripe-live-465fa94f"
        );
        assert_eq!(
            own_name_of("stripe-live-465fa94f", "465fa94f"),
            "stripe-live"
        );
    }

    #[test]
    fn the_model_reads_the_label_and_the_full_name() {
        assert_eq!(
            own_tool_description("Stripe (live)", "stripe-live-465fa94f", "Create a charge."),
            "[Stripe (live), server stripe-live-465fa94f] Create a charge."
        );
    }

    #[test]
    fn a_personal_token_is_a_bearer_header_and_not_refused() {
        let prepared = prepare(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            Some("sekret"),
        )
        .expect("stored");
        assert_eq!(prepared.host, "mcp.example.com");
        assert_eq!(prepared.secret_value.expose(), "sekret");
        assert_eq!(
            prepared.headers,
            vec![("Authorization".to_string(), "Bearer sekret".to_string())]
        );
        assert!(prepared.template.is_none());
        assert_eq!(prepared.dial_url(), "https://mcp.example.com/mcp");
    }

    #[test]
    fn an_empty_token_is_refused_with_r2s_sentence() {
        let err = prepare("linear", "Work", "https://mcp.example.com/mcp", Some("")).unwrap_err();
        assert_eq!(err.sentence(), EMPTY_TOKEN);
    }

    #[test]
    fn a_non_https_address_and_a_port_other_than_443_are_refused() {
        for url in [
            "http://mcp.example.com/mcp",
            "https://mcp.example.com:8443/mcp",
            "https://user:pw@mcp.example.com/mcp",
            "https:///mcp",
        ] {
            let err = prepare("linear", "Work", url, Some("sekret")).unwrap_err();
            assert_eq!(err.sentence(), URL_REFUSAL, "{url}");
        }
    }

    #[test]
    fn a_reserved_name_is_refused() {
        let err = prepare(
            "github",
            "Work",
            "https://mcp.example.com/mcp",
            Some("sekret"),
        )
        .unwrap_err();
        assert_eq!(
            err.sentence(),
            "'github' is already the name of a tool family on this platform; choose another."
        );
    }

    #[test]
    fn a_name_of_the_wrong_shape_is_refused() {
        let err = prepare(
            "GitHub",
            "Work",
            "https://mcp.example.com/mcp",
            Some("sekret"),
        )
        .unwrap_err();
        assert_eq!(
            err.sentence(),
            "The server's name must be 1 to 40 lowercase letters, digits and hyphens; its tools are called GitHub-<scope id>.<tool>."
        );
    }

    #[test]
    fn an_empty_label_is_refused() {
        let err = prepare(
            "linear",
            "  ",
            "https://mcp.example.com/mcp",
            Some("sekret"),
        )
        .unwrap_err();
        assert_eq!(err.sentence(), EMPTY_LABEL);
    }

    #[test]
    fn a_template_substitutes_headers_and_does_not_hand_the_json() {
        let template = CredentialTemplate {
            apply: vec![
                CredentialPlacement {
                    header: Some("Authorization".to_string()),
                    query: None,
                    value: "Bearer {{token}}".to_string(),
                },
                CredentialPlacement {
                    header: None,
                    query: Some("team".to_string()),
                    value: "{{team}}".to_string(),
                },
            ],
        };
        let secret = json!({"token": "sekret", "team": "platform"})
            .as_object()
            .unwrap()
            .clone();
        let prepared = prepare_own_mcp(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            None,
            Some(&template),
            Some(&secret),
            &reserved(),
        )
        .expect("template");
        assert_eq!(
            prepared.headers,
            vec![("Authorization".to_string(), "Bearer sekret".to_string())]
        );
        assert!(
            prepared
                .headers
                .iter()
                .all(|(_, value)| value != prepared.secret_value.expose()),
            "the secret JSON was handed as a header"
        );
        assert!(prepared.secret_value.expose().contains("sekret"));
        assert_eq!(
            prepared.dial_url(),
            "https://mcp.example.com/mcp?team=platform"
        );
    }

    #[test]
    fn a_template_with_no_secret_keys_is_refused_like_an_empty_token() {
        let template = CredentialTemplate {
            apply: vec![CredentialPlacement {
                header: Some("X-Static".to_string()),
                query: None,
                value: "constant".to_string(),
            }],
        };
        let err = prepare_own_mcp(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            None,
            Some(&template),
            Some(&Map::new()),
            &reserved(),
        )
        .unwrap_err();
        assert_eq!(err.sentence(), EMPTY_TOKEN);
    }

    #[test]
    fn a_placeholder_the_secret_lacks_is_named_in_the_refusal() {
        let template = CredentialTemplate {
            apply: vec![CredentialPlacement {
                header: Some("Authorization".to_string()),
                query: None,
                value: "Bearer {{api_key}}".to_string(),
            }],
        };
        let secret = json!({"token": "sekret"}).as_object().unwrap().clone();
        let err = prepare_own_mcp(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            None,
            Some(&template),
            Some(&secret),
            &reserved(),
        )
        .unwrap_err();
        assert_eq!(
            err.sentence(),
            "The template places '{{api_key}}', and the secret has no such key.",
            "the refusal printed the placeholder's pattern, not the key the template places"
        );
    }

    fn header(name: &str, value: &str) -> CredentialPlacement {
        CredentialPlacement {
            header: Some(name.to_string()),
            query: None,
            value: value.to_string(),
        }
    }

    fn prepare_with(
        apply: Vec<CredentialPlacement>,
        token: &str,
    ) -> Result<PreparedOwnMcp, OwnMcpRefusal> {
        let secret = json!({ "token": token }).as_object().unwrap().clone();
        prepare_own_mcp(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            None,
            Some(&CredentialTemplate { apply }),
            Some(&secret),
            &reserved(),
        )
    }

    #[test]
    fn a_template_places_up_to_sixteen_headers_and_query_parameters() {
        let mut apply: Vec<_> = (0..15)
            .map(|n| header(&format!("X-Part-{n}"), "{{token}}"))
            .collect();
        apply.push(CredentialPlacement {
            header: None,
            query: Some("team".to_string()),
            value: "{{token}}".to_string(),
        });
        let prepared = prepare_with(apply.clone(), "sekret").expect("sixteen are kept");
        assert_eq!(prepared.headers.len() + prepared.query.len(), 16);

        apply.push(header("X-Part-15", "{{token}}"));
        assert_eq!(
            prepare_with(apply, "sekret").unwrap_err().sentence(),
            "The template places 17 headers and query parameters, and at most 16 are sent; take out the ones the server does not need."
        );
    }

    #[test]
    fn a_placed_value_is_at_most_16_kib() {
        let longest = "s".repeat(16 * 1024);
        let prepared = prepare_with(vec![header("X-Api-Key", "{{token}}")], &longest)
            .expect("a value of 16 KiB is kept");
        assert_eq!(prepared.headers[0].1, longest);

        let refusal = "The template's value for 'X-Api-Key' is longer than 16384 bytes, the most that is sent; use a shorter pattern or secret.";
        let too_long = "s".repeat(16 * 1024 + 1);
        assert_eq!(
            prepare_with(vec![header("X-Api-Key", "{{token}}")], &too_long)
                .unwrap_err()
                .sentence(),
            refusal
        );
        // The pattern counts too, and so does a key it places many times.
        for pattern in [
            format!("{}{{{{token}}}}", "p".repeat(16 * 1024)),
            "{{token}}".repeat(100),
        ] {
            assert_eq!(
                prepare_with(vec![header("X-Api-Key", &pattern)], &"s".repeat(1024))
                    .unwrap_err()
                    .sentence(),
                refusal
            );
        }
    }

    #[test]
    fn a_placements_name_is_at_most_256_bytes() {
        prepare_with(vec![header(&"N".repeat(256), "{{token}}")], "sekret")
            .expect("a name of 256 bytes is kept");
        assert_eq!(
            prepare_with(vec![header(&"N".repeat(257), "{{token}}")], "sekret")
                .unwrap_err()
                .sentence(),
            "A template placement's name is longer than 256 bytes; use the header or query parameter the server documents."
        );
    }

    #[test]
    fn a_token_is_held_to_the_same_size_as_a_placed_value() {
        let longest = "s".repeat(16 * 1024 - "Bearer ".len());
        let prepared = prepare(
            "linear",
            "Work",
            "https://mcp.example.com/mcp",
            Some(&longest),
        )
        .expect("a bearer header of 16 KiB is kept");
        assert_eq!(prepared.headers[0].1.len(), 16 * 1024);

        let too_long = format!("{longest}s");
        assert_eq!(
            prepare("linear", "Work", "https://mcp.example.com/mcp", Some(&too_long))
                .unwrap_err()
                .sentence(),
            "Paste the token the server gave you, and nothing else; at most 16384 bytes are sent, 'Bearer ' included."
        );
    }

    #[test]
    fn the_address_and_what_a_template_places_are_at_most_32_kib_in_all() {
        let refusal = "The template's headers and query parameters are, with the address, longer than 32768 bytes, the most that is sent; take out the ones the server does not need, or use a shorter secret.";
        let longest = "s".repeat(16 * 1024);
        let known = "https://mcp.example.com/mcp".len() + "X-A".len() + longest.len() + "X-B".len();
        let two = |rest: usize| vec![header("X-A", "{{token}}"), header("X-B", &"p".repeat(rest))];
        prepare_with(two(32 * 1024 - known), &longest).expect("32 KiB in all is kept");
        assert_eq!(
            prepare_with(two(32 * 1024 - known + 1), &longest)
                .unwrap_err()
                .sentence(),
            refusal
        );

        // No header is near its own limit here.
        let many = (0..16)
            .map(|n| header(&format!("X-Part-{n}"), "{{token}}"))
            .collect();
        assert_eq!(
            prepare_with(many, &"s".repeat(2 * 1024))
                .unwrap_err()
                .sentence(),
            refusal
        );

        // A query parameter counts as the address carries it: each `%` is
        // three bytes there.
        let query = vec![CredentialPlacement {
            header: None,
            query: Some("key".to_string()),
            value: "{{token}}".to_string(),
        }];
        assert_eq!(
            prepare_with(query, &"%".repeat(11 * 1024))
                .unwrap_err()
                .sentence(),
            refusal
        );
    }
}
