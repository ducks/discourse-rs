//! `DiscourseAi::Completions::ExecutionContext` (execution_context.rb):
//! what a caller learns of its completions besides their answers, and what
//! the completions of a bot's turn count against.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::json;

use super::partials::Partial;
use super::prompt::rails_json;
use super::upload_encoder::{UploadSkip, record_skip};
use super::work_budget::{CompletionCount, WorkBudget};
use crate::plugins::ai::audit_log::AuditLog;
use crate::plugins::ai::tokenizer::Tokenizer;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What one turn of a bot may do (`work_budget`, `work_execution_state`).
#[derive(Debug)]
pub struct Turn {
    pub budget: WorkBudget,
    pub completions: CompletionCount,
}

#[derive(Debug, Default)]
pub struct ExecutionContext {
    skips: Mutex<Vec<UploadSkip>>,
    pub usage: Arc<TokenUsage>,
    turn: OnceLock<Turn>,
    root_reply_completed: AtomicBool,
}

impl ExecutionContext {
    /// That of a turn taken up again, with what it had cost.
    pub fn resumed(turn: Turn, usage: TokenUsage) -> ExecutionContext {
        ExecutionContext {
            usage: Arc::new(usage),
            turn: OnceLock::from(turn),
            ..ExecutionContext::default()
        }
    }

    /// `for_new_turn`: the tokens go on being counted, the budget is new.
    pub fn for_new_turn(&self) -> ExecutionContext {
        ExecutionContext {
            usage: Arc::clone(&self.usage),
            ..ExecutionContext::default()
        }
    }

    /// The turn, begun with that budget unless it already was.
    pub fn begin_turn(&self, budget: i64) -> &Turn {
        self.turn.get_or_init(|| Turn {
            budget: WorkBudget::new(budget),
            completions: CompletionCount::default(),
        })
    }

    pub fn turn(&self) -> Option<&Turn> {
        self.turn.get()
    }

    pub fn root_reply_completed(&self) -> bool {
        self.root_reply_completed.load(Ordering::SeqCst)
    }

    pub fn complete_root_reply(&self) {
        self.root_reply_completed.store(true, Ordering::SeqCst);
    }

    /// `upload_skips`: the uploads left out of the prompts so far.
    pub fn upload_skips(&self) -> Vec<UploadSkip> {
        locked(&self.skips).clone()
    }

    pub fn record_skips(&self, skips: Vec<UploadSkip>) {
        let mut all = locked(&self.skips);
        for s in skips {
            record_skip(&mut all, s.upload_id, &s.filename, &s.message);
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tokens {
    request: i64,
    response: i64,
    preparation: i64,
}

/// `DiscourseAi::Completions::TokenUsageTracker`: what the completions
/// cost, those read from a cache at a tenth.
#[derive(Debug, Default)]
pub struct TokenUsage(Mutex<Tokens>);

impl TokenUsage {
    /// `new(base_request:, base_response:, base_preparation:)`
    pub fn starting_at(request: i64, response: i64, preparation: i64) -> TokenUsage {
        TokenUsage(Mutex::new(Tokens {
            request,
            response,
            preparation,
        }))
    }

    /// `add_from_audit_log(log, preparation:)`
    pub fn add(&self, log: &AuditLog, preparation: bool) {
        let count = |v: Option<i64>| v.unwrap_or(0);
        let estimate = |payload: &str| payload.len().div_ceil(3) as i64;
        let mut request = count(log.request_tokens)
            + count(log.cache_write_tokens)
            + (count(log.cache_read_tokens) as f64 * 0.1) as i64;
        if request <= 0 {
            request = estimate(&log.raw_request_payload);
        }
        let mut response = count(log.response_tokens);
        if response <= 0 {
            response = estimate(log.raw_response_payload.as_deref().unwrap_or_default());
        }
        let mut tokens = locked(&self.0);
        tokens.request += request;
        tokens.response += response;
        if preparation {
            tokens.preparation += request + response;
        }
    }

    pub fn request(&self) -> i64 {
        locked(&self.0).request
    }

    pub fn response(&self) -> i64 {
        locked(&self.0).response
    }

    /// `preparation_tokens`: those spent on summaries.
    pub fn preparation(&self) -> i64 {
        locked(&self.0).preparation
    }

    pub fn total(&self) -> i64 {
        let tokens = *locked(&self.0);
        tokens.request + tokens.response
    }
}

/// `DiscourseAi::Completions::GeneratedOutput`: what a model wrote, without
/// the signatures and envelopes it came in.
#[derive(Debug, Default)]
pub struct GeneratedOutput {
    text: String,
    thinking: String,
    pending_thinking: String,
    /// Each call as it last was, by its id.
    tools: Vec<(Option<String>, String)>,
}

impl GeneratedOutput {
    pub fn push(&mut self, part: &Partial) {
        match part {
            Partial::Text(text) => self.text.push_str(text),
            Partial::Structured(output) => self.text = output.lock().raw().to_string(),
            Partial::ToolCall(call) => {
                let written = rails_json(&json!({
                    "name": call.name, "arguments": call.parameters,
                }));
                match self.tools.iter_mut().find(|(id, _)| *id == call.id) {
                    Some((_, known)) => *known = written,
                    None => self.tools.push((call.id.clone(), written)),
                }
            }
            Partial::Thinking(thinking) => {
                let message = thinking.message.as_deref().unwrap_or_default();
                if thinking.partial {
                    self.pending_thinking.push_str(message);
                } else {
                    let pending = std::mem::take(&mut self.pending_thinking);
                    self.thinking.push_str(if crate::ruby::is_blank(message) {
                        &pending
                    } else {
                        message
                    });
                }
            }
            Partial::Media { .. } | Partial::Thoughts(_) => {}
        }
    }

    pub fn size(&self, tokenizer: Tokenizer) -> i64 {
        let thinking = format!("{}{}", self.thinking, self.pending_thinking);
        let tools: usize = self.tools.iter().map(|(_, t)| tokenizer.size(t)).sum();
        (tokenizer.size(&self.text) + tokenizer.size(&thinking) + tools) as i64
    }
}

/// One completion's output, counted once against the turn's budget
/// (`settle_generation`): by what the provider says it wrote, else by what
/// was seen of it.
#[derive(Debug)]
pub struct Settling {
    budget: WorkBudget,
    tokenizer: Tokenizer,
    output: Mutex<GeneratedOutput>,
    settled: AtomicBool,
}

impl Settling {
    pub fn new(budget: WorkBudget, tokenizer: Tokenizer) -> Settling {
        Settling {
            budget,
            tokenizer,
            output: Mutex::default(),
            settled: AtomicBool::new(false),
        }
    }

    pub fn push(&self, part: &Partial) {
        locked(&self.output).push(part);
    }

    /// What the last request read, in place of what the caller was given
    /// when that is nothing or not all of it.
    pub fn replace(&self, read: GeneratedOutput, success: bool) {
        let mut output = locked(&self.output);
        if (!success || output.size(self.tokenizer) == 0) && read.size(self.tokenizer) > 0 {
            *output = read;
        }
    }

    pub fn settle(&self, tokens: Option<i64>, complete: bool) {
        if self.settled.load(Ordering::SeqCst) {
            return;
        }
        let seen = locked(&self.output).size(self.tokenizer);
        let mut measured = tokens.filter(|t| *t > 0).unwrap_or(seen);
        // A stream cut short may have told its usage before all of it.
        if !complete {
            measured = measured.max(seen);
        }
        if measured > 0 {
            self.settled.store(true, Ordering::SeqCst);
            self.budget.debit_new(measured);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::ai::completions::partials::Thinking;

    fn tokenizer() -> Tokenizer {
        let dir = std::path::Path::new("");
        Tokenizer::for_class("DiscourseAi::Tokenizer::OpenAiTokenizer", dir)
            .expect("the vocabulary built in")
    }

    fn settling(limit: i64) -> (WorkBudget, Settling) {
        let budget = WorkBudget::new(limit);
        (budget.clone(), Settling::new(budget, tokenizer()))
    }

    #[test]
    fn a_completion_is_counted_once_by_what_its_provider_says() {
        let (budget, settling) = settling(1000);
        settling.push(&Partial::Text("one two three".into()));
        settling.settle(Some(40), true);
        settling.settle(None, true);
        assert_eq!(budget.used(), 40);
    }

    #[test]
    fn one_cut_short_counts_at_least_what_was_seen() {
        let (budget, early) = settling(1000);
        early.push(&Partial::Text("one two three".into()));
        early.settle(Some(1), false);
        assert_eq!(budget.used(), 3);
        // Nothing seen and nothing told is left for later.
        let (budget, none) = settling(1000);
        none.settle(None, false);
        none.push(&Partial::Text("one two".into()));
        none.settle(None, true);
        assert_eq!(budget.used(), 2);
    }

    #[test]
    fn thinking_counts_whether_or_not_it_was_finished() {
        let think = |message: &str, partial| {
            let message = (!message.is_empty()).then(|| message.to_string());
            Partial::Thinking(Thinking::new(message, partial, serde_json::Map::new()))
        };
        let mut output = GeneratedOutput::default();
        output.push(&think("one two", true));
        assert_eq!(output.size(tokenizer()), 2);
        output.push(&think("", false));
        assert_eq!(output.size(tokenizer()), 2);
        output.push(&think(" three", false));
        assert_eq!(output.size(tokenizer()), 3);
    }

    #[test]
    fn a_new_turn_keeps_the_tokens_counted() {
        let context = ExecutionContext::default();
        assert_eq!(context.begin_turn(10).budget.remaining(), 10);
        assert_eq!(context.begin_turn(99).budget.remaining(), 10);
        let log = AuditLog {
            request_tokens: Some(100),
            cache_read_tokens: Some(55),
            raw_response_payload: Some("1234".into()),
            ..AuditLog::default()
        };
        context.usage.add(&log, true);
        let next = context.for_new_turn();
        assert!(next.turn().is_none());
        assert_eq!((next.usage.request(), next.usage.response()), (105, 2));
        assert_eq!((next.usage.preparation(), next.usage.total()), (107, 107));
    }
}
