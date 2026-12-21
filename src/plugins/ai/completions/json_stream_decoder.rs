//! `DiscourseAi::Completions::JsonStreamDecoder` (json_stream_decoder.rb):
//! the `data: {...}` lines of a server-sent event stream, parsed as they
//! complete. Anthropic's and the OpenAI-compatible streams both read
//! with it.

use std::sync::LazyLock;

use serde_json::Value;

/// `LINE_REGEX`: `data:\s*({.*})\s*$`.
static LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"data:\s*(\{.*\})\s*$").expect("LINE_REGEX"));

/// `line_regex: /^\s*({.*})$/`: a stream of bare JSON lines (Ollama's,
/// Cohere's).
static JSON_LINE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^\s*(\{.*\})$").expect("json line"));

#[derive(Default)]
pub struct JsonStreamDecoder {
    buffer: String,
    json_lines: bool,
}

/// A data line that was not JSON (`JSON::ParserError`), which Rails does
/// not rescue for a whole line.
#[derive(Debug)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

impl JsonStreamDecoder {
    /// `JsonStreamDecoder.new(line_regex: /^\s*({.*})$/)`
    pub fn json_lines() -> JsonStreamDecoder {
        JsonStreamDecoder {
            buffer: String::new(),
            json_lines: true,
        }
    }

    fn regex(&self) -> &'static regex::Regex {
        if self.json_lines { &JSON_LINE } else { &LINE }
    }

    /// `<<`: the objects the chunk completes.
    pub fn push(&mut self, raw: &str) -> Result<Vec<Value>, ParseError> {
        self.buffer.push_str(raw);
        // `@buffer.scan(/.*\n?/)`: the lines with their newlines, and an
        // empty match at the end; a blank last piece is dropped and the
        // last of the rest kept back as the partial line.
        let mut lines: Vec<String> = Vec::new();
        let mut rest = self.buffer.as_str();
        while !rest.is_empty() {
            match rest.find('\n') {
                Some(i) => {
                    lines.push(rest[..=i].to_string());
                    rest = &rest[i + 1..];
                }
                None => {
                    lines.push(rest.to_string());
                    rest = "";
                }
            }
        }
        // The scan's final empty match is blank, so it is the one popped.
        self.buffer = lines.pop().unwrap_or_default();
        let mut out = Vec::new();
        for line in &lines {
            // `.` stops at a newline, and `$` matches before it.
            let line = line.strip_suffix('\n').unwrap_or(line);
            if let Some(m) = self.regex().captures(line) {
                out.push(parse(&m[1])?);
            }
        }
        if !crate::ruby::is_blank(&self.buffer)
            && let Some(m) = self.regex().captures(self.buffer.trim_end_matches('\n'))
            && let Ok(v) = serde_json::from_str::<Value>(&m[1])
        {
            out.push(v);
            self.buffer.clear();
        }
        Ok(out)
    }
}

fn parse(s: &str) -> Result<Value, ParseError> {
    serde_json::from_str(s).map_err(|e| ParseError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lines_as_they_complete() {
        let mut d = JsonStreamDecoder::default();
        assert!(d.push("data: {\"a\":").unwrap().is_empty());
        let got = d.push("1}\n\ndata: {\"b\":2}\n").unwrap();
        assert_eq!(
            got,
            vec![serde_json::json!({"a": 1}), serde_json::json!({"b": 2})]
        );
        assert!(d.push("data: [DONE]\n").unwrap().is_empty());
    }

    #[test]
    fn a_complete_last_line_without_newline_is_parsed() {
        let mut d = JsonStreamDecoder::default();
        let got = d.push("event: x\ndata: {\"c\":3}").unwrap();
        assert_eq!(got, vec![serde_json::json!({"c": 3})]);
    }
}
