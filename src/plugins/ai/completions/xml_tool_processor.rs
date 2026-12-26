//! `DiscourseAi::Completions::XmlToolProcessor` (xml_tool_processor.rb):
//! the text and the XML tool calls of an answer that arrives in pieces.
//! Text goes out as it comes, except what may be the start of
//! `<function_calls>`; the calls come out of `finish`, or as they grow
//! when partial tool calls are asked for.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use super::partials::{Partial, ToolCall};
use super::tool_definition::ToolDefinition;

const OPENING: &str = "<function_calls>";

pub struct XmlToolProcessor<'a> {
    buffer: String,
    function_buffer: String,
    should_cancel: bool,
    in_tool: bool,
    /// The calls seen so far, when partial ones are wanted.
    partial_tools: Option<Vec<ToolCall>>,
    notify_partial_tool: bool,
    tools: &'a [ToolDefinition],
}

impl<'a> XmlToolProcessor<'a> {
    pub fn new(partial_tool_calls: bool, tools: &'a [ToolDefinition]) -> XmlToolProcessor<'a> {
        XmlToolProcessor {
            buffer: String::new(),
            function_buffer: String::new(),
            should_cancel: false,
            in_tool: false,
            partial_tools: partial_tool_calls.then(Vec::new),
            notify_partial_tool: false,
            tools,
        }
    }

    /// `<<(text)`
    pub fn push(&mut self, text: &str) -> Vec<Partial> {
        self.buffer.push_str(text);
        let mut result = Vec::new();
        if self.in_tool {
            self.add_to_function_buffer(text);
        } else {
            let search = last_chars(&self.buffer, text.chars().count() + 20);
            if let Some(index) = search.rfind(OPENING) {
                self.in_tool = true;
                // Rails takes the index in the searched tail as one in the
                // whole buffer: more text than needed, which holds no call.
                let index = search[..index].chars().count();
                self.function_buffer = self.buffer.chars().skip(index).collect();
                if let Some(at) = text.rfind(OPENING).filter(|at| *at > 0) {
                    result.push(Partial::Text(rstrip(&text[..at]).to_string()));
                }
            }
        }
        if self.in_tool {
            self.should_cancel |= text.contains("</function_calls>");
        } else {
            let mut visible = text;
            if maybe_has_tool(&self.buffer) {
                match text.rfind('<') {
                    Some(at) if at > 0 => {
                        self.function_buffer = text[at..].to_string();
                        visible = &text[..at];
                    }
                    _ => {
                        self.add_to_function_buffer(text);
                        visible = "";
                    }
                }
            } else if !self.function_buffer.is_empty() {
                result.push(Partial::Text(std::mem::take(&mut self.function_buffer)));
            }
            if !visible.is_empty() {
                result.push(Partial::Text(visible.to_string()));
            }
        }
        if std::mem::take(&mut self.notify_partial_tool)
            && let Some(tool) = self.partial_tools.as_ref().and_then(|t| t.last())
        {
            result.push(Partial::ToolCall(tool.clone()));
        }
        result
    }

    /// `finish`: the whole calls.
    pub fn finish(&self) -> Vec<Partial> {
        static INVOKE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?s)<invoke>\s*<tool_name>([^<]+)</tool_name>\s*<parameters>(.*?)</parameters>\s*</invoke>",
            )
            .expect("invoke")
        });
        if crate::ruby::is_blank(&self.function_buffer) {
            return Vec::new();
        }
        INVOKE
            .captures_iter(&self.function_buffer)
            .enumerate()
            .map(|(i, c)| {
                let name = crate::ruby::strip(&c[1]);
                Partial::ToolCall(self.tool_call(i, name, scan_parameters(&c[2], false)))
            })
            .collect()
    }

    /// `should_cancel?`: the calls are closed, nothing after them counts.
    pub fn should_cancel(&self) -> bool {
        self.should_cancel
    }

    fn tool_call(&self, index: usize, name: &str, parameters: Map<String, Value>) -> ToolCall {
        let mut call = ToolCall::new(Some(format!("tool_{index}")), Some(name.to_string()));
        call.parameters = match self.tools.iter().find(|t| t.name == name) {
            Some(tool) => tool.coerce_parameters(&parameters),
            None => parameters,
        };
        call
    }

    fn add_to_function_buffer(&mut self, text: &str) {
        self.function_buffer.push_str(text);
        self.parse_partial_tool_call();
    }

    /// `parse_partial_tool_call`: the last call so far, told of when it is
    /// new or its parameters grew.
    fn parse_partial_tool_call(&mut self) {
        static PARTIAL: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?s)<invoke>\s*<tool_name>([^<]+)</tool_name>\s*<parameters>(.*?)(?:</parameters>|\n?\z)",
            )
            .expect("partial invoke")
        });
        let Some(count) = self.partial_tools.as_ref().map(Vec::len) else {
            return;
        };
        let Some(c) = PARTIAL.captures_iter(&self.function_buffer).last() else {
            return;
        };
        let name = crate::ruby::strip(&c[1]).to_string();
        let parameters = scan_parameters(&c[2], true);
        if parameters.is_empty() {
            return;
        }
        let known = self
            .partial_tools
            .as_ref()
            .and_then(|t| t.last())
            .is_some_and(|t| t.name.as_deref() == Some(&name));
        if !known {
            let mut call = self.tool_call(count, &name, parameters.clone());
            call.partial = true;
            self.partial_tools.get_or_insert_default().push(call);
            self.notify_partial_tool = true;
        }
        if let Some(current) = self.partial_tools.as_mut().and_then(|t| t.last_mut())
            && current.parameters != parameters
        {
            current.parameters = parameters;
            self.notify_partial_tool = true;
        }
    }
}

/// The last `n` characters.
fn last_chars(text: &str, n: usize) -> &str {
    match text.char_indices().rev().nth(n.saturating_sub(1)) {
        Some((at, _)) if n > 0 => &text[at..],
        _ => text,
    }
}

/// `<name>value</name>` pairs, their CDATA unwrapped. When `partial`, a
/// value may run to the end of the text, and one still opening its CDATA
/// is left out.
fn scan_parameters(text: &str, partial: bool) -> Map<String, Value> {
    static CDATA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?m)^<!\[CDATA\[|\]\]>$").expect("cdata"));
    let mut out = Map::new();
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else { break };
        let (name, body) = (&rest[..gt], &rest[gt + 1..]);
        if name.is_empty() {
            continue;
        }
        let closing = format!("</{name}>");
        let (value, after) = match body.find(&closing) {
            Some(at) => (&body[..at], &body[at + closing.len()..]),
            // `\Z`: the end, or before its newline.
            None if partial => (body.strip_suffix('\n').unwrap_or(body), ""),
            None => continue,
        };
        rest = after;
        if partial && "<![CDATA[".starts_with(value) {
            continue;
        }
        out.insert(name.to_string(), json!(CDATA.replace_all(value, "")));
    }
    out
}

/// `maybe_has_tool?`: the text ends in what may open `<function_calls>`.
fn maybe_has_tool(text: &str) -> bool {
    let tail = last_chars(text, OPENING.len());
    let mut split: Vec<&str> = tail.split('<').collect();
    while split.last().is_some_and(|s| s.is_empty()) {
        split.pop();
    }
    match split.as_slice() {
        [_, .., last] => OPENING.starts_with(&format!("<{last}")),
        _ => tail.ends_with('<'),
    }
}

/// `String#rstrip`: trailing whitespace and nulls.
fn rstrip(text: &str) -> &str {
    text.trim_end_matches(|c: char| c == '\0' || c == '\u{b}' || c.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> Partial {
        Partial::Text(s.into())
    }

    fn call(index: usize, name: &str, parameters: Value) -> Partial {
        let mut c = ToolCall::new(Some(format!("tool_{index}")), Some(name.into()));
        c.parameters = parameters.as_object().unwrap().clone();
        Partial::ToolCall(c)
    }

    /// The whole text at once: what it gave, the calls, and whether to stop.
    fn whole(xml: &str) -> (Vec<Partial>, Vec<Partial>, bool) {
        let mut p = XmlToolProcessor::new(false, &[]);
        let shown = p.push(xml);
        (shown, p.finish(), p.should_cancel())
    }

    #[test]
    fn plain_text_passes() {
        let mut p = XmlToolProcessor::new(false, &[]);
        assert_eq!(p.push("hello"), vec![text("hello")]);
        assert_eq!(p.push(" world "), vec![text(" world ")]);
        assert_eq!(p.finish(), vec![]);
        assert!(!p.should_cancel());
    }

    #[test]
    fn partial_calls_are_told_as_they_grow() {
        let xml = "<function|_calls>\n<invoke>\n<tool_name>h|ell|o<|/tool_name>\n<parameters>\n <hello>wo|r|ld</hello>\n</parameters>\n</invoke>\n<invoke>\n<tool_name>tool|2</tool_name>\n<parameters>\n  <param>v|alue</param>\n  <para|m2><![CDA|TA[va|lue2]]></param2>\n</parame|ters>\n</invoke>";
        let mut p = XmlToolProcessor::new(true, &[]);
        let seen: Vec<Partial> = xml.split('|').flat_map(|part| p.push(part)).collect();
        let of = |name: &str| -> Vec<Value> {
            seen.iter()
                .filter_map(|s| match s {
                    Partial::ToolCall(t) if t.partial && t.name.as_deref() == Some(name) => {
                        Some(Value::Object(t.parameters.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(
            of("hello"),
            [
                json!({"hello": "wo"}),
                json!({"hello": "wor"}),
                json!({"hello": "world"})
            ]
        );
        assert_eq!(
            of("tool2"),
            [
                json!({"param": "v"}),
                json!({"param": "value"}),
                json!({"param": "value", "param2": "va"}),
                json!({"param": "value", "param2": "value2"}),
            ]
        );
    }

    #[test]
    fn unencoded_markup_stays_in_a_value() {
        let (_, calls, _) = whole(
            "<function_calls>\n<invoke>\n<tool_name>hello</tool_name>\n<parameters>\n <hello>world <sam>sam</sam></hello>\n <test><![CDATA[</h1>\n</div>\n]]></test>\n</parameters>\n</invoke>",
        );
        assert_eq!(
            calls,
            vec![call(
                0,
                "hello",
                json!({"hello": "world <sam>sam</sam>", "test": "</h1>\n</div>\n"})
            )]
        );
    }

    #[test]
    fn arguments_take_the_definitions_types() {
        let tools = [ToolDefinition::from_hash(
            json!({"name": "hello", "description": "hello world", "parameters": [
                {"name": "hello", "type": "string", "description": "hello"},
                {"name": "bool", "type": "boolean", "description": "bool"},
            ]})
            .as_object()
            .unwrap(),
        )
        .unwrap()];
        let mut p = XmlToolProcessor::new(false, &tools);
        assert_eq!(p.push("hello"), vec![text("hello")]);
        assert_eq!(
            p.push(" world <function_calls>\n<invoke>\n<tool_name>hello</tool_name>\n<parameters>\n <hello>world</hello>\n <bool>true</bool>\n</parameters>\n</invoke>\n"),
            vec![text(" world")]
        );
        assert_eq!(
            p.finish(),
            vec![call(0, "hello", json!({"hello": "world", "bool": true}))]
        );
        assert!(!p.should_cancel());
    }

    #[test]
    fn several_calls_then_the_end() {
        let (shown, calls, stop) = whole(
            "start\n<function_calls>\n<invoke>\n<tool_name>first_tool</tool_name>\n<parameters>\n <param1>value1</param1>\n</parameters>\n</invoke>\n<invoke>\n<tool_name>second_tool</tool_name>\n<parameters>\n <param2>value2</param2>\n</parameters>\n</invoke>\n</function_calls>\nend",
        );
        assert_eq!(shown, vec![text("start")]);
        assert_eq!(
            calls,
            vec![
                call(0, "first_tool", json!({"param1": "value1"})),
                call(1, "second_tool", json!({"param2": "value2"})),
            ]
        );
        assert!(stop);
    }

    #[test]
    fn one_character_at_a_time() {
        let mut p = XmlToolProcessor::new(false, &[]);
        let seen: Vec<Partial> =
            "hi<function_calls><invoke><tool_name>test</tool_name><parameters><p>v</p></parameters></invoke>"
                .chars()
                .flat_map(|c| p.push(&c.to_string()))
                .collect();
        assert_eq!(seen, vec![text("h"), text("i")]);
        assert_eq!(p.finish(), vec![call(0, "test", json!({"p": "v"}))]);
    }

    #[test]
    fn other_scripts_malformed_and_empty_parameters() {
        let xml = |lead: &str, name: &str, inner: &str| {
            format!(
                "{lead}\n<function_calls>\n<invoke>\n<tool_name>{name}</tool_name>\n<parameters>\n{inner}</parameters>\n</invoke>"
            )
        };
        let (shown, calls, _) = whole(&xml("こんにちは", "translator", " <text>世界</text>\n"));
        assert_eq!(shown, vec![text("こんにちは")]);
        assert_eq!(calls, vec![call(0, "translator", json!({"text": "世界"}))]);
        let malformed = xml("text", "test", " <param>value\n") + "\nmalformed";
        assert_eq!(whole(&malformed).1, vec![call(0, "test", json!({}))]);
        assert_eq!(
            whole(&xml("hello", "no_params", "")).1,
            vec![call(0, "no_params", json!({}))]
        );
    }

    #[test]
    fn nothing_comes_after_the_calls_close() {
        let mut p = XmlToolProcessor::new(false, &[]);
        assert_eq!(
            p.push("start<function_calls></function_calls>"),
            vec![text("start")]
        );
        assert_eq!(p.push("more text"), vec![]);
        assert_eq!(p.finish(), vec![]);
        assert!(p.should_cancel());
    }
}
