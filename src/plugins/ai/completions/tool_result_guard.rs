//! `DiscourseAi::Completions::ToolResultGuard` (tool_result_guard.rb): how
//! much of a prompt the tools' results may take, whatever tool gave them.
//! A result gets at most 25,000 tokens or a quarter of the prompt's room,
//! and one batch half of it, shared so that the small ones stay whole.
//! They are shortened, never dropped: every call keeps its result.

use crate::plugins::ai::tokenizer::Tokenizer;

const MAX_RESULT_TOKENS: i64 = 25_000;
/// A huge result is counted in slices, to stop once it is over.
const SCAN_CHARS: usize = 64_000;

pub struct ToolResultGuard {
    tokenizer: Tokenizer,
    result_limit: i64,
    batch_limit: i64,
    notice_tokens: i64,
}

fn omission_notice(omitted: usize) -> String {
    format!(
        "\n[… {omitted} characters omitted to fit the context window. Narrow the request \
         (filters, ranges, pagination) to see more.]\n"
    )
}

impl ToolResultGuard {
    /// `input_budget` is what a prompt to the model may hold.
    pub fn new(tokenizer: Tokenizer, input_budget: i64) -> ToolResultGuard {
        ToolResultGuard {
            tokenizer,
            result_limit: MAX_RESULT_TOKENS.min(input_budget / 4),
            batch_limit: input_budget / 2,
            notice_tokens: tokenizer.size(&omission_notice(1_000_000)) as i64,
        }
    }

    /// `cap(results)`: one batch's results, in order.
    pub fn cap(&self, results: Vec<String>) -> Vec<String> {
        if self.result_limit <= 0 {
            return results;
        }
        let sizes: Vec<i64> = results.iter().map(|r| self.capped_size(r)).collect();
        let limit = self.share(&sizes).max(self.notice_tokens);
        results
            .into_iter()
            .zip(sizes)
            .map(|(text, size)| {
                if size > limit {
                    self.truncate(text, limit as usize)
                } else {
                    text
                }
            })
            .collect()
    }

    /// `capped_size(text)`: its tokens, or one more than a result may have.
    pub fn capped_size(&self, text: &str) -> i64 {
        let mut total = 0;
        let mut rest = text;
        while !rest.is_empty() {
            let (slice, after) = rest.split_at(byte_at(rest, SCAN_CHARS));
            total += self.tokenizer.encode(slice).len() as i64;
            if total > self.result_limit {
                return self.result_limit + 1;
            }
            rest = after;
        }
        total
    }

    /// `batch_limit(sizes)`: the most each may have for all to fit.
    fn share(&self, sizes: &[i64]) -> i64 {
        let mut sizes: Vec<i64> = sizes.iter().map(|s| (*s).min(self.result_limit)).collect();
        let mut remaining = self.batch_limit;
        if sizes.iter().sum::<i64>() <= remaining {
            return self.result_limit;
        }
        sizes.sort_unstable();
        for (i, size) in sizes.iter().enumerate() {
            let share = remaining / (sizes.len() - i) as i64;
            if *size > share {
                return share;
            }
            remaining -= size;
        }
        self.result_limit
    }

    /// Its start and end, where a tool's output says most, and how much was
    /// left out between.
    fn truncate(&self, text: String, limit: usize) -> String {
        let kept = limit.saturating_sub(self.notice_tokens as usize);
        let head_ids = self.first_ids(&text, kept * 2 / 3);
        let tail_ids = self.last_ids(&text, kept - head_ids.len());
        let (head, tail) = (self.decode(&head_ids), self.decode(&tail_ids));
        let shown = head.chars().count() + tail.chars().count();
        match text.chars().count().checked_sub(shown) {
            None | Some(0) => text,
            Some(omitted) => format!("{head}{}{tail}", omission_notice(omitted)),
        }
    }

    fn first_ids(&self, text: &str, count: usize) -> Vec<u32> {
        let mut ids = Vec::new();
        let mut rest = text;
        while ids.len() < count && !rest.is_empty() {
            let (slice, after) = rest.split_at(byte_at(rest, SCAN_CHARS));
            ids.extend(self.tokenizer.encode(slice));
            rest = after;
        }
        ids.truncate(count);
        ids
    }

    fn last_ids(&self, text: &str, count: usize) -> Vec<u32> {
        let mut ids = Vec::new();
        let mut rest = text;
        while ids.len() < count && !rest.is_empty() {
            let start = rest
                .char_indices()
                .rev()
                .nth(SCAN_CHARS - 1)
                .map_or(0, |(at, _)| at);
            let (before, slice) = rest.split_at(start);
            let mut encoded = self.tokenizer.encode(slice);
            encoded.append(&mut ids);
            ids = encoded;
            rest = before;
        }
        ids.split_off(ids.len().saturating_sub(count))
    }

    /// `decode(token_ids).scrub("")`: a character cut in two is left out.
    fn decode(&self, ids: &[u32]) -> String {
        self.tokenizer.decode(ids).replace('\u{fffd}', "")
    }
}

/// Where the text's first `chars` characters end.
fn byte_at(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(input_budget: i64) -> ToolResultGuard {
        let dir = std::path::Path::new("");
        let tokenizer = Tokenizer::for_class("DiscourseAi::Tokenizer::OpenAiTokenizer", dir)
            .expect("the vocabulary built in");
        ToolResultGuard::new(tokenizer, input_budget)
    }

    #[test]
    fn a_large_result_keeps_its_start_and_end() {
        let g = guard(1000);
        let words: Vec<String> = (0..2000).map(|i| format!("w{i}")).collect();
        let long = words.join(" ");
        let capped = g.cap(vec!["small".into(), long.clone()]);
        assert_eq!(capped[0], "small");
        assert!(capped[1].starts_with("w0 w1 "), "{}", capped[1]);
        assert!(capped[1].ends_with("w1999"), "{}", capped[1]);
        assert!(g.tokenizer.size(&capped[1]) <= 252);
        // The notice counts what is missing.
        let (head, rest) = capped[1].split_once("\n[… ").unwrap();
        let (count, rest) = rest.split_once(" characters omitted").unwrap();
        let tail = rest.split_once("]\n").unwrap().1;
        assert_eq!(
            count.parse::<usize>().unwrap(),
            long.len() - head.len() - tail.len()
        );
    }

    #[test]
    fn a_batch_shares_its_room_and_only_the_largest_shrink() {
        let g = guard(2000);
        // At most 500 each and 1000 together.
        assert_eq!(g.share(&[100, 200, 300]), 500);
        assert_eq!(g.share(&[100, 500, 500, 500]), 300);
        assert_eq!(g.share(&[501, 501]), 500);
        assert_eq!(g.capped_size(&"word ".repeat(5000)), 501);
        // Where a result's share is less than the notice, it stays whole.
        let text = "word ".repeat(100);
        assert_eq!(
            guard(8).cap(vec![text.clone()]),
            std::slice::from_ref(&text)
        );
        assert_eq!(guard(0).cap(vec![text.clone()]), [text]);
    }
}
