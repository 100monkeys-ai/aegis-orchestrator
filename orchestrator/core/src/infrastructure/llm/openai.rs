// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # OpenAI / Azure OpenAI Adapter
//!
//! Implements the `LLMProvider` domain trait for OpenAI `gpt-*` models and
//! Azure OpenAI deployments. Acts as an **Anti-Corruption Layer** (ACL):
//! translates AEGIS domain types into OpenAI Chat Completions API payloads
//! and back, including native tool-call (function-calling) support.
//!
//! Also handles `openai-compatible` endpoints (LM Studio, vLLM, etc.) — pass
//! the custom `base_url` as `endpoint`.
//!
//! A provider's configured `headers` (AEGIS ADR-124 D3) are sent on every
//! request beside `Authorization`: Workers AI is reached through a Cloudflare
//! AI Gateway named by `cf-aig-gateway-id`.

use crate::domain::llm::{
    ChatMessage, ChatResponse, ChatToolCall, ContentPart, FinishReason, GenerationOptions,
    GenerationResponse, LLMError, LLMProvider, MessageContent, ToolSchema,
};
use crate::domain::secrets::SensitiveUrl;
use crate::domain::vision::{
    Image, ImageOptions, ImageResponse, Mask, VisionError, VisionProvider,
};
use async_trait::async_trait;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The tool names one request sends, mapped back to each tool's own name.
///
/// OpenAI, Anthropic and Gemini forbid `.` in a tool name, so every adapter
/// sends `fs.read` as `fs_read`. Replacing each `_` with `.` on the way back
/// is not the inverse: `fs.create_dir` is sent as `fs_create_dir` and would
/// come back as `fs.create.dir`, a tool that does not exist. The way back is
/// a lookup among the names the request sent. A returned name that matches
/// none of them is passed through unchanged, with a warning, so the loop's
/// own unknown-tool handling answers it.
pub(super) struct SentToolNames {
    original_by_sent: HashMap<String, String>,
}

impl SentToolNames {
    /// The form in which a tool's name is sent to a provider.
    pub(super) fn sent_form(name: &str) -> String {
        name.replace('.', "_")
    }

    /// The map for a request that sends `tools`.
    pub(super) fn new(tools: &[ToolSchema]) -> Self {
        Self {
            original_by_sent: tools
                .iter()
                .map(|t| (Self::sent_form(&t.name), t.name.clone()))
                .collect(),
        }
    }

    /// The tool's own name for `returned`, when the request sent it.
    fn sent(&self, returned: &str) -> Option<String> {
        self.original_by_sent.get(returned).cloned()
    }

    /// The tool's own name for a name the provider returned.
    pub(super) fn original(&self, provider: &str, returned: &str) -> String {
        match self.original_by_sent.get(returned) {
            Some(original) => original.clone(),
            None => {
                tracing::warn!(
                    provider,
                    returned_tool_name = returned,
                    "the model returned a tool name this request did not send; passed through unchanged"
                );
                returned.to_string()
            }
        }
    }
}

/// Where Gemma's native tool call opens, followed by the tool's name.
const GEMMA_CALL_OPEN: &str = "<|tool_call>call:";
/// Where Gemma's native tool call closes.
const GEMMA_CALL_CLOSE: &str = "<tool_call|>";

/// The tool calls Gemma wrote in its own syntax in `text`, in order:
/// `<|tool_call>call:NAME {json}<tool_call|>`, each read as a call of NAME
/// with the JSON object as its arguments. Workers AI returns them as the
/// message's text, with no `tool_calls` (judge execution 718df32b,
/// 2026-12-18). A call is read only when it is whole: its name, one JSON
/// object, then the close. Anything else in the text is no part of a call,
/// and a text with no whole call answers none.
fn gemma_native_tool_calls(text: &str, sent_names: &SentToolNames) -> Vec<ChatToolCall> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find(GEMMA_CALL_OPEN) {
        rest = &rest[open + GEMMA_CALL_OPEN.len()..];
        let Some(brace) = rest.find('{') else { break };
        let name = rest[..brace].trim();
        if name.is_empty() || name.contains(char::is_whitespace) {
            continue;
        }
        let mut values =
            serde_json::Deserializer::from_str(&rest[brace..]).into_iter::<serde_json::Value>();
        let Some(Ok(arguments @ serde_json::Value::Object(_))) = values.next() else {
            continue;
        };
        let after = &rest[brace + values.byte_offset()..];
        let Some(after_close) = after.trim_start().strip_prefix(GEMMA_CALL_CLOSE) else {
            continue;
        };
        calls.push(ChatToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: sent_names.original("openai", name),
            arguments,
        });
        rest = after_close;
    }
    calls
}

/// What a tag of DeepSeek's markup begins with; the bars are U+FF5C.
const DSML_OPEN: &str = "<｜DSML｜";
/// What a closing tag of DeepSeek's markup begins with.
const DSML_CLOSE: &str = "</｜DSML｜";

/// The tag `name` that `text` begins with, blank space aside: its attributes,
/// and the text after it.
fn dsml_tag<'a>(text: &'a str, begins: &str, name: &str) -> Option<(&'a str, &'a str)> {
    let tag = text.trim_start().strip_prefix(begins)?;
    let (attributes, after) = tag.trim_start().strip_prefix(name)?.split_once('>')?;
    (attributes.is_empty() || attributes.starts_with(char::is_whitespace))
        .then_some((attributes, after))
}

/// The value of the attribute `name` among a tag's `attributes`.
fn dsml_attribute<'a>(attributes: &'a str, name: &str) -> Option<&'a str> {
    attributes.split_whitespace().find_map(|attribute| {
        attribute
            .strip_prefix(name)?
            .strip_prefix("=\"")?
            .strip_suffix('"')
    })
}

/// The tool calls DeepSeek wrote as markup in `text`, in order, when it was
/// to call a tool and answered with text (zaru ITEM-830):
///
/// ```text
/// <｜DSML｜ calls>
/// <｜DSML｜ invoke name="NAME">
/// <｜DSML｜ parameter name="KEY" string="true">text</｜DSML｜ parameter>
/// <｜DSML｜ parameter name="KEY" string="false">json</｜DSML｜ parameter>
/// </｜DSML｜ invoke>
/// </｜DSML｜ calls>
/// ```
///
/// All of it is read or none: `None` when a part is broken or names a tool
/// this request did not send. The markup has to begin a line and end the
/// message, so an answer that quotes it stays an answer.
fn dsml_tool_calls(text: &str, sent_names: &SentToolNames) -> Option<Vec<ChatToolCall>> {
    let open = text.find(DSML_OPEN)?;
    let before = text[..open].trim_end_matches([' ', '\t']);
    if !before.is_empty() && !before.ends_with('\n') {
        return None;
    }
    let (_, mut rest) = dsml_tag(&text[open..], DSML_OPEN, "calls")?;
    let mut calls = Vec::new();
    while let Some((attributes, inside)) = dsml_tag(rest, DSML_OPEN, "invoke") {
        let name = sent_names.sent(dsml_attribute(attributes, "name")?)?;
        let mut arguments = serde_json::Map::new();
        rest = inside;
        while let Some((attributes, inside)) = dsml_tag(rest, DSML_OPEN, "parameter") {
            let key = dsml_attribute(attributes, "name")?;
            let (value, closing) = inside.split_at(inside.find(DSML_CLOSE)?);
            if value.contains(DSML_OPEN) {
                return None;
            }
            let value = match dsml_attribute(attributes, "string")? {
                "true" => serde_json::Value::String(value.to_string()),
                "false" => serde_json::from_str(value).ok()?,
                _ => return None,
            };
            if arguments.insert(key.to_string(), value).is_some() {
                return None;
            }
            (_, rest) = dsml_tag(closing, DSML_CLOSE, "parameter")?;
        }
        (_, rest) = dsml_tag(rest, DSML_CLOSE, "invoke")?;
        calls.push(ChatToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            arguments: serde_json::Value::Object(arguments),
        });
    }
    let (_, after) = dsml_tag(rest, DSML_CLOSE, "calls")?;
    (after.trim().is_empty() && !calls.is_empty()).then_some(calls)
}

/// Workers AI's error code for a generation it ended at its time limit
/// (`"AiError: AiError: Request timeout"`, HTTP 408).
const WORKERS_AI_TIME_LIMIT_CODE: i64 = 3046;

/// The start of the message of the error a provider's time limit becomes.
/// The registry recognises the error by it ([`is_provider_timeout`]) and adds
/// the alias, which only it knows.
pub(super) const PROVIDER_TIMEOUT_PREFIX: &str = "provider timeout: ";

/// True for Workers AI's answer that it ended the generation at its time
/// limit: HTTP 408 with an `errors` entry of code 3046.
///
/// The limit is the provider's, about 120 s on `@cf/nvidia/nemotron-3-120b-a12b`
/// whether the request is streamed or not (AEGIS ADR-124, the measurements of
/// 2026-10-03), so the identical request meets it again: in execution 18d8e0ca
/// each of three iterations sent it twice more and ended at the 300 s budget.
/// A provider's `Retry-After` in seconds, the form model providers send with
/// a 429; the HTTP-date form, or an unreadable value, is read as none.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<std::time::Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()
        .map(std::time::Duration::from_secs)
}

fn is_workers_ai_time_limit(status: u16, body: &str) -> bool {
    status == 408
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|v| {
                v.get("errors")?.as_array().map(|errors| {
                    errors.iter().any(|e| {
                        e.get("code").and_then(serde_json::Value::as_i64)
                            == Some(WORKERS_AI_TIME_LIMIT_CODE)
                    })
                })
            })
            .unwrap_or(false)
}

/// True for the error a provider's time limit becomes. The registry does not
/// send the identical request again for it.
pub(super) fn is_provider_timeout(e: &LLMError) -> bool {
    matches!(e, LLMError::Provider(msg) if msg.starts_with(PROVIDER_TIMEOUT_PREFIX))
}

/// The words before the seconds in a time-limit error's message.
const TIME_LIMIT_SECONDS_BEFORE: &str = "at its time limit after ";
/// The words after the seconds in a time-limit error's message.
const TIME_LIMIT_SECONDS_AFTER: &str = " s (HTTP 408";

/// The error a provider's time limit becomes: the model, the seconds the
/// provider took before it ended the generation, and the provider's answer.
/// The one place it is built; [`provider_time_limit_seconds`] reads it back.
pub(crate) fn provider_time_limit_error(model: &str, elapsed_ms: u64, excerpt: &str) -> LLMError {
    LLMError::Provider(format!(
        "{PROVIDER_TIMEOUT_PREFIX}model '{model}' was ended by the provider {TIME_LIMIT_SECONDS_BEFORE}{:.1}{TIME_LIMIT_SECONDS_AFTER}, code {WORKERS_AI_TIME_LIMIT_CODE}); the identical request is not sent again: {excerpt}",
        elapsed_ms as f64 / 1000.0,
    ))
}

/// `Some` when `e` is the error a provider's time limit becomes (Workers
/// AI's 408 with code 3046, [`provider_time_limit_error`]), with the alias or
/// a fallback's failure added to it or not; inside, the seconds the provider
/// took where the message states them. Any other error, an agent's own
/// `llm_timeout_seconds` among them, is `None`.
pub(crate) fn provider_time_limit_seconds(e: &LLMError) -> Option<Option<f64>> {
    let LLMError::Provider(msg) = e else {
        return None;
    };
    if !is_provider_timeout(e) {
        return None;
    }
    Some(
        msg.split_once(TIME_LIMIT_SECONDS_BEFORE)
            .and_then(|(_, rest)| rest.split_once(TIME_LIMIT_SECONDS_AFTER))
            .and_then(|(seconds, _)| seconds.parse::<f64>().ok()),
    )
}

/// The messages a request sends and the opening of the answer: a trailing
/// assistant message with text and no tool call is split off as the
/// opening; any other conversation is sent whole, with none.
fn split_prefill(messages: &[ChatMessage]) -> (&[ChatMessage], Option<String>) {
    match messages.split_last() {
        Some((last, rest))
            if last.role == "assistant"
                && last.tool_calls.as_ref().is_none_or(Vec::is_empty)
                && !last.content.is_empty() =>
        {
            (rest, Some(last.content.as_text()))
        }
        _ => (messages, None),
    }
}

/// The answer, opening with `prefill` once. A model that was not shown the
/// opening may write it itself, and then the answer holds it once. An empty
/// text stays empty, so the registry still reads it as an empty generation.
fn after_prefill(prefill: Option<&str>, text: String) -> String {
    match prefill {
        Some(opening)
            if !text.trim().is_empty() && !text.trim_start().starts_with(opening.trim_end()) =>
        {
            format!("{opening}{text}")
        }
        _ => text,
    }
}

pub struct OpenAIAdapter {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    /// The provider's configured request headers, sent on every request
    /// beside `Authorization`. Empty when the configuration has none.
    headers: HeaderMap,
}

// ─── Request types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct OpenAIRequest {
    model: String,
    messages: Vec<OpenAIMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop: Option<Vec<String>>,
    /// Structured output: `{"type": "json_schema", "json_schema": {"name",
    /// "schema"}}`, sent when the call carries a schema (zaru ITEM-666). No
    /// `strict`: OpenAI's strict mode requires every property required and
    /// `additionalProperties: false`, which a declared schema need not hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
struct OpenAIMessage {
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<OpenAIContent>,
    /// Present when role == "assistant" and the model requested tool calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OpenAIToolCall>>,
    /// Present when role == "tool" (result of a tool call).
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

/// A message's `content`: a string, or the Chat Completions array of parts
/// when the message carries an image (`text` and `image_url` parts).
#[derive(Serialize, Deserialize, Clone)]
#[serde(untagged)]
enum OpenAIContent {
    Text(String),
    Parts(Vec<serde_json::Value>),
}

impl OpenAIContent {
    /// The content as a request sends it: a string for text alone, the
    /// array of parts when an image is among them, each image's URL its own
    /// or a `data:` URL of its bytes.
    fn of(content: &MessageContent) -> Self {
        if !content.has_images() {
            return OpenAIContent::Text(content.as_text());
        }
        OpenAIContent::Parts(
            content
                .parts()
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => {
                        serde_json::json!({"type": "text", "text": text})
                    }
                    ContentPart::Image { source, mime_type } => serde_json::json!({
                        "type": "image_url",
                        "image_url": {"url": source.url_for(mime_type)},
                    }),
                })
                .collect(),
        )
    }

    /// The text of an answer's content; the text parts joined when the
    /// provider answered an array.
    fn into_text(self) -> String {
        match self {
            OpenAIContent::Text(text) => text,
            OpenAIContent::Parts(parts) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct OpenAIToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String, // always "function"
    function: OpenAIToolFunction,
}

#[derive(Serialize, Deserialize, Clone)]
struct OpenAIToolFunction {
    name: String,
    arguments: String, // JSON string
}

// ─── Response types ───────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct OpenAIResponse {
    choices: Vec<OpenAIChoice>,
    usage: OpenAIUsage,
}

#[derive(Deserialize)]
struct OpenAIChoice {
    message: OpenAIMessage,
    finish_reason: String,
}

#[derive(Deserialize)]
struct OpenAIUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

// ─── Adapter ──────────────────────────────────────────────────────────────────

impl OpenAIAdapter {
    pub fn new(endpoint: String, api_key: String, model: String, headers: HeaderMap) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint,
            api_key,
            model,
            headers,
        }
    }

    fn map_finish_reason(s: &str) -> FinishReason {
        match s {
            "stop" => FinishReason::Stop,
            "length" => FinishReason::Length,
            "content_filter" => FinishReason::ContentFilter,
            _ => FinishReason::Stop,
        }
    }

    fn build_token_usage(usage: &OpenAIUsage) -> crate::domain::llm::TokenUsage {
        crate::domain::llm::TokenUsage {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
        }
    }
}

#[async_trait]
impl LLMProvider for OpenAIAdapter {
    async fn generate(
        &self,
        prompt: &str,
        options: &GenerationOptions,
    ) -> Result<GenerationResponse, LLMError> {
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: MessageContent::from(prompt),
            tool_call_id: None,
            tool_calls: None,
        }];
        match self.generate_chat(&messages, &[], options).await? {
            ChatResponse::FinalText(r) => Ok(r),
            ChatResponse::ToolCalls { .. } => Err(LLMError::Provider(
                "Unexpected tool calls from single-turn generate()".into(),
            )),
        }
    }

    async fn generate_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        options: &GenerationOptions,
    ) -> Result<ChatResponse, LLMError> {
        // A trailing assistant message with text and no tool call is the
        // opening of the answer the caller wants (AEGIS ADR-141, Update of
        // 2026-10-14, R2 as amended `r2-iteration-owns-prior-work`: the try
        // after an exhausted one ends its opening with "Files written:\n").
        // Neither endpoint this adapter serves documents continuing one:
        // OpenAI's Chat Completions reads every assistant message as history
        // and begins a new turn, and Workers AI's OpenAI-compatible
        // `/chat/completions` (production's `smart`) documents no `messages`
        // shape for continuation, no `continue_final_message`, no assistant
        // `prefix` and, for chat, no `raw` (its model schemas, 2026-10-14).
        // Sent as is, it would be read as a finished turn of the model's own.
        // So it is not sent: the request ends where the conversation did
        // before it, and its text is put before the model's answer, which
        // then begins with the opening the caller wrote, the model's text
        // following. The model does not see the opening, so its text is not
        // a continuation of it.
        let (messages, prefill) = split_prefill(messages);

        // Map domain ChatMessage → OpenAI message shape.
        //
        // An assistant message that carries tool calls and no text is sent
        // with `content: ""`, never without the key: Workers AI's
        // `gpt-oss-120b`, `gpt-oss-20b`, `llama-3.3-70b-instruct-fp8-fast`,
        // `qwen3-30b-a3b-fp8` and `granite-4.0-h-micro` refuse a message with
        // no `content` (HTTP 400, "required properties at '/messages/2' are
        // 'role,content'"), which failed every tool cycle's second request.
        let oai_messages: Vec<OpenAIMessage> = messages
            .iter()
            .map(|m| OpenAIMessage {
                role: m.role.clone(),
                content: if m.content.is_empty()
                    && m.role == "assistant"
                    && !m.tool_calls.as_ref().is_some_and(|tcs| !tcs.is_empty())
                {
                    None
                } else {
                    Some(OpenAIContent::of(&m.content))
                },
                tool_calls: m.tool_calls.as_ref().map(|tcs| {
                    tcs.iter()
                        .map(|tc| OpenAIToolCall {
                            id: tc.id.clone(),
                            call_type: "function".to_string(),
                            function: OpenAIToolFunction {
                                name: SentToolNames::sent_form(&tc.name),
                                arguments: tc.arguments.to_string(),
                            },
                        })
                        .collect()
                }),
                tool_call_id: m.tool_call_id.clone(),
            })
            .collect();

        // OpenAI strictly forbids `.` in tool names (`^[a-zA-Z0-9_-]{1,64}$`).
        // We map `.` to `_` outbound, and a returned name back to the tool's
        // own name by looking it up among the names sent (`SentToolNames`).
        let sent_names = SentToolNames::new(tools);
        let oai_tools: Option<Vec<serde_json::Value>> = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": SentToolNames::sent_form(&t.name),
                                "description": t.description,
                                "parameters": t.parameters,
                            }
                        })
                    })
                    .collect(),
            )
        };

        let request = OpenAIRequest {
            model: self.model.clone(),
            messages: oai_messages,
            tools: oai_tools,
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            stop: options.stop_sequences.clone(),
            response_format: options.structured_output.as_ref().map(|schema| {
                serde_json::json!({
                    "type": "json_schema",
                    "json_schema": {"name": "answer", "schema": schema}
                })
            }),
        };

        let url = format!("{}/chat/completions", self.endpoint.trim_end_matches('/'));

        tracing::debug!(
            provider = "openai",
            model = %self.model,
            endpoint_url = %SensitiveUrl::new(url.as_str()),
            headers = ?self.headers.keys().map(|k| k.as_str()).collect::<Vec<_>>(),
            "LLM HTTP request"
        );
        let http_started_at = std::time::Instant::now();

        let response = self
            .client
            .post(&url)
            .headers(self.headers.clone())
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        let http_elapsed_ms = http_started_at.elapsed().as_millis() as u64;
        let status_code = response.status().as_u16();
        tracing::info!(
            provider = "openai",
            model = %self.model,
            status = status_code,
            elapsed_ms = http_elapsed_ms,
            "LLM HTTP response"
        );

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = retry_after(response.headers());
            let error_text = response.text().await.unwrap_or_default();
            let excerpt: String = error_text.chars().take(512).collect();
            tracing::warn!(
                provider = "openai",
                model = %self.model,
                status = status.as_u16(),
                body_excerpt = %excerpt,
                "LLM upstream non-2xx"
            );
            return Err(if is_workers_ai_time_limit(status.as_u16(), &error_text) {
                provider_time_limit_error(&self.model, http_elapsed_ms, &excerpt)
            } else if status == 401 || status == 403 {
                LLMError::Authentication(error_text)
            } else if status == 429 {
                LLMError::RateLimit(retry_after)
            } else if status == 404 {
                LLMError::ModelNotFound(self.model.clone())
            } else if status.is_server_error() {
                // A provider's 5xx other than its time limit (500, 502, 503,
                // 504; Workers AI's 500 with code 4009 among them) is its
                // unavailability of the moment: retried inside the try, and a
                // try it still ends is not counted. `Provider` stays for an
                // answer the adapter cannot read.
                LLMError::ServiceUnavailable(format!("HTTP {status}: {error_text}"))
            } else if status == 400 {
                // A 400 is the provider refusing this request as sent (a prompt
                // over the model's context window, among others): no retry can
                // change the answer, so it is InvalidInput, which the registry
                // does not retry, carrying the provider's message.
                LLMError::InvalidInput(format!("HTTP {status}: {error_text}"))
            } else {
                LLMError::Provider(format!("HTTP {status}: {error_text}"))
            });
        }

        let body_bytes = response
            .bytes()
            .await
            .map_err(|e| LLMError::Network(format!("Failed to read response body: {e}")))?;

        let oai_response: OpenAIResponse = serde_json::from_slice(&body_bytes).map_err(|e| {
            let parse_error = super::parse_failure_summary(&e);
            tracing::error!(
                provider = "openai",
                model = %self.model,
                status = status_code,
                body_bytes = body_bytes.len(),
                parse_error = %parse_error,
                "LLM response parse failure"
            );
            LLMError::Provider(format!("Failed to parse response: {parse_error}"))
        })?;

        let choice = oai_response
            .choices
            .first()
            .ok_or_else(|| LLMError::Provider("No response choices from model".into()))?;
        let usage = Self::build_token_usage(&oai_response.usage);

        // If the model requested tool calls natively, return them
        if let Some(tool_calls) = &choice.message.tool_calls {
            if !tool_calls.is_empty() {
                let calls: Vec<ChatToolCall> = tool_calls
                    .iter()
                    .map(|tc| ChatToolCall {
                        id: tc.id.clone(),
                        name: sent_names.original("openai", &tc.function.name),
                        arguments: serde_json::from_str(&tc.function.arguments)
                            .unwrap_or(serde_json::Value::Object(Default::default())),
                    })
                    .collect();
                return Ok(ChatResponse::ToolCalls { calls, usage });
            }
        }

        let text = choice
            .message
            .content
            .clone()
            .map(OpenAIContent::into_text)
            .unwrap_or_default();

        // Fallback: If smaller models hallucinated the OpenAI JSON array inside raw text
        if let Some(start_idx) = text.find("[{\"function\":") {
            if let Some(end_offset) = text[start_idx..].find("}]") {
                let json_slice = &text[start_idx..start_idx + end_offset + 2];
                if let Ok(parsed_calls) = serde_json::from_str::<Vec<serde_json::Value>>(json_slice)
                {
                    let mut calls = Vec::new();
                    for c in parsed_calls {
                        if let (Some(func), Some(id)) =
                            (c.get("function"), c.get("id").and_then(|v| v.as_str()))
                        {
                            if let (Some(name), Some(args_str)) = (
                                func.get("name").and_then(|v| v.as_str()),
                                func.get("arguments").and_then(|v| v.as_str()),
                            ) {
                                calls.push(ChatToolCall {
                                    id: id.to_string(),
                                    name: sent_names.original("openai", name),
                                    arguments: serde_json::from_str(args_str)
                                        .unwrap_or(serde_json::Value::Object(Default::default())),
                                });
                            }
                        }
                    }
                    if !calls.is_empty() {
                        return Ok(ChatResponse::ToolCalls { calls, usage });
                    }
                }
            }
        }

        // Gemma's own tool-call syntax, written as the message's text.
        let calls = gemma_native_tool_calls(&text, &sent_names);
        if !calls.is_empty() {
            return Ok(ChatResponse::ToolCalls { calls, usage });
        }
        // DeepSeek's markup for tool calls, written as the message's text.
        if let Some(calls) = dsml_tool_calls(&text, &sent_names) {
            return Ok(ChatResponse::ToolCalls { calls, usage });
        }

        Ok(ChatResponse::FinalText(GenerationResponse {
            text: after_prefill(prefill.as_deref(), text),
            usage,
            provider: "openai".to_string(),
            model: self.model.clone(),
            finish_reason: Self::map_finish_reason(&choice.finish_reason),
        }))
    }

    async fn health_check(&self) -> Result<(), LLMError> {
        let url = format!("{}/models", self.endpoint.trim_end_matches('/'));
        let response = self
            .client
            .get(&url)
            .headers(self.headers.clone())
            .header("Authorization", format!("Bearer {}", self.api_key))
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        if response.status().is_success() {
            Ok(())
        } else if response.status() == 401 || response.status() == 403 {
            Err(LLMError::Authentication("Invalid API key".into()))
        } else {
            Err(LLMError::Network(format!("HTTP {}", response.status())))
        }
    }
}

// ─── Image generation (AEGIS ADR-046 D1, ADR-143 I1) ─────────────────────────

/// The body of a request to `/images/generations`.
#[derive(Serialize)]
struct OpenAIImageRequest<'a> {
    model: &'a str,
    prompt: &'a str,
    n: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    size: Option<&'a str>,
}

#[derive(Deserialize)]
struct OpenAIImageResponse {
    data: Vec<OpenAIImageDatum>,
}

/// One image of the answer: its bytes in base64, or a URL to fetch them from.
#[derive(Deserialize)]
struct OpenAIImageDatum {
    #[serde(default)]
    b64_json: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

/// The content type of an image's bytes, read from the bytes; `image/png`,
/// what the endpoint answers by default, when they name none. Shared with
/// [`super::workers_ai_image`].
pub(super) fn image_content_type(bytes: &[u8]) -> String {
    infer::get(bytes)
        .map(|kind| kind.mime_type().to_string())
        .filter(|mime| mime.starts_with("image/"))
        .unwrap_or_else(|| "image/png".to_string())
}

impl OpenAIAdapter {
    /// The bytes of one image of the answer.
    async fn image_bytes(&self, datum: &OpenAIImageDatum) -> Result<Vec<u8>, VisionError> {
        use base64::Engine;
        if let Some(b64) = &datum.b64_json {
            return base64::engine::general_purpose::STANDARD
                .decode(b64.trim())
                .map_err(|e| {
                    VisionError::Provider(format!("an image's b64_json is not base64: {e}"))
                });
        }
        let Some(url) = &datum.url else {
            return Err(VisionError::Provider(
                "an image of the answer carries neither b64_json nor url".to_string(),
            ));
        };
        // The URL is the provider's signed link to the file: fetched with no
        // credential of the node's.
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| VisionError::Network(e.to_string()))?;
        if !response.status().is_success() {
            return Err(VisionError::Provider(format!(
                "fetching an image of the answer answered HTTP {}",
                response.status()
            )));
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| VisionError::Network(format!("Failed to read an image: {e}")))
    }
}

#[async_trait]
impl VisionProvider for OpenAIAdapter {
    async fn generate_image(
        &self,
        prompt: &str,
        options: &ImageOptions,
    ) -> Result<ImageResponse, VisionError> {
        let url = format!("{}/images/generations", self.endpoint.trim_end_matches('/'));
        let request = OpenAIImageRequest {
            model: &self.model,
            prompt,
            n: options.count.max(1),
            size: options.size.as_deref(),
        };
        tracing::debug!(
            provider = "openai",
            model = %self.model,
            endpoint_url = %SensitiveUrl::new(url.as_str()),
            count = request.n,
            "image generation HTTP request"
        );
        let response = self
            .client
            .post(&url)
            .headers(self.headers.clone())
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| VisionError::Network(e.to_string()))?;

        let status = response.status();
        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            let excerpt: String = error_text.chars().take(512).collect();
            tracing::warn!(
                provider = "openai",
                model = %self.model,
                status = status.as_u16(),
                body_excerpt = %excerpt,
                "image generation upstream non-2xx"
            );
            return Err(match status.as_u16() {
                400 => VisionError::InvalidInput(format!("HTTP {status}: {excerpt}")),
                401 | 403 => VisionError::Authentication(excerpt),
                429 => VisionError::RateLimit,
                _ => VisionError::Provider(format!("HTTP {status}: {excerpt}")),
            });
        }

        let answer: OpenAIImageResponse = response.json().await.map_err(|e| {
            VisionError::Provider(format!("the image generation answer did not parse: {e}"))
        })?;
        let mut images = Vec::with_capacity(answer.data.len());
        for datum in &answer.data {
            let bytes = self.image_bytes(datum).await?;
            images.push(Image {
                content_type: image_content_type(&bytes),
                bytes,
            });
        }
        if images.is_empty() {
            return Err(VisionError::Provider(
                "the image generation answer carries no image".to_string(),
            ));
        }
        Ok(ImageResponse { images })
    }

    async fn edit_image(
        &self,
        _image: &Image,
        _prompt: &str,
        _mask: Option<&Mask>,
    ) -> Result<ImageResponse, VisionError> {
        Err(VisionError::Unsupported(
            "image editing is not offered by this provider's adapter".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::llm::GenerationOptions;

    #[test]
    fn test_openai_adapter_creation() {
        let adapter = OpenAIAdapter::new(
            "https://api.openai.com/v1".to_string(),
            "test-key".to_string(),
            "gpt-4o".to_string(),
            HeaderMap::new(),
        );
        assert_eq!(adapter.endpoint, "https://api.openai.com/v1");
        assert_eq!(adapter.model, "gpt-4o");
    }

    #[test]
    fn test_openai_request_serialization() {
        let request = OpenAIRequest {
            model: "gpt-4o".to_string(),
            messages: vec![OpenAIMessage {
                role: "user".to_string(),
                content: Some(OpenAIContent::Text("Hello".to_string())),
                tool_calls: None,
                tool_call_id: None,
            }],
            tools: None,
            max_tokens: Some(100),
            temperature: Some(0.7),
            stop: Some(vec!["STOP".to_string()]),
            response_format: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["model"], "gpt-4o");
        assert_eq!(json["messages"][0]["role"], "user");
        assert_eq!(json["messages"][0]["content"], "Hello");
        assert_eq!(json["max_tokens"], 100);
        let temp = json["temperature"].as_f64().unwrap();
        assert!((temp - 0.7).abs() < 0.01);
    }

    #[test]
    fn test_tool_schema_mapping() {
        let tools = [ToolSchema {
            name: "fs.read".to_string(),
            description: "Read a file".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }];
        let oai: Vec<serde_json::Value> = tools
            .iter()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                    }
                })
            })
            .collect();
        assert_eq!(oai[0]["type"], "function");
        assert_eq!(oai[0]["function"]["name"], "fs.read");
    }

    #[test]
    fn test_finish_reason_mapping() {
        assert_eq!(OpenAIAdapter::map_finish_reason("stop"), FinishReason::Stop);
        assert_eq!(
            OpenAIAdapter::map_finish_reason("length"),
            FinishReason::Length
        );
        assert_eq!(
            OpenAIAdapter::map_finish_reason("content_filter"),
            FinishReason::ContentFilter
        );
        assert_eq!(
            OpenAIAdapter::map_finish_reason("tool_calls"),
            FinishReason::Stop
        );
    }

    #[test]
    fn workers_ai_time_limit_is_a_408_with_code_3046_only() {
        let body = r#"{"errors":[{"message":"AiError: AiError: Request timeout (df1159f0)","code":3046}],"success":false,"result":{},"messages":[]}"#;
        assert!(is_workers_ai_time_limit(408, body));
        assert!(!is_workers_ai_time_limit(504, body), "another status");
        assert!(
            !is_workers_ai_time_limit(408, r#"{"errors":[{"code":3040}]}"#),
            "another code"
        );
        assert!(!is_workers_ai_time_limit(408, "request timeout"), "no JSON");
    }

    /// The seconds a provider's time limit took go into its error and come
    /// back out of it, with the alias and a fallback's failure added after
    /// them as the registry adds them; any other error has no time limit.
    #[test]
    fn provider_time_limit_error_round_trips_its_seconds() {
        let e = provider_time_limit_error("@cf/nvidia/nemotron-3-120b-a12b", 120_500, "{}");
        assert_eq!(
            provider_time_limit_seconds(&e),
            Some(Some(120.5)),
            "the time-limit error must give back its 120.5 s: {e}"
        );
        let LLMError::Provider(msg) = &e else {
            panic!("a time limit is a provider error, got {e:?}");
        };
        assert_eq!(
            msg,
            "provider timeout: model '@cf/nvidia/nemotron-3-120b-a12b' was ended by the provider at its time limit after 120.5 s (HTTP 408, code 3046); the identical request is not sent again: {}",
            "the error's text is as it was"
        );
        let with_alias_and_fallback = LLMError::Provider(format!(
            "{PROVIDER_TIMEOUT_PREFIX}alias 'smart': {}; the fallback model 'm' was tried once and failed: x after 9.0 s (HTTP 408",
            &msg[PROVIDER_TIMEOUT_PREFIX.len()..]
        ));
        assert_eq!(
            provider_time_limit_seconds(&with_alias_and_fallback),
            Some(Some(120.5)),
            "the alias and a fallback's failure must not move the seconds"
        );
        assert_eq!(
            provider_time_limit_seconds(&LLMError::Provider(format!(
                "{PROVIDER_TIMEOUT_PREFIX}model 'm' gave no seconds"
            ))),
            Some(None),
            "a time limit whose message states no seconds is still a time limit"
        );
        assert_eq!(
            provider_time_limit_seconds(&LLMError::Provider("HTTP 500: boom".to_string())),
            None,
            "another provider error is no time limit"
        );
        assert_eq!(
            provider_time_limit_seconds(&LLMError::Network(
                "model call on alias 'smart' gave no answer within the agent's llm_timeout_seconds (120 s)".to_string()
            )),
            None,
            "the agent's own timeout is not the provider's limit"
        );
    }

    // ── A trailing assistant message: the answer's opening (AEGIS ADR-141,
    // Update of 2026-10-14, R2 as amended `r2-iteration-owns-prior-work`) ──

    fn message(role: &str, text: &str) -> ChatMessage {
        ChatMessage {
            role: role.to_string(),
            content: MessageContent::from(text),
            tool_call_id: None,
            tool_calls: None,
        }
    }

    fn adapter_at(endpoint: String) -> OpenAIAdapter {
        OpenAIAdapter::new(
            endpoint,
            "test-key".to_string(),
            "test-model".to_string(),
            HeaderMap::new(),
        )
    }

    /// A Chat Completions answer whose message is `text`.
    fn answer_body(text: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        })
        .to_string()
    }

    /// Options that add no key to the request, so a test can name its body.
    fn no_options() -> GenerationOptions {
        GenerationOptions {
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            structured_output: None,
        }
    }

    async fn final_text(response: Result<ChatResponse, LLMError>) -> String {
        match response {
            Ok(ChatResponse::FinalText(r)) => r.text,
            other => panic!("expected a text answer, got {other:?}"),
        }
    }

    /// Neither OpenAI's Chat Completions nor Workers AI's OpenAI-compatible
    /// endpoint documents continuing a trailing assistant message, so the
    /// adapter does not send it: the request ends with the user's message,
    /// and the answer the adapter returns begins with the opening the caller
    /// wrote, the model's text following.
    #[tokio::test]
    async fn a_trailing_assistant_message_is_left_off_the_wire_and_opens_the_answer() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "write the tests"}]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body("t/a.py (12 bytes)"))
            .expect(1)
            .create_async()
            .await;
        let messages = [
            message("user", "write the tests"),
            message("assistant", "Files written:\n"),
        ];

        let text = final_text(
            adapter_at(server.url())
                .generate_chat(&messages, &[], &no_options())
                .await,
        )
        .await;

        mock.assert_async().await;
        assert_eq!(text, "Files written:\nt/a.py (12 bytes)");
    }

    /// The model, not shown the opening, may write it itself: the answer
    /// holds it once.
    #[tokio::test]
    async fn an_answer_that_already_opens_with_the_prefill_holds_it_once() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body("Files written:\nt/a.py (12 bytes)"))
            .create_async()
            .await;
        let messages = [
            message("user", "write the tests"),
            message("assistant", "Files written:\n"),
        ];

        let text = final_text(
            adapter_at(server.url())
                .generate_chat(&messages, &[], &no_options())
                .await,
        )
        .await;

        assert_eq!(text, "Files written:\nt/a.py (12 bytes)");
    }

    // ── Gemma's native tool-call syntax in the message text ──

    /// The whole answer of judge execution 718df32b (Gemma on Workers AI,
    /// 2026-12-18), returned as the message's text with no `tool_calls`.
    const GEMMA_NATIVE_TOOL_CALL: &str =
        include_str!("testdata/gemma_native_tool_call_718df32b.txt");

    /// Gemma writes a tool call in its own syntax,
    /// `<|tool_call>call:NAME {json}<tool_call|>`, as the message's text.
    /// It is a tool call, read as one, not the answer: judge 718df32b's
    /// every attempt was taken for its final text and refused as not JSON.
    #[tokio::test]
    async fn gemmas_native_tool_call_in_the_text_is_read_as_a_tool_call() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body(GEMMA_NATIVE_TOOL_CALL))
            .create_async()
            .await;
        let tools = [ToolSchema {
            name: "shell".to_string(),
            description: "Run a command".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }];

        let response = adapter_at(server.url())
            .generate_chat(
                &[message("user", "judge this manifest")],
                &tools,
                &no_options(),
            )
            .await;

        let calls = match response {
            Ok(ChatResponse::ToolCalls { calls, usage }) => {
                assert_eq!(usage.total_tokens, 2, "the reply keeps its usage");
                calls
            }
            other => panic!("expected a tool call, got {other:?}"),
        };
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].name, "shell");
        let command = calls[0].arguments["command"]
            .as_str()
            .expect("the call's arguments carry its command");
        assert!(
            command.starts_with("python3 -c 'import json; signals = ["),
            "{command}"
        );
        assert!(!calls[0].id.is_empty(), "the call has an id");
    }

    /// Two calls in one answer are two tool calls, in order, each with its
    /// own id; text around them is no part of either.
    #[tokio::test]
    async fn two_gemma_native_tool_calls_are_two_tool_calls_in_order() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body(
                "I'll read both.\n<|tool_call>call:fs_read {\"path\": \"a.txt\"}<tool_call|>\n<|tool_call>call:fs_read {\"path\": \"b.txt\"}<tool_call|>",
            ))
            .create_async()
            .await;
        let tools = [ToolSchema {
            name: "fs.read".to_string(),
            description: "Read a file".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        }];

        let response = adapter_at(server.url())
            .generate_chat(&[message("user", "read a and b")], &tools, &no_options())
            .await;

        let calls = match response {
            Ok(ChatResponse::ToolCalls { calls, .. }) => calls,
            other => panic!("expected tool calls, got {other:?}"),
        };
        let read: Vec<(&str, &str)> = calls
            .iter()
            .map(|c| {
                (
                    c.name.as_str(),
                    c.arguments["path"].as_str().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(read, [("fs.read", "a.txt"), ("fs.read", "b.txt")]);
        assert_ne!(calls[0].id, calls[1].id);
    }

    /// A guard: a final answer that only mentions the syntax, with no whole
    /// call in it, stays the answer.
    #[tokio::test]
    async fn an_answer_without_a_whole_native_tool_call_stays_text() {
        let mut server = mockito::Server::new_async().await;
        let text = "{\"score\": 0.9, \"reasoning\": \"no <|tool_call> was needed\"}";
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body(text))
            .create_async()
            .await;

        let answer = final_text(
            adapter_at(server.url())
                .generate_chat(&[message("user", "judge this")], &[], &no_options())
                .await,
        )
        .await;

        assert_eq!(answer, text);
    }

    // ── DeepSeek's markup for tool calls in the message text ──

    /// One call as DeepSeek writes it when it answers with text. The bars are
    /// U+FF5C.
    const DSML_CALL: &str = concat!(
        "<｜DSML｜ calls>\n",
        "<｜DSML｜ invoke name=\"notes_get\">\n",
        "<｜DSML｜ parameter name=\"path\" string=\"true\">example</｜DSML｜ parameter>\n",
        "<｜DSML｜ parameter name=\"limit\" string=\"false\">1</｜DSML｜ parameter>\n",
        "</｜DSML｜ invoke>\n",
        "</｜DSML｜ calls>",
    );

    /// What the adapter makes of a model's `text`, when the request sent the
    /// tools `notes.get` and `notes.put`.
    async fn read_answer(text: &str) -> ChatResponse {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body(text))
            .create_async()
            .await;
        let tools = ["notes.get", "notes.put"].map(|name| ToolSchema {
            name: name.to_string(),
            description: "Notes".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        });
        adapter_at(server.url())
            .generate_chat(&[message("user", "go on")], &tools, &no_options())
            .await
            .expect("the provider answered")
    }

    /// zaru ITEM-830: the markup is a tool call and not the answer. A value
    /// marked `string="true"` is text as it stands, any other is JSON.
    #[tokio::test]
    async fn deepseeks_markup_in_the_text_is_read_as_a_tool_call() {
        let calls = match read_answer(DSML_CALL).await {
            ChatResponse::ToolCalls { calls, usage } => {
                assert_eq!(usage.total_tokens, 2, "the reply keeps its usage");
                calls
            }
            other => panic!("expected a tool call, got {other:?}"),
        };
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].name, "notes.get");
        assert_eq!(
            calls[0].arguments,
            serde_json::json!({"path": "example", "limit": 1})
        );
        assert!(!calls[0].id.is_empty(), "the call has an id");
    }

    /// zaru ITEM-830: several calls keep their order, each with its own id. A
    /// text value keeps its line breaks and looks like JSON without being
    /// read as JSON. Words before the markup are no part of a call.
    #[tokio::test]
    async fn several_calls_in_deepseeks_markup_keep_their_order() {
        let text = concat!(
            "I'll write it, then read it.\n\n",
            "<｜DSML｜ calls>\n",
            "<｜DSML｜ invoke name=\"notes_put\">\n",
            "<｜DSML｜ parameter name=\"body\" string=\"true\">{\"a\": 1}\n</｜DSML｜ parameter>\n",
            "<｜DSML｜ parameter name=\"tags\" string=\"false\">[\"x\"]</｜DSML｜ parameter>\n",
            "</｜DSML｜ invoke>\n",
            "<｜DSML｜ invoke name=\"notes_get\">\n",
            "</｜DSML｜ invoke>\n",
            "</｜DSML｜ calls>\n",
        );
        let calls = match read_answer(text).await {
            ChatResponse::ToolCalls { calls, .. } => calls,
            other => panic!("expected tool calls, got {other:?}"),
        };
        let read: Vec<_> = calls
            .iter()
            .map(|c| (c.name.as_str(), c.arguments.clone()))
            .collect();
        assert_eq!(
            read,
            [
                (
                    "notes.put",
                    serde_json::json!({"body": "{\"a\": 1}\n", "tags": ["x"]})
                ),
                ("notes.get", serde_json::json!({})),
            ]
        );
        assert_ne!(calls[0].id, calls[1].id);
    }

    /// A guard for zaru ITEM-830: markup that is broken, names a tool the
    /// request did not send, or is only quoted runs nothing, not even the
    /// part of it that could be read. The answer stays as the model wrote it.
    #[tokio::test]
    async fn markup_that_is_no_whole_call_of_a_sent_tool_stays_text() {
        let second_is_unknown = DSML_CALL.replace(
            "</｜DSML｜ calls>",
            "<｜DSML｜ invoke name=\"notes_drop\">\n</｜DSML｜ invoke>\n</｜DSML｜ calls>",
        );
        for text in [
            DSML_CALL.replace("notes_get", "notes_drop"),
            second_is_unknown,
            DSML_CALL.replace("</｜DSML｜ calls>", ""),
            DSML_CALL.replace("</｜DSML｜ invoke>\n", ""),
            DSML_CALL.replace("example</｜DSML｜ parameter>", "example"),
            DSML_CALL.replace(">1<", ">one<"),
            DSML_CALL.replace(" string=\"false\"", ""),
            DSML_CALL.replace("\"limit\"", "\"path\""),
            "<｜DSML｜ calls>\n</｜DSML｜ calls>".to_string(),
            format!("DeepSeek writes a call so:\n```\n{DSML_CALL}\n```"),
            format!("DeepSeek writes a call so: {DSML_CALL}"),
            format!("{DSML_CALL}\nis how DeepSeek writes a call."),
            "No <｜DSML｜ calls> were needed.".to_string(),
        ] {
            match read_answer(&text).await {
                ChatResponse::FinalText(answer) => assert_eq!(answer.text, text),
                other => panic!("expected the text {text:?}, got {other:?}"),
            }
        }
    }

    /// A guard: a conversation that ends with the user's message is sent
    /// whole, an earlier assistant message included, and the answer is the
    /// model's text alone.
    #[tokio::test]
    async fn a_conversation_ending_with_the_user_is_sent_whole_and_answered_as_is() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "model": "test-model",
                "messages": [
                    {"role": "user", "content": "one"},
                    {"role": "assistant", "content": "two"},
                    {"role": "user", "content": "three"}
                ]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body("four"))
            .expect(1)
            .create_async()
            .await;
        let messages = [
            message("user", "one"),
            message("assistant", "two"),
            message("user", "three"),
        ];

        let text = final_text(
            adapter_at(server.url())
                .generate_chat(&messages, &[], &no_options())
                .await,
        )
        .await;

        mock.assert_async().await;
        assert_eq!(text, "four");
    }

    /// A call that carries a structured output schema asks for it as
    /// `response_format` `json_schema`, the schema under `json_schema.schema`
    /// with a `name`: the OpenAI shape, and the one Workers AI's model schema
    /// for `@cf/google/gemma-4-26b-a4b-it` declares (zaru ITEM-666; measured
    /// 2026-12-19, the answer constrained to the schema). The answer is
    /// returned as the model wrote it.
    #[tokio::test]
    async fn a_structured_output_schema_is_sent_as_a_json_schema_response_format() {
        let schema = serde_json::json!({
            "type": "object",
            "required": ["score"],
            "properties": {"score": {"type": "number"}}
        });
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::Json(serde_json::json!({
                "model": "test-model",
                "messages": [{"role": "user", "content": "judge it"}],
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {"name": "answer", "schema": schema}
                }
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(answer_body("{\"score\": 1.0}"))
            .expect(1)
            .create_async()
            .await;
        let options = GenerationOptions {
            structured_output: Some(schema.clone()),
            ..no_options()
        };

        let text = final_text(
            adapter_at(server.url())
                .generate_chat(&[message("user", "judge it")], &[], &options)
                .await,
        )
        .await;

        mock.assert_async().await;
        assert_eq!(text, "{\"score\": 1.0}");
    }

    /// A provider's 429 with `Retry-After: 7` is a rate limit carrying the
    /// 7 s, which the registry's backoff honours.
    #[tokio::test]
    async fn a_rate_limit_carries_the_providers_retry_after() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(429)
            .with_header("retry-after", "7")
            .with_body("Rate limit exceeded")
            .create_async()
            .await;

        let res = adapter_at(server.url())
            .generate_chat(&[message("user", "hello")], &[], &no_options())
            .await;

        match res {
            Err(LLMError::RateLimit(Some(after))) => {
                assert_eq!(after, std::time::Duration::from_secs(7))
            }
            other => panic!("a 429 with Retry-After: 7 must carry 7 s, got {other:?}"),
        }
    }

    /// Workers AI's HTTP 500 with code 4009 ("An internal server error
    /// occured"), and a provider's 502 or 504, is the provider's
    /// unavailability of the moment, not an answer the adapter cannot read:
    /// `ServiceUnavailable` carrying the status and the body, which the
    /// registry retries inside the try (AEGIS ADR-141, Update of 2026-10-15
    /// `upstream-rate-limit-spends-no-try`, amendment
    /// `upstream-rate-limit-spends-no-try-amend-provider-5xx-2026-10-15`;
    /// Forge proof 20, run `5c024c91`, whose CODE tries died on it).
    #[tokio::test]
    async fn a_workers_ai_internal_error_is_an_upstream_unavailability() {
        const WORKERS_AI_4009_BODY: &str = r#"{"errors":[{"message":"AiError: AiError: An internal server error occured. (x)","code":4009}],"success":false,"result":{},"messages":[]}"#;
        for (status, body) in [
            (500, WORKERS_AI_4009_BODY),
            (502, "Bad Gateway"),
            (504, "Gateway Timeout"),
        ] {
            let mut server = mockito::Server::new_async().await;
            let _mock = server
                .mock("POST", "/chat/completions")
                .with_status(status)
                .with_body(body)
                .create_async()
                .await;

            let res = adapter_at(server.url())
                .generate_chat(&[message("user", "hello")], &[], &no_options())
                .await;

            match res {
                Err(LLMError::ServiceUnavailable(text)) => assert!(
                    text.contains(&status.to_string()) && text.contains(body),
                    "the unavailability carries the status and the body, got {text}"
                ),
                other => panic!("an HTTP {status} must be ServiceUnavailable, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_generation_options() {
        let options = GenerationOptions {
            max_tokens: Some(500),
            temperature: Some(0.8),
            stop_sequences: Some(vec!["END".to_string()]),
            structured_output: None,
        };
        assert_eq!(options.max_tokens, Some(500));
        assert_eq!(options.temperature, Some(0.8));
    }

    /// An answer that does not parse is logged with its parse error and
    /// length only: no part of the body, not even the value serde_json's
    /// message would quote.
    #[tokio::test]
    async fn a_response_that_does_not_parse_logs_no_part_of_its_body() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"choices":"TENANT-CONTENT-7f3a"}"#)
            .create_async()
            .await;
        let logs = crate::infrastructure::llm::test_logs::Captured::default();
        let _guard = logs.install(tracing::Level::DEBUG);
        let options = GenerationOptions {
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            structured_output: None,
        };

        let adapter = adapter_at(server.url());
        let result = adapter.generate("hi", &options).await;

        assert!(result.is_err(), "an answer that does not parse is an error");
        let text = logs.text();
        assert!(
            text.contains("LLM response parse failure"),
            "the failure is no longer logged:\n{text}"
        );
        assert!(
            !text.contains("TENANT-CONTENT-7f3a"),
            "the openai response body reached the log:\n{text}"
        );
    }
}
