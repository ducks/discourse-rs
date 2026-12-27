//! `DocumentExtractors::Rtf`: the visible text of a Rich Text file.

use super::codepages::HIGH_BYTES;
use super::{ConvertError, text};
use crate::ruby::to_i;

const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_GROUP_DEPTH: usize = 100;
const MAX_CONTROL_WORD_CHARS: usize = 64;

/// Groups whose text is not the document's.
#[rustfmt::skip]
const DESTINATIONS: [&str; 57] = [
    "annotation", "atnauthor", "atntime", "author", "buptim", "category", "colorschememapping",
    "colortbl", "comment", "company", "creatim", "datafield", "datastore", "doccomm", "docvar",
    "factoidname", "falt", "filetbl", "fldinst", "fonttbl", "footer", "footerf", "footerl",
    "footerr", "footnote", "formfield", "generator", "header", "headerf", "headerl", "headerr",
    "info", "keywords", "latentstyles", "listoverridetable", "listtable", "manager", "nextfile",
    "nonshppict", "object", "objdata", "operator", "pict", "pn", "pnseclvl", "private",
    "protusertbl", "revtbl", "rsidtbl", "shp", "shpgrp", "shpinst", "stylesheet", "subject",
    "template", "title", "txe",
];
const MORE_DESTINATIONS: [&str; 2] = ["userprops", "xmlnstbl"];

fn control_text(word: &str) -> Option<&'static str> {
    Some(match word {
        "bullet" => "•",
        "cell" | "column" | "tab" => "\t",
        "emdash" => "—",
        "emspace" | "enspace" | "qmspace" => " ",
        "endash" => "–",
        "ldblquote" => "“",
        "line" | "page" | "par" | "row" | "sect" => "\n",
        "lquote" => "‘",
        "rdblquote" => "”",
        "rquote" => "’",
        _ => return None,
    })
}

#[derive(Clone, Copy)]
struct Group {
    skip: bool,
    uc: i64,
}

struct Reader<'a> {
    input: &'a [u8],
    index: usize,
    out: String,
    /// `out`'s length in characters.
    length: usize,
    max_chars: usize,
    groups: Vec<Group>,
    codepage: i64,
    fallback_to_skip: i64,
}

pub fn convert(bytes: &[u8], max_chars: usize) -> Result<String, ConvertError> {
    let mut reader = Reader {
        input: &bytes[..bytes.len().min(MAX_INPUT_BYTES)],
        index: 0,
        out: String::new(),
        length: 0,
        max_chars,
        groups: vec![Group { skip: false, uc: 1 }],
        codepage: 1252,
        fallback_to_skip: 0,
    };
    reader.parse()?;
    let text = text::document(&reader.out, max_chars);
    Ok(text::LEADING.replace_all(&text, "\n").into_owned())
}

impl Reader<'_> {
    fn parse(&mut self) -> Result<(), ConvertError> {
        while let Some(byte) = self.current().filter(|_| self.length <= self.max_chars) {
            if self.fallback_to_skip > 0 {
                self.skip_fallback_char();
                self.fallback_to_skip -= 1;
                continue;
            }
            match byte {
                b'{' => {
                    if self.groups.len() >= MAX_GROUP_DEPTH {
                        return Err(ConvertError("RTF group nesting is too deep".to_string()));
                    }
                    let group = *self.group();
                    self.groups.push(group);
                    self.index += 1;
                }
                b'}' => {
                    if self.groups.len() > 1 {
                        self.groups.pop();
                    }
                    self.index += 1;
                }
                b'\\' => self.control()?,
                b'\n' | b'\r' => self.index += 1,
                byte => {
                    self.append_byte(byte)?;
                    self.index += 1;
                }
            }
        }
        Ok(())
    }

    fn current(&self) -> Option<u8> {
        self.input.get(self.index).copied()
    }

    fn group(&mut self) -> &mut Group {
        self.groups.last_mut().expect("the outermost group stays")
    }

    fn control(&mut self) -> Result<(), ConvertError> {
        self.index += 1;
        match self.current() {
            None => Ok(()),
            Some(b) if b.is_ascii_alphabetic() => {
                let word = self.control_word();
                let param = self.control_parameter();
                self.skip_control_space();
                self.handle(&word, param)
            }
            Some(b'\'') => {
                self.index += 1;
                if let Some(byte) = self.hex() {
                    self.append_byte(byte)?;
                    self.index += 2;
                }
                Ok(())
            }
            Some(byte) => {
                self.index += 1;
                match byte {
                    b'*' => self.group().skip = true,
                    b'-' | b'_' => self.append("-"),
                    b'\\' => self.append("\\"),
                    b'{' => self.append("{"),
                    b'}' => self.append("}"),
                    b'~' => self.append(" "),
                    _ => {}
                }
                Ok(())
            }
        }
    }

    /// The two hex digits here, not passed over.
    fn hex(&self) -> Option<u8> {
        let digits = self.input.get(self.index..self.index + 2)?;
        let digit = |b: u8| char::from(b).to_digit(16);
        Some((digit(digits[0])? * 16 + digit(digits[1])?) as u8)
    }

    fn control_word(&mut self) -> String {
        let start = self.index;
        while self.current().is_some_and(|b| b.is_ascii_alphabetic()) {
            self.index += 1;
        }
        self.input[start..self.index.min(start + MAX_CONTROL_WORD_CHARS)]
            .iter()
            .map(|b| char::from(b.to_ascii_lowercase()))
            .collect()
    }

    fn control_parameter(&mut self) -> Option<i64> {
        let negative = self.current() == Some(b'-');
        if negative {
            self.index += 1;
        }
        let start = self.index;
        while self.current().is_some_and(|b| b.is_ascii_digit()) {
            self.index += 1;
        }
        let digits = std::str::from_utf8(&self.input[start..self.index]).ok()?;
        if digits.is_empty() {
            return None;
        }
        let value = to_i(digits);
        Some(if negative { -value } else { value })
    }

    fn skip_control_space(&mut self) {
        if self.current() == Some(b' ') {
            self.index += 1;
        }
    }

    fn handle(&mut self, word: &str, param: Option<i64>) -> Result<(), ConvertError> {
        if DESTINATIONS.contains(&word) || MORE_DESTINATIONS.contains(&word) {
            self.group().skip = true;
            return Ok(());
        }
        match (word, param) {
            ("ansi", _) => self.codepage = 1252,
            ("mac", _) => self.codepage = 10000,
            ("pc", _) => self.codepage = 437,
            ("pca", _) => self.codepage = 850,
            // Ruby has no encoding of the name the plugin gives 949, so it
            // keeps the one it had.
            ("ansicpg", Some(949)) => {}
            ("ansicpg", Some(20_850)) => self.codepage = 850,
            ("ansicpg", Some(cp)) => {
                if cp != 1258 && !HIGH_BYTES.iter().any(|(c, _)| *c == cp) {
                    return Err(ConvertError(
                        "TypeError: no implicit conversion of nil into String".to_string(),
                    ));
                }
                self.codepage = cp;
            }
            ("uc", Some(n)) => self.group().uc = n.clamp(0, 10),
            ("bin", Some(n)) if n > 0 => {
                let left = self.input.len() - self.index;
                self.index += usize::try_from(n).unwrap_or(left).min(left);
            }
            _ => {}
        }
        if self.group().skip {
            return Ok(());
        }
        if word == "u" {
            // Half of a surrogate pair is no character: Rails drops it
            // with what else is not UTF-8.
            if let Some(c) = param
                .map(|p| if p < 0 { p.saturating_add(65_536) } else { p })
                .and_then(|p| u32::try_from(p).ok())
                .and_then(char::from_u32)
            {
                self.append(c.encode_utf8(&mut [0; 4]));
            }
            self.fallback_to_skip = self.group().uc;
        } else if let Some(text) = control_text(word) {
            self.append(text);
        }
        Ok(())
    }

    fn skip_fallback_char(&mut self) {
        if self.current() != Some(b'\\') {
            self.index += 1;
            return;
        }
        self.index += 1;
        match self.current() {
            None => {}
            Some(b'\'') => {
                self.index += 1;
                if self.hex().is_some() {
                    self.index += 2;
                }
            }
            Some(b) if b.is_ascii_alphabetic() => {
                self.control_word();
                self.control_parameter();
                self.skip_control_space();
            }
            Some(_) => self.index += 1,
        }
    }

    /// One byte of text in the document's codepage: those of more than one
    /// byte a character lose the character, as in Rails.
    fn append_byte(&mut self, byte: u8) -> Result<(), ConvertError> {
        if self.group().skip || byte == 0 {
            return Ok(());
        }
        if byte < 128 {
            self.append(char::from(byte).encode_utf8(&mut [0; 4]));
            return Ok(());
        }
        let Some((_, table)) = HIGH_BYTES.iter().find(|(cp, _)| *cp == self.codepage) else {
            return Err(ConvertError(
                "Encoding::ConverterNotFoundError: code converter not found (Windows-1258 to UTF-8)"
                    .to_string(),
            ));
        };
        if let Some(c) = table
            .chars()
            .nth(usize::from(byte - 128))
            .filter(|c| *c != '\0')
        {
            self.append(c.encode_utf8(&mut [0; 4]));
        }
        Ok(())
    }

    /// `append_text`, which keeps nothing of a skipped group.
    fn append(&mut self, text: &str) {
        if self.group().skip || self.length > self.max_chars {
            return;
        }
        self.length += text.chars().count();
        self.out.push_str(text);
    }
}
