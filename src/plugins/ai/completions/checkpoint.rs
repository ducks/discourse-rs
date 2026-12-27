//! A conversation's compression checkpoint (prompt_messages_builder.rb): a
//! user turn no user wrote, holding a summary of what came before it, and
//! the model's word that it read it.

use super::prompt::{Content, Message, MessageType, Part};

pub const PREFIX: &str = "<compressed_context>";
pub const SUFFIX: &str = "</compressed_context>";
pub const ACK: &str = "Understood, I have the context.";
/// `ContextPreparation::RETAINED_ATTACHMENTS_ACK`
pub const ATTACHMENTS_ACK: &str = "The preceding attachments are retained historical evidence.";
const ATTACHMENTS_PREFIX: &str = "Retained historical attachments";

/// `checkpoint_messages(summary)`
pub fn messages(summary: &str) -> [Message; 2] {
    [
        Message::new(MessageType::User, format!("{PREFIX}{summary}{SUFFIX}")),
        Message::new(MessageType::Model, ACK),
    ]
}

fn unsigned(message: &Message) -> bool {
    message.kind == MessageType::User && message.id.as_deref().is_none_or(crate::ruby::is_blank)
}

/// `compression_checkpoint_index(messages)`: the last one's.
pub fn index(messages: &[Message]) -> Option<usize> {
    messages.windows(2).rposition(|pair| {
        unsigned(&pair[0])
            && pair[0].content.text().starts_with(PREFIX)
            && pair[1].kind == MessageType::Model
            && pair[1].content.text() == ACK
    })
}

/// `checkpoint_end(messages, index)`: past the attachments kept with it.
pub fn end(messages: &[Message], index: usize) -> usize {
    let mut at = index + 2;
    while let Some([kept, ack]) = messages.get(at..at + 2) {
        let first = match &kept.content {
            Content::Text(s) => s.as_str(),
            Content::Parts(parts) => match parts.first() {
                Some(Part::Text(s)) => s.as_str(),
                _ => "",
            },
        };
        if !(unsigned(kept)
            && first.starts_with(ATTACHMENTS_PREFIX)
            && ack.kind == MessageType::Model
            && ack.content == Content::Text(ATTACHMENTS_ACK.into()))
        {
            break;
        }
        at += 2;
    }
    at
}
