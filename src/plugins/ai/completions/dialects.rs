//! lib/completions/dialects: how a prompt is written for a provider.
//! `Dialect.dialect_for` picks the first that can translate for the
//! model, Fake first in development and test; OpenAiCompatible takes
//! whatever is left.
//!
//! Translated so far, for prompts of text messages trimmed to the model's
//! context window as `Dialect#trim_messages` does: ChatGpt (OpenAI's Chat
//! Completions, Azure, OpenRouter) and the dialects built on it
//! (OpenAiCompatible, Mistral, Vllm), OpenAiResponses (OpenAI's Responses
//! API), Claude (Anthropic's Messages API, and Bedrock's Claude models),
//! Nova (Bedrock's Nova models) and Converse (Bedrock's Converse API),
//! Gemini and GeminiInteractions, Ollama and Command (Cohere).
//! Tools (their XML or native definitions and messages) and uploads come
//! with the features that send them.

use std::sync::LazyLock;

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
    /// Gemini's `{messages:, system_instruction:}`.
    Gemini {
        messages: Vec<Value>,
        system_instruction: Option<String>,
    },
    /// Command's `{preamble:, chat_history:, message:}`, as its keys
    /// go into the payload.
    Command(Map<String, Value>),
    /// Nova's NovaPrompt and Converse's ConversePrompt: the system prompt
    /// as text blocks (none when blank) and the messages, their content
    /// blocks. Their tool configs come with tools.
    Bedrock {
        system: Option<Vec<Value>>,
        messages: Vec<Value>,
    },
    /// GeminiInteractions' `{input:, system_instruction:}`.
    Interactions {
        input: Vec<Value>,
        system_instruction: Option<String>,
    },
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
    /// Ollama's `enable_native_tool` param, truthy.
    pub enable_native_tool: bool,
    /// OpenAiCompatible's `disable_system_prompt` param, truthy.
    pub disable_system_prompt: bool,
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
            DialectKind::ChatGpt
            | DialectKind::Claude
            | DialectKind::OpenAiCompatible
            | DialectKind::Mistral
            | DialectKind::Vllm
            | DialectKind::Gemini
            | DialectKind::OpenAiResponses
            | DialectKind::GeminiInteractions
            | DialectKind::Nova => !self.disable_native_tools,
            DialectKind::Converse => true,
            DialectKind::Ollama => self.enable_native_tool,
            DialectKind::Command => true,
            _ => false,
        }
    }

    /// `max_prompt_tokens`
    pub fn max_prompt_tokens(&self) -> i64 {
        let model_max = i64::from(self.model.max_prompt_tokens.unwrap_or(0));
        match self.kind {
            // A buffer for the output and for counting that is never
            // exact (tools add their own size, when there are tools).
            DialectKind::ChatGpt | DialectKind::Mistral => {
                let buffer = opt_i(self.opts, "reserved_output_tokens")
                    .or_else(|| opt_i(self.opts, "max_tokens"))
                    .unwrap_or(2500)
                    + 50;
                model_max - buffer
            }
            // The model's window, 32k when it has none.
            DialectKind::OpenAiCompatible | DialectKind::Vllm => {
                self.model.max_prompt_tokens.map_or(32_000, i64::from)
            }
            // The output it reserves; these models' input has a ceiling of
            // its own that short answers do not raise.
            DialectKind::OpenAiResponses => {
                static CAPPED: LazyLock<regex::Regex> = LazyLock::new(|| {
                    regex::Regex::new(r"Agpt-6(?:.2-sol|.3-astra|-luna)(?:-d{4}-d{2}-d{2})?z")
                        .expect("capped models")
                });
                let output = opt_i(self.opts, "reserved_output_tokens")
                    .or_else(|| opt_i(self.opts, "max_tokens"))
                    .unwrap_or(2500);
                let mut limit = model_max - output;
                if CAPPED.is_match(&self.model.name) {
                    limit = limit.min(922_000);
                }
                limit - 50
            }
            DialectKind::Ollama | DialectKind::Command => model_max,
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
            DialectKind::ChatGpt
            | DialectKind::OpenAiResponses
            | DialectKind::Mistral
            | DialectKind::OpenAiCompatible
            | DialectKind::Vllm => 4,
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
            DialectKind::Gemini => self.gemini(&messages),
            DialectKind::Ollama => {
                Translated::Messages(messages.iter().map(|m| self.ollama_message(m)).collect())
            }
            DialectKind::Command => self.command(&messages),
            DialectKind::OpenAiResponses => Translated::Messages(
                messages
                    .iter()
                    .map(|m| self.open_ai_responses_message(m))
                    .collect(),
            ),
            DialectKind::Nova | DialectKind::Converse => self.bedrock(&messages),
            DialectKind::GeminiInteractions => self.gemini_interactions(&messages),
            DialectKind::OpenAiCompatible | DialectKind::Vllm => {
                let mut translated: Vec<Value> =
                    messages.iter().map(|m| self.chat_gpt_message(m)).collect();
                // `disable_system_prompt`: the system prompt joined to the
                // first user message.
                if self.disable_system_prompt && translated.len() >= 2 {
                    let mut user = translated.remove(1);
                    let system = translated.remove(0);
                    user["content"] = json!(format!(
                        "{}\n{}",
                        system["content"].as_str().unwrap_or_default(),
                        user["content"].as_str().unwrap_or_default()
                    ));
                    translated.insert(0, user);
                }
                Translated::Messages(translated)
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
        // OpenAiCompatible always does; Mistral moves the name into the text.
        if matches!(
            self.kind,
            DialectKind::OpenAiCompatible | DialectKind::Vllm | DialectKind::Mistral
        ) {
            return true;
        }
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

    /// The speaker's id prefix and the text (`user_id_prefix` then the
    /// content), as one string.
    fn prefixed(&self, msg: &Message) -> String {
        let mut text = String::new();
        if let Some(id) = self.user_id(msg) {
            text.push_str(&format!("{id}: "));
        }
        text.push_str(&msg.content);
        text
    }

    /// Gemini's `beta_api?`: every model but Gemini 1.0.
    fn gemini_beta_api(&self) -> bool {
        !self.model.name.starts_with("gemini-1.0")
    }

    /// Gemini's `translate`: the system message out as the instruction,
    /// a model turn ("Ok.") between two user turns.
    fn gemini(&self, messages: &[Message]) -> Translated {
        let beta = self.gemini_beta_api();
        let mut out: Vec<Value> = Vec::new();
        let mut system_instruction = None;
        let mut previous_role: Option<String> = None;
        for msg in messages {
            let message = match msg.kind {
                MessageType::System if beta => {
                    system_instruction = Some(msg.content.clone());
                    continue;
                }
                MessageType::System => json!({ "role": "user", "parts": { "text": msg.content } }),
                MessageType::User | MessageType::Model => {
                    let role = if msg.kind == MessageType::User {
                        "user"
                    } else {
                        "model"
                    };
                    let text = self.prefixed(msg);
                    let parts: Vec<Value> = if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![json!({ "text": text })]
                    };
                    if beta {
                        json!({ "role": role, "parts": parts })
                    } else {
                        json!({ "role": role, "parts": parts.into_iter().next() })
                    }
                }
            };
            let role = message["role"].as_str().unwrap_or_default().to_string();
            if matches!(previous_role.as_deref(), Some("user" | "function")) && role == "user" {
                out.push(json!({ "role": "model", "parts": { "text": "Ok." } }));
            }
            out.push(message);
            previous_role = Some(role);
        }
        Translated::Gemini {
            messages: out,
            system_instruction,
        }
    }

    /// OpenAiResponses' input items: the system prompt as a developer
    /// message, the turns' text as input_text or output_text parts (never
    /// a bare string, as `no_array_if_only_text` looks for a "text" part
    /// these never are), the speaker's id in the text. Reasoning to replay
    /// and uploads come with the features that send them.
    fn open_ai_responses_message(&self, msg: &Message) -> Value {
        match msg.kind {
            MessageType::System => json!({ "role": "developer", "content": msg.content }),
            MessageType::User => {
                let text = self.prefixed(msg);
                json!({ "role": "user", "content": text_parts(text, "input_text") })
            }
            MessageType::Model => json!({
                "role": "assistant",
                "content": text_parts(msg.content.clone(), "output_text"),
            }),
        }
    }

    /// Nova's and Converse's `translate`: the system message out as text
    /// blocks, each turn's content as blocks. Converse puts an "OK" turn
    /// between two of one role, as its API wants them alternating.
    fn bedrock(&self, messages: &[Message]) -> Translated {
        let converse = self.kind == DialectKind::Converse;
        let mut system = None;
        let mut out: Vec<Value> = Vec::new();
        for (i, msg) in messages.iter().enumerate() {
            let (role, content) = match msg.kind {
                MessageType::System if i == 0 => {
                    system = Some(msg.content.clone());
                    continue;
                }
                // A system message further down keeps its role (Nova's
                // `build_content` of its text, Converse's the same).
                MessageType::System => ("system", vec![json!({ "text": msg.content })]),
                MessageType::User => {
                    let text = self.prefixed(msg);
                    // Converse's `to_encoded_content_array` drops empty
                    // text; Nova's `build_content` keeps any string.
                    let blocks = if converse && text.is_empty() {
                        Vec::new()
                    } else {
                        vec![json!({ "text": text })]
                    };
                    ("user", blocks)
                }
                MessageType::Model => ("assistant", vec![json!({ "text": msg.content })]),
            };
            if converse && let Some(previous) = out.last() {
                if previous["role"] == "user" && role == "user" {
                    out.push(json!({ "role": "assistant", "content": [{ "text": "OK" }] }));
                } else if previous["role"] == "assistant" && role == "assistant" {
                    out.push(json!({ "role": "user", "content": [{ "text": "OK" }] }));
                }
            }
            out.push(json!({ "role": role, "content": content }));
        }
        Translated::Bedrock {
            system: system
                .filter(|s| !crate::ruby::is_blank(s))
                .map(|s| vec![json!({ "text": s })]),
            messages: out,
        }
    }

    /// GeminiInteractions' `translate`: the system message out as the
    /// instruction, each turn a step of text content, any message's id
    /// before its text.
    fn gemini_interactions(&self, messages: &[Message]) -> Translated {
        let mut system_instruction = None;
        let mut input = Vec::new();
        for msg in messages {
            let kind = match msg.kind {
                MessageType::System => {
                    system_instruction = Some(msg.content.clone());
                    continue;
                }
                MessageType::User => "user_input",
                MessageType::Model => "model_output",
            };
            let mut text = String::new();
            if let Some(id) = &msg.id {
                text.push_str(&format!("{id}: "));
            }
            text.push_str(&msg.content);
            let content: Vec<Value> = if text.is_empty() {
                Vec::new()
            } else {
                vec![json!({ "type": "text", "text": text })]
            };
            input.push(json!({ "type": kind, "content": content }));
        }
        Translated::Interactions {
            input,
            system_instruction,
        }
    }

    /// Ollama's messages: plain text content.
    fn ollama_message(&self, msg: &Message) -> Value {
        match msg.kind {
            MessageType::System => json!({ "role": "system", "content": msg.content }),
            MessageType::User => json!({ "role": "user", "content": self.prefixed(msg) }),
            MessageType::Model => json!({ "role": "assistant", "content": msg.content }),
        }
    }

    /// Command's `translate`: the system message as the preamble, the
    /// last user message as `message` and the rest as `chat_history`.
    fn command(&self, messages: &[Message]) -> Translated {
        let mut translated: Vec<Value> = messages
            .iter()
            .map(|msg| match msg.kind {
                MessageType::System => json!({ "role": "SYSTEM", "message": msg.content }),
                MessageType::User => json!({ "role": "USER", "message": self.prefixed(msg) }),
                MessageType::Model => json!({ "role": "CHATBOT", "message": msg.content }),
            })
            .collect();
        let mut prompt = Map::new();
        let mut preamble = String::new();
        if translated.first().is_some_and(|m| m["role"] == "SYSTEM") {
            let system = translated.remove(0);
            preamble = system["message"].as_str().unwrap_or_default().to_string();
        }
        prompt.insert("preamble".into(), json!(preamble));
        if !translated.is_empty() {
            // `messages.delete(msg)`: every message equal to the last user
            // one leaves the history.
            if let Some(last) = translated
                .iter()
                .rev()
                .find(|m| m["role"] == "USER")
                .cloned()
            {
                translated.retain(|m| *m != last);
                prompt.insert("chat_history".into(), json!(translated));
                prompt.insert("message".into(), last["message"].clone());
            } else {
                prompt.insert("chat_history".into(), json!(translated));
            }
        }
        Translated::Command(prompt)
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

/// `to_encoded_content_array` of text as one part of that type, none for
/// no text.
fn text_parts(text: String, kind: &str) -> Value {
    if text.is_empty() {
        json!([])
    } else {
        json!([{ "type": kind, "text": text }])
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
            enable_native_tool: false,
            disable_system_prompt: false,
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
