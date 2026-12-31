//! `DiscourseAi::AiBot::StreamReplyCustomToolsSession`
//! (lib/ai_bot/stream_reply_custom_tools_session.rb): a reply over the API
//! whose tools the caller runs. When the model calls them the turn is put
//! away under a token, and goes on when the caller comes back with that
//! and the results. A token is good for one round and fifteen minutes.

use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;

use super::conversation_route::{Modality, Request, RouteError, Source as ModelSource};
use super::conversation_titler::ConversationTitler;
use super::playground::{BotReplyError, Playground, historical_bot_user_ids, save_custom_prompt};
use super::reply_lock::ReplyLock;
use super::stream_reply::{Chunk, Question, bot_membership_id, load_user, post_question, write};
use crate::guardian::Guardian;
use crate::owned_schema::{cached_get, cached_setex, cached_swap};
use crate::plugins::ai::agents::bot::{DEFAULT_MAX_TURN_TOKENS, raw_context};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::agents::builtin::actions::Acting;
use crate::plugins::ai::agents::runtime::Agent;
use crate::plugins::ai::completions::capacity::Measure;
use crate::plugins::ai::completions::context_preparation::{
    ContextError, ContextPreparation, Maintenance, Prepared,
};
use crate::plugins::ai::completions::execution_context::{ExecutionContext, TokenUsage, Turn};
use crate::plugins::ai::completions::history_snapshot::{
    HistorySnapshot, Source, checkpoint_entry, put,
};
use crate::plugins::ai::completions::partials::ToolCall;
use crate::plugins::ai::completions::prompt::{
    Message, MessageType, Prompt, ToolChoice, rails_json,
};
use crate::plugins::ai::completions::prompt_messages_builder::{
    MAX_CONTEXT_MESSAGES, PostOptions, messages_from_post,
};
use crate::plugins::ai::completions::thinking_config::ThinkingConfig;
use crate::plugins::ai::completions::tool_definition::ArgumentError;
use crate::plugins::ai::completions::tool_result_guard::ToolResultGuard;
use crate::plugins::ai::completions::work_budget::{
    Ceilings, CompletionCount, Generation, WorkBudget,
};
use crate::plugins::ai::completions::{
    Cx, GenerateOptions, Llm, Output, Partial, checkpoint, prompt_hints as hints, prompt_state,
};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::quotas::{CreditLimitExceeded, QuotaExceeded};
use crate::plugins::ai::t;
use crate::posting::Ctx;
use crate::posting::create::{self, NewPost, Outcome};
use crate::session::current::SessionUser;
use crate::{AppError, AppState};

const RESUME_STATE_TTL_SECONDS: i64 = 15 * 60;
const MAX_RESUME_ROUNDS: i64 = 10;
/// A caller must be able to give every result in one request.
pub const MAX_TOOL_RESULTS: usize = 20;
const MAX_STATE_BYTES: usize = 500 * 1024;
const STATE_VERSION: i64 = 3;
const NOT_EXECUTED: &str = "Not executed — work allowance or tool batch limit reached.";

/// `ProtocolError`, which the caller is told.
#[derive(Debug)]
pub struct ProtocolError(pub String);

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProtocolError {}

/// A result as the caller gave it.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub id: String,
    pub content: Value,
}

/// `resume_token:` and `tool_results:`, for `current_user:`.
pub struct Resume {
    pub token: String,
    pub results: Vec<ToolResult>,
    pub authorization_user_id: i32,
}

fn state_key(token: &str) -> String {
    format!("discourse_ai:stream_reply:custom_tools:{token}")
}

/// `resume_state_exists?(resume_token)`: one that waits. What holds the
/// place of a turn under way is no JSON.
pub async fn resume_state_exists(
    conn: &mut sqlx::PgConnection,
    token: &str,
) -> Result<bool, sqlx::Error> {
    let state = cached_get(conn, &state_key(token)).await?;
    Ok(state.is_some_and(|s| s.starts_with('{')))
}

/// `tool_result_id(result)`: by either of its names, None when they differ.
pub fn tool_result_id(result: &Map<String, Value>) -> Option<String> {
    let id = |key: &str| {
        result
            .get(key)
            .map(crate::plugins::ai::completions::tool_definition::rb_to_s)
            .filter(|id| !crate::ruby::is_blank(id) && id != "false")
    };
    match (id("tool_call_id"), id("id")) {
        (Some(call), Some(alias)) if call != alias => None,
        (call, alias) => call.or(alias),
    }
}

fn error(state: &AppState, key: &str, args: &[(&str, &str)]) -> AppError {
    let message = t(&state.i18n, &format!("discourse_ai.errors.{key}"), args);
    ProtocolError(message).into()
}

fn bad_token(state: &AppState) -> AppError {
    error(state, "invalid_stream_resume_token", &[])
}

/// The turn's place while it runs: `claimed:` in the state's stead.
struct Claim {
    key: String,
    value: String,
    original: String,
    payload: Value,
}

struct Session<'a> {
    state: &'a AppState,
    ctx: &'a Ctx<'a>,
    chunks: &'a UnboundedSender<Chunk>,
    authorization_user_id: i32,
    user: SessionUser,
    speaker: SessionUser,
    agent: Agent,
    model: LlmModel,
    topic_id: i32,
    /// The bot's place in the message. One invited again has another, so
    /// that a removed bot's token stays dead.
    membership_id: i32,
    source_post_number: i32,
    source: Option<Source>,
    snapshot: Option<HistorySnapshot<'a>>,
    prompt: Prompt,
    /// Where this reply's own messages start.
    initial_count: usize,
    /// Where the user's request is.
    request: Option<usize>,
    temperature: Option<f64>,
    top_p: Option<f64>,
    reply: String,
    rounds: i64,
    execution: ExecutionContext,
    /// `@resume_evidence_scope`
    evidence_scope: Option<Map<String, Value>>,
    /// The results this round took, as they went into the prompt.
    accepted: Vec<Value>,
    claim: Option<Claim>,
    /// The history was refused before the model was asked.
    history_refused: bool,
}

/// `run`, of a question with tools.
pub async fn start(
    state: &AppState,
    ctx: &Ctx<'_>,
    question: &Question,
    chunks: &UnboundedSender<Chunk>,
) -> Result<(), AppError> {
    let run = async {
        let session = Box::pin(Session::ask(state, ctx, question, chunks)).await?;
        Box::pin(session.run(None)).await
    };
    match question.topic_id {
        Some(topic_id) => locked(state, topic_id, run).await,
        None => run.await,
    }
}

/// `run`, of a turn taken up again.
pub async fn resume(
    state: &AppState,
    ctx: &Ctx<'_>,
    resume: &Resume,
    chunks: &UnboundedSender<Chunk>,
) -> Result<(), AppError> {
    let key = state_key(&resume.token);
    let raw = cached_get(&mut *state.pool.acquire().await?, &key).await?;
    let Some(raw) = raw else {
        return Err(bad_token(state));
    };
    let payload: Value = serde_json::from_str(&raw).unwrap_or_default();
    let topic_id = payload["topic_id"]
        .as_i64()
        .and_then(|id| i32::try_from(id).ok());
    let Some(topic_id) =
        topic_id.filter(|_| payload["current_user_id"] == resume.authorization_user_id)
    else {
        return Err(bad_token(state));
    };
    locked(state, topic_id, async {
        let taken = Box::pin(Session::take_up(
            state, ctx, resume, &key, &raw, payload, chunks,
        ))
        .await?;
        let (session, history_error) = taken;
        Box::pin(session.run(history_error)).await
    })
    .await
}

async fn locked(
    state: &AppState,
    topic_id: i32,
    run: impl Future<Output = Result<(), AppError>>,
) -> Result<(), AppError> {
    let key = format!("discourse_ai:reply:topic:{topic_id}");
    let held = ReplyLock::acquire(&state.pool, key).await?;
    let ran = run.await;
    held.release().await?;
    ran
}

fn cx<'c>(state: &'c AppState, ctx: &Ctx<'c>) -> Cx<'c> {
    Cx {
        pool: &state.pool,
        config: &state.config,
        settings: ctx.settings,
        i18n: &state.i18n,
    }
}

/// `available_bot_usernames`
async fn bot_usernames(conn: &mut sqlx::PgConnection) -> Result<Vec<String>, sqlx::Error> {
    let ids = historical_bot_user_ids(&mut *conn, None).await?;
    sqlx::query_scalar("SELECT username FROM users WHERE id = ANY($1) ORDER BY id")
        .bind(&ids)
        .fetch_all(conn)
        .await
}

impl<'a> Session<'a> {
    /// `setup_initial_request!`
    async fn ask(
        state: &'a AppState,
        ctx: &'a Ctx<'a>,
        question: &Question,
        chunks: &'a UnboundedSender<Chunk>,
    ) -> Result<Session<'a>, AppError> {
        let cx = cx(state, ctx);
        let mut conn = state.pool.acquire().await?;
        let user = load_user(&mut conn, question.user_id).await?;
        let speaker = load_user(&mut conn, question.speaker_id).await?;
        drop(conn);
        let asked = post_question(state, ctx, question, &user, &speaker).await?;
        let Some((post_id, topic_id)) = asked else {
            return Err(error(state, "user_not_allowed", &[]));
        };

        let mut conn = state.pool.acquire().await?;
        let membership_id = bot_membership_id(&mut conn, topic_id, user.id, speaker.id)
            .await?
            .ok_or_else(|| error(state, "user_not_allowed", &[]))?;
        let agent = Agent::load(&cx, &mut conn, question.agent.clone()).await?;
        let source = Source::load(&mut conn, post_id.into()).await?;
        let guardian = Guardian::for_user(&mut conn, &user).await?;
        let usernames = bot_usernames(&mut conn).await?;
        let mut snapshot = HistorySnapshot::post(
            &mut conn,
            ctx.settings,
            source.clone(),
            guardian.clone(),
            &usernames,
            true,
        )
        .await?;
        let model = &question.model;
        let read = PostOptions {
            style: None,
            max_posts: MAX_CONTEXT_MESSAGES,
            bot_usernames: &usernames,
            images: agent.row.vision_enabled && model.native_vision(),
            documents: !model.allowed_attachment_types.is_empty(),
            attachment_types: &model.allowed_attachment_types,
        };
        let messages = messages_from_post(
            &cx,
            &mut conn,
            &source,
            &guardian,
            &read,
            Some(&mut snapshot),
        )
        .await?;
        let mut context = BotContext::for_post(&mut conn, source.id).await?;
        context.user = Some(user.clone());
        context.guardian = Some(guardian);
        context.messages = messages;
        context.server_owned_tools = false;
        context.custom_instructions = Some(question.custom_instructions.clone());
        let mut prompt = agent
            .craft_prompt(&cx, &mut conn, &mut context, Some(model))
            .await?;
        // Every call must be one the caller can answer.
        prompt.tools.clone_from(&question.tools);

        let limit = agent.row.max_turn_tokens.map(i64::from);
        let turn = Turn {
            budget: WorkBudget::new(limit.filter(|l| *l > 0).unwrap_or(DEFAULT_MAX_TURN_TOKENS)),
            completions: CompletionCount::default(),
        };
        Ok(Session {
            state,
            ctx,
            chunks,
            authorization_user_id: question.authorization_user_id,
            user,
            speaker,
            model: model.clone(),
            topic_id,
            membership_id,
            source_post_number: source.post_number,
            source: Some(source),
            snapshot: Some(snapshot),
            initial_count: prompt.messages.len(),
            request: prompt.user_request_index(None),
            prompt,
            temperature: agent.temperature,
            top_p: agent.top_p,
            agent,
            reply: String::new(),
            rounds: 0,
            execution: ExecutionContext::resumed(turn, TokenUsage::default()),
            evidence_scope: None,
            accepted: Vec::new(),
            claim: None,
            history_refused: false,
        })
    }

    /// `resume_round!`: the state claimed with the results in it, and why
    /// the history cannot be gone on with, when it cannot. Until the claim
    /// nothing is changed, so that the caller may correct what they sent.
    async fn take_up(
        state: &'a AppState,
        ctx: &'a Ctx<'a>,
        resume: &Resume,
        key: &str,
        raw: &str,
        payload: Value,
        chunks: &'a UnboundedSender<Chunk>,
    ) -> Result<(Session<'a>, Option<AppError>), AppError> {
        let still = |now: Option<String>| now.as_deref() == Some(raw);
        let now = cached_get(&mut *state.pool.acquire().await?, key).await?;
        if !still(now) {
            return Err(bad_token(state));
        }
        let mut session = Session::load(state, ctx, resume, &payload, chunks).await?;
        if !session.bot_is_there().await? {
            cached_swap(&mut *state.pool.acquire().await?, key, raw, None).await?;
            return Err(bad_token(state));
        }

        // A failed round's results are settled: a retry cannot change them.
        let failed: Option<Vec<ToolResult>> = payload["failed_tool_results"].as_array().map(|r| {
            let result = |r: &Value| ToolResult {
                id: r["tool_call_id"].as_str().unwrap_or_default().to_string(),
                content: r["content"].clone(),
            };
            r.iter().map(result).collect()
        });
        let results = failed.as_ref().unwrap_or(&resume.results);
        let expected = payload["expected_tool_calls"].as_array();
        let contents = match checked_results(state, expected.map_or(&[], Vec::as_slice), results) {
            Ok(contents) => contents,
            Err(refused) => {
                let now = cached_get(&mut *state.pool.acquire().await?, key).await?;
                return Err(if still(now) {
                    refused
                } else {
                    bad_token(state)
                });
            }
        };
        let (contents, sizes) = session.capped(contents).await?;
        let history_error = session.read_history(&payload["history_snapshot"]).await?;

        let claimed = format!("claimed:{}", crate::auth::oauth2::random_hex(32));
        let mut conn = state.pool.acquire().await?;
        if !cached_swap(&mut conn, key, raw, Some(&claimed)).await? {
            return Err(bad_token(state));
        }
        drop(conn);
        let calls = expected.cloned().unwrap_or_default();
        session.claim = Some(Claim {
            key: key.to_string(),
            value: claimed,
            original: raw.to_string(),
            payload,
        });
        session.apply(&calls, contents, &sizes);
        session.history_refused = history_error.is_some();
        Ok((session, history_error))
    }

    /// `load_resume_state!`
    async fn load(
        state: &'a AppState,
        ctx: &'a Ctx<'a>,
        resume: &Resume,
        payload: &Value,
        chunks: &'a UnboundedSender<Chunk>,
    ) -> Result<Session<'a>, AppError> {
        let int = |key: &str| payload[key].as_i64();
        let id = |key: &str| int(key).and_then(|id| i32::try_from(id).ok());
        let index = |key: &str| int(key).and_then(|i| usize::try_from(i).ok());
        let unsupported = || AppError::from(ContextError::new("unsupported_resume_state"));
        let restored = WorkBudget::restore(&payload["work_budget"]);
        let (Some(budget), Some(STATE_VERSION), true) = (
            restored,
            int("version"),
            payload["history_snapshot"].is_object(),
        ) else {
            return Err(unsupported());
        };
        let prompt = prompt_state::restore(&payload["prompt"]).ok_or_else(unsupported)?;

        let mut conn = state.pool.acquire().await?;
        let there = match (id("user_id"), id("topic_id")) {
            (Some(user_id), Some(topic_id)) => {
                let topic: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NULL)",
                )
                .bind(topic_id)
                .fetch_one(&mut *conn)
                .await?;
                let user = SessionUser::load(&mut conn, user_id).await?;
                user.filter(|_| topic).map(|user| (user, topic_id))
            }
            _ => None,
        };
        let asks = SessionUser::load(&mut conn, resume.authorization_user_id).await?;
        let (Some((user, topic_id)), Some(asks)) = (there, asks) else {
            return Err(bad_token(state));
        };
        let asks = Guardian::for_user(&mut conn, &asks).await?;
        let route = Request {
            settings: ctx.settings,
            i18n: &state.i18n,
            user: &asks,
            modality: Modality::Streaming,
            agent_id: int("agent_id").map(|id| id.to_string()),
            llm_model_id: int("llm_model_id").map(|id| id.to_string()),
            topic_id: Some(topic_id),
            recipient_user_id: None,
            speaker_id: None,
            selection_source: ModelSource::Snapshot,
            allow_general_fallback: false,
        }
        .resolve(&mut conn)
        .await;
        let route = match route {
            Ok(route) => route,
            Err(RouteError::Refused { .. }) => return Err(bad_token(state)),
            Err(RouteError::App(error)) => return Err(error),
        };
        let (Some((model, _)), true, Some(membership_id), Some(source_post_number)) = (
            route.model,
            id("reply_user_id") == Some(route.speaker_id),
            id("bot_membership_id"),
            id("source_post_number"),
        ) else {
            return Err(bad_token(state));
        };
        let speaker = load_user(&mut conn, route.speaker_id).await?;
        let agent = Agent::load(&cx(state, ctx), &mut conn, route.agent).await?;
        let post_id: Option<i32> = sqlx::query_scalar(
            "SELECT id FROM posts WHERE topic_id = $1 AND post_number = $2 AND deleted_at IS NULL",
        )
        .bind(topic_id)
        .bind(source_post_number)
        .fetch_optional(&mut *conn)
        .await?;
        let source = match post_id {
            Some(id) => Some(Source::load(&mut conn, id.into()).await?),
            None => None,
        };

        let count = |key: &str| int(key).unwrap_or(0);
        let rounds = count("round_count");
        let completions = int("completion_count").unwrap_or(rounds);
        let turn = Turn {
            budget,
            completions: CompletionCount::starting_at(u32::try_from(completions).unwrap_or(0)),
        };
        let usage = TokenUsage::starting_at(
            count("accumulated_request_tokens"),
            count("accumulated_response_tokens"),
            count("preparation_tokens"),
        );
        let initial = index("initial_prompt_message_count").unwrap_or(0);
        Ok(Session {
            state,
            ctx,
            chunks,
            authorization_user_id: resume.authorization_user_id,
            user,
            speaker,
            agent,
            model,
            topic_id,
            membership_id,
            source_post_number,
            source,
            snapshot: None,
            initial_count: prompt.normalized_message_offset(initial),
            request: prompt.normalized_user_request_index(index("protected_user_index")),
            prompt,
            temperature: payload["temperature"].as_f64(),
            top_p: payload["top_p"].as_f64(),
            reply: payload["accumulated_reply"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            rounds,
            execution: ExecutionContext::resumed(turn, usage),
            evidence_scope: payload["evidence_scope"].as_object().cloned(),
            accepted: Vec::new(),
            claim: None,
            history_refused: false,
        })
    }

    fn turn(&self) -> &Turn {
        self.execution
            .turn()
            .expect("the session's turn is there from the start")
    }

    /// `StreamReplyParticipation.bot_membership_current?`
    async fn bot_is_there(&self) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topic_allowed_users a JOIN topics t ON t.id = a.topic_id \
             WHERE a.id = $1 AND a.topic_id = $2 AND a.user_id = $3 \
               AND t.archetype = 'private_message' AND t.deleted_at IS NULL)",
        )
        .bind(self.membership_id)
        .bind(self.topic_id)
        .bind(self.speaker.id)
        .fetch_one(&self.state.pool)
        .await
    }

    async fn user_is_there(&self) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topic_allowed_users WHERE topic_id = $1 AND user_id = $2)",
        )
        .bind(self.topic_id)
        .bind(self.user.id)
        .fetch_one(&self.state.pool)
        .await
    }

    /// `preflight_tool_results!`: the results as the model may have them,
    /// and their sizes.
    async fn capped(&self, contents: Vec<String>) -> Result<(Vec<String>, Vec<i64>), AppError> {
        let cx = cx(self.state, self.ctx);
        let llm = proxy(&self.model, &cx)?;
        let measure = Measure::new(&cx, &llm).await?;
        let probe = Prompt::new(None, vec![Message::new(MessageType::User, ".")]);
        let whole = measure.capacity(&cx, &probe).await?.room;
        let room = if whole > 0 { whole } else { measure.window() };
        let contents = ToolResultGuard::new(measure.tokenizer, room).cap(contents);
        let sizes = contents
            .iter()
            .map(|c| measure.tokenizer.size(c) as i64)
            .collect();
        Ok((contents, sizes))
    }

    /// `resume_history_error`: the conversation as it is now, or why it is
    /// not the one the turn was put away with.
    async fn read_history(&mut self, saved: &Value) -> Result<Option<AppError>, AppError> {
        let read = async {
            let changed = || AppError::from(ContextError::new("history_changed"));
            let source = self.source.clone().ok_or_else(changed)?;
            if !self.user_is_there().await? {
                return Err(changed());
            }
            let mut conn = self.state.pool.acquire().await?;
            let guardian = Guardian::for_user(&mut conn, &self.user).await?;
            let usernames = bot_usernames(&mut conn).await?;
            let settings = self.ctx.settings;
            let mut snapshot =
                HistorySnapshot::post(&mut conn, settings, source, guardian, &usernames, true)
                    .await?;
            let same = snapshot.validate_checkpoint(&mut conn, saved).await?;
            Ok((snapshot, same))
        }
        .await;
        match read {
            Ok((snapshot, same)) => {
                self.snapshot = Some(snapshot);
                Ok((!same).then(|| ContextError::new("history_changed").into()))
            }
            Err(error) if error.downcast_ref::<ContextError>().is_some() => Ok(Some(error)),
            Err(error) => Err(error),
        }
    }

    /// `apply_tool_results!`
    fn apply(&mut self, calls: &[Value], contents: Vec<String>, sizes: &[i64]) {
        for ((call, content), size) in calls.iter().zip(contents).zip(sizes) {
            let id = call["id"].as_str().unwrap_or_default();
            let event = format!("client_tool:{}:{id}", self.rounds);
            self.turn().budget.debit(*size, &event);
            self.accepted
                .push(json!({ "tool_call_id": id, "content": content }));
            let provider_data = call["provider_data"].as_object().cloned();
            let message = |kind, content: String| Message {
                name: call["name"].as_str().map(str::to_string),
                provider_data: provider_data.clone(),
                ..Message::new(kind, content).with_id(id)
            };
            let arguments = match &call["parameters"] {
                Value::Null => json!({}),
                parameters => parameters.clone(),
            };
            self.prompt.push(Message {
                thinking: call["thinking"].as_str().map(str::to_string),
                thinking_provider_info: call["thinking_provider_info"].as_object().cloned(),
                ..message(
                    MessageType::ToolCall,
                    rails_json(&json!({ "arguments": arguments })),
                )
            });
            self.prompt.push(message(MessageType::Tool, content));
        }
    }

    /// `run_locked`
    async fn run(mut self, history_error: Option<AppError>) -> Result<(), AppError> {
        let ran = match history_error {
            Some(error) => Err(error),
            None => {
                write(
                    self.chunks,
                    &json!({
                        "topic_id": self.topic_id,
                        "bot_user_id": self.speaker.id,
                        "agent_id": self.agent.row.id,
                        "llm_model_id": self.model.id,
                    }),
                );
                Box::pin(self.round()).await
            }
        };
        let ran = match ran {
            Err(error) => Err(self.recover(error).await),
            Ok(()) => Ok(()),
        };
        if let Some(claim) = &self.claim {
            // Gone already when the round was put back.
            let mut conn = self.state.pool.acquire().await?;
            cached_swap(&mut conn, &claim.key, &claim.value, None).await?;
        }
        ran
    }

    /// What `run_locked` rescues: the caller's results are kept, with the
    /// failure in a reply, or under the token while there may be none.
    async fn recover(&mut self, error: AppError) -> AppError {
        let refused = error.downcast_ref::<ContextError>();
        let limited = error.downcast_ref::<QuotaExceeded>().is_some()
            || error.downcast_ref::<CreditLimitExceeded>().is_some();
        if refused.is_none()
            && !(limited && (self.rounds > 0 || !crate::ruby::is_blank(&self.reply)))
        {
            return error;
        }
        let message = match refused {
            Some(refused) => refused.message(&self.state.i18n),
            None => error.to_string(),
        };
        let kept = async {
            let both =
                self.source.is_some() && self.user_is_there().await? && self.bot_is_there().await?;
            if both {
                self.reply.push_str(&format!("\n\n{message}"));
                self.save_reply(true).await
            } else {
                self.put_back().await
            }
        };
        match kept.await {
            Ok(()) => error,
            Err(other) => other,
        }
    }

    /// `preserve_failed_resume!`
    async fn put_back(&self) -> Result<(), AppError> {
        let Some(claim) = &self.claim else {
            return Ok(());
        };
        let mut payload = claim.payload.clone();
        payload["failed_tool_results"] = json!(self.accepted);
        self.count_into(&mut payload);
        let mut conn = self.state.pool.acquire().await?;
        match self.serialized(&payload) {
            Ok(payload) => {
                cached_swap(&mut conn, &claim.key, &claim.value, Some(&payload)).await?;
                Ok(())
            }
            Err(error) => {
                // As it was, unless the model has worked on it since.
                let before = claim.payload["completion_count"]
                    .as_i64()
                    .unwrap_or(self.rounds);
                if i64::from(self.turn().completions.get()) == before {
                    cached_swap(&mut conn, &claim.key, &claim.value, Some(&claim.original)).await?;
                }
                Err(error)
            }
        }
    }

    /// What the turn has cost so far.
    fn count_into(&self, payload: &mut Value) {
        let usage = &self.execution.usage;
        payload["work_budget"] = self.turn().budget.snapshot();
        payload["completion_count"] = json!(self.turn().completions.get());
        payload["preparation_tokens"] = json!(usage.preparation());
        payload["accumulated_tokens"] = json!(usage.total());
        payload["accumulated_request_tokens"] = json!(usage.request());
        payload["accumulated_response_tokens"] = json!(usage.response());
    }

    /// `serialize_resume_payload`
    fn serialized(&self, payload: &Value) -> Result<String, AppError> {
        let payload = rails_json(payload);
        if payload.len() > MAX_STATE_BYTES {
            let max = MAX_STATE_BYTES.to_string();
            return Err(error(
                self.state,
                "stream_reply_state_too_large",
                &[("max", &max)],
            ));
        }
        Ok(payload)
    }

    /// `run_single_completion_round!`
    async fn round(&mut self) -> Result<(), AppError> {
        // What is left says whether there may be more work, however long
        // the history.
        if self.turn().budget.remaining() <= 0 {
            return self.answer_now().await;
        }
        let (output, streamed) = self.complete(false).await?;
        self.reply.push_str(&output.text());
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut kept = Vec::new();
        // A streamed completion returns its text; its calls came before.
        let streamed = streamed.into_iter().map(Partial::ToolCall);
        for partial in output.0.into_iter().chain(streamed) {
            match partial {
                Partial::ToolCall(call) => {
                    if !call.partial && !calls.contains(&call) {
                        calls.push(call.clone());
                        kept.push(Partial::ToolCall(call));
                    }
                }
                Partial::Text(_) | Partial::Thinking(_) => kept.push(partial),
                Partial::Structured(_) | Partial::Media { .. } | Partial::Thoughts(_) => {}
            }
        }
        if calls.is_empty() {
            self.prompt.push_model_response(&kept);
            return self.save_reply(false).await;
        }

        // The calls wait for their results, each with the thinking it came
        // of; what else was said goes into the prompt now.
        let mut response =
            Prompt::new(None, vec![Message::new(MessageType::User, "Tool response")]);
        response.push_model_response(&kept);
        let (asked, said): (Vec<Message>, Vec<Message>) = response
            .messages
            .into_iter()
            .skip(1)
            .partition(|m| m.kind == MessageType::ToolCall);
        said.into_iter().for_each(|m| self.prompt.push(m));

        if self.turn().budget.remaining() <= 0 || calls.len() > MAX_TOOL_RESULTS {
            self.decline(&calls, &asked).await?;
            return self.answer_now().await;
        }
        let token = self.put_away(&calls, &asked).await?;
        write(
            self.chunks,
            &json!({
                "event": "tool_calls",
                "tool_calls": calls.iter().map(call_json).collect::<Vec<_>>(),
                "resume_token": token,
            }),
        );
        Ok(())
    }

    /// Calls the caller is not asked to run, the model told so.
    async fn decline(&mut self, calls: &[ToolCall], asked: &[Message]) -> Result<(), AppError> {
        let content = rails_json(&json!({ "error": NOT_EXECUTED }));
        let cx = cx(self.state, self.ctx);
        let tokenizer = Measure::new(&cx, &proxy(&self.model, &cx)?)
            .await?
            .tokenizer;
        for call in calls {
            let id = call.id.as_deref().unwrap_or_default();
            let mut message = Message::tool_call(call);
            if let Some(asked) = asked.iter().find(|m| m.id == call.id) {
                message.thinking.clone_from(&asked.thinking);
                message
                    .thinking_provider_info
                    .clone_from(&asked.thinking_provider_info);
            }
            self.prompt.push(message);
            let event = format!("client_tool_not_executed:{}:{id}", self.rounds);
            let size = tokenizer.size(&content) as i64;
            self.turn().budget.debit(size, &event);
            self.prompt.push(Message {
                provider_data: Some(call.provider_data.clone()),
                ..Message::tool_result(call, content.as_str())
            });
        }
        Ok(())
    }

    /// The reply ended without another call.
    async fn answer_now(&mut self) -> Result<(), AppError> {
        self.finish_with(hints::TOKEN_BUDGET_FINAL_ANSWER_HINT);
        let (output, _) = self.complete(true).await?;
        self.reply.push_str(&output.text());
        self.prompt.push_model_response(&output.0);
        self.save_reply(false).await
    }

    fn finish_with(&mut self, hint: &str) {
        self.prompt.push(Message::new(MessageType::User, hint));
        self.prompt.tool_choice = Some(ToolChoice::None);
    }

    /// `generate_with_work_budget!`: the answer, and the calls streamed.
    async fn complete(&mut self, mut is_final: bool) -> Result<(Output, Vec<ToolCall>), AppError> {
        let cx = cx(self.state, self.ctx);
        let model = self.model.clone();
        let llm = proxy(&model, &cx)?;
        let mut measure = Measure::new(&cx, &llm).await?;
        let allowance = ThinkingConfig::response_allowance_for(&measure.custom, None);
        if !is_final && !self.turn().completions.available() {
            self.finish_with(hints::COMPLETION_LIMIT_FINAL_ANSWER_HINT);
            is_final = true;
        }
        let ceilings = |session: &Session<'_>, generation| {
            session.turn().budget.ceilings(
                &Ceilings::default(),
                Some(allowance),
                model.max_output_tokens.map(i64::from),
                generation,
            )
        };
        let mut generation = Generation {
            is_final,
            tools: self.prompt.has_tools(),
            root: true,
        };
        measure.ceilings = ceilings(self, generation);
        // A summary may take the last completion there is before the final
        // one, which is only then counted.
        self.prepare(&cx, &measure).await?;
        if !is_final && !self.turn().completions.reserve() {
            self.finish_with(hints::COMPLETION_LIMIT_FINAL_ANSWER_HINT);
            is_final = true;
            generation.is_final = true;
            measure.ceilings = ceilings(self, generation);
            let capacity = measure.capacity(&cx, &self.prompt).await?;
            if capacity.room <= 0 || capacity.size > capacity.room {
                self.prepare(&cx, &measure).await?;
            }
        }
        if is_final && !self.turn().completions.reserve_final() {
            return Err(ContextError::new("completion_limit").into());
        }
        let output = measure.capacity(&cx, &self.prompt).await?.output;
        let ceilings = measure.ceilings.clone();
        let budget = self.turn().budget.clone();
        let held = budget
            .reserve_generation(output, ceilings.max_tokens, generation)
            .map_err(|refused| ContextError::new(refused.reason()))?
            .ok_or_else(|| ContextError::new("turn_budget_exhausted"))?;
        let options = GenerateOptions {
            user_id: Some(self.user.id.into()),
            feature_name: Some("bot"),
            temperature: self.temperature,
            top_p: self.top_p,
            max_tokens: ceilings.max_tokens,
            max_response_tokens: ceilings.max_response_tokens,
            thinking_effort: ceilings.thinking_effort,
            max_tokens_is_total: ceilings.max_tokens_is_total,
            admitted: true,
            execution_context: Some(&self.execution),
            ..GenerateOptions::default()
        };
        let chunks = self.chunks;
        let mut calls = Vec::new();
        let mut tell = |partial: &Partial| match partial {
            Partial::Text(text) if !text.is_empty() => {
                write(chunks, &json!({ "partial": text }));
            }
            Partial::ToolCall(call) if !call.partial => calls.push(call.clone()),
            _ => {}
        };
        let generated = llm
            .generate(&cx, &self.prompt, &options, Some(&mut tell))
            .await;
        budget.release(held);
        Ok((generated??, calls))
    }

    /// `prepare_prompt!`
    async fn prepare(&mut self, cx: &Cx<'_>, measure: &Measure<'_>) -> Result<(), AppError> {
        self.verify_history().await?;
        let feature_context = json!({ "agent_id": self.agent.row.id });
        let prepared = ContextPreparation {
            measure,
            threshold: self.agent.row.compression_threshold.into(),
        }
        .prepare(
            cx,
            &mut self.prompt,
            self.request,
            Maintenance {
                user_id: Some(self.user.id.into()),
                cancel: None,
                execution_context: Some(&self.execution),
                completions: self.execution.turn().map(|turn| &turn.completions),
                feature_context: Some(&feature_context),
            },
        )
        .await?;
        if let Prepared::Compressed { request } = prepared {
            self.request = Some(request);
        }
        Ok(())
    }

    async fn verify_history(&mut self) -> Result<(), AppError> {
        let Some(snapshot) = &mut self.snapshot else {
            return Err(ContextError::new("history_changed").into());
        };
        let mut conn = self.state.pool.acquire().await?;
        snapshot.verify(&mut conn).await
    }

    /// `persist_state!`: the turn put away, and the token it is under. Each
    /// round has its own, so that a late delivery fits no other.
    async fn put_away(
        &mut self,
        calls: &[ToolCall],
        asked: &[Message],
    ) -> Result<String, AppError> {
        let rounds = self.rounds + 1;
        if rounds > MAX_RESUME_ROUNDS {
            let max = MAX_RESUME_ROUNDS.to_string();
            return Err(error(
                self.state,
                "stream_reply_max_resume_rounds_reached",
                &[("max", &max)],
            ));
        }
        if !self.bot_is_there().await? {
            return Err(error(self.state, "user_not_allowed", &[]));
        }
        let mut conn = self.state.pool.acquire().await?;
        let Some(snapshot) = &mut self.snapshot else {
            return Err(ContextError::new("history_changed").into());
        };
        let history = snapshot.metadata(&mut conn).await?;
        let scope = snapshot.evidence_scope().clone();
        let expected: Vec<Value> = calls
            .iter()
            .map(|call| {
                let mut out = call_json(call);
                if let Some(asked) = asked.iter().find(|m| m.id == call.id) {
                    if let Some(thinking) = &asked.thinking {
                        out["thinking"] = json!(thinking);
                    }
                    if let Some(info) = &asked.thinking_provider_info {
                        out["thinking_provider_info"] = json!(info);
                    }
                }
                out
            })
            .collect();
        let mut payload = json!({
            "version": STATE_VERSION,
            "initial_prompt_message_count": self.initial_count,
            "history_snapshot": history,
            "evidence_scope": scope,
            "protected_user_index": self.request,
            "current_user_id": self.authorization_user_id,
            "agent_id": self.agent.row.id,
            "user_id": self.user.id,
            "topic_id": self.topic_id,
            "reply_user_id": self.speaker.id,
            "bot_membership_id": self.membership_id,
            "llm_model_id": self.model.id,
            "source_post_number": self.source_post_number,
            "prompt": prompt_state::save(&self.prompt),
            "accumulated_reply": self.reply,
            "expected_tool_calls": expected,
            "temperature": self.temperature,
            "top_p": self.top_p,
            "round_count": rounds,
        });
        self.count_into(&mut payload);
        let payload = self.serialized(&payload)?;
        let token = crate::auth::oauth2::random_hex(32);
        cached_setex(
            &mut conn,
            &state_key(&token),
            RESUME_STATE_TTL_SECONDS,
            &payload,
        )
        .await?;
        self.rounds = rounds;
        Ok(token)
    }

    /// `persist_reply_post!`
    async fn save_reply(&mut self, failed: bool) -> Result<(), AppError> {
        if !failed {
            self.verify_history().await?;
        }
        if !self.bot_is_there().await? {
            return Err(error(self.state, "user_not_allowed", &[]));
        }
        let checkpoint = checkpoint::index(&self.prompt.messages).is_some();
        let start = match (checkpoint, self.history_refused) {
            (true, true) => self.request.map_or(self.initial_count, |r| r + 1),
            (true, false) => 1,
            (false, _) => self.initial_count,
        };
        let own = self.prompt.messages.get(start..).unwrap_or_default();
        let mut entries = raw_context(own);
        if failed {
            while let Some(index) = checkpoint_entry(&entries) {
                entries.drain(index..index + 2);
            }
            let mut scope = self
                .evidence_scope
                .clone()
                .or_else(|| self.snapshot.as_ref().map(|s| s.evidence_scope().clone()));
            if checkpoint
                && !self.history_refused
                && let Some(snapshot) = &self.snapshot
            {
                scope = scope.map(|scope| snapshot.with_history_reads(scope));
            }
            for entry in &mut entries {
                put(entry, 7, json!(scope));
            }
        } else if let Some(snapshot) = &mut self.snapshot {
            let mut conn = self.state.pool.acquire().await?;
            snapshot.stamp(&mut conn, &mut entries).await?;
        }

        let (state, ctx) = (self.state, self.ctx);
        let fields = Playground {
            state,
            ctx,
            agent: &self.agent,
            model: &self.model,
            speaker: &self.speaker,
            tools: &Acting { state },
        }
        .custom_fields(Some(self.authorization_user_id));
        let author = Guardian::for_user(&mut *state.pool.acquire().await?, &self.speaker).await?;
        let post = NewPost {
            raw: self.reply.clone(),
            topic_id: Some(self.topic_id),
            skip_validations: true,
            skip_guardian: true,
            custom_fields: fields,
            ..NewPost::default()
        };
        let reply_id = match Box::pin(create::create(&state.pool, ctx, &author, post)).await? {
            Outcome::Created { post_id } => post_id,
            other => return Err(BotReplyError(format!("the reply was refused: {other:?}")).into()),
        };
        if !entries.is_empty() {
            save_custom_prompt(&state.pool, reply_id, &entries).await?;
        }
        if !failed && self.source_post_number == 1 {
            let titler = ConversationTitler {
                state,
                ctx,
                model: &self.model,
                speaker: &self.speaker,
                user_id: Some(self.user.id),
                vision: self.agent.row.vision_enabled,
                expected_title: None,
            };
            titler.title(reply_id).await;
        }
        Ok(())
    }
}

fn proxy<'m>(model: &'m LlmModel, cx: &Cx<'_>) -> Result<Llm<'m>, AppError> {
    Llm::proxy(model, cx.config.rails_env)
        .ok_or_else(|| ArgumentError("Unknown model".into()).into())
}

/// `serialize_tool_calls`
fn call_json(call: &ToolCall) -> Value {
    let mut out = json!({ "id": call.id, "name": call.name, "parameters": call.parameters });
    if !call.provider_data.is_empty() {
        out["provider_data"] = json!(call.provider_data);
    }
    out
}

/// `validate_tool_results!`: what each call found, in the calls' order.
fn checked_results(
    state: &AppState,
    expected: &[Value],
    results: &[ToolResult],
) -> Result<Vec<String>, AppError> {
    if expected.is_empty() {
        return Err(error(state, "no_pending_tool_calls", &[]));
    }
    let ids: Vec<&str> = expected
        .iter()
        .map(|call| call["id"].as_str().unwrap_or_default())
        .collect();
    let again = |i: usize| ids[..i].contains(&ids[i]);
    if (0..ids.len()).any(|i| crate::ruby::is_blank(ids[i]) || again(i)) {
        return Err(bad_token(state));
    }
    let mut twice: Vec<&str> = Vec::new();
    let mut extra: Vec<&str> = Vec::new();
    for (i, result) in results.iter().enumerate() {
        let id = result.id.as_str();
        if results[..i].iter().any(|r| r.id == id) {
            if !twice.contains(&id) {
                twice.push(id);
            }
        } else if !ids.contains(&id) {
            extra.push(id);
        }
    }
    let given = |id: &str| results.iter().find(|r| r.id == id);
    let missing: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| given(id).is_none())
        .collect();
    for (key, wrong) in [
        ("duplicate_tool_results", twice),
        ("missing_tool_results", missing),
        ("unexpected_tool_results", extra),
    ] {
        if !wrong.is_empty() {
            return Err(error(state, key, &[("ids", &wrong.join(", "))]));
        }
    }
    ids.iter()
        .map(|id| match given(id).map(|r| &r.content) {
            None | Some(Value::Null) => {
                Err(error(state, "invalid_tool_result_content", &[("id", id)]))
            }
            Some(Value::String(content)) => Ok(content.clone()),
            Some(content) => Ok(rails_json(content)),
        })
        .collect()
}
