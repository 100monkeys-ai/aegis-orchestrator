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
//! loop's key, a quoted text) is small ([`MAX_COPIED_BYTES`]), and so are the
//! keys on the way to a loop's value ([`MAX_PATH_BYTES`]).
//!
//! One key of the data may be written whole ([`Whole`]): a tag that names it
//! alone writes an object or a list as its JSON text, piece by piece and
//! without a copy of it, where Handlebars writes `[object]`.
//!
//! Nothing is escaped: a prompt and a webhook's body are plain text or JSON,
//! and backticks, quotes and angle brackets reach them as they are.

use std::cmp;
use std::io::{self, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use handlebars::template::TemplateElement;
use handlebars::{
    Context, Handlebars, Helper, HelperDef, HelperResult, JsonRender, Output, RenderContext,
    RenderError, RenderErrorReason, Renderable, ScopedJson, Template,
};
use num_order::NumOrd;
use serde::Serialize;
use serde_json::{Number, Value};

/// The longest text a template may render to, in bytes: 8 MiB.
pub const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// How often a template's blocks may be filled in, all of them together: each
/// round of an `{{#each}}` and each `{{#if}}` that is taken counts one.
pub const MAX_FILLED_BLOCKS: usize = 200_000;

/// The longest text that a lookup in brackets gives, and the longest key of
/// data that a template with blocks reads, in bytes: 1 KiB.
pub const MAX_COPIED_BYTES: usize = 1024;

/// The longest that the keys on the way to one value of the data are, all of
/// them together, where a template has blocks, in bytes: 8 KiB.
pub const MAX_PATH_BYTES: usize = 8 * 1024;

/// How long a template may render; read whenever a block was filled in, and
/// before two values are compared.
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
    render_until(template, data, missing, Instant::now() + MAX_TIME)
}

/// A key of the data that is written whole: a tag that names `key` alone
/// (`{{input}}`) writes an object or a list as its JSON text, where
/// Handlebars writes `[object]`. A tag that names a field of it
/// (`{{input.KEY}}`) and a block that tests it (`{{#if input}}`) read the
/// data as they read any other key.
#[derive(Debug, Clone, Copy)]
pub struct Whole<'a> {
    pub key: &'static str,
    /// What the tag writes in place of the JSON text of the data's own `key`:
    /// the text a value was read from, as it was written.
    pub text: Option<&'a str>,
}

/// `template` rendered with `data`, the key that `whole` names written whole.
pub fn render_whole<T: Serialize>(
    template: &str,
    data: &T,
    missing: MissingKey,
    whole: Whole<'_>,
) -> Result<String, NotRendered> {
    render_all(
        template,
        data,
        missing,
        Some(whole),
        Instant::now() + MAX_TIME,
    )
}

#[cfg(test)]
thread_local! {
    static RENDERED_HERE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many templates the thread that asks has rendered.
#[cfg(test)]
pub(crate) fn rendered_on_this_thread() -> usize {
    RENDERED_HERE.with(std::cell::Cell::get)
}

fn render_until<T: Serialize>(
    template: &str,
    data: &T,
    missing: MissingKey,
    until: Instant,
) -> Result<String, NotRendered> {
    render_all(template, data, missing, None, until)
}

fn render_all<T: Serialize>(
    template: &str,
    data: &T,
    missing: MissingKey,
    whole: Option<Whole<'_>>,
    until: Instant,
) -> Result<String, NotRendered> {
    #[cfg(test)]
    RENDERED_HERE.with(|rendered| rendered.set(rendered.get() + 1));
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
    if has_blocks {
        if let Some(refusal) = too_long_keys(data.data()) {
            return Err(NotRendered::Refused(refusal));
        }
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
            until,
            over: over.clone(),
        }),
    );
    handlebars.register_helper("lookup", Box::new(Lookup { over: over.clone() }));
    if let Some(whole) = whole {
        handlebars.register_helper(
            whole.key,
            Box::new(WritesWhole {
                key: whole.key,
                text: whole.text.map(str::to_owned),
            }),
        );
    }
    for (name, compare) in COMPARISONS {
        handlebars.register_helper(
            name,
            Box::new(Compared {
                name,
                compare,
                until,
                over: over.clone(),
            }),
        );
    }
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

/// Why a template with blocks does not render `data`, by the keys it has.
fn too_long_keys(data: &Value) -> Option<String> {
    let mut unread = vec![(data, 0)];
    while let Some((value, path)) = unread.pop() {
        match value {
            Value::Array(items) => unread.extend(items.iter().map(|item| (item, path))),
            Value::Object(fields) => {
                for (key, value) in fields {
                    if key.len() > MAX_COPIED_BYTES {
                        return Some(format!(
                            "the template has blocks, and its data has a key of more than \
                             {MAX_COPIED_BYTES} bytes"
                        ));
                    }
                    let path = path + key.len();
                    if path > MAX_PATH_BYTES {
                        return Some(format!(
                            "the template has blocks, and its data has keys inside each other \
                             that are together longer than {MAX_PATH_BYTES} bytes"
                        ));
                    }
                    unread.push((value, path));
                }
            }
            _ => {}
        }
    }
    None
}

/// The error that ends a rendering which is over a limit.
fn end(over: &OnceLock<String>, sentence: String) -> RenderError {
    RenderErrorReason::Other(over.get_or_init(|| sentence).clone()).into()
}

/// Ends a rendering whose time is over.
fn in_time(until: Instant, over: &OnceLock<String>) -> Result<(), RenderError> {
    if Instant::now() < until {
        return Ok(());
    }
    Err(end(
        over,
        format!(
            "the template took longer than {} seconds to render",
            MAX_TIME.as_secs()
        ),
    ))
}

/// What a comparison asks of its two values.
enum Comparison {
    /// That they are equal, or that they are not.
    Equal(bool),
    /// That they have an order, and which.
    Ordered(fn(cmp::Ordering) -> bool),
}

/// Handlebars' comparisons.
const COMPARISONS: [(&str, Comparison); 6] = [
    ("eq", Comparison::Equal(true)),
    ("ne", Comparison::Equal(false)),
    ("gt", Comparison::Ordered(cmp::Ordering::is_gt)),
    ("gte", Comparison::Ordered(cmp::Ordering::is_ge)),
    ("lt", Comparison::Ordered(cmp::Ordering::is_lt)),
    ("lte", Comparison::Ordered(cmp::Ordering::is_le)),
];

/// How two values stand to each other, if they have an order: two numbers, two
/// texts, two of yes and no, or a number and a text that is one.
fn order(one: &Value, other: &Value) -> Option<cmp::Ordering> {
    match (one, other) {
        (Value::Number(one), Value::Number(other)) => order_of_numbers(one, other),
        (Value::String(one), Value::String(other)) => Some(one.cmp(other)),
        (Value::Bool(one), Value::Bool(other)) => Some(one.cmp(other)),
        (Value::Number(one), Value::String(other)) => order_of_numbers(one, &other.parse().ok()?),
        (Value::String(one), Value::Number(other)) => order_of_numbers(&one.parse().ok()?, other),
        _ => None,
    }
}

/// By what the numbers are worth, whole or not, with nothing rounded.
fn order_of_numbers(one: &Number, other: &Number) -> Option<cmp::Ordering> {
    match (one.as_i128(), other.as_i128()) {
        (Some(one), Some(other)) => Some(one.cmp(&other)),
        (Some(one), None) => one.num_partial_cmp(&other.as_f64()?),
        (None, Some(other)) => one.as_f64()?.num_partial_cmp(&other),
        (None, None) => one.as_f64()?.partial_cmp(&other.as_f64()?),
    }
}

/// A comparison as Handlebars has it, but in the time a template has: it reads
/// its two values whole, however large they are.
struct Compared {
    name: &'static str,
    compare: Comparison,
    until: Instant,
    over: Arc<OnceLock<String>>,
}

impl Compared {
    fn holds(&self, h: &Helper<'_>, strict: bool) -> Result<bool, RenderError> {
        let value = |at: usize| {
            h.param(at)
                .filter(|param| !(strict && param.is_value_missing()))
                .map(|param| param.value())
                .ok_or(RenderErrorReason::ParamNotFoundForIndex(self.name, at))
        };
        let (one, other) = (value(0)?, value(1)?);
        in_time(self.until, &self.over)?;
        Ok(match self.compare {
            Comparison::Equal(equal) => (one == other) == equal,
            Comparison::Ordered(asked) => order(one, other).is_some_and(asked),
        })
    }
}

impl HelperDef for Compared {
    fn call<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        ctx: &'rc Context,
        rc: &mut RenderContext<'reg, 'rc>,
        out: &mut dyn Output,
    ) -> HelperResult {
        let holds = self.holds(h, r.strict_mode())?;
        if !h.is_block() {
            out.write(if holds { "true" } else { "false" })?;
            return Ok(());
        }
        let body = if holds { h.template() } else { h.inverse() };
        body.map_or(Ok(()), |body| body.render(r, ctx, rc, out))
    }

    fn call_inner<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        _: &'rc Context,
        _: &mut RenderContext<'reg, 'rc>,
    ) -> Result<ScopedJson<'rc>, RenderError> {
        let holds = self.holds(h, r.strict_mode())?;
        Ok(ScopedJson::Derived(Value::Bool(holds)))
    }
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

/// Writes the value of one key whole, for a tag that names the key alone
/// ([`Whole`]). The value is lent: its JSON text goes to the output piece by
/// piece, so the limit on the text holds while it is written.
struct WritesWhole {
    key: &'static str,
    text: Option<String>,
}

impl HelperDef for WritesWhole {
    fn call<'reg: 'rc, 'rc>(
        &self,
        h: &Helper<'rc>,
        r: &'reg Handlebars<'reg>,
        ctx: &'rc Context,
        rc: &mut RenderContext<'reg, 'rc>,
        out: &mut dyn Output,
    ) -> HelperResult {
        // Only the name alone is the value. With something handed to it, or
        // as a block, it is the call of a helper that there is not.
        if h.is_block() || !h.params().is_empty() || !h.hash().is_empty() {
            return Err(RenderErrorReason::HelperNotFound(self.key.to_string()).into());
        }
        let found = rc.evaluate(ctx, self.key)?;
        if found.is_missing() {
            if r.strict_mode() {
                return Err(RenderErrorReason::MissingVariable(Some(self.key.to_string())).into());
            }
            return Ok(());
        }
        let value = found.as_json();
        // Inside a block the name may be a key of the block's own value; the
        // text stands only for the key of the data itself.
        let of_the_data = ctx
            .data()
            .get(self.key)
            .is_some_and(|own| std::ptr::eq(own, value));
        match (value, &self.text) {
            (_, Some(text)) if of_the_data => out.write(text)?,
            (Value::Object(_) | Value::Array(_), _) => {
                serde_json::to_writer(Lent(&mut *out), value)
                    .map_err(|e| RenderErrorReason::Other(e.to_string()))?
            }
            (Value::String(text), _) => out.write(text)?,
            (value, _) => out.write(&value.render())?,
        }
        Ok(())
    }
}

/// The output a helper is lent, as the writer of a JSON text.
struct Lent<'o, 'd>(&'o mut (dyn Output + 'd));

impl Write for Lent<'_, '_> {
    fn write(&mut self, more: &[u8]) -> io::Result<usize> {
        let text = std::str::from_utf8(more).map_err(io::Error::other)?;
        self.0.write(text)?;
        Ok(more.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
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
        if self.blocks.fetch_add(1, Ordering::Relaxed) >= MAX_FILLED_BLOCKS {
            return Err(end(
                &self.over,
                format!("the template's blocks were filled in more than {MAX_FILLED_BLOCKS} times"),
            ));
        }
        in_time(self.until, &self.over)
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
