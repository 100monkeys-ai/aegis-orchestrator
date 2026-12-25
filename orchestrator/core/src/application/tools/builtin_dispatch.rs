// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
use crate::application::tool_invocation_service::ToolInvocationResult;
use crate::domain::dispatch::DispatchAction;
use crate::domain::execution::ExecutionId;
use crate::domain::seal_session::SealSessionError;
use crate::domain::security_context::capability::{default_env_var_denylist, env_var_denied};
use serde_json::Value;
use std::collections::HashMap;

/// Environment variable name prefixes that are always scrubbed before forwarding
/// env_additions to a dispatched exec.
const SCRUB_PREFIXES: &[&str] = &[
    "AWS_",
    "AZURE_",
    "GCP_",
    "GOOGLE_",
    "GITHUB_TOKEN",
    "CI_",
    "AEGIS_SECRET",
    "AEGIS_TOKEN",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
];

/// Encodes a `cmd.run` tool call into a `DispatchAction::Exec`, scrubbing
/// sensitive environment variable additions before dispatch.
pub struct DispatchEncoder;

impl DispatchEncoder {
    /// Filter `env_additions` against the built-in prefix denylist and the
    /// caller's `env_var_denylist` (an exact name, or a prefix ending in `*`,
    /// compared without case).
    pub fn scrub_env(
        env_additions: HashMap<String, String>,
        extra_denylist: &[String],
    ) -> HashMap<String, String> {
        env_additions
            .into_iter()
            .filter(|(key, _)| {
                !SCRUB_PREFIXES.iter().any(|p| key.starts_with(p))
                    && !env_var_denied(extra_denylist, key)
            })
            .collect()
    }

    /// Build a `DispatchAction::Exec` from the raw `cmd.run` tool call JSON args.
    ///
    /// No argument is dropped in silence. `args` and `env_additions` sent as a
    /// JSON-encoded string of the right shape are decoded and used; a field
    /// whose shape cannot be used is refused with a `MalformedPayload` naming
    /// the field and what was received, which the inner loop feeds back to the
    /// model as a tool error. An absent or `null` optional field takes its
    /// default.
    pub fn encode(
        args: &Value,
        env_denylist: &[String],
    ) -> Result<DispatchAction, SealSessionError> {
        refuse_arguments_not_taken(args)?;

        let command = match args.get("command") {
            Some(Value::String(s)) => s.clone(),
            None | Some(Value::Null) => {
                return Err(SealSessionError::MalformedPayload(
                    "cmd.run: missing required field 'command'".to_string(),
                ))
            }
            Some(other) => return Err(refuse("command", "a string", other)),
        };

        let extra_args = read_args(args.get("args"))?;

        let cwd = match args.get("cwd") {
            None | Some(Value::Null) => "/workspace".to_string(),
            Some(Value::String(s)) => s.clone(),
            Some(other) => return Err(refuse("cwd", "a string", other)),
        };

        let env_additions = read_env_additions(args.get("env_additions"))?;

        let timeout_secs = read_whole_number(
            "timeout_secs",
            args.get("timeout_secs"),
            600,
            u64::from(u32::MAX),
        )? as u32;

        let max_output_bytes = read_whole_number(
            "max_output_bytes",
            args.get("max_output_bytes"),
            1_048_576,
            u64::MAX,
        )?;

        let stdin = read_stdin(args.get("stdin"), max_output_bytes)?;

        Ok(DispatchAction::Exec {
            command,
            args: extra_args,
            cwd,
            env_additions: Self::scrub_env(env_additions, env_denylist),
            timeout_secs,
            max_output_bytes,
            stdin,
        })
    }
}

/// The arguments `cmd.run` takes, in the order a refusal names them.
const TAKEN_ARGUMENTS: &[&str] = &[
    "command",
    "args",
    "cwd",
    "env_additions",
    "stdin",
    "timeout_secs",
    "max_output_bytes",
];

/// Refuse a call naming an argument `cmd.run` does not take, rather than
/// drop it: a dropped `path` ran every command of the Forge run `7a237b3a`'s
/// coder in `/workspace`, with nothing telling the model so.
fn refuse_arguments_not_taken(args: &Value) -> Result<(), SealSessionError> {
    let Value::Object(map) = args else {
        return Ok(());
    };
    let mut not_taken: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|key| !TAKEN_ARGUMENTS.contains(key))
        .collect();
    if not_taken.is_empty() {
        return Ok(());
    }
    not_taken.sort_unstable();
    let quoted: Vec<String> = not_taken.iter().map(|key| format!("'{key}'")).collect();
    let (named, verb) = match quoted.as_slice() {
        [one] => (one.clone(), "is not an argument"),
        [rest @ .., last] => (
            format!("{} and {last}", rest.join(", ")),
            "are not arguments",
        ),
        [] => unreachable!("not_taken is not empty"),
    };
    let (taken_rest, taken_last) = TAKEN_ARGUMENTS.split_at(TAKEN_ARGUMENTS.len() - 1);
    Err(SealSessionError::MalformedPayload(format!(
        "cmd.run: {named} {verb} of cmd.run; its arguments are {} and {}, and the directory \
         a command runs in is cwd (/workspace when absent)",
        taken_rest.join(", "),
        taken_last[0]
    )))
}

/// The longest excerpt of a refused value quoted back in the error.
const RECEIVED_EXCERPT_CHARS: usize = 120;

/// Describe a received JSON value for a refusal: its JSON kind and an
/// excerpt of its text.
fn received(value: &Value) -> String {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    };
    let text = value.to_string();
    let excerpt: String = text.chars().take(RECEIVED_EXCERPT_CHARS).collect();
    let ellipsis = if text.chars().count() > RECEIVED_EXCERPT_CHARS {
        "…"
    } else {
        ""
    };
    format!("{kind}: {excerpt}{ellipsis}")
}

fn refuse(field: &str, expected: &str, value: &Value) -> SealSessionError {
    SealSessionError::MalformedPayload(format!(
        "cmd.run: '{field}' must be {expected}; received {}",
        received(value)
    ))
}

/// `args`: an array of strings, or a string holding the JSON of one.
fn read_args(value: Option<&Value>) -> Result<Vec<String>, SealSessionError> {
    const EXPECTED: &str = "an array of strings, such as [\"-c\", \"env\"]";
    let decoded;
    let array = match value {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(raw @ Value::String(s)) => {
            decoded =
                serde_json::from_str::<Value>(s).map_err(|_| refuse("args", EXPECTED, raw))?;
            match &decoded {
                Value::Array(items) => items,
                _ => return Err(refuse("args", EXPECTED, raw)),
            }
        }
        Some(other) => return Err(refuse("args", EXPECTED, other)),
    };
    array
        .iter()
        .enumerate()
        .map(|(i, item)| match item {
            Value::String(s) => Ok(s.clone()),
            other => Err(refuse(&format!("args[{i}]"), "a string", other)),
        })
        .collect()
}

/// `stdin`: a string written to the command's standard input, at most
/// `max_output_bytes` bytes of UTF-8 (AEGIS ADR-040, Update of 2026-10-06, R2
/// and R1c). The bootstrap trusts the bound and writes it whole.
fn read_stdin(
    value: Option<&Value>,
    max_output_bytes: u64,
) -> Result<Option<String>, SealSessionError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.len() as u64 > max_output_bytes {
                return Err(SealSessionError::MalformedPayload(format!(
                    "cmd.run: 'stdin' must be at most max_output_bytes ({max_output_bytes}) bytes \
                     of UTF-8; received a string of {} bytes",
                    text.len()
                )));
            }
            Ok(Some(text.clone()))
        }
        Some(other) => Err(refuse("stdin", "a string", other)),
    }
}

/// `env_additions`: an object whose values are strings (numbers and booleans
/// are taken as their text), or a string holding the JSON of one.
fn read_env_additions(value: Option<&Value>) -> Result<HashMap<String, String>, SealSessionError> {
    const EXPECTED: &str = "an object of string values, such as {\"NAME\": \"value\"}";
    let decoded;
    let object = match value {
        None | Some(Value::Null) => return Ok(HashMap::new()),
        Some(Value::Object(map)) => map,
        Some(raw @ Value::String(s)) => {
            decoded = serde_json::from_str::<Value>(s)
                .map_err(|_| refuse("env_additions", EXPECTED, raw))?;
            match &decoded {
                Value::Object(map) => map,
                _ => return Err(refuse("env_additions", EXPECTED, raw)),
            }
        }
        Some(other) => return Err(refuse("env_additions", EXPECTED, other)),
    };
    object
        .iter()
        .map(|(key, item)| {
            let text = match item {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                other => {
                    return Err(refuse(
                        &format!("env_additions.{key}"),
                        "a string, number or boolean",
                        other,
                    ))
                }
            };
            Ok((key.clone(), text))
        })
        .collect()
}

/// A whole, non-negative number no greater than `max`, given as a JSON number
/// or as a string of decimal digits.
fn read_whole_number(
    field: &str,
    value: Option<&Value>,
    default: u64,
    max: u64,
) -> Result<u64, SealSessionError> {
    let expected = format!("a whole number from 0 to {max}");
    let number = match value {
        None | Some(Value::Null) => return Ok(default),
        Some(raw @ Value::Number(n)) => n
            .as_u64()
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= max as f64)
                    .map(|f| f as u64)
            })
            .ok_or_else(|| refuse(field, &expected, raw))?,
        Some(raw @ Value::String(s)) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| refuse(field, &expected, raw))?,
        Some(other) => return Err(refuse(field, &expected, other)),
    };
    if number > max {
        return Err(refuse(field, &expected, value.unwrap_or(&Value::Null)));
    }
    Ok(number)
}

pub fn invoke_cmd_run(
    args: &Value,
    _execution_id: ExecutionId,
    context_denylist: &[String],
) -> Result<ToolInvocationResult, SealSessionError> {
    // Never an empty denylist: the default env_var_denylist always applies
    // (zaru ITEM-1482), and the context's own entries on top (ADR-040).
    let mut denylist = default_env_var_denylist();
    denylist.extend_from_slice(context_denylist);
    let action = DispatchEncoder::encode(args, &denylist)?;
    Ok(ToolInvocationResult::DispatchRequired(action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Exec {
        args: Vec<String>,
        cwd: String,
        env_additions: HashMap<String, String>,
        timeout_secs: u32,
        max_output_bytes: u64,
        stdin: Option<String>,
    }

    fn encode_ok(raw: Value) -> Exec {
        match DispatchEncoder::encode(&raw, &[]).expect("cmd.run call must encode") {
            DispatchAction::Exec {
                args,
                cwd,
                env_additions,
                timeout_secs,
                max_output_bytes,
                stdin,
                ..
            } => Exec {
                args,
                cwd,
                env_additions,
                timeout_secs,
                max_output_bytes,
                stdin,
            },
        }
    }

    /// The refusal text the model receives, for a call that must be refused.
    fn refusal(raw: Value) -> String {
        match DispatchEncoder::encode(&raw, &[]) {
            Err(SealSessionError::MalformedPayload(msg)) => msg,
            Err(other) => panic!("expected MalformedPayload, got {other:?}"),
            Ok(action) => panic!("expected a refusal, got {action:?}"),
        }
    }

    /// The exact arguments of the model's cmd.run call in production
    /// (execution 7661a39a, 2026-10-01T20:43:08Z, image sha-aa4c7e5).
    #[test]
    fn env_additions_as_json_string_from_production_call_is_decoded() {
        let raw: Value = serde_json::from_str(
            r#"{"command":"python /workspace/solution.py","env_additions":"{\"INTENT_INPUTS\": \"{\\\"text\\\":\\\"100monkeys\\\"}\"}"}"#,
        )
        .unwrap();
        let exec = encode_ok(raw);
        assert_eq!(
            exec.env_additions.get("INTENT_INPUTS").map(String::as_str),
            Some(r#"{"text":"100monkeys"}"#),
            "env_additions: {:?}",
            exec.env_additions
        );
    }

    /// The model's call of 2026-10-01T20:45:12Z in the same execution.
    #[test]
    fn args_as_json_string_of_array_is_decoded() {
        let raw: Value = serde_json::from_str(
            r#"{"args":"[\"-c\", \"env\"]","command":"sh","cwd":"/workspace","env_additions":"{\"INTENT_INPUTS\": \"{\\\"text\\\":\\\"100monkeys\\\"}\"}"}"#,
        )
        .unwrap();
        let exec = encode_ok(raw);
        assert_eq!(exec.args, vec!["-c".to_string(), "env".to_string()]);
        assert_eq!(exec.cwd, "/workspace");
        assert!(exec.env_additions.contains_key("INTENT_INPUTS"));
    }

    #[test]
    fn env_additions_string_that_is_not_a_json_object_is_refused() {
        for bad in [
            json!("INTENT_INPUTS=hello"),
            json!("[\"a\"]"),
            json!("\"x\""),
        ] {
            let msg = refusal(json!({"command": "env", "env_additions": bad}));
            assert!(msg.contains("env_additions"), "{msg}");
        }
    }

    #[test]
    fn args_array_holding_a_number_is_refused() {
        let msg = refusal(json!({"command": "echo", "args": ["a", 1]}));
        assert!(msg.contains("args"), "{msg}");
    }

    #[test]
    fn args_string_that_is_not_a_json_array_of_strings_is_refused() {
        for bad in [json!("-c env"), json!("[1, 2]"), json!("{\"a\":\"b\"}")] {
            let msg = refusal(json!({"command": "sh", "args": bad}));
            assert!(msg.contains("args"), "{msg}");
        }
    }

    #[test]
    fn env_additions_number_and_boolean_values_become_text() {
        let exec = encode_ok(json!({
            "command": "env",
            "env_additions": {"N": 3, "F": 1.5, "B": true}
        }));
        assert_eq!(exec.env_additions.get("N").map(String::as_str), Some("3"));
        assert_eq!(exec.env_additions.get("F").map(String::as_str), Some("1.5"));
        assert_eq!(
            exec.env_additions.get("B").map(String::as_str),
            Some("true")
        );
    }

    #[test]
    fn env_additions_value_that_is_not_text_number_or_boolean_is_refused() {
        for bad in [json!(null), json!(["x"]), json!({"y": "z"})] {
            let msg = refusal(json!({"command": "env", "env_additions": {"K": bad}}));
            assert!(msg.contains("env_additions"), "{msg}");
            assert!(msg.contains('K'), "{msg}");
        }
    }

    #[test]
    fn timeout_secs_as_numeric_string_is_used() {
        let exec = encode_ok(json!({"command": "sleep", "timeout_secs": "30"}));
        assert_eq!(exec.timeout_secs, 30);
    }

    #[test]
    fn timeout_secs_as_other_string_is_refused() {
        for bad in [json!("thirty"), json!("30s"), json!(true), json!(-1)] {
            let msg = refusal(json!({"command": "sleep", "timeout_secs": bad}));
            assert!(msg.contains("timeout_secs"), "{msg}");
        }
    }

    #[test]
    fn max_output_bytes_of_unusable_shape_is_refused() {
        let msg = refusal(json!({"command": "ls", "max_output_bytes": "lots"}));
        assert!(msg.contains("max_output_bytes"), "{msg}");
    }

    #[test]
    fn cwd_that_is_not_a_string_is_refused() {
        let msg = refusal(json!({"command": "ls", "cwd": 7}));
        assert!(msg.contains("cwd"), "{msg}");
    }

    #[test]
    fn object_and_array_forms_keep_working() {
        let exec = encode_ok(json!({
            "command": "cargo",
            "args": ["build", "--release"],
            "cwd": "/workspace/app",
            "env_additions": {"RUST_LOG": "debug", "AWS_SECRET": "x"},
            "timeout_secs": 120,
            "max_output_bytes": 4096
        }));
        assert_eq!(
            exec.args,
            vec!["build".to_string(), "--release".to_string()]
        );
        assert_eq!(exec.cwd, "/workspace/app");
        assert_eq!(exec.env_additions.len(), 1, "AWS_ prefix is scrubbed");
        assert_eq!(
            exec.env_additions.get("RUST_LOG").map(String::as_str),
            Some("debug")
        );
        assert_eq!(exec.timeout_secs, 120);
        assert_eq!(exec.max_output_bytes, 4096);
    }

    #[test]
    fn absent_and_null_optional_fields_take_their_defaults() {
        for raw in [
            json!({"command": "ls"}),
            json!({"command": "ls", "args": null, "cwd": null, "env_additions": null,
                   "timeout_secs": null, "max_output_bytes": null}),
        ] {
            let exec = encode_ok(raw);
            assert!(exec.args.is_empty());
            assert_eq!(exec.cwd, "/workspace");
            assert!(exec.env_additions.is_empty());
            assert_eq!(exec.timeout_secs, 600);
            assert_eq!(exec.max_output_bytes, 1_048_576);
            assert_eq!(exec.stdin, None);
        }
    }

    /// AEGIS ADR-040, Update of 2026-10-06, R2: the JSON a script reads on
    /// its standard input (execution 93637ef3, `unit-conversion-agent`).
    #[test]
    fn stdin_string_is_passed_through_whole() {
        let exec = encode_ok(json!({
            "command": "python3",
            "args": ["/workspace/convert.py"],
            "stdin": "{\"value\":43}"
        }));
        assert_eq!(exec.stdin.as_deref(), Some("{\"value\":43}"));
    }

    /// R1c: `stdin` is a string; any other shape is refused naming it.
    #[test]
    fn stdin_that_is_not_a_string_is_refused_naming_stdin() {
        for bad in [json!(43), json!({"value": 43}), json!(["a"]), json!(true)] {
            let msg = refusal(json!({"command": "cat", "stdin": bad}));
            assert!(
                msg.starts_with("cmd.run: 'stdin' must be a string; received "),
                "{msg}"
            );
        }
    }

    /// R1c: `stdin` is bounded by the dispatch's `max_output_bytes`, counted
    /// in bytes of UTF-8, not characters.
    #[test]
    fn stdin_over_max_output_bytes_is_refused_naming_stdin_and_the_bound() {
        // Five characters, ten bytes.
        let msg = refusal(json!({"command": "cat", "stdin": "ééééé", "max_output_bytes": 9}));
        assert_eq!(
            msg,
            "cmd.run: 'stdin' must be at most max_output_bytes (9) bytes of UTF-8; \
             received a string of 10 bytes"
        );
        let exec = encode_ok(json!({"command": "cat", "stdin": "ééééé", "max_output_bytes": 10}));
        assert_eq!(
            exec.stdin.as_deref(),
            Some("ééééé"),
            "at the bound it is passed"
        );
    }

    /// zaru ITEM-1482: `invoke_cmd_run` passes the default env_var_denylist,
    /// never an empty one, so a loader or tool-hijacking env addition never
    /// reaches the dispatched command, whatever its context.
    #[test]
    fn invoke_cmd_run_never_forwards_a_hijacking_env_addition() {
        let result = invoke_cmd_run(
            &json!({
                "command": "python run.py",
                "env_additions": {
                    "LD_PRELOAD": "/tmp/x.so",
                    "GIT_SSH_COMMAND": "sh",
                    "PATH": "/tmp",
                    "INTENT_INPUTS": "{}"
                }
            }),
            ExecutionId::new(),
            &[],
        )
        .expect("cmd.run call must encode");
        let ToolInvocationResult::DispatchRequired(DispatchAction::Exec { env_additions, .. }) =
            result
        else {
            panic!("expected an exec dispatch");
        };
        for key in ["LD_PRELOAD", "GIT_SSH_COMMAND", "PATH"] {
            assert!(
                !env_additions.contains_key(key),
                "{key} was forwarded: {env_additions:?}"
            );
        }
        assert_eq!(
            env_additions.get("INTENT_INPUTS").map(String::as_str),
            Some("{}")
        );
    }

    /// zaru ITEM-1482, ADR-040 §Environment Variable Scrubbing:
    /// `invoke_cmd_run` drops the names of the context's env_var_denylist on
    /// top of the default one.
    #[test]
    fn invoke_cmd_run_drops_the_context_env_var_denylist_names() {
        let result = invoke_cmd_run(
            &json!({
                "command": "python run.py",
                "env_additions": {
                    "DEPLOY_KEY": "x",
                    "VENDOR_TOKEN": "x",
                    "LD_PRELOAD": "/tmp/x.so",
                    "INTENT_INPUTS": "{}"
                }
            }),
            ExecutionId::new(),
            &["DEPLOY_KEY".to_string(), "VENDOR_*".to_string()],
        )
        .expect("cmd.run call must encode");
        let ToolInvocationResult::DispatchRequired(DispatchAction::Exec { env_additions, .. }) =
            result
        else {
            panic!("expected an exec dispatch");
        };
        for key in ["DEPLOY_KEY", "VENDOR_TOKEN", "LD_PRELOAD"] {
            assert!(
                !env_additions.contains_key(key),
                "{key} was forwarded: {env_additions:?}"
            );
        }
        assert_eq!(
            env_additions.get("INTENT_INPUTS").map(String::as_str),
            Some("{}")
        );
    }

    /// The inner loop classifies `MalformedPayload` as recoverable and feeds
    /// `Tool execution error: {e}` back to the model; the text it shows names
    /// the field and what was received.
    #[test]
    fn invoke_cmd_run_refusal_text_names_field_and_received_value() {
        let err = match invoke_cmd_run(
            &json!({"command": "env", "env_additions": "INTENT_INPUTS=x"}),
            ExecutionId::new(),
            &[],
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected a refusal"),
        };
        let shown = format!("Tool execution error: {err}");
        assert!(shown.contains("'env_additions'"), "{shown}");
        assert!(
            shown.contains("received a string: \"INTENT_INPUTS=x\""),
            "{shown}"
        );
    }

    #[test]
    fn command_that_is_not_a_string_is_refused_naming_command() {
        let msg = refusal(json!({"command": ["ls"]}));
        assert!(msg.contains("command"), "{msg}");
    }

    /// The Forge run `7a237b3a`'s coder (child `a02281f2`, 2026-10-13) sent
    /// `path` for the directory to run in; it was dropped and every command
    /// ran in `/workspace`. An argument `cmd.run` does not take is refused,
    /// naming it and the arguments it takes, `cwd` among them.
    #[test]
    fn an_argument_cmd_run_does_not_take_is_refused_naming_cwd() {
        let msg = refusal(json!({"command": "ls", "path": "/x"}));
        assert_eq!(
            msg,
            "cmd.run: 'path' is not an argument of cmd.run; its arguments are command, args, \
             cwd, env_additions, stdin, timeout_secs and max_output_bytes, and the directory \
             a command runs in is cwd (/workspace when absent)"
        );
    }

    /// Every argument it does not take is named, in order, once.
    #[test]
    fn several_arguments_cmd_run_does_not_take_are_each_named() {
        let msg = refusal(json!({"command": "ls", "workdir": "/x", "path": "/y", "cwd": "/z"}));
        assert!(
            msg.starts_with("cmd.run: 'path' and 'workdir' are not arguments of cmd.run; "),
            "{msg}"
        );
    }

    /// Each argument it takes, given together, is still accepted.
    #[test]
    fn every_argument_cmd_run_takes_is_accepted_together() {
        let exec = encode_ok(json!({
            "command": "cat",
            "args": ["-"],
            "cwd": "/workspace/app",
            "env_additions": {"RUST_LOG": "debug"},
            "stdin": "x",
            "timeout_secs": 5,
            "max_output_bytes": 10
        }));
        assert_eq!(exec.cwd, "/workspace/app");
        assert_eq!(exec.stdin.as_deref(), Some("x"));
    }
}
