//! `PromptHints` (prompt_hints.rb): what the bot tells a model between
//! turns, which is no request of the user's.

use super::prompt::{Content, Message, MessageType};

pub const TOKEN_BUDGET_FINAL_ANSWER_HINT: &str = "[The turn work allowance has been reached — no further tool calls are available.]\n\
     Answer directly from what you have; do not spend tokens deliberating at length.\n\
     Provide your final response now using the information already gathered.\n\
     Do not describe additional tool calls or future work as though you will perform them.\n\
     If the task is not fully complete, clearly state what was accomplished\n\
     and what still needs to be done so the user can continue in a follow-up message.";
pub const TOOL_INVOCATION_BUDGET_FINAL_ANSWER_HINT: &str = "[The tool invocation limit has been reached — no further tool calls are available.]\n\
     Answer directly from what you have; do not spend tokens deliberating at length.\n\
     Provide your final response now using the information already gathered.\n\
     If the evidence is insufficient, say so instead of attempting another tool call.";
pub const COMPLETION_LIMIT_FINAL_ANSWER_HINT: &str = "[The shared completion safety limit has been reached — no further tool calls are available.]\n\
     Answer directly from what you have; do not spend tokens deliberating at length.\n\
     Provide one final response using the information already gathered.";
pub const MCP_FAILURE_FINAL_ANSWER_HINT: &str = "[Repeated MCP tool failures have stopped further tool calls for this turn.]\n\
     Provide a concise final answer explaining the actual error and what remains undone.\n\
     Do not claim success without successful tool evidence. Do not repeat or promise more calls.";
pub const LEGACY_BUDGET_EXHAUSTED_HINT: &str = "[Turn budget exhausted — you cannot call any more tools.]\n\
     Answer directly from what you have; do not spend tokens deliberating at length.\n\
     Provide your final response using the information already gathered.\n\
     If the task is not fully complete, clearly state what was accomplished\n\
     and what still needs to be done so the user can continue in a follow-up message.";
pub const TOOL_DISCOVERY_RETRY_HINT: &str = "A tool you requested is not loaded for this reply. Call tool_discovery with its exact name before using it.";
pub const TOOL_DISCOVERY_LOADED_RETRY_HINT: &str = "The tools you requested may now be available. Check your tool list and repeat the calls you still need. Use tool_discovery for other tools.";
pub const TOOL_DISCOVERY_CORRECTION_HINT: &str = "A tool you requested is unavailable. Use a tool already in your tool list, or call tool_discovery with a short description of what you need.\n\
     If you have enough information, answer directly.";
pub const TOOL_DISCOVERY_FINAL_ANSWER_HINT: &str = "[Tool discovery could not complete the requested tool call. No further tool calls are available.]\n\
     Provide a final answer using the information you have. Say what you could not complete.";
const TRANSIENT_HINTS: [&str; 9] = [
    TOKEN_BUDGET_FINAL_ANSWER_HINT,
    TOOL_INVOCATION_BUDGET_FINAL_ANSWER_HINT,
    COMPLETION_LIMIT_FINAL_ANSWER_HINT,
    MCP_FAILURE_FINAL_ANSWER_HINT,
    LEGACY_BUDGET_EXHAUSTED_HINT,
    TOOL_DISCOVERY_RETRY_HINT,
    TOOL_DISCOVERY_LOADED_RETRY_HINT,
    TOOL_DISCOVERY_CORRECTION_HINT,
    TOOL_DISCOVERY_FINAL_ANSWER_HINT,
];

/// `transient_hint?(message)`. A hint in an older saved prompt is known
/// only by its text, which a user who is named may quote.
pub fn transient_hint(message: &Message) -> bool {
    let blank = |s: &Option<String>| s.as_deref().is_none_or(crate::ruby::is_blank);
    message.kind == MessageType::User
        && blank(&message.id)
        && blank(&message.name)
        && matches!(&message.content, Content::Text(t) if TRANSIENT_HINTS.contains(&t.as_str()))
}
