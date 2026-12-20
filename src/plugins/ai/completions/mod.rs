//! discourse-ai's completions layer (lib/completions): a model's prompt
//! translated by its dialect and sent through its endpoint, the generic
//! interface every AI feature calls (`DiscourseAi::Completions::Llm`).
//!
//! Endpoint and dialect pick themselves from the model the way Rails'
//! `endpoint_for` and `dialect_for` do, in their order, so a model is
//! known (or UNKNOWN_MODEL) exactly as in Rails. Ported so far: Rails' own
//! Fake endpoint, which never leaves the process (what tests and
//! recordings use). A completion through any provider's endpoint is
//! refused until its endpoint is ported (OpenAI's and Anthropic's next,
//! ROADMAP item 202).

pub mod dialects;
pub mod endpoints;
pub mod prompt;

use std::sync::LazyLock;

use serde_json::Value;

use crate::config::RailsEnv;
use crate::{AppError, Unsupported};

pub use prompt::Prompt;

use super::llm_model::LlmModel;

/// `Endpoints::Base::CompletionFailed`: the provider refused or failed,
/// with the message an admin sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionFailed(pub String);

impl std::fmt::Display for CompletionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for CompletionFailed {}

/// `Llm.provider_names`: Fake and Ollama only outside production.
pub fn provider_names(env: RailsEnv) -> Vec<&'static str> {
    let mut providers = vec![
        "aws_bedrock",
        "aws_bedrock_converse",
        "anthropic",
        "vllm",
        "hugging_face",
        "cohere",
        "open_ai",
        "google",
        "gemini_interactions",
        "google_vertex_ai",
        "azure",
        "samba_nova",
        "mistral",
        "open_router",
        "groq",
    ];
    if env != RailsEnv::Production {
        providers.push("fake");
        providers.push("ollama");
    }
    providers
}

/// `Llm.tokenizer_names`: `BasicTokenizer.available_llm_tokenizers`'
/// class names (the discourse_ai-tokenizers gem).
pub const TOKENIZER_NAMES: [&str; 6] = [
    "DiscourseAi::Tokenizer::AnthropicTokenizer",
    "DiscourseAi::Tokenizer::GeminiTokenizer",
    "DiscourseAi::Tokenizer::Llama3Tokenizer",
    "DiscourseAi::Tokenizer::MistralTokenizer",
    "DiscourseAi::Tokenizer::OpenAiTokenizer",
    "DiscourseAi::Tokenizer::QwenTokenizer",
];

/// `Llm.presets` (LlmPresets.all): the models the admin offers to fill in,
/// by provider, as lib/completions/llm_presets.rb builds them.
pub fn presets() -> &'static Value {
    static PRESETS: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("presets.json")).expect("presets.json is JSON")
    });
    &PRESETS
}

/// The endpoint classes of lib/completions/endpoints, in the order
/// `Endpoints::Base.endpoint_for` tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    AwsBedrockConverse,
    AwsBedrock,
    OpenAi,
    OpenAiResponses,
    HuggingFace,
    GeminiInteractions,
    Gemini,
    GoogleVertexAi,
    Vllm,
    Anthropic,
    Cohere,
    SambaNova,
    Mistral,
    OpenRouter,
    Ollama,
    Fake,
}

impl EndpointKind {
    /// `endpoint_for(llm_model)`: the first whose `can_contact?` takes the
    /// provider (and, for OpenAI's two APIs, the URL); Ollama outside
    /// production, Fake in development and test. None is UNKNOWN_MODEL.
    pub fn for_model(provider: &str, url: Option<&str>, env: RailsEnv) -> Option<EndpointKind> {
        let responses_url = url.unwrap_or_default().contains("/v1/responses");
        Some(match provider {
            "aws_bedrock_converse" => EndpointKind::AwsBedrockConverse,
            "aws_bedrock" => EndpointKind::AwsBedrock,
            "open_ai" | "azure" if responses_url => EndpointKind::OpenAiResponses,
            "open_ai" | "azure" | "groq" => EndpointKind::OpenAi,
            "hugging_face" => EndpointKind::HuggingFace,
            "gemini_interactions" => EndpointKind::GeminiInteractions,
            "google" => EndpointKind::Gemini,
            "google_vertex_ai" => EndpointKind::GoogleVertexAi,
            "vllm" => EndpointKind::Vllm,
            "anthropic" => EndpointKind::Anthropic,
            "cohere" => EndpointKind::Cohere,
            "samba_nova" => EndpointKind::SambaNova,
            "mistral" => EndpointKind::Mistral,
            "open_router" => EndpointKind::OpenRouter,
            "ollama" if env != RailsEnv::Production => EndpointKind::Ollama,
            "fake" if env != RailsEnv::Production => EndpointKind::Fake,
            _ => return None,
        })
    }

    /// `requires_configured_url?`: Bedrock and Vertex AI build theirs.
    pub fn requires_configured_url(self) -> bool {
        !matches!(
            self,
            EndpointKind::AwsBedrock
                | EndpointKind::AwsBedrockConverse
                | EndpointKind::GoogleVertexAi
        )
    }

    /// `supports_environment_credentials?`: the SDKs that find their own.
    pub fn supports_environment_credentials(self) -> bool {
        matches!(
            self,
            EndpointKind::AwsBedrockConverse | EndpointKind::GoogleVertexAi
        )
    }
}

/// `Llm.provider_capabilities`: what the admin's provider form needs,
/// each provider's endpoint probed with a blank URL.
pub fn provider_capabilities(env: RailsEnv) -> Value {
    let mut out = serde_json::Map::new();
    for provider in provider_names(env) {
        let requires = EndpointKind::for_model(provider, Some(""), env)
            .is_none_or(EndpointKind::requires_configured_url);
        out.insert(
            provider.to_string(),
            serde_json::json!({ "requires_configured_url": requires }),
        );
    }
    Value::Object(out)
}

/// `Llm.proxy(model)`: the model with its dialect and endpoint.
pub struct Llm<'a> {
    pub model: &'a LlmModel,
    pub dialect: dialects::DialectKind,
    pub endpoint: EndpointKind,
}

impl<'a> Llm<'a> {
    /// `Llm.proxy`: UNKNOWN_MODEL (None) when no endpoint takes the model.
    pub fn proxy(model: &'a LlmModel, env: RailsEnv) -> Option<Llm<'a>> {
        let endpoint = EndpointKind::for_model(&model.provider, model.url.as_deref(), env)?;
        Some(Llm {
            model,
            dialect: dialects::DialectKind::for_model(model, env),
            endpoint,
        })
    }

    /// `Llm#generate`: the prompt's completion as text, streamed to
    /// `partial` as it arrives when one is given (Rails' block). A provider
    /// failure is the inner error, as Rails raises CompletionFailed. The
    /// model params (temperature, top_p, max_tokens, the feature's name)
    /// arrive with the provider endpoints that send them.
    pub async fn generate(
        &self,
        _prompt: &Prompt,
        partial: Option<&mut (dyn FnMut(&str) + Send)>,
    ) -> Result<Result<String, CompletionFailed>, AppError> {
        match self.endpoint {
            EndpointKind::Fake => Ok(Ok(endpoints::fake::perform_completion(partial))),
            _ => Err(Unsupported("completions through a provider's endpoint").into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_picked_as_rails_picks_them() {
        let dev = RailsEnv::Development;
        let pick = |p: &str, url: &str| EndpointKind::for_model(p, Some(url), dev);
        assert_eq!(
            pick("open_ai", "https://api.openai.com/v1/chat/completions"),
            Some(EndpointKind::OpenAi)
        );
        assert_eq!(
            pick("azure", "https://x.test/v1/responses"),
            Some(EndpointKind::OpenAiResponses)
        );
        assert_eq!(
            pick("groq", "https://x.test/v1/responses"),
            Some(EndpointKind::OpenAi)
        );
        assert_eq!(pick("fake", ""), Some(EndpointKind::Fake));
        assert_eq!(
            EndpointKind::for_model("fake", None, RailsEnv::Production),
            None
        );
        assert_eq!(pick("nope", ""), None);
    }

    #[test]
    fn production_offers_no_fake_or_ollama() {
        assert!(provider_names(RailsEnv::Development).contains(&"fake"));
        assert!(!provider_names(RailsEnv::Production).contains(&"ollama"));
    }

    #[test]
    fn bedrock_and_vertex_need_no_url() {
        let caps = provider_capabilities(RailsEnv::Development);
        assert_eq!(caps["aws_bedrock"]["requires_configured_url"], false);
        assert_eq!(caps["google_vertex_ai"]["requires_configured_url"], false);
        assert_eq!(caps["anthropic"]["requires_configured_url"], true);
        assert_eq!(caps["fake"]["requires_configured_url"], true);
    }
}
