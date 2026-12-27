//! lib/completions/dialects: how a prompt is written for a provider.
//! `Dialect.dialect_for` picks the first that can translate for the
//! model, Fake first in development and test; OpenAiCompatible takes
//! whatever is left.
//!
//! Each writes the prompt trimmed to the model's context window, as
//! `Dialect#trim_messages` does: ChatGpt (OpenAI's Chat Completions, Azure,
//! OpenRouter) and the dialects built on it (OpenAiCompatible, Mistral,
//! Vllm), OpenAiResponses (OpenAI's Responses API), Claude (Anthropic's
//! Messages API, and Bedrock's Claude models), Nova (Bedrock's Nova models)
//! and Converse (Bedrock's Converse API), Gemini and GeminiInteractions,
//! Ollama and Command (Cohere). A model without native tools has them
//! described in its system prompt, its calls and their results as XML
//! (`xml_tools`).

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{Map, Value, json};

use super::super::llm_model::LlmModel;
use super::super::tokenizer::Tokenizer;
use super::prompt::{
    Content, EncodedUpload, Message, MessageType, Part, Prompt, ToolChoice, UploadKind, rails_json,
};
use super::tool_definition::{ParameterType, ToolDefinition};
use super::xml_tools;
use crate::AppError;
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
    /// Native tool definitions, the provider's own tools after them.
    pub tools: Vec<Value>,
    pub tool_choice: Option<ToolChoice>,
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
    /// as text blocks (none when blank), the messages, their content
    /// blocks, and the tools' config.
    Bedrock {
        system: Option<Vec<Value>>,
        messages: Vec<Value>,
        tool_config: Option<Value>,
    },
    /// GeminiInteractions' `{input:, system_instruction:}`.
    Interactions {
        input: Vec<Value>,
        system_instruction: Option<String>,
    },
}

/// The prompt's uploads as UploadEncoder read them, by id: what a dialect
/// needs of the database and the store. An upload not here is skipped, as
/// one that could not be encoded is.
#[derive(Debug, Clone, Default)]
pub struct Uploads {
    pub encoded: HashMap<i64, EncodedUpload>,
    /// Their sha1s, for the markdown that names them.
    pub sha1s: HashMap<i64, String>,
}

/// A prompt without uploads, or whose uploads were not read.
pub static NO_UPLOADS: LazyLock<Uploads> = LazyLock::new(Uploads::default);

/// `Dialect.no_more_tool_calls_text`: never with a space at its end, which
/// Anthropic refuses in a prefill.
pub const NO_MORE_TOOL_CALLS_TEXT: &str = "Tool budget EXHAUSTED for this response, no more tools will be called in this response.\nHere is the best, complete, answer I can come up with given the information I have to address the original user query.";
/// `Dialect.no_more_tool_calls_text_user`
pub const NO_MORE_TOOL_CALLS_TEXT_USER: &str = "IT IS CRITICAL you do not use any tools or function calls in your response. JUST REPLY with the best answer you can provide based on your existing knowledge.";

/// A dialect bound to its prompt and model (`dialect_klass.new(prompt,
/// llm_model, opts:)`).
pub struct Dialect<'a> {
    pub kind: DialectKind,
    pub prompt: &'a Prompt,
    pub model: &'a LlmModel,
    pub uploads: &'a Uploads,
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

/// `blank?` of a JSON value.
fn blank(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => crate::ruby::is_blank(s),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// `compact`: the nil keys gone.
fn compact(mut v: Value) -> Value {
    if let Value::Object(o) = &mut v {
        o.retain(|_, v| !v.is_null());
    }
    v
}

/// A message's content as it is written into JSON untranslated.
pub fn content_json(content: &Content) -> Value {
    match content {
        Content::Text(s) => json!(s),
        Content::Parts(parts) => parts
            .iter()
            .map(|p| match p {
                Part::Text(s) => json!(s),
                Part::Upload(id) => json!({ "upload_id": id }),
                Part::Encoded(e) => json!({ "encoded_upload": encoded_json(e) }),
            })
            .collect(),
    }
}

fn encoded_json(e: &EncodedUpload) -> Value {
    let kind = match e.kind {
        UploadKind::Image => "image",
        UploadKind::Document => "document",
    };
    match &e.text {
        Some(text) => json!({
            "kind": kind, "filename": e.filename, "mime_type": e.mime_type, "text": text,
        }),
        None => json!({
            "base64": e.base64, "mime_type": e.mime_type, "kind": kind, "filename": e.filename,
        }),
    }
}

/// `content.to_s`: an array's inspection.
fn content_to_s(content: &Content) -> String {
    match content {
        Content::Text(s) => s.clone(),
        Content::Parts(_) => crate::plugins::ai::ruby_inspect_symbol(&content_json(content)),
    }
}

/// `content_blank?`
fn content_blank(content: &Content) -> bool {
    match content {
        Content::Text(s) => crate::ruby::is_blank(s),
        Content::Parts(parts) => parts.iter().all(|p| match p {
            Part::Text(s) => crate::ruby::is_blank(s),
            Part::Upload(_) => false,
            Part::Encoded(e) => e.text.as_deref().is_none_or(crate::ruby::is_blank),
        }),
    }
}

/// `message[:thinking_provider_info]`'s entry for a provider, when not
/// blank.
fn provider_info<'m>(msg: &'m Message, provider: &str) -> Option<&'m Value> {
    msg.thinking_provider_info
        .as_ref()?
        .get(provider)
        .filter(|v| !blank(v))
}

/// The arguments of a tool call's content.
fn call_details(msg: &Message) -> Result<Value, AppError> {
    Ok(serde_json::from_str(&msg.content.text())?)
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

    /// `tools`: the tools as the payload lists them; none when there are
    /// none, or when they are described in the system prompt.
    pub fn tools(&self) -> Option<Value> {
        let tools = &self.prompt.tools;
        let native = |id: &str| self.prompt.native_tools.iter().any(|t| t == id);
        let mut out: Vec<Value> = Vec::new();
        if self.native_tool_support()
            || matches!(
                self.kind,
                DialectKind::Gemini | DialectKind::GeminiInteractions
            )
        {
            match self.kind {
                DialectKind::OpenAiResponses => out.extend(tools.iter().map(responses_tool)),
                DialectKind::Claude => out.extend(tools.iter().map(|t| {
                    json!({
                        "name": t.name, "description": t.description,
                        "input_schema": t.parameters_json_schema(),
                    })
                })),
                DialectKind::Gemini if !tools.is_empty() => {
                    let declarations: Vec<Value> = tools
                        .iter()
                        .map(|t| {
                            json!({
                                "name": t.name, "description": t.description,
                                "parameters": t.parameters_json_schema(),
                            })
                        })
                        .collect();
                    out.push(json!({ "function_declarations": declarations }));
                }
                DialectKind::GeminiInteractions => out.extend(tools.iter().map(|t| {
                    json!({
                        "type": "function", "name": t.name, "description": t.description,
                        "parameters": t.parameters_json_schema(),
                    })
                })),
                DialectKind::Command => out.extend(tools.iter().map(cohere_tool)),
                DialectKind::ChatGpt
                | DialectKind::Mistral
                | DialectKind::OpenAiCompatible
                | DialectKind::Vllm
                | DialectKind::Ollama => out.extend(tools.iter().map(|t| {
                    json!({ "type": "function", "function": {
                        "name": t.name, "description": t.description,
                        "parameters": t.parameters_json_schema(),
                    }})
                })),
                _ => {}
            }
        }
        // Claude's are put with its own by `translate`, OpenAI's by the
        // endpoint.
        match self.kind {
            DialectKind::Gemini => {
                if native("web_search") {
                    out.push(json!({ "google_search": {} }));
                }
                if native("web_fetch") {
                    out.push(json!({ "url_context": {} }));
                }
            }
            DialectKind::GeminiInteractions => {
                for (id, kind) in [
                    ("web_search", "google_search"),
                    ("web_fetch", "url_context"),
                    ("google_maps", "google_maps"),
                    ("code_execution", "code_execution"),
                ] {
                    if native(id) {
                        out.push(json!({ "type": kind }));
                    }
                }
            }
            _ => {}
        }
        (!out.is_empty()).then_some(Value::Array(out))
    }

    /// `native_tools`: the provider's own tools, for the dialects that
    /// keep them apart.
    pub fn native_tools(&self) -> Vec<Value> {
        let native = |id: &str| self.prompt.native_tools.iter().any(|t| t == id);
        let mut out = Vec::new();
        match self.kind {
            DialectKind::OpenAiResponses if native("web_search") => {
                out.push(json!({ "type": "web_search" }));
            }
            DialectKind::Claude => {
                if native("web_search") {
                    out.push(json!({ "type": "web_search_20250305", "name": "web_search" }));
                }
                if native("web_fetch") {
                    out.push(json!({
                        "type": "web_fetch_20260209", "name": "web_fetch",
                        "allowed_callers": ["direct"],
                    }));
                }
            }
            _ => {}
        }
        out
    }

    /// Converse's and Nova's `translated_tools`.
    fn bedrock_tools(&self) -> Option<Value> {
        let tools = &self.prompt.tools;
        if !self.native_tool_support() || tools.is_empty() {
            return None;
        }
        let specs: Vec<Value> = tools
            .iter()
            .map(|t| {
                let schema = json!({ "json": t.parameters_json_schema() });
                if self.kind == DialectKind::Converse {
                    json!({ "tool_spec": {
                        "name": t.name, "description": t.description, "input_schema": schema,
                    }})
                } else {
                    json!({ "toolSpec": {
                        "name": t.name, "description": t.description, "inputSchema": schema,
                    }})
                }
            })
            .collect();
        Some(json!({ "tools": specs }))
    }

    /// `tools` as Rails has them before the payload leaves empty ones out:
    /// the XML ones are text.
    pub fn listed_tools(&self) -> Value {
        match self.kind {
            DialectKind::Gemini | DialectKind::GeminiInteractions => {
                self.tools().unwrap_or(Value::Null)
            }
            _ if !self.native_tool_support() => {
                json!(xml_tools::translated_tools(&self.prompt.tools))
            }
            DialectKind::Converse | DialectKind::Nova => {
                self.bedrock_tools().unwrap_or(Value::Null)
            }
            _ => self.tools().unwrap_or_else(|| json!([])),
        }
    }

    /// The tools' tokens, which OpenAI's windows make room for.
    fn tools_size(&self) -> i64 {
        let tools = if self.native_tool_support() {
            self.tools()
        } else {
            Some(json!(xml_tools::translated_tools(&self.prompt.tools)))
        };
        tools
            .filter(|t| !blank(t))
            .map_or(0, |t| self.tokenizer.size(&rails_json(&t)) as i64)
    }

    /// `max_prompt_tokens`
    pub fn max_prompt_tokens(&self) -> i64 {
        let model_max = i64::from(self.model.max_prompt_tokens.unwrap_or(0));
        match self.kind {
            // A buffer for the output and for counting that is never
            // exact.
            DialectKind::ChatGpt | DialectKind::Mistral => {
                let buffer = opt_i(self.opts, "reserved_output_tokens")
                    .or_else(|| opt_i(self.opts, "max_tokens"))
                    .unwrap_or(2500)
                    + 50;
                model_max - buffer - self.tools_size()
            }
            // The model's window, 32k when it has none.
            DialectKind::OpenAiCompatible | DialectKind::Vllm => {
                self.model.max_prompt_tokens.map_or(32_000, i64::from)
            }
            // The output it reserves; these models' input has a ceiling of
            // its own that short answers do not raise.
            DialectKind::OpenAiResponses => {
                static CAPPED: LazyLock<regex::Regex> = LazyLock::new(|| {
                    regex::Regex::new(
                        r"\Agpt-6(?:\.2-sol|\.3-astra|-luna)(?:-\d{4}-\d{2}-\d{2})?\z",
                    )
                    .expect("capped models")
                });
                let output = opt_i(self.opts, "reserved_output_tokens")
                    .or_else(|| opt_i(self.opts, "max_tokens"))
                    .unwrap_or(2500);
                let mut limit = model_max - output;
                if CAPPED.is_match(&self.model.name) {
                    limit = limit.min(922_000);
                }
                limit - self.tools_size() - 50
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

    /// `calculate_content_token` of one part.
    fn part_tokens(&self, part: &Part) -> i64 {
        let size = |s: &str| self.tokenizer.size(s) as i64;
        match part {
            Part::Text(s) => size(s),
            Part::Upload(id) => size(&crate::plugins::ai::ruby_inspect_symbol(
                &json!({ "upload_id": id }),
            )),
            Part::Encoded(e) => size(e.text.as_deref().unwrap_or_default()),
        }
    }

    /// `calculate_message_token`: the content's, part by part; some
    /// dialects count it as Ruby prints it, with the message's name.
    fn message_tokens(&self, msg: &Message) -> i64 {
        match self.kind {
            DialectKind::ChatGpt
            | DialectKind::OpenAiResponses
            | DialectKind::Mistral
            | DialectKind::OpenAiCompatible
            | DialectKind::Vllm
            | DialectKind::Command
            | DialectKind::Gemini
            | DialectKind::GeminiInteractions => {
                let mut text = content_to_s(&msg.content);
                text.push_str(msg.name.as_deref().unwrap_or_default());
                self.tokenizer.size(&text) as i64
            }
            _ => match &msg.content {
                Content::Text(s) => self.tokenizer.size(s) as i64,
                Content::Parts(parts) => parts.iter().map(|p| self.part_tokens(p)).sum(),
            },
        }
    }

    fn truncate(&self, text: &str, budget: f64) -> String {
        self.tokenizer.truncate(text, budget, self.strict)
    }

    /// `truncate_content_to_token_budget`
    fn truncate_content(&self, content: &Content, budget: i64) -> Content {
        if budget <= 0 {
            return Content::Text(String::new());
        }
        let parts = match content {
            Content::Text(s) => return Content::Text(self.truncate(s, budget as f64)),
            Content::Parts(parts) => parts,
        };
        let mut remaining = budget;
        let mut out = Vec::new();
        for part in parts {
            let tokens = self.part_tokens(part);
            if tokens <= remaining {
                out.push(part.clone());
                remaining -= tokens;
                continue;
            }
            // The first that does not fit is cut, and the last.
            if remaining > 0 {
                match part {
                    Part::Text(s) => {
                        let cut = self.truncate(s, remaining as f64);
                        if !crate::ruby::is_blank(&cut) {
                            out.push(Part::Text(cut));
                        }
                    }
                    Part::Encoded(e) => {
                        let text = e.text.as_deref().unwrap_or_default();
                        let cut = self.truncate(text, remaining as f64);
                        if !crate::ruby::is_blank(&cut) {
                            out.push(Part::Encoded(EncodedUpload {
                                text: Some(cut),
                                ..e.clone()
                            }));
                        }
                    }
                    Part::Upload(_) => {}
                }
            }
            break;
        }
        Content::Parts(out)
    }

    /// `trim_messages`: the system message (cut to 60% of the window when
    /// longer), then the newest messages that fit, the oldest of those cut
    /// to what is left. A tool call is never cut, and a result never kept
    /// without its call.
    fn trim_messages(&self, messages: Vec<Message>) -> Vec<Message> {
        if self.prompt.skip_trim {
            return messages;
        }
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
            if (self.message_tokens(&system) as f64) > max_system_tokens {
                system.content =
                    Content::Text(self.truncate(&system.content.text(), max_system_tokens));
            }
            current += self.message_tokens(&system);
            trimmed.push(system);
            rest = &messages[1..];
        }
        let mut reversed: Vec<Message> = Vec::new();
        for msg in rest.iter().rev() {
            if current >= prompt_limit {
                break;
            }
            let mut tokens = self.message_tokens(msg);
            let mut dupped = msg.clone();
            if msg.kind == MessageType::ToolCall {
                if current + tokens + overhead > prompt_limit {
                    break;
                }
                current += tokens + overhead;
                reversed.push(dupped);
                continue;
            }
            let available = prompt_limit - current - overhead;
            if tokens > available {
                dupped.content = self.truncate_content(&dupped.content, available);
                tokens = self.message_tokens(&dupped);
            }
            if content_blank(&dupped.content) {
                continue;
            }
            current += tokens + overhead;
            reversed.push(dupped);
        }
        if reversed.last().is_some_and(|m| m.kind == MessageType::Tool) {
            reversed.pop();
        }
        reversed.reverse();
        trimmed.extend(reversed);
        trimmed
    }

    /// `strip_upload_markdown`: Gemini's messages lose the markdown of the
    /// images sent with them, the model's always and the user's too for a
    /// model that draws (which would write it back).
    fn strip_upload_markdown(&self, messages: Vec<Message>) -> Vec<Message> {
        static IMAGE: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r"!\[([^\]|]+)(?:\|[^\]]*)?\]\(upload://([a-zA-Z0-9]+)[^)]+\)")
                .expect("upload markdown")
        });
        if !matches!(
            self.kind,
            DialectKind::Gemini | DialectKind::GeminiInteractions
        ) {
            return messages;
        }
        let all = self.model.name.contains("image");
        let eligible =
            |m: &Message| m.kind == MessageType::Model || (all && m.kind == MessageType::User);
        let names: Vec<String> = messages
            .iter()
            .filter(|m| eligible(m))
            .flat_map(|m| m.content.parts())
            .filter_map(|p| match p {
                Part::Upload(id) => self.uploads.sha1s.get(&id),
                _ => None,
            })
            .filter_map(|sha1| crate::pretty_text::helpers::base62_sha1(sha1))
            .collect();
        if names.is_empty() {
            return messages;
        }
        let strip = |s: &str| {
            IMAGE
                .replace_all(s, |c: &regex::Captures<'_>| {
                    if names.iter().any(|n| *n == c[2]) {
                        String::new()
                    } else {
                        c[0].to_string()
                    }
                })
                .into_owned()
        };
        messages
            .into_iter()
            .map(|mut m| {
                if eligible(&m) {
                    m.content = match m.content {
                        Content::Text(s) => Content::Text(strip(&s)),
                        Content::Parts(parts) => {
                            let mut parts: Vec<Part> = parts
                                .into_iter()
                                .map(|p| match p {
                                    Part::Text(s) => Part::Text(strip(&s)),
                                    other => other,
                                })
                                .collect();
                            match (parts.len(), parts.pop()) {
                                (1, Some(Part::Text(s))) => Content::Text(s),
                                (_, last) => {
                                    parts.extend(last);
                                    Content::Parts(parts)
                                }
                            }
                        }
                    };
                }
                m
            })
            .collect()
    }

    /// `document_allowed?`: an image, or a document of a type the model
    /// takes.
    fn document_allowed(&self, e: &EncodedUpload) -> bool {
        e.kind != UploadKind::Document
            || self
                .model
                .allowed_attachment_types
                .contains(&super::uploads::attachment_type_for(
                    e.filename
                        .as_deref()
                        .and_then(|f| f.rsplit_once('.'))
                        .map_or("", |(_, ext)| ext),
                    &e.mime_type,
                ))
    }

    /// `expand_text_document_uploads`: a document sent as text is put in
    /// before trimming, so that its text counts.
    fn expand_documents(&self, messages: Vec<Message>) -> Vec<Message> {
        messages
            .into_iter()
            .map(|mut m| {
                if let Content::Parts(parts) = &mut m.content {
                    for part in parts {
                        if let Part::Upload(id) = part
                            && let Some(e) = self.uploads.encoded.get(id)
                            && e.kind == UploadKind::Document
                            && e.text.as_deref().is_some_and(|t| !crate::ruby::is_blank(t))
                            && self.document_allowed(e)
                        {
                            *part = Part::Encoded(e.clone());
                        }
                    }
                }
                m
            })
            .collect()
    }

    /// `to_encoded_content_array`: runs of text as one element each, the
    /// uploads the model takes between them.
    fn encode(
        &self,
        parts: Vec<Part>,
        text: impl Fn(&str) -> Value,
        upload: impl Fn(&EncodedUpload) -> Option<Value>,
        images: bool,
        documents: bool,
    ) -> Vec<Value> {
        let mut current = String::new();
        let mut out = Vec::new();
        for part in parts {
            let encoded = match part {
                Part::Text(s) => {
                    current.push_str(&s);
                    continue;
                }
                Part::Upload(id) => match self.uploads.encoded.get(&id) {
                    Some(e) => e.clone(),
                    None => continue,
                },
                Part::Encoded(e) => e,
            };
            let allowed = match encoded.kind {
                UploadKind::Image => images,
                UploadKind::Document => documents && self.document_allowed(&encoded),
            };
            if !allowed {
                continue;
            }
            if !current.is_empty() {
                out.push(text(&current));
                current.clear();
            }
            out.extend(upload(&encoded));
        }
        if !current.is_empty() {
            out.push(text(&current));
        }
        out
    }

    /// `prompt.encoded_uploads(msg)`: a message's images.
    fn images(&self, msg: &Message) -> Vec<EncodedUpload> {
        let Content::Parts(parts) = &msg.content else {
            return Vec::new();
        };
        let encoded = parts.iter().filter_map(|p| match p {
            Part::Encoded(e) => Some(e),
            _ => None,
        });
        let uploads = parts.iter().filter_map(|p| match p {
            Part::Upload(id) => self.uploads.encoded.get(id),
            _ => None,
        });
        encoded
            .chain(uploads)
            .filter(|e| e.kind == UploadKind::Image)
            .cloned()
            .collect()
    }

    /// The system prompt, the tools described in it when the model has no
    /// native ones.
    fn system_text(&self, msg: &Message) -> String {
        let text = msg.content.text();
        let instructions = self.instructions();
        if instructions.is_empty() {
            text
        } else {
            format!("{text}\n\n{instructions}")
        }
    }

    /// `tools_dialect.instructions`
    fn instructions(&self) -> String {
        if self.native_tool_support() {
            String::new()
        } else {
            xml_tools::instructions(&self.prompt.tools)
        }
    }

    /// `translate`
    pub fn translate(&self) -> Result<Translated, AppError> {
        let messages = self.strip_upload_markdown(self.prompt.messages.clone());
        let messages = self.trim_messages(self.expand_documents(messages));
        let native = self.native_tool_support();
        // Without native tools a call and its result are the model's and
        // the user's text.
        let last = messages.last().cloned();
        let done = |m: &Message| {
            self.prompt.tool_choice == Some(ToolChoice::None) && last.as_ref() == Some(m)
        };
        let messages: Vec<Message> = if native {
            messages
        } else {
            messages
                .iter()
                .map(|m| {
                    let mut m = m.clone();
                    match m.kind {
                        MessageType::ToolCall => {
                            m.content = Content::Text(xml_tools::from_raw_tool_call(
                                m.name.as_deref(),
                                &m.content.text(),
                            )?);
                        }
                        MessageType::Tool => {
                            m.content = Content::Text(xml_tools::from_raw_tool(
                                m.name.as_deref(),
                                m.id.as_deref(),
                                &content_to_s(&m.content),
                                done(&m),
                            ));
                        }
                        _ => {}
                    }
                    Ok(m)
                })
                .collect::<Result<_, AppError>>()?
        };
        match self.kind {
            DialectKind::Claude => self.claude(&messages),
            DialectKind::Gemini => self.gemini(&messages),
            DialectKind::Ollama => Ok(Translated::Messages(
                messages
                    .iter()
                    .map(|m| self.ollama_message(m))
                    .collect::<Result<_, _>>()?,
            )),
            DialectKind::Command => self.command(&messages),
            DialectKind::OpenAiResponses => {
                let mut out = Vec::new();
                for m in &messages {
                    self.open_ai_responses_message(m, &mut out)?;
                }
                Ok(Translated::Messages(out))
            }
            DialectKind::Nova | DialectKind::Converse => self.bedrock(&messages),
            DialectKind::GeminiInteractions => self.gemini_interactions(&messages),
            _ => self.chat_gpt(&messages),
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
    /// the text instead, for every message; OpenAiCompatible always does.
    fn embed_user_ids(&self) -> bool {
        if matches!(self.kind, DialectKind::OpenAiCompatible | DialectKind::Vllm) {
            return true;
        }
        self.prompt.messages.iter().any(|m| {
            m.kind == MessageType::User
                && m.id.as_deref().is_some_and(|id| {
                    id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
        })
    }

    /// `user_id_for`
    fn user_id<'m>(&self, msg: &'m Message) -> Option<&'m str> {
        msg.id
            .as_deref()
            .filter(|id| msg.kind == MessageType::User && !crate::ruby::is_blank(id))
    }

    /// The speaker's id prefix, then the content's parts.
    fn prefixed_parts(&self, msg: &Message) -> Vec<Part> {
        let mut parts = Vec::new();
        if let Some(id) = self.user_id(msg) {
            parts.push(Part::Text(format!("{id}: ")));
        }
        parts.extend(msg.content.parts());
        parts
    }

    /// `prepend_user_id(Prompt.text_only(msg), msg)`
    fn prefixed_text(&self, msg: &Message) -> String {
        let text = msg.content.text();
        match self.user_id(msg) {
            Some(id) => format!("{id}: {text}"),
            None => text,
        }
    }

    /// ChatGpt's `translate`, and what the dialects built on it do to it.
    fn chat_gpt(&self, messages: &[Message]) -> Result<Translated, AppError> {
        let mut translated: Vec<Value> = messages
            .iter()
            .map(|m| self.chat_gpt_message(m))
            .collect::<Result<_, _>>()?;
        // OpenAiCompatible's `disable_system_prompt`: the system prompt
        // joined to the first user message.
        if self.disable_system_prompt
            && matches!(self.kind, DialectKind::OpenAiCompatible | DialectKind::Vllm)
            && translated.len() >= 2
        {
            let mut user = translated.remove(1);
            let system = translated.remove(0);
            let system = system["content"].as_str().unwrap_or_default();
            let text = if user["content"].get(0).is_some() {
                &mut user["content"][0]["text"]
            } else {
                &mut user["content"]
            };
            *text = json!(format!("{system}\n{}", text.as_str().unwrap_or_default()));
            translated.insert(0, user);
        }
        match self.kind {
            DialectKind::Mistral => {
                for m in &mut translated {
                    if m["role"] == "assistant" && m.get("tool_calls").is_some() {
                        m["content"] = json!("");
                    }
                }
            }
            DialectKind::Vllm => translated = merge_vllm_batches(translated),
            _ => {}
        }
        Ok(Translated::Messages(translated))
    }

    fn chat_gpt_message(&self, msg: &Message) -> Result<Value, AppError> {
        let native = self.native_tool_support();
        let vllm_batch = |translated: &mut Value| {
            if self.kind == DialectKind::Vllm
                && let Some(id) = msg
                    .provider_data
                    .as_ref()
                    .and_then(|d| d.get("vllm"))
                    .map(|d| &d["tool_batch_id"])
                    .filter(|id| !id.is_null())
            {
                translated["tool_batch_id"] = id.clone();
            }
        };
        let role = match msg.kind {
            MessageType::System => {
                let role = if self.supports_developer_messages() {
                    "developer"
                } else if self.legacy_reasoning_model() {
                    "user"
                } else {
                    "system"
                };
                return Ok(json!({ "role": role, "content": self.system_text(msg) }));
            }
            MessageType::ToolCall if native => {
                let function = openai_function(msg)?;
                let mut out = json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [{ "type": "function", "function": function, "id": msg.id }],
                });
                if self.kind == DialectKind::Vllm
                    && let Some(thinking) = msg
                        .thinking
                        .as_deref()
                        .filter(|t| !crate::ruby::is_blank(t))
                {
                    out["reasoning_content"] = json!(thinking);
                }
                vllm_batch(&mut out);
                return Ok(out);
            }
            MessageType::Tool if native => {
                let mut out = json!({
                    "role": "tool", "tool_call_id": msg.id,
                    "content": content_json(&msg.content), "name": msg.name,
                });
                vllm_batch(&mut out);
                return Ok(out);
            }
            MessageType::User | MessageType::Tool => "user",
            MessageType::Model | MessageType::ToolCall => "assistant",
        };
        let mut out = Map::new();
        out.insert("role".into(), json!(role));
        let mut parts = Vec::new();
        let mut mistral_name = None;
        if let Some(id) = self.user_id(msg) {
            if self.embed_user_ids() {
                parts.push(Part::Text(format!("{id}: ")));
            } else if self.kind == DialectKind::Mistral {
                mistral_name = Some(id);
            } else {
                out.insert("name".into(), json!(id));
            }
        }
        parts.extend(msg.content.parts());
        let mut content = self.encode(
            parts,
            |t| json!({ "type": "text", "text": t }),
            |e| {
                Some(match (present(&e.text), e.kind) {
                    (Some(t), _) => json!({ "type": "text", "text": t }),
                    (None, UploadKind::Document) => json!({ "type": "file", "file": {
                        "filename": e.filename.as_deref().unwrap_or("document.pdf"),
                        "file_data": data_url(e),
                    }}),
                    (None, UploadKind::Image) => {
                        json!({ "type": "image_url", "image_url": { "url": data_url(e) } })
                    }
                })
            },
            self.model.vision_enabled,
            true,
        );
        // Mistral takes no names: the speaker's goes before the first text.
        if let Some(name) = mistral_name
            && let Some(first) = content.iter_mut().find(|c| c["text"].is_string())
        {
            first["text"] = json!(format!(
                "{name}: {}",
                first["text"].as_str().unwrap_or_default()
            ));
        }
        out.insert("content".into(), only_text(content));
        Ok(Value::Object(out))
    }

    /// Gemini's `beta_api?`: every model but Gemini 1.0.
    fn gemini_beta_api(&self) -> bool {
        !self.model.name.starts_with("gemini-1.0")
    }

    /// Gemini's `translate`: the system message out as the instruction,
    /// the calls and the results of one answer together, a model turn
    /// ("Ok.") before a user turn that follows another or a result.
    fn gemini(&self, messages: &[Message]) -> Result<Translated, AppError> {
        let beta = self.gemini_beta_api();
        let mut translated: Vec<Value> = Vec::new();
        let mut system_instruction = None;
        // The merged message of each batch and role.
        let mut batches: Vec<(Value, &str, usize)> = Vec::new();
        for msg in messages {
            if msg.kind == MessageType::System {
                let text = self.system_text(msg);
                if beta {
                    system_instruction = Some(text);
                } else {
                    translated.push(json!({ "role": "user", "parts": { "text": text } }));
                }
                continue;
            }
            let (role, parts, tool) = self.gemini_parts(msg)?;
            let batch = msg
                .provider_data
                .as_ref()
                .filter(|_| tool)
                .and_then(|d| d.get("batch_id"))
                .filter(|id| !id.is_null());
            if let Some(batch) = batch {
                if let Some((_, _, at)) =
                    batches.iter().find(|(id, r, _)| id == batch && *r == role)
                {
                    if let Some(existing) = translated[*at]["parts"].as_array_mut() {
                        existing.extend(parts);
                    }
                    continue;
                }
                batches.push((batch.clone(), role, translated.len()));
            }
            translated.push(json!({ "role": role, "parts": parts }));
        }
        if !beta {
            for m in &mut translated {
                match m["parts"].as_array().map(Vec::as_slice) {
                    Some([]) => m["parts"] = Value::Null,
                    Some([one]) => m["parts"] = one.clone(),
                    _ => {}
                }
            }
        }
        let mut out: Vec<Value> = Vec::new();
        for message in translated {
            if message["role"] == "user"
                && out
                    .last()
                    .is_some_and(|p| p["role"] == "user" || p["role"] == "function")
            {
                out.push(json!({ "role": "model", "parts": { "text": "Ok." } }));
            }
            out.push(message);
        }
        if self.prompt.tool_choice == Some(ToolChoice::None) && !out.is_empty() {
            out.push(json!({
                "role": "user", "parts": { "text": NO_MORE_TOOL_CALLS_TEXT_USER },
            }));
        }
        Ok(Translated::Gemini {
            messages: out,
            system_instruction,
        })
    }

    /// A Gemini message's role and parts, and whether it is a native call
    /// or result.
    fn gemini_parts(&self, msg: &Message) -> Result<(&'static str, Vec<Value>, bool), AppError> {
        if self.native_tool_support() {
            if msg.kind == MessageType::ToolCall {
                let details = call_details(msg)?;
                let name = msg
                    .name
                    .clone()
                    .map_or(details["name"].clone(), Value::from);
                let mut part =
                    json!({ "functionCall": { "name": name, "args": details["arguments"] } });
                if let Some(signature) = msg
                    .provider_data
                    .as_ref()
                    .and_then(|d| d.get("thought_signature"))
                    .filter(|s| !s.is_null())
                {
                    part["thoughtSignature"] = signature.clone();
                }
                return Ok(("model", vec![part], true));
            }
            if msg.kind == MessageType::Tool {
                let part = json!({ "functionResponse": {
                    "name": msg.name.as_ref().or(msg.id.as_ref()),
                    "response": { "content": content_json(&msg.content) },
                }});
                return Ok(("function", vec![part], true));
            }
        }
        let model = matches!(msg.kind, MessageType::Model | MessageType::ToolCall);
        let mut parts = self.encode(
            self.prefixed_parts(msg),
            |t| json!({ "text": t }),
            |e| {
                Some(match present(&e.text) {
                    Some(t) => json!({ "text": t }),
                    None => json!({
                        "inlineData": { "mimeType": e.mime_type, "data": e.base64 },
                    }),
                })
            },
            self.model.vision_enabled && self.gemini_beta_api(),
            true,
        );
        if model {
            apply_thought_signatures(&mut parts, msg);
        }
        Ok((if model { "model" } else { "user" }, parts, false))
    }

    /// OpenAiResponses' input items: the system prompt as a developer
    /// message, the turns' text as input_text or output_text parts (never
    /// a bare string, as `no_array_if_only_text` looks for a "text" part
    /// these never are), the speaker's id in the text, the calls and their
    /// results as items of their own. The reasoning a turn came with goes
    /// before it (`hoist_reasoning`), and an answer that used the
    /// provider's tools is its own items again.
    fn open_ai_responses_message(
        &self,
        msg: &Message,
        out: &mut Vec<Value>,
    ) -> Result<(), AppError> {
        let native = self.native_tool_support();
        let reasoning = provider_info(msg, "open_ai_responses");
        let reasoning_item = reasoning.map(|r| {
            compact(json!({
                "type": "reasoning", "id": r["reasoning_id"],
                "encrypted_content": r["encrypted_content"],
                "summary": [{
                    "type": "summary_text",
                    "text": msg.thinking.as_deref().unwrap_or_default(),
                }],
            }))
        });
        let role = match msg.kind {
            MessageType::System => {
                out.push(json!({ "role": "developer", "content": self.system_text(msg) }));
                return Ok(());
            }
            MessageType::ToolCall if native => {
                out.extend(reasoning_item);
                let function = openai_function(msg)?;
                let item_id = msg
                    .provider_data
                    .as_ref()
                    .and_then(|d| d.get("open_ai_responses"))
                    .map(|d| d["id"].clone());
                out.push(compact(json!({
                    "type": "function_call", "id": item_id, "call_id": msg.id,
                    "name": function["name"], "arguments": function["arguments"],
                })));
                return Ok(());
            }
            MessageType::Tool if native => {
                out.push(json!({
                    "type": "function_call_output", "call_id": msg.id,
                    "output": content_json(&msg.content),
                }));
                return Ok(());
            }
            MessageType::User | MessageType::Tool => "user",
            MessageType::Model | MessageType::ToolCall => "assistant",
        };
        let user = role == "user";
        if !user
            && let Some(items) = reasoning
                .and_then(|r| r["output_items"].as_array())
                .filter(|i| !i.is_empty())
        {
            out.extend(items.iter().cloned());
            return Ok(());
        }
        let kind = if user { "input_text" } else { "output_text" };
        let content = self.encode(
            self.prefixed_parts(msg),
            |t| json!({ "type": kind, "text": t }),
            |e| {
                Some(match (present(&e.text), e.kind) {
                    (Some(t), _) => json!({ "type": kind, "text": t }),
                    (None, UploadKind::Document) => json!({
                        "type": "input_file",
                        "filename": e.filename.as_deref().unwrap_or("document.pdf"),
                        "file_data": data_url(e),
                    }),
                    (None, UploadKind::Image) => {
                        json!({ "type": "input_image", "image_url": data_url(e) })
                    }
                })
            },
            self.model.vision_enabled && user,
            true,
        );
        out.extend(reasoning_item);
        let mut message = Map::new();
        message.insert("role".into(), json!(role));
        if let Some(id) = reasoning
            .map(|r| &r["next_message_id"])
            .filter(|id| !user && !id.is_null())
        {
            message.insert("id".into(), id.clone());
        }
        message.insert("content".into(), Value::Array(content));
        out.push(Value::Object(message));
        Ok(())
    }

    /// Nova's and Converse's `translate`: the system message out as text
    /// blocks, each turn's content as blocks. Converse puts an "OK" turn
    /// between two of one role, as its API wants them alternating.
    fn bedrock(&self, messages: &[Message]) -> Result<Translated, AppError> {
        let converse = self.kind == DialectKind::Converse;
        let mut system = None;
        let mut out: Vec<Value> = Vec::new();
        for (i, msg) in messages.iter().enumerate() {
            if msg.kind == MessageType::System && i == 0 {
                system = Some(self.system_text(msg));
                continue;
            }
            let (role, content) = if converse {
                self.converse_blocks(msg)?
            } else {
                self.nova_blocks(msg)?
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
        let tool_config = self.bedrock_tools();
        Ok(Translated::Bedrock {
            system: system
                .filter(|s| !crate::ruby::is_blank(s))
                .map(|s| vec![json!({ "text": s })]),
            messages: out,
            tool_config,
        })
    }

    fn nova_blocks(&self, msg: &Message) -> Result<(&'static str, Vec<Value>), AppError> {
        let native = self.native_tool_support();
        Ok(match msg.kind {
            MessageType::System => ("system", vec![json!({ "text": msg.content.text() })]),
            MessageType::ToolCall if native => {
                let block = json!({ "toolUse": {
                    "toolUseId": msg.id, "name": msg.name,
                    "input": call_details(msg)?["arguments"],
                }});
                ("assistant", vec![block])
            }
            MessageType::Tool if native => {
                let result = Prompt::tool_result_json(&content_to_s(&msg.content));
                let block = json!({ "toolResult": {
                    "toolUseId": msg.id, "content": [{ "json": result }],
                }});
                ("user", vec![block])
            }
            MessageType::User => {
                let mut blocks = vec![json!({ "text": self.prefixed_text(msg) })];
                if self.model.vision_enabled {
                    blocks.extend(self.images(msg).iter().map(bedrock_image));
                }
                ("user", blocks)
            }
            MessageType::Tool => ("user", vec![json!({ "text": msg.content.text() })]),
            MessageType::Model | MessageType::ToolCall => {
                ("assistant", vec![json!({ "text": msg.content.text() })])
            }
        })
    }

    fn converse_blocks(&self, msg: &Message) -> Result<(&'static str, Vec<Value>), AppError> {
        let mut reasoning = Vec::new();
        if let Some(info) = provider_info(msg, "bedrock_converse") {
            if let Some(thinking) = &msg.thinking
                && !info["signature"].is_null()
            {
                reasoning.push(json!({ "reasoning_content": { "reasoning_text": {
                    "text": thinking, "signature": info["signature"],
                }}}));
            }
            if !info["redacted_content"].is_null() {
                reasoning.push(json!({ "reasoning_content": {
                    "redacted_content": info["redacted_content"],
                }}));
            }
        }
        Ok(match msg.kind {
            MessageType::System => ("system", vec![json!({ "text": msg.content.text() })]),
            MessageType::ToolCall => {
                reasoning.push(json!({ "tool_use": {
                    "tool_use_id": msg.id, "name": msg.name,
                    "input": call_details(msg)?["arguments"],
                }}));
                ("assistant", reasoning)
            }
            MessageType::Tool => {
                let result = Prompt::tool_result_json(&content_to_s(&msg.content));
                let block = json!({ "tool_result": {
                    "tool_use_id": msg.id, "content": [{ "json": result }],
                }});
                ("user", vec![block])
            }
            MessageType::Model => {
                match &msg.content {
                    Content::Text(s) => reasoning.push(json!({ "text": s })),
                    // Rails hands an array's strings over bare, which the
                    // AWS SDK refuses: they are text here.
                    Content::Parts(parts) => reasoning.extend(self.encode(
                        parts.clone(),
                        |t| json!({ "text": t }),
                        |_| None,
                        false,
                        false,
                    )),
                }
                ("assistant", reasoning)
            }
            MessageType::User => {
                // `prepend_user_id`: before the first text, or first.
                let mut parts = msg.content.parts();
                if let Some(id) = self.user_id(msg) {
                    let first = parts.iter_mut().find_map(|p| match p {
                        Part::Text(s) => Some(s),
                        _ => None,
                    });
                    match first {
                        Some(s) => s.insert_str(0, &format!("{id}: ")),
                        None => parts.insert(0, Part::Text(format!("{id}: "))),
                    }
                }
                // Documents only as their text (`converse_upload_allowed?`).
                let blocks = self.encode(
                    parts,
                    |t| json!({ "text": t }),
                    |e| match (present(&e.text), e.kind) {
                        (Some(t), _) => Some(json!({ "text": t })),
                        (None, UploadKind::Image) => Some(bedrock_image(e)),
                        (None, UploadKind::Document) => None,
                    },
                    self.model.vision_enabled,
                    true,
                );
                ("user", blocks)
            }
        })
    }

    /// GeminiInteractions' `translate`: the system message out as the
    /// instruction, each turn a step, any message's id before its text;
    /// an answer's own steps again when it kept them.
    fn gemini_interactions(&self, messages: &[Message]) -> Result<Translated, AppError> {
        const KEY: &str = "gemini_interactions";
        let native = self.native_tool_support();
        let mut system_instruction = None;
        let mut input = Vec::new();
        for msg in messages {
            let steps = msg
                .provider_data
                .as_ref()
                .and_then(|d| d.get(KEY))
                .filter(|d| !d.is_null())
                .or_else(|| provider_info(msg, KEY))
                .and_then(|d| d["steps"].as_array())
                .filter(|s| !s.is_empty());
            let kind = match msg.kind {
                MessageType::System => {
                    system_instruction = Some(self.system_text(msg));
                    continue;
                }
                MessageType::ToolCall if native => {
                    if let Some(steps) = steps {
                        input.extend(steps.iter().cloned());
                        continue;
                    }
                    let details = call_details(msg)?;
                    let name = msg
                        .name
                        .clone()
                        .map_or(details["name"].clone(), Value::from);
                    let arguments = match &details["arguments"] {
                        Value::Null => json!({}),
                        a => a.clone(),
                    };
                    input.push(json!({
                        "type": "function_call", "id": msg.id, "name": name,
                        "arguments": arguments,
                    }));
                    continue;
                }
                MessageType::Tool if native => {
                    input.push(compact(json!({
                        "type": "function_result", "call_id": msg.id, "name": msg.name,
                        "result": content_json(&msg.content),
                    })));
                    continue;
                }
                MessageType::User | MessageType::Tool => "user_input",
                MessageType::Model | MessageType::ToolCall => {
                    input.extend(steps.into_iter().flatten().cloned());
                    "model_output"
                }
            };
            let mut parts = Vec::new();
            if let Some(id) = &msg.id {
                parts.push(Part::Text(format!("{id}: ")));
            }
            parts.extend(msg.content.parts());
            let content = self.encode(
                parts,
                |t| json!({ "type": "text", "text": t }),
                |e| {
                    let kind = match e.kind {
                        UploadKind::Document => "document",
                        UploadKind::Image => "image",
                    };
                    Some(match present(&e.text) {
                        Some(t) => json!({ "type": "text", "text": t }),
                        None => json!({
                            "type": kind, "mime_type": e.mime_type, "data": e.base64,
                        }),
                    })
                },
                self.model.vision_enabled,
                true,
            );
            input.push(json!({ "type": kind, "content": content }));
        }
        Ok(Translated::Interactions {
            input,
            system_instruction,
        })
    }

    /// Ollama's messages: plain text content, the images apart.
    fn ollama_message(&self, msg: &Message) -> Result<Value, AppError> {
        let native = self.native_tool_support();
        Ok(match msg.kind {
            MessageType::System => json!({ "role": "system", "content": self.system_text(msg) }),
            MessageType::ToolCall if native => {
                let mut function = call_details(msg)?;
                function["name"] = json!(msg.name);
                json!({
                    "role": "assistant", "content": null,
                    "tool_calls": [{ "type": "function", "function": function }],
                })
            }
            MessageType::Tool if native => json!({
                "role": "tool", "content": content_json(&msg.content), "name": msg.name,
            }),
            MessageType::User | MessageType::Tool => {
                let mut out = json!({ "role": "user", "content": self.prefixed_text(msg) });
                let images: Vec<String> = self
                    .images(msg)
                    .into_iter()
                    .filter(|e| e.mime_type.starts_with("image/"))
                    .map(|e| e.base64)
                    .collect();
                if !images.is_empty() {
                    out["images"] = json!(images);
                }
                out
            }
            MessageType::Model | MessageType::ToolCall => {
                json!({ "role": "assistant", "content": msg.content.text() })
            }
        })
    }

    /// Command's `translate`: the system message as the preamble, the
    /// last user message as `message` and the rest as `chat_history`, a
    /// call and its result one TOOL turn, whose results also go along when
    /// it is the last.
    fn command(&self, messages: &[Message]) -> Result<Translated, AppError> {
        let mut prompt = Map::new();
        let mut rest = messages;
        let mut preamble = String::new();
        if let Some(first) = messages.first().filter(|m| m.kind == MessageType::System) {
            preamble = first.content.text();
            rest = &messages[1..];
        }
        prompt.insert("preamble".into(), json!(preamble));
        let mut history: Vec<Value> = Vec::new();
        let mut call: Option<&Message> = None;
        for msg in rest {
            match msg.kind {
                MessageType::ToolCall if call.is_none() => {
                    call = Some(msg);
                    continue;
                }
                MessageType::Tool if call.is_some() => {
                    if let Some(call) = call.take() {
                        history.push(json!({
                            "role": "TOOL", "message": "",
                            "tool_results": [cohere_result(call, msg)?],
                        }));
                    }
                    continue;
                }
                // A call or result out of such a pair goes as it is.
                MessageType::ToolCall | MessageType::Tool => history.push(raw_message(msg)),
                MessageType::System => {
                    history.push(json!({ "role": "SYSTEM", "message": msg.content.text() }));
                }
                MessageType::User => {
                    history.push(json!({ "role": "USER", "message": self.prefixed_text(msg) }));
                }
                MessageType::Model => {
                    history.push(json!({ "role": "CHATBOT", "message": msg.content.text() }));
                }
            }
            call = None;
        }
        let tool_results = history
            .last()
            .filter(|m| m["role"] == "TOOL")
            .map(|m| m["tool_results"].clone());
        let mut message = None;
        if tool_results.is_none()
            && let Some(last) = history.iter().rev().find(|m| m["role"] == "USER").cloned()
        {
            // `messages.delete(msg)`: every message equal to it goes.
            history.retain(|m| *m != last);
            message = Some(last["message"].clone());
        }
        if !rest.is_empty() {
            prompt.insert("chat_history".into(), json!(history));
        }
        if let Some(tools) = self.tools() {
            prompt.insert("tools".into(), tools);
        }
        if let Some(results) = tool_results {
            prompt.insert("tool_results".into(), results);
        }
        if let Some(message) = message {
            prompt.insert("message".into(), message);
        }
        Ok(Translated::Command(prompt))
    }

    /// Claude's `translate`: the system prompt out, an "OK" between two
    /// turns of one role, the tools beside the messages.
    fn claude(&self, messages: &[Message]) -> Result<Translated, AppError> {
        let mut rest = messages;
        let mut system_prompt = None;
        if let Some(first) = messages.first().filter(|m| m.kind == MessageType::System) {
            system_prompt = Some(self.system_text(first));
            rest = &messages[1..];
        }
        let system_prompt = system_prompt
            .or_else(|| Some(self.instructions()))
            .filter(|s| !crate::ruby::is_blank(s));
        let mut out: Vec<Value> = Vec::new();
        for msg in rest {
            let message = self.claude_message(msg)?;
            if let Some(previous) = out.last() {
                if previous["role"] == "user" && message["role"] == "user" {
                    out.push(json!({ "role": "assistant", "content": "OK" }));
                } else if previous["role"] == "assistant" && message["role"] == "assistant" {
                    out.push(json!({ "role": "user", "content": "OK" }));
                }
            }
            out.push(message);
        }
        let mut tools = match self.tools() {
            Some(Value::Array(tools)) => tools,
            _ => Vec::new(),
        };
        tools.extend(self.native_tools());
        Ok(Translated::Claude(ClaudePrompt {
            system_prompt,
            messages: out,
            tools,
            tool_choice: self.prompt.tool_choice.clone(),
        }))
    }

    fn claude_message(&self, msg: &Message) -> Result<Value, AppError> {
        let native = self.native_tool_support();
        // The signed thinking the turn came with, which Claude wants back.
        let info = provider_info(msg, "anthropic");
        let mut thinking = Vec::new();
        if let Some(info) = info {
            if let Some(text) = &msg.thinking
                && !info["signature"].is_null()
            {
                thinking.push(json!({
                    "type": "thinking", "thinking": text, "signature": info["signature"],
                }));
            }
            if !info["redacted_signature"].is_null() {
                thinking.push(json!({
                    "type": "redacted_thinking", "data": info["redacted_signature"],
                }));
            }
        }
        Ok(match msg.kind {
            MessageType::System => json!({ "role": "system", "content": self.system_text(msg) }),
            MessageType::ToolCall if native => {
                thinking.push(json!({
                    "type": "tool_use", "id": msg.id, "name": msg.name,
                    "input": call_details(msg)?["arguments"],
                }));
                json!({ "role": "assistant", "content": thinking })
            }
            MessageType::Tool if native => json!({ "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": msg.id,
                "content": content_json(&msg.content),
            }]}),
            MessageType::ToolCall => {
                json!({ "role": "assistant", "content": msg.content.text() })
            }
            MessageType::Tool => json!({ "role": "user", "content": msg.content.text() }),
            MessageType::User => {
                let content = self.encode(
                    self.prefixed_parts(msg),
                    |t| json!({ "type": "text", "text": t }),
                    |e| {
                        let source = json!({
                            "type": "base64", "data": e.base64, "media_type": e.mime_type,
                        });
                        Some(match (present(&e.text), e.kind) {
                            (Some(t), _) => json!({ "type": "text", "text": t }),
                            (None, UploadKind::Document) => {
                                json!({ "type": "document", "source": source })
                            }
                            (None, UploadKind::Image) => {
                                json!({ "source": source, "type": "image" })
                            }
                        })
                    },
                    self.model.vision_enabled,
                    true,
                );
                json!({ "role": "user", "content": only_text(content) })
            }
            MessageType::Model => {
                if let Some(blocks) = info
                    .and_then(|i| i["content_blocks"].as_array())
                    .filter(|b| !b.is_empty())
                {
                    let mut blocks = blocks.clone();
                    for block in thinking {
                        if !blocks.iter().any(|b| b["type"] == block["type"]) {
                            blocks.insert(0, block);
                        }
                    }
                    return Ok(json!({ "role": "assistant", "content": blocks }));
                }
                thinking.extend(self.encode(
                    msg.content.parts(),
                    |t| json!({ "type": "text", "text": t }),
                    |_| None,
                    false,
                    false,
                ));
                json!({ "role": "assistant", "content": only_text(thinking) })
            }
        })
    }
}

fn present(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !crate::ruby::is_blank(s))
}

fn data_url(e: &EncodedUpload) -> String {
    format!("data:{};base64,{}", e.mime_type, e.base64)
}

/// Nova's and Converse's image block (`detect_format`: jpeg when unknown).
fn bedrock_image(e: &EncodedUpload) -> Value {
    let format = match e.mime_type.as_str() {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "jpeg",
    };
    json!({ "image": { "format": format, "source": { "bytes": e.base64 } } })
}

/// OpenAiTools' `call_details`: the arguments as a JSON string, the name.
fn openai_function(msg: &Message) -> Result<Value, AppError> {
    let mut details = call_details(msg)?;
    details["arguments"] = json!(rails_json(&details["arguments"]));
    details["name"] = json!(msg.name);
    Ok(details)
}

/// OpenAiTools' definition for the Responses API: strict, unless the tool
/// has a schema of its own. Strict mode wants every parameter required, so
/// an optional one may be null.
fn responses_tool(tool: &ToolDefinition) -> Value {
    let mut schema = tool.parameters_json_schema();
    if tool.json_schema.is_some() {
        return json!({
            "type": "function", "name": tool.name, "description": tool.description,
            "parameters": schema,
        });
    }
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    let mut names = Vec::new();
    if let Some(properties) = schema["properties"].as_object_mut() {
        for (name, property) in properties.iter_mut() {
            names.push(json!(name));
            if required.iter().any(|r| r == name) {
                continue;
            }
            property["type"] = json!([property["type"], "null"]);
            if let Some(values) = property.get_mut("enum").and_then(Value::as_array_mut) {
                values.push(Value::Null);
            }
        }
    }
    schema["required"] = json!(names);
    schema["additionalProperties"] = json!(false);
    json!({
        "type": "function", "name": tool.name, "description": tool.description,
        "parameters": schema, "strict": true,
    })
}

/// CohereTools' definition; its own search is named apart from Cohere's.
fn cohere_tool(tool: &ToolDefinition) -> Value {
    let mut definitions = Map::new();
    for p in &tool.parameters {
        let item = p.item_type.map(ParameterType::as_str);
        let kind = match p.kind {
            ParameterType::String => "str".to_string(),
            ParameterType::Number => "float".to_string(),
            ParameterType::Boolean => "bool".to_string(),
            ParameterType::Array => item.map_or("List".into(), |i| format!("List[{i}]")),
            ParameterType::Integer => p.kind.as_str().to_string(),
        };
        definitions.insert(
            p.name.clone(),
            json!({ "description": p.description, "type": kind, "required": p.required }),
        );
    }
    json!({
        "name": cohere_name(Some(&tool.name)), "description": tool.description,
        "parameter_definitions": definitions,
    })
}

fn cohere_name(name: Option<&str>) -> Option<&str> {
    if name == Some("search") {
        Some("search_local")
    } else {
        name
    }
}

/// CohereTools' `tool_results` of one pair.
fn cohere_result(call: &Message, result: &Message) -> Result<Value, AppError> {
    Ok(json!({
        "call": {
            "name": cohere_name(call.name.as_deref()),
            "parameters": call_details(call)?["arguments"],
            "generation_id": call.id,
        },
        "outputs": [Prompt::tool_result_json(&content_to_s(&result.content))],
    }))
}

/// A generic message as a hash.
fn raw_message(msg: &Message) -> Value {
    let mut out = json!({ "type": msg.kind.as_str(), "content": content_json(&msg.content) });
    let info = |m: &Option<Map<String, Value>>| m.clone().map(Value::Object);
    for (key, value) in [
        ("name", msg.name.clone().map(Value::from)),
        ("id", msg.id.clone().map(Value::from)),
        ("thinking", msg.thinking.clone().map(Value::from)),
        ("provider_data", info(&msg.provider_data)),
        ("thinking_provider_info", info(&msg.thinking_provider_info)),
    ] {
        if let Some(value) = value {
            out[key] = value;
        }
    }
    out
}

/// Vllm's `merge_tool_batches`: the calls of one answer, kept as a turn
/// each, are one assistant message again.
fn merge_vllm_batches(messages: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let mut active: Option<(Value, usize)> = None;
    for mut message in messages {
        let batch = message
            .as_object_mut()
            .and_then(|m| m.shift_remove("tool_batch_id"));
        let calls = message["role"] == "assistant" && message.get("tool_calls").is_some();
        match (&batch, &active) {
            (Some(id), Some((current, at))) if calls && id == current => {
                let into = &mut merged[*at];
                if let (Some(into), Some(more)) = (
                    into["tool_calls"].as_array_mut(),
                    message["tool_calls"].as_array(),
                ) {
                    into.extend(more.iter().cloned());
                }
                if let Some(reasoning) = message.get("reasoning_content")
                    && into.get("reasoning_content").is_none_or(blank)
                {
                    into["reasoning_content"] = reasoning.clone();
                }
                continue;
            }
            (Some(id), _) if calls => active = Some((id.clone(), merged.len())),
            _ => {
                if batch.as_ref() != active.as_ref().map(|(id, _)| id) || message["role"] != "tool"
                {
                    active = None;
                }
            }
        }
        merged.push(message);
    }
    merged
}

/// Gemini's `apply_thought_signature_parts!`: the signatures an answer's
/// parts came with, back on the text they signed.
fn apply_thought_signatures(parts: &mut Vec<Value>, msg: &Message) {
    let signed = provider_info(msg, "gemini")
        .and_then(|i| i["thought_signature_parts"].as_array())
        .cloned()
        .unwrap_or_default();
    for signature in signed {
        if blank(&signature["thoughtSignature"]) {
            continue;
        }
        let text = signature["text"].as_str().unwrap_or_default().to_string();
        let mut part = json!({ "text": text, "thoughtSignature": signature["thoughtSignature"] });
        if let Some(thought) = signature.get("thought") {
            part["thought"] = thought.clone();
        }
        let suffix_of = |p: &Value| {
            p["text"]
                .as_str()
                .unwrap_or_default()
                .strip_suffix(text.as_str())
                .map(str::to_string)
        };
        if !crate::ruby::is_blank(&text)
            && let Some((at, prefix)) = parts
                .iter()
                .enumerate()
                .rev()
                .find_map(|(i, p)| suffix_of(p).map(|prefix| (i, prefix)))
        {
            let mut before = parts[at].clone();
            parts[at] = part;
            if !crate::ruby::is_blank(&prefix) {
                before["text"] = json!(prefix);
                parts.insert(at, before);
            }
            continue;
        }
        if blank(&part["thought"]) {
            parts.push(part);
        } else {
            let at = parts
                .iter()
                .position(|p| blank(&p["thought"]))
                .unwrap_or(parts.len());
            parts.insert(at, part);
        }
    }
}

/// `no_array_if_only_text`
fn only_text(content: Vec<Value>) -> Value {
    match content.as_slice() {
        [one] if one["type"] == "text" => one["text"].clone(),
        _ => Value::Array(content),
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
            uploads: &NO_UPLOADS,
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
        let t = dialect(DialectKind::ChatGpt, &prompt, &m, &opts)
            .translate()
            .unwrap();
        assert_eq!(
            t,
            Translated::Messages(vec![
                json!({"role": "system", "content": "You are a helpful bot"}),
                json!({"role": "user", "content": "How much is 1 + 1?"}),
            ])
        );
        let m = model("open_ai", "gpt-5-mini", 16000);
        let Translated::Messages(t) = dialect(DialectKind::ChatGpt, &prompt, &m, &opts)
            .translate()
            .unwrap()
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
        let t = dialect(DialectKind::Claude, &prompt, &m, &opts)
            .translate()
            .unwrap();
        let Translated::Claude(c) = t else { panic!() };
        assert_eq!(c.system_prompt.as_deref(), Some("You are a helpful bot"));
        assert_eq!(
            c.messages,
            vec![json!({"role": "user", "content": "How much is 1 + 1?"})]
        );
    }

    #[test]
    fn some_gpt_6_models_have_an_input_ceiling() {
        let prompt = Prompt::from_text("hi");
        let opts = Map::new();
        for (name, limit) in [
            ("gpt-6.2-sol", 921_950),
            ("gpt-6.3-astra-2026-10-01", 921_950),
            ("gpt-6-luna", 921_950),
            ("gpt-6.2-sol-mini", 1_047_450),
            ("gpt-6", 1_047_450),
        ] {
            let m = model("open_ai", name, 1_050_000);
            let d = dialect(DialectKind::OpenAiResponses, &prompt, &m, &opts);
            assert_eq!(d.max_prompt_tokens(), limit, "{name}");
        }
    }

    #[test]
    fn a_window_too_small_drops_the_messages() {
        let prompt = Prompt::from_text("How much is 1 + 1?");
        // 2000 less the default 2500 + 50 output buffer is negative.
        let m = model("open_ai", "gpt-4.1", 2000);
        let opts = Map::new();
        let Translated::Messages(t) = dialect(DialectKind::ChatGpt, &prompt, &m, &opts)
            .translate()
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(t, vec![json!({"role": "system", "content": ""})]);
    }
}
