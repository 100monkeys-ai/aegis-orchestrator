// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The built-in authoring agents update what already exists; they never skip it.
//!
//! `agent-creator-agent` used to answer a request for an agent that already
//! existed with a `skipped` entry, so the change the person asked for was
//! never registered. `workflow-creator-validator-agent` had no path for an
//! existing workflow at all: `aegis.workflow.create` answered a conflict and
//! the run ended unregistered. Both now export what exists, raise its
//! `metadata.version`, and register through the update tool.

use aegis_orchestrator::commands::builtins::{
    AGENT_GENERATOR_AGENT_TEMPLATE, WORKFLOW_CREATOR_AGENT_TEMPLATE,
};
use aegis_orchestrator_core::infrastructure::agent_manifest_parser::AgentManifestParser;

fn instruction(yaml: &str) -> String {
    AgentManifestParser::parse_yaml(yaml)
        .expect("built-in agent parses")
        .spec
        .task
        .and_then(|task| task.instruction)
        .expect("built-in agent has an instruction")
}

/// The instruction's text with its line breaks and indentation folded into
/// single spaces, split into sentences.
fn sentences(text: &str) -> Vec<String> {
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    folded
        .split(". ")
        .map(|sentence| sentence.to_string())
        .collect()
}

/// The sentences that speak of an existing agent or workflow.
fn about_existing(text: &str) -> Vec<String> {
    sentences(text)
        .into_iter()
        .filter(|sentence| sentence.contains("already exist"))
        .collect()
}

#[test]
fn agent_creator_never_answers_an_existing_agent_with_a_skipped_entry() {
    let text = instruction(AGENT_GENERATOR_AGENT_TEMPLATE);
    assert!(
        !text.contains("\"skipped\"") && !text.contains("skipped entry"),
        "agent-creator-agent still returns an existing agent as skipped"
    );
}

#[test]
fn agent_creator_updates_an_existing_agent_with_a_higher_version() {
    let text = instruction(AGENT_GENERATOR_AGENT_TEMPLATE);
    let existing = about_existing(&text);
    assert!(
        existing
            .iter()
            .any(|sentence| sentence.contains("`aegis.agent.update`")),
        "agent-creator-agent names no update for an agent that already exists: {existing:#?}"
    );
    assert!(
        existing
            .iter()
            .any(|sentence| sentence.contains("`metadata.version` higher than")),
        "agent-creator-agent does not raise the version of an agent it updates: {existing:#?}"
    );
    assert!(
        text.contains("Call `aegis.agent.export`"),
        "agent-creator-agent does not export the existing agent it updates"
    );
}

#[test]
fn workflow_creator_updates_an_existing_workflow_with_a_higher_version() {
    let text = instruction(WORKFLOW_CREATOR_AGENT_TEMPLATE);
    let existing = about_existing(&text);
    assert!(
        existing
            .iter()
            .any(|sentence| sentence.contains("`aegis.workflow.update`")),
        "workflow-creator-validator-agent names no update for a workflow that already exists: \
         {existing:#?}"
    );
    assert!(
        existing
            .iter()
            .any(|sentence| sentence.contains("`metadata.version` higher than")),
        "workflow-creator-validator-agent does not raise the version of a workflow it updates: \
         {existing:#?}"
    );
    assert!(
        text.contains("Call `aegis.workflow.export`"),
        "workflow-creator-validator-agent does not export the workflow it may update"
    );
}

/// The update path is validated as the create path is: no update without
/// re-validation.
#[test]
fn workflow_creator_validates_an_update_as_it_validates_a_create() {
    let text = instruction(WORKFLOW_CREATOR_AGENT_TEMPLATE);
    assert!(
        !text.contains("without complex re-validation"),
        "workflow-creator-validator-agent still lets an update skip validation"
    );
}

/// A create run of a workflow whose version is already registered ends
/// `not_created` with that reason; the agent takes the update path rather
/// than stopping.
#[test]
fn workflow_creator_takes_the_update_path_on_a_create_conflict() {
    let text = instruction(WORKFLOW_CREATOR_AGENT_TEMPLATE);
    assert!(
        sentences(&text)
            .iter()
            .any(|sentence| sentence.contains("already registered")
                && sentence.contains("update path")),
        "workflow-creator-validator-agent stops on a create conflict instead of updating"
    );
}
