//! `DiscourseAi::Completions::Prompt` (prompt.rb): a system message and
//! the conversation, in the generic form every dialect translates, with
//! the tools the model may call.
//!
//! Turns a provider would refuse are repaired as they are added: history
//! that starts with the model gets a user turn before it, two model turns
//! in a row one between them, and a tool call without its result (or the
//! reverse) becomes text the model can read but not act on.

use serde_json::{Map, Value, json};

use super::partials::{Partial, Thinking, ToolCall};
use super::tool_call_batch::ToolCallBatch;
use super::tool_definition::ToolDefinition;

/// `VALID_MESSAGE_TYPES`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    System,
    User,
    Model,
    Tool,
    ToolCall,
}

impl MessageType {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageType::System => "system",
            MessageType::User => "user",
            MessageType::Model => "model",
            MessageType::Tool => "tool",
            MessageType::ToolCall => "tool_call",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadKind {
    Image,
    Document,
}

/// `encoded_upload:`, a file ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedUpload {
    pub kind: UploadKind,
    pub mime_type: String,
    pub base64: String,
    pub filename: Option<String>,
    /// A document's text, sent in place of its bytes.
    pub text: Option<String>,
}

/// One element of an array `content`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Part {
    Text(String),
    /// `{ upload_id: }`
    Upload(i64),
    /// `{ encoded_upload: }`
    Encoded(EncodedUpload),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Parts(Vec<Part>),
}

impl Content {
    /// `Prompt.text_only`
    pub fn text(&self) -> String {
        match self {
            Content::Text(s) => s.clone(),
            Content::Parts(parts) => parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text(s) => Some(s.as_str()),
                    _ => None,
                })
                .collect(),
        }
    }

    /// `Array(content)`
    pub fn parts(&self) -> Vec<Part> {
        match self {
            Content::Text(s) => vec![Part::Text(s.clone())],
            Content::Parts(parts) => parts.clone(),
        }
    }
}

impl From<&str> for Content {
    fn from(s: &str) -> Content {
        Content::Text(s.to_string())
    }
}

impl From<String> for Content {
    fn from(s: String) -> Content {
        Content::Text(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: MessageType,
    pub content: Content,
    /// The speaker's username on user messages, the call's id on tool ones.
    pub id: Option<String>,
    /// The tool's name.
    pub name: Option<String>,
    pub thinking: Option<String>,
    pub thinking_provider_info: Option<Map<String, Value>>,
    pub provider_data: Option<Map<String, Value>>,
    /// `turn_separator:`, on the turns Prompt adds itself.
    pub turn_separator: bool,
}

impl Message {
    pub fn new(kind: MessageType, content: impl Into<Content>) -> Message {
        Message {
            kind,
            content: content.into(),
            id: None,
            name: None,
            thinking: None,
            thinking_provider_info: None,
            provider_data: None,
            turn_separator: false,
        }
    }

    /// A tool call, its content `{"arguments": ...}`.
    pub fn tool_call(call: &ToolCall) -> Message {
        Message {
            id: call.id.clone(),
            name: call.name.clone(),
            provider_data: Some(call.provider_data.clone()),
            ..Message::new(
                MessageType::ToolCall,
                rails_json(&json!({ "arguments": call.parameters })),
            )
        }
    }

    /// What a tool answered to `call`.
    pub fn tool_result(call: &ToolCall, content: impl Into<Content>) -> Message {
        Message {
            id: call.id.clone(),
            name: call.name.clone(),
            ..Message::new(MessageType::Tool, content)
        }
    }

    pub fn with_id(mut self, id: &str) -> Message {
        self.id = Some(id.to_string());
        self
    }

    /// `Prompt.transient_user?`: a turn put there for the provider, or a
    /// hint to the model.
    pub fn transient(&self) -> bool {
        self.turn_separator || super::prompt_hints::transient_hint(self)
    }

    /// `Prompt.user_request?`
    pub fn user_request(&self) -> bool {
        self.kind == MessageType::User && !self.transient()
    }

    pub fn separator(content: &str) -> Message {
        Message {
            turn_separator: true,
            ..Message::new(MessageType::User, content)
        }
    }
}

/// `HISTORY_PREAMBLE`
pub const HISTORY_PREAMBLE: &str =
    "The following is retained conversation history; earlier user context is unavailable.";
/// `ASSISTANT_CONTINUATION`
pub const ASSISTANT_CONTINUATION: &str = "Continuation of the assistant response follows.";

/// `to_json` under Rails: the HTML characters escaped.
pub fn rails_json(v: &Value) -> String {
    let mut out = String::new();
    for c in v.to_string().chars() {
        match c {
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out
}

/// `tool_choice:`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolChoice {
    /// `:none`: no tool may be called.
    None,
    /// This one must be.
    Tool(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prompt {
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    /// The provider's own tools (`NativeTools` ids).
    pub native_tools: Vec<String>,
    pub max_pixels: i64,
    /// It is sent as it is, whatever its size.
    pub skip_trim: bool,
    /// The topic and post it is about, for the audit log.
    pub topic_id: Option<i64>,
    pub post_id: Option<i64>,
    /// `original_message_count`: the messages it was made of.
    original_count: usize,
    /// `@message_offset_changes`: how far the turns put between them moved
    /// those from each position on.
    offset_changes: Vec<(usize, usize)>,
    /// `@streamed_model_message`: where the answer being appended to is.
    streamed_model: Option<usize>,
}

impl Prompt {
    /// `Prompt.new(system_message_text, messages:)`: the system message
    /// first when there is one.
    pub fn new(system: Option<&str>, messages: Vec<Message>) -> Prompt {
        let mut prompt = Prompt {
            messages: Vec::with_capacity(messages.len() + 1),
            tools: Vec::new(),
            tool_choice: None,
            native_tools: Vec::new(),
            max_pixels: 1_048_576,
            skip_trim: false,
            topic_id: None,
            post_id: None,
            original_count: messages.len(),
            offset_changes: Vec::new(),
            streamed_model: None,
        };
        if let Some(system) = system {
            prompt
                .messages
                .push(Message::new(MessageType::System, system));
        }
        let incomplete = ToolCallBatch::incomplete_indices(&messages, true);
        let first = prompt.messages.len();
        prompt.original_count += first;
        for (i, message) in messages.into_iter().enumerate() {
            let before = prompt.messages.len();
            prompt.append(message, incomplete.contains(&i));
            if prompt.messages.len() != before + 1 {
                let index = first + i;
                // One dropped (a second system message) moves them back,
                // which Rails counts below zero; none is ever sent.
                let moved = prompt.messages.len().saturating_sub(index + 1);
                prompt.offset_changes.push((index + 1, moved));
            }
        }
        prompt
    }

    pub fn original_message_count(&self) -> usize {
        self.original_count
    }

    /// `user_request_index(preferred)`: the message that is what the user
    /// asked, that one when it is, else the last that is.
    pub fn user_request_index(&self, preferred: Option<usize>) -> Option<usize> {
        preferred
            .filter(|p| self.messages.get(*p).is_some_and(Message::user_request))
            .or_else(|| self.messages.iter().rposition(Message::user_request))
    }

    /// `normalized_user_request_index(offset)`: the same, by the position
    /// the message was given at.
    pub fn normalized_user_request_index(&self, offset: Option<usize>) -> Option<usize> {
        if let Some(offset) = offset.filter(|o| *o < self.original_count) {
            let index = self.normalized_message_offset(offset);
            if index < self.normalized_message_offset(offset + 1) {
                return self.user_request_index(Some(index));
            }
        }
        self.user_request_index(None)
    }

    /// `normalized_message_offset(offset)`: where the message given at that
    /// position is, past the turns put before it.
    pub fn normalized_message_offset(&self, offset: usize) -> usize {
        if offset > self.original_count {
            return offset;
        }
        self.offset_changes
            .iter()
            .rev()
            .find(|(boundary, _)| offset >= *boundary)
            .map_or(offset, |(_, moved)| offset + moved)
    }

    /// `copy_prompt(prompt, messages)`: other messages, the system one
    /// among them, for the same model and tools; sent as they are.
    pub fn with_messages(&self, messages: Vec<Message>) -> Prompt {
        Prompt {
            tools: self.tools.clone(),
            tool_choice: self.tool_choice.clone(),
            native_tools: self.native_tools.clone(),
            max_pixels: self.max_pixels,
            skip_trim: true,
            topic_id: self.topic_id,
            post_id: self.post_id,
            ..Prompt::new(None, messages)
        }
    }

    /// What `Llm#generate` makes of a string prompt: the user's text under
    /// "You are a helpful bot".
    pub fn from_text(text: &str) -> Prompt {
        Prompt::new(
            Some("You are a helpful bot"),
            vec![Message::new(MessageType::User, text)],
        )
    }

    /// `tools:`
    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Prompt {
        self.tools = tools;
        self
    }

    /// `has_tools?`
    pub fn has_tools(&self) -> bool {
        !self.tools.is_empty()
    }

    /// `append_system_instructions(text)`
    pub fn append_system_instructions(&mut self, text: &str) {
        if crate::ruby::is_blank(text) {
            return;
        }
        if let Some(first) = self
            .messages
            .first_mut()
            .filter(|m| m.kind == MessageType::System)
        {
            first.content = Content::Text(format!("{}\n{text}", first.content.text()));
        }
    }

    /// `Prompt.tool_result_json(content)`: a tool's result as JSON, plain
    /// text under `result`.
    pub fn tool_result_json(content: &str) -> Value {
        serde_json::from_str(content).unwrap_or_else(|_| json!({ "result": content }))
    }

    /// `push`
    pub fn push(&mut self, message: Message) {
        // `append_tool_checked_message`
        let tail_is_tool = self
            .messages
            .last()
            .is_some_and(ToolCallBatch::tool_message);
        if message.kind == MessageType::System
            || !(ToolCallBatch::tool_message(&message) || tail_is_tool)
        {
            self.append(message, false);
            return;
        }
        let start = ToolCallBatch::trailing_start(&self.messages);
        let mut batch = self.messages[start..].to_vec();
        batch.push(message);
        let incomplete = ToolCallBatch::incomplete_indices(&batch, true);
        let Some(&first) = incomplete.iter().min() else {
            if let Some(message) = batch.pop() {
                self.append(message, false);
            }
            return;
        };
        // The suffix goes in again, so what is recovered gets the turns
        // between that a new prompt would give it.
        self.messages.truncate(start + first);
        for (i, message) in batch.into_iter().enumerate().skip(first) {
            self.append(message, incomplete.contains(&i));
        }
    }

    /// `push_model_response(response)`: what a completion yielded, as the
    /// next turns.
    pub fn push_model_response(&mut self, response: &[Partial]) {
        let mut pending: Option<Thinking> = None;
        let mut last_response: Option<usize> = None;
        for partial in response {
            match partial {
                Partial::Thinking(t) if !t.partial => {
                    pending = Some(match pending.take() {
                        None => Thinking::new(t.message.clone(), t.partial, t.full_provider_info()),
                        Some(before) => Thinking {
                            message: merge_text(before.message, t.message.clone()),
                            partial: before.partial,
                            provider_info: deep_merge(
                                before.provider_info,
                                &t.full_provider_info(),
                            ),
                            next_message_id: None,
                        },
                    });
                }
                Partial::ToolCall(call) if !call.partial => {
                    let message = with_thinking(Message::tool_call(call), pending.take());
                    self.push(message);
                    last_response = self.messages.len().checked_sub(1);
                }
                Partial::Text(text) => {
                    let last = self.messages.len().checked_sub(1);
                    match last.filter(|l| self.streamed_model == Some(*l)) {
                        Some(l) if matches!(self.messages[l].content, Content::Text(_)) => {
                            if let Content::Text(s) = &mut self.messages[l].content {
                                s.push_str(text);
                            }
                        }
                        _ => {
                            let message = Message::new(MessageType::Model, text.as_str());
                            self.push(with_thinking(message, pending.take()));
                        }
                    }
                    self.streamed_model = self.messages.len().checked_sub(1);
                    last_response = self.streamed_model;
                }
                _ => {}
            }
        }
        // Thinking after the last answer goes with that answer.
        if let (Some(thinking), Some(at)) = (pending, last_response) {
            let message = &mut self.messages[at];
            if thinking
                .message
                .as_deref()
                .is_some_and(|m| !crate::ruby::is_blank(m))
            {
                message.thinking = merge_text(message.thinking.take(), thinking.message);
            }
            if !thinking.provider_info.is_empty() {
                message.thinking_provider_info = Some(deep_merge(
                    message.thinking_provider_info.take().unwrap_or_default(),
                    &thinking.provider_info,
                ));
            }
        }
    }

    /// `append_message`
    fn append(&mut self, message: Message, incomplete_tool: bool) {
        let previous = self.messages.last().map(|m| m.kind);
        let next = message.kind;
        if next == MessageType::System {
            // The first is put there by `new`; a later one is dropped.
            if self.messages.is_empty() {
                self.messages.push(message);
            } else {
                warn_recovery(previous, next, "misplaced_system_message");
            }
            return;
        }
        let role = if incomplete_tool {
            MessageType::Model
        } else {
            next
        };
        let mut reason = None;
        let mut separator = None;
        if matches!(role, MessageType::Model | MessageType::ToolCall)
            && matches!(previous, None | Some(MessageType::System))
        {
            separator = Some(HISTORY_PREAMBLE);
            reason = Some(if previous.is_some() {
                "system_followed_by_non_user"
            } else {
                "missing_initial_user"
            });
        } else if role == MessageType::Model && previous == Some(MessageType::Model) {
            separator = Some(ASSISTANT_CONTINUATION);
            reason = Some("consecutive_model_messages");
        }
        let message = if incomplete_tool {
            reason = Some(if next == MessageType::Tool {
                "orphan_tool_result"
            } else {
                "incomplete_tool_call"
            });
            historical_tool_evidence(&message)
        } else {
            message
        };
        if let Some(reason) = reason {
            warn_recovery(previous, next, reason);
        }
        if let Some(separator) = separator {
            self.messages.push(Message::separator(separator));
        }
        self.messages.push(message);
    }
}

fn with_thinking(mut message: Message, thinking: Option<Thinking>) -> Message {
    if let Some(t) = thinking {
        message.thinking = t.message;
        message.thinking_provider_info = Some(t.provider_info).filter(|i| !i.is_empty());
    }
    message
}

/// `merge_thinking_text`
pub fn merge_text(existing: Option<String>, incoming: Option<String>) -> Option<String> {
    let blank = |s: &Option<String>| s.as_deref().is_none_or(crate::ruby::is_blank);
    if blank(&incoming) {
        return existing;
    }
    if blank(&existing) {
        return incoming;
    }
    Some(format!(
        "{}\n\n{}",
        existing.unwrap_or_default(),
        incoming.unwrap_or_default()
    ))
}

/// `Hash#deep_merge`
pub fn deep_merge(mut a: Map<String, Value>, b: &Map<String, Value>) -> Map<String, Value> {
    for (k, v) in b {
        let merged = match (a.get_mut(k).map(Value::take), v) {
            (Some(Value::Object(x)), Value::Object(y)) => Value::Object(deep_merge(x, y)),
            _ => v.clone(),
        };
        a.insert(k.clone(), merged);
    }
    a
}

/// `Prompt.historical_tool_evidence(message)`
pub fn historical_tool_evidence(message: &Message) -> Message {
    let mut details = Map::new();
    details.insert("type".into(), json!(message.kind.as_str()));
    if let Some(id) = &message.id {
        details.insert("id".into(), json!(id));
    }
    if let Some(name) = &message.name {
        details.insert("name".into(), json!(name));
    }
    let mut parts = vec![Part::Text(format!(
        "Incomplete historical tool evidence (not executable): {}\n",
        rails_json(&Value::Object(details))
    ))];
    parts.extend(message.content.parts());
    Message::new(MessageType::Model, Content::Parts(parts))
}

fn warn_recovery(previous: Option<MessageType>, next: MessageType, reason: &str) {
    tracing::warn!(
        previous = previous.map_or("none", MessageType::as_str),
        next = next.as_str(),
        reason,
        "Invalid prompt turn"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(id: &str) -> ToolCall {
        let mut c = ToolCall::new(Some(id.into()), Some("search".into()));
        c.parameters.insert("q".into(), json!("a<b"));
        c
    }

    fn kinds(p: &Prompt) -> Vec<MessageType> {
        p.messages.iter().map(|m| m.kind).collect()
    }

    #[test]
    fn a_message_is_found_past_the_turns_put_before_it() {
        use MessageType::*;
        let messages = vec![
            Message::new(User, "Hello"),
            Message::tool_call(&call("1")),
            Message::tool_result(&call("other"), "orphan"),
            Message::new(User, "Next request"),
        ];
        let mut p = Prompt::new(Some("sys"), messages);
        assert_eq!(kinds(&p), [System, User, Model, User, Model, User]);
        assert_eq!(p.normalized_message_offset(4), 5);
        assert_eq!(p.normalized_message_offset(5), 6);
        assert_eq!(p.normalized_user_request_index(Some(1)), Some(1));
        assert_eq!(p.normalized_user_request_index(None), Some(5));
        // Neither a turn of ours nor a hint is what the user asked.
        assert_eq!(p.user_request_index(Some(3)), Some(5));
        let hint = super::super::prompt_hints::TOOL_DISCOVERY_RETRY_HINT;
        p.push(Message::new(User, hint));
        assert_eq!(p.user_request_index(Some(6)), Some(5));
    }

    #[test]
    fn a_response_becomes_the_next_turns() {
        use MessageType::*;
        let mut p = Prompt::from_text("hi");
        let info = json!({"x": {"sig": "s"}}).as_object().unwrap().clone();
        p.push_model_response(&[
            Partial::Thinking(Thinking::new(Some("one".into()), false, info.clone())),
            Partial::Thinking(Thinking::new(Some("two".into()), false, Map::new())),
            Partial::ToolCall(call("1")),
        ]);
        p.push(Message::tool_result(&call("1"), "found"));
        for text in ["It ", "is."] {
            p.push_model_response(&[Partial::Text(text.into())]);
        }
        assert_eq!(kinds(&p), [System, User, ToolCall, Tool, Model]);
        assert_eq!(p.messages[2].thinking.as_deref(), Some("one\n\ntwo"));
        assert_eq!(p.messages[2].thinking_provider_info, Some(info));
        assert_eq!(
            p.messages[2].content.text(),
            r#"{"arguments":{"q":"a\u003cb"}}"#
        );
        assert_eq!(p.messages[4].content.text(), "It is.");
    }

    #[test]
    fn turns_a_provider_refuses_are_repaired() {
        use MessageType::*;
        let p = Prompt::new(
            Some("sys"),
            vec![
                Message::new(Model, "a"),
                Message::new(Model, "b"),
                Message::new(System, "late"),
            ],
        );
        assert_eq!(kinds(&p), [System, User, Model, User, Model]);
        assert_eq!(p.messages[1].content.text(), HISTORY_PREAMBLE);
        assert_eq!(p.messages[3].content.text(), ASSISTANT_CONTINUATION);
    }

    #[test]
    fn a_call_without_its_result_is_only_evidence() {
        use MessageType::*;
        let mut p = Prompt::from_text("hi");
        p.push(Message::tool_call(&call("1")));
        assert_eq!(kinds(&p), [System, User, ToolCall]);
        p.push(Message::new(User, "never mind"));
        assert_eq!(kinds(&p), [System, User, Model, User]);
        assert_eq!(
            p.messages[2].content.text(),
            "Incomplete historical tool evidence (not executable): \
             {\"type\":\"tool_call\",\"id\":\"1\",\"name\":\"search\"}\n\
             {\"arguments\":{\"q\":\"a\\u003cb\"}}"
        );
    }

    #[test]
    fn parallel_calls_wait_for_every_result() {
        let batch = |results: &[&str]| {
            let mut m: Vec<Message> = ["1", "2"]
                .iter()
                .map(|i| Message::tool_call(&call(i)))
                .collect();
            m.extend(results.iter().map(|i| Message::tool_result(&call(i), "r")));
            m
        };
        let incomplete = ToolCallBatch::incomplete_indices;
        assert!(incomplete(&batch(&["2", "1"]), false).is_empty());
        assert_eq!(incomplete(&batch(&["2"]), false), [0, 1, 2]);
        assert!(incomplete(&batch(&["2"]), true).is_empty());
        assert_eq!(incomplete(&batch(&["3"]), true), [0, 1, 2]);
    }
}
