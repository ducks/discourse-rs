//! `DiscourseAi::Completions::Prompt` (prompt.rb): a system message and
//! the conversation, in the generic form every dialect translates. The
//! types used so far: system and user text. Tool calls and results,
//! uploads and the trimming hints come with the features that send them.

/// `VALID_MESSAGE_TYPES`, those ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    System,
    User,
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: MessageType,
    pub content: String,
    /// The speaker's username (`id:`), on user messages.
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub messages: Vec<Message>,
}

impl Prompt {
    /// `Prompt.new(system_message_text, messages:)`: the system message
    /// first when there is one.
    pub fn new(system: Option<&str>, messages: Vec<Message>) -> Prompt {
        let mut all = Vec::with_capacity(messages.len() + 1);
        if let Some(system) = system {
            all.push(Message {
                kind: MessageType::System,
                content: system.to_string(),
                id: None,
            });
        }
        all.extend(messages);
        Prompt { messages: all }
    }

    /// What `Llm#generate` makes of a string prompt: the user's text under
    /// "You are a helpful bot".
    pub fn from_text(text: &str) -> Prompt {
        Prompt::new(
            Some("You are a helpful bot"),
            vec![Message {
                kind: MessageType::User,
                content: text.to_string(),
                id: None,
            }],
        )
    }
}
