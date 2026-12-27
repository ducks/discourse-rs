//! `max_response_tokens:` (llm.rb): a cap on the text a completion answers
//! with. The text is trimmed at it and a stream ended there; thinking, tool
//! calls and structured output do not count.

use super::partials::{Output, Partial};
use crate::plugins::ai::tokenizer::Tokenizer;

pub struct ResponseLimiter {
    limit: i64,
    tokenizer: Tokenizer,
    /// `SiteSetting.ai_strict_token_counting`
    strict: bool,
    /// The text let through. All of it is counted each time: the tokens of
    /// a text are not those of its pieces.
    visible: String,
    pub tripped: bool,
}

impl ResponseLimiter {
    pub fn new(limit: i64, tokenizer: Tokenizer, strict: bool) -> ResponseLimiter {
        ResponseLimiter {
            limit,
            tokenizer,
            strict,
            visible: String::new(),
            tripped: false,
        }
    }

    /// The part of the next piece of text that is within the limit, None
    /// when nothing is left of it.
    pub fn push(&mut self, text: &str) -> Option<String> {
        if self.tripped {
            return None;
        }
        let candidate = format!("{}{text}", self.visible);
        if self.fits(&candidate) {
            self.visible = candidate;
            return Some(text.to_string());
        }
        self.tripped = true;
        let trimmed = self
            .tokenizer
            .truncate(&candidate, self.limit as f64, self.strict);
        let shown = self.visible.chars().count();
        let forwarded: String = trimmed.chars().skip(shown).collect();
        self.visible = trimmed;
        (!forwarded.is_empty()).then_some(forwarded)
    }

    fn fits(&self, text: &str) -> bool {
        i64::try_from(self.tokenizer.size(text)).is_ok_and(|size| size <= self.limit)
    }

    /// `truncate_response_result`: a whole answer within the limit, and
    /// whether it was over it.
    pub fn truncate(mut self, output: Output) -> (Output, bool) {
        let text: String = output
            .0
            .iter()
            .filter_map(|p| match p {
                Partial::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        if self.fits(&text) {
            return (output, false);
        }
        let parts = output
            .0
            .into_iter()
            .filter_map(|p| match p {
                Partial::Text(t) => self.push(&t).map(Partial::Text),
                other => Some(other),
            })
            .collect();
        (Output(parts), true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limiter(limit: i64) -> ResponseLimiter {
        let dir = std::path::Path::new("");
        let tokenizer = Tokenizer::for_class("DiscourseAi::Tokenizer::OpenAiTokenizer", dir)
            .expect("the vocabulary built in");
        ResponseLimiter::new(limit, tokenizer, false)
    }

    #[test]
    fn a_stream_is_trimmed_where_it_crosses_the_limit() {
        let mut l = limiter(3);
        assert_eq!(l.push("one two").as_deref(), Some("one two"));
        assert_eq!(l.push(" three four five").as_deref(), Some(" three"));
        assert!(l.tripped);
        assert_eq!(l.push(" six"), None);
    }

    #[test]
    fn a_whole_answer_keeps_what_is_not_text() {
        let text = |t: &str| Partial::Text(t.to_string());
        let (out, over) = limiter(2).truncate(Output(vec![text("one two three"), text("four")]));
        assert!(over);
        assert_eq!(out.0, vec![text("one two")]);
        let (out, over) = limiter(9).truncate(Output(vec![text("one"), text(" two")]));
        assert!(!over);
        assert_eq!(out.0.len(), 2);
    }
}
