//! The discourse_ai-tokenizers gem's large vocabularies: GeminiTokenizer
//! (gemma3.json), Llama3Tokenizer (Meta-Llama-3-70B-Instruct.json),
//! MistralTokenizer (mistral-small-3.1-24b-2503.json) and QwenTokenizer
//! (qwen3.json), each a Hugging Face tokenizer.json the gem reads with the
//! `tokenizers` gem, which wraps the same Rust `tokenizers` crate used
//! here. They are 9 to 33 MB each and not in the repository:
//! deploy/fetch-ai-tokenizers extracts them, checksums verified, from the
//! gem at the version the vendored Gemfile.lock pins, into
//! `Config::ai_tokenizers_dir`.
//!
//! The server lists the directory at startup (`log_available`) and reads
//! a vocabulary the first time a model counts tokens with it, then keeps
//! it: gemma3's is about 300 MB resident once loaded, so vocabularies no
//! model uses are never read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

/// A gem class and its vocabulary file, `Tokenizers.from_file(vendor_path(
/// file))`.
pub struct Vocabulary {
    pub class: &'static str,
    tokenizer: tokenizers::Tokenizer,
}

/// The classes read from a file, their file names in the gem's vendor/.
pub const FILES: [(&str, &str); 4] = [
    ("DiscourseAi::Tokenizer::GeminiTokenizer", "gemma3.json"),
    (
        "DiscourseAi::Tokenizer::Llama3Tokenizer",
        "Meta-Llama-3-70B-Instruct.json",
    ),
    (
        "DiscourseAi::Tokenizer::MistralTokenizer",
        "mistral-small-3.1-24b-2503.json",
    ),
    ("DiscourseAi::Tokenizer::QwenTokenizer", "qwen3.json"),
];

/// The vocabularies read so far, by path, kept for the process.
static LOADED: LazyLock<Mutex<HashMap<PathBuf, &'static Vocabulary>>> =
    LazyLock::new(Mutex::default);

/// The file a class reads, when it is one of the large vocabularies.
pub fn file_for(class: &str) -> Option<&'static str> {
    FILES.iter().find(|(c, _)| *c == class).map(|(_, f)| *f)
}

/// Why a vocabulary could not be had.
#[derive(Debug)]
pub enum Missing {
    /// The file is not in the directory.
    Absent,
    /// It is there but does not read as a tokenizer.json.
    Unreadable(String),
}

/// The class's vocabulary from `dir`, read on first use.
pub fn load(class: &'static str, file: &str, dir: &Path) -> Result<&'static Vocabulary, Missing> {
    let path = dir.join(file);
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = loaded.get(&path) {
        return Ok(v);
    }
    if !path.is_file() {
        return Err(Missing::Absent);
    }
    let started = std::time::Instant::now();
    let tokenizer = tokenizers::Tokenizer::from_file(&path).map_err(|e| {
        tracing::error!(path = %path.display(), "a tokenizer vocabulary that does not read: {e}");
        Missing::Unreadable(e.to_string())
    })?;
    tracing::info!(
        path = %path.display(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "loaded {class}'s vocabulary"
    );
    let vocabulary: &'static Vocabulary = Box::leak(Box::new(Vocabulary { class, tokenizer }));
    loaded.insert(path, vocabulary);
    Ok(vocabulary)
}

/// At startup: which of the vocabularies the directory has, logged.
pub fn log_available(dir: &Path) {
    let present: Vec<&str> = FILES
        .iter()
        .filter(|(_, f)| dir.join(f).is_file())
        .map(|(_, f)| *f)
        .collect();
    if present.is_empty() {
        tracing::info!(
            dir = %dir.display(),
            "no AI tokenizer vocabularies (Gemini, Llama 3, Mistral, Qwen): models set to them are refused until deploy/fetch-ai-tokenizers fills AI_TOKENIZERS_DIR"
        );
    } else {
        tracing::info!(dir = %dir.display(), "AI tokenizer vocabularies: {}", present.join(", "));
    }
}

impl Vocabulary {
    /// `tokenizer.encode(text).ids`: the special tokens the vocabulary's
    /// post-processor adds (a BOS) included, as the gem's `encode` adds
    /// them by default.
    pub fn encode(&self, text: &str) -> Vec<u32> {
        match self.tokenizer.encode(text, true) {
            Ok(encoding) => encoding.get_ids().to_vec(),
            Err(e) => {
                tracing::error!("{}: encode failed: {e}", self.class);
                Vec::new()
            }
        }
    }

    /// `tokenizer.decode(ids)`: special tokens skipped, the gem's default.
    pub fn decode(&self, ids: &[u32]) -> String {
        match self.tokenizer.decode(ids, true) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("{}: decode failed: {e}", self.class);
                String::new()
            }
        }
    }
}

impl std::fmt::Debug for Vocabulary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Vocabulary")
            .field("class", &self.class)
            .finish()
    }
}

impl PartialEq for Vocabulary {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for Vocabulary {}
