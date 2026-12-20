//! What a completion yields: text, tool calls (`ToolCall`, tool_call.rb)
//! and thinking (`Thinking`, thinking.rb), whole or as they stream.

use serde_json::{Map, Value};

/// `DiscourseAi::Completions::ToolCall`
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: Option<String>,
    /// Keys symbolized in Rails; JSON object keys here.
    pub parameters: Map<String, Value>,
    pub partial: bool,
}

impl ToolCall {
    pub fn new(id: Option<String>, name: Option<String>) -> ToolCall {
        ToolCall {
            id,
            name,
            parameters: Map::new(),
            partial: false,
        }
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
}

impl Thinking {
    pub fn new(message: Option<String>, partial: bool, provider_info: Map<String, Value>) -> Self {
        Thinking {
            message,
            partial,
            provider_info,
        }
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

/// One piece of output.
#[derive(Debug, Clone, PartialEq)]
pub enum Partial {
    Text(String),
    ToolCall(ToolCall),
    Thinking(Thinking),
}

impl Partial {
    /// `partial.to_s`, what the endpoint's `partials_raw` accumulates.
    pub fn to_s(&self) -> String {
        match self {
            Partial::Text(s) => s.clone(),
            Partial::ToolCall(t) => t.to_s(),
            Partial::Thinking(t) => t.to_s(),
        }
    }

    /// `visible_partial?`: present text and tool calls; thinking never.
    pub fn visible(&self) -> bool {
        match self {
            Partial::Text(s) => !crate::ruby::is_blank(s),
            Partial::ToolCall(_) => true,
            Partial::Thinking(_) => false,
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
