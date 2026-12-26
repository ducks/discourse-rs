//! The json_completer gem's `JsonCompleter#parse` (1.2.0): JSON that is
//! still arriving, read as far as it goes (open strings, numbers and
//! containers as they stand, a key or element without its value as nil),
//! and strict about what did arrive. With it
//! `DiscourseAi::Utils::JsonControlCharacterEscaper`.
//!
//! The gem is given the whole text each time and goes on from where it
//! was; this one is given what is new.

use serde_json::{Map, Value, json};

/// `JsonCompleter::ParseError`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObjectMode {
    KeyOrEnd,
    KeyInProgress,
    AfterKey,
    Value,
    AfterValue,
}

/// An open container, with what it holds so far.
#[derive(Debug)]
enum Context {
    Object {
        map: Map<String, Value>,
        mode: ObjectMode,
        key: String,
    },
    Array {
        items: Vec<Value>,
        /// An element came and no comma after it.
        after_value: bool,
        /// A comma came and no element after it.
        provisional: bool,
    },
}

#[derive(Debug, Default)]
struct StringToken {
    text: String,
    escaped: bool,
    unicode_digits: Option<String>,
    high_surrogate: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberPhase {
    Start,
    Sign,
    Zero,
    Int,
    FracStart,
    Frac,
    ExpStart,
    ExpSign,
    Exp,
}

#[derive(Debug)]
enum Token {
    Key(StringToken),
    String(StringToken),
    Number(String, NumberPhase),
    Keyword(&'static str, usize),
}

#[derive(Debug, Default)]
pub struct JsonCompleter {
    /// The whole value, once closed.
    root: Option<Value>,
    /// A value started: at the top level there is only one.
    started: bool,
    stack: Vec<Context>,
    token: Option<Token>,
}

impl JsonCompleter {
    /// `JsonCompleter.parse(partial_json)`
    pub fn parse(text: &str) -> Result<Value, ParseError> {
        let mut completer = JsonCompleter::default();
        completer.push(text)?;
        Ok(completer.value())
    }

    /// Reads on. After an error the text is not JSON, whatever follows.
    pub fn push(&mut self, text: &str) -> Result<(), ParseError> {
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if self.token.is_some() {
                i = self.continue_token(text, i)?;
                continue;
            }
            let byte = bytes[i];
            i += 1;
            if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
                continue;
            }
            if self.started && self.stack.is_empty() {
                return Err(ParseError);
            }
            match byte {
                b'"' => {
                    if let Some(Context::Object { mode, .. }) = self.stack.last_mut()
                        && *mode == ObjectMode::KeyOrEnd
                    {
                        *mode = ObjectMode::KeyInProgress;
                        self.token = Some(Token::Key(StringToken::default()));
                    } else {
                        self.start_value()?;
                        self.token = Some(Token::String(StringToken::default()));
                    }
                }
                b',' => self.comma()?,
                b':' => match self.stack.last_mut() {
                    Some(Context::Object { mode, .. }) if *mode == ObjectMode::AfterKey => {
                        *mode = ObjectMode::Value;
                    }
                    _ => return Err(ParseError),
                },
                b'-' | b'0'..=b'9' => {
                    self.start_value()?;
                    let mut raw = String::new();
                    let mut phase = NumberPhase::Start;
                    append_number(&mut raw, &mut phase, byte)?;
                    self.token = Some(Token::Number(raw, phase));
                }
                b't' | b'f' | b'n' => {
                    self.start_value()?;
                    let target = match byte {
                        b't' => "true",
                        b'f' => "false",
                        _ => "null",
                    };
                    self.token = Some(Token::Keyword(target, 1));
                }
                b'{' => {
                    self.start_value()?;
                    self.stack.push(Context::Object {
                        map: Map::new(),
                        mode: ObjectMode::KeyOrEnd,
                        key: String::new(),
                    });
                }
                b'[' => {
                    self.start_value()?;
                    self.stack.push(Context::Array {
                        items: Vec::new(),
                        after_value: false,
                        provisional: false,
                    });
                }
                b'}' => match self.stack.pop() {
                    Some(Context::Object {
                        map,
                        mode: ObjectMode::KeyOrEnd | ObjectMode::AfterValue,
                        ..
                    }) => {
                        self.finish_value(Value::Object(map));
                    }
                    _ => return Err(ParseError),
                },
                b']' => match self.stack.pop() {
                    Some(Context::Array {
                        items,
                        provisional: false,
                        ..
                    }) => self.finish_value(Value::Array(items)),
                    _ => return Err(ParseError),
                },
                _ => return Err(ParseError),
            }
        }
        Ok(())
    }

    /// The value as it stands, nil when none started.
    pub fn value(&self) -> Value {
        // The innermost piece first, then each open container around it.
        let mut inner = match &self.token {
            Some(Token::Key(key)) => Some((Some(key.text.as_str()), Value::Null)),
            Some(Token::String(s)) => Some((None, json!(s.text))),
            Some(Token::Number(raw, phase)) => Some((None, number(raw, *phase))),
            Some(Token::Keyword(target, _)) => Some((None, keyword(target))),
            None => None,
        };
        for context in self.stack.iter().rev() {
            let value = match context {
                Context::Object { map, mode, key } => {
                    let mut map = map.clone();
                    if let Some((partial_key, value)) = inner {
                        map.insert(partial_key.unwrap_or(key).to_string(), value);
                    } else if matches!(mode, ObjectMode::AfterKey | ObjectMode::Value) {
                        map.insert(key.clone(), Value::Null);
                    }
                    Value::Object(map)
                }
                Context::Array {
                    items, provisional, ..
                } => {
                    let mut items = items.clone();
                    if let Some((_, value)) = inner {
                        items.push(value);
                    } else if *provisional {
                        items.push(Value::Null);
                    }
                    Value::Array(items)
                }
            };
            inner = Some((None, value));
        }
        match inner {
            Some((_, value)) => value,
            None => self.root.clone().unwrap_or(Value::Null),
        }
    }

    /// `parse_value_slot!`: a value may start here.
    fn start_value(&mut self) -> Result<(), ParseError> {
        match self.stack.last_mut() {
            None if self.started => return Err(ParseError),
            None => self.started = true,
            Some(Context::Object { mode, .. }) => {
                if *mode != ObjectMode::Value {
                    return Err(ParseError);
                }
                *mode = ObjectMode::AfterValue;
            }
            Some(Context::Array {
                after_value,
                provisional,
                ..
            }) => {
                if *after_value {
                    return Err(ParseError);
                }
                *after_value = true;
                *provisional = false;
            }
        }
        Ok(())
    }

    fn finish_value(&mut self, value: Value) {
        match self.stack.last_mut() {
            None => self.root = Some(value),
            Some(Context::Object { map, key, .. }) => {
                map.insert(key.clone(), value);
            }
            Some(Context::Array { items, .. }) => items.push(value),
        }
    }

    fn comma(&mut self) -> Result<(), ParseError> {
        match self.stack.last_mut() {
            Some(Context::Object { mode, .. }) if *mode == ObjectMode::AfterValue => {
                *mode = ObjectMode::KeyOrEnd;
            }
            Some(Context::Array {
                after_value: after_value @ true,
                provisional,
                ..
            }) => {
                *after_value = false;
                *provisional = true;
            }
            _ => return Err(ParseError),
        }
        Ok(())
    }

    fn continue_token(&mut self, text: &str, mut i: usize) -> Result<usize, ParseError> {
        let bytes = text.as_bytes();
        let done = match self.token.as_mut() {
            None => return Ok(i),
            Some(Token::Key(s) | Token::String(s)) => {
                let (next, done) = s.scan(text, i)?;
                i = next;
                done
            }
            Some(Token::Number(raw, phase)) => {
                while i < bytes.len() && append_number(raw, phase, bytes[i])? {
                    i += 1;
                }
                i < bytes.len()
            }
            Some(Token::Keyword(target, matched)) => {
                while i < bytes.len()
                    && *matched < target.len()
                    && bytes[i] | 0x20 == target.as_bytes()[*matched]
                {
                    *matched += 1;
                    i += 1;
                }
                if *matched < target.len() && i < bytes.len() {
                    return Err(ParseError);
                }
                *matched == target.len()
            }
        };
        if done {
            match self.token.take() {
                Some(Token::Key(s)) => {
                    if let Some(Context::Object { mode, key, .. }) = self.stack.last_mut() {
                        *mode = ObjectMode::AfterKey;
                        *key = s.text;
                    }
                }
                Some(Token::String(s)) => self.finish_value(json!(s.text)),
                Some(Token::Number(raw, phase)) => self.finish_value(number(&raw, phase)),
                Some(Token::Keyword(target, _)) => self.finish_value(keyword(target)),
                None => {}
            }
        }
        Ok(i)
    }
}

impl StringToken {
    /// `Scanners.scan_string`: where it stopped, and whether the string
    /// closed.
    fn scan(&mut self, text: &str, mut i: usize) -> Result<(usize, bool), ParseError> {
        let bytes = text.as_bytes();
        let mut segment = i;
        while i < bytes.len() {
            let byte = bytes[i];
            if let Some(digits) = &mut self.unicode_digits {
                if !byte.is_ascii_hexdigit() {
                    return Err(ParseError);
                }
                digits.push(byte as char);
                i += 1;
                segment = i;
                if digits.len() == 4 {
                    let code = u32::from_str_radix(digits, 16).map_err(|_| ParseError)?;
                    self.unicode_digits = None;
                    self.escaped = false;
                    self.unicode(code)?;
                }
                continue;
            }
            if self.escaped {
                if self.high_surrogate.is_some() && byte != b'u' {
                    return Err(ParseError);
                }
                let c = match byte {
                    b'u' => {
                        self.unicode_digits = Some(String::new());
                        i += 1;
                        segment = i;
                        continue;
                    }
                    b'"' | b'\\' | b'/' => byte as char,
                    b'b' => '\u{8}',
                    b'f' => '\u{c}',
                    b'n' => '\n',
                    b'r' => '\r',
                    b't' => '\t',
                    _ => return Err(ParseError),
                };
                self.text.push(c);
                self.escaped = false;
                i += 1;
                segment = i;
                continue;
            }
            if self.high_surrogate.is_some() && byte != b'\\' {
                return Err(ParseError);
            }
            match byte {
                b'"' => {
                    self.text.push_str(&text[segment..i]);
                    return Ok((i + 1, true));
                }
                b'\\' => {
                    self.text.push_str(&text[segment..i]);
                    self.escaped = true;
                    i += 1;
                    segment = i;
                }
                0..0x20 => return Err(ParseError),
                _ => i += 1,
            }
        }
        self.text.push_str(&text[segment..i]);
        Ok((i, false))
    }

    /// `finish_unicode_escape!`
    fn unicode(&mut self, code: u32) -> Result<(), ParseError> {
        let low = (0xDC00..=0xDFFF).contains(&code);
        let code = match self.high_surrogate.take() {
            Some(high) if low => 0x10000 + ((high - 0xD800) << 10) + (code - 0xDC00),
            None if (0xD800..=0xDBFF).contains(&code) => {
                self.high_surrogate = Some(code);
                return Ok(());
            }
            None if !low => code,
            _ => return Err(ParseError),
        };
        self.text.push(char::from_u32(code).ok_or(ParseError)?);
        Ok(())
    }
}

/// `NumberToken#append_byte`: whether the byte belongs to the number. A
/// digit after a leading zero is no number at all.
fn append_number(raw: &mut String, phase: &mut NumberPhase, byte: u8) -> Result<bool, ParseError> {
    use NumberPhase::*;
    let digit = byte.is_ascii_digit();
    let exponent = matches!(byte, b'e' | b'E');
    let next = match *phase {
        Start if byte == b'-' => Sign,
        Start | Sign if byte == b'0' => Zero,
        Start | Sign if digit => Int,
        Sign | Zero | Int if byte == b'.' => FracStart,
        Zero if digit => return Err(ParseError),
        Int if digit => Int,
        Zero | Int | Frac if exponent => ExpStart,
        FracStart | Frac if digit => Frac,
        ExpStart if matches!(byte, b'+' | b'-') => ExpSign,
        ExpStart | ExpSign | Exp if digit => Exp,
        _ => return Ok(false),
    };
    raw.push(byte as char);
    *phase = next;
    Ok(true)
}

/// `NumberToken#parsed_value`, an unfinished one completed with a zero.
fn number(raw: &str, phase: NumberPhase) -> Value {
    let literal = match phase {
        NumberPhase::Sign => "0".to_string(),
        NumberPhase::FracStart | NumberPhase::ExpStart | NumberPhase::ExpSign => {
            // "-." is -0.0, "1." 1.0, "1e" 1e0.
            format!("{raw}0").replace("-.", "-0.")
        }
        _ => raw.replace("-.", "-0."),
    };
    if !literal.contains(['.', 'e', 'E'])
        && let Ok(i) = literal.parse::<i64>()
    {
        return json!(i);
    }
    if let Ok(u) = literal.parse::<u64>() {
        return json!(u);
    }
    json!(literal.parse::<f64>().unwrap_or_default())
}

fn keyword(target: &str) -> Value {
    match target {
        "true" => json!(true),
        "false" => json!(false),
        _ => Value::Null,
    }
}

/// `JsonControlCharacterEscaper`: control characters some providers leave
/// bare inside strings, escaped; those between values stay.
#[derive(Debug, Default)]
pub struct ControlCharacterEscaper {
    inside_string: bool,
    escaping: bool,
}

impl ControlCharacterEscaper {
    pub fn escape(&mut self, json: &str) -> String {
        let mut out = String::with_capacity(json.len());
        for c in json.chars() {
            if !self.inside_string {
                self.inside_string = c == '"';
                out.push(c);
            } else if (c as u32) < 0x20 {
                out.push_str(&format!("\\u{:04x}", c as u32));
                self.escaping = false;
            } else {
                out.push(c);
                if self.escaping {
                    self.escaping = false;
                } else if c == '\\' {
                    self.escaping = true;
                } else if c == '"' {
                    self.inside_string = false;
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_came_so_far() {
        for (text, value) in [
            ("", json!(null)),
            (" ", json!(null)),
            ("{", json!({})),
            (r#"{"a"#, json!({"a": null})),
            (r#"{"a""#, json!({"a": null})),
            (r#"{"a":"#, json!({"a": null})),
            (r#"{"a":"x\"#, json!({"a": "x"})),
            (r#"{"a":"x\u00e"#, json!({"a": "x"})),
            (r#"{"a":"\ud83d\ude0a""#, json!({"a": "\u{1f60a}"})),
            (r#"{"a":1,"#, json!({"a": 1})),
            (r#"{"a":1,}"#, json!({"a": 1})),
            (r#"[1,"#, json!([1, null])),
            (r#"[1,[2,{"b":tr"#, json!([1, [2, {"b": true}]])),
            ("-", json!(0)),
            ("1.", json!(1.0)),
            ("12e", json!(12.0)),
            ("nu", json!(null)),
        ] {
            assert_eq!(JsonCompleter::parse(text), Ok(value), "{text}");
        }
    }

    #[test]
    fn refuses_what_is_not_json() {
        for text in [
            "I",
            "{]",
            "[1,]",
            "[,",
            "[1 2",
            "{} x",
            "{a",
            r#"{"a" 1"#,
            "01",
            "trx",
            "\"\n",
            r#""\x"#,
            r#""\ud83dx"#,
            r#"{"a"}"#,
            r#"{"a":}"#,
        ] {
            assert_eq!(JsonCompleter::parse(text), Err(ParseError), "{text}");
        }
    }

    #[test]
    fn pieces_read_as_the_whole_does() {
        let text = r#"{"a":[1.5,-20,true,null,{"b\n":"é\u00e9 \"q\""}],"c":{},"d":"end"}"#;
        let mut c = JsonCompleter::default();
        for (i, ch) in text.char_indices() {
            c.push(&ch.to_string()).unwrap();
            let end = i + ch.len_utf8();
            assert_eq!(Ok(c.value()), JsonCompleter::parse(&text[..end]));
        }
        assert_eq!(c.value(), serde_json::from_str::<Value>(text).unwrap());
    }
}
