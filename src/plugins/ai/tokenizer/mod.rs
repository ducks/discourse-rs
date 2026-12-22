//! The tokenizers the completions count and trim with: a model's
//! `tokenizer` names a class of the discourse_ai-tokenizers gem
//! (`llm_model.tokenizer_class`). OpenAiTokenizer is o200k_base, through
//! tiktoken-rs, the library tiktoken_ruby wraps; AnthropicTokenizer is the
//! gem's vendored Claude vocabulary (vendor/discourse-ai-tokenizers, read
//! the way Hugging Face tokenizers reads it, `claude`). The Gemini, Llama 3,
//! Mistral and Qwen vocabularies are 9 to 33 MB each and not in the
//! repository: they are read from `Config::ai_tokenizers_dir`
//! (`vocabulary`), where deploy/fetch-ai-tokenizers puts them, and a
//! model naming one that is not there is refused where its tokens would
//! be counted.

mod claude;
pub mod vocabulary;

use std::path::Path;

use crate::Unsupported;

/// A tokenizer class of the gem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tokenizer {
    OpenAi,
    Anthropic,
    /// One of the large vocabularies, read from the tokenizers directory.
    Vocabulary(&'static vocabulary::Vocabulary),
}

/// The refusal for a large vocabulary not in the directory, naming the
/// class and how to fetch it.
fn missing(class: &str) -> Unsupported {
    Unsupported(match class {
        "DiscourseAi::Tokenizer::GeminiTokenizer" => {
            "the GeminiTokenizer (gemma3.json is not in AI_TOKENIZERS_DIR: run `make ai-tokenizers`, or set the model to OpenAI's or Claude's tokenizer)"
        }
        "DiscourseAi::Tokenizer::Llama3Tokenizer" => {
            "the Llama3Tokenizer (Meta-Llama-3-70B-Instruct.json is not in AI_TOKENIZERS_DIR: run `make ai-tokenizers`, or set the model to OpenAI's or Claude's tokenizer)"
        }
        "DiscourseAi::Tokenizer::MistralTokenizer" => {
            "the MistralTokenizer (mistral-small-3.1-24b-2503.json is not in AI_TOKENIZERS_DIR: run `make ai-tokenizers`, or set the model to OpenAI's or Claude's tokenizer)"
        }
        _ => {
            "the QwenTokenizer (qwen3.json is not in AI_TOKENIZERS_DIR: run `make ai-tokenizers`, or set the model to OpenAI's or Claude's tokenizer)"
        }
    })
}

impl Tokenizer {
    /// `tokenizer.constantize`: the large vocabularies read from `dir`.
    pub fn for_class(name: &str, dir: &Path) -> Result<Tokenizer, Unsupported> {
        match name {
            "DiscourseAi::Tokenizer::OpenAiTokenizer"
            | "DiscourseAi::Tokenizer::OpenAiO200kTokenizer" => Ok(Tokenizer::OpenAi),
            "DiscourseAi::Tokenizer::AnthropicTokenizer" => Ok(Tokenizer::Anthropic),
            _ => {
                let Some((class, file)) = vocabulary::FILES.iter().find(|(c, _)| *c == name) else {
                    return Err(Unsupported("a tokenizer class the gem does not have"));
                };
                match vocabulary::load(class, file, dir) {
                    Ok(v) => Ok(Tokenizer::Vocabulary(v)),
                    Err(vocabulary::Missing::Absent) => Err(missing(class)),
                    Err(vocabulary::Missing::Unreadable(_)) => Err(Unsupported(
                        "a tokenizer vocabulary in AI_TOKENIZERS_DIR that does not read (fetch it again with `make ai-tokenizers`)",
                    )),
                }
            }
        }
    }

    /// `encode(text)`: the token ids.
    pub fn encode(self, text: &str) -> Vec<u32> {
        match self {
            Tokenizer::OpenAi => open_ai_encode(text),
            Tokenizer::Anthropic => claude::encode(text),
            Tokenizer::Vocabulary(v) => v.encode(text),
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
            Tokenizer::Vocabulary(v) => v.decode(ids),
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
    safe_encode(tiktoken_rs::o200k_base_singleton(), text)
}

/// `OpenAiCl100kTokenizer.size(text)`: cl100k_base, which the agents admin
/// counts tool signatures with, encoded as its parent class encodes.
pub fn cl100k_size(text: &str) -> usize {
    safe_encode(tiktoken_rs::cl100k_base_singleton(), text).len()
}

/// `safe_encode` over one of tiktoken's encodings.
fn safe_encode(bpe: &tiktoken_rs::CoreBPE, text: &str) -> Vec<u32> {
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
    fn a_vocabulary_not_fetched_is_refused_by_name() {
        let empty = Path::new("/nonexistent-ai-tokenizers");
        let err = Tokenizer::for_class("DiscourseAi::Tokenizer::Llama3Tokenizer", empty)
            .unwrap_err()
            .0;
        assert!(err.contains("Llama3Tokenizer"), "{err}");
        assert!(err.contains("make ai-tokenizers"), "{err}");
        assert!(matches!(
            Tokenizer::for_class("DiscourseAi::Tokenizer::AnthropicTokenizer", empty),
            Ok(Tokenizer::Anthropic)
        ));
        assert!(Tokenizer::for_class("DiscourseAi::Tokenizer::Nope", empty).is_err());
    }

    /// A tokenizer.json of the gem's format (a byte-level BPE with a BOS
    /// post-processor, as Llama 3's), tiny: the real loading path, read
    /// from the directory, the BOS added, special tokens skipped on decode.
    #[test]
    fn a_vocabulary_is_read_from_the_directory() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ai-tokenizers");
        let t = Tokenizer::for_class("DiscourseAi::Tokenizer::Llama3Tokenizer", &dir).unwrap();
        assert!(matches!(t, Tokenizer::Vocabulary(v) if v.class.ends_with("Llama3Tokenizer")));
        // <|begin_of_text|>, "ab", " ab", " c"
        assert_eq!(t.encode("ab ab c"), vec![0, 9, 10, 4, 3]);
        assert_eq!(t.size("ab ab c"), 5);
        assert_eq!(t.decode(&t.encode("ab ab c")), "ab ab c");
        // Kept for the process: the same vocabulary the second time.
        let again = Tokenizer::for_class("DiscourseAi::Tokenizer::Llama3Tokenizer", &dir).unwrap();
        assert_eq!(t, again);
        assert_eq!(t.truncate("ab ab c", 3.0, true), "ab ab");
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

/// Parity with the gem for the real vocabularies, which CI does not fetch:
/// `make ai-tokenizers`, then `cargo nextest run --run-ignored only
/// vocabularies_count_as_the_gem_does` (AI_TOKENIZERS_DIR, default
/// `ai-tokenizers`). Recorded from the reference (`size` of each, then
/// `truncate(text, 4, strict: true)`), tests/fixtures/ai-tokenizers-parity.jsonl.
#[cfg(test)]
mod vocabulary_parity {
    use super::*;

    #[test]
    #[ignore = "needs the vocabularies deploy/fetch-ai-tokenizers fetches"]
    fn vocabularies_count_as_the_gem_does() {
        let dir = std::env::var("AI_TOKENIZERS_DIR")
            .unwrap_or_else(|_| format!("{}/ai-tokenizers", env!("CARGO_MANIFEST_DIR")));
        let cases = include_str!("../../../../tests/fixtures/ai-tokenizers-parity.jsonl");
        let mut checked = 0;
        for line in cases.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            let class = format!("DiscourseAi::Tokenizer::{}", v[0].as_str().unwrap());
            let t = Tokenizer::for_class(&class, Path::new(&dir)).unwrap();
            let text = v[1].as_str().unwrap();
            assert_eq!(
                t.size(text),
                v[2].as_u64().unwrap() as usize,
                "{class}: {text:?}"
            );
            assert_eq!(
                t.truncate(text, 4.0, true),
                v[3].as_str().unwrap(),
                "{class}: {text:?}"
            );
            checked += 1;
        }
        assert_eq!(checked, 52);
    }
}
