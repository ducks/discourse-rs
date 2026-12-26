//! What a completion yields: text, tool calls (`ToolCall`, tool_call.rb)
//! and thinking (`Thinking`, thinking.rb), whole or as they stream.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use serde_json::{Map, Value, json};

use super::structured_output::StructuredOutput;

/// `DiscourseAi::Completions::ToolCall`
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: Option<String>,
    /// Keys symbolized in Rails; JSON object keys here.
    pub parameters: Map<String, Value>,
    pub partial: bool,
    /// What the provider wants back with the call (`open_ai_responses`:
    /// its item id, ...), by provider.
    pub provider_data: Map<String, Value>,
}

impl ToolCall {
    pub fn new(id: Option<String>, name: Option<String>) -> ToolCall {
        ToolCall {
            id,
            name,
            parameters: Map::new(),
            partial: false,
            provider_data: Map::new(),
        }
    }

    /// A call its provider gave no id, `tool_0` on: `name` and the
    /// arguments under `arguments`.
    pub fn numbered(index: usize, call: &Value, arguments: &str) -> ToolCall {
        let mut tool = ToolCall::new(
            Some(format!("tool_{index}")),
            call["name"].as_str().map(str::to_string),
        );
        tool.parameters = call[arguments].as_object().cloned().unwrap_or_default();
        tool
    }

    /// `provider_data: { key => {...} }`, nils left out (`compact`).
    pub fn with_provider_data(mut self, provider: &str, data: Value) -> ToolCall {
        let mut data = data;
        if let Value::Object(fields) = &mut data {
            fields.retain(|_, v| !v.is_null());
        }
        self.provider_data.insert(provider.to_string(), data);
        self
    }

    /// `to_s`: `name - id (\nkey=value...\n)` as Ruby prints the pairs.
    pub fn to_s(&self) -> String {
        let pairs: Vec<String> = self
            .parameters
            .iter()
            .map(|(k, v)| format!("[:{k}, {}]", crate::plugins::ai::ruby_inspect(v)))
            .collect();
        format!(
            "{} - {} (\n{}\n)",
            self.name.as_deref().unwrap_or(""),
            self.id.as_deref().unwrap_or(""),
            pairs.join("\n")
        )
    }
}

/// `DiscourseAi::Completions::Thinking`
#[derive(Debug, Clone, PartialEq)]
pub struct Thinking {
    pub message: Option<String>,
    pub partial: bool,
    /// Per provider (`anthropic`): the signature, redaction, blocks.
    pub provider_info: Map<String, Value>,
    /// The id of the message this reasoning led to, which OpenAI's
    /// Responses API tells only after the reasoning was output.
    pub next_message_id: Option<Arc<OnceLock<String>>>,
}

impl Thinking {
    pub fn new(message: Option<String>, partial: bool, provider_info: Map<String, Value>) -> Self {
        Thinking {
            message,
            partial,
            provider_info,
            next_message_id: None,
        }
    }

    /// `provider_info`, with what came after it was output.
    pub fn full_provider_info(&self) -> Map<String, Value> {
        let mut info = self.provider_info.clone();
        if let Some(id) = self.next_message_id.as_ref().and_then(|id| id.get()) {
            let entry = info.entry("open_ai_responses").or_insert_with(|| json!({}));
            entry["next_message_id"] = json!(id);
        }
        info
    }

    /// `to_s`: `message - provider_info.inspect - partial`.
    pub fn to_s(&self) -> String {
        format!(
            "{} - {} - {}",
            self.message.as_deref().unwrap_or(""),
            crate::plugins::ai::ruby_inspect_symbol_hash(&self.provider_info),
            self.partial
        )
    }
}

/// An answer in the format asked for (`response_format:`), the one object
/// every partial of a call hands over: what a reader takes from it is taken
/// for the next.
#[derive(Clone)]
pub struct Structured(Arc<Mutex<StructuredOutput>>);

impl Structured {
    pub fn new(output: StructuredOutput) -> Structured {
        Structured(Arc::new(Mutex::new(output)))
    }

    pub fn lock(&self) -> MutexGuard<'_, StructuredOutput> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl PartialEq for Structured {
    fn eq(&self, other: &Structured) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for Structured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Structured")
            .field(&self.lock().raw())
            .finish()
    }
}

/// One piece of output.
#[derive(Debug, Clone, PartialEq)]
pub enum Partial {
    Text(String),
    ToolCall(ToolCall),
    Thinking(Thinking),
    Structured(Structured),
    /// A file in the answer, base64. The request loop stores it as an
    /// upload and hands over its markdown: no caller sees this.
    Media {
        mime_type: String,
        data: String,
    },
    /// A thought summary with files in it: its text and Media parts, which
    /// the loop makes one Thinking.
    Thoughts(Vec<Partial>),
}

impl Partial {
    /// `partial.to_s`, what the endpoint's `partials_raw` accumulates.
    pub fn to_s(&self) -> String {
        match self {
            Partial::Text(s) => s.clone(),
            Partial::ToolCall(t) => t.to_s(),
            Partial::Thinking(t) => t.to_s(),
            Partial::Structured(s) => s.lock().raw().to_string(),
            Partial::Media { .. } | Partial::Thoughts(_) => String::new(),
        }
    }

    /// `visible_partial?`: present text and tool calls; thinking never.
    pub fn visible(&self) -> bool {
        match self {
            Partial::Text(s) => !crate::ruby::is_blank(s),
            Partial::ToolCall(_) => true,
            Partial::Structured(s) => s.lock().has_content(),
            Partial::Thinking(_) | Partial::Media { .. } | Partial::Thoughts(_) => false,
        }
    }
}

/// `Llm#generate`'s result: the partials, which Rails returns as the one
/// when there is one (`""` when none) and as an array otherwise.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Output(pub Vec<Partial>);

impl Output {
    /// `response.blank?`: an empty array, or a single blank string.
    pub fn is_blank(&self) -> bool {
        match self.0.as_slice() {
            [] => true,
            [Partial::Text(s)] => crate::ruby::is_blank(s),
            _ => false,
        }
    }

    /// The structured output, when one was asked for.
    pub fn structured(&self) -> Option<&Structured> {
        self.0.iter().find_map(|p| match p {
            Partial::Structured(s) => Some(s),
            _ => None,
        })
    }

    /// The text partials joined.
    pub fn text(&self) -> String {
        self.0
            .iter()
            .filter_map(|p| match p {
                Partial::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect()
    }
}
