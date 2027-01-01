// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Anthropic Adapter
//!
//! Implements the `LLMProvider` domain trait for Anthropic `claude-*` models.
//! Acts as an Anti-Corruption Layer (ACL): translates AEGIS domain types into
//! Anthropic Messages API payloads and back, including native `tool_use`
//! content blocks for function-calling.

use super::openai::SentToolNames;
use crate::domain::llm::{
    carries_images, images_refused, ChatMessage, ChatResponse, ChatToolCall, FinishReason,
    GenerationOptions, GenerationResponse, LLMError, LLMProvider, MessageContent, ToolSchema,
};
use crate::domain::secrets::SensitiveUrl;
use async_trait::async_trait;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

pub struct AnthropicAdapter {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
}

#[derive(Serialize)]
struct AnthropicRequest {
    model: String,
    messages: Vec<AnthropicMessage>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<serde_json::Value>>,
}

#[derive(Serialize, Deserialize)]
struct AnthropicMessage {
    role: String,
    /// Plain string for user/assistant or content-block array for tool results.
    content: serde_json::Value,
}

#[derive(Deserialize)]
struct AnthropicResponse {
    content: Vec<AnthropicContentBlock>,
    usage: AnthropicUsage,
    stop_reason: Option<String>,
}

/// Response content block — either `"text"` or `"tool_use"`.
#[derive(Deserialize)]
struct AnthropicContentBlock {
    #[serde(rename = "type")]
    block_type: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    input: serde_json::Value,
}

#[derive(Deserialize)]
struct AnthropicUsage {
    input_tokens: u32,
    output_tokens: u32,
}

impl AnthropicAdapter {
    pub fn new(endpoint: String, api_key: String, model: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint,
            api_key,
            model,
        }
    }

    fn map_stop_reason(r: Option<&str>) -> FinishReason {
        match r {
            Some("end_turn") | Some("stop_sequence") => FinishReason::Stop,
            Some("max_tokens") => FinishReason::Length,
            _ => FinishReason::Stop,
        }
    }

    fn classify_error(&self, status: StatusCode, error_text: &str) -> LLMError {
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            LLMError::Authentication(error_text.to_string())
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            LLMError::RateLimit(None)
        } else if status == StatusCode::NOT_FOUND {
            let mentions_model = serde_json::from_str::<serde_json::Value>(error_text)
                .ok()
                .map(|json| json.get("error").cloned().unwrap_or(json))
                .map(|value| {
                    let message = value
                        .get("message")
                        .and_then(|message| message.as_str())
                        .map(str::to_owned);
                    let error_type = value
                        .get("type")
                        .and_then(|error_type| error_type.as_str())
                        .map(str::to_owned);
                    (message, error_type)
                })
                .map(|(message, error_type)| {
                    message.as_deref().is_some_and(|message| {
                        message.contains(&self.model)
                            || message.to_ascii_lowercase().contains("model")
                    }) || error_type
                        .as_deref()
                        .is_some_and(|error_type| error_type.contains("model"))
                })
                .unwrap_or_else(|| {
                    let lower = error_text.to_ascii_lowercase();
                    lower.contains(&self.model.to_ascii_lowercase()) || lower.contains("model")
                });

            if mentions_model {
                LLMError::ModelNotFound(self.model.clone())
            } else {
                LLMError::Provider(format!("HTTP {status}: {error_text}"))
            }
        } else if status.is_server_error() {
            // A provider's 5xx (500, 502, 503, 504, and Anthropic's 529
            // "overloaded") is its unavailability of the moment: retried
            // inside the try, and a try it still ends is not counted.
            // `Provider` stays for an answer the adapter cannot read.
            LLMError::ServiceUnavailable(format!("HTTP {status}: {error_text}"))
        } else if status == StatusCode::BAD_REQUEST {
            // A 400 is the provider refusing this request as sent (a prompt
            // over the model's context window, among others): no retry can
            // change the answer, so it is InvalidInput, which the registry
            // does not retry, carrying the provider's message.
            LLMError::InvalidInput(format!("HTTP {status}: {error_text}"))
        } else {
            LLMError::Provider(format!("HTTP {status}: {error_text}"))
        }
    }
}

#[async_trait]
impl LLMProvider for AnthropicAdapter {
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
                "Unexpected tool_use blocks from single-turn generate()".into(),
            )),
        }
    }

    async fn generate_chat(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
        options: &GenerationOptions,
    ) -> Result<ChatResponse, LLMError> {
        // This adapter sends text only: an image part is refused before
        // any request, and the registry names the alias in the refusal.
        if carries_images(messages) {
            return Err(images_refused("anthropic"));
        }
        // Map domain ChatMessage → Anthropic message.
        // role="system" is extracted to the top-level `system` parameter; Anthropic's
        // Messages API rejects system role entries inside the messages array.
        // role="tool" becomes a "tool_result" content-block array (Anthropic pattern).
        let system_prompt: Option<String> = {
            let parts: Vec<String> = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_text())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        };

        let anthropic_messages: Vec<AnthropicMessage> = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| {
                if m.role == "tool" {
                    let content = serde_json::json!([{
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id,
                        "content": m.content.as_text(),
                    }]);
                    AnthropicMessage {
                        role: "user".to_string(), // Anthropic requires user role for tool results
                        content,
                    }
                } else if m.role == "assistant" && m.tool_calls.is_some() {
                    let mut content_blocks = Vec::new();
                    if !m.content.is_empty() {
                        content_blocks.push(serde_json::json!({
                            "type": "text",
                            "text": m.content.as_text(),
                        }));
                    }
                    for tc in m.tool_calls.as_ref().unwrap() {
                        content_blocks.push(serde_json::json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": SentToolNames::sent_form(&tc.name),
                            "input": tc.arguments,
                        }));
                    }
                    AnthropicMessage {
                        role: "assistant".to_string(),
                        content: serde_json::Value::Array(content_blocks),
                    }
                } else {
                    AnthropicMessage {
                        role: m.role.clone(),
                        content: serde_json::Value::String(m.content.as_text()),
                    }
                }
            })
            .collect();

        // Anthropic strictly forbids `.` in tool names (`^[a-zA-Z0-9_-]{1,128}$`).
        // We map `.` to `_` outbound, and a returned tool_use name back to the
        // tool's own name by looking it up among the names sent (`SentToolNames`).
        let sent_names = SentToolNames::new(tools);
        let anthropic_tools: Option<Vec<serde_json::Value>> = if tools.is_empty() {
            None
        } else {
            Some(
                tools
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "name": SentToolNames::sent_form(&t.name),
                            "description": t.description,
                            "input_schema": t.parameters,
                        })
                    })
                    .collect(),
            )
        };

        let request = AnthropicRequest {
            model: self.model.clone(),
            messages: anthropic_messages,
            max_tokens: options.max_tokens.unwrap_or(4096),
            system: system_prompt,
            temperature: options.temperature,
            tools: anthropic_tools,
        };

        let url = format!("{}/messages", self.endpoint.trim_end_matches('/'));

        tracing::debug!(
            provider = "anthropic",
            model = %self.model,
            endpoint_url = %SensitiveUrl::new(url.as_str()),
            "LLM HTTP request"
        );
        let http_started_at = std::time::Instant::now();

        let response = self
            .client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        let http_elapsed_ms = http_started_at.elapsed().as_millis() as u64;
        let status_code = response.status().as_u16();
        tracing::info!(
            provider = "anthropic",
            model = %self.model,
            status = status_code,
            elapsed_ms = http_elapsed_ms,
            "LLM HTTP response"
        );

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = super::openai::retry_after(response.headers());
            let error_text = response.text().await.unwrap_or_default();
            let excerpt: String = error_text.chars().take(512).collect();
            tracing::warn!(
                provider = "anthropic",
                model = %self.model,
                status = status.as_u16(),
                body_excerpt = %excerpt,
                "LLM upstream non-2xx"
            );
            return Err(match self.classify_error(status, &error_text) {
                LLMError::RateLimit(_) => LLMError::RateLimit(retry_after),
                other => other,
            });
        }

        let body_bytes = response
            .bytes()
            .await
            .map_err(|e| LLMError::Network(format!("Failed to read response body: {e}")))?;

        let ar: AnthropicResponse = serde_json::from_slice(&body_bytes).map_err(|e| {
            let parse_error = super::parse_failure_summary(&e);
            tracing::error!(
                provider = "anthropic",
                model = %self.model,
                status = status_code,
                body_bytes = body_bytes.len(),
                parse_error = %parse_error,
                "LLM response parse failure"
            );
            LLMError::Provider(format!("Failed to parse response: {parse_error}"))
        })?;

        let tool_calls: Vec<ChatToolCall> = ar
            .content
            .iter()
            .filter(|b| b.block_type == "tool_use")
            .map(|b| ChatToolCall {
                id: b.id.clone(),
                name: sent_names.original("anthropic", &b.name),
                arguments: b.input.clone(),
            })
            .collect();

        let usage = crate::domain::llm::TokenUsage {
            prompt_tokens: ar.usage.input_tokens,
            completion_tokens: ar.usage.output_tokens,
            total_tokens: ar.usage.input_tokens + ar.usage.output_tokens,
        };

        if !tool_calls.is_empty() {
            return Ok(ChatResponse::ToolCalls {
                calls: tool_calls,
                usage,
            });
        }

        let text = ar
            .content
            .iter()
            .filter(|b| b.block_type == "text")
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("");

        Ok(ChatResponse::FinalText(GenerationResponse {
            text,
            usage,
            provider: "anthropic".to_string(),
            model: self.model.clone(),
            finish_reason: Self::map_stop_reason(ar.stop_reason.as_deref()),
        }))
    }

    async fn health_check(&self) -> Result<(), LLMError> {
        let url = format!("{}/models", self.endpoint.trim_end_matches('/'));
        let response = self
            .client
            .get(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        if response.status() == 401 || response.status() == 403 {
            Err(LLMError::Authentication("Invalid Anthropic API key".into()))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::llm::{FinishReason, GenerationOptions};

    #[test]
    fn test_anthropic_adapter_creation() {
        let adapter = AnthropicAdapter::new(
            "https://api.anthropic.com/v1".to_string(),
            "k".to_string(),
            "claude-sonnet-4-5".to_string(),
        );
        assert_eq!(adapter.api_key, "k");
        assert_eq!(adapter.endpoint, "https://api.anthropic.com/v1");
        assert_eq!(adapter.model, "claude-sonnet-4-5");
    }

    #[test]
    fn test_stop_reason_mapping() {
        assert_eq!(
            AnthropicAdapter::map_stop_reason(Some("end_turn")),
            FinishReason::Stop
        );
        assert_eq!(
            AnthropicAdapter::map_stop_reason(Some("max_tokens")),
            FinishReason::Length
        );
        assert_eq!(
            AnthropicAdapter::map_stop_reason(Some("stop_sequence")),
            FinishReason::Stop
        );
        assert_eq!(AnthropicAdapter::map_stop_reason(None), FinishReason::Stop);
    }

    #[test]
    fn test_request_serialization() {
        let request = AnthropicRequest {
            model: "claude-sonnet-4-5".to_string(),
            messages: vec![AnthropicMessage {
                role: "user".to_string(),
                content: serde_json::Value::String("Hello".to_string()),
            }],
            max_tokens: 1024,
            system: None,
            temperature: Some(0.7),
            tools: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json["model"], "claude-sonnet-4-5");
        assert_eq!(json["messages"][0]["content"], "Hello");
        assert!(json.get("tools").is_none());
    }

    #[test]
    fn test_content_block_deserialization() {
        let json = serde_json::json!({
            "content": [
                {"type": "text", "text": "Sure, let me search."},
                {"type": "tool_use", "id": "call_1", "name": "web_search", "input": {"query": "rust async"}}
            ],
            "usage": {"input_tokens": 10, "output_tokens": 20},
            "stop_reason": "tool_use"
        });
        let ar: AnthropicResponse = serde_json::from_value(json).unwrap();
        assert_eq!(ar.content.len(), 2);
        assert_eq!(ar.content[0].block_type, "text");
        assert_eq!(ar.content[1].block_type, "tool_use");
        assert_eq!(ar.content[1].name, "web_search");
    }

    #[test]
    fn test_tool_result_message_format() {
        let content = serde_json::json!([{
            "type": "tool_result",
            "tool_use_id": "call_1",
            "content": "Search results here",
        }]);
        let msg = AnthropicMessage {
            role: "user".to_string(),
            content,
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "user");
        assert_eq!(json["content"][0]["type"], "tool_result");
    }

    #[test]
    fn test_tool_schema_to_anthropic_format() {
        let tool = ToolSchema {
            name: "read_file".to_string(),
            description: "Read a file".to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
        };
        let anthropic = serde_json::json!({
            "name": tool.name,
            "description": tool.description,
            "input_schema": tool.parameters,
        });
        assert_eq!(anthropic["name"], "read_file");
        assert!(anthropic.get("input_schema").is_some());
    }

    #[test]
    fn test_default_max_tokens() {
        let opts = GenerationOptions {
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            structured_output: None,
        };
        assert_eq!(opts.max_tokens.unwrap_or(4096), 4096);
    }

    #[test]
    fn test_usage_calculation() {
        let usage = AnthropicUsage {
            input_tokens: 100,
            output_tokens: 200,
        };
        assert_eq!(usage.input_tokens + usage.output_tokens, 300);
    }

    #[test]
    fn test_classify_error_returns_provider_for_generic_404() {
        let adapter = AnthropicAdapter::new(
            "https://api.anthropic.com/v1".to_string(),
            "k".to_string(),
            "claude-sonnet-4-5".to_string(),
        );

        let error = adapter.classify_error(
            StatusCode::NOT_FOUND,
            r#"{"type":"about:blank","title":"Not Found","detail":"Route not found"}"#,
        );

        match error {
            LLMError::Provider(message) => {
                assert!(message.contains("HTTP 404"));
                assert!(message.contains("Route not found"));
            }
            other => panic!("expected Provider error, got {other:?}"),
        }
    }

    #[test]
    fn test_classify_error_returns_invalid_input_for_400_with_the_message() {
        let adapter = AnthropicAdapter::new(
            "https://api.anthropic.com/v1".to_string(),
            "k".to_string(),
            "claude-sonnet-4-5".to_string(),
        );

        let error = adapter.classify_error(
            StatusCode::BAD_REQUEST,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#,
        );

        match error {
            LLMError::InvalidInput(message) => {
                assert!(message.contains("400"), "got: {message}");
                assert!(message.contains("prompt is too long"), "got: {message}");
            }
            other => panic!("expected InvalidInput for a 400, got {other:?}"),
        }
    }

    #[test]
    fn test_classify_error_returns_model_not_found_for_model_404() {
        let adapter = AnthropicAdapter::new(
            "https://api.anthropic.com/v1".to_string(),
            "k".to_string(),
            "claude-sonnet-4-5".to_string(),
        );

        let error = adapter.classify_error(
            StatusCode::NOT_FOUND,
            r#"{"error":{"type":"not_found_error","message":"Model claude-sonnet-4-5 not found"}}"#,
        );

        match error {
            LLMError::ModelNotFound(model) => assert_eq!(model, "claude-sonnet-4-5"),
            other => panic!("expected ModelNotFound error, got {other:?}"),
        }
    }

    /// An answer that does not parse is logged with its parse error and
    /// length only: no part of the body, not even the value serde_json's
    /// message would quote.
    #[tokio::test]
    async fn a_response_that_does_not_parse_logs_no_part_of_its_body() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/messages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"content":"TENANT-CONTENT-7f3a"}"#)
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

        let adapter =
            AnthropicAdapter::new(server.url(), "k".to_string(), "test-model".to_string());
        let result = adapter.generate("hi", &options).await;

        assert!(result.is_err(), "an answer that does not parse is an error");
        let text = logs.text();
        assert!(
            text.contains("LLM response parse failure"),
            "the failure is no longer logged:\n{text}"
        );
        assert!(
            !text.contains("TENANT-CONTENT-7f3a"),
            "the anthropic response body reached the log:\n{text}"
        );
    }
}
