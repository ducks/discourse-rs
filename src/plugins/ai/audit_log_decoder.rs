//! `AiApiAuditLogResponseDecoder` and
//! `AiApiAuditLogStreamDetailsExtractor` (lib/): what a model answered,
//! read back from the raw stream its audit log kept, for the debug window.
//! A stream they can't read whole decodes to nothing.

use serde_json::{Map, Value, json};

use crate::ruby::is_blank;

const MAX_INPUT_BYTES: usize = 1024 * 1024;
const MAX_EVENTS: usize = 10_000;

const NATIVE_CALLS: [&str; 5] = [
    "code_execution_call",
    "file_search_call",
    "google_maps_call",
    "google_search_call",
    "url_context_call",
];
const NATIVE_RESULTS: [&str; 5] = [
    "code_execution_result",
    "file_search_result",
    "google_maps_result",
    "google_search_result",
    "url_context_result",
];

/// The stream can't be read: Rails' `@invalid`, or an error it rescues.
#[derive(Debug)]
struct Invalid;

type Read<T> = Result<T, Invalid>;

/// `AiApiAuditLogResponseDecoder.decode(raw_response_payload)`
pub fn decode(raw: Option<&str>) -> Option<Value> {
    let raw = raw.filter(|r| !is_blank(r) && r.len() <= MAX_INPUT_BYTES)?;
    let sse = raw
        .split_inclusive('\n')
        .any(|l| l.starts_with("data:") || l.starts_with("event:") || l.starts_with(':'));
    let (events, terminated) = if sse {
        sse_events(raw)?
    } else {
        (json_lines(raw)?, false)
    };
    let mut details = Details::default();
    let (calls, results) = details.extract(&events, terminated).ok()?;
    let mut text = Text::default();
    for event in &events {
        text.read(event).ok()?;
    }
    let mut out = Map::new();
    if !is_blank(&text.reasoning) {
        out.insert("thinking".into(), json!(text.reasoning));
    }
    if !calls.is_empty() {
        out.insert("tool_calls".into(), Value::Array(calls));
    }
    if !results.is_empty() {
        out.insert("tool_results".into(), Value::Array(results));
    }
    if !is_blank(&text.answer) {
        out.insert("response".into(), json!(text.answer));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

/// `String#chomp`
fn chomp(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .or_else(|| line.strip_suffix('\r'))
        .unwrap_or(line)
}

fn object(raw: &str) -> Option<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .filter(Value::is_object)
}

/// `parse_sse`: the events, and whether `[DONE]` ended them.
fn sse_events(raw: &str) -> Option<(Vec<Value>, bool)> {
    let mut events = Vec::new();
    // The data lines of the record being read; None between records.
    let mut record: Option<Vec<&str>> = None;
    let mut done = false;
    for line in raw.split_inclusive('\n').map(chomp) {
        if !line.is_empty() {
            let data = record.get_or_insert_default();
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':')?;
            match field {
                "data" => data.push(value.strip_prefix(' ').unwrap_or(value)),
                "event" => {}
                _ => return None,
            }
            continue;
        }
        let Some(data) = record.take().filter(|d| !d.is_empty()) else {
            continue;
        };
        let data = data.join("\n");
        if crate::ruby::strip(&data) == "[DONE]" {
            done = true;
            continue;
        }
        let event = object(&data)?;
        if done || events.len() >= MAX_EVENTS {
            return None;
        }
        events.push(event);
    }
    (record.is_none() && !events.is_empty()).then_some((events, done))
}

/// `parse_newline_delimited_json`: a single object isn't a stream.
fn json_lines(raw: &str) -> Option<Vec<Value>> {
    let mut events = Vec::new();
    for line in raw.split_inclusive('\n').map(chomp) {
        if is_blank(line) {
            continue;
        }
        if events.len() >= MAX_EVENTS {
            return None;
        }
        events.push(object(line)?);
    }
    (events.len() >= 2).then_some(events)
}

/// `hash.dig(outer, inner)`: a TypeError when the outer value can't be dug.
fn dig<'a>(value: &'a Value, outer: &str, inner: &str) -> Read<&'a Value> {
    match &value[outer] {
        Value::Null => Ok(&Value::Null),
        found @ Value::Object(_) => Ok(&found[inner]),
        _ => Err(Invalid),
    }
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !is_blank(s),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// `value || other`
fn or<'a>(value: &'a Value, other: &'a Value) -> &'a Value {
    match value {
        Value::Null | Value::Bool(false) => other,
        _ => value,
    }
}

#[derive(Default)]
struct Text {
    reasoning: String,
    answer: String,
}

impl Text {
    fn read(&mut self, event: &Value) -> Read<()> {
        // OpenAI's chat completions
        for choice in items(&event["choices"]) {
            let delta = &choice["delta"];
            let reasoning = delta["reasoning"]
                .as_str()
                .or_else(|| delta["reasoning_content"].as_str());
            self.reasoning.push_str(reasoning.unwrap_or(""));
            self.answer
                .push_str(delta["content"].as_str().unwrap_or(""));
        }
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        match event["type"].as_str() {
            // OpenAI's responses
            Some("response.reasoning_summary_text.delta") => {
                self.reasoning.push_str(&text(&event["delta"]));
            }
            Some("response.output_text.delta") => self.answer.push_str(&text(&event["delta"])),
            // Anthropic
            Some("content_block_start") => {
                let block = &event["content_block"];
                match block["type"].as_str() {
                    Some("thinking") => self.reasoning.push_str(&text(&block["thinking"])),
                    Some("text") => self.answer.push_str(&text(&block["text"])),
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("thinking_delta") => self.reasoning.push_str(&text(&delta["thinking"])),
                    Some("text_delta") => self.answer.push_str(&text(&delta["text"])),
                    _ => {}
                }
            }
            _ => {}
        }
        // Gemini
        for candidate in items(&event["candidates"]) {
            if !candidate.is_object() {
                continue;
            }
            for part in items(dig(candidate, "content", "parts")?) {
                if part["thought"] == true {
                    self.reasoning.push_str(&text(&part["text"]));
                } else {
                    self.answer.push_str(&text(&part["text"]));
                }
            }
        }
        match event["event_type"].as_str() {
            // Gemini's interactions
            Some("step.delta") => {
                let delta = &event["delta"];
                match delta["type"].as_str() {
                    Some("thought_summary") => {
                        self.reasoning.push_str(&text(&delta["content"]["text"]));
                    }
                    Some("text") => self.answer.push_str(&text(&delta["text"])),
                    _ => {}
                }
            }
            // Cohere
            Some("text-generation") => self.answer.push_str(&text(&event["text"])),
            Some("tool-calls-generation") => self.reasoning.push_str(&text(&event["text"])),
            _ => {}
        }
        // Ollama
        let message = &event["message"];
        self.reasoning.push_str(&text(&message["thinking"]));
        self.answer.push_str(&text(&message["content"]));
        Ok(())
    }
}

/// A call whose arguments come in pieces.
#[derive(Default)]
struct Call {
    id: Value,
    name: Value,
    pieces: String,
    /// The arguments as a whole, sent once they are complete.
    snapshot: Option<String>,
    /// Anthropic's `input`, when it came with the call.
    initial: Value,
    complete: bool,
}

impl Call {
    /// `append_arguments`
    fn append(&mut self, arguments: &Value) -> Read<()> {
        match arguments {
            Value::Null => Ok(()),
            Value::String(s) => {
                self.pieces.push_str(s);
                Ok(())
            }
            _ => Err(Invalid),
        }
    }
}

/// `assign_consistent`
fn assign(slot: &mut Value, value: &Value) -> Read<()> {
    if value.is_null() {
        return Ok(());
    }
    if !value.is_string() || !slot.is_null() && slot != value {
        return Err(Invalid);
    }
    *slot = value.clone();
    Ok(())
}

/// What a Ruby hash keyed by JSON values keeps: insertion order, and the
/// first place of a key set again.
type Keyed<T> = Vec<(Value, T)>;

fn entry<T: Default>(keyed: &mut Keyed<T>, key: Value) -> &mut T {
    let at = match keyed.iter().position(|(k, _)| *k == key) {
        Some(at) => at,
        None => {
            keyed.push((key, T::default()));
            keyed.len() - 1
        }
    };
    &mut keyed[at].1
}

fn find<'a, T>(keyed: &'a mut Keyed<T>, key: &Value) -> Option<&'a mut T> {
    keyed.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[derive(Default)]
struct Step {
    step: Value,
    pieces: Call,
    complete: bool,
}

#[derive(Default)]
struct Details {
    calls: Vec<Value>,
    results: Vec<Value>,
    chat: Keyed<Call>,
    chat_complete: bool,
    responses: Keyed<Call>,
    native: Keyed<Value>,
    anthropic: Keyed<Call>,
    steps: Keyed<Step>,
    gemini: Keyed<Value>,
}

impl Details {
    fn extract(&mut self, events: &[Value], terminated: bool) -> Read<(Vec<Value>, Vec<Value>)> {
        for event in events {
            self.open_ai_chat(event)?;
            self.open_ai_response(event)?;
            self.anthropic(event)?;
            self.gemini(event)?;
            self.interaction(event)?;
            self.ollama(event)?;
            self.cohere(event)?;
        }
        self.finish(terminated)?;
        Ok((
            std::mem::take(&mut self.calls),
            std::mem::take(&mut self.results),
        ))
    }

    fn open_ai_chat(&mut self, event: &Value) -> Read<()> {
        for (at, choice) in items(&event["choices"]).iter().enumerate() {
            if !choice.is_object() {
                continue;
            }
            self.chat_complete |= present(&choice["finish_reason"]);
            let deltas = match dig(choice, "delta", "tool_calls")? {
                Value::Null => continue,
                Value::Array(deltas) => deltas,
                _ => return Err(Invalid),
            };
            let position = json!(at);
            let choice_key = or(&choice["index"], &position).clone();
            for (at, delta) in deltas.iter().enumerate() {
                if !delta.is_object() {
                    return Err(Invalid);
                }
                // open_ai_chat_key
                let mut key = or(&delta["index"], &delta["id"]).clone();
                if key.is_null() {
                    let mut known = self.chat.iter().filter(|(k, _)| k[0] == choice_key);
                    key = match (known.next(), known.next()) {
                        (Some((only, _)), None) => only[1].clone(),
                        _ => json!(at),
                    };
                }
                let call = entry(&mut self.chat, json!([choice_key, key]));
                assign(&mut call.id, &delta["id"])?;
                match &delta["function"] {
                    Value::Null => {}
                    function @ Value::Object(_) => {
                        assign(&mut call.name, &function["name"])?;
                        call.append(&function["arguments"])?;
                    }
                    _ => return Err(Invalid),
                }
            }
        }
        Ok(())
    }

    fn open_ai_response(&mut self, event: &Value) -> Read<()> {
        match event["type"].as_str() {
            Some("response.output_item.added") => self.response_item(&event["item"], false),
            Some("response.function_call_arguments.delta") => {
                find(&mut self.responses, &event["item_id"])
                    .ok_or(Invalid)?
                    .append(&event["delta"])
            }
            Some("response.function_call_arguments.done") => {
                self.response_snapshot(&event["item_id"], &event["arguments"])
            }
            Some("response.output_item.done") => self.response_item(&event["item"], true),
            Some("response.completed") => match dig(event, "response", "output")? {
                Value::Null => Ok(()),
                Value::Array(output) => output
                    .iter()
                    .try_for_each(|item| self.response_item(item, true)),
                _ => Err(Invalid),
            },
            _ => Ok(()),
        }
    }

    fn response_item(&mut self, item: &Value, complete: bool) -> Read<()> {
        let Some(kind) = item["type"].as_str() else {
            return Ok(());
        };
        if kind == "function_call" {
            let id = &item["id"];
            if !id.is_string() {
                return Err(Invalid);
            }
            let call = entry(&mut self.responses, id.clone());
            assign(&mut call.id, or(&item["call_id"], id))?;
            assign(&mut call.name, &item["name"])?;
            if complete {
                call.complete = true;
                self.response_snapshot(id, &item["arguments"])?;
            } else if present(&item["arguments"]) {
                call.append(&item["arguments"])?;
            }
        } else if kind.ends_with("_call") {
            let unnamed = json!([kind, self.native.len()]);
            let key = or(&item["id"], &unnamed).clone();
            *entry(&mut self.native, key) = item.clone();
        } else if kind.ends_with("_result") {
            self.result(item);
        }
        Ok(())
    }

    fn response_snapshot(&mut self, id: &Value, arguments: &Value) -> Read<()> {
        let call = find(&mut self.responses, id).ok_or(Invalid)?;
        let arguments = arguments.as_str().ok_or(Invalid)?;
        if call.snapshot.as_deref().is_some_and(|s| s != arguments) {
            return Err(Invalid);
        }
        call.snapshot = Some(arguments.to_string());
        Ok(())
    }

    fn anthropic(&mut self, event: &Value) -> Read<()> {
        let index = &event["index"];
        match event["type"].as_str() {
            Some("content_block_start") => {
                let block = &event["content_block"];
                match block["type"].as_str() {
                    Some("tool_use" | "server_tool_use") => {
                        *entry(&mut self.anthropic, index.clone()) = Call {
                            id: block["id"].clone(),
                            name: block["name"].clone(),
                            initial: block["input"].clone(),
                            ..Default::default()
                        };
                    }
                    Some(kind) if kind.ends_with("_tool_result") => self.result(block),
                    _ => {}
                }
            }
            Some("content_block_delta") => {
                if dig(event, "delta", "type")? == "input_json_delta" {
                    find(&mut self.anthropic, index)
                        .ok_or(Invalid)?
                        .append(&event["delta"]["partial_json"])?;
                }
            }
            Some("content_block_stop") => {
                if let Some(block) = find(&mut self.anthropic, index) {
                    block.complete = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn gemini(&mut self, event: &Value) -> Read<()> {
        for (at, candidate) in items(&event["candidates"]).iter().enumerate() {
            if !candidate.is_object() {
                continue;
            }
            let position = json!(at);
            let candidate_key = or(&candidate["index"], &position);
            for (at, part) in items(dig(candidate, "content", "parts")?)
                .iter()
                .enumerate()
            {
                let call = &part["functionCall"];
                if call.is_null() {
                    continue;
                }
                if !call["name"].is_string() || !call["args"].is_object() {
                    return Err(Invalid);
                }
                *entry(&mut self.gemini, json!([candidate_key, at])) =
                    json!({ "name": call["name"], "arguments": call["args"] });
            }
        }
        Ok(())
    }

    fn interaction(&mut self, event: &Value) -> Read<()> {
        fn tool(kind: &Value) -> bool {
            kind.as_str().is_some_and(|k| {
                matches!(k, "function_call" | "arguments" | "arguments_delta")
                    || NATIVE_CALLS.contains(&k)
                    || NATIVE_RESULTS.contains(&k)
            })
        }
        let index = &event["index"];
        match event["event_type"].as_str() {
            Some("step.start") => {
                let step = &event["step"];
                if tool(&step["type"]) {
                    *entry(&mut self.steps, index.clone()) = Step {
                        step: step.clone(),
                        ..Default::default()
                    };
                }
            }
            Some("step.delta") => {
                let delta = &event["delta"];
                if tool(&delta["type"]) {
                    let step = find(&mut self.steps, index).ok_or(Invalid)?;
                    if matches!(
                        delta["type"].as_str(),
                        Some("arguments" | "arguments_delta")
                    ) {
                        step.pieces
                            .append(or(&delta["arguments"], &delta["partial_arguments"]))?;
                    } else {
                        merge(&mut step.step, delta);
                    }
                }
            }
            Some("step.stop") => {
                if let Some(step) = find(&mut self.steps, index) {
                    step.complete = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn ollama(&mut self, event: &Value) -> Read<()> {
        self.whole_calls(dig(event, "message", "tool_calls")?, |call| {
            (&call["function"]["name"], &call["function"]["arguments"])
        })
    }

    fn cohere(&mut self, event: &Value) -> Read<()> {
        if event["event_type"] != "tool-calls-generation" {
            return Ok(());
        }
        self.whole_calls(&event["tool_calls"], |call| {
            (&call["name"], &call["parameters"])
        })
    }

    fn whole_calls(
        &mut self,
        calls: &Value,
        read: impl Fn(&Value) -> (&Value, &Value),
    ) -> Read<()> {
        let calls = match calls {
            Value::Null => return Ok(()),
            Value::Array(calls) => calls,
            _ => return Err(Invalid),
        };
        for call in calls {
            let (name, arguments) = read(call);
            if !name.is_string() || !arguments.is_object() {
                return Err(Invalid);
            }
            self.calls
                .push(json!({ "name": name, "arguments": arguments }));
        }
        Ok(())
    }

    fn finish(&mut self, terminated: bool) -> Read<()> {
        if !self.chat.is_empty() && !self.chat_complete && !terminated {
            return Err(Invalid);
        }
        for (_, call) in std::mem::take(&mut self.chat) {
            let arguments = parse_arguments(&call.pieces)?;
            self.call(&call.id, &call.name, arguments)?;
        }
        for (_, call) in std::mem::take(&mut self.responses) {
            let snapshot = call.snapshot.filter(|_| call.complete).ok_or(Invalid)?;
            if !is_blank(&call.pieces) && call.pieces != snapshot {
                return Err(Invalid);
            }
            self.call(&call.id, &call.name, parse_arguments(&snapshot)?)?;
        }
        for (_, call) in std::mem::take(&mut self.anthropic) {
            if !call.complete {
                return Err(Invalid);
            }
            let arguments = if !is_blank(&call.pieces) {
                parse_arguments(&call.pieces)?
            } else {
                Some(call.initial).filter(Value::is_object).ok_or(Invalid)?
            };
            self.call(&call.id, &call.name, arguments)?;
        }
        let gemini = std::mem::take(&mut self.gemini);
        self.calls.extend(gemini.into_iter().map(|(_, call)| call));
        for (_, state) in std::mem::take(&mut self.steps) {
            if !state.complete {
                return Err(Invalid);
            }
            let step = state.step;
            let kind = step["type"].as_str().unwrap_or("");
            if kind == "function_call" {
                // `step["arguments"].to_s`: a hash there isn't JSON.
                let start = match &step["arguments"] {
                    Value::Null => "",
                    Value::String(s) => s,
                    Value::Object(o) if o.is_empty() => "{}",
                    _ => return Err(Invalid),
                };
                let arguments = parse_arguments(&format!("{start}{}", state.pieces.pieces))?;
                self.call(&step["id"], &step["name"], arguments)?;
            } else if NATIVE_CALLS.contains(&kind) {
                let none = json!({});
                let arguments = or(&step["arguments"], &none).clone();
                self.call(&step["id"], &native_name(kind), arguments)?;
            } else if NATIVE_RESULTS.contains(&kind) {
                self.result(&step);
            }
        }
        for (_, item) in std::mem::take(&mut self.native) {
            let none = json!({});
            let arguments = or(or(&item["arguments"], &item["action"]), &none).clone();
            let name = native_name(item["type"].as_str().unwrap_or(""));
            self.call(&item["id"], &name, arguments)?;
        }
        Ok(())
    }

    /// `append_call`
    fn call(&mut self, id: &Value, name: &Value, arguments: Value) -> Read<()> {
        if !name.is_string() || arguments.is_null() {
            return Err(Invalid);
        }
        self.calls.push(compact([
            ("id", id),
            ("name", name),
            ("arguments", &arguments),
        ]));
        Ok(())
    }

    /// `append_tool_result`
    fn result(&mut self, item: &Value) {
        let result = item.get("result").unwrap_or(&item["content"]);
        if result.is_null() {
            return;
        }
        self.results.push(compact([
            ("call_id", or(&item["call_id"], &item["tool_use_id"])),
            ("type", &item["type"]),
            ("result", result),
            ("is_error", &item["is_error"]),
        ]));
    }
}

fn native_name(kind: &str) -> Value {
    json!(kind.strip_suffix("_call").unwrap_or(kind))
}

/// `{...}.compact`
fn compact<const N: usize>(pairs: [(&str, &Value); N]) -> Value {
    Value::Object(
        pairs
            .into_iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

fn parse_arguments(raw: &str) -> Read<Value> {
    serde_json::from_str(raw).map_err(|_| Invalid)
}

fn merge(left: &mut Value, right: &Value) {
    match (left, right) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in right {
                merge(left.entry(key.clone()).or_insert(Value::Null), value);
            }
        }
        (left, right) => *left = right.clone(),
    }
}
