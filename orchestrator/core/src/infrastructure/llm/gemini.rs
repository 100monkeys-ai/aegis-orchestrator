// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # Gemini Adapter
//!
//! Native Google Gemini adapter using the Generative Language API.

use super::openai::SentToolNames;
use crate::domain::llm::{
    carries_images, images_refused, ChatMessage, ChatResponse, ChatToolCall, FinishReason,
    GenerationOptions, GenerationResponse, LLMError, LLMProvider, MessageContent, ToolSchema,
};
use crate::domain::secrets::SensitiveUrl;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub struct GeminiAdapter {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
}

#[derive(Serialize)]
struct GeminiGenerateContentRequest {
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "systemInstruction")]
    system_instruction: Option<GeminiSystemInstruction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<GeminiTool>>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "toolConfig")]
    tool_config: Option<GeminiToolConfig>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "generationConfig")]
    generation_config: Option<GeminiGenerationConfig>,
}

#[derive(Serialize)]
struct GeminiSystemInstruction {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiTool {
    #[serde(rename = "functionDeclarations")]
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

#[derive(Serialize)]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiToolConfig {
    function_calling_config: GeminiFunctionCallingConfig,
}

#[derive(Serialize)]
struct GeminiFunctionCallingConfig {
    mode: String,
}

#[derive(Serialize)]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none", rename = "maxOutputTokens")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "stopSequences")]
    stop_sequences: Option<Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponse>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionCall {
    name: String,
    #[serde(default)]
    args: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionResponse {
    name: String,
    response: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiGenerateContentResponse {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(default)]
    usage_metadata: Option<GeminiUsageMetadata>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    #[serde(default)]
    content: Option<GeminiContent>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    #[serde(default)]
    prompt_token_count: u32,
    #[serde(default)]
    candidates_token_count: u32,
    #[serde(default)]
    total_token_count: u32,
}

impl GeminiAdapter {
    pub fn new(endpoint: String, api_key: String, model: String) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint,
            api_key,
            model,
        }
    }

    fn map_finish_reason(reason: Option<&str>) -> FinishReason {
        match reason {
            Some("MAX_TOKENS") => FinishReason::Length,
            Some("SAFETY") => FinishReason::ContentFilter,
            _ => FinishReason::Stop,
        }
    }

    /// Recursively strip JSON Schema fields that Gemini's function calling API does not support.
    fn strip_unsupported_schema_fields(schema: &serde_json::Value) -> serde_json::Value {
        match schema {
            serde_json::Value::Object(map) => {
                let mut cleaned = serde_json::Map::new();
                for (key, value) in map {
                    if key == "additionalProperties" {
                        continue;
                    }
                    cleaned.insert(key.clone(), Self::strip_unsupported_schema_fields(value));
                }
                serde_json::Value::Object(cleaned)
            }
            serde_json::Value::Array(arr) => serde_json::Value::Array(
                arr.iter()
                    .map(Self::strip_unsupported_schema_fields)
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

#[async_trait]
impl LLMProvider for GeminiAdapter {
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
        // This adapter sends text only: an image part is refused before
        // any request, and the registry names the alias in the refusal.
        if carries_images(messages) {
            return Err(images_refused("gemini"));
        }
        let system_text = messages
            .iter()
            .filter(|m| m.role == "system")
            .map(|m| m.content.as_text())
            .collect::<Vec<_>>()
            .join("\n");

        let contents: Vec<GeminiContent> = messages
            .iter()
            .filter(|m| m.role != "system")
            .map(|m| {
                let role = if m.role == "assistant" {
                    "model".to_string()
                } else {
                    "user".to_string()
                };

                if m.role == "assistant" && m.tool_calls.is_some() {
                    let mut parts = Vec::new();
                    if !m.content.is_empty() {
                        parts.push(GeminiPart {
                            text: Some(m.content.as_text()),
                            function_call: None,
                            function_response: None,
                            thought: None,
                        });
                    }
                    for tc in m.tool_calls.as_ref().unwrap_or(&Vec::new()) {
                        parts.push(GeminiPart {
                            text: None,
                            function_call: Some(GeminiFunctionCall {
                                name: SentToolNames::sent_form(&tc.name),
                                args: tc.arguments.clone(),
                            }),
                            function_response: None,
                            thought: None,
                        });
                    }
                    GeminiContent { role, parts }
                } else if m.role == "tool" {
                    GeminiContent {
                        role,
                        parts: vec![GeminiPart {
                            text: None,
                            function_call: None,
                            function_response: Some(GeminiFunctionResponse {
                                // We only have tool_call_id in domain message; keep this
                                // stable so Gemini can correlate conversationally.
                                name: m
                                    .tool_call_id
                                    .clone()
                                    .unwrap_or_else(|| "tool_result".to_string()),
                                response: serde_json::json!({
                                    "content": m.content.as_text(),
                                }),
                            }),
                            thought: None,
                        }],
                    }
                } else {
                    GeminiContent {
                        role,
                        parts: vec![GeminiPart {
                            text: Some(m.content.as_text()),
                            function_call: None,
                            function_response: None,
                            thought: None,
                        }],
                    }
                }
            })
            .collect();

        // Gemini forbids `.` in function names: `.` → `_` outbound, and a
        // returned name back to the tool's own name by looking it up among
        // the names sent (`SentToolNames`).
        let sent_names = SentToolNames::new(tools);

        let request = GeminiGenerateContentRequest {
            contents,
            system_instruction: if system_text.is_empty() {
                None
            } else {
                Some(GeminiSystemInstruction {
                    parts: vec![GeminiPart {
                        text: Some(system_text),
                        function_call: None,
                        function_response: None,
                        thought: None,
                    }],
                })
            },
            tools: if tools.is_empty() {
                None
            } else {
                Some(vec![GeminiTool {
                    function_declarations: tools
                        .iter()
                        .map(|t| GeminiFunctionDeclaration {
                            name: SentToolNames::sent_form(&t.name),
                            description: t.description.clone(),
                            parameters: Self::strip_unsupported_schema_fields(&t.parameters),
                        })
                        .collect(),
                }])
            },
            tool_config: if tools.is_empty() {
                None
            } else {
                Some(GeminiToolConfig {
                    function_calling_config: GeminiFunctionCallingConfig {
                        mode: "AUTO".to_string(),
                    },
                })
            },
            generation_config: Some(GeminiGenerationConfig {
                max_output_tokens: options.max_tokens,
                temperature: options.temperature,
                stop_sequences: options.stop_sequences.clone(),
            }),
        };

        let url = format!(
            "{}/models/{}:generateContent",
            self.endpoint.trim_end_matches('/'),
            self.model
        );

        tracing::debug!(
            provider = "gemini",
            model = %self.model,
            endpoint_url = %SensitiveUrl::new(url.as_str()),
            "LLM HTTP request"
        );
        let http_started_at = std::time::Instant::now();

        let response = self
            .client
            .post(&url)
            .header("x-goog-api-key", &self.api_key)
            .header("Content-Type", "application/json")
            .json(&request)
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        let http_elapsed_ms = http_started_at.elapsed().as_millis() as u64;
        tracing::info!(
            provider = "gemini",
            model = %self.model,
            status = response.status().as_u16(),
            elapsed_ms = http_elapsed_ms,
            "LLM HTTP response"
        );

        if !response.status().is_success() {
            let status = response.status();
            let retry_after = super::openai::retry_after(response.headers());
            let error_text = response.text().await.unwrap_or_default();
            let excerpt: String = error_text.chars().take(512).collect();
            tracing::warn!(
                provider = "gemini",
                model = %self.model,
                status = status.as_u16(),
                body_excerpt = %excerpt,
                "LLM upstream non-2xx"
            );
            return Err(if status == 401 || status == 403 {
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

        let gr: GeminiGenerateContentResponse =
            serde_json::from_slice(&body_bytes).map_err(|e| {
                let parse_error = super::parse_failure_summary(&e);
                tracing::error!(
                    provider = "gemini",
                    model = %self.model,
                    body_bytes = body_bytes.len(),
                    parse_error = %parse_error,
                    "LLM response parse failure"
                );
                LLMError::Provider(format!("Failed to parse response: {parse_error}"))
            })?;

        if gr.candidates.is_empty() {
            return Err(LLMError::Provider(
                "No response candidates from model".into(),
            ));
        }

        // Collect tool calls from all candidates, excluding thought parts
        let tool_calls: Vec<ChatToolCall> = gr
            .candidates
            .iter()
            .filter_map(|c| c.content.as_ref())
            .flat_map(|c| c.parts.iter())
            .filter(|p| !p.thought.unwrap_or(false))
            .filter_map(|p| {
                p.function_call.as_ref().map(|fc| ChatToolCall {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: sent_names.original("gemini", &fc.name),
                    arguments: fc.args.clone(),
                })
            })
            .collect();

        let usage = gr
            .usage_metadata
            .as_ref()
            .map(|usage| crate::domain::llm::TokenUsage {
                prompt_tokens: usage.prompt_token_count,
                completion_tokens: usage.candidates_token_count,
                total_tokens: usage.total_token_count,
            })
            .unwrap_or_default();

        if !tool_calls.is_empty() {
            return Ok(ChatResponse::ToolCalls {
                calls: tool_calls,
                usage,
            });
        }

        // Find the first candidate that yields non-empty text after filtering thought parts.
        // Gemini 2.5 Pro thinking mode places thought parts in early candidates; the actual
        // text response may appear in a later candidate.
        let text = gr
            .candidates
            .iter()
            .filter_map(|c| c.content.as_ref())
            .map(|c| {
                c.parts
                    .iter()
                    .filter(|p| !p.thought.unwrap_or(false))
                    .filter_map(|p| p.text.clone())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .find(|t| !t.is_empty())
            .unwrap_or_default();

        // finish_reason from the first candidate (used for token counting etc.)
        let finish_reason = gr
            .candidates
            .first()
            .and_then(|c| c.finish_reason.as_deref());

        if finish_reason == Some("UNEXPECTED_TOOL_CALL") {
            return Err(LLMError::Provider(
                "Gemini rejected tool call generation (UNEXPECTED_TOOL_CALL) — check tool schemas"
                    .into(),
            ));
        }

        Ok(ChatResponse::FinalText(GenerationResponse {
            text,
            usage,
            provider: "gemini".to_string(),
            model: self.model.clone(),
            finish_reason: Self::map_finish_reason(finish_reason),
        }))
    }

    async fn health_check(&self) -> Result<(), LLMError> {
        let url = format!("{}/models", self.endpoint.trim_end_matches('/'));
        let response = self
            .client
            .get(&url)
            .header("x-goog-api-key", &self.api_key)
            .send()
            .await
            .map_err(|e| LLMError::Network(e.to_string()))?;

        if response.status() == 401 || response.status() == 403 {
            Err(LLMError::Authentication("Invalid Gemini API key".into()))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gemini_adapter_creation() {
        let adapter = GeminiAdapter::new(
            "https://generativelanguage.googleapis.com/v1beta".to_string(),
            "k".to_string(),
            "gemini-2.5-flash".to_string(),
        );
        assert_eq!(adapter.api_key, "k");
        assert_eq!(adapter.model, "gemini-2.5-flash");
    }

    /// An answer that does not parse is logged with its parse error and
    /// length only: no part of the body, not even the value serde_json's
    /// message would quote.
    #[tokio::test]
    async fn a_response_that_does_not_parse_logs_no_part_of_its_body() {
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("POST", "/models/test-model:generateContent")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"candidates":"TENANT-CONTENT-7f3a"}"#)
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

        let adapter = GeminiAdapter::new(server.url(), "k".to_string(), "test-model".to_string());
        let result = adapter.generate("hi", &options).await;

        assert!(result.is_err(), "an answer that does not parse is an error");
        let text = logs.text();
        assert!(
            text.contains("LLM response parse failure"),
            "the failure is no longer logged:\n{text}"
        );
        assert!(
            !text.contains("TENANT-CONTENT-7f3a"),
            "the gemini response body reached the log:\n{text}"
        );
    }
}
