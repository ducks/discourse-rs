//! A prompt as JSON and back (`StreamReplyCustomToolsSession`'s
//! `persist_state!` and `prompt_from_payload`), for a turn that waits on
//! its caller. Rails keeps the messages, tools and tool choice, no more.

use serde_json::{Map, Value, json};

use super::dialects::content_json;
use super::prompt::{
    Content, EncodedUpload, Message, MessageType, Part, Prompt, ToolChoice, UploadKind,
};
use super::tool_definition::ToolDefinition;

pub fn save(prompt: &Prompt) -> Value {
    let messages: Vec<Value> = prompt.messages.iter().map(message_json).collect();
    let tools: Vec<Value> = prompt.tools.iter().map(ToolDefinition::to_h).collect();
    let choice = prompt.tool_choice.as_ref().map(|choice| match choice {
        ToolChoice::None => "none",
        ToolChoice::Tool(name) => name,
    });
    json!({ "messages": messages, "tools": tools, "tool_choice": choice })
}

/// None when it is not a saved prompt.
pub fn restore(saved: &Value) -> Option<Prompt> {
    let messages = saved["messages"]
        .as_array()?
        .iter()
        .map(message)
        .collect::<Option<Vec<_>>>()?;
    let tools = saved["tools"]
        .as_array()?
        .iter()
        .map(|tool| ToolDefinition::from_hash(tool.as_object()?).ok())
        .collect::<Option<Vec<_>>>()?;
    let mut prompt = Prompt::new(None, messages).with_tools(tools);
    prompt.tool_choice = saved["tool_choice"].as_str().map(|choice| match choice {
        "none" => ToolChoice::None,
        name => ToolChoice::Tool(name.to_string()),
    });
    Some(prompt)
}

fn message_json(message: &Message) -> Value {
    let mut out = Map::new();
    out.insert("type".into(), json!(message.kind.as_str()));
    out.insert("content".into(), content_json(&message.content));
    let texts = [
        ("id", &message.id),
        ("name", &message.name),
        ("thinking", &message.thinking),
    ];
    for (key, text) in texts {
        if let Some(text) = text {
            out.insert(key.into(), json!(text));
        }
    }
    let maps = [
        ("thinking_provider_info", &message.thinking_provider_info),
        ("provider_data", &message.provider_data),
    ];
    for (key, map) in maps {
        if let Some(map) = map {
            out.insert(key.into(), json!(map));
        }
    }
    if message.turn_separator {
        out.insert("turn_separator".into(), json!(true));
    }
    Value::Object(out)
}

fn message(saved: &Value) -> Option<Message> {
    let kind = [
        MessageType::System,
        MessageType::User,
        MessageType::Model,
        MessageType::Tool,
        MessageType::ToolCall,
    ]
    .into_iter()
    .find(|kind| saved["type"] == kind.as_str())?;
    let text = |key: &str| saved[key].as_str().map(str::to_string);
    let map = |key: &str| saved[key].as_object().cloned();
    Some(Message {
        id: text("id"),
        name: text("name"),
        thinking: text("thinking"),
        thinking_provider_info: map("thinking_provider_info"),
        provider_data: map("provider_data"),
        turn_separator: saved["turn_separator"] == true,
        ..Message::new(kind, content(&saved["content"])?)
    })
}

fn content(saved: &Value) -> Option<Content> {
    match saved {
        Value::String(text) => Some(Content::Text(text.clone())),
        Value::Array(parts) => Some(Content::Parts(
            parts.iter().map(part).collect::<Option<Vec<_>>>()?,
        )),
        _ => None,
    }
}

fn part(saved: &Value) -> Option<Part> {
    if let Some(text) = saved.as_str() {
        return Some(Part::Text(text.to_string()));
    }
    if let Some(id) = saved["upload_id"].as_i64() {
        return Some(Part::Upload(id));
    }
    let upload = saved["encoded_upload"].as_object()?;
    let text = |key: &str| upload.get(key).and_then(Value::as_str).map(str::to_string);
    Some(Part::Encoded(EncodedUpload {
        kind: match upload.get("kind")?.as_str()? {
            "image" => UploadKind::Image,
            "document" => UploadKind::Document,
            _ => return None,
        },
        mime_type: text("mime_type")?,
        // One sent as its text is saved without its bytes.
        base64: text("base64").unwrap_or_default(),
        filename: text("filename"),
        text: text("text"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::ai::completions::partials::ToolCall;

    #[test]
    fn a_prompt_comes_back_as_it_was() {
        let mut call = ToolCall::new(Some("one".into()), Some("weather".into()));
        call.parameters.insert("city".into(), json!("Austin"));
        let mut asked = Message::tool_call(&call);
        asked.thinking = Some("Look it up".into());
        asked.thinking_provider_info = json!({ "anthropic": { "signature": "s" } })
            .as_object()
            .cloned();
        let seen = Content::Parts(vec![
            Part::Text("see".into()),
            Part::Upload(7),
            Part::Encoded(EncodedUpload {
                kind: UploadKind::Image,
                mime_type: "image/png".into(),
                base64: "AAAA".into(),
                filename: None,
                text: None,
            }),
        ]);
        let tool = json!({ "name": "weather", "description": "d", "parameters": [
            { "name": "city", "description": "c", "type": "string", "required": true },
        ]});
        let mut prompt = Prompt::new(
            Some("You help."),
            vec![
                Message::new(MessageType::Model, "Before"),
                Message::new(MessageType::User, seen).with_id("sam"),
                asked,
                Message::tool_result(&call, "23"),
            ],
        )
        .with_tools(vec![
            ToolDefinition::from_hash(tool.as_object().unwrap()).unwrap(),
        ]);
        prompt.tool_choice = Some(ToolChoice::None);
        let saved: Value = serde_json::from_str(&save(&prompt).to_string()).unwrap();
        let back = restore(&saved).unwrap();
        assert_eq!(back.messages, prompt.messages);
        assert_eq!(back.tools, prompt.tools);
        assert_eq!(back.tool_choice, prompt.tool_choice);
    }

    #[test]
    fn what_is_no_prompt_is_none() {
        assert!(restore(&json!({ "messages": [{ "type": "nope" }], "tools": [] })).is_none());
        assert!(restore(&json!({})).is_none());
    }
}
