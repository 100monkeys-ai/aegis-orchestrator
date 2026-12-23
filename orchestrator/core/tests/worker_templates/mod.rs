// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! The template helpers of the Temporal worker, for the tests that render a
//! built-in workflow's templates as the worker does.
//!
//! In production the worker alone renders a workflow's states
//! (`aegis-temporal-worker` `src/workflows/aegis-workflow.ts`, the
//! `Handlebars.registerHelper` calls). Every test that stands in for it
//! registers its helpers here, so a helper the worker gains is added once.
//! The integration tests take this file as a module; the crate's own tests
//! read it as `crate::worker_templates` (`src/lib.rs`).
#![allow(dead_code)]

use handlebars::{Context, Handlebars, Helper, HelperResult, JsonRender, Output, RenderContext};
use serde_json::Value;

/// Registers the worker's helpers: `default`, `first_line`, `json`, `keys`,
/// `length`, `lower`, `trim` and `upper`.
pub fn register_worker_helpers(handlebars: &mut Handlebars<'_>) {
    handlebars.register_helper("default", Box::new(default_helper));
    handlebars.register_helper("first_line", Box::new(first_line_helper));
    handlebars.register_helper("json", Box::new(json_helper));
    handlebars.register_helper("keys", Box::new(keys_helper));
    handlebars.register_helper("length", Box::new(length_helper));
    handlebars.register_helper("lower", Box::new(lower_helper));
    handlebars.register_helper("trim", Box::new(trim_helper));
    handlebars.register_helper("upper", Box::new(upper_helper));
}

/// A helper's parameter, null when its path is missing.
fn param(h: &Helper<'_>, index: usize) -> Value {
    h.param(index)
        .map(|p| p.value().clone())
        .unwrap_or(Value::Null)
}

/// `{{default value fallback}}`: the fallback when the value is missing,
/// null or "".
fn default_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let value = param(h, 0);
    let chosen = if value.is_null() || value == "" {
        param(h, 1)
    } else {
        value
    };
    out.write(&chosen.render())?;
    Ok(())
}

/// `{{first_line text}}`: the text's first line, trimmed.
fn first_line_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let text = param(h, 0).render();
    out.write(text.lines().next().unwrap_or_default().trim())?;
    Ok(())
}

/// `{{json value}}`: `JSON.stringify(value)`.
fn json_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(&param(h, 0).to_string())?;
    Ok(())
}

/// `{{keys object}}`: an object's keys as a JSON array, a JSON string parsed
/// first; "[]" for anything else.
fn keys_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let mut value = param(h, 0);
    if let Value::String(text) = &value {
        value = serde_json::from_str(text).unwrap_or(Value::Null);
    }
    let keys: Vec<String> = value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    out.write(&serde_json::json!(keys).to_string())?;
    Ok(())
}

/// `{{length value}}`: an array's, a string's or an object's length, else 0.
fn length_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    let length = match param(h, 0) {
        Value::Array(items) => items.len(),
        Value::String(text) => text.encode_utf16().count(),
        Value::Object(fields) => fields.len(),
        _ => 0,
    };
    out.write(&length.to_string())?;
    Ok(())
}

/// `{{lower text}}`.
fn lower_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(&param(h, 0).render().to_lowercase())?;
    Ok(())
}

/// `{{trim text}}`.
fn trim_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(param(h, 0).render().trim())?;
    Ok(())
}

/// `{{upper text}}`.
fn upper_helper(
    h: &Helper<'_>,
    _: &Handlebars<'_>,
    _: &Context,
    _: &mut RenderContext<'_, '_>,
    out: &mut dyn Output,
) -> HelperResult {
    out.write(&param(h, 0).render().to_uppercase())?;
    Ok(())
}
