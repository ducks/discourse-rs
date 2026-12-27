//! discourse-ai's completions layer (lib/completions): a model's prompt
//! translated by its dialect and sent through its endpoint, the generic
//! interface every AI feature calls (`DiscourseAi::Completions::Llm`).
//!
//! Endpoint and dialect pick themselves from the model the way Rails'
//! `endpoint_for` and `dialect_for` do, in their order, so a model is
//! known (or UNKNOWN_MODEL) exactly as in Rails. Ported: Rails' own Fake
//! endpoint, which never leaves the process, and the endpoints of
//! endpoints::* with their dialects, tools, structured output and
//! thinking included. A dialect takes the uploads of a prompt as they were
//! encoded by upload_encoder.

pub mod anthropic_message_processor;
pub mod best_effort_json;
pub mod cancel_manager;
pub mod converse_message_processor;
pub mod dialects;
pub mod document_text;
pub mod endpoints;
pub mod execution_context;
pub mod gemini_interactions_message_processor;
pub mod json_completer;
pub mod json_stream_decoder;
pub mod json_streaming_tracker;
pub mod nova_message_processor;
pub mod open_ai_message_processor;
pub mod open_ai_responses_message_processor;
pub mod partials;
pub mod prompt;
pub mod prompt_hints;
pub mod response_limit;
pub mod smarter_json;
pub mod structured_output;
pub mod thinking_config;
pub mod tool_arguments;
pub mod tool_call_batch;
pub mod tool_definition;
pub mod upload_encoder;
pub mod uploads;
pub mod xml_tag_stripper;
pub mod xml_tool_processor;
pub mod xml_tools;

use std::sync::LazyLock;

use serde_json::{Value, json};
use sqlx::PgPool;

use crate::config::{Config, RailsEnv};
use crate::i18n::I18n;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

pub use partials::{Output, Partial};
pub use prompt::Prompt;

use super::llm_model::LlmModel;
use super::tokenizer::Tokenizer;

/// What a completion needs of the site: its database (the audit logs,
/// quotas and credits are written as the call goes, not in a request's
/// transaction), configuration and settings.
pub struct Cx<'a> {
    pub pool: &'a PgPool,
    pub config: &'a Config,
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
}

/// `Llm#generate`'s options, those ported.
#[derive(Debug, Clone, Default)]
pub struct GenerateOptions<'a> {
    /// `user:`, its id (the system user's is -1).
    pub user_id: Option<i64>,
    pub feature_name: Option<&'a str>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_tokens: Option<i64>,
    /// `max_response_tokens:`: a cap on the text answered, which is trimmed
    /// at it (response_limit.rs).
    pub max_response_tokens: Option<i64>,
    pub stop_sequences: Option<Vec<String>>,
    /// `partial_tool_calls:` and `output_thinking:`
    pub output: endpoints::OutputOptions,
    /// `response_format:`, `{type:, json_schema: {name:, schema:}}`.
    pub response_format: Option<Value>,
    /// `thinking_effort:`, over the model's own.
    pub thinking_effort: Option<String>,
    /// `max_tokens_is_total:`: the ceiling counts the thinking.
    pub max_tokens_is_total: bool,
    /// `extra_model_params:`, as the provider spells them.
    pub extra_model_params: endpoints::Params,
    /// The prompt's uploads, encoded; read from the store when not given.
    pub uploads: Option<&'a dialects::Uploads>,
    /// `cancel_manager:`
    pub cancel_manager: Option<&'a cancel_manager::CancelManager>,
    /// `execution_context:`
    pub execution_context: Option<&'a execution_context::ExecutionContext>,
    /// `feature_context:`, for the audit log.
    pub feature_context: Option<Value>,
}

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

    /// `Llm#generate`: the prompt's completion, streamed to `partial` as it
    /// arrives when one is given (Rails' block). A provider failure is the
    /// inner error, as Rails raises CompletionFailed; an exceeded quota or
    /// credit limit is an outer one, as Rails leaves those to the caller.
    pub async fn generate(
        &self,
        cx: &Cx<'_>,
        prompt: &Prompt,
        opts: &GenerateOptions<'_>,
        mut partial: Option<endpoints::base::PartialFn<'_>>,
    ) -> Result<Result<Output, CompletionFailed>, AppError> {
        let response_limit = opts.max_response_tokens.filter(|l| *l > 0);
        let mut params = endpoints::Params::new();
        if let Some(max_tokens) = opts.max_tokens {
            params.insert("max_tokens".into(), json!(max_tokens));
        }
        if let Some(stop) = &opts.stop_sequences {
            params.insert("stop_sequences".into(), json!(stop));
        }
        if let Some(effort) = &opts.thinking_effort {
            params.insert("thinking_effort".into(), json!(effort));
        }
        params.insert(
            "max_tokens_is_total".into(),
            json!(opts.max_tokens_is_total),
        );
        if cx
            .settings
            .get("ai_llm_temperature_top_p_enabled")?
            .truthy()
        {
            if let Some(t) = opts.temperature {
                params.insert("temperature".into(), json!(t));
            }
            if let Some(p) = opts.top_p {
                params.insert("top_p".into(), json!(p));
            }
        }
        if let Some(format) = &opts.response_format {
            params.insert("response_format".into(), format.clone());
        }
        for (key, value) in &opts.extra_model_params {
            params.insert(key.clone(), value.clone());
        }
        params.retain(|_, v| !v.is_null());
        if self.endpoint == EndpointKind::Fake {
            return Ok(Ok(endpoints::fake::perform_completion(partial)));
        }
        let tokenizer = Tokenizer::for_class(&self.model.tokenizer, &cx.config.ai_tokenizers_dir)?;
        let (custom, api_key) = {
            let mut conn = cx.pool.acquire().await?;
            let mut custom = serde_json::Map::new();
            for key in endpoints::CUSTOM_PARAMS {
                if let Some(v) = self
                    .model
                    .lookup_custom_param(&mut conn, cx.settings, key)
                    .await?
                {
                    custom.insert(key.to_string(), v);
                }
            }
            (
                endpoints::CustomParams(custom),
                self.model.resolved_api_key(&mut conn).await?,
            )
        };
        // Without a ceiling of the caller's, the provider's is the answer's
        // with room for thinking.
        if let Some(limit) = response_limit
            && !params.contains_key("max_tokens")
        {
            let allowance = thinking_config::ThinkingConfig::response_allowance_for(
                &custom,
                opts.thinking_effort.as_deref(),
            );
            params.insert("max_tokens".into(), json!(limit + allowance));
            params.insert("max_tokens_is_total".into(), json!(true));
        }
        use endpoints::open_ai::{Flavor, OpenAi};
        // OpenAiShared's `model_uri`: an `srv://` URL resolved to the
        // server its SRV records elect, for every endpoint built on OpenAi.
        let srv_url = match (self.endpoint, self.model.url.as_deref()) {
            (
                EndpointKind::OpenAi
                | EndpointKind::OpenAiResponses
                | EndpointKind::OpenRouter
                | EndpointKind::Mistral
                | EndpointKind::Vllm,
                Some(url),
            ) if url.starts_with("srv://") => {
                let flavor = if self.endpoint == EndpointKind::OpenAiResponses {
                    Flavor::Responses
                } else {
                    Flavor::OpenAi
                };
                Some(
                    super::dns_srv::endpoint_url(
                        cx.pool,
                        cx.config,
                        cx.settings,
                        url,
                        OpenAi::srv_fallback_path(flavor),
                    )
                    .await?,
                )
            }
            _ => None,
        };
        let open_ai = |api_key, flavor, base_url| {
            OpenAi::new(self.model, &custom, api_key, tokenizer)
                .flavored(flavor, base_url)
                .resolved_url(srv_url.clone())
        };
        // AwsBedrockConverse makes its request through its own perform_completion!
        // (the AWS SDK's), the others through Base's.
        let mut converse = None;
        let mut provider: Option<Box<dyn endpoints::Provider + '_>> = if self.endpoint
            == EndpointKind::AwsBedrockConverse
        {
            converse = Some(endpoints::aws_bedrock_converse::AwsBedrockConverse::new(
                self.model, &custom, api_key, tokenizer,
            ));
            None
        } else {
            Some(match self.endpoint {
                EndpointKind::OpenAi => Box::new(open_ai(api_key, Flavor::OpenAi, String::new())),
                EndpointKind::OpenAiResponses => {
                    Box::new(open_ai(api_key, Flavor::Responses, String::new()))
                }
                EndpointKind::OpenRouter => {
                    Box::new(open_ai(api_key, Flavor::OpenRouter, String::new()))
                }
                EndpointKind::Mistral => Box::new(open_ai(api_key, Flavor::Mistral, String::new())),
                EndpointKind::Vllm => {
                    // `llm_model&.api_key || SiteSetting.ai_vllm_api_key`: the
                    // setting is gone from the plugin, so Rails raises for a
                    // model without a key.
                    let Some(key) = api_key else {
                        return Err(Unsupported(
                        "a vLLM model without an API key (Rails reads ai_vllm_api_key, a setting it no longer has)",
                    )
                    .into());
                    };
                    let key = Some(key);
                    let urls = crate::url::Urls {
                        config: cx.config,
                        settings: cx.settings,
                    };
                    let base_url = urls.base_url()?;
                    Box::new(open_ai(key, Flavor::Vllm, base_url))
                }
                EndpointKind::Anthropic => Box::new(endpoints::anthropic::Anthropic::new(
                    self.model, &custom, api_key, tokenizer,
                )),
                EndpointKind::AwsBedrock => {
                    use endpoints::aws_bedrock::AwsBedrock;
                    // `llm_model.aws_bedrock_credentials`: a role's, assumed
                    // through STS, else the static key pair.
                    let region = custom.to_s("region").unwrap_or_default();
                    let credentials = match custom
                        .to_s("role_arn")
                        .filter(|a| !crate::ruby::is_blank(a))
                    {
                        Some(role_arn) => {
                            super::aws::assume_role(
                                cx.config,
                                &role_arn,
                                &format!("discourse-bedrock-{}", std::process::id()),
                                &region,
                            )
                            .await?
                        }
                        None => AwsBedrock::static_credentials(&custom, api_key),
                    };
                    Box::new(AwsBedrock::new(
                        self.model,
                        &custom,
                        credentials,
                        tokenizer,
                        super::t(cx.i18n, "discourse_ai.llm_models.bedrock_invalid_url", &[]),
                        self.dialect,
                    ))
                }
                EndpointKind::Gemini => Box::new(endpoints::gemini::Gemini::new(
                    self.model, &custom, api_key, tokenizer,
                )),
                EndpointKind::GeminiInteractions => {
                    Box::new(endpoints::gemini_interactions::GeminiInteractions::new(
                        self.model, &custom, api_key, tokenizer,
                    ))
                }
                EndpointKind::GoogleVertexAi => {
                    // `llm_model.api_key.presence || adc_token`
                    let token = match api_key.filter(|k| !crate::ruby::is_blank(k)) {
                        Some(k) => Some(k),
                        None => endpoints::gemini::adc_token(cx.config).await,
                    };
                    Box::new(
                        endpoints::gemini::Gemini::new(self.model, &custom, None, tokenizer)
                            .vertex(token.unwrap_or_default()),
                    )
                }
                EndpointKind::SambaNova => Box::new(endpoints::samba_nova::SambaNova::new(
                    self.model, &custom, api_key, tokenizer,
                )),
                EndpointKind::Ollama => Box::new(endpoints::ollama::Ollama::new(
                    self.model, &custom, tokenizer,
                )),
                EndpointKind::HuggingFace => Box::new(endpoints::hugging_face::HuggingFace::new(
                    self.model, &custom, api_key, tokenizer,
                )),
                EndpointKind::Cohere => Box::new(endpoints::cohere::Cohere::new(
                    self.model, &custom, api_key, tokenizer,
                )),
                EndpointKind::Fake | EndpointKind::AwsBedrockConverse => {
                    unreachable!("answered above")
                }
            })
        };
        if let Some(c) = converse.as_mut() {
            endpoints::Provider::configure(c, opts.output);
        }
        if let Some(p) = provider.as_mut() {
            p.configure(opts.output);
        }
        let params = match (converse.as_mut(), provider.as_mut()) {
            (Some(c), _) => endpoints::Provider::prepare_model_params(c, &params),
            (None, Some(p)) => p.prepare_model_params(&params),
            (None, None) => unreachable!("one endpoint or the other"),
        };
        let read_uploads;
        let uploads = match opts.uploads {
            Some(uploads) => uploads,
            None => {
                let mut skips = Vec::new();
                // Ollama's dialect sends images whatever the model.
                let images =
                    self.model.native_vision() || self.dialect == dialects::DialectKind::Ollama;
                read_uploads =
                    upload_encoder::for_prompt(cx, prompt, images, self.model, &mut skips).await?;
                if let Some(context) = opts.execution_context {
                    context.record_skips(skips);
                }
                &read_uploads
            }
        };
        let strict = cx.settings.get("ai_strict_token_counting")?.truthy();
        let dialect = dialects::Dialect {
            kind: self.dialect,
            prompt,
            model: self.model,
            opts: &params,
            tokenizer,
            uploads,
            strict,
            disable_native_tools: custom.truthy("disable_native_tools"),
            enable_native_tool: custom.truthy("enable_native_tool"),
            disable_system_prompt: custom.truthy("disable_system_prompt"),
        };
        // A stream is ended at the limit by a cancel of its own, so that the
        // caller's is never tripped.
        let streaming = partial.is_some();
        let own_cancel = response_limit
            .filter(|_| partial.is_some())
            .map(|_| cancel_manager::CancelManager::child(opts.cancel_manager));
        let audit_log_id = std::sync::atomic::AtomicI64::new(0);
        let call = endpoints::base::Call {
            cx,
            model: self.model,
            user_id: opts.user_id,
            feature_name: opts.feature_name,
            tokenizer,
            cancel: own_cancel.as_ref().or(opts.cancel_manager),
            output: opts.output,
            feature_context: opts.feature_context.as_ref(),
            audit_log_id: &audit_log_id,
        };
        let limiter = |limit| response_limit::ResponseLimiter::new(limit, tokenizer, strict);
        let mut stream_limiter = response_limit.map(limiter);
        let mut limited = |p: &Partial| {
            let Some(blk) = partial.as_deref_mut() else {
                return;
            };
            let (Partial::Text(text), Some(limiter)) = (p, stream_limiter.as_mut()) else {
                return blk(p);
            };
            // An empty text says that structured output was broken.
            if text.is_empty() {
                return blk(p);
            }
            if let Some(kept) = limiter.push(text) {
                blk(&Partial::Text(kept));
            }
            if limiter.tripped
                && let Some(cancel) = &own_cancel
            {
                cancel.cancel();
            }
        };
        let blk: Option<endpoints::base::PartialFn<'_>> =
            if streaming { Some(&mut limited) } else { None };
        let result = match (converse.as_mut(), provider.as_mut()) {
            (Some(c), _) => {
                endpoints::aws_bedrock_converse::perform_completion(
                    &call,
                    c,
                    &dialect,
                    params.clone(),
                    blk,
                )
                .await?
            }
            (None, Some(p)) => {
                endpoints::base::perform_completion(
                    &call,
                    p.as_mut(),
                    &dialect,
                    params.clone(),
                    blk,
                )
                .await?
            }
            (None, None) => unreachable!("one endpoint or the other"),
        };
        let Some(limit) = response_limit else {
            return Ok(result);
        };
        // Structured output is exempt: cut, it would not be JSON.
        let (result, truncated) = match result {
            Ok(output) if opts.response_format.is_none() => {
                let (output, truncated) = limiter(limit).truncate(output);
                (Ok(output), truncated)
            }
            other => (other, false),
        };
        // The log was written before the answer was cut.
        let id = audit_log_id.into_inner();
        if (truncated || stream_limiter.is_some_and(|l| l.tripped)) && id != 0 {
            super::audit_log::mark_truncated(cx.pool, id, "max_response_tokens").await?;
        }
        Ok(result)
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
