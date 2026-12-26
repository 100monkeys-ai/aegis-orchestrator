// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Rendering a manifest's template
//!
//! The one place that hands a manifest's template to Handlebars: an agent's
//! prompt, `done_when`, an output handler's text. The template's shape is
//! checked first ([`crate::domain::template_shape`]). Then its text and the
//! number of times its blocks are filled in are held to a limit while it
//! renders, so a template asks for a bounded amount of work whatever its data.
//!
//! A value that a tag names is lent to it, and written into the text one at a
//! time. What a tag is handed as a copy (a value looked up in brackets, a
//! loop's key, a quoted text) is small ([`MAX_COPIED_BYTES`]).
//!
//! Nothing is escaped: a prompt and a webhook's body are plain text or JSON,
//! and backticks, quotes and angle brackets reach them as they are.

use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use handlebars::template::TemplateElement;
use handlebars::{
    Context, Handlebars, Helper, HelperDef, HelperResult, JsonRender, Output, RenderContext,
    RenderError, RenderErrorReason, ScopedJson, Template,
};
use serde::Serialize;
use serde_json::Value;

/// The longest text a template may render to, in bytes: 8 MiB.
pub const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// How often a template's blocks may be filled in, all of them together: each
/// round of an `{{#each}}` and each `{{#if}}` that is taken counts one.
pub const MAX_FILLED_BLOCKS: usize = 200_000;

/// The longest text that a lookup in brackets gives, and the longest key of
/// data that a template with blocks reads, in bytes: 1 KiB.
pub const MAX_COPIED_BYTES: usize = 1024;

/// How long a template may render; read whenever a block was filled in.
const MAX_TIME: Duration = Duration::from_secs(5);

/// The helper that counts, called at the end of every block's body.
const COUNT: &str = "aegis_block_filled";

/// What a key that the data does not have renders to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingKey {
    /// An error (AEGIS DEC-31 c3).
    Fails,
    IsBlank,
}

#[derive(Debug, thiserror::Error)]
pub enum NotRendered {
    /// The template is over a limit; the sentence is for its author.
    #[error("{0}")]
    Refused(String),
    /// Handlebars could not read or render it.
    #[error(transparent)]
    Failed(#[from] RenderError),
}

/// `template` rendered with `data`.
pub fn render<T: Serialize>(
    template: &str,
    data: &T,
    missing: MissingKey,
) -> Result<String, NotRendered> {
    if let Some(refusal) = crate::domain::template_shape::refusal(template) {
        return Err(NotRendered::Refused(refusal));
    }
    let mut template = Template::compile(template).map_err(RenderError::from)?;
    let counted = Template::compile(&format!("{{{{{COUNT}}}}}")).map_err(RenderError::from)?;
    count_blocks(&mut template, &counted.elements);
    let has_blocks = template
        .elements
        .iter()
        .any(|element| matches!(element, TemplateElement::HelperBlock(_)));
    let data = Context::wraps(data)?;
    if has_blocks && has_a_long_key(data.data()) {
        return Err(NotRendered::Refused(format!(
            "the template has blocks, and its data has a key of more than {MAX_COPIED_BYTES} bytes"
        )));
    }

    let over = Arc::new(OnceLock::new());
    let mut handlebars = Handlebars::new();
    handlebars.set_strict_mode(missing == MissingKey::Fails);
    handlebars.register_escape_fn(handlebars::no_escape);
    handlebars.unregister_helper("log");
    handlebars.register_helper(
        COUNT,
        Box::new(Filled {
            blocks: AtomicUsize::new(0),
            until: Instant::now() + MAX_TIME,
            over: over.clone(),
        }),
    );
    handlebars.register_helper("lookup", Box::new(Lookup { over: over.clone() }));
    handlebars.register_template("template", template);

    let mut text = BoundedText {
        bytes: Vec::new(),
        over: over.clone(),
    };
    let rendered = handlebars.render_with_context_to_write("template", &data, &mut text);
    if let Some(sentence) = over.get() {
        return Err(NotRendered::Refused(sentence.clone()));
    }
    rendered?;
    String::from_utf8(text.bytes).map_err(|e| NotRendered::Failed(e.into()))
}

/// Put `counted` at the end of the body of every block of `template`. As deep
/// as the blocks stand inside each other, which its shape limits.
fn count_blocks(template: &mut Template, counted: &[TemplateElement]) {
    for element in &mut template.elements {
        let TemplateElement::HelperBlock(block) = element else {
            continue;
        };
        let block = &mut **block;
        for body in [&mut block.template, &mut block.inverse]
            .into_iter()
            .flatten()
        {
            count_blocks(body, counted);
            body.elements.extend_from_slice(counted);
        }
    }
}

fn has_a_long_key(data: &Value) -> bool {
    let mut unread = vec![data];
    while let Some(value) = unread.pop() {
        match value {
            Value::Array(items) => unread.extend(items),
            Value::Object(fields) => {
                if fields.keys().any(|key| key.len() > MAX_COPIED_BYTES) {
                    return true;
                }
                unread.extend(fields.values());
            }
            _ => {}
        }
    }
    false
}

/// The error that ends a rendering which is over a limit.
fn end(over: &OnceLock<String>, sentence: String) -> RenderError {
    RenderErrorReason::Other(over.get_or_init(|| sentence).clone()).into()
}

/// `lookup` as Handlebars has it, but for its use in brackets, which hands the
/// tag a copy: there it gives a number, yes or no, nothing or a short text.
struct Lookup {
    over: Arc<OnceLock<String>>,
}

impl Lookup {
    fn find<'h>(h: &'h Helper<'_>, strict: bool) -> Result<&'h Value, RenderError> {
        let param = |at: usize| {
            h.param(at)
                .ok_or(RenderErrorReason::ParamNotFoundForIndex("lookup", at))
        };
        let (within, index) = (param(0)?.value(), param(1)?.value());
        let found = match within {
            Value::Array(items) => index.as_u64().and_then(|at| items.get(at as usize)),
            Value::Object(fields) => index.as_str().and_then(|key| fields.get(key)),
            _ => None,
        };
        match found {
            None if strict => Err(RenderError::strict_error(None)),
            found => Ok(found.unwrap_or(&Value::Null)),
        }
    }
}

impl HelperDef for Lookup {
    fn call<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        _: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
        out: &mut dyn Output,
    ) -> HelperResult {
        out.write(&Self::find(h, r.strict_mode())?.render())?;
        Ok(())
    }

    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        _: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
    ) -> Result<ScopedJson<'rc>, RenderError> {
        let found = Self::find(h, r.strict_mode())?;
        let small = match found {
            Value::Array(_) | Value::Object(_) => false,
            Value::String(text) => text.len() <= MAX_COPIED_BYTES,
            Value::Null | Value::Bool(_) | Value::Number(_) => true,
        };
        if !small {
            return Err(end(
                &self.over,
                format!(
                    "a (lookup) in brackets in the template gives a list, an object or a text of \
                     more than {MAX_COPIED_BYTES} bytes; name that value instead"
                ),
            ));
        }
        Ok(ScopedJson::Derived(found.clone()))
    }
}

/// Counts one filled block and writes nothing.
struct Filled {
    blocks: AtomicUsize,
    until: Instant,
    over: Arc<OnceLock<String>>,
}

impl HelperDef for Filled {
    fn call<'reg: 'rc, 'rc>(
        &self,
        _: &Helper<'rc>,
        _: &'reg Handlebars<'reg>,
        _: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
        _: &mut dyn Output,
    ) -> HelperResult {
        let sentence = if self.blocks.fetch_add(1, Ordering::Relaxed) >= MAX_FILLED_BLOCKS {
            format!("the template's blocks were filled in more than {MAX_FILLED_BLOCKS} times")
        } else if Instant::now() >= self.until {
            format!(
                "the template took longer than {} seconds to render",
                MAX_TIME.as_secs()
            )
        } else {
            return Ok(());
        };
        Err(RenderErrorReason::Other(self.over.get_or_init(|| sentence).clone()).into())
    }
}

/// The text as it is written, up to [`MAX_TEXT_BYTES`].
struct BoundedText {
    bytes: Vec<u8>,
    over: Arc<OnceLock<String>>,
}

impl Write for BoundedText {
    fn write(&mut self, more: &[u8]) -> io::Result<usize> {
        if more.len() > MAX_TEXT_BYTES - self.bytes.len() {
            let sentence = self.over.get_or_init(|| {
                format!(
                    "the template's text is longer than {} MiB",
                    MAX_TEXT_BYTES / (1024 * 1024)
                )
            });
            return Err(io::Error::other(sentence.clone()));
        }
        self.bytes.extend_from_slice(more);
        Ok(more.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "template_rendering_tests.rs"]
mod tests;
