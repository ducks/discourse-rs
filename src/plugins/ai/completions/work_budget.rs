//! `DiscourseAi::Completions::TurnWorkBudget` (turn_work_budget.rb): the
//! new output and evidence one turn of a bot may cost, its subagents'
//! included. It counts neither requests nor money.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};

use super::thinking_config::response_allowance;

pub const MAX_FINAL_ANSWER_TOKENS: i64 = 2048;
/// Room to think on top of the final answer, for a model that cannot
/// but do so.
const MAX_FINAL_THINKING_ALLOWANCE: i64 = 2048;
/// What a completion without a ceiling is taken to need.
const PLANNING_RESERVE_TOKENS: i64 = 2500;

#[derive(Debug)]
struct Node {
    limit: i64,
    used: i64,
    reserved: i64,
    parent: Option<usize>,
}

#[derive(Debug, Default)]
struct Tree {
    nodes: Vec<Node>,
    events: HashSet<String>,
    final_answer_claimed: bool,
}

impl Tree {
    /// The budget and those it is part of.
    fn ancestors(&self, node: usize) -> Vec<usize> {
        let mut out = vec![node];
        while let Some(parent) = self.nodes[out[out.len() - 1]].parent {
            out.push(parent);
        }
        out
    }

    fn available(&self, node: usize) -> i64 {
        let left = |n: usize| {
            let n = &self.nodes[n];
            n.limit - n.used - n.reserved
        };
        let least = self.ancestors(node).into_iter().map(left).min();
        least
            .unwrap_or_default()
            .clamp(0, self.nodes[node].limit.max(0))
    }
}

#[derive(Debug, Clone)]
pub struct WorkBudget {
    tree: Arc<Mutex<Tree>>,
    node: usize,
}

/// Output set aside for a completion under way.
#[derive(Debug)]
#[must_use = "a reservation is held until it is released"]
pub struct Reservation {
    tokens: i64,
    node: usize,
}

/// Why no output was set aside (`ContextPreparation::Error`'s reasons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    FinalOutputLimit,
    TurnBudgetExhausted,
}

impl Refused {
    pub fn reason(self) -> &'static str {
        match self {
            Refused::FinalOutputLimit => "final_output_limit",
            Refused::TurnBudgetExhausted => "turn_budget_exhausted",
        }
    }
}

/// The part of a completion's options the budget decides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ceilings {
    pub max_tokens: Option<i64>,
    pub max_tokens_is_total: bool,
    pub max_response_tokens: Option<i64>,
    pub thinking_effort: Option<String>,
}

/// What a completion is for.
#[derive(Debug, Clone, Copy, Default)]
pub struct Generation {
    /// It is to answer now, with what it has.
    pub is_final: bool,
    /// It may call tools, whose results need room too.
    pub tools: bool,
    /// It is the turn's own, not a subagent's.
    pub root: bool,
}

impl WorkBudget {
    pub fn new(limit: i64) -> WorkBudget {
        let node = Node {
            limit,
            used: 0,
            reserved: 0,
            parent: None,
        };
        WorkBudget {
            tree: Arc::new(Mutex::new(Tree {
                nodes: vec![node],
                ..Tree::default()
            })),
            node: 0,
        }
    }

    /// `child(limit:)`: a subagent's, which counts against this one too.
    pub fn child(&self, limit: i64) -> WorkBudget {
        let mut tree = self.lock();
        tree.nodes.push(Node {
            limit,
            used: 0,
            reserved: 0,
            parent: Some(self.node),
        });
        WorkBudget {
            tree: Arc::clone(&self.tree),
            node: tree.nodes.len() - 1,
        }
    }

    /// `snapshot`, of a turn's own budget with nothing under way.
    pub fn snapshot(&self) -> Value {
        let tree = self.lock();
        let root = &tree.nodes[0];
        json!({
            "limit": root.limit,
            "used": root.used,
            "event_ids": tree.events,
            "final_answer_claimed": tree.final_answer_claimed,
        })
    }

    /// `new(**snapshot)`; None when it is not one.
    pub fn restore(snapshot: &Value) -> Option<WorkBudget> {
        let limit = snapshot["limit"].as_i64().filter(|l| *l > 0)?;
        let used = snapshot["used"].as_i64().filter(|u| *u >= 0)?;
        let events = snapshot["event_ids"].as_array()?;
        let budget = WorkBudget::new(limit);
        {
            let mut tree = budget.lock();
            tree.nodes[0].used = used;
            tree.events = events
                .iter()
                .filter_map(|e| e.as_str().map(str::to_string))
                .collect();
            tree.final_answer_claimed = snapshot["final_answer_claimed"].as_bool()?;
        }
        Some(budget)
    }

    fn lock(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn used(&self) -> i64 {
        self.lock().nodes[self.node].used
    }

    pub fn remaining(&self) -> i64 {
        self.lock().available(self.node)
    }

    /// `debit(tokens, event_id:)`: an event is counted once.
    pub fn debit(&self, tokens: i64, event_id: &str) -> bool {
        let mut tree = self.lock();
        if !tree.events.insert(event_id.to_string()) {
            return false;
        }
        for node in tree.ancestors(self.node) {
            tree.nodes[node].used += tokens.max(0);
        }
        true
    }

    /// A debit of its own, never made before.
    pub fn debit_new(&self, tokens: i64) {
        self.debit(tokens, &crate::auth::oauth2::random_hex(16));
    }

    /// `generation_options(options, maximum:, final:, tools:, root:)`: the
    /// ceilings a completion gets, `maximum` being the caller's or the
    /// model's, and `thinking_allowance` the room it needs to think.
    pub fn ceilings(
        &self,
        asked: &Ceilings,
        thinking_allowance: Option<i64>,
        maximum: Option<i64>,
        generation: Generation,
    ) -> Ceilings {
        let Generation {
            is_final,
            tools,
            root,
        } = generation;
        let mut out = asked.clone();
        let mut maximum = maximum;
        let visible = asked.max_response_tokens.filter(|m| *m > 0);
        if is_final {
            let total = MAX_FINAL_ANSWER_TOKENS + MAX_FINAL_THINKING_ALLOWANCE;
            maximum = Some(maximum.unwrap_or(total).min(total));
        } else if let Some(visible) = visible {
            // A cap on the answer is not one on the thinking before it.
            let allowance = thinking_allowance.unwrap_or_else(|| {
                asked
                    .thinking_effort
                    .as_deref()
                    .map_or(0, response_allowance)
            });
            let derived = visible + allowance;
            maximum = Some(maximum.map_or(derived, |m| m.min(derived)));
        }
        match maximum {
            Some(mut max) => {
                let available = self.remaining();
                if !is_final || !root {
                    max = max.min(available);
                }
                if !is_final && tools {
                    max = max.min((available / 2).max(1));
                }
                maximum = Some(max);
                out.max_tokens = Some(max);
                out.max_tokens_is_total = true;
            }
            // Without a ceiling the provider is sent none; what it wrote is
            // counted after.
            None => {
                out.max_tokens = None;
                out.max_tokens_is_total = false;
            }
        }
        if is_final {
            let answer = visible
                .unwrap_or(MAX_FINAL_ANSWER_TOKENS)
                .min(MAX_FINAL_ANSWER_TOKENS);
            out.max_response_tokens = Some(maximum.map_or(answer, |m| answer.min(m)));
            out.thinking_effort = Some("none".into());
        }
        out
    }

    /// `reserve_generation_output(provider_output, max_tokens:, final:,
    /// root:)`: None when the turn's final answer was already given.
    pub fn reserve_generation(
        &self,
        provider_output: i64,
        max_tokens: Option<i64>,
        generation: Generation,
    ) -> Result<Option<Reservation>, Refused> {
        // An estimate must not take all that is left from the helpers the
        // completion calls.
        let maximum = match max_tokens {
            None => provider_output.min(PLANNING_RESERVE_TOKENS),
            Some(max) => provider_output.max(max),
        };
        let last = generation.is_final && generation.root;
        if generation.is_final && max_tokens.is_some_and(|max| provider_output > max) {
            return Err(Refused::FinalOutputLimit);
        }
        let overshoot = generation.root || max_tokens.is_none();
        let Some(reservation) = self.reserve(maximum, last, overshoot) else {
            return Err(Refused::TurnBudgetExhausted);
        };
        if last && !self.claim_final_answer() {
            self.release(reservation);
            return Ok(None);
        }
        Ok(Some(reservation))
    }

    /// `reserve_output(maximum, final:, allow_overshoot:)`: what is left
    /// when that is less, for those allowed to run over; the turn's final
    /// answer is always set aside whole.
    fn reserve(&self, maximum: i64, last: bool, overshoot: bool) -> Option<Reservation> {
        let mut tree = self.lock();
        let available = tree.available(self.node);
        if !last && !overshoot && maximum > available {
            return None;
        }
        let tokens = if last && self.node == 0 {
            maximum
        } else {
            maximum.min(available)
        };
        if tokens <= 0 {
            return None;
        }
        for node in tree.ancestors(self.node) {
            tree.nodes[node].reserved += tokens;
        }
        Some(Reservation {
            tokens,
            node: self.node,
        })
    }

    /// `release_output(reservation)`
    pub fn release(&self, reservation: Reservation) {
        let mut tree = self.lock();
        for node in tree.ancestors(reservation.node) {
            tree.nodes[node].reserved -= reservation.tokens;
        }
    }

    /// `claim_final_answer`: a turn gives one.
    fn claim_final_answer(&self) -> bool {
        let mut tree = self.lock();
        self.node == 0 && !std::mem::replace(&mut tree.final_answer_claimed, true)
    }
}

/// `DiscourseAi::Agents::SubagentExecutionState`: how many completions one
/// turn makes, its subagents' included, the last kept for its answer.
#[derive(Debug, Default)]
pub struct CompletionCount(Mutex<u32>);

const MAX_COMPLETIONS: u32 = 300;

impl CompletionCount {
    /// Those of a turn taken up again.
    pub fn starting_at(count: u32) -> CompletionCount {
        CompletionCount(Mutex::new(count))
    }

    /// `completion_count`
    /// `completion_available?`: one besides the last.
    pub fn available(&self) -> bool {
        self.get() < MAX_COMPLETIONS - 1
    }

    pub fn get(&self) -> u32 {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `reserve_completion`
    pub fn reserve(&self) -> bool {
        self.reserve_below(MAX_COMPLETIONS - 1)
    }

    /// `reserve_root_final_completion`
    pub fn reserve_final(&self) -> bool {
        self.reserve_below(MAX_COMPLETIONS)
    }

    fn reserve_below(&self, limit: u32) -> bool {
        let mut count = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if *count >= limit {
            return false;
        }
        *count += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: Generation = Generation {
        is_final: false,
        tools: false,
        root: true,
    };
    const LAST: Generation = Generation {
        is_final: true,
        tools: false,
        root: true,
    };

    #[test]
    fn work_is_counted_once_and_against_the_parent() {
        let root = WorkBudget::new(1000);
        let child = root.child(300);
        assert!(child.debit(200, "a"));
        assert!(!root.debit(200, "a"));
        assert_eq!((root.used(), child.used()), (200, 200));
        assert_eq!((root.remaining(), child.remaining()), (800, 100));
        // A child has no more than its parent has left.
        root.debit(750, "b");
        assert_eq!(child.remaining(), 50);
        root.debit(5000, "c");
        assert_eq!(root.remaining(), 0);
    }

    #[test]
    fn a_reservation_is_held_until_released() {
        let root = WorkBudget::new(1000);
        let child = root.child(400);
        let subagent = Generation::default();
        let held = child.reserve_generation(300, Some(300), subagent).unwrap();
        assert_eq!((root.remaining(), child.remaining()), (700, 100));
        assert_eq!(
            child.reserve_generation(200, Some(200), subagent).err(),
            Some(Refused::TurnBudgetExhausted)
        );
        child.release(held.unwrap());
        assert_eq!((root.remaining(), child.remaining()), (1000, 400));
        // The turn's own may run over, but takes no more than is left.
        let held = root.reserve_generation(5000, Some(5000), ROOT).unwrap();
        assert_eq!(root.remaining(), 0);
        root.release(held.unwrap());
        // Without a ceiling only an estimate is set aside.
        let large = WorkBudget::new(10_000);
        let held = large.reserve_generation(9000, None, ROOT).unwrap();
        assert_eq!(large.remaining(), 7500);
        large.release(held.unwrap());
    }

    #[test]
    fn a_turn_answers_once_even_with_nothing_left() {
        let root = WorkBudget::new(100);
        root.debit(100, "all");
        assert_eq!(
            root.reserve_generation(10, Some(10), ROOT).err(),
            Some(Refused::TurnBudgetExhausted)
        );
        assert_eq!(
            root.reserve_generation(20, Some(10), LAST).err(),
            Some(Refused::FinalOutputLimit)
        );
        let held = root.reserve_generation(10, Some(10), LAST).unwrap();
        root.release(held.unwrap());
        assert!(
            root.reserve_generation(10, Some(10), LAST)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn ceilings_come_from_the_caller_the_model_and_what_is_left() {
        let budget = WorkBudget::new(10_000);
        let none = Ceilings::default();
        assert_eq!(budget.ceilings(&none, None, None, ROOT), none);
        let capped = budget.ceilings(&none, None, Some(50_000), ROOT);
        assert_eq!(capped.max_tokens, Some(10_000));
        assert!(capped.max_tokens_is_total);
        // Half is kept for what the tools find.
        let tools = Generation {
            tools: true,
            ..ROOT
        };
        let capped = budget.ceilings(&none, None, Some(50_000), tools);
        assert_eq!(capped.max_tokens, Some(5000));
        // An answer's cap leaves room to think.
        let short = Ceilings {
            max_response_tokens: Some(100),
            ..Ceilings::default()
        };
        let capped = budget.ceilings(&short, Some(1024), None, ROOT);
        assert_eq!(
            (capped.max_tokens, capped.max_response_tokens),
            (Some(1124), Some(100))
        );
        // The final answer is short, whatever is left.
        budget.debit(10_000, "all");
        let last = budget.ceilings(&none, None, None, LAST);
        assert_eq!(last.max_tokens, Some(4096));
        assert_eq!(last.max_response_tokens, Some(2048));
        assert_eq!(last.thinking_effort.as_deref(), Some("none"));
        let last = budget.ceilings(&short, None, Some(60), LAST);
        assert_eq!(last.max_response_tokens, Some(60));
    }

    #[test]
    fn the_last_completion_is_the_answers() {
        let count = CompletionCount::default();
        while count.reserve() {}
        assert_eq!(count.get(), 299);
        assert!(count.reserve_final());
        assert!(!count.reserve_final());
    }
}
