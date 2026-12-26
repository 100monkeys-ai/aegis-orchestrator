// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The secrets a workflow's step on an edge names (AEGIS ADR-162 D10, zaru
//! ITEM-818). A `cmd.run` names each in its `env_additions` as
//! `((secret.PATH#FIELD))`, as a hosted step's env does. The orchestrator
//! reads it from the run's own workspace, under the rules of a hosted step's,
//! after the step's approval, and sends it inside the sealed command. The
//! daemon puts it in the child's environment and nowhere else. The state, its
//! approval card and the run's record hold the reference, never the value.

use std::collections::{hash_map::Entry, HashMap};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::host_states::{arg_json, HostActionAnswer};
use crate::domain::shared_kernel::TenantId;
use crate::domain::workspace_secrets::{
    references, scrub_lines, RunSecrets, SecretRef, EDGE_STEP_SECRETS_ARG,
};

/// The values read for one step, by the reference that named each.
pub(super) type StepSecrets = HashMap<SecretRef, String>;

const NAMED_OUTSIDE_ENV: &str = "a step on an edge names a ((secret.…)) only as a value of cmd.run's env_additions: anywhere else it would be an argument";

/// Read each secret the edge step `args` names and put its value under
/// [`EDGE_STEP_SECRETS_ARG`] of the tool's own arguments. Answers the values,
/// so the step's answer can be scrubbed of them. A step refused is left as it
/// was given.
pub(super) async fn fill(
    secrets: Option<&Arc<dyn RunSecrets>>,
    tenant: &TenantId,
    run: uuid::Uuid,
    args: &mut Map<String, Value>,
) -> Result<StepSecrets, String> {
    let mut values = StepSecrets::new();
    let Some(mut step) = arg_json(args, "args") else {
        return Ok(values);
    };
    let mut wanted = Vec::new();
    // What the step says apart from its env's values.
    let mut rest = step.clone();
    if args.get("tool").and_then(Value::as_str) == Some("cmd.run") {
        if step.get(EDGE_STEP_SECRETS_ARG).is_some() {
            return Err(format!(
                "cmd.run takes no `{EDGE_STEP_SECRETS_ARG}`: name each secret in env_additions as ((secret.PATH#FIELD))"
            ));
        }
        if let Some(env) = rest.get_mut("env_additions").and_then(Value::as_object_mut) {
            for value in env.values_mut() {
                if let Value::String(text) = value {
                    wanted.extend(references(text)?.into_iter().map(|(_, r)| r));
                    text.clear();
                }
            }
        }
    }
    if names_a_secret(&rest) {
        return Err(NAMED_OUTSIDE_ENV.to_string());
    }
    if wanted.is_empty() {
        return Ok(values);
    }
    let secrets = secrets.ok_or("this node has no secret store for a step's ((secret.…))")?;
    for reference in wanted {
        if let Entry::Vacant(slot) = values.entry(reference) {
            let value = secrets.read(tenant, run, slot.key()).await?;
            slot.insert(value.expose().to_string());
        }
    }
    let sent: Map<String, Value> = values
        .iter()
        .map(|(reference, value)| (reference.to_string(), json!(value)))
        .collect();
    step[EDGE_STEP_SECRETS_ARG] = Value::Object(sent);
    args.insert("args".to_string(), step);
    Ok(values)
}

/// Whether any text in `value`, a key included, names a secret.
fn names_a_secret(value: &Value) -> bool {
    let names = |text: &str| text.contains("((secret.");
    match value {
        Value::String(text) => names(text),
        Value::Array(items) => items.iter().any(names_a_secret),
        Value::Object(map) => map.iter().any(|(k, v)| names(k) || names_a_secret(v)),
        _ => false,
    }
}

/// `answer` with every one of `values` replaced by its reference.
pub(super) fn scrubbed(answer: HostActionAnswer, values: &StepSecrets) -> HostActionAnswer {
    if values.is_empty() {
        return answer;
    }
    HostActionAnswer {
        result: scrubbed_value(answer.result, values),
        ok: answer.ok,
        sentence: answer.sentence.map(|s| scrub_lines(&s, values)),
    }
}

fn scrubbed_value(value: Value, values: &StepSecrets) -> Value {
    match value {
        Value::String(text) => Value::String(scrub_lines(&text, values)),
        Value::Array(items) => items
            .into_iter()
            .map(|item| scrubbed_value(item, values))
            .collect(),
        Value::Object(map) => map
            .into_iter()
            .map(|(k, v)| (scrub_lines(&k, values), scrubbed_value(v, values)))
            .collect(),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::secrets::SensitiveString;
    use std::sync::Mutex;

    /// A workspace whose every secret is a canary naming it, or whose run
    /// reads none; it keeps the references it was asked for.
    #[derive(Default)]
    struct Canaries {
        refusal: Option<&'static str>,
        asked: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl RunSecrets for Canaries {
        async fn read(
            &self,
            _: &TenantId,
            _: uuid::Uuid,
            reference: &SecretRef,
        ) -> Result<SensitiveString, String> {
            let name = reference.to_string();
            self.asked.lock().unwrap().push(name.clone());
            match self.refusal {
                Some(refusal) => Err(refusal.to_string()),
                None => Ok(SensitiveString::new(format!("canary-of-{name}"))),
            }
        }
    }

    fn step(tool: &str, args: Value) -> Map<String, Value> {
        // As a rendered state gives it: `args` is JSON text.
        let step = json!({ "target": "All", "tool": tool, "args": args.to_string() });
        step.as_object().unwrap().clone()
    }

    async fn filled(
        secrets: Canaries,
        args: &mut Map<String, Value>,
    ) -> Result<StepSecrets, String> {
        let secrets: Arc<dyn RunSecrets> = Arc::new(secrets);
        let (tenant, run) = (TenantId::system(), uuid::Uuid::nil());
        fill(Some(&secrets), &tenant, run, args).await
    }

    /// AEGIS ADR-162 D10 (zaru ITEM-818): a cmd.run's env names a secret and
    /// keeps the reference; its value goes beside it, under `secrets`, and
    /// comes back from the edge in no answer.
    #[tokio::test]
    async fn a_steps_env_names_a_secret_and_its_answer_never_holds_it() {
        let mut args = step(
            "cmd.run",
            json!({
                "command": "make",
                "args": ["push"],
                "env_additions": {
                    "PLAIN": "1",
                    "TOKEN": "Bearer ((secret.registry/push#token))",
                },
            }),
        );
        let values = filled(Canaries::default(), &mut args).await.unwrap();
        let sent = args["args"].clone();
        assert_eq!(sent["args"], json!(["push"]));
        assert_eq!(sent["env_additions"]["PLAIN"], "1");
        assert_eq!(
            sent["env_additions"]["TOKEN"],
            "Bearer ((secret.registry/push#token))"
        );
        assert_eq!(
            sent["secrets"],
            json!({ "registry/push#token": "canary-of-registry/push#token" })
        );

        let answer = scrubbed(
            HostActionAnswer {
                result: json!({ "hosts": [{ "error": "canary-of-registry/push#token refused" }] }),
                ok: false,
                sentence: Some("sent canary-of-registry/push#token".to_string()),
            },
            &values,
        );
        assert_eq!(
            answer.result["hosts"][0]["error"],
            "[secret registry/push#token] refused"
        );
        assert_eq!(
            answer.sentence.as_deref(),
            Some("sent [secret registry/push#token]")
        );
    }

    /// A secret named anywhere but cmd.run's env would be an argument: it is
    /// refused, and nothing is read.
    #[tokio::test]
    async fn a_secret_named_outside_the_env_is_refused_unread() {
        for (tool, args) in [
            (
                "cmd.run",
                json!({ "command": "sh", "args": ["-c", "echo ((secret.a/b#c))"] }),
            ),
            ("cmd.run", json!({ "command": "((secret.a/b#c))" })),
            (
                "cmd.run",
                json!({ "command": "sh", "env_additions": { "((secret.a/b#c))": "x" } }),
            ),
            (
                "cmd.run",
                json!({ "command": "sh", "secrets": { "a/b#c": "x" } }),
            ),
            (
                "host.apply",
                json!({ "env_additions": { "T": "((secret.a/b#c))" } }),
            ),
        ] {
            let mut given = step(tool, args.clone());
            let before = given.clone();
            assert!(
                filled(Canaries::default(), &mut given).await.is_err(),
                "{tool} {args}"
            );
            assert_eq!(given, before, "a refused step is left as it was given");
        }
    }

    /// A run that may read no secret (a proposed one, a team Member's) runs
    /// no step naming one, and a node with no store runs none either; a step
    /// naming none needs neither.
    #[tokio::test]
    async fn a_run_that_reads_no_secret_runs_no_step_naming_one() {
        let naming = json!({ "command": "sh", "env_additions": { "T": "((secret.a/b#c))" } });
        let refusing = Canaries {
            refusal: Some("this run reads no vault"),
            ..Canaries::default()
        };
        let refused = filled(refusing, &mut step("cmd.run", naming.clone())).await;
        assert_eq!(refused.err().as_deref(), Some("this run reads no vault"));

        let (tenant, run) = (TenantId::system(), uuid::Uuid::nil());
        let mut named = step("cmd.run", naming);
        assert!(fill(None, &tenant, run, &mut named).await.is_err());
        let mut plain = step("cmd.run", json!({ "command": "uptime" }));
        assert!(fill(None, &tenant, run, &mut plain)
            .await
            .unwrap()
            .is_empty());
    }
}
