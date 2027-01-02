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
        let inner = format!("{}{}", secrets_folder(tenant), self.path);
        SecretPath::for_tenant(tenant.clone(), "kv", inner)
    }
}

/// The folder `tenant`'s workspace secrets are under, as
/// [`SecretPath::for_tenant`] takes it.
fn secrets_folder(tenant: &TenantId) -> String {
    if tenant.as_str().starts_with("u-") {
        format!("users/{}/secrets/", tenant.as_str())
    } else {
        "secrets/".to_string()
    }
}

/// The [`SecretRef::path`] of the secret that `registry_credentials`, as a
/// step or a service of `tenant`'s run names them, are read from; `None` when
/// they name none under the workspace's `secrets/`. A path a reference could
/// not have is refused: which secret it is cannot be told from its text.
pub fn registry_secret_path(
    tenant: &TenantId,
    registry_credentials: &str,
) -> Result<Option<String>, String> {
    let Some((engine, path)) = registry_credentials
        .strip_prefix("secret:")
        .and_then(|at| at.split_once('/'))
    else {
        return Ok(None);
    };
    if SecretRef::parse(&format!("{path}#field")).is_none() {
        return Err(
            "registry_credentials must be secret:engine/path, each name of the path of letters, digits, '-', '_' and '.', none '.' or '..', and none empty"
                .to_string(),
        );
    }
    let folder = SecretPath::for_tenant(tenant.clone(), engine, secrets_folder(tenant));
    let at = SecretPath::for_tenant(tenant.clone(), engine, path);
    Ok(at.path().strip_prefix(folder.path()).map(str::to_string))
}

/// The values read for the references of a container's env.
pub type SecretValues = std::collections::HashMap<SecretRef, String>;

/// What opens a reference.
const OPENING: &str = "((secret.";

/// How many references `text` opens, well formed or not.
pub fn openings(text: &str) -> usize {
    text.matches(OPENING).count()
}

/// What the templates inside the references of a manifest's text read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceTemplates {
    /// There are none: each reference is written out in full.
    None,
    /// The run's input, each as a plain `{{input.name}}`.
    Input,
    /// Anything else, or a reference is not closed.
    Other,
}

/// What the templates inside the references of `text`, a value as a manifest
/// declares it, read.
pub fn reference_templates(text: &str) -> ReferenceTemplates {
    let mut found = ReferenceTemplates::None;
    for opened in text.split(OPENING).skip(1) {
        match opened.split_once("))") {
            Some((inside, _)) if only_plain_values(inside) => {
                if inside.contains("{{") {
                    found = ReferenceTemplates::Input;
                }
            }
            _ => return ReferenceTemplates::Other,
        }
    }
    found
}

/// Whether every template of `text`, a value as a manifest declares it, is a
/// plain `{{input.name}}` or `{{{input.name}}}` between a reference's opening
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

/// Whether `filled`, a value with its templates filled in, holds only the
/// references that `declared`, the manifest's text of it, names. Where every
/// template of `declared` only names a secret, those are as many as it opens,
/// in its order, and each it writes out in full is the same; anywhere else,
/// the ones it writes out in full.
pub fn names_only_declared(declared: &str, filled: &str) -> bool {
    let opened = openings(filled);
    if opened == 0 {
        return true;
    }
    if !templates_only_name_secrets(declared) {
        return names_only_written(declared, filled);
    }
    let named = declared
        .split(OPENING)
        .skip(1)
        .map(|opened| opened.split_once("))").map_or(opened, |(inside, _)| inside));
    opened == openings(declared)
        && references(filled).is_ok_and(|found| {
            found.len() == opened
                && found.iter().zip(named).all(|((_, reference), inside)| {
                    inside.contains("{{")
                        || SecretRef::parse(inside.trim()).as_ref() == Some(reference)
                })
        })
}

/// Whether every reference of `filled` is one that `text` writes out in full.
fn names_only_written(text: &str, filled: &str) -> bool {
    let written: Vec<SecretRef> = text
        .split(OPENING)
        .skip(1)
        .filter_map(|opened| opened.split_once("))"))
        .filter_map(|(inside, _)| SecretRef::parse(inside.trim()))
        .collect();
    references(filled).is_ok_and(|found| found.iter().all(|(_, r)| written.contains(r)))
}

/// Whether each template of `text` is a plain value of the run's input: no
/// block, no helper, no comment, and nothing a state wrote. No state writes
/// `input`: it is a reserved name.
fn only_plain_values(text: &str) -> bool {
    each_template_is(text, |names, _| reads_the_input(names))
}

/// Whether each template of `text`, which is filled in as a whole, is a plain
/// value that leaves the rest of the text as it is written: the run's input,
/// or any other value in two braces, whose quotes are escaped. No block, no
/// helper and no comment.
pub fn only_plain_templates(text: &str) -> bool {
    each_template_is(text, |names, in_three_braces| {
        reads_the_input(names) || (!in_three_braces && *names != ["else"])
    })
}

fn reads_the_input(names: &[&str]) -> bool {
    names.len() > 1 && names[0] == "input"
}

/// Whether each template of `text` is a dotted path of plain names that
/// `admits`, given its names and whether it stands in three braces.
fn each_template_is(text: &str, admits: impl Fn(&[&str], bool) -> bool) -> bool {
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
        let plain = names.iter().all(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        });
        if !plain || !admits(&names, close == "}}}") || before.ends_with('\\') {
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

/// The values that the references of `written`, an env as its step writes it,
/// had in a container that holds `held`, each under a name no reference has: a
/// value may have changed since the container was started. Where a variable has
/// several references, its text is parted at what is written between them, so a
/// value that holds such a text itself is answered in its parts.
pub fn earlier_values(
    written: &std::collections::HashMap<String, String>,
    held: &std::collections::HashMap<String, String>,
) -> SecretValues {
    let mut earlier = SecretValues::new();
    for (variable, written) in written {
        // A step with a malformed reference is refused where its values are
        // read.
        let named = references(written).unwrap_or_default();
        let (Some((first, _)), Some((last, _)), Some(text)) =
            (named.first(), named.last(), held.get(variable))
        else {
            continue;
        };
        let values = text
            .strip_prefix(&written[..first.start])
            .and_then(|text| text.strip_suffix(&written[last.end..]))
            .unwrap_or(text.as_str());
        let mut parts = vec![values];
        for pair in named.windows(2) {
            let between = &written[pair[0].0.end..pair[1].0.start];
            if !between.is_empty() {
                parts = parts
                    .into_iter()
                    .flat_map(|part| part.split(between))
                    .collect();
            }
        }
        for (index, value) in parts.into_iter().enumerate() {
            let name = SecretRef {
                path: variable.clone(),
                field: format!("earlier value {}", index + 1),
            };
            earlier.insert(name, value.to_string());
        }
    }
    earlier
}

/// The shortest value taken out of an output: a shorter one is no secret and
/// would be found everywhere.
pub const SHORTEST_SCRUBBED: usize = 4;

/// What stands in an output in place of `reference`'s value.
pub fn scrubbed_as(reference: &SecretRef) -> String {
    format!("[secret {}#{}]", reference.path, reference.field)
}

/// The lines of `value` that are looked for alone, beside the whole of it: a
/// program may print a key line by line, or only a part of it. None that is
/// too short, and none where the value is a single line.
pub fn lines_sought(value: &str) -> impl Iterator<Item = &str> {
    value
        .lines()
        .filter(move |line| line.len() >= SHORTEST_SCRUBBED && line.len() < value.len())
}

/// `text` with every value, and each line of one, replaced by
/// [`scrubbed_as`], longest first.
pub fn scrub(text: &str, values: &std::collections::HashMap<SecretRef, String>) -> String {
    let mut by_len: Vec<(&SecretRef, &str)> = values
        .iter()
        .filter(|(_, value)| value.len() >= SHORTEST_SCRUBBED)
        .flat_map(|(r, value)| {
            std::iter::once(value.as_str())
                .chain(lines_sought(value))
                .map(move |sought| (r, sought))
        })
        .collect();
    by_len.sort_by_key(|(_, sought)| std::cmp::Reverse(sought.len()));
    let mut s = text.to_string();
    for (r, sought) in by_len {
        s = s.replace(sought, &scrubbed_as(r));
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
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let at = refs[0].1.location(&team);
        assert_eq!(at.effective_mount(), "tenant-zaru-consumer/kv");
        assert_eq!(
            at.path(),
            "teams/t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d/secrets/cloudflare/zaru"
        );
    }

    /// aegis-architecture ITEM-590: registry credentials have the path a
    /// reference to the same secret has, and none outside `secrets/`.
    #[test]
    fn registry_credentials_have_the_path_of_their_reference() {
        let team = TenantId::new("t-4a5b6c7d-1e2f-4a3b-8c4d-5e6f7a8b9c0d").unwrap();
        let person = TenantId::new("u-d1e2f3a4b5c64d7e8f90a1b2c3d4e5f6").unwrap();
        let organisation = TenantId::from_realm_slug("acme").unwrap();
        let reference = SecretRef::parse("app/production#password").unwrap();
        for tenant in [&team, &person, &organisation] {
            let stored = format!("secret:kv/{}", reference.location(tenant).path());
            assert_eq!(
                registry_secret_path(tenant, &stored),
                Ok(Some("app/production".to_string())),
                "{stored}"
            );
        }
        for (named, path) in [
            ("secret:kv/secrets/app/production", Some("app/production")),
            ("secret:kv/secretsapp/production", None),
            ("secret:kv/app/production", None),
            ("env:REGISTRY", None),
        ] {
            assert_eq!(
                registry_secret_path(&team, named),
                Ok(path.map(str::to_string)),
                "{named}"
            );
        }
        for named in [
            "secret:kv//secrets/app",
            "secret:kv/x/../secrets/app",
            "secret:kv/secrets/a%70p",
            "secret:kv/secrets/app#x",
            "secret:kv/",
        ] {
            assert!(registry_secret_path(&team, named).is_err(), "{named}");
        }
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

    /// A text that holds a value of several lines whole, or any part of it.
    #[test]
    fn a_value_of_several_lines_is_scrubbed_whole_and_line_by_line() {
        let key = SecretRef::parse("deploy/key#pem").unwrap();
        let values = HashMap::from([(key, "canary-first\ncanary-second\nab\n".to_string())]);
        for (text, left) in [
            (
                "read canary-first\ncanary-second\nab\n.",
                "read [secret deploy/key#pem].",
            ),
            (
                "> canary-first\n> canary-second\n> ab\n",
                "> [secret deploy/key#pem]\n> [secret deploy/key#pem]\n> ab\n",
            ),
            ("no canary-second here", "no [secret deploy/key#pem] here"),
            ("a cab", "a cab"),
        ] {
            assert_eq!(scrub(text, &values), left);
        }
    }

    #[test]
    fn the_values_a_container_holds_are_told_from_the_text_around_them() {
        for (written, held, values) in [
            ("((secret.a#k))", "canary-1", vec!["canary-1"]),
            (
                "Bearer ((secret.a#k))!",
                "Bearer canary-1!",
                vec!["canary-1"],
            ),
            (
                "x://((secret.a#k)):((secret.b#k))@h",
                "x://canary-1:canary-2@h",
                vec!["canary-1", "canary-2"],
            ),
            // A value that holds the text between is hidden in its parts.
            (
                "((secret.a#k)):((secret.b#k))",
                "canary-1:canary-2:canary-3",
                vec!["canary-1", "canary-2", "canary-3"],
            ),
            // Nothing between them: they are one.
            (
                "((secret.a#k))((secret.b#k))",
                "canary-1canary-2",
                vec!["canary-1canary-2"],
            ),
            // Another text around it than is written: all of it.
            ("Bearer ((secret.a#k))", "canary-1", vec!["canary-1"]),
            ("plain", "plain", vec![]),
            ("((secret.a#k", "canary-1", vec![]),
        ] {
            let env = |text: &str| HashMap::from([("V".to_string(), text.to_string())]);
            let earlier = earlier_values(&env(written), &env(held));
            let mut found: Vec<&str> = earlier.values().map(String::as_str).collect();
            found.sort_unstable();
            assert_eq!(found, values, "{written}");
            assert!(
                earlier
                    .keys()
                    .all(|name| SecretRef::parse(&name.to_string()).is_none()),
                "{written}"
            );
            assert!(earlier_values(&env(written), &HashMap::new()).is_empty());
        }
    }

    /// aegis-architecture ITEM-584.
    #[test]
    fn a_filled_in_value_is_held_to_the_references_its_manifest_names() {
        for (declared, filled, held) in [
            ("((secret.a#k))", "((secret.a#k))", true),
            ("{{input.x}}", "plain", true),
            ("((secret.{{{input.x}}}))", "((secret.b/c#k))", true),
            (
                "((secret.a#k)):((secret.b#k))",
                "((secret.a#k)):((secret.b#k))",
                true,
            ),
            // A template outside the reference: what is written out stays.
            (
                "https://{{input.host}}/((secret.a#k))",
                "https://h/((secret.a#k))",
                true,
            ),
            (
                "{{#if input.x}}((secret.a#k)){{/if}}",
                "((secret.a#k))",
                true,
            ),
            (
                "((secret.{{{input.x}}})) ((secret.a#k))",
                "((secret.c#k)) ((secret.a#k))",
                true,
            ),
            // One written out in full is the same once filled in.
            ("((secret.a#k))", "((secret.b#k))", false),
            (
                "((secret.{{{input.x}}})) ((secret.a#k))",
                "((secret.a#k)) ((secret.c#k))",
                false,
            ),
            // Inside a reference, a template reads the run's input alone.
            ("((secret.{{{REVIEW.output}}}))", "((secret.a#k))", false),
            ("{{input.x}}", "((secret.a#k))", false),
            ("", "((secret.a#k))", false),
            ("plain", "((secret.a#k))", false),
            (
                "((secret.{{{input.x}}}))",
                "((secret.a#k)) ((secret.b#k))",
                false,
            ),
            (
                "https://{{input.host}}/((secret.a#k))",
                "https://((secret.b#k))/((secret.a#k))",
                false,
            ),
            (
                "{{input.x}}((secret.a#k))",
                "((secret.((secret.a#k))",
                false,
            ),
        ] {
            assert_eq!(
                names_only_declared(declared, filled),
                held,
                "{declared} filled in as {filled}"
            );
        }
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
