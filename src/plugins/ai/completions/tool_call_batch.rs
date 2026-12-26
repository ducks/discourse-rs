//! `DiscourseAi::Completions::ToolCallBatch` (tool_call_batch.rb): a run of
//! tool calls followed by the run of their results. A batch missing any of
//! its results cannot be replayed to a provider.

use super::prompt::{Message, MessageType};

/// Some providers pair by name. A name is never taken for an explicit ID.
#[derive(Clone, PartialEq)]
enum Key {
    Id(String),
    Name(String),
}

#[derive(Default)]
pub struct ToolCallBatch {
    pending: Vec<Key>,
    receiving_results: bool,
}

impl ToolCallBatch {
    /// `each_incomplete_index(messages, keep_pending:)`: the messages of
    /// whole unfinished batches; the last, still open, only without
    /// `keep_pending`.
    pub fn incomplete_indices(messages: &[Message], keep_pending: bool) -> Vec<usize> {
        let mut batch = ToolCallBatch::default();
        let mut indices = Vec::new();
        let mut out = Vec::new();
        for (index, message) in messages.iter().enumerate() {
            // Prompt drops late system messages: they end no batch.
            if message.kind == MessageType::System {
                continue;
            }
            if batch.accept(message) {
                indices.push(index);
                if !batch.open() {
                    indices.clear();
                }
            } else {
                out.append(&mut indices);
                if Self::tool_message(message) {
                    out.push(index);
                }
                batch = ToolCallBatch::default();
            }
        }
        if !keep_pending {
            out.append(&mut indices);
        }
        out
    }

    /// `tool_message?`
    pub fn tool_message(message: &Message) -> bool {
        matches!(message.kind, MessageType::ToolCall | MessageType::Tool)
    }

    /// `trailing_start(messages)`: where the batch at the end starts.
    pub fn trailing_start(messages: &[Message]) -> usize {
        let mut start = messages.len();
        while start > 0 && messages[start - 1].kind == MessageType::Tool {
            start -= 1;
        }
        while start > 0 && messages[start - 1].kind == MessageType::ToolCall {
            start -= 1;
        }
        start
    }

    /// `open?`
    pub fn open(&self) -> bool {
        !self.pending.is_empty()
    }

    /// `accept?(message)`
    pub fn accept(&mut self, message: &Message) -> bool {
        if !Self::tool_message(message) {
            return false;
        }
        let present = |v: &Option<String>| v.clone().filter(|s| !crate::ruby::is_blank(s));
        let Some(key) = present(&message.id)
            .map(Key::Id)
            .or_else(|| present(&message.name).map(Key::Name))
        else {
            return false;
        };
        let at = self.pending.iter().position(|k| *k == key);
        if message.kind == MessageType::ToolCall {
            if self.receiving_results || at.is_some() {
                return false;
            }
            self.pending.push(key);
        } else {
            let Some(at) = at else {
                return false;
            };
            self.pending.remove(at);
            self.receiving_results = self.open();
        }
        true
    }
}
