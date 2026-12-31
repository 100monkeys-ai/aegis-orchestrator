// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Workspace secrets (ADR-157 D4): what a workflow's container step needs,
//! such as a deploy token, kept in the workspace's own secret store under
//! `secrets/` and named in the step's env as `((secret.PATH#FIELD))`. The
//! orchestrator reads it when the step runs; the manifest, the run's record
//! and the step's output never hold the value.

use crate::domain::secrets::SecretPath;
use crate::domain::shared_kernel::TenantId;

/// One reference: `PATH#FIELD`, PATH relative to the workspace's `secrets/`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretRef {
    pub path: String,
    pub field: String,
}

impl SecretRef {
    /// Segments of letters, digits, '-', '_' and '.', with no '.' or '..'
    /// segment and no leading '/'; a field of letters, digits, '-' and '_'.
    pub fn parse(reference: &str) -> Option<Self> {
        let (path, field) = reference.split_once('#')?;
        let seg_ok = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let field_ok = !field.is_empty()
            && field
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
        (path.split('/').all(seg_ok) && field_ok).then(|| Self {
            path: path.to_string(),
            field: field.to_string(),
        })
    }

    /// Where it lives in `tenant`'s own store.
    pub fn location(&self, tenant: &TenantId) -> SecretPath {
        let inner = if tenant.as_str().starts_with("u-") {
            format!("users/{}/secrets/{}", tenant.as_str(), self.path)
        } else {
            format!("secrets/{}", self.path)
        };
        SecretPath::for_tenant(tenant.clone(), "kv", inner)
    }
}

/// What opens a reference.
const OPENING: &str = "((secret.";

/// How many references `text` opens, well formed or not.
pub fn openings(text: &str) -> usize {
    text.matches(OPENING).count()
}

/// Whether every template of `text`, a value as a manifest declares it, is a
/// plain `{{name.path}}` or `{{{name.path}}}` between a reference's opening
/// and the first `))` after it, and every reference is closed.
pub fn templates_only_name_secrets(text: &str) -> bool {
    let mut rest = text;
    while let Some((before, opened)) = rest.split_once(OPENING) {
        let Some((inside, after)) = opened.split_once("))") else {
            return false;
        };
        if before.contains("{{") || !only_plain_values(inside) {
            return false;
        }
        rest = after;
    }
    !rest.contains("{{")
}

/// Whether each template of `text` is a plain value: no block, no helper, no
/// comment. A name with no path may be a helper's, so it is none.
fn only_plain_values(text: &str) -> bool {
    let mut rest = text;
    while let Some((before, opened)) = rest.split_once("{{") {
        let (opened, close) = match opened.strip_prefix('{') {
            Some(opened) => (opened, "}}}"),
            None => (opened, "}}"),
        };
        let Some((path, after)) = opened.split_once(close) else {
            return false;
        };
        let names: Vec<&str> = path.trim().split('.').collect();
        let plain = names.len() > 1
            && names.iter().all(|name| {
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            });
        if !plain || before.ends_with('\\') {
            return false;
        }
        rest = after;
    }
    true
}

impl std::fmt::Display for SecretRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{}", self.path, self.field)
    }
}

/// Every `((secret.PATH#FIELD))` in `text`, with its byte range; a
/// malformed reference is an error naming it.
pub fn references(text: &str) -> Result<Vec<(std::ops::Range<usize>, SecretRef)>, String> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(open) = text[from..].find("((secret.").map(|i| i + from) {
        let Some(close) = text[open..].find("))").map(|i| i + open) else {
            return Err("a ((secret. reference is not closed with ))".into());
        };
        let inner = text[open + 9..close].trim();
        let r = SecretRef::parse(inner).ok_or_else(|| {
            format!(
                "((secret.{inner})) must be PATH#FIELD, the path under the workspace's secrets/"
            )
        })?;
        out.push((open..close + 2, r));
        from = close + 2;
    }
    Ok(out)
}

/// `text` with each reference replaced by its value from `values`.
pub fn render(
    text: &str,
    values: &std::collections::HashMap<SecretRef, String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (range, r) in references(text)? {
        out.push_str(&text[last..range.start]);
        out.push_str(
            values
                .get(&r)
                .ok_or_else(|| format!("{}#{} was not read", r.path, r.field))?,
        );
        last = range.end;
    }
    out.push_str(&text[last..]);
    Ok(out)
}

/// The shortest value taken out of an output: a shorter one is no secret and
/// would be found everywhere.
pub const SHORTEST_SCRUBBED: usize = 4;

/// What stands in an output in place of `reference`'s value.
pub fn scrubbed_as(reference: &SecretRef) -> String {
    format!("[secret {}#{}]", reference.path, reference.field)
}

/// `text` with every value replaced by [`scrubbed_as`], longest first.
pub fn scrub(text: &str, values: &std::collections::HashMap<SecretRef, String>) -> String {
    let mut by_len: Vec<(&SecretRef, &String)> = values
        .iter()
        .filter(|(_, v)| v.len() >= SHORTEST_SCRUBBED)
        .collect();
    by_len.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let mut s = text.to_string();
    for (r, v) in by_len {
        s = s.replace(v.as_str(), &scrubbed_as(r));
    }
    s
}

/// The argument of an edge's `cmd.run` that carries the values its
/// `env_additions` name (AEGIS ADR-162 D10, zaru ITEM-818): an object of
/// `PATH#FIELD` to value. Only the orchestrator sets it, inside the sealed
/// command; a step that gives it is refused.
pub const EDGE_STEP_SECRETS_ARG: &str = "secrets";

/// The most bytes of values one `cmd.run` is given together. Each is looked
/// for in all that the command prints, and that takes many times its size in
/// memory.
const EDGE_STEP_SECRETS_MOST: usize = 256 * 1024;

/// A `cmd.run` was given more than that, so it was not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "the command was not run: its secrets may have {} KiB together, and they have more",
    EDGE_STEP_SECRETS_MOST / 1024
)]
pub struct SecretsTooLarge;

/// Whether one `cmd.run` may be given `values`.
pub fn fit_one_command<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> Result<(), SecretsTooLarge> {
    let bytes: usize = values.into_iter().map(str::len).sum();
    if bytes > EDGE_STEP_SECRETS_MOST {
        return Err(SecretsTooLarge);
    }
    Ok(())
}

/// `text` with every line of every value replaced by `[secret PATH#FIELD]`,
/// longest first: for output read a line at a time, where a value of several
/// lines never appears whole.
pub fn scrub_lines(text: &str, values: &std::collections::HashMap<SecretRef, String>) -> String {
    let mut lines: Vec<(&SecretRef, &str)> = values
        .iter()
        .flat_map(|(r, value)| value.lines().map(move |line| (r, line)))
        .filter(|(_, line)| line.len() >= 4)
        .collect();
    lines.sort_by_key(|(_, line)| std::cmp::Reverse(line.len()));
    let mut s = text.to_string();
    for (r, line) in lines {
        s = s.replace(line, &format!("[secret {r}]"));
    }
    s
}

/// Where a run's secret is read for a use outside its container's env: one
/// the network layer injects (AEGIS ADR-169 D3, ADR-172 D3) or one a step on
/// an edge names (ADR-162 D10): the run's own workspace, under the rules a
/// step's `((secret.PATH#FIELD))` is read by.
#[async_trait::async_trait]
pub trait RunSecrets: Send + Sync {
    /// `reference`'s value now, read as `run` of `tenant`, never from a
    /// cache; the refusal is a sentence naming the reference.
    async fn read(
        &self,
        tenant: &TenantId,
        run: uuid::Uuid,
        reference: &SecretRef,
    ) -> Result<crate::domain::secrets::SensitiveString, String>;
}

/// The refusal of a team's secret to a run a team Member started
/// (aegis-architecture ITEM-40; Jeshua, Q-52): a team's secret values are
/// read only by a run its owner or an admin started, as reveal is theirs
/// alone (ADR-166).
pub const MEMBER_RUN_READS_NO_TEAM_SECRET: &str =
    "a run a team member started reads none of the team's secrets: only a run the team's owner or an admin started does";

/// The refusal of a team's secret to a run no person and no workload
/// started (aegis-architecture ITEM-40).
pub const UNOWNED_RUN_READS_NO_TEAM_SECRET: &str =
    "a run no team owner or admin started reads none of the team's secrets";

/// A person's standing in a team, as reading the team's secrets needs it.
#[async_trait::async_trait]
pub trait TeamRoles: Send + Sync {
    /// Whether `sub` is an active owner or admin of the team whose workspace
    /// is `team`.
    async fn is_owner_or_admin(&self, team: &TenantId, sub: &str) -> anyhow::Result<bool>;
}

/// Who may read a team's secret values in a run (aegis-architecture
/// ITEM-40).
#[async_trait::async_trait]
pub trait SecretReaders: Send + Sync {
    /// Why the run `run` in the team workspace `team` reads none of the
    /// team's secret values, or `None` when it may. A run whose record or
    /// whose starter's role cannot be read is an error, never a run that
    /// may.
    async fn read_refusal(
        &self,
        team: &TenantId,
        run: uuid::Uuid,
    ) -> anyhow::Result<Option<&'static str>>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_reference_renders_from_the_workspace_store_and_is_scrubbed_from_output() {
        let env = "Bearer ((secret.cloudflare/zaru#api_token))";
        let refs = references(env).unwrap();
        assert_eq!(
            refs[0].1,
            SecretRef {
                path: "cloudflare/zaru".into(),
                field: "api_token".into()
            }
        );
        let values = HashMap::from([(refs[0].1.clone(), "cf-T0K3N".to_string())]);
        assert_eq!(render(env, &values).unwrap(), "Bearer cf-T0K3N");
        assert_eq!(
            scrub("deployed with cf-T0K3N", &values),
            "deployed with [secret cloudflare/zaru#api_token]"
        );
        let team = TenantId::new("t-465fa94f-36a6-464b-b82d-88f2bc07b03e").unwrap();
        let at = refs[0].1.location(&team);
        assert_eq!(at.effective_mount(), "tenant-zaru-consumer/kv");
        assert_eq!(
            at.path(),
            "teams/t-465fa94f-36a6-464b-b82d-88f2bc07b03e/secrets/cloudflare/zaru"
        );
    }

    /// zaru ITEM-818: an edge sends a step's output a line at a time, so a
    /// value of several lines is scrubbed line by line.
    #[test]
    fn each_line_of_a_value_is_scrubbed_from_a_line_of_output() {
        let key = SecretRef::parse("deploy/key#pem").unwrap();
        let values = HashMap::from([(key, "canary-first\r\ncanary-second\n\nab\n".to_string())]);
        assert_eq!(
            scrub_lines("read canary-second", &values),
            "read [secret deploy/key#pem]"
        );
        assert_eq!(
            scrub_lines("canary-first", &values),
            "[secret deploy/key#pem]"
        );
        assert_eq!(scrub_lines("cab", &values), "cab");
    }

    #[test]
    fn malformed_and_escaping_references_are_refused() {
        for bad in [
            "((secret.../x#f))",
            "((secret./abs#f))",
            "((secret.a#))",
            "((secret.a b#f))",
            "((secret.a#f",
        ] {
            assert!(references(bad).is_err(), "{bad}");
        }
        assert!(references("no references here").unwrap().is_empty());
    }
}
