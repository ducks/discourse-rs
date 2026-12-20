//! `DiscourseAi::Tokenizer::AnthropicTokenizer`: the Claude vocabulary
//! Anthropic's Python SDK shipped (vendor/discourse-ai-tokenizers), a
//! Hugging Face tokenizer.json read here the way the `tokenizers` library
//! runs it: its special tokens split out of the text first, NFKC on the
//! rest, the ByteLevel pre-tokenizer (GPT-2's regex, bytes mapped to
//! printable characters, no prefix space), then byte pair merges by rank.

use std::collections::{BinaryHeap, HashMap};
use std::sync::LazyLock;

use unicode_normalization::UnicodeNormalization;

const VOCABULARY: &str =
    include_str!("../../../../vendor/discourse-ai-tokenizers/claude-v1-tokenization.json");

/// ByteLevel's split: GPT-2's pattern.
const PATTERN: &str = r"'s|'t|'re|'ve|'m|'ll|'d| ?\p{L}+| ?\p{N}+| ?[^\s\p{L}\p{N}]+|\s+(?!\S)|\s+";

struct Bpe {
    vocab: HashMap<String, u32>,
    by_id: HashMap<u32, String>,
    /// A pair of ids to its merge rank and the merged id.
    merges: HashMap<(u32, u32), (u32, u32)>,
    /// The added (special) tokens, matched in the raw text.
    added: Vec<(String, u32)>,
    /// `bytes_char`: each byte's printable stand-in, and back.
    byte_char: [char; 256],
    char_byte: HashMap<char, u8>,
    split: fancy_regex::Regex,
}

static BPE: LazyLock<Bpe> = LazyLock::new(|| {
    let json: serde_json::Value =
        serde_json::from_str(VOCABULARY).expect("the Claude vocabulary is JSON");
    let vocab: HashMap<String, u32> = json["model"]["vocab"]
        .as_object()
        .expect("vocab")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_u64().expect("id") as u32))
        .collect();
    let mut merges = HashMap::new();
    for (rank, m) in json["model"]["merges"]
        .as_array()
        .expect("merges")
        .iter()
        .enumerate()
    {
        let m = m.as_str().expect("merge");
        let (a, b) = m.split_once(' ').expect("a merge is a pair");
        let (Some(&ia), Some(&ib), Some(&merged)) =
            (vocab.get(a), vocab.get(b), vocab.get(&format!("{a}{b}")))
        else {
            continue;
        };
        merges.entry((ia, ib)).or_insert((rank as u32, merged));
    }
    let added = json["added_tokens"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| Some((t["content"].as_str()?.to_string(), t["id"].as_u64()? as u32)))
        .collect();
    let byte_char = bytes_char();
    let char_byte = byte_char
        .iter()
        .enumerate()
        .map(|(b, c)| (*c, b as u8))
        .collect();
    Bpe {
        by_id: vocab.iter().map(|(k, v)| (*v, k.clone())).collect(),
        vocab,
        merges,
        added,
        byte_char,
        char_byte,
        split: fancy_regex::Regex::new(PATTERN).expect("ByteLevel's pattern"),
    }
});

/// GPT-2's `bytes_to_unicode`: printable bytes stand for themselves, the
/// others take the code points from 256 on, in order.
fn bytes_char() -> [char; 256] {
    let mut out = ['\0'; 256];
    let mut n = 0u32;
    for b in 0..=255u8 {
        let printable = (b'!'..=b'~').contains(&b) || (0xA1..=0xAC).contains(&b) || b >= 0xAE;
        out[b as usize] = if printable {
            char::from(b)
        } else {
            let c = char::from_u32(256 + n).expect("a code point");
            n += 1;
            c
        };
    }
    out
}

/// The text's token ids.
pub fn encode(text: &str) -> Vec<u32> {
    let bpe = &*BPE;
    let mut ids = Vec::new();
    for (piece, special) in split_added(bpe, text) {
        match special {
            Some(id) => ids.push(id),
            None => {
                let normalized: String = piece.nfkc().collect();
                for word in bpe.split.find_iter(&normalized).flatten() {
                    encode_word(bpe, word.as_str(), &mut ids);
                }
            }
        }
    }
    ids
}

/// The text cut around its special tokens (leftmost, longest first), each
/// piece with the special token's id when it is one.
fn split_added<'a>(bpe: &Bpe, text: &'a str) -> Vec<(&'a str, Option<u32>)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let found = bpe
            .added
            .iter()
            .filter(|(content, _)| !content.is_empty() && rest.starts_with(content.as_str()))
            .max_by_key(|(content, _)| content.len());
        match found {
            Some((content, id)) => {
                if start < i {
                    out.push((&text[start..i], None));
                }
                out.push((&text[i..i + content.len()], Some(*id)));
                i += content.len();
                start = i;
            }
            None => i += rest.chars().next().map_or(1, char::len_utf8),
        }
    }
    if start < text.len() {
        out.push((&text[start..], None));
    }
    out
}

/// A merge waiting in the queue: lowest rank first, then leftmost.
#[derive(PartialEq, Eq)]
struct Merge {
    rank: u32,
    pos: usize,
    new_id: u32,
}

impl Ord for Merge {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .rank
            .cmp(&self.rank)
            .then_with(|| other.pos.cmp(&self.pos))
    }
}

impl PartialOrd for Merge {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// One pre-tokenized word through the merges (`Word::merge_all`).
fn encode_word(bpe: &Bpe, word: &str, out: &mut Vec<u32>) {
    // Symbols: (id, prev, next, alive); every byte's character is in the
    // vocabulary.
    let mut ids: Vec<u32> = Vec::new();
    for b in word.bytes() {
        let c = bpe.byte_char[b as usize];
        match bpe.vocab.get(c.encode_utf8(&mut [0; 4]) as &str) {
            Some(id) => ids.push(*id),
            None => continue,
        }
    }
    let n = ids.len();
    if n == 0 {
        return;
    }
    let mut prev: Vec<Option<usize>> = (0..n).map(|i| i.checked_sub(1)).collect();
    let mut next: Vec<Option<usize>> = (0..n).map(|i| (i + 1 < n).then_some(i + 1)).collect();
    let mut alive = vec![true; n];
    let mut queue = BinaryHeap::new();
    for i in 0..n.saturating_sub(1) {
        if let Some(&(rank, new_id)) = bpe.merges.get(&(ids[i], ids[i + 1])) {
            queue.push(Merge {
                rank,
                pos: i,
                new_id,
            });
        }
    }
    while let Some(top) = queue.pop() {
        let i = top.pos;
        if !alive[i] {
            continue;
        }
        let Some(j) = next[i] else {
            continue;
        };
        // Stale: the pair at this position changed since it was queued.
        if bpe.merges.get(&(ids[i], ids[j])).map(|m| m.1) != Some(top.new_id) {
            continue;
        }
        ids[i] = top.new_id;
        alive[j] = false;
        next[i] = next[j];
        if let Some(k) = next[j] {
            prev[k] = Some(i);
        }
        if let Some(p) = prev[i]
            && let Some(&(rank, new_id)) = bpe.merges.get(&(ids[p], ids[i]))
        {
            queue.push(Merge {
                rank,
                pos: p,
                new_id,
            });
        }
        if let Some(k) = next[i]
            && let Some(&(rank, new_id)) = bpe.merges.get(&(ids[i], ids[k]))
        {
            queue.push(Merge {
                rank,
                pos: i,
                new_id,
            });
        }
    }
    let mut i = Some(0);
    while let Some(k) = i {
        out.push(ids[k]);
        i = next[k];
    }
}

/// `decode(ids)`: the ByteLevel decoder, special tokens skipped.
pub fn decode(ids: &[u32]) -> String {
    let bpe = &*BPE;
    let mut bytes = Vec::new();
    for id in ids {
        if bpe.added.iter().any(|(_, a)| a == id) {
            continue;
        }
        let Some(token) = bpe.by_id.get(id) else {
            continue;
        };
        for c in token.chars() {
            match bpe.char_byte.get(&c) {
                Some(b) => bytes.push(*b),
                None => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_text() {
        let text = "Hello, world! It's 2026: naïve café, ﬁne.";
        assert_eq!(decode(&encode(text)), text.nfkc().collect::<String>());
    }

    #[test]
    fn special_tokens_are_one_token() {
        let ids = encode("a<EOT>b");
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[1], 0);
    }

    #[test]
    fn common_words_merge() {
        // "hello" and " world" are whole tokens in GPT-2-style vocabularies.
        assert_eq!(encode("hello world").len(), 2);
    }
}
