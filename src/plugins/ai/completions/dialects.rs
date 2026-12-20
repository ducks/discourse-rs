//! lib/completions/dialects: how a prompt is written for a provider.
//! `Dialect.dialect_for` picks the first that can translate for the
//! model, Fake first in development and test; OpenAiCompatible takes
//! whatever is left.

use crate::config::RailsEnv;

use super::super::llm_model::LlmModel;

/// The dialect classes, in `dialect_for`'s order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialectKind {
    Fake,
    OpenAiResponses,
    ChatGpt,
    GeminiInteractions,
    Gemini,
    Converse,
    Claude,
    Command,
    Ollama,
    Mistral,
    Nova,
    Vllm,
    OpenAiCompatible,
}

impl DialectKind {
    /// `Dialect.dialect_for(llm_model)`: never none, as OpenAiCompatible
    /// translates for any model.
    pub fn for_model(model: &LlmModel, env: RailsEnv) -> DialectKind {
        let provider = model.provider.as_str();
        let responses_url = model
            .url
            .as_deref()
            .unwrap_or_default()
            .contains("/v1/responses");
        let bedrock_named = |needle: &str| provider == "aws_bedrock" && model.name.contains(needle);
        if provider == "fake" && env != RailsEnv::Production {
            DialectKind::Fake
        } else if responses_url && matches!(provider, "open_ai" | "azure") {
            DialectKind::OpenAiResponses
        } else if matches!(provider, "open_router" | "open_ai" | "azure") {
            DialectKind::ChatGpt
        } else if provider == "gemini_interactions" {
            DialectKind::GeminiInteractions
        } else if matches!(provider, "google" | "google_vertex_ai") {
            DialectKind::Gemini
        } else if provider == "aws_bedrock_converse" {
            DialectKind::Converse
        } else if provider == "anthropic" || bedrock_named("anthropic") || bedrock_named("claude") {
            DialectKind::Claude
        } else if provider == "cohere" {
            DialectKind::Command
        } else if provider == "ollama" {
            DialectKind::Ollama
        } else if provider == "mistral" {
            DialectKind::Mistral
        } else if bedrock_named("amazon.nova") {
            DialectKind::Nova
        } else if provider == "vllm" {
            DialectKind::Vllm
        } else {
            DialectKind::OpenAiCompatible
        }
    }
}
