//! `DocumentExtractors::TextNormalization`: the text of a document made
//! plain, by Ruby's idea of white space.

use std::sync::LazyLock;

use regex::Regex;

use crate::ruby::strip;

macro_rules! re {
    ($name:ident, $re:literal) => {
        pub static $name: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($re).expect("a valid pattern"));
    };
}

re!(LINE_ENDS, r"\r\n?");
re!(TRAILING, r"[ \t]+\n");
re!(LEADING, r"\n[ \t]+");
re!(BLANK_LINES, r"\n{3,}");
re!(RUBY_SPACE, r"[ \t\r\n\x0b\x0c]+");
re!(INLINE_SPACE, r"[ \t\r\n]+");

/// `blank?` of a string, which `strip`s it: a no-break space is not blank.
pub fn blank(s: &str) -> bool {
    strip(s).is_empty()
}

/// `String#rstrip`
pub fn rstrip(s: &str) -> &str {
    s.trim_end_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r', '\0'])
}

/// `force_utf8`: what is not UTF-8 dropped, and a byte order mark.
pub fn force_utf8(bytes: &[u8]) -> String {
    let text: String = bytes.utf8_chunks().map(|c| c.valid()).collect();
    match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    }
}

/// The first `n` characters.
pub fn first_chars(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}

/// `normalize_document_text`
pub fn document(text: &str, max_chars: usize) -> String {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let text = first_chars(text, max_chars).replace('\u{a0}', " ");
    let text = LINE_ENDS.replace_all(&text, "\n");
    let text = TRAILING.replace_all(&text, "\n");
    let text = BLANK_LINES.replace_all(&text, "\n\n");
    strip(&text).to_string()
}

/// `normalize_inline_text`
pub fn inline(text: &str) -> String {
    let text = text.replace('\u{a0}', " ");
    strip(&RUBY_SPACE.replace_all(&text, " ")).to_string()
}

/// `normalize_paragraph_text` (Docx) and `normalize_paragraph` (Odt)
pub fn paragraph(text: &str) -> String {
    let text = text.replace('\u{a0}', " ");
    let text = LINE_ENDS.replace_all(&text, "\n");
    let text = TRAILING.replace_all(&text, "\n");
    let text = LEADING.replace_all(&text, "\n");
    rstrip(&text).to_string()
}
