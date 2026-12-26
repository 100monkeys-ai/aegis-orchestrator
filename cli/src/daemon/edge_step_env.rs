// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The environment of a `cmd.run` on an edge daemon (AEGIS ADR-162 D10, zaru
//! ITEM-818): its `env_additions`, each `((secret.PATH#FIELD))` in them filled
//! from the values the orchestrator sent beside them in the sealed command.
//! A value goes into the child's environment and nowhere else: never its
//! arguments, never this host's disk or log, and it is scrubbed from what the
//! child prints before any of it leaves the host. The security context has
//! already refused a name that would make the command run something else
//! (`env_var_denylist`).

use std::collections::HashMap;

use aegis_orchestrator_core::domain::workspace_secrets::{
    render, scrub_lines, SecretRef, EDGE_STEP_SECRETS_ARG,
};
use serde_json::Value;

/// What a `cmd.run` adds to its child's environment. It holds secret values,
/// so it has no `Debug`.
pub struct StepEnv {
    vars: Vec<(String, String)>,
    secrets: HashMap<SecretRef, String>,
}

impl StepEnv {
    /// Read from the command's arguments; the refusal is a sentence naming
    /// the variable or the reference, never a value.
    pub fn from_args(args: &Value) -> Result<Self, String> {
        let mut secrets = HashMap::new();
        match args.get(EDGE_STEP_SECRETS_ARG) {
            None | Some(Value::Null) => {}
            Some(Value::Object(sent)) => {
                for (name, value) in sent {
                    let reference = SecretRef::parse(name)
                        .ok_or_else(|| format!("the secret {name:?} is not PATH#FIELD"))?;
                    let value = value
                        .as_str()
                        .ok_or_else(|| format!("the secret {name} is not text"))?;
                    secrets.insert(reference, value.to_string());
                }
            }
            Some(_) => return Err(format!("{EDGE_STEP_SECRETS_ARG} must be an object")),
        }
        let mut vars = Vec::new();
        match args.get("env_additions") {
            None | Some(Value::Null) => {}
            Some(Value::Object(additions)) => {
                for (name, value) in additions {
                    if name.is_empty() || name.contains(['=', '\0']) {
                        return Err(format!("{name:?} is not an environment variable's name"));
                    }
                    let value = value
                        .as_str()
                        .ok_or_else(|| format!("env_additions' {name} must be a string"))?;
                    let value = render(value, &secrets)?;
                    if value.contains('\0') {
                        return Err(format!("env_additions' {name} holds a NUL character"));
                    }
                    vars.push((name.clone(), value));
                }
            }
            Some(_) => return Err("env_additions must be an object of strings".to_string()),
        }
        Ok(Self { vars, secrets })
    }

    /// Each variable's name and value.
    pub fn vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// One line of the child's output, with every secret value replaced by
    /// its reference.
    pub fn scrub(&self, line: &str) -> String {
        scrub_lines(line, &self.secrets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn vars(env: &StepEnv) -> Vec<(String, String)> {
        let mut vars: Vec<(String, String)> = env
            .vars()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        vars.sort();
        vars
    }

    /// A reference is filled from the values sent beside it, and the value
    /// is scrubbed from what the step prints.
    #[test]
    fn a_reference_is_filled_and_its_value_scrubbed() {
        let env = StepEnv::from_args(&json!({
            "command": "make",
            "env_additions": { "PLAIN": "1", "TOKEN": "Bearer ((secret.registry/push#token))" },
            "secrets": { "registry/push#token": "canary-818" },
        }))
        .unwrap();
        assert_eq!(
            vars(&env),
            [
                ("PLAIN".to_string(), "1".to_string()),
                ("TOKEN".to_string(), "Bearer canary-818".to_string()),
            ]
        );
        assert_eq!(
            env.scrub("got canary-818"),
            "got [secret registry/push#token]"
        );
        assert!(vars(&StepEnv::from_args(&json!({ "command": "make" })).unwrap()).is_empty());
    }

    /// A reference no value came for, a name no process may be given, or a
    /// value that is not text runs nothing, and the refusal names no value.
    #[test]
    fn an_env_that_cannot_be_filled_is_refused() {
        for (env, secrets) in [
            (json!({ "T": "((secret.a/b#c))" }), json!({})),
            (json!({ "A=B": "x" }), json!({})),
            (json!({ "": "x" }), json!({})),
            (json!({ "T": 1 }), json!({})),
            (json!("T=1"), json!({})),
            (
                json!({ "T": "((secret.a/b#c))" }),
                json!({ "a/b#c": "canary\u{0}818" }),
            ),
            (json!({}), json!({ "../x": "canary-818" })),
            (json!({}), json!({ "a/b#c": ["canary-818"] })),
        ] {
            let args = json!({ "command": "make", "env_additions": env, "secrets": secrets });
            let refused = StepEnv::from_args(&args).err().expect("refused");
            assert!(!refused.contains("canary"), "{refused}");
        }
    }
}
