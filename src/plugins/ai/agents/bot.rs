//! `DiscourseAi::Agents::Bot#reply` (lib/agents/bot.rb): an agent's answer
//! to a conversation. The model is asked again with what its tools found
//! until it answers without calling one, or until the turn's budget, its
//! completions or its tools' limits run out, when it is asked for a last
//! answer.
//!
//! What a tool does is the caller's to say (`Tools`): `Builtin` runs the
//! site's own that are ported, once approved when they need it (`approvals`).
//! The rest come with ROADMAP 202b6, with those that stream their arguments
//! and the subagents; the custom ones with 202b8, and MCP servers' with 202f.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tokio::sync::mpsc;

use super::approvals;
use super::bot_context::BotContext;
use super::runtime::{Agent, RuntimeTool};
use crate::AppError;
use crate::plugins::ai::completions::cancel_manager::CancelManager;
use crate::plugins::ai::completions::capacity::Measure;
use crate::plugins::ai::completions::context_preparation::{
    ContextError, ContextPreparation, Maintenance, Prepared,
};
use crate::plugins::ai::completions::endpoints::OutputOptions;
use crate::plugins::ai::completions::history_snapshot::{Entry, HistorySnapshot, at, put};
use crate::plugins::ai::completions::partials::{Structured, Thinking, ToolCall};
use crate::plugins::ai::completions::prompt::{
    Content, Message, MessageType, Prompt, ToolChoice, deep_merge, merge_text, rails_json,
};
use crate::plugins::ai::completions::thinking_config::ThinkingConfig;
use crate::plugins::ai::completions::tool_definition::ArgumentError;
use crate::plugins::ai::completions::tool_result_guard::ToolResultGuard;
use crate::plugins::ai::completions::work_budget::{Ceilings, Generation};
use crate::plugins::ai::completions::{
    Cx, GenerateOptions, Llm, Partial, checkpoint, dialects, prompt_hints as hints,
};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::tokenizer::Tokenizer;
use crate::site_settings::SiteSettings;

pub const DEFAULT_MAX_TURN_TOKENS: i64 = 500_000;
const MAX_TOOL_CALLS_PER_COMPLETION: usize = 50;
const SUBAGENT_FEATURE_CONTEXT_KEYS: [&str; 4] = [
    "workflow_id",
    "subagent_parent_agent_id",
    "subagent_agent_id",
    "subagent_depth",
];
const VIEW_IMAGE: &str = "view_image";

/// What the reply shows as it comes (the block's `partial, placeholder,
/// type`).
#[derive(Debug, Clone, PartialEq)]
pub enum Update {
    Text(String),
    Structured(Structured),
    /// Thinking, or a tool's work, that is done.
    Thinking(String),
    /// The same under way, each in place of the one before.
    ThinkingPlaceholder(String),
    /// What a running tool shows in the reply, likewise.
    PartialInvoke(String),
    /// What a tool put in the reply.
    CustomRaw(String),
}

pub type OnUpdate<'u> = &'u mut (dyn FnMut(Update) + Send);

/// A tool as the model called it.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub tool: RuntimeTool,
    /// The class's `name`.
    pub name: String,
    pub id: String,
    pub parameters: Map<String, Value>,
    pub provider_data: Map<String, Value>,
    /// The options the agent gives it.
    pub options: Value,
    /// `bot_user`, which it acts as.
    pub bot_user_id: i32,
    /// The model's, which say how much it may be told.
    pub tokenizer: Tokenizer,
    pub max_prompt_tokens: i64,
}

/// What a tool found.
#[derive(Debug, Clone, Default)]
pub struct Found {
    pub result: Value,
    pub details: String,
    /// `custom_raw`: what goes into the reply as it is.
    pub custom_raw: Option<String>,
    /// `!chain_next_response?`: the reply ends with it.
    pub last: bool,
}

pub enum Progress<'p> {
    Text(&'p str),
    /// `render_raw`: shown in the reply.
    Raw(&'p str),
}

/// What runs the tools a model calls.
pub trait Tools: Send + Sync {
    /// Its `summary`, shown while it runs.
    fn summary(&self, cx: &Cx<'_>, call: &Invocation) -> String;

    fn invoke<'t>(
        &'t self,
        cx: &'t Cx<'_>,
        call: &'t Invocation,
        context: &'t mut BotContext,
        progress: &'t mut (dyn for<'p> FnMut(Progress<'p>) + Send),
    ) -> BoxFuture<'t, Result<Found, AppError>>;
}

/// A reply that ended in an error, and what there was of it
/// (`partial_raw_context`).
#[derive(Debug)]
pub struct Failed {
    pub error: AppError,
    pub raw_context: Vec<Entry>,
}

/// `raw_context`: a reply's turns as they are saved, thinking apart until
/// it is given to the turn it led to.
enum Raw {
    Thinking(Thinking),
    Entry(Entry),
}

impl Raw {
    fn is_tool_result(&self) -> bool {
        matches!(self, Raw::Entry(entry) if at(entry, 2) == "tool")
    }
}

/// `Agents::Bot.as(bot_user, agent:, model:)`
pub struct Bot<'a> {
    pub agent: &'a Agent,
    pub model: &'a LlmModel,
    pub username: Option<&'a str>,
    /// `bot_user`, who asks for a tool's approval.
    pub user_id: i32,
    pub tools: &'a dyn Tools,
}

impl Bot<'_> {
    /// `reply(context, llm_args:, &update_blk)`: the reply's turns, as
    /// they are saved with it.
    pub async fn reply(
        &self,
        cx: &Cx<'_>,
        context: &mut BotContext,
        mut snapshot: Option<&mut HistorySnapshot<'_>>,
        llm_args: &GenerateOptions<'_>,
        update: OnUpdate<'_>,
    ) -> Result<Vec<Entry>, Failed> {
        let mut raw = Vec::new();
        let ran = self
            .run(
                cx,
                context,
                snapshot.as_deref_mut(),
                llm_args,
                update,
                &mut raw,
            )
            .await;
        if let Some(execution) = &context.execution_context {
            execution.complete_root_reply();
        }
        let mut entries = embed_thinking(raw);
        let error = match (ran, snapshot.as_deref_mut()) {
            (Ok(()), None) => return Ok(entries),
            (Ok(()), Some(snapshot)) => {
                let stamped = async {
                    let mut conn = cx.pool.acquire().await?;
                    snapshot.stamp(&mut conn, &mut entries).await
                };
                match stamped.await {
                    Ok(()) => return Ok(entries),
                    Err(error) => error,
                }
            }
            (Err(error), _) => error,
        };
        Err(Failed {
            error,
            raw_context: match snapshot {
                Some(snapshot) => snapshot.mark_partial(entries),
                None => entries,
            },
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        cx: &Cx<'_>,
        context: &mut BotContext,
        mut snapshot: Option<&mut HistorySnapshot<'_>>,
        llm_args: &GenerateOptions<'_>,
        update: OnUpdate<'_>,
        raw: &mut Vec<Raw>,
    ) -> Result<(), AppError> {
        let row = &self.agent.row;
        let llm = Llm::proxy(self.model, cx.config.rails_env)
            .ok_or_else(|| ArgumentError("Unknown model".into()))?;
        let budget = context
            .turn_token_budget
            .or(row.max_turn_tokens.map(i64::from))
            .filter(|b| *b > 0)
            .unwrap_or(DEFAULT_MAX_TURN_TOKENS);
        let mut execution = context.execution_context.take().unwrap_or_default();
        if execution.root_reply_completed() {
            execution = Arc::new(execution.for_new_turn());
        }
        context.execution_context = Some(Arc::clone(&execution));
        let turn = execution.begin_turn(budget);
        let cancel = context.cancel.clone();
        if context.user_turn_count.is_none() {
            let asked = context
                .messages
                .iter()
                .filter(|m| m.user_request() && !m.content.text().starts_with(checkpoint::PREFIX));
            context.user_turn_count = Some(asked.count() as i64);
        }

        let mut prompt = {
            let mut conn = cx.pool.acquire().await?;
            self.agent
                .craft_prompt(cx, &mut conn, context, Some(self.model))
                .await?
        };
        let protected = context
            .protected_message_count
            .and_then(|count| prompt.original_message_count().checked_sub(count));
        let mut request = prompt.normalized_user_request_index(protected);

        let mut options = llm_args.clone();
        options.user_id = context.user.as_ref().map(|u| u.id.into());
        let feature_name = context.feature_name.clone();
        options.feature_name = Some(&feature_name);
        options.feature_context = Some(feature_context(
            llm_args.feature_context.as_ref(),
            context.feature_context.as_ref(),
        ));
        options.temperature = self.agent.temperature.or(options.temperature);
        options.top_p = self.agent.top_p.or(options.top_p);
        if let Some(effort) = &row.thinking_effort
            && !crate::ruby::is_blank(effort)
        {
            options.thinking_effort = Some(effort.clone());
        }
        if !context.bypass_response_format
            && let Some(format) = self.agent.response_format.as_ref().and_then(json_schema)
        {
            options.response_format = Some(format);
        }
        let gemini = matches!(
            self.model.provider.as_str(),
            "google" | "gemini_interactions"
        );
        if gemini && context.skip_show_thinking == Some(false) {
            options
                .extra_model_params
                .insert("include_thought_summaries".into(), json!(true));
        }
        options.output = OutputOptions {
            partial_tool_calls: false,
            thinking: true,
        };
        options.admitted = true;
        options.execution_context = Some(&execution);

        let mut measure = Measure::new(cx, &llm).await?;
        measure.response_format.clone_from(&options.response_format);
        let allowance = ThinkingConfig::response_allowance_for(
            &measure.custom,
            options.thinking_effort.as_deref(),
        );
        let asked = Ceilings {
            max_response_tokens: options.max_response_tokens,
            thinking_effort: options.thinking_effort.clone(),
            ..Ceilings::default()
        };
        let maximum = options
            .max_tokens
            .or(self.model.max_output_tokens.map(i64::from));

        // A model that cannot see looks at the images before it must answer
        // with its forced tool.
        let looks_first = self.agent.defers_forced_tool()
            && offers(context, VIEW_IMAGE)
            && !context.image_upload_ids.is_empty();
        let mut force_now = false;
        let mut ongoing = true;
        let mut is_final = false;
        let mut needs_newlines = false;
        let mut tools_exhausted = false;
        let mut recovering_discovery = false;
        let mut correction_used = false;
        let mut discovery_failed = false;
        let mut last_text = String::new();

        // Tool results share what a prompt with nothing in it leaves.
        let probe = Prompt::new(None, vec![Message::new(MessageType::User, ".")]);

        while ongoing && !is_final && !cancel.cancelled() {
            self.agent
                .prepare_next_completion(cx.settings, &mut prompt, context)?;
            let hint = if std::mem::take(&mut tools_exhausted) {
                Some(hints::TOOL_INVOCATION_BUDGET_FINAL_ANSWER_HINT)
            } else if turn.budget.remaining() <= 0 {
                Some(hints::TOKEN_BUDGET_FINAL_ANSWER_HINT)
            } else if discovery_failed {
                Some(hints::TOOL_DISCOVERY_FINAL_ANSWER_HINT)
            } else {
                None
            };
            if let Some(hint) = hint {
                finish_with(&mut prompt, hint);
                is_final = true;
            }
            if prompt.tool_choice != Some(ToolChoice::None) {
                prompt.tool_choice = (!looks_first || force_now)
                    .then(|| self.forced_tool(&prompt, context, force_now))
                    .flatten()
                    .map(ToolChoice::Tool);
            }
            let counted = if is_final {
                turn.completions.reserve_final()
            } else {
                turn.completions.reserve()
            };
            if !counted {
                if is_final {
                    context.completion_limit_reached = true;
                    break;
                }
                finish_with(&mut prompt, hints::COMPLETION_LIMIT_FINAL_ANSWER_HINT);
                is_final = true;
                if !turn.completions.reserve_final() {
                    break;
                }
            }

            let generation = Generation {
                is_final,
                tools: prompt.has_tools() && prompt.tool_choice != Some(ToolChoice::None),
                root: true,
            };
            let ceilings = turn
                .budget
                .ceilings(&asked, Some(allowance), maximum, generation);
            measure.ceilings = ceilings.clone();
            let prepared = ContextPreparation {
                measure: &measure,
                threshold: row.compression_threshold.into(),
            }
            .prepare(
                cx,
                &mut prompt,
                request,
                Maintenance {
                    user_id: options.user_id,
                    cancel: Some(&cancel),
                    execution_context: Some(&execution),
                    completions: Some(&turn.completions),
                    feature_context: options.feature_context.as_ref(),
                },
            )
            .await?;
            if let Prepared::Compressed { request: moved } = prepared {
                request = Some(moved);
                *raw = messages_to_raw(&prompt.messages[1..]);
            }
            if cancel.cancelled() {
                break;
            }
            if let Some(snapshot) = snapshot.as_deref_mut() {
                let mut conn = cx.pool.acquire().await?;
                snapshot.verify(&mut conn).await?;
            }
            let capacity = measure.capacity(cx, &prompt).await?;
            let Some(held) = turn
                .budget
                .reserve_generation(capacity.output, ceilings.max_tokens, generation)
                .map_err(|refused| ContextError::new(refused.reason()))?
            else {
                break;
            };
            options.max_tokens = ceilings.max_tokens;
            options.max_response_tokens = ceilings.max_response_tokens;
            options.thinking_effort = ceilings.thinking_effort;

            let raw_start = raw.len();
            let batch_start = prompt.messages.len();
            let mut batch = Batch {
                bot: self,
                cx,
                context: &mut *context,
                tokenizer: measure.tokenizer,
                cancel: &cancel,
                raw: &mut *raw,
                update: &mut *update,
                is_final,
                needs_newlines,
                messages: Vec::new(),
                evidence: Vec::new(),
                thinking: Vec::new(),
                placeholder: String::new(),
                calls: 0,
                looked: false,
                halted: false,
                exhausted: false,
                missing: Vec::new(),
            };
            let (sender, partials) = mpsc::unbounded_channel();
            // An error in a tool ends the stream, as it does in Rails'
            // block, without cancelling the reply.
            let stop = CancelManager::child(Some(&cancel));
            let (generated, handled) = {
                let options = GenerateOptions {
                    cancel_manager: Some(&stop),
                    ..options.clone()
                };
                let (llm, prompt) = (&llm, &prompt);
                let generate = async move {
                    let mut send = |p: &Partial| {
                        // It is only closed once nothing more is wanted.
                        let _ = sender.send(p.clone());
                    };
                    llm.generate(cx, prompt, &options, Some(&mut send)).await
                };
                let handle = async {
                    let handled = batch.handle_all(partials).await;
                    if handled.is_err() {
                        stop.cancel();
                    }
                    handled
                };
                tokio::join!(generate, handle)
            };
            turn.budget.release(held);
            let Batch {
                needs_newlines: newlines,
                messages,
                evidence,
                calls,
                looked,
                halted,
                exhausted,
                missing,
                ..
            } = batch;
            needs_newlines = newlines;
            if let Some(snapshot) = snapshot.as_deref_mut() {
                let reads = std::mem::take(&mut context.forum_reads);
                snapshot.record(&reads);
            }
            let whole = measure.capacity(cx, &probe).await?.room;
            let room = if whole > 0 { whole } else { measure.window() };
            let guard = ToolResultGuard::new(measure.tokenizer, room);
            let messages = cap_batch(&guard, messages, &mut raw[raw_start..], evidence, |work| {
                turn.budget.debit_new(work);
            });
            messages.into_iter().for_each(|m| prompt.push(m));
            if calls > 1 && self.model.provider == "gemini_interactions" {
                // Gemini reads a result as the end of the signed model step.
                let (mut first, results): (Vec<_>, Vec<_>) = prompt
                    .messages
                    .drain(batch_start..)
                    .partition(|m| m.kind == MessageType::ToolCall);
                first.extend(results);
                prompt.messages.extend(first);
                let (first, results): (Vec<_>, Vec<_>) =
                    raw.drain(raw_start..).partition(|r| !r.is_tool_result());
                raw.extend(first);
                raw.extend(results);
            }
            handled?;
            let output = generated??;

            let found = calls > 0;
            ongoing &= !halted;
            tools_exhausted |= exhausted;
            force_now |= looks_first && looked;
            last_text = output.text();
            if !found && looks_first && !force_now && !is_final {
                force_now = true;
                prompt.tool_choice = None;
                continue;
            }
            let mut retry = None;
            if ongoing
                && !is_final
                && prompt.tool_choice.is_none()
                && !missing.is_empty()
                && let Some(discovery) = &mut context.tool_discovery
            {
                if discovery.load_requested_tools(&missing) {
                    retry = Some(hints::TOOL_DISCOVERY_LOADED_RETRY_HINT);
                } else if !found && !correction_used {
                    correction_used = true;
                    retry = Some(hints::TOOL_DISCOVERY_CORRECTION_HINT);
                }
            }
            let blank = crate::ruby::is_blank(&last_text);
            if retry.is_some() {
                recovering_discovery = true;
            } else if found {
                recovering_discovery &= is_final;
            } else if !is_final && (!missing.is_empty() || (recovering_discovery && blank)) {
                discovery_failed = true;
            } else {
                ongoing = false;
            }
            if !found {
                if ongoing {
                    raw.truncate(raw_start);
                    if !blank {
                        prompt.push(Message::new(MessageType::Model, last_text.as_str()));
                        update(Update::Text("\n\n".into()));
                        needs_newlines = false;
                    }
                }
                if !blank || !(discovery_failed || recovering_discovery) {
                    raw.push(self.said(&last_text));
                }
            }
            if let Some(hint) = retry {
                prompt.push(Message::new(MessageType::User, hint));
            }
        }

        if (discovery_failed || recovering_discovery)
            && !cancel.cancelled()
            && crate::ruby::is_blank(&last_text)
        {
            let text =
                crate::plugins::ai::t(cx.i18n, "discourse_ai.ai_bot.tool_discovery_failed", &[]);
            update(Update::Text(text.clone()));
            raw.push(self.said(&text));
        }
        Ok(())
    }

    fn said(&self, text: &str) -> Raw {
        Raw::Entry(vec![json!(text), json!(self.username)])
    }

    /// `force_tool_if_needed`: the next of the agent's forced tools not yet
    /// called for, for as many of the user's turns as it says. One hidden
    /// in this conversation is not asked for: providers refuse it.
    fn forced_tool(
        &self,
        prompt: &Prompt,
        context: &mut BotContext,
        ignore_count: bool,
    ) -> Option<String> {
        let name = self
            .agent
            .force_tool_use
            .iter()
            .map(RuntimeTool::name)
            .filter(|name| prompt.tools.iter().any(|t| t.name == *name))
            .find(|name| !context.chosen_tools.iter().any(|c| c == name))?
            .to_string();
        let turns = i64::from(self.agent.forced_tool_count);
        if turns > 0 && !ignore_count && context.user_turn_count.unwrap_or(0) > turns {
            return None;
        }
        context.chosen_tools.push(name.clone());
        Some(name)
    }
}

/// Whether the model was given that tool.
fn offers(context: &BotContext, name: &str) -> bool {
    context.runtime_tools.iter().any(|t| t.name() == name)
}

/// The model is to answer now, without another call.
fn finish_with(prompt: &mut Prompt, hint: &str) {
    prompt.push(Message::new(MessageType::User, hint));
    prompt.tool_choice = Some(ToolChoice::None);
}

/// The caller's feature context, with what the bot's says of the agents
/// that called this one.
fn feature_context(asked: Option<&Value>, bot: Option<&Value>) -> Value {
    let mut out = asked
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in SUBAGENT_FEATURE_CONTEXT_KEYS {
        if let Some(value) = bot.and_then(|b| b.get(key)) {
            out.insert(key.into(), value.clone());
        }
    }
    Value::Object(out)
}

/// `build_json_schema(response_format)`; None when no format is asked for.
fn json_schema(format: &Value) -> Option<Value> {
    let formats = format.as_array().filter(|f| !f.is_empty())?;
    let mut properties = Map::new();
    for format in formats.iter().filter(|f| f.is_object()) {
        let Some(key) = format["key"].as_str().filter(|k| !crate::ruby::is_blank(k)) else {
            continue;
        };
        let mut kind = json!({ "type": format["type"] });
        if format["type"] == "array" {
            kind["items"] = match &format["items"] {
                items @ Value::Object(_) => items.clone(),
                _ => json!({ "type": format["array_type"].as_str().unwrap_or("string") }),
            };
            if let Some(max) = format["max_items"].as_i64().filter(|m| *m >= 0) {
                kind["maxItems"] = json!(max);
            }
        }
        properties.insert(key.to_string(), kind);
    }
    let required: Vec<&String> = properties.keys().collect();
    Some(json!({
        "type": "json_schema",
        "json_schema": {
            "name": "reply",
            "schema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
            "strict": true,
        },
    }))
}

/// `cap_tool_batch!`: a batch's results shortened together, here and in
/// what is saved, and the turn charged for what the model will see.
fn cap_batch(
    guard: &ToolResultGuard,
    mut messages: Vec<Message>,
    raw: &mut [Raw],
    evidence: Vec<String>,
    debit: impl Fn(i64),
) -> Vec<Message> {
    let mut results: Vec<&mut Message> = messages
        .iter_mut()
        .filter(|m| m.kind == MessageType::Tool)
        .collect();
    let capped = guard.cap(results.iter().map(|m| m.content.text()).collect());
    let saved = raw.iter_mut().filter_map(|r| match r {
        Raw::Entry(entry) if at(entry, 2) == "tool" => Some(entry),
        _ => None,
    });
    for (((message, content), saved), evidence) in
        results.iter_mut().zip(capped).zip(saved).zip(evidence)
    {
        debit(
            guard
                .capped_size(&evidence)
                .min(guard.capped_size(&content)),
        );
        put(saved, 0, json!(content));
        message.content = Content::Text(content);
    }
    messages
}

/// One completion's output, as it comes.
struct Batch<'a, 'b> {
    bot: &'a Bot<'b>,
    cx: &'a Cx<'a>,
    context: &'a mut BotContext,
    tokenizer: Tokenizer,
    cancel: &'a CancelManager,
    raw: &'a mut Vec<Raw>,
    update: OnUpdate<'a>,
    is_final: bool,
    /// Text was shown that what comes next is to be set apart from.
    needs_newlines: bool,
    /// The calls and their results, for the prompt.
    messages: Vec<Message>,
    evidence: Vec<String>,
    /// Thinking the next call came of.
    thinking: Vec<Thinking>,
    placeholder: String,
    calls: usize,
    /// It looked at an image.
    looked: bool,
    /// A tool ended the reply.
    halted: bool,
    exhausted: bool,
    /// The tools called that it was not given.
    missing: Vec<String>,
}

impl Batch<'_, '_> {
    async fn handle_all(
        &mut self,
        mut partials: mpsc::UnboundedReceiver<Partial>,
    ) -> Result<(), AppError> {
        while let Some(partial) = partials.recv().await {
            if self.cancel.cancelled() {
                break;
            }
            self.handle(partial).await?;
        }
        Ok(())
    }

    async fn handle(&mut self, partial: Partial) -> Result<(), AppError> {
        if let Partial::ToolCall(call) = &partial
            && let Some(invocation) = self.invocation(call)?
        {
            return self.process(invocation).await;
        }
        if self.halted {
            return Ok(());
        }
        self.needs_newlines = true;
        match partial {
            Partial::ToolCall(call) => {
                let name = call.name.unwrap_or_default();
                tracing::warn!("DiscourseAi: Tool not found: {name}");
                if self.context.tool_discovery.is_some() && !self.missing.contains(&name) {
                    self.missing.push(name);
                }
            }
            Partial::Thinking(thinking) if thinking.partial => {
                let message = thinking.message.unwrap_or_default();
                if !crate::ruby::is_blank(&message) && !self.hides_thinking() {
                    self.placeholder.push_str(&message);
                    (self.update)(Update::ThinkingPlaceholder(self.placeholder.clone()));
                }
            }
            Partial::Thinking(thinking) => {
                self.raw.push(Raw::Thinking(thinking.clone()));
                self.placeholder.clear();
                let message = thinking.message.clone().unwrap_or_default();
                self.thinking.push(thinking);
                if !crate::ruby::is_blank(&message) {
                    (self.update)(Update::Thinking(message));
                }
            }
            Partial::Structured(output) => (self.update)(Update::Structured(output)),
            Partial::Text(text) => (self.update)(Update::Text(text)),
            // Stored and shown as text before it gets here.
            Partial::Media { .. } | Partial::Thoughts(_) => {}
        }
        Ok(())
    }

    fn hides_thinking(&self) -> bool {
        self.context.skip_show_thinking == Some(true)
    }

    /// `find_tool`: the tool called, with its arguments, when the model was
    /// given it.
    fn invocation(&self, call: &ToolCall) -> Result<Option<Invocation>, AppError> {
        let Some(name) = &call.name else {
            return Ok(None);
        };
        for tool in &self.context.runtime_tools {
            if tool.function_name(self.cx.settings)? != *name {
                continue;
            }
            let signature = tool.signature(self.cx.settings)?;
            return Ok(Some(Invocation {
                name: tool.name().to_string(),
                id: call.id.clone().unwrap_or_else(|| name.clone()),
                parameters: coerce_arguments(&signature, &call.parameters),
                provider_data: call.provider_data.clone(),
                options: self.bot.agent.tool_options(tool),
                bot_user_id: self.bot.user_id,
                tool: tool.clone(),
                tokenizer: self.tokenizer,
                max_prompt_tokens: self.bot.model.max_prompt_tokens.unwrap_or_default().into(),
            }));
        }
        Ok(None)
    }

    /// `process_tool`: it is run, and its call and result kept.
    async fn process(&mut self, call: Invocation) -> Result<(), AppError> {
        self.looked |= call.name == VIEW_IMAGE;
        if std::mem::take(&mut self.needs_newlines) {
            (self.update)(Update::Text("\n\n".into()));
        }
        self.calls += 1;
        let mut found = if self.is_final || self.calls > MAX_TOOL_CALLS_PER_COMPLETION {
            Found {
                result: json!({ "error": "Not executed — tool batch or work limit reached." }),
                ..Found::default()
            }
        } else {
            self.invoke(&call).await?
        };
        if self.context.server_owned_tools
            && call.name != VIEW_IMAGE
            && offers(self.context, VIEW_IMAGE)
        {
            let mut conn = self.cx.pool.acquire().await?;
            let texts = [&found.result, &json!(found.custom_raw)];
            let images =
                super::runtime::name_tool_images(self.cx, &mut conn, self.context, &texts).await?;
            if let (false, Value::Object(result)) = (images.is_empty(), &mut found.result) {
                result.insert("available_images".into(), json!(images));
            }
        }

        let result = rails_json(&found.result);
        let arguments = rails_json(&json!({ "arguments": call.parameters }));
        let provider_data = Some(call.provider_data).filter(|d| !d.is_empty());
        let mut asked = Message::new(MessageType::ToolCall, arguments.as_str()).with_id(&call.id);
        asked.name = Some(call.name.clone());
        asked.provider_data.clone_from(&provider_data);
        if let Some((message, info)) = merge_thinking(self.thinking.drain(..)) {
            asked.thinking = message;
            asked.thinking_provider_info = Some(info).filter(|i| !i.is_empty());
        }
        let mut answered = Message::new(MessageType::Tool, result.as_str()).with_id(&call.id);
        answered.name = Some(call.name.clone());
        answered.provider_data.clone_from(&provider_data);
        self.messages.extend([asked, answered]);
        self.raw.push(Raw::Entry(vec![
            json!(arguments),
            json!(call.id),
            json!("tool_call"),
            json!(call.name),
            Value::Null,
            json!(provider_data),
        ]));
        self.raw.push(Raw::Entry(vec![
            json!(result),
            json!(call.id),
            json!("tool"),
            json!(call.name),
        ]));
        self.evidence.push(result);

        self.exhausted |=
            self.calls >= MAX_TOOL_CALLS_PER_COMPLETION || self.bot.agent.tools_spent(self.context);
        self.halted |= found.last;
        Ok(())
    }

    /// `invoke_tool`: what it does shown as thinking, unless thinking is
    /// hidden or it shows its own in the reply.
    async fn invoke(&mut self, call: &Invocation) -> Result<Found, AppError> {
        let (cx, tools) = (self.cx, self.bot.tools);
        if approvals::required(self.bot.agent, &call.tool) {
            if let Some(result) = approvals::invalid(cx, call, self.context).await? {
                return Ok(Found {
                    result,
                    ..Found::default()
                });
            }
            let bot = self.bot;
            let asked =
                approvals::enqueue(cx, bot.agent, bot.model.id, bot.user_id, call, self.context);
            let (card, result) = Box::pin(asked).await?;
            (self.update)(Update::CustomRaw(card));
            return Ok(Found {
                result,
                ..Found::default()
            });
        }
        let limit = max_invocations(&call.tool, &call.options);
        if limit > 0 && !self.context.reserve_tool_invocation(&call.name, limit) {
            let error = crate::plugins::ai::t(
                cx.i18n,
                "discourse_ai.ai_bot.tool_errors.invocation_limit_reached",
                &[],
            );
            return Ok(Found {
                result: json!({ "status": "error", "error": error }),
                ..Found::default()
            });
        }
        let mut shows = !self.hides_thinking();
        let summary = tools.summary(cx, call);
        let update = &mut *self.update;
        if shows {
            update(Update::ThinkingPlaceholder(work(&summary, "", None)));
        }
        let mut progress = |progress: Progress<'_>| match progress {
            Progress::Raw(raw) => {
                update(Update::PartialInvoke(raw.to_string()));
                shows = false;
            }
            Progress::Text(text) if shows => {
                update(Update::ThinkingPlaceholder(work(&summary, text, None)));
            }
            Progress::Text(_) => {}
        };
        let found = tools.invoke(cx, call, self.context, &mut progress).await?;
        let raw = found.custom_raw.as_deref();
        if shows {
            update(Update::Thinking(work(&summary, &found.details, raw)));
        } else if let Some(raw) = raw.filter(|r| !crate::ruby::is_blank(r)) {
            // Its place was taken by what it showed.
            update(Update::Thinking(work(&summary, &found.details, Some(""))));
            update(Update::CustomRaw(raw.to_string()));
        }
        Ok(found)
    }
}

/// `build_placeholder(summary, details, custom_raw:)`
fn work(summary: &str, details: &str, custom_raw: Option<&str>) -> String {
    let mut out = format!("**{summary}**\n{details}\n\n");
    if let Some(raw) = custom_raw {
        out.push_str(raw);
        out.push_str("\n\n");
    }
    out
}

/// `max_invocations`, of a tool that has the option; 0 is no limit.
fn max_invocations(tool: &RuntimeTool, options: &Value) -> i64 {
    let RuntimeTool::Recorded(tool) = tool else {
        return 0;
    };
    let Some(option) = tool.options.iter().find(|o| o.name == "max_invocations") else {
        return 0;
    };
    match options.get("max_invocations").filter(|v| !v.is_null()) {
        Some(value) => integer(value),
        None => option.default.as_ref().map_or(0, integer),
    }
}

/// `to_i`
pub(super) fn integer(value: &Value) -> i64 {
    match value {
        Value::Number(n) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or_default() as i64),
        Value::String(s) => crate::ruby::to_i(s),
        _ => 0,
    }
}

/// `coerce_tool_arguments`: the arguments the tool declares, those the
/// model quoted or wrote as JSON read; one that cannot be is left out. A
/// tool with a schema of its own gets them as they came.
fn coerce_arguments(signature: &Value, given: &Map<String, Value>) -> Map<String, Value> {
    if signature.get("json_schema").is_some_and(|s| !s.is_null()) {
        return given.clone();
    }
    let unquoted = |value: &Value| -> Value {
        let Value::String(s) = value else {
            return value.clone();
        };
        let inner = ['"', '\''].iter().find_map(|q| {
            let quoted = s.starts_with(*q) && s.ends_with(*q);
            quoted.then(|| s.get(1..s.len() - 1).unwrap_or_default())
        });
        json!(inner.unwrap_or(s))
    };
    let to_s = |value: &Value| match value {
        Value::String(s) => s.clone(),
        other => crate::plugins::ai::ruby_inspect(other),
    };
    let mut out = Map::new();
    for param in signature["parameters"].as_array().into_iter().flatten() {
        let Some(name) = param["name"].as_str() else {
            continue;
        };
        let falsy = |v: &Value| matches!(v, Value::Null | Value::Bool(false));
        let Some(value) = given.get(name) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let value = match param["type"].as_str() {
            _ if falsy(value) => value.clone(),
            Some("array") => match value {
                Value::Array(_) => value.clone(),
                Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!([s])),
                Value::Object(_) => json!([to_s(value)]),
                // `JSON.parse(5)` is 5.
                other => other.clone(),
            },
            Some("string") => json!(to_s(&unquoted(value))),
            Some("integer") => json!(integer(&unquoted(value))),
            _ => value.clone(),
        };
        let listed = param["enum"]
            .as_array()
            .is_none_or(|options| options.contains(&value));
        if !falsy(&value) && listed {
            out.insert(name.to_string(), value);
        }
    }
    out
}

/// Thinking in a row as one.
fn merge_thinking(
    thoughts: impl IntoIterator<Item = Thinking>,
) -> Option<(Option<String>, Map<String, Value>)> {
    thoughts.into_iter().fold(None, |merged, thinking| {
        let (message, info) = merged.unwrap_or_default();
        let provider_info = thinking.full_provider_info();
        Some((
            merge_text(message, thinking.message),
            deep_merge(info, &provider_info),
        ))
    })
}

/// `embed_thinking(raw_context)`: thinking put with the turn it led to.
fn embed_thinking(raw: Vec<Raw>) -> Vec<Entry> {
    let mut out = Vec::with_capacity(raw.len());
    let mut thoughts: Vec<Thinking> = Vec::new();
    for part in raw {
        match part {
            Raw::Thinking(thinking) => thoughts.push(thinking),
            Raw::Entry(mut entry) => {
                if let Some((message, info)) = merge_thinking(thoughts.drain(..)) {
                    put(
                        &mut entry,
                        4,
                        thinking_entry(message.as_deref(), Some(&info)),
                    );
                }
                out.push(entry);
            }
        }
    }
    out
}

fn thinking_entry(message: Option<&str>, info: Option<&Map<String, Value>>) -> Value {
    let mut out = Map::new();
    if let Some(message) = message {
        out.insert("message".into(), json!(message));
    }
    if let Some(info) = info {
        out.insert("provider_info".into(), json!(info));
    }
    Value::Object(out)
}

/// `raw_context_for(prompt, start_index:)`, of the messages from there.
pub fn raw_context(messages: &[Message]) -> Vec<Entry> {
    embed_thinking(messages_to_raw(messages))
}

/// `messages_to_raw_context(messages)`: a prompt's turns as a reply's.
fn messages_to_raw(messages: &[Message]) -> Vec<Raw> {
    let entry = |m: &Message| -> Option<Entry> {
        let content = dialects::content_json(&m.content);
        let thinking = if m.thinking.is_some() || m.thinking_provider_info.is_some() {
            thinking_entry(m.thinking.as_deref(), m.thinking_provider_info.as_ref())
        } else {
            Value::Null
        };
        let provider_data = json!(m.provider_data.as_ref().filter(|d| !d.is_empty()));
        Some(match m.kind {
            MessageType::ToolCall => vec![
                content,
                json!(m.id),
                json!("tool_call"),
                json!(m.name),
                thinking,
                provider_data,
            ],
            MessageType::Tool => vec![content, json!(m.id), json!("tool"), json!(m.name)],
            MessageType::User if !m.transient() => vec![content, json!(m.id), json!("user")],
            MessageType::Model => vec![
                content,
                Value::Null,
                json!("model"),
                Value::Null,
                thinking,
                provider_data,
            ],
            MessageType::User | MessageType::System => return None,
        })
    };
    messages.iter().filter_map(entry).map(Raw::Entry).collect()
}

/// `guess_model(bot_user)`: the model that answers as that user.
pub async fn model_of(
    conn: &mut PgConnection,
    bot_user_id: i32,
) -> Result<Option<LlmModel>, AppError> {
    let id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM llm_models WHERE user_id = $1 LIMIT 1")
            .bind(bot_user_id)
            .fetch_optional(&mut *conn)
            .await?;
    match id {
        Some(id) => Ok(LlmModel::find(conn, id).await?),
        None => Ok(None),
    }
}

impl Agent {
    /// `defer_forced_tool_for_vision?`: only the short summarizer's.
    fn defers_forced_tool(&self) -> bool {
        self.row.id == super::runtime::SHORT_SUMMARIZER
    }

    /// `options[tool_class]`
    fn tool_options(&self, tool: &RuntimeTool) -> Value {
        let RuntimeTool::Recorded(tool) = tool else {
            return json!({});
        };
        let own = self.options.iter().rfind(|(class, _)| *class == tool.class);
        own.map_or_else(|| json!({}), |(_, options)| options.clone())
    }

    /// `tool_invocation_budget_exhausted?`: every tool given has a limit,
    /// and has reached it.
    fn tools_spent(&self, context: &BotContext) -> bool {
        !context.runtime_tools.is_empty()
            && context.runtime_tools.iter().all(|tool| {
                let limit = integer(&self.tool_options(tool)["max_invocations"]);
                limit > 0 && context.tool_invocations(tool.name()) >= limit
            })
    }

    /// `prepare_next_completion`: the tools discovery has loaded since.
    fn prepare_next_completion(
        &self,
        settings: &SiteSettings,
        prompt: &mut Prompt,
        context: &mut BotContext,
    ) -> Result<(), AppError> {
        let Some(discovery) = &context.tool_discovery else {
            return Ok(());
        };
        let tools = discovery.active_tools();
        if tools == context.runtime_tools {
            return Ok(());
        }
        for tool in tools.iter().filter(|t| !context.runtime_tools.contains(t)) {
            prompt.append_system_instructions(tool.system_message().unwrap_or_default());
        }
        prompt.tools = super::runtime::definitions(&tools, settings)?;
        context.runtime_tools = tools;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_read_as_the_tool_declares_them() {
        let signature = json!({ "name": "t", "parameters": [
            { "name": "list", "type": "array" },
            { "name": "one", "type": "array" },
            { "name": "text", "type": "string" },
            { "name": "count", "type": "integer" },
            { "name": "order", "type": "string", "enum": ["new", "old"] },
            { "name": "flag", "type": "boolean" },
            { "name": "absent", "type": "string" },
        ]});
        let given = json!({
            "list": "[1, 2]", "one": "a b", "text": "\"quoted\"", "count": "'12'",
            "order": "other", "flag": false, "extra": 1,
        });
        let coerced = coerce_arguments(&signature, given.as_object().unwrap());
        assert_eq!(
            Value::Object(coerced),
            json!({ "list": [1, 2], "one": ["a b"], "text": "quoted", "count": 12 })
        );
        let own = json!({ "name": "t", "json_schema": { "type": "object" } });
        let given = given.as_object().unwrap();
        assert_eq!(coerce_arguments(&own, given), *given);
    }

    #[test]
    fn a_response_format_becomes_a_schema() {
        let format = json!([
            { "key": "title", "type": "string" },
            { "key": "tags", "type": "array", "max_items": 3 },
            { "key": "ids", "type": "array", "array_type": "integer" },
            { "key": "", "type": "string" },
        ]);
        let schema = json_schema(&format).unwrap();
        assert_eq!(
            schema["json_schema"]["schema"]["properties"],
            json!({
                "title": { "type": "string" },
                "tags": { "type": "array", "items": { "type": "string" }, "maxItems": 3 },
                "ids": { "type": "array", "items": { "type": "integer" } },
            })
        );
        assert_eq!(json_schema(&json!([])), None);
    }

    #[test]
    fn thinking_goes_with_the_turn_it_led_to() {
        let think = |message: &str, info: Value| {
            let info = info.as_object().cloned().unwrap_or_default();
            Raw::Thinking(Thinking::new(Some(message.into()), false, info))
        };
        let entries = embed_thinking(vec![
            think("one", json!({ "anthropic": { "signature": "s" } })),
            think("two", json!({ "anthropic": { "redacted": true } })),
            Raw::Entry(vec![json!("text"), json!("bot")]),
            Raw::Entry(vec![json!("more"), json!("bot")]),
        ]);
        assert_eq!(
            json!(entries),
            json!([
                ["text", "bot", null, null, {
                    "message": "one\n\ntwo",
                    "provider_info": { "anthropic": { "signature": "s", "redacted": true } },
                }],
                ["more", "bot"],
            ])
        );
    }
}
