// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Every built-in the daemon seeds names only tools an agent can call.
//!
//! The daemon seeds `BUILTIN_AGENTS` and `BUILTIN_WORKFLOWS` at startup
//! (`spec.deploy_builtins`). A built-in agent acts only through tools, and
//! three gates stand between its instruction and a tool:
//!
//! 1. The tool is in the catalogue the tool router lists. An execution whose
//!    agent declares a tool the router does not list is refused before it
//!    starts (`execution.rs`, step 1.5). The tools the facade dispatches
//!    without a catalogue row (`aegis.file.*`, `aegis.volume.*`,
//!    `aegis.script.*`, ...) are not listed, so an agent cannot declare them
//!    and they are not counted here.
//! 2. A declared tool is in the agent's own `spec.tools`: the SEAL session's
//!    allowed tool patterns are `spec.tools` whenever it is non-empty.
//! 3. The security context admits it; that list is node configuration and is
//!    not checked here.
//!
//! An instruction that tells the model to call a tool its agent cannot call
//! leaves the model to refuse the step, as `workflow-creator-validator-agent`
//! refused to register a workflow when its step 5 named
//! `aegis.workflow.validate`, a tool missing from its `spec.tools`.

use aegis_orchestrator::commands::builtins::{BUILTIN_AGENTS, BUILTIN_WORKFLOWS};
use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;
use aegis_orchestrator_core::infrastructure::tool_router::{builtin_families, ToolRouter};
use std::collections::BTreeSet;

/// The tools an agent may declare: what the tool router lists.
async fn catalogue() -> BTreeSet<String> {
    ToolRouter::new(ToolRouter::builtin_dispatchers())
        .list_tools()
        .await
        .expect("the tool router lists its tools")
        .into_iter()
        .map(|tool| tool.name)
        .collect()
}

/// A tool-shaped name found in a built-in's text, and whether the text
/// directs the model to call it (`call `<tool>``).
#[derive(Debug)]
struct Mention {
    name: String,
    called: bool,
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' || c == '.'
}

/// Every dotted name in `text` whose family (the part before the first dot)
/// is a builtin tool family. A name ending in `.*` is a pattern, not a tool,
/// and is skipped.
fn tool_mentions(text: &str, families: &[String]) -> Vec<Mention> {
    let chars: Vec<char> = text.chars().collect();
    let mut mentions = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !is_name_char(chars[i]) || (i > 0 && is_name_char(chars[i - 1])) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_name_char(chars[i]) {
            i += 1;
        }
        let raw: String = chars[start..i].iter().collect();
        if chars.get(i) == Some(&'*') {
            continue;
        }
        let name = raw.trim_end_matches('.');
        let Some((family, rest)) = name.split_once('.') else {
            continue;
        };
        if rest.is_empty() || !families.iter().any(|f| f == family) {
            continue;
        }
        let before: String = chars[..start].iter().collect();
        let before = before.to_ascii_lowercase();
        let called = ["call `", "calls `", "calling `"]
            .iter()
            .any(|lead| before.ends_with(lead));
        mentions.push(Mention {
            name: name.to_string(),
            called,
        });
    }
    mentions
}

#[tokio::test]
async fn every_seeded_builtin_names_only_tools_that_exist() {
    let catalogue = catalogue().await;
    let families = builtin_families();
    let mut wrong = Vec::new();

    for (name, yaml) in BUILTIN_AGENTS {
        for mention in tool_mentions(yaml, &families) {
            if !catalogue.contains(&mention.name) {
                wrong.push(format!(
                    "agent {name} names `{}`, which is not a tool",
                    mention.name
                ));
            }
        }
    }
    for (name, yaml) in BUILTIN_WORKFLOWS {
        for mention in tool_mentions(yaml, &families) {
            if !catalogue.contains(&mention.name) {
                wrong.push(format!(
                    "workflow {name} names `{}`, which is not a tool",
                    mention.name
                ));
            }
        }
    }

    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn every_seeded_agent_declares_only_tools_that_exist() {
    let catalogue = catalogue().await;
    let mut wrong = Vec::new();

    for (name, yaml) in BUILTIN_AGENTS {
        let manifest = AgentManifestParser::parse_yaml(yaml)
            .unwrap_or_else(|e| panic!("built-in agent {name} parses: {e:#}"));
        for tool in &manifest.spec.tools {
            if !catalogue.contains(tool) {
                wrong.push(format!(
                    "agent {name} declares `{tool}` in spec.tools, which is not a tool"
                ));
            }
        }
    }

    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The `call `<tool>`` phrases in a built-in's instruction that are not
/// addressed to that agent: text it is told to write into, or require of,
/// the instruction of an agent it generates or judges. Each entry is an
/// (agent, tool) pair; an entry whose phrase is gone fails the test, so the
/// list cannot go stale.
const QUOTED_FOR_ANOTHER_AGENT: &[(&str, &str)] = &[
    // The example instruction it gives for an attachment-consuming agent.
    ("workflow-creator-validator-agent", "aegis.attachment.read"),
    ("workflow-generator-planner-agent", "aegis.attachment.read"),
    // What a judged agent's instruction must tell its own model to do.
    ("agent-generator-judge", "cmd.run"),
];

#[tokio::test]
async fn every_tool_a_seeded_agent_is_told_to_call_is_in_its_spec_tools() {
    let families = builtin_families();
    let mut wrong = Vec::new();
    let mut quoted_seen = BTreeSet::new();

    for (name, yaml) in BUILTIN_AGENTS {
        let manifest = AgentManifestParser::parse_yaml(yaml)
            .unwrap_or_else(|e| panic!("built-in agent {name} parses: {e:#}"));
        // An empty spec.tools falls back to the security context's tools.
        if manifest.spec.tools.is_empty() {
            continue;
        }
        let instruction = manifest
            .spec
            .task
            .as_ref()
            .and_then(|task| task.instruction.as_deref())
            .unwrap_or_default();
        for mention in tool_mentions(instruction, &families) {
            if !mention.called || manifest.spec.tools.contains(&mention.name) {
                continue;
            }
            let pair = (*name, mention.name.as_str());
            if QUOTED_FOR_ANOTHER_AGENT.contains(&pair) {
                quoted_seen.insert((name.to_string(), mention.name.clone()));
                continue;
            }
            wrong.push(format!(
                "agent {name} is told to call `{}`, which is not in its spec.tools",
                mention.name
            ));
        }
    }
    for (agent, tool) in QUOTED_FOR_ANOTHER_AGENT {
        if !quoted_seen.contains(&(agent.to_string(), tool.to_string())) {
            wrong.push(format!(
                "QUOTED_FOR_ANOTHER_AGENT lists ({agent}, {tool}), which no instruction quotes now"
            ));
        }
    }

    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Guard: the scanner finds what the three tests depend on it finding.
#[test]
fn the_scanner_finds_called_tools_and_skips_patterns() {
    let families = vec!["aegis".to_string(), "fs".to_string()];
    let found = tool_mentions(
        "1. Call `aegis.workflow.export` with a name. Use `fs.*` freely, \
         then aegis.schema.get. Not filesystem.write.",
        &families,
    );
    let names: Vec<(&str, bool)> = found.iter().map(|m| (m.name.as_str(), m.called)).collect();
    assert_eq!(
        names,
        vec![("aegis.workflow.export", true), ("aegis.schema.get", false)]
    );
}
