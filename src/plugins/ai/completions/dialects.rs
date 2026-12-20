//! lib/completions/dialects: how a prompt is written for a provider.
//! `Dialect.dialect_for` picks the first that can translate for the
//! model, Fake first in development and test; OpenAiCompatible takes
//! whatever is left.
//!
//! Translated so far: ChatGpt (OpenAI's Chat Completions, Azure, OpenRouter)
//! and Claude (Anthropic's Messages API), for prompts of text messages,
//! trimmed to the model's context window as `Dialect#trim_messages` does.
//! Tools (their XML or native definitions and messages) and uploads come
//! with the features that send them.

use serde_json::{Map, Value, json};

use super::super::llm_model::LlmModel;
use super::super::tokenizer::Tokenizer;
use super::prompt::{Message, MessageType, Prompt};
use crate::config::RailsEnv;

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

/// `Dialects::Claude::ClaudePrompt`
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudePrompt {
    pub system_prompt: Option<String>,
    pub messages: Vec<Value>,
    /// Native tool definitions; none until tools are ported.
    pub tools: Vec<Value>,
}

impl ClaudePrompt {
    /// `has_tools?`
    pub fn has_tools(&self) -> bool {
        !self.tools.is_empty()
    }
}

/// A prompt in a provider's terms.
#[derive(Debug, Clone, PartialEq)]
pub enum Translated {
    /// The OpenAI-shaped list of role messages.
    Messages(Vec<Value>),
    Claude(ClaudePrompt),
}

/// A dialect bound to its prompt and model (`dialect_klass.new(prompt,
/// llm_model, opts:)`).
pub struct Dialect<'a> {
    pub kind: DialectKind,
    pub prompt: &'a Prompt,
    pub model: &'a LlmModel,
    /// The model params the call resolved (`opts:`).
    pub opts: &'a Map<String, Value>,
    pub tokenizer: Tokenizer,
    /// `ai_strict_token_counting`
    pub strict: bool,
    /// `lookup_custom_param("disable_native_tools")`, truthy.
    pub disable_native_tools: bool,
}

/// An option's integer value (`opts[:x]`), when set.
fn opt_i(opts: &Map<String, Value>, key: &str) -> Option<i64> {
    opts.get(key)
        .filter(|v| !v.is_null())
        .map(|v| super::open_ai_message_processor::rb_to_i(Some(v)))
}

impl Dialect<'_> {
    /// `native_tool_support?`
    pub fn native_tool_support(&self) -> bool {
        match self.kind {
            DialectKind::ChatGpt | DialectKind::Claude => !self.disable_native_tools,
            _ => false,
        }
    }

    /// `max_prompt_tokens`
    pub fn max_prompt_tokens(&self) -> i64 {
        let model_max = i64::from(self.model.max_prompt_tokens.unwrap_or(0));
        match self.kind {
            // A buffer for the output and for counting that is never
            // exact (tools add their own size, when there are tools).
            DialectKind::ChatGpt => {
                let buffer = opt_i(self.opts, "reserved_output_tokens")
                    .or_else(|| opt_i(self.opts, "max_tokens"))
                    .unwrap_or(2500)
                    + 50;
                model_max - buffer
            }
            // `max_prompt_tokens_with_reserved_output`
            _ => {
                let reserved = opt_i(self.opts, "reserved_output_tokens").unwrap_or(0);
                if reserved <= 0 {
                    model_max
                } else {
                    (model_max - reserved).max(0)
                }
            }
        }
    }

    /// `per_message_overhead`: OpenAI counts about 4 tokens a message.
    fn per_message_overhead(&self) -> i64 {
        match self.kind {
            DialectKind::ChatGpt => 4,
            _ => 0,
        }
    }

    /// `calculate_message_token`: ChatGpt counts the content with the
    /// message's name (which generic messages do not have).
    fn message_tokens(&self, content: &str) -> i64 {
        self.tokenizer.size(content) as i64
    }

    /// `trim_messages`: the system message (cut to 60% of the window when
    /// longer), then the newest messages that fit, the oldest of those cut
    /// to what is left.
    fn trim_messages(&self) -> Vec<Message> {
        let messages = &self.prompt.messages;
        let prompt_limit = self.max_prompt_tokens();
        let overhead = self.per_message_overhead();
        let mut current: i64 = 0;
        let mut trimmed = Vec::new();
        let mut rest = &messages[..];
        if let Some(first) = messages.first()
            && first.kind == MessageType::System
        {
            let max_system_tokens = prompt_limit as f64 * 0.6;
            let mut system = first.clone();
            let size = self.message_tokens(&system.content);
            if (size as f64) > max_system_tokens {
                system.content =
                    self.tokenizer
                        .truncate(&system.content, max_system_tokens, self.strict);
            }
            current += self.message_tokens(&system.content);
            trimmed.push(system);
            rest = &messages[1..];
        }
        let mut reversed: Vec<Message> = Vec::new();
        for msg in rest.iter().rev() {
            if current >= prompt_limit {
                break;
            }
            let mut tokens = self.message_tokens(&msg.content);
            let mut dupped = msg.clone();
            let available = prompt_limit - current - overhead;
            if tokens > available {
                dupped.content = if available <= 0 {
                    String::new()
                } else {
                    self.tokenizer
                        .truncate(&dupped.content, available as f64, self.strict)
                };
                tokens = self.message_tokens(&dupped.content);
            }
            if crate::ruby::is_blank(&dupped.content) {
                continue;
            }
            current += tokens + overhead;
            reversed.push(dupped);
        }
        reversed.reverse();
        trimmed.extend(reversed);
        trimmed
    }

    /// `translate`
    pub fn translate(&self) -> Translated {
        let messages = self.trim_messages();
        match self.kind {
            DialectKind::Claude => {
                let mut translated: Vec<Value> =
                    messages.iter().map(|m| self.claude_message(m)).collect();
                let mut system_prompt = None;
                if translated.first().is_some_and(|m| m["role"] == "system") {
                    let first = translated.remove(0);
                    system_prompt = first["content"].as_str().map(str::to_string);
                }
                // Consecutive turns of one role get an "OK" between them.
                let mut interleaved: Vec<Value> = Vec::new();
                for message in translated {
                    if let Some(previous) = interleaved.last() {
                        if previous["role"] == "user" && message["role"] == "user" {
                            interleaved.push(json!({ "role": "assistant", "content": "OK" }));
                        } else if previous["role"] == "assistant" && message["role"] == "assistant"
                        {
                            interleaved.push(json!({ "role": "user", "content": "OK" }));
                        }
                    }
                    interleaved.push(message);
                }
                Translated::Claude(ClaudePrompt {
                    system_prompt: system_prompt.filter(|s| !crate::ruby::is_blank(s)),
                    messages: interleaved,
                    tools: Vec::new(),
                })
            }
            _ => Translated::Messages(messages.iter().map(|m| self.chat_gpt_message(m)).collect()),
        }
    }

    /// ChatGpt's `supports_developer_messages?`: the newer reasoning
    /// models take the system prompt as a developer message.
    fn supports_developer_messages(&self) -> bool {
        let name = self.model.name.as_str();
        !self.legacy_reasoning_model()
            && self.model.provider == "open_ai"
            && ["o1", "o3", "gpt-5", "gpt-6"]
                .iter()
                .any(|p| name.starts_with(p))
    }

    /// `legacy_reasoning_model?`: o1-preview and o1-mini, which take it as
    /// a user message.
    fn legacy_reasoning_model(&self) -> bool {
        self.model.provider == "open_ai"
            && (self.model.name.starts_with("o1-preview") || self.model.name.starts_with("o1-mini"))
    }

    /// `embed_user_ids?`: a speaker's id not valid as a `name` goes into
    /// the text instead, for every message.
    fn embed_user_ids(&self) -> bool {
        self.prompt.messages.iter().any(|m| {
            m.kind == MessageType::User
                && m.id.as_deref().is_some_and(|id| {
                    id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
        })
    }

    fn user_id<'m>(&self, msg: &'m Message) -> Option<&'m str> {
        msg.id
            .as_deref()
            .filter(|id| msg.kind == MessageType::User && !crate::ruby::is_blank(id))
    }

    fn chat_gpt_message(&self, msg: &Message) -> Value {
        match msg.kind {
            MessageType::System => {
                let role = if self.supports_developer_messages() {
                    "developer"
                } else if self.legacy_reasoning_model() {
                    "user"
                } else {
                    "system"
                };
                json!({ "role": role, "content": msg.content })
            }
            MessageType::User | MessageType::Model => {
                let role = if msg.kind == MessageType::User {
                    "user"
                } else {
                    "assistant"
                };
                let mut out = Map::new();
                out.insert("role".into(), json!(role));
                let mut text = String::new();
                if let Some(id) = self.user_id(msg) {
                    if self.embed_user_ids() {
                        text.push_str(&format!("{id}: "));
                    } else {
                        out.insert("name".into(), json!(id));
                    }
                }
                text.push_str(&msg.content);
                out.insert("content".into(), text_content(text));
                Value::Object(out)
            }
        }
    }

    fn claude_message(&self, msg: &Message) -> Value {
        match msg.kind {
            MessageType::System => json!({ "role": "system", "content": msg.content }),
            MessageType::User => {
                let mut text = String::new();
                if let Some(id) = self.user_id(msg) {
                    text.push_str(&format!("{id}: "));
                }
                text.push_str(&msg.content);
                json!({ "role": "user", "content": text_content(text) })
            }
            MessageType::Model => {
                json!({ "role": "assistant", "content": text_content(msg.content.clone()) })
            }
        }
    }
}

/// `to_encoded_content_array` of text, then `no_array_if_only_text`: the
/// text itself, or an empty list for no text.
fn text_content(text: String) -> Value {
    if text.is_empty() {
        json!([])
    } else {
        json!(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, name: &str, max_prompt: i32) -> LlmModel {
        LlmModel {
            provider: provider.into(),
            name: name.into(),
            max_prompt_tokens: Some(max_prompt),
            ..LlmModel::new()
        }
    }

    fn dialect<'a>(
        kind: DialectKind,
        prompt: &'a Prompt,
        model: &'a LlmModel,
        opts: &'a Map<String, Value>,
    ) -> Dialect<'a> {
        Dialect {
            kind,
            prompt,
            model,
            opts,
            tokenizer: Tokenizer::OpenAi,
            strict: false,
            disable_native_tools: false,
        }
    }

    #[test]
    fn chat_gpt_writes_role_messages() {
        let prompt = Prompt::from_text("How much is 1 + 1?");
        let m = model("open_ai", "gpt-4.1", 16000);
        let opts = Map::new();
        let t = dialect(DialectKind::ChatGpt, &prompt, &m, &opts).translate();
        assert_eq!(
            t,
            Translated::Messages(vec![
                json!({"role": "system", "content": "You are a helpful bot"}),
                json!({"role": "user", "content": "How much is 1 + 1?"}),
            ])
        );
        let m = model("open_ai", "gpt-5-mini", 16000);
        let Translated::Messages(t) = dialect(DialectKind::ChatGpt, &prompt, &m, &opts).translate()
        else {
            panic!()
        };
        assert_eq!(t[0]["role"], "developer");
    }

    #[test]
    fn claude_moves_the_system_prompt_out() {
        let prompt = Prompt::from_text("How much is 1 + 1?");
        let m = model("anthropic", "claude-sonnet-4-5", 200000);
        let opts = Map::new();
        let t = dialect(DialectKind::Claude, &prompt, &m, &opts).translate();
        let Translated::Claude(c) = t else { panic!() };
        assert_eq!(c.system_prompt.as_deref(), Some("You are a helpful bot"));
        assert_eq!(
            c.messages,
            vec![json!({"role": "user", "content": "How much is 1 + 1?"})]
        );
    }

    #[test]
    fn a_window_too_small_drops_the_messages() {
        let prompt = Prompt::from_text("How much is 1 + 1?");
        // 2000 less the default 2500 + 50 output buffer is negative.
        let m = model("open_ai", "gpt-4.1", 2000);
        let opts = Map::new();
        let Translated::Messages(t) = dialect(DialectKind::ChatGpt, &prompt, &m, &opts).translate()
        else {
            panic!()
        };
        assert_eq!(t, vec![json!({"role": "system", "content": ""})]);
    }
}
