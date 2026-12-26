//! The smarter_json gem's `SmarterJSON.process_one` (1.2.6) with its
//! default options: JSON as people and models write it. Comments, single,
//! curly and triple quotes, unquoted keys and strings, loose commas,
//! Python's literals, a root object without braces, and JSON inside prose
//! or code fences.
//!
//! NaN and the infinities, which a JSON value here cannot hold, are nil,
//! and a decimal the gem keeps as a BigDecimal is a float.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

/// `SmarterJSON::ParseError`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError;

type Parsed<T> = Result<T, ParseError>;

/// The first document, None when there is none.
pub fn process_one(input: &str) -> Parsed<Option<Value>> {
    Ok(process(input)?.into_iter().next())
}

/// `Recovery.process_string`: the documents; when the text is no JSON,
/// those of the bracketed pieces of it that are.
fn process(input: &str) -> Parsed<Vec<Value>> {
    // "JSON: {...}" would read as an object keyed by the label.
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\A[[:space:]]*(?:JSON|Final answer)[[:space:]]*:").expect("label")
    });
    if LABEL.is_match(input) {
        let documents = payloads(input);
        if !documents.is_empty() {
            return Ok(documents);
        }
    }
    Parser::new(input).parse().or_else(|e| {
        let documents = payloads(input);
        if documents.is_empty() {
            Err(e)
        } else {
            Ok(documents)
        }
    })
}

/// `extract_payloads`, already parsed.
fn payloads(input: &str) -> Vec<Value> {
    candidate_ranges(input.as_bytes())
        .into_iter()
        .filter_map(|(start, end)| Parser::new(input.get(start..end)?).parse().ok())
        .flatten()
        .collect()
}

/// `candidate_ranges`: the balanced `{...}` and `[...]` outside strings
/// and comments.
fn candidate_ranges(input: &[u8]) -> Vec<(usize, usize)> {
    #[derive(PartialEq)]
    enum Mode {
        Plain,
        Quote(u8),
        Triple,
        Line,
        Block,
    }
    let mut ranges = Vec::new();
    let mut stack = Vec::new();
    let mut start = None;
    let mut mode = Mode::Plain;
    let mut i = 0;
    while i < input.len() {
        let b = input[i];
        let rest = &input[i..];
        match mode {
            Mode::Quote(quote) => {
                if b == b'\\' {
                    i += 1;
                } else if b == quote {
                    mode = Mode::Plain;
                }
            }
            Mode::Triple => {
                if rest.starts_with(b"'''") {
                    mode = Mode::Plain;
                    i += 2;
                }
            }
            Mode::Line => {
                if matches!(b, b'\n' | b'\r') {
                    mode = Mode::Plain;
                }
            }
            Mode::Block => {
                if rest.starts_with(b"*/") {
                    mode = Mode::Plain;
                    i += 1;
                }
            }
            Mode::Plain => match b {
                _ if rest.starts_with(b"//") => {
                    mode = Mode::Line;
                    i += 1;
                }
                _ if rest.starts_with(b"/*") => {
                    mode = Mode::Block;
                    i += 1;
                }
                b'#' => mode = Mode::Line,
                _ if rest.starts_with(b"'''") => {
                    mode = Mode::Triple;
                    i += 2;
                }
                b'"' | b'\'' => mode = Mode::Quote(b),
                b'{' | b'[' => {
                    if stack.is_empty() {
                        start = Some(i);
                    }
                    stack.push(b);
                }
                b'}' | b']' => {
                    let opening = if b == b'}' { b'{' } else { b'[' };
                    if stack.last() == Some(&opening) {
                        stack.pop();
                    }
                    if stack.is_empty()
                        && let Some(from) = start.take()
                    {
                        ranges.push((from, i + 1));
                    }
                }
                _ => {}
            },
        }
        i += 1;
    }
    ranges
}

/// An open container.
enum Frame {
    /// With the key its next value goes to.
    Object(Map<String, Value>, String),
    Array(Vec<Value>),
}

struct Parser<'a> {
    text: &'a str,
    input: &'a [u8],
    pos: usize,
}

fn key_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || matches!(b, b'_' | b'$')
}

fn key_continue(b: u8) -> bool {
    key_start(b) || b.is_ascii_digit() || b == b'-'
}

fn number_part(b: u8) -> bool {
    b.is_ascii_digit() || b == b'_'
}

fn ascii_space(b: u8) -> bool {
    b == b' ' || (b'\t'..=b'\r').contains(&b)
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Parser<'a> {
        Parser {
            text,
            input: text.as_bytes(),
            pos: if text.starts_with('\u{feff}') { 3 } else { 0 },
        }
    }

    fn at(&self, offset: usize) -> Option<u8> {
        self.input.get(self.pos + offset).copied()
    }

    fn byte(&self) -> Option<u8> {
        self.at(0)
    }

    fn starts_with(&self, bytes: &[u8]) -> bool {
        self.input[self.pos.min(self.input.len())..].starts_with(bytes)
    }

    fn slice(&self, from: usize, to: usize) -> String {
        String::from_utf8_lossy(&self.input[from..to]).into_owned()
    }

    fn skip_while(&mut self, test: impl Fn(u8) -> bool) {
        while self.byte().is_some_and(&test) {
            self.pos += 1;
        }
    }

    fn parse(&mut self) -> Parsed<Vec<Value>> {
        let mut documents = Vec::new();
        loop {
            // `skip_document_separators`
            self.skip_space_and_comments()?;
            while matches!(self.byte(), Some(b',' | 0x1E)) {
                self.pos += 1;
                self.skip_space_and_comments()?;
            }
            if self.byte().is_none() {
                return Ok(documents);
            }
            let value = self.document()?;
            if !matches!(value, Value::String(_) | Value::Object(_) | Value::Array(_)) {
                self.scalar_boundary()?;
            }
            documents.push(value);
        }
    }

    /// `enforce_scalar_boundary`
    fn scalar_boundary(&mut self) -> Parsed<()> {
        while let Some(b) = self.byte() {
            if matches!(b, b' ' | b'\t' | 0x0B | 0x0C) {
                self.pos += 1;
            } else {
                match self.wide_space(self.pos) {
                    0 => break,
                    n => self.pos += n,
                }
            }
        }
        match self.byte() {
            None | Some(b'\n' | b'\r' | b',' | 0x1E | b'#') => Ok(()),
            Some(b'/') if matches!(self.at(1), Some(b'/' | b'*')) => Ok(()),
            _ => Err(ParseError),
        }
    }

    /// `parse_iter`
    fn document(&mut self) -> Parsed<Value> {
        let implicit_root = self.implicit_root_ahead();
        let mut stack = Vec::new();
        if implicit_root {
            stack.push(Frame::Object(Map::new(), String::new()));
        } else {
            match self.byte() {
                Some(b'{' | b'[') => self.open(&mut stack),
                _ => return self.top_level_scalar(),
            }
        }
        loop {
            self.skip_space_and_comments()?;
            let depth = stack.len();
            let Some(frame) = stack.last_mut() else {
                return Err(ParseError);
            };
            let closed = match (frame, self.byte()) {
                (_, Some(b',')) => {
                    self.pos += 1;
                    false
                }
                (Frame::Object(..), Some(b'}')) | (Frame::Array(_), Some(b']')) => {
                    self.pos += 1;
                    true
                }
                (Frame::Object(..), None) if implicit_root && depth == 1 => true,
                (_, None) | (Frame::Object(..), Some(b']')) | (Frame::Array(_), Some(b'}')) => {
                    return Err(ParseError);
                }
                (Frame::Object(map, key), Some(_)) => {
                    let name = self.object_key()?;
                    self.skip_space_and_comments()?;
                    if self.byte() != Some(b':') {
                        return Err(ParseError);
                    }
                    self.pos += 1;
                    self.skip_space_and_comments()?;
                    match self.byte() {
                        Some(b'{' | b'[') => {
                            // Its place is where it opened.
                            map.insert(name.clone(), Value::Null);
                            *key = name;
                            self.open(&mut stack);
                        }
                        Some(b'}' | b',') => {
                            map.insert(name, Value::Null);
                        }
                        _ => {
                            let value = self.member_value()?;
                            map.insert(name, value);
                        }
                    }
                    false
                }
                (Frame::Array(_), Some(b'{' | b'[')) => {
                    self.open(&mut stack);
                    false
                }
                (Frame::Array(items), Some(_)) => {
                    items.push(self.member_value()?);
                    false
                }
            };
            if closed {
                let value = match stack.pop() {
                    Some(Frame::Object(map, _)) => Value::Object(map),
                    Some(Frame::Array(items)) => Value::Array(items),
                    None => return Err(ParseError),
                };
                match stack.last_mut() {
                    None => return Ok(value),
                    Some(Frame::Object(map, key)) => {
                        map.insert(std::mem::take(key), value);
                    }
                    Some(Frame::Array(items)) => items.push(value),
                }
            }
        }
    }

    fn open(&mut self, stack: &mut Vec<Frame>) {
        stack.push(if self.byte() == Some(b'{') {
            Frame::Object(Map::new(), String::new())
        } else {
            Frame::Array(Vec::new())
        });
        self.pos += 1;
    }

    fn implicit_root_ahead(&mut self) -> bool {
        if !self.byte().is_some_and(key_start) {
            return false;
        }
        let saved = self.pos;
        self.skip_while(key_continue);
        self.skip_space();
        let found = self.byte() == Some(b':');
        self.pos = saved;
        found
    }

    fn skip_space(&mut self) {
        while let Some(b) = self.byte() {
            if ascii_space(b) {
                self.pos += 1;
            } else {
                match self.wide_space(self.pos) {
                    0 => break,
                    n => self.pos += n,
                }
            }
        }
    }

    /// `multibyte_ws_len`: the length of the non-ASCII space at `pos`, 0
    /// for none.
    fn wide_space(&self, pos: usize) -> usize {
        let is_space = |c: &char| {
            matches!(
                c,
                '\u{85}' | '\u{a0}' | '\u{1680}' | '\u{2000}'
                    ..='\u{200a}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | '\u{202f}'
                        | '\u{205f}'
                        | '\u{3000}'
                        | '\u{feff}'
            )
        };
        self.text
            .get(pos..)
            .and_then(|t| t.chars().next())
            .filter(is_space)
            .map_or(0, char::len_utf8)
    }

    /// Comments start only after a space or at the very start.
    fn skip_space_and_comments(&mut self) -> Parsed<()> {
        loop {
            self.skip_space();
            let block = self.starts_with(b"/*");
            if !(block || self.starts_with(b"//") || self.byte() == Some(b'#'))
                || !self.after_space()
            {
                return Ok(());
            }
            if block {
                self.pos += 2;
                while !self.starts_with(b"*/") {
                    if self.byte().is_none() {
                        return Err(ParseError);
                    }
                    self.pos += 1;
                }
                self.pos += 2;
            } else {
                self.skip_while(|b| !matches!(b, b'\n' | b'\r'));
            }
        }
    }

    fn after_space(&self) -> bool {
        match self.text.get(..self.pos).and_then(|t| t.chars().last()) {
            None => true,
            Some(c) if c.is_ascii() => ascii_space(c as u8),
            Some(c) => self.wide_space(self.pos - c.len_utf8()) > 0,
        }
    }

    /// `parse_value`: no bare words at the top level.
    fn top_level_scalar(&mut self) -> Parsed<Value> {
        let Some(b) = self.byte() else {
            return Err(ParseError);
        };
        if let Some(text) = self.quoted()? {
            return Ok(json!(text));
        }
        let (word, value) = match b {
            b'-' | b'+' | b'.' | b'0'..=b'9' | b'I' => return self.number(),
            b'N' => match self.at(1) {
                Some(b'a') => return self.number(),
                Some(b'u') => ("Null", Value::Null),
                Some(b'U') => ("NULL", Value::Null),
                _ => ("None", Value::Null),
            },
            b't' => ("true", json!(true)),
            b'f' => ("false", json!(false)),
            b'n' => ("null", Value::Null),
            b'u' => ("undefined", Value::Null),
            b'T' => ("True", json!(true)),
            b'F' => ("False", json!(false)),
            _ => return Err(ParseError),
        };
        self.word(word)?;
        Ok(value)
    }

    fn word(&mut self, word: &str) -> Parsed<()> {
        if !self.starts_with(word.as_bytes()) {
            return Err(ParseError);
        }
        self.pos += word.len();
        Ok(())
    }

    /// `parse_member_value`
    fn member_value(&mut self) -> Parsed<Value> {
        if let Some(text) = self.quoted()? {
            return Ok(json!(text));
        }
        // `scan_quoteless_run`
        let start = self.pos;
        let mut end = start;
        let mut after_space = false;
        while let Some(b) = self.byte() {
            if matches!(b, b',' | b'{' | b'}' | b'[' | b']' | b'\n' | b'\r')
                || after_space
                    && (b == b'#' || b == b'/' && matches!(self.at(1), Some(b'/' | b'*')))
            {
                break;
            }
            let wide = self.wide_space(self.pos);
            after_space = wide > 0 || ascii_space(b);
            self.pos += wide.max(1);
            if !after_space {
                end = self.pos;
            }
        }
        if self.pos == start {
            return Err(ParseError);
        }
        Ok(classify(&self.slice(start, end)))
    }

    /// A string in any of the quotes, none when no quote opens here.
    fn quoted(&mut self) -> Parsed<Option<String>> {
        match self.byte() {
            Some(b'\'') if self.starts_with(b"'''") => self.triple_quoted().map(Some),
            Some(quote @ (b'"' | b'\'')) => self.string(quote).map(Some),
            Some(0xE2) => self.curly_quoted(),
            _ => Ok(None),
        }
    }

    fn object_key(&mut self) -> Parsed<String> {
        match self.byte() {
            // A key has no triple quotes: `'''` is an empty one.
            Some(quote @ (b'"' | b'\'')) => return self.string(quote),
            Some(0xE2) => {
                if let Some(key) = self.curly_quoted()? {
                    return Ok(key);
                }
            }
            _ => {}
        }
        if !self.byte().is_some_and(key_start) {
            return Err(ParseError);
        }
        let start = self.pos;
        self.skip_while(key_continue);
        Ok(self.slice(start, self.pos))
    }

    /// `parse_smart_string`: either curly quote of a kind closes it, and
    /// nothing in it is an escape.
    fn curly_quoted(&mut self) -> Parsed<Option<String>> {
        let rest = &self.text[self.pos..];
        let quotes = match rest.chars().next() {
            Some('\u{201c}' | '\u{201d}') => ['\u{201c}', '\u{201d}'],
            Some('\u{2018}' | '\u{2019}') => ['\u{2018}', '\u{2019}'],
            _ => return Ok(None),
        };
        let body = &rest[3..];
        let end = body.find(quotes).ok_or(ParseError)?;
        self.pos += 3 + end + 3;
        Ok(Some(body[..end].to_string()))
    }

    /// `parse_triple_quoted`: the opening quotes' column stripped from
    /// each line, and the lines the quotes stand on.
    fn triple_quoted(&mut self) -> Parsed<String> {
        let line_start = self.input[..self.pos]
            .iter()
            .rposition(|b| matches!(b, b'\n' | b'\r'))
            .map_or(0, |at| at + 1);
        let indent = self.pos - line_start;
        let body = &self.text[self.pos + 3..];
        let end = body.find("'''").ok_or(ParseError)?;
        self.pos += 3 + end + 3;
        let text = body[..end].replace("\r\n", "\n").replace('\r', "\n");
        let mut lines: Vec<&str> = Vec::new();
        for (i, line) in text.split('\n').enumerate() {
            if i == 0 {
                if !text.starts_with('\n') && !text.is_empty() {
                    lines.push(line);
                }
                continue;
            }
            let space = line
                .bytes()
                .take(indent)
                .take_while(|b| matches!(b, b' ' | b'\t'))
                .count();
            lines.push(&line[space..]);
        }
        if lines
            .last()
            .is_some_and(|l| l.bytes().all(|b| matches!(b, b' ' | b'\t')))
        {
            lines.pop();
        }
        Ok(lines.join("\n"))
    }

    /// `parse_string`
    fn string(&mut self, quote: u8) -> Parsed<String> {
        self.pos += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            let b = self.byte().ok_or(ParseError)?;
            self.pos += 1;
            if b == quote {
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if b != b'\\' {
                out.push(b);
                continue;
            }
            let escape = self.byte().ok_or(ParseError)?;
            self.pos += 1;
            match escape {
                b'b' => out.push(8),
                b'f' => out.push(12),
                b'n' => out.push(b'\n'),
                b'r' => out.push(b'\r'),
                b't' => out.push(b'\t'),
                b'v' => out.push(11),
                b'0' => {
                    if self.byte().is_some_and(|b| b.is_ascii_digit()) {
                        return Err(ParseError);
                    }
                    out.push(0);
                }
                // A line continued.
                b'\n' => {}
                b'\r' => {
                    if self.byte() == Some(b'\n') {
                        self.pos += 1;
                    }
                }
                b'u' => {
                    let mut code = self.hex(4)?;
                    if (0xD800..=0xDBFF).contains(&code) {
                        self.word("\\u")?;
                        let low = self.hex(4)?;
                        if !(0xDC00..=0xDFFF).contains(&low) {
                            return Err(ParseError);
                        }
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    }
                    push_char(&mut out, code);
                }
                b'x' => {
                    let code = self.hex(2)?;
                    push_char(&mut out, code);
                }
                // Any other character stands for itself.
                other => out.push(other),
            }
        }
    }

    fn hex(&mut self, digits: usize) -> Parsed<u32> {
        let hex = self
            .input
            .get(self.pos..self.pos + digits)
            .filter(|h| h.iter().all(u8::is_ascii_hexdigit))
            .and_then(|h| std::str::from_utf8(h).ok())
            .ok_or(ParseError)?;
        self.pos += digits;
        u32::from_str_radix(hex, 16).map_err(|_| ParseError)
    }

    /// `parse_number`, at the top level.
    fn number(&mut self) -> Parsed<Value> {
        let start = self.pos;
        let signed = matches!(self.byte(), Some(b'-' | b'+'));
        self.pos += usize::from(signed);
        if self.byte() == Some(b'I') {
            self.word("Infinity")?;
            return Ok(Value::Null);
        }
        if self.byte() == Some(b'N') {
            self.word("NaN")?;
            return Ok(Value::Null);
        }
        let digits = self.pos;
        if self.byte() == Some(b'0') && matches!(self.at(1), Some(b'x' | b'X')) {
            self.pos += 2;
            let from = self.pos;
            self.skip_while(|b| b.is_ascii_hexdigit() || b == b'_');
            if self.pos == from {
                return Err(ParseError);
            }
            return Ok(hex_value(&self.slice(start, self.pos)));
        }
        if !matches!(self.byte(), Some(b'0'..=b'9' | b'.')) {
            return Err(ParseError);
        }
        self.skip_while(number_part);
        let whole = self.slice(digits, self.pos).replace('_', "");
        let mut float = false;
        if self.byte() == Some(b'.') {
            float = true;
            self.pos += 1;
            self.skip_while(number_part);
        }
        if matches!(self.byte(), Some(b'e' | b'E')) {
            float = true;
            self.pos += 1;
            if matches!(self.byte(), Some(b'-' | b'+')) {
                self.pos += 1;
            }
            if !self.byte().is_some_and(|b| b.is_ascii_digit()) {
                return Err(ParseError);
            }
            self.skip_while(number_part);
        }
        if whole.len() > 1 && whole.starts_with('0') && !signed && !float {
            return Err(ParseError);
        }
        Ok(decimal(&self.slice(start, self.pos)))
    }
}

fn push_char(out: &mut Vec<u8>, code: u32) {
    let c = char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER);
    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
}

/// `classify_quoteless`: a literal, a number, else the text.
fn classify(text: &str) -> Value {
    static HEX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[-+]?0[xX][0-9a-fA-F_]+\z").expect("hex"));
    static DECIMAL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"\A[-+]?(?:[0-9][0-9_]*(?:\.[0-9_]*)?|\.[0-9_]*[0-9][0-9_]*)(?:[eE][-+]?[0-9_]+)?\z",
        )
        .expect("decimal")
    });
    match text {
        "true" | "True" => return json!(true),
        "false" | "False" => return json!(false),
        "null" | "Null" | "NULL" | "None" | "undefined" | "NaN" | "Infinity" | "+Infinity"
        | "-Infinity" => return Value::Null,
        _ => {}
    }
    if HEX.is_match(text) {
        return hex_value(text);
    }
    if !DECIMAL.is_match(text) {
        return json!(text);
    }
    let plain = text.replace('_', "");
    // A zip code or an account number, not a number.
    if plain.len() > 1 && plain.starts_with('0') && !plain.contains(['.', 'e', 'E']) {
        return json!(text);
    }
    decimal(text)
}

/// `[+-]0x...`
fn hex_value(text: &str) -> Value {
    let plain = text.replace('_', "");
    let negative = plain.starts_with('-');
    let digits = &plain.trim_start_matches(['-', '+'])[2..];
    if digits.is_empty() {
        return json!(0);
    }
    match i64::from_str_radix(digits, 16) {
        Ok(i) => json!(if negative { -i } else { i }),
        Err(_) => {
            let value = digits.bytes().fold(0.0, |sum, d| {
                sum * 16.0 + f64::from((d as char).to_digit(16).unwrap_or(0))
            });
            json!(if negative { -value } else { value })
        }
    }
}

/// A decimal number as Ruby's `to_i` and `to_f` read it.
fn decimal(text: &str) -> Value {
    let plain = text.replace('_', "");
    if !plain.contains(['.', 'e', 'E'])
        && let Ok(i) = plain.parse::<i64>()
    {
        return json!(i);
    }
    if let Ok(u) = plain.parse::<u64>() {
        return json!(u);
    }
    // "1e_" leaves an exponent without digits, which `to_f` passes over.
    let plain = plain.trim_end_matches(['e', 'E', '+', '-']);
    json!(plain.parse::<f64>().unwrap_or_default())
}
