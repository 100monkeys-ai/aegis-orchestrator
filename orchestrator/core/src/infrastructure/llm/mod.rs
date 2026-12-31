// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! # LLM Provider Anti-Corruption Layer (ADR-009)
//!
//! Adapter implementations translating between the orchestrator's internal
//! `LLMProvider` domain trait and vendor-specific APIs.
//! Following the Anti-Corruption Layer pattern (AGENTS.md §Anti-Corruption Layer),
//! external LLM concepts (model names, message formats, rate limits) are
//! translated at this boundary and never leak into domain types.
//!
//! | Module | Provider | Notes |
//! |--------|----------|-------|
//! | [`openai`] | OpenAI `gpt-*` / Azure OpenAI | Default provider |
//! | [`anthropic`] | Anthropic `claude-*` | |
//! | [`gemini`] | Google Gemini `gemini-*` | Native Gemini API |
//! | [`ollama`] | Ollama local models | Dev/offline use |
//! | [`workers_ai_image`] | Workers AI image models | `/ai/run`, multipart |
//! | [`registry`] | `ProviderRegistry` | Selects provider by manifest `spec.runtime.model` |
//!
//! See ADR-009 (LLM Provider Strategy).

// LLM Provider Infrastructure - Anti-Corruption Layer Implementations
//
// Implements LLM provider adapters following ADR-009.
// Each provider adapter translates between our domain interface and external APIs.

pub mod anthropic;
pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod registry;
pub mod workers_ai_image;

pub use registry::ProviderRegistry;

/// A provider answer that did not parse, described without any part of it:
/// serde_json's own message can quote the offending value, which is the
/// model's completion.
pub(crate) fn parse_failure_summary(error: &serde_json::Error) -> String {
    format!(
        "{:?} error at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}

/// Every log line the code under test writes, for tests of what is logged.
#[cfg(test)]
pub(crate) mod test_logs {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Captured {
        /// Capture every event at `level` and above on this thread for as
        /// long as the guard lives.
        pub(crate) fn install(&self, level: tracing::Level) -> tracing::subscriber::DefaultGuard {
            let writer = self.clone();
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(move || writer.clone())
                    .with_ansi(false)
                    .with_max_level(level)
                    .finish(),
            )
        }

        pub(crate) fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }
}
