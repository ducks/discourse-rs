//! The tokenizers the completions count and trim with: a model's
//! `tokenizer` names a class of the discourse_ai-tokenizers gem
//! (`llm_model.tokenizer_class`). Ported: OpenAiTokenizer (o200k_base,
//! through tiktoken-rs, the library tiktoken_ruby wraps) and
//! AnthropicTokenizer (the gem's vendored Claude vocabulary,
//! vendor/discourse-ai-tokenizers, read the way Hugging Face tokenizers
//! reads it, `claude`). The Gemini, Llama 3, Mistral and Qwen vocabularies
//! are 9 to 33 MB each and not vendored: a model naming one is refused
//! where its tokens would be counted.

mod claude;

use crate::Unsupported;

/// A tokenizer class of the gem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tokenizer {
    OpenAi,
    Anthropic,
}

impl Tokenizer {
    /// `tokenizer.constantize`, for the classes ported.
    pub fn for_class(name: &str) -> Result<Tokenizer, Unsupported> {
        match name {
            "DiscourseAi::Tokenizer::OpenAiTokenizer"
            | "DiscourseAi::Tokenizer::OpenAiO200kTokenizer" => Ok(Tokenizer::OpenAi),
            "DiscourseAi::Tokenizer::AnthropicTokenizer" => Ok(Tokenizer::Anthropic),
            // Their vocabularies are 9 to 33 MB each and not vendored; a model
            // set to OpenAI's or Claude's tokenizer works with any provider.
            "DiscourseAi::Tokenizer::GeminiTokenizer" => Err(Unsupported(
                "the GeminiTokenizer (its vocabulary is not vendored; set the model to OpenAI's or Claude's tokenizer)",
            )),
            "DiscourseAi::Tokenizer::Llama3Tokenizer" => Err(Unsupported(
                "the Llama3Tokenizer (its vocabulary is not vendored; set the model to OpenAI's or Claude's tokenizer)",
            )),
            "DiscourseAi::Tokenizer::MistralTokenizer" => Err(Unsupported(
                "the MistralTokenizer (its vocabulary is not vendored; set the model to OpenAI's or Claude's tokenizer)",
            )),
            "DiscourseAi::Tokenizer::QwenTokenizer" => Err(Unsupported(
                "the QwenTokenizer (its vocabulary is not vendored; set the model to OpenAI's or Claude's tokenizer)",
            )),
            _ => Err(Unsupported("a tokenizer class the gem does not have")),
        }
    }

    /// `encode(text)`: the token ids.
    pub fn encode(self, text: &str) -> Vec<u32> {
        match self {
            Tokenizer::OpenAi => open_ai_encode(text),
            Tokenizer::Anthropic => claude::encode(text),
        }
    }

    /// `size(text)`: how many tokens the text is.
    pub fn size(self, text: &str) -> usize {
        self.encode(text).len()
    }

    /// `decode(token_ids)`
    pub fn decode(self, ids: &[u32]) -> String {
        match self {
            Tokenizer::OpenAi => open_ai_decode(ids),
            Tokenizer::Anthropic => claude::decode(ids),
        }
    }

    /// `truncate(text, max_length, strict:)`: the text cut to at most that
    /// many tokens. Unless strict, a text shorter than half the limit in
    /// characters is taken as it is (a character is at most two tokens
    /// there, the gem reasons).
    pub fn truncate(self, text: &str, max_length: f64, strict: bool) -> String {
        if max_length <= 0.0 {
            return String::new();
        }
        if !strict && (text.chars().count() as f64) < max_length / 2.0 {
            return text.to_string();
        }
        // Array#take of a Float takes its integer part.
        let max = max_length as usize;
        let mut ids: Vec<u32> = self.encode(text).into_iter().take(max).collect();
        let mut truncated = self.decode(&ids);
        while self.encode(&truncated).len() > max {
            ids.pop();
            truncated = self.decode(&ids);
            if ids.is_empty() {
                break;
            }
        }
        truncated
    }

    /// `below_limit?(text, limit, strict:)`
    pub fn below_limit(self, text: &str, limit: f64, strict: bool) -> bool {
        if !strict && (text.chars().count() as f64) < limit / 2.0 {
            return true;
        }
        (self.encode(text).len() as f64) < limit
    }
}

/// `OpenAiTokenizer::SAFE_CHUNK_SIZE`: longer texts are encoded in chunks
/// cut at whitespace, as tiktoken's regex can overflow the stack on them.
const SAFE_CHUNK_SIZE: usize = 50_000;

/// `OpenAiTokenizer.safe_encode`: `Tiktoken.get_encoding("o200k_base")
/// .encode(text)` (no special tokens allowed, so they encode as text).
fn open_ai_encode(text: &str) -> Vec<u32> {
    let bpe = tiktoken_rs::o200k_base_singleton();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.len() <= SAFE_CHUNK_SIZE {
        return bpe.encode_ordinary(text);
    }
    let byte_at = |i: usize| chars.get(i).map_or(text.len(), |(b, _)| *b);
    let mut tokens = Vec::new();
    let mut offset = 0;
    while offset < chars.len() {
        let mut end = offset + SAFE_CHUNK_SIZE;
        if end < chars.len() {
            // `text.rindex(/\s/, chunk_end)`: the last whitespace at or
            // before the cut, when it is past the chunk's start.
            if let Some(brk) = (offset + 1..=end)
                .rev()
                .find(|&i| chars[i].1.is_whitespace())
            {
                end = brk;
            }
        } else {
            end = chars.len();
        }
        tokens.extend(bpe.encode_ordinary(&text[byte_at(offset)..byte_at(end)]));
        offset = end;
    }
    tokens
}

/// `OpenAiTokenizer.decode`: a sequence cut inside a character loses up
/// to four tokens from its end until it decodes, else each token decodes
/// on its own (those that cannot, to nothing).
fn open_ai_decode(ids: &[u32]) -> String {
    let bpe = tiktoken_rs::o200k_base_singleton();
    if let Ok(s) = bpe.decode(ids.to_vec()) {
        return s;
    }
    let mut ids = ids.to_vec();
    for _ in 0..4 {
        ids.pop();
        if let Ok(s) = bpe.decode(ids.clone()) {
            return s;
        }
    }
    ids.iter()
        .map(|id| bpe.decode(vec![*id]).unwrap_or_default())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_ai_counts_o200k_tokens() {
        let t = Tokenizer::OpenAi;
        assert_eq!(t.size("hello world"), 2);
        assert_eq!(t.size(""), 0);
        // Special tokens are plain text when not allowed.
        assert!(t.size("<|endoftext|>") > 1);
    }

    #[test]
    fn truncation_keeps_short_text_and_cuts_long() {
        let t = Tokenizer::OpenAi;
        assert_eq!(t.truncate("hello world", 10.0, false), "hello world");
        assert_eq!(t.truncate("hello world", 0.0, false), "");
        let long = "word ".repeat(100);
        let cut = t.truncate(&long, 10.0, false);
        assert!(t.size(&cut) <= 10);
        assert!(long.starts_with(&cut));
    }

    #[test]
    fn long_texts_encode_in_chunks_at_whitespace() {
        // Each "ab " a token or two whichever way it is cut: the chunks
        // end at a space, so they encode as the whole would.
        let text = "ab ".repeat(SAFE_CHUNK_SIZE / 2);
        let whole = tiktoken_rs::o200k_base_singleton().encode_ordinary(&text);
        assert_eq!(Tokenizer::OpenAi.encode(&text), whole);
    }

    #[test]
    fn unvendored_tokenizers_are_refused() {
        assert!(Tokenizer::for_class("DiscourseAi::Tokenizer::Llama3Tokenizer").is_err());
        assert!(matches!(
            Tokenizer::for_class("DiscourseAi::Tokenizer::AnthropicTokenizer"),
            Ok(Tokenizer::Anthropic)
        ));
    }

    /// Recorded from the reference (`size` of each, then
    /// `truncate(text, 4, strict: true)`), OpenAI's then Anthropic's.
    #[test]
    fn counts_and_cuts_as_the_gem_does() {
        let cases: [(&str, usize, usize, &str, &str); 12] = [
            ("hello world", 2, 2, "hello world", "hello world"),
            ("How much is 1 + 1?", 9, 7, "How much is ", "How much is 1"),
            (
                "You are a helpful bot [{role: \"user\", content: \"How much is 1 + 1?\"}]",
                24,
                22,
                "You are a helpful",
                "You are a helpful",
            ),
            (
                "Hello, world! It's 2026: naïve café, ﬁne.",
                16,
                16,
                "Hello, world!",
                "Hello, world!",
            ),
            ("a<EOT>b", 4, 3, "a<EOT>b", "ab"),
            (
                "  multiple   spaces\n\nand\ttabs  ",
                9,
                10,
                "  multiple   spaces",
                "  multiple   spaces",
            ),
            (
                "日本語のテキストと emoji 🎉👍🏽",
                13,
                18,
                "日本語のテ",
                "日本語",
            ),
            (
                "def foo(bar):\n    return bar ** 2 # comment",
                12,
                12,
                "def foo(bar):\n",
                "def foo(bar",
            ),
            (
                "The answer is 2.",
                6,
                5,
                "The answer is ",
                "The answer is 2",
            ),
            ("1 + 1 = 2", 7, 5, "1 + 1", "1 + 1 ="),
            (
                "A simple sum.1 + 1 = 2",
                11,
                9,
                "A simple sum.",
                "A simple sum.",
            ),
            (
                "https://meta.discourse.org/t/some-topic/12345?u=sam",
                17,
                20,
                "https://meta.dis",
                "https://meta.",
            ),
        ];
        for (text, open_ai, anthropic, open_ai_cut, anthropic_cut) in cases {
            assert_eq!(Tokenizer::OpenAi.size(text), open_ai, "o200k: {text}");
            assert_eq!(Tokenizer::Anthropic.size(text), anthropic, "claude: {text}");
            assert_eq!(Tokenizer::OpenAi.truncate(text, 4.0, true), open_ai_cut);
            assert_eq!(
                Tokenizer::Anthropic.truncate(text, 4.0, true),
                anthropic_cut
            );
        }
    }
}
