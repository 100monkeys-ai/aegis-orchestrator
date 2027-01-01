// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Prompt Template Engine
//!
//! This module provides template rendering functionality for agent prompts,
//! using Handlebars for template-variable substitution.
//!
//! # Architecture
//!
//! - **Layer:** Infrastructure
//! - **Purpose:** Transform templates with template variables into final prompts
//! - **Integration:** Agent task.prompt_template → LLM input
//!
//! # Supported Placeholders
//!
//! - `{{intent}}` - Caller-supplied free-text intent (ADR-092)
//! - `{{instruction}}` - Agent's task instruction
//! - `{{input}}` - User input (always rendered as a string; objects are JSON-serialized)
//! - `{{input.KEY}}` - One field of a structured input (ADR-092 D9)
//! - `{{iteration_number}}` - Current iteration count
//! - `{{previous_error}}` - Error from previous iteration
//! - `{{context}}` - Concatenated context attachments
//!
//! # Usage
//!
//! ```ignore
//! use prompt_template_engine::PromptTemplateEngine;
//!
//! let engine = PromptTemplateEngine::new();
//! let prompt = engine.render(
//!     "Task: {{instruction}}\n\nUser: {{input}}",
//!     &context,
//! ).await?;
//! ```

use anyhow::{Context, Result};

use crate::infrastructure::template_rendering::{self, MissingKey, NotRendered, Whole};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

// ============================================================================
// Template Context
// ============================================================================

/// Context data for prompt template rendering
///
/// The first-class fields serialize as `null` when unset rather than being
/// left out: rendering is strict (AEGIS DEC-31 c3), and a declared variable
/// with no value this time (`{{intent}}` with no intent, `{{previous_error}}`
/// on the first iteration) renders empty, while a key the context does not
/// declare at all (a typo) fails.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PromptContext {
    /// Caller-supplied intent (free-text steering for the LLM). Rendered as
    /// `{{intent}}` in the prompt template (ADR-092).
    pub intent: Option<String>,

    /// Agent's task instruction
    pub instruction: Option<String>,

    /// User input for this execution, as `PromptContext::input()` keeps it: an
    /// object with fields stays one, so `{{input.KEY}}` resolves; anything
    /// else is text. `{{input}}` on its own writes an object as its full JSON
    /// text, never Handlebars' `[object]` (ADR-092).
    pub input: Option<serde_json::Value>,

    /// The text that `{{input}}` on its own writes in place of the JSON text
    /// of `input`: an input that arrived as text and is a JSON object keeps
    /// its text as it was written (`PromptContext::input_text_with_fields()`).
    /// It is no variable of the template.
    #[serde(skip)]
    pub input_text: Option<String>,

    /// Current iteration number (1-based)
    pub iteration_number: Option<u32>,

    /// Error message from previous iteration
    pub previous_error: Option<String>,

    /// Concatenated context attachments
    pub context: Option<String>,

    /// Additional custom fields
    #[serde(flatten)]
    pub extras: HashMap<String, serde_json::Value>,
}

impl PromptContext {
    /// Create a new empty context
    pub fn new() -> Self {
        Self {
            intent: None,
            instruction: None,
            input: None,
            input_text: None,
            iteration_number: None,
            previous_error: None,
            context: None,
            extras: HashMap::new(),
        }
    }

    /// Builder-style setter for intent (ADR-092)
    pub fn intent(mut self, intent: impl Into<String>) -> Self {
        self.intent = Some(intent.into());
        self
    }

    /// Builder-style setter for instruction
    pub fn instruction(mut self, instruction: impl Into<String>) -> Self {
        self.instruction = Some(instruction.into());
        self
    }

    /// Builder-style setter for input.
    ///
    /// Accepts a `serde_json::Value`. A string, and an object with fields, are
    /// passed through unchanged; other values (an empty object, arrays,
    /// numbers, booleans) are serialized to a JSON string. Either way
    /// `{{input}}` renders the full JSON text of a structured input, and
    /// `{{input.KEY}}` a field of an object.
    pub fn input(mut self, input: serde_json::Value) -> Self {
        let kept = match &input {
            serde_json::Value::String(_) => true,
            serde_json::Value::Object(fields) => !fields.is_empty(),
            _ => false,
        };
        let normalized = if kept {
            input
        } else {
            serde_json::Value::String(
                serde_json::to_string(&input)
                    .unwrap_or_else(|_| "[unserializable input]".to_string()),
            )
        };
        self.input = Some(normalized);
        self.input_text = None;
        self
    }

    /// Builder-style setter for an input that arrived as text and is a JSON
    /// object: `{{input.KEY}}` reads `fields`, and `{{input}}` on its own
    /// writes `text` as it is. With no fields the input is the text alone.
    pub fn input_text_with_fields(
        mut self,
        text: impl Into<String>,
        fields: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        let text = text.into();
        if fields.is_empty() {
            return self.input(serde_json::Value::String(text));
        }
        self.input = Some(serde_json::Value::Object(fields));
        self.input_text = Some(text);
        self
    }

    /// Builder-style setter for iteration number
    pub fn iteration_number(mut self, number: u32) -> Self {
        self.iteration_number = Some(number);
        self
    }

    /// Builder-style setter for previous error
    pub fn previous_error(mut self, error: impl Into<String>) -> Self {
        self.previous_error = Some(error.into());
        self
    }

    /// Builder-style setter for context
    pub fn context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    /// Add extra field
    pub fn extra(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.extras.insert(key.into(), value);
        self
    }
}

impl Default for PromptContext {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Template Engine
// ============================================================================

pub struct PromptTemplateEngine;

impl PromptTemplateEngine {
    /// Create a new template engine
    pub fn new() -> Self {
        Self
    }

    /// Render a template with context
    ///
    /// # Example
    /// ```ignore
    /// let engine = PromptTemplateEngine::new();
    /// let context = PromptContext::new()
    ///     .instruction("Summarize emails")
    ///     .input(serde_json::Value::String("user@example.com".to_string()));
    ///
    /// let prompt = engine.render("Task: {{instruction}}\nUser: {{input}}", &context)?;
    /// ```
    ///
    /// A template that fails to render (a missing key in strict mode, or bad
    /// syntax) answers the error placeholder and logs the error with its
    /// template, so the execution goes on with a visible failure rather than
    /// failing or silently blanking (AEGIS DEC-31 c3).
    ///
    /// Rendering is strict (AEGIS DEC-31 c3, CLAUSE-474), so a missing key
    /// such as the typo `{{GENRATE.output}}` fails; a missing key inside a
    /// helper's parameter (`{{#if x}}`) stays falsy.
    ///
    /// A template over a limit ([`template_rendering`]) is an error.
    ///
    /// `{{input}}` on its own writes a structured input whole, as its JSON
    /// text ([`Whole`]); `{{input.KEY}}` reads a field of it (ADR-092 D9).
    pub fn render(&self, template: &str, context: &PromptContext) -> Result<String> {
        let input = Whole {
            key: "input",
            text: context.input_text.as_deref(),
        };
        match template_rendering::render_whole(template, context, MissingKey::Fails, input) {
            Ok(text) => Ok(text),
            Err(NotRendered::Refused(refusal)) => Err(Self::refused(&refusal)),
            Err(NotRendered::Failed(e)) => Ok(render_error_placeholder(template, &e)),
        }
    }

    fn refused(refusal: &str) -> anyhow::Error {
        anyhow::anyhow!("the prompt template cannot be used: {refusal}")
    }

    /// Render template from agent manifest (with fallback)
    ///
    /// If no template is provided, uses a default format.
    pub fn render_with_fallback(
        &self,
        template: Option<&str>,
        context: &PromptContext,
    ) -> Result<String> {
        let template = template.unwrap_or(Self::default_template());
        self.render(template, context)
    }

    /// Get the default prompt template
    pub fn default_template() -> &'static str {
        "{{#if instruction}}Task: {{instruction}}\n\n{{/if}}{{#if intent}}Intent: {{intent}}\n\n{{/if}}{{#if input}}Input: {{input}}{{/if}}"
    }

    /// Validate template syntax without rendering
    pub fn validate_template(&self, template: &str) -> Result<()> {
        if let Some(refusal) = crate::domain::template_shape::refusal(template) {
            return Err(Self::refused(&refusal));
        }
        // Try to compile the template
        handlebars::template::Template::compile(template)
            .map(|_| ())
            .context("Invalid Handlebars template syntax")
    }
}

impl Default for PromptTemplateEngine {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Convenience Functions
// ============================================================================

/// The answer of a template that failed to render (AEGIS DEC-31 c3,
/// CLAUSE-474; ADR-031 "Error Handling Strategy"): the error is logged with
/// its template, and `{{ ERROR: <error> }}` stands in for the rendered text.
pub fn render_error_placeholder(template: &str, error: &impl std::fmt::Display) -> String {
    tracing::error!(template = template, error = %error, "Template rendering failed");
    format!("{{{{ ERROR: {error} }}}}")
}

/// Render a template string with a simple key-value map
pub fn render_simple(template: &str, vars: &HashMap<String, String>) -> Result<String> {
    let engine = PromptTemplateEngine::new();
    let mut context = PromptContext::new();

    for (key, value) in vars {
        context
            .extras
            .insert(key.clone(), serde_json::Value::String(value.clone()));
    }

    engine.render(template, &context)
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_basic_rendering() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .instruction("Write a function")
            .input(serde_json::Value::String("add two numbers".to_string()));

        let template = "Task: {{instruction}}\nInput: {{input}}";
        let result = engine.render(template, &context).unwrap();

        assert!(result.contains("Write a function"));
        assert!(result.contains("add two numbers"));
    }

    /// A structured input's fields resolve by name, and the input on its own
    /// is its JSON text (ADR-092 D9).
    #[test]
    fn a_structured_inputs_fields_resolve_and_the_input_alone_is_its_json_text() {
        let engine = PromptTemplateEngine::new();
        let input = serde_json::json!({
            "repo_url": "https://example.test/a?b=1&c=2",
            "options": { "depth": 3 },
        });
        let context = PromptContext::new().input(input.clone());

        assert_eq!(
            engine
                .render("{{input.repo_url}}|{{input.options.depth}}", &context)
                .unwrap(),
            "https://example.test/a?b=1&c=2|3"
        );
        let whole = engine.render("{{input}}", &context).unwrap();
        assert_eq!(whole, serde_json::to_string(&input).unwrap());
        assert_eq!(
            engine
                .render(PromptTemplateEngine::default_template(), &context)
                .unwrap(),
            format!("Input: {whole}")
        );
        let missing = engine.render("{{input.no_such_field}}", &context).unwrap();
        assert!(missing.starts_with("{{ ERROR: "), "{missing}");
    }

    /// An input that is no object with fields renders as it did: text as it
    /// is, an empty object, a list and a number as their JSON text.
    #[test]
    fn an_input_without_fields_renders_as_text() {
        let engine = PromptTemplateEngine::new();
        for (input, text) in [
            (serde_json::json!("plain \"text\""), "plain \"text\""),
            (serde_json::json!({}), "{}"),
            (serde_json::json!([1, "two"]), "[1,\"two\"]"),
            (serde_json::json!(7), "7"),
        ] {
            let context = PromptContext::new().input(input);
            assert_eq!(
                engine
                    .render("{{#if input}}{{input}}{{/if}}", &context)
                    .unwrap(),
                text
            );
        }
    }

    /// Every variable an agent shares with a workflow resolves, and the
    /// caller-input names the shared namespace replaced do not (ADR-092 D9).
    #[test]
    fn each_shared_variable_resolves_and_the_removed_names_do_not() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .intent("the intent")
            .instruction("the instruction")
            .input(serde_json::json!({ "key": "the field" }))
            .iteration_number(2)
            .previous_error("the error")
            .context("the context");
        for (template, text) in [
            ("{{intent}}", "the intent"),
            ("{{input}}", "{\"key\":\"the field\"}"),
            ("{{input.key}}", "the field"),
            ("{{instruction}}", "the instruction"),
            ("{{iteration_number}}", "2"),
            ("{{previous_error}}", "the error"),
            ("{{context}}", "the context"),
        ] {
            assert_eq!(
                engine.render(template, &context).unwrap(),
                text,
                "{template}"
            );
        }
        for template in [
            "{{workflow.task}}",
            "{{workflow.intent}}",
            "{{workflow.inputs.key}}",
        ] {
            let text = engine.render(template, &context).unwrap();
            assert!(text.starts_with("{{ ERROR: "), "{template}: {text}");
        }
    }

    /// `{{input}}` is the one name that is written whole: with something
    /// handed to it, or as a block, it is no helper a template may call.
    #[test]
    fn the_input_is_no_helper_a_template_may_call() {
        let engine = PromptTemplateEngine::new();
        let input = serde_json::json!({ "key": "the field" });
        let context = PromptContext::new().input(input);
        for template in ["{{input instruction}}", "{{#input}}text{{/input}}"] {
            let text = engine.render(template, &context).unwrap();
            assert!(text.starts_with("{{ ERROR: "), "{template}: {text}");
        }
    }

    #[test]
    fn test_iteration_context() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .instruction("Fix the error")
            .iteration_number(3)
            .previous_error("SyntaxError: invalid syntax");

        let template =
            "Attempt {{iteration_number}}: {{instruction}}\nPrevious error: {{previous_error}}";
        let result = engine.render(template, &context).unwrap();

        assert!(result.contains("Attempt 3"));
        assert!(result.contains("SyntaxError"));
    }

    /// AEGIS DEC-31 c3 (CLAUSE-474): rendering is strict, so a key the
    /// context does not hold (the typo `{{GENRATE.output}}`) fails instead of
    /// rendering empty, and the failure answers the error placeholder rather
    /// than failing the execution.
    #[test]
    fn a_missing_key_renders_the_error_placeholder_not_empty() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .instruction("Test")
            .extra("GENERATE", serde_json::json!({ "output": "draft" }));

        let result = engine
            .render("Review: {{GENRATE.output}}", &context)
            .expect("a strict failure answers the placeholder, not an error");

        assert!(
            result.starts_with("{{ ERROR: ") && result.ends_with(" }}"),
            "a missing key must render the error placeholder, got: {result:?}"
        );
        assert!(
            result.contains("GENRATE"),
            "the placeholder names what failed, got: {result:?}"
        );
    }

    /// A stored template whose shape is not taken fails its own rendering,
    /// with the sentence, and is never handed to the engine.
    #[test]
    fn a_prompt_template_with_parts_fails_its_rendering() {
        let template = "{{#*inline \"note\"}}a note{{/inline}}{{> note}}";
        let engine = PromptTemplateEngine::new();
        let err = engine
            .render(template, &PromptContext::new().instruction("Test"))
            .expect_err("a template with parts is not rendered")
            .to_string();
        assert!(err.contains("parts"), "{err}");
        assert!(engine.validate_template(template).is_err());
    }

    /// A prompt over a limit fails its rendering; it is no placeholder the
    /// run goes on with.
    #[test]
    fn a_prompt_over_a_limit_fails_its_rendering() {
        let input = serde_json::Value::String("x".repeat(1024 * 1024));
        let err = PromptTemplateEngine::new()
            .render(
                &"{{input}}".repeat(9),
                &PromptContext::new().instruction("Test").input(input),
            )
            .expect_err("a prompt of 9 MiB is not rendered")
            .to_string();
        assert!(err.contains("longer than 8 MiB"), "{err}");
    }

    /// A first-class variable left unset (no `intent`, no `previous_error` on
    /// the first iteration) is declared by the context, so it renders empty
    /// in strict mode: only a key outside the context is missing.
    #[test]
    fn an_unset_first_class_variable_renders_empty_in_strict_mode() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new().instruction("Test");

        let result = engine
            .render(
                "Task: {{instruction}}|{{input}}|{{intent}}|{{previous_error}}|{{context}}|{{iteration_number}}",
                &context,
            )
            .unwrap();

        assert_eq!(result, "Task: Test|||||");
    }

    /// A missing key inside a helper's parameter (`#if`) is not a failure:
    /// the default template and `done_when` counts test optional values so.
    #[test]
    fn a_missing_key_in_an_if_is_falsy_in_strict_mode() {
        let engine = PromptTemplateEngine::new();
        let result = engine
            .render(
                "{{#if ANALYZE.output.acceptance_criteria}}{{len ANALYZE.output.acceptance_criteria}}{{/if}}",
                &PromptContext::new(),
            )
            .unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn test_conditional_rendering() {
        let engine = PromptTemplateEngine::new();

        // With instruction
        let context = PromptContext::new().instruction("Test instruction");
        let template = "{{#if instruction}}Has instruction: {{instruction}}{{/if}}";
        let result = engine.render(template, &context).unwrap();
        assert!(result.contains("Has instruction: Test instruction"));

        // Without instruction
        let context = PromptContext::new();
        let result = engine.render(template, &context).unwrap();
        assert_eq!(result, "");
    }

    #[test]
    fn test_default_template() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .instruction("Test task")
            .input(serde_json::Value::String("Test input".to_string()));

        let result = engine
            .render(PromptTemplateEngine::default_template(), &context)
            .unwrap();

        assert!(result.contains("Test task"));
        assert!(result.contains("Test input"));
    }

    #[test]
    fn test_fallback_rendering() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new()
            .instruction("Test")
            .input(serde_json::Value::String("input".to_string()));

        // No template provided - should use default
        let result = engine.render_with_fallback(None, &context).unwrap();
        assert!(result.contains("Test"));

        // With template - should use provided
        let result = engine
            .render_with_fallback(Some("Custom: {{instruction}}"), &context)
            .unwrap();
        assert!(result.contains("Custom:"));
    }

    #[test]
    fn test_validate_template() {
        let engine = PromptTemplateEngine::new();

        // Valid template
        assert!(engine.validate_template("{{instruction}}").is_ok());

        // Invalid template (unclosed bracket)
        assert!(engine.validate_template("{{instruction").is_err());
    }

    #[test]
    fn test_extra_fields() {
        let engine = PromptTemplateEngine::new();
        let context = PromptContext::new().extra(
            "custom_field",
            serde_json::Value::String("custom value".to_string()),
        );

        let template = "Custom: {{custom_field}}";
        let result = engine.render(template, &context).unwrap();

        assert!(result.contains("custom value"));
    }

    #[test]
    fn test_render_simple() {
        let mut vars = HashMap::new();
        vars.insert("name".to_string(), "Alice".to_string());
        vars.insert("age".to_string(), "30".to_string());

        let template = "Name: {{name}}, Age: {{age}}";
        let result = render_simple(template, &vars).unwrap();

        assert!(result.contains("Alice"));
        assert!(result.contains("30"));
    }
}
