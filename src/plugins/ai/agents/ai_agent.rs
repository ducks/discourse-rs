//! `AiAgent` (app/models/ai_agent.rb): an agent's row, the attributes the
//! admin assigns (`ai_agent_params`), its validations and callbacks, its
//! destruction, its bot user (`ensure_user!`, `create_user!`), and
//! LocalizedAiAgentSerializer with the features using it.
//!
//! Refused here, each with its ROADMAP item: RAG document sources and
//! uploads with embeddings on (202e), MCP server assignments (the MCP
//! admin, 202f).

use std::sync::LazyLock;

use chrono::NaiveDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::ai_tool::AiTool;
use super::catalog;
use super::errors::{Errors, Numericality};
use crate::i18n::I18n;
use crate::plugins::ai::llm_model::{
    cast_boolean, cast_float, cast_integer, cast_string, permitted_scalar, value_to_s,
};
use crate::site_settings::{Definitions, SiteSettings};
use crate::{AppError, Unsupported};

/// `AiAgent::MAX_SUBAGENTS`
pub const MAX_SUBAGENTS: usize = 20;
/// `AiAgent::MAX_AGENTS_PER_SITE`
pub const MAX_AGENTS_PER_SITE: i64 = 500;
/// `Group::AUTO_GROUPS[:everyone]` and `[:logged_in_users]`
const EVERYONE: i32 = 0;
const LOGGED_IN_USERS: i32 = 5;

/// An ai_agents row (the ignored columns left out).
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AiAgent {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub system_prompt: String,
    pub allowed_group_ids: Vec<i32>,
    pub created_by_id: Option<i32>,
    pub enabled: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub system: bool,
    pub priority: bool,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub user_id: Option<i32>,
    pub vision_enabled: bool,
    pub vision_max_pixels: i32,
    pub rag_chunk_tokens: i32,
    pub rag_chunk_overlap_tokens: i32,
    pub rag_conversation_chunks: i32,
    pub tools: Value,
    pub forced_tool_count: i32,
    pub allow_chat_channel_mentions: bool,
    pub allow_chat_direct_messages: bool,
    pub allow_topic_mentions: bool,
    pub allow_personal_messages: bool,
    pub force_default_llm: bool,
    pub rag_llm_model_id: Option<i64>,
    pub default_llm_id: Option<i64>,
    pub response_format: Option<Value>,
    pub examples: Option<Value>,
    pub show_thinking: bool,
    pub max_turn_tokens: Option<i32>,
    pub compression_threshold: i32,
    pub require_approval: bool,
    pub thinking_effort: Option<String>,
    pub subagent_ids: Vec<i64>,
    pub external_bot: bool,
    pub title_llm_model_id: Option<i64>,
}

pub const COLUMNS: &str = "id, name, description, system_prompt, allowed_group_ids, \
     created_by_id, enabled, created_at, updated_at, system, priority, temperature, top_p, user_id, \
     vision_enabled, vision_max_pixels, rag_chunk_tokens, rag_chunk_overlap_tokens, \
     rag_conversation_chunks, tools, forced_tool_count, allow_chat_channel_mentions, \
     allow_chat_direct_messages, allow_topic_mentions, allow_personal_messages, force_default_llm, \
     rag_llm_model_id, default_llm_id, response_format, examples, show_thinking, max_turn_tokens, \
     compression_threshold, require_approval, thinking_effort, subagent_ids, external_bot, \
     title_llm_model_id";

/// A system agent class (`Agent.system_agents`), recorded in tools.json.
#[derive(Debug, Deserialize)]
pub struct SystemAgent {
    pub id: i64,
    pub class: String,
    name: KeyOrText,
    description: KeyOrText,
    pub supports_bot_user: bool,
    /// None for another plugin's agent, which builds its prompt as it runs.
    pub runtime: Option<Runtime>,
}

/// What a system agent's class says of it; `%{name}` in the prompt is what
/// it reads of the site.
#[derive(Debug, Deserialize)]
pub struct Runtime {
    pub system_prompt: String,
    /// Class names.
    pub tools: Vec<String>,
    pub force_tool_use: Vec<String>,
    pub forced_tool_count: i32,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub response_format: Option<Value>,
    pub examples: Value,
}

#[derive(Debug, Deserialize)]
struct KeyOrText {
    key: Option<String>,
    text: Option<String>,
}

impl KeyOrText {
    fn resolve(&self, i18n: &I18n) -> String {
        match (&self.key, &self.text) {
            (Some(key), _) => catalog::t_or_missing(i18n, key),
            (None, Some(text)) => text.clone(),
            _ => String::new(),
        }
    }
}

#[derive(Deserialize)]
struct Recorded {
    system_agents: Vec<SystemAgent>,
}

static SYSTEM_AGENTS: LazyLock<Vec<SystemAgent>> = LazyLock::new(|| {
    serde_json::from_str::<Recorded>(include_str!("tools.json"))
        .expect("agents/tools.json is JSON")
        .system_agents
});

/// `Agent.system_agents_by_id[id]`
pub fn system_agent(id: i64) -> Option<&'static SystemAgent> {
    SYSTEM_AGENTS.iter().find(|a| a.id == id)
}

impl SystemAgent {
    pub fn name(&self, i18n: &I18n) -> String {
        self.name.resolve(i18n)
    }

    pub fn description(&self, i18n: &I18n) -> String {
        self.description.resolve(i18n)
    }
}

impl AiAgent {
    /// An agent not yet saved, with the columns' defaults.
    pub fn new() -> AiAgent {
        let now = crate::clock::now_naive();
        AiAgent {
            id: 0,
            name: String::new(),
            description: String::new(),
            system_prompt: String::new(),
            allowed_group_ids: Vec::new(),
            created_by_id: None,
            enabled: true,
            created_at: now,
            updated_at: now,
            system: false,
            priority: false,
            temperature: None,
            top_p: None,
            user_id: None,
            vision_enabled: false,
            vision_max_pixels: 1_048_576,
            rag_chunk_tokens: 374,
            rag_chunk_overlap_tokens: 10,
            rag_conversation_chunks: 10,
            tools: json!([]),
            forced_tool_count: -1,
            allow_chat_channel_mentions: false,
            allow_chat_direct_messages: false,
            allow_topic_mentions: false,
            allow_personal_messages: true,
            force_default_llm: false,
            rag_llm_model_id: None,
            default_llm_id: None,
            response_format: None,
            examples: None,
            show_thinking: true,
            max_turn_tokens: None,
            compression_threshold: 80,
            require_approval: false,
            thinking_effort: None,
            subagent_ids: Vec::new(),
            external_bot: false,
            title_llm_model_id: None,
        }
    }

    pub async fn find(conn: &mut PgConnection, id: i64) -> Result<Option<AiAgent>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM ai_agents WHERE id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await
    }

    /// `AiAgent.ordered`: priority first, then by name ignoring case.
    pub async fn ordered(conn: &mut PgConnection) -> Result<Vec<AiAgent>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM ai_agents ORDER BY priority DESC, lower(name) ASC, id"
        ))
        .fetch_all(conn)
        .await
    }

    /// `allowed_group_ids`: everyone read as logged in users while the
    /// granular anonymous permissions are on.
    pub fn effective_allowed_group_ids(
        &self,
        settings: &SiteSettings,
    ) -> Result<Vec<i32>, AppError> {
        if !settings
            .get("granular_anonymous_and_logged_in_groups_permissions")?
            .truthy()
        {
            return Ok(self.allowed_group_ids.clone());
        }
        let mut out: Vec<i32> = Vec::new();
        for id in &self.allowed_group_ids {
            let id = if *id == EVERYONE {
                LOGGED_IN_USERS
            } else {
                *id
            };
            if !out.contains(&id) {
                out.push(id);
            }
        }
        Ok(out)
    }

    /// `normalize_external_bot`: an external bot answers every
    /// conversation it gets, so only its groups say who may talk to it.
    pub fn normalize_external_bot(&mut self) {
        self.system_prompt = String::new();
        self.allow_personal_messages = true;
        self.allow_topic_mentions = true;
        self.allow_chat_direct_messages = true;
        self.allow_chat_channel_mentions = true;
    }

    /// `supports_bot_user?`
    pub fn supports_bot_user(&self) -> bool {
        !self.system || system_agent(self.id).is_some_and(|a| a.supports_bot_user)
    }

    /// `provisions_bot_user?`
    pub fn provisions_bot_user(&self) -> bool {
        !self.external_bot
            && self.enabled
            && self.supports_bot_user()
            && (self.force_default_llm
                || self.allow_topic_mentions
                || self.allow_personal_messages
                || self.allow_chat_direct_messages
                || self.allow_chat_channel_mentions)
    }

    /// `needs_user?`: automatic provisioning (the AI bot on) and an agent
    /// that speaks.
    pub fn needs_user(&self, settings: &SiteSettings) -> Result<bool, AppError> {
        Ok(settings.get("discourse_ai_enabled")?.truthy()
            && settings.get("ai_bot_enabled")?.truthy()
            && self.provisions_bot_user())
    }

    /// The name and description as the serializer shows them: a system
    /// agent's localized.
    pub fn localized_name(&self, i18n: &I18n) -> String {
        match system_agent(self.id).filter(|_| self.system) {
            Some(a) => a.name(i18n),
            None => self.name.clone(),
        }
    }

    pub fn localized_description(&self, i18n: &I18n) -> String {
        match system_agent(self.id).filter(|_| self.system) {
            Some(a) => a.description(i18n),
            None => self.description.clone(),
        }
    }

    /// The tool configs' names (a config is a name or `[name, options,
    /// force]`).
    fn tool_names(tools: &Value) -> Vec<Value> {
        tools
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|t| match t {
                        Value::Array(inner) => inner.first().cloned().unwrap_or(Value::Null),
                        other => other.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Default for AiAgent {
    fn default() -> Self {
        AiAgent::new()
    }
}

/// `ai_agent_params` as permitted, plus the controller's extras.
#[derive(Debug, Clone, Default)]
pub struct Permitted {
    pub attrs: Map<String, Value>,
    /// `ai_mcp_server_ids`, when `mcp_server_ids` was a list.
    pub mcp_server_ids: Option<Vec<i64>>,
    pub has_rag_uploads: bool,
    pub rag_upload_ids: Vec<Value>,
    pub rag_document_sources: Option<Value>,
}

impl Permitted {
    /// Without the RAG attachments and what indexes them again.
    pub fn drop_rag(&mut self) {
        self.has_rag_uploads = false;
        self.rag_upload_ids.clear();
        self.rag_document_sources = None;
        for key in ["rag_chunk_tokens", "rag_chunk_overlap_tokens"] {
            self.attrs.shift_remove(key);
        }
    }
}

/// Why `ai_agent_params` raised.
pub enum ParamsError {
    /// ActionController::ParameterMissing (400)
    Missing,
    /// InvalidSubagentIds (422 with the message)
    InvalidSubagentIds,
}

/// The scalar attributes `ai_agent_params` permits.
const SCALARS: [&str; 25] = [
    "name",
    "description",
    "enabled",
    "system_prompt",
    "priority",
    "top_p",
    "temperature",
    "thinking_effort",
    "default_llm_id",
    "vision_enabled",
    "vision_max_pixels",
    "rag_chunk_tokens",
    "rag_chunk_overlap_tokens",
    "rag_conversation_chunks",
    "rag_llm_model_id",
    "allow_chat_channel_mentions",
    "allow_chat_direct_messages",
    "allow_topic_mentions",
    "allow_personal_messages",
    "show_thinking",
    "forced_tool_count",
    "force_default_llm",
    "max_turn_tokens",
    "compression_threshold",
    "require_approval",
];

/// `ai_agent_payload`: `params[:ai_agent]`, present.
pub fn payload(params: &Map<String, Value>) -> Option<&Value> {
    params.get("ai_agent").filter(|v| catalog::present(v))
}

/// `Rails' deep_munge`: nils dropped from a list.
fn munge(items: &[Value]) -> Vec<Value> {
    items.iter().filter(|v| !v.is_null()).cloned().collect()
}

/// `normalize_subagent_ids`: a list of integers (or strings of them),
/// each once.
fn normalize_subagent_ids(raw: &Value) -> Result<Vec<i64>, ParamsError> {
    let Value::Array(items) = raw else {
        return Err(ParamsError::InvalidSubagentIds);
    };
    let mut out: Vec<i64> = Vec::new();
    for item in munge(items) {
        let id = match &item {
            Value::Number(n) if n.is_i64() => n.as_i64(),
            Value::String(s) => {
                let body = s.strip_prefix('-').unwrap_or(s);
                (!body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| s.parse::<i64>().ok())
                    .flatten()
            }
            _ => None,
        };
        let Some(id) = id else {
            return Err(ParamsError::InvalidSubagentIds);
        };
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// `permit_tools`: each config as `[name, options, force]`; a config whose
/// name is not a string ends the list as nil (which the NOT NULL column
/// refuses in Rails).
fn permit_tools(tools: &Value) -> Result<Value, AppError> {
    let Value::Array(items) = tools else {
        return Ok(json!([]));
    };
    let mut out = Vec::new();
    for item in munge(items) {
        let (tool, options, force) = match &item {
            // deep_munge drops a config's nils too: ["Search", null, false]
            // arrives as ["Search", false].
            Value::Array(parts) => {
                let parts = munge(parts);
                (
                    parts.first().cloned().unwrap_or(Value::Null),
                    parts.get(1).cloned().unwrap_or(Value::Null),
                    parts.get(2).cloned().unwrap_or(Value::Null),
                )
            }
            other => (other.clone(), Value::Null, Value::Null),
        };
        if !tool.is_string() {
            return Err(Unsupported(
                "an agent tool config without a name (Rails saves nil tools and fails)",
            )
            .into());
        }
        let force = !matches!(force, Value::Null | Value::Bool(false));
        out.push(json!([tool, options, force]));
    }
    Ok(Value::Array(out))
}

/// `permit_response_format`: each hash as given, anything else false.
fn permit_response_format(v: &Value) -> Value {
    match v {
        Value::Array(items) => Value::Array(
            munge(items)
                .into_iter()
                .map(|e| if e.is_object() { e } else { Value::Bool(false) })
                .collect(),
        ),
        _ => json!([]),
    }
}

/// `permit_examples`: each example's first two entries as strings.
fn permit_examples(v: &Value) -> Result<Value, AppError> {
    let Value::Array(items) = v else {
        return Ok(json!([]));
    };
    let mut out = Vec::new();
    for item in munge(items) {
        let Value::Array(parts) = item else {
            return Err(Unsupported("an agent example that is not a list (Rails raises)").into());
        };
        let pair: Vec<Value> = munge(&parts)
            .iter()
            .take(2)
            .map(|p| match p {
                Value::String(s) => json!(s),
                Value::Number(n) => json!(n.to_string()),
                Value::Bool(b) => json!(b.to_string()),
                _ => json!(crate::ruby::inspect_json(p)),
            })
            .collect();
        out.push(Value::Array(pair));
    }
    Ok(Value::Array(out))
}

/// `ai_agent_params`
pub fn permit(payload: &Value) -> Result<Result<Permitted, ParamsError>, AppError> {
    let Value::Object(o) = payload else {
        return Ok(Err(ParamsError::Missing));
    };
    let mut attrs = Map::new();
    for key in SCALARS {
        if let Some(v) = o.get(key).filter(|v| permitted_scalar(v)) {
            attrs.insert(key.to_string(), v.clone());
        }
    }
    if let Some(Value::Array(items)) = o.get("allowed_group_ids") {
        let items = munge(items);
        if items.iter().all(permitted_scalar) {
            attrs.insert("allowed_group_ids".into(), Value::Array(items));
        }
    }
    let mcp_server_ids = match o.get("mcp_server_ids") {
        Some(Value::Array(items)) => Some(
            munge(items)
                .iter()
                .filter(|v| catalog::present(v))
                .map(|v| cast_integer(v).unwrap_or(0))
                .collect(),
        ),
        _ => None,
    };
    if o.contains_key("subagent_ids") {
        match normalize_subagent_ids(&o["subagent_ids"]) {
            Ok(ids) => {
                attrs.insert("subagent_ids".into(), json!(ids));
            }
            Err(e) => return Ok(Err(e)),
        }
    }
    if let Some(tools) = o.get("tools").filter(|v| truthy(v)) {
        attrs.insert("tools".into(), permit_tools(tools)?);
    }
    if let Some(rf) = o.get("response_format").filter(|v| truthy(v)) {
        attrs.insert("response_format".into(), permit_response_format(rf));
    }
    if let Some(ex) = o.get("examples").filter(|v| truthy(v)) {
        attrs.insert("examples".into(), permit_examples(ex)?);
    }
    let rag_uploads = o.get("rag_uploads");
    let rag_upload_ids = rag_uploads
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|u| u.get("id").cloned()).collect())
        .unwrap_or_default();
    Ok(Ok(Permitted {
        attrs,
        mcp_server_ids,
        has_rag_uploads: rag_uploads.is_some_and(|v| v.is_array() || v.is_object()),
        rag_upload_ids,
        rag_document_sources: o.get("rag_document_sources_attributes").cloned(),
    }))
}

/// Ruby truthiness of a param (nil and false are not).
fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
}

/// The raw values the numericality validations read, by attribute.
pub type Raw = Map<String, Value>;

/// Integer columns validated with numericality.
const NUMERIC: [&str; 7] = [
    "vision_max_pixels",
    "rag_chunk_tokens",
    "rag_chunk_overlap_tokens",
    "rag_conversation_chunks",
    "forced_tool_count",
    "max_turn_tokens",
    "compression_threshold",
];

/// What an assignment set to nil (columns that may not be nil).
#[derive(Debug, Default)]
pub struct Nils {
    pub name: bool,
    pub description: bool,
    pub system_prompt: bool,
    /// A NOT NULL integer or boolean column given nil.
    pub not_null: Vec<String>,
}

/// `assign_attributes(permitted)` with the columns' casts.
pub fn assign(agent: &mut AiAgent, permitted: &Permitted, raw: &mut Raw, nils: &mut Nils) {
    for (key, value) in &permitted.attrs {
        let k = key.as_str();
        if NUMERIC.contains(&k) {
            raw.insert(key.clone(), value.clone());
        }
        let int = || cast_integer(value).map(|i| i as i32);
        let boolean = |field: &mut bool, nils: &mut Nils| match cast_boolean(value) {
            Some(b) => *field = b,
            None => nils.not_null.push(key.clone()),
        };
        match k {
            "name" => match cast_string(value) {
                Some(s) => agent.name = s,
                None => {
                    agent.name = String::new();
                    nils.name = true;
                }
            },
            "description" => match cast_string(value) {
                Some(s) => agent.description = s,
                None => {
                    agent.description = String::new();
                    nils.description = true;
                }
            },
            "system_prompt" => match cast_string(value) {
                Some(s) => agent.system_prompt = s,
                None => {
                    agent.system_prompt = String::new();
                    nils.system_prompt = true;
                }
            },
            "enabled" => boolean(&mut agent.enabled, nils),
            "priority" => boolean(&mut agent.priority, nils),
            "vision_enabled" => boolean(&mut agent.vision_enabled, nils),
            "allow_chat_channel_mentions" => boolean(&mut agent.allow_chat_channel_mentions, nils),
            "allow_chat_direct_messages" => boolean(&mut agent.allow_chat_direct_messages, nils),
            "allow_topic_mentions" => boolean(&mut agent.allow_topic_mentions, nils),
            "allow_personal_messages" => boolean(&mut agent.allow_personal_messages, nils),
            "show_thinking" => boolean(&mut agent.show_thinking, nils),
            "force_default_llm" => boolean(&mut agent.force_default_llm, nils),
            "require_approval" => boolean(&mut agent.require_approval, nils),
            "top_p" => agent.top_p = cast_float(value),
            "temperature" => agent.temperature = cast_float(value),
            "thinking_effort" => agent.thinking_effort = cast_string(value),
            "default_llm_id" => agent.default_llm_id = cast_integer(value),
            "rag_llm_model_id" => agent.rag_llm_model_id = cast_integer(value),
            "max_turn_tokens" => agent.max_turn_tokens = int(),
            "compression_threshold" => match int() {
                Some(i) => agent.compression_threshold = i,
                // before_validation's `||= 80`
                None => {
                    agent.compression_threshold = 80;
                    raw.insert(key.clone(), json!(80));
                }
            },
            "vision_max_pixels"
            | "rag_chunk_tokens"
            | "rag_chunk_overlap_tokens"
            | "rag_conversation_chunks"
            | "forced_tool_count" => match int() {
                Some(i) => match k {
                    "vision_max_pixels" => agent.vision_max_pixels = i,
                    "rag_chunk_tokens" => agent.rag_chunk_tokens = i,
                    "rag_chunk_overlap_tokens" => agent.rag_chunk_overlap_tokens = i,
                    "rag_conversation_chunks" => agent.rag_conversation_chunks = i,
                    _ => agent.forced_tool_count = i,
                },
                None => nils.not_null.push(key.clone()),
            },
            "allowed_group_ids" => {
                agent.allowed_group_ids = value
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| cast_integer(v).map_or(0, |i| i as i32))
                            .collect()
                    })
                    .unwrap_or_default();
            }
            "subagent_ids" => {
                agent.subagent_ids = value
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_i64).collect())
                    .unwrap_or_default();
            }
            "tools" => agent.tools = value.clone(),
            "response_format" => agent.response_format = Some(value.clone()),
            "examples" => agent.examples = Some(value.clone()),
            _ => {}
        }
    }
}

/// What the validations compare against.
pub struct ValidationContext<'a> {
    pub i18n: &'a I18n,
    pub defs: &'a Definitions,
    pub settings: &'a SiteSettings,
    /// The row as it was, for an update.
    pub before: Option<&'a AiAgent>,
    pub raw: &'a Raw,
    pub nils: &'a Nils,
}

fn t(i18n: &I18n, key: &str, args: &[(&str, &str)]) -> String {
    crate::plugins::ai::t(i18n, &format!("discourse_ai.ai_bot.agents.{key}"), args)
}

/// Ruby's `String#capitalize`: the first character up, the rest down.
fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

/// AiAgent's validations, in their declaration order.
pub async fn validate(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    agent: &AiAgent,
) -> Result<Vec<String>, AppError> {
    let mut e = Errors::new(cx.i18n, "ai_agent");
    let name = (!cx.nils.name).then_some(agent.name.as_str());
    if e.presence("name", name) {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE name = $1 AND id <> $2)",
        )
        .bind(&agent.name)
        .bind(agent.id)
        .fetch_one(&mut *conn)
        .await?;
        if taken {
            e.add("name", "taken", &[]);
        }
    }
    e.max_length("name", name, 100);
    let description = (!cx.nils.description).then_some(agent.description.as_str());
    e.presence("description", description);
    e.max_length("description", description, 2000);
    if !agent.external_bot {
        let prompt = (!cx.nils.system_prompt).then_some(agent.system_prompt.as_str());
        e.presence("system_prompt", prompt);
        e.max_length("system_prompt", prompt, 10_000_000);
    }
    let user_changed = cx
        .before
        .map_or(agent.user_id.is_some(), |b| b.user_id != agent.user_id);
    // fixed_engine
    if let Some(before) = cx.before {
        if before.external_bot != agent.external_bot {
            e.add("external_bot", "invalid", &[]);
        }
        if agent.external_bot && user_changed {
            e.add("user_id", "invalid", &[]);
        }
    }
    if agent.external_bot {
        external_bot_configuration(conn, cx, agent, user_changed, &mut e).await?;
    }
    if user_changed && !agent.external_bot {
        bot_user_not_already_connected(conn, cx, agent, &mut e).await?;
    }
    if let Some(before) = cx.before
        && agent.system
    {
        system_agent_unchangeable(&mut e, cx.i18n, before, agent);
    }
    if agent.force_default_llm && agent.default_llm_id.is_none() {
        e.add_message("base", &t(cx.i18n, "forced_default_llm_required", &[]));
    }
    well_formated_examples(&mut e, cx.i18n, agent);
    let raw = |attr: &str, current: Value| cx.raw.get(attr).cloned().unwrap_or(current);
    e.numericality(
        "max_turn_tokens",
        &raw("max_turn_tokens", json!(agent.max_turn_tokens)),
        agent.max_turn_tokens.is_none(),
        &Numericality {
            greater_than: Some(0.0),
            allow_nil: true,
            ..Default::default()
        },
    );
    e.numericality(
        "compression_threshold",
        &raw("compression_threshold", json!(agent.compression_threshold)),
        false,
        &Numericality {
            greater_than_or_equal_to: Some(20.0),
            less_than_or_equal_to: Some(99.0),
            ..Default::default()
        },
    );
    e.numericality(
        "vision_max_pixels",
        &raw("vision_max_pixels", json!(agent.vision_max_pixels)),
        false,
        &Numericality {
            greater_than: Some(0.0),
            ..Default::default()
        },
    );
    if let Some(effort) = &agent.thinking_effort
        && effort != "default"
        && !crate::plugins::ai::completions::thinking_config::VALUES.contains(&effort.as_str())
    {
        e.add("thinking_effort", "inclusion", &[]);
    }
    for (attr, current, limit) in [
        ("rag_chunk_tokens", agent.rag_chunk_tokens, 0.0),
        (
            "rag_chunk_overlap_tokens",
            agent.rag_chunk_overlap_tokens,
            -1.0,
        ),
        (
            "rag_conversation_chunks",
            agent.rag_conversation_chunks,
            0.0,
        ),
        ("forced_tool_count", agent.forced_tool_count, -2.0),
    ] {
        e.numericality(
            attr,
            &raw(attr, json!(current)),
            false,
            &Numericality {
                greater_than: Some(limit),
                ..Default::default()
            },
        );
    }
    tools_can_not_be_duplicated(conn, &mut e, cx, agent).await?;
    native_tools_require_supported_forced_llm(conn, &mut e, cx.i18n, agent).await?;
    subagent_ids_are_valid(conn, &mut e, cx.i18n, agent).await?;
    if !agent.subagent_ids.is_empty() {
        let names = configured_tool_function_names(conn, cx, agent).await?;
        if names.iter().any(|n| n.eq_ignore_ascii_case("spawn_agent")) {
            e.add_message("tools", &t(cx.i18n, "subagent_tool_collision", &[]));
        }
    }
    // rag_document_sources_count_within_limit: sources are refused (202e).
    if user_changed && agent.user_id.is_some() && !agent.supports_bot_user() {
        e.add_message("base", &t(cx.i18n, "bot_user_unsupported", &[]));
    }
    Ok(e.messages)
}

/// `external_bot_configuration`
async fn external_bot_configuration(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    agent: &AiAgent,
    user_changed: bool,
    e: &mut Errors<'_>,
) -> Result<(), AppError> {
    let enabling = cx.before.is_some_and(|b| !b.enabled && agent.enabled);
    if cx.before.is_none() || user_changed || enabling {
        if !interactive_speaker(conn, agent, cx.before.is_some() && !user_changed).await? {
            let key = if cx.before.is_none() {
                "interactive_bot_required"
            } else {
                "connected_bot_required"
            };
            e.add_message("base", &t(cx.i18n, key, &[]));
        } else {
            let model: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM llm_models WHERE user_id = $1)")
                    .bind(agent.user_id)
                    .fetch_one(&mut *conn)
                    .await?;
            if model {
                e.add_message("base", &t(cx.i18n, "bot_already_connected", &[]));
            } else {
                bot_user_not_already_connected(conn, cx, agent, e).await?;
            }
        }
    }
    if let Some(id) = agent.title_llm_model_id {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM llm_models WHERE id = $1)")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
        if !exists {
            e.add("title_llm_model_id", "invalid", &[]);
        }
    }
    Ok(())
}

/// `interactive_speaker?`: an active interactive bot that is not staff,
/// or, for an external agent already `connected` to it, one whose staff
/// roles were all granted to the bot.
pub async fn interactive_speaker(
    conn: &mut PgConnection,
    agent: &AiAgent,
    connected: bool,
) -> Result<bool, AppError> {
    let Some(id) = agent.user_id else {
        return Ok(false);
    };
    let speaks: Option<bool> = sqlx::query_scalar(
        "SELECT active AND interactive_bot AND id <= 0 AND id <> -1 FROM users WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if speaks != Some(true) {
        return Ok(false);
    }
    let Some(bot) = crate::bot_roles::Bot::find(&mut *conn, id).await? else {
        return Ok(false);
    };
    if !bot.admin && !bot.moderator {
        return Ok(true);
    }
    if !agent.external_bot || !connected {
        return Ok(false);
    }
    let grants = crate::bot_roles::grants_of(conn, id).await?;
    Ok(crate::bot_roles::manages_all_staff_roles(&bot, &grants))
}

async fn bot_user_not_already_connected(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    agent: &AiAgent,
    e: &mut Errors<'_>,
) -> Result<(), AppError> {
    let Some(user_id) = agent.user_id else {
        return Ok(());
    };
    let previous = cx.before.and_then(|b| b.user_id);
    sqlx::query("SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR UPDATE")
        .bind(
            [Some(user_id), previous]
                .into_iter()
                .flatten()
                .collect::<Vec<i32>>(),
        )
        .execute(&mut *conn)
        .await?;
    let connected: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE user_id = $1 AND id <> $2 \
         AND (external_bot OR $3))",
    )
    .bind(user_id)
    .bind(agent.id)
    .bind(agent.external_bot)
    .fetch_one(&mut *conn)
    .await?;
    if connected {
        e.add_message("base", &t(cx.i18n, "bot_already_connected", &[]));
    }
    Ok(())
}

/// `system_agent_unchangeable`
fn system_agent_unchangeable(e: &mut Errors<'_>, i18n: &I18n, before: &AiAgent, agent: &AiAgent) {
    let message = t(i18n, "cannot_edit_system_agent", &[]);
    if before.top_p != agent.top_p
        || before.temperature != agent.temperature
        || before.system_prompt != agent.system_prompt
        || before.name != agent.name
        || before.description != agent.description
        || before.subagent_ids != agent.subagent_ids
    {
        e.add_message("base", &message);
    } else if before.tools != agent.tools {
        let set = |v: &Value| {
            let mut names: Vec<String> = AiAgent::tool_names(v)
                .iter()
                .map(|n| n.to_string())
                .collect();
            names.sort();
            names.dedup();
            names
        };
        if set(&before.tools) != set(&agent.tools) {
            e.add_message("base", &message);
        }
    } else if before.response_format != agent.response_format {
        let keys = |v: &Option<Value>| {
            let mut keys: Vec<String> = v
                .as_ref()
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|f| f.get("key").map(|k| k.to_string()).unwrap_or_default())
                        .collect()
                })
                .unwrap_or_default();
            keys.sort();
            keys.dedup();
            keys
        };
        if keys(&before.response_format) != keys(&agent.response_format) {
            e.add_message("base", &message);
        }
    } else if before.examples != agent.examples {
        let flat = |v: &Option<Value>| {
            let mut items: Vec<String> = Vec::new();
            fn walk(v: &Value, out: &mut Vec<String>) {
                match v {
                    Value::Array(a) => a.iter().for_each(|i| walk(i, out)),
                    other => out.push(other.to_string()),
                }
            }
            if let Some(v) = v {
                walk(v, &mut items);
            }
            items.sort();
            items.dedup();
            items
        };
        if flat(&before.examples) != flat(&agent.examples) {
            e.add_message("base", &message);
        }
    }
}

/// `well_formated_examples`: pairs of present strings.
fn well_formated_examples(e: &mut Errors<'_>, i18n: &I18n, agent: &AiAgent) {
    let Some(examples) = agent.examples.as_ref().filter(|v| catalog::present(v)) else {
        return;
    };
    let ok = examples.as_array().is_some_and(|a| {
        a.iter().all(|ex| {
            ex.as_array()
                .is_some_and(|p| p.len() == 2 && p.iter().all(catalog::present))
        })
    });
    if !ok {
        e.add_message(
            "examples",
            &crate::plugins::ai::t(i18n, "discourse_ai.agents.malformed_examples", &[]),
        );
    }
}

/// `tools_can_not_be_duplicated`: a tool picked twice, or a built-in tool
/// and a custom one with its function name.
async fn tools_can_not_be_duplicated(
    conn: &mut PgConnection,
    e: &mut Errors<'_>,
    cx: &ValidationContext<'_>,
    agent: &AiAgent,
) -> Result<(), AppError> {
    if !agent.tools.is_array() {
        return Ok(());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut custom_ids: Vec<i64> = Vec::new();
    let mut builtin_by_name: Vec<(String, String)> = Vec::new();
    for name in AiAgent::tool_names(&agent.tools) {
        let tool_id = value_to_s(&name).unwrap_or_default();
        let custom_id = tool_id.strip_prefix("custom-").map(crate::ruby::to_i);
        if seen.contains(&tool_id) {
            let custom_name: Option<String> = match custom_id {
                Some(id) => {
                    sqlx::query_scalar("SELECT name FROM ai_tools WHERE id = $1")
                        .bind(id)
                        .fetch_optional(&mut *conn)
                        .await?
                }
                None => None,
            };
            let label = match custom_name {
                Some(n) => crate::plugins::ai::t(
                    cx.i18n,
                    "discourse_ai.tools.custom_name",
                    &[("name", &capitalize(&n))],
                ),
                None => tool_id.clone(),
            };
            e.add("tools", "duplicate_tool", &[("tool", &label)]);
            return Ok(());
        }
        seen.push(tool_id.clone());
        match custom_id {
            Some(id) => custom_ids.push(id),
            None => {
                let lower = tool_id.to_lowercase();
                match builtin_by_name.iter_mut().find(|(k, _)| *k == lower) {
                    Some(entry) => entry.1 = tool_id.clone(),
                    None => builtin_by_name.push((lower, tool_id.clone())),
                }
            }
        }
    }
    if !e.is_empty() || builtin_by_name.is_empty() || custom_ids.is_empty() {
        return Ok(());
    }
    let tools: Vec<(String, String)> =
        sqlx::query_as("SELECT name, tool_name FROM ai_tools WHERE id = ANY($1)")
            .bind(&custom_ids)
            .fetch_all(&mut *conn)
            .await?;
    for (name, tool_name) in tools {
        let Some((_, builtin)) = builtin_by_name
            .iter()
            .find(|(k, _)| *k == tool_name.to_lowercase())
        else {
            continue;
        };
        let custom = crate::plugins::ai::t(
            cx.i18n,
            "discourse_ai.tools.custom_name",
            &[("name", &capitalize(&name))],
        );
        e.add(
            "tools",
            "conflicting_tool_names",
            &[
                ("builtin_tool", builtin),
                ("custom_tool", &custom),
                ("tool_name", &tool_name),
            ],
        );
        break;
    }
    Ok(())
}

/// `native_tools_require_supported_forced_llm`
async fn native_tools_require_supported_forced_llm(
    conn: &mut PgConnection,
    e: &mut Errors<'_>,
    i18n: &I18n,
    agent: &AiAgent,
) -> Result<(), AppError> {
    let native: Vec<String> = AiAgent::tool_names(&agent.tools)
        .iter()
        .filter_map(|n| n.as_str())
        .filter_map(|n| n.strip_prefix(catalog::NATIVE_PREFIX))
        .map(str::to_string)
        .collect();
    if native.is_empty() {
        return Ok(());
    }
    let model: Option<(String, Option<String>)> = match agent.default_llm_id {
        Some(id) => {
            sqlx::query_as("SELECT provider, url FROM llm_models WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let Some((provider, url)) = model.filter(|_| agent.force_default_llm) else {
        e.add_message("tools", &t(i18n, "native_tool_requires_forced_llm", &[]));
        return Ok(());
    };
    let supported: Vec<&str> = catalog::NATIVE_TOOLS
        .iter()
        .filter(|t| t.supported(&provider, url.as_deref()))
        .map(|t| t.id)
        .collect();
    if native.iter().any(|n| !supported.contains(&n.as_str())) {
        e.add_message("tools", &t(i18n, "native_tool_unsupported_by_llm", &[]));
    }
    Ok(())
}

/// `subagent_ids_are_valid`
async fn subagent_ids_are_valid(
    conn: &mut PgConnection,
    e: &mut Errors<'_>,
    i18n: &I18n,
    agent: &AiAgent,
) -> Result<(), AppError> {
    let ids = &agent.subagent_ids;
    if ids.is_empty() {
        return Ok(());
    }
    if ids.len() > MAX_SUBAGENTS {
        e.add_message(
            "subagent_ids",
            &t(
                i18n,
                "too_many_subagents",
                &[("max", &MAX_SUBAGENTS.to_string())],
            ),
        );
    }
    if agent.id != 0 && ids.contains(&agent.id) {
        e.add_message("subagent_ids", &t(i18n, "subagent_self", &[]));
    }
    let found: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM ai_agents WHERE id = ANY($1) AND external_bot = FALSE")
            .bind(ids)
            .fetch_all(&mut *conn)
            .await?;
    let missing: Vec<String> = ids
        .iter()
        .filter(|id| !found.contains(id))
        .map(i64::to_string)
        .collect();
    if !missing.is_empty() {
        e.add_message(
            "subagent_ids",
            &t(i18n, "subagents_not_found", &[("ids", &missing.join(", "))]),
        );
    }
    Ok(())
}

/// `configured_tool_function_names`
async fn configured_tool_function_names(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    agent: &AiAgent,
) -> Result<Vec<String>, AppError> {
    let mut out = Vec::new();
    for name in AiAgent::tool_names(&agent.tools) {
        let name = value_to_s(&name).unwrap_or_default();
        if crate::ruby::is_blank(&name) {
            continue;
        }
        if let Some(id) = name.strip_prefix("custom-") {
            if let Some(tool) = AiTool::find(conn, crate::ruby::to_i(id)).await? {
                out.push(tool.function_call_name().to_string());
            }
        } else if let Some(def) = catalog::builtin_tool_by_name(&name)
            .or_else(|| catalog::external_tool_by_name(cx.defs, cx.settings, &name))
        {
            out.push(def.function_name(cx.settings)?);
        }
    }
    Ok(out)
}

/// Saves a valid agent: the insert or update, then after_update's RAG
/// fragments reset and spam model sync, and after_save's bot user
/// activation.
pub async fn save(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    agent: &mut AiAgent,
    before: Option<&AiAgent>,
) -> Result<(), AppError> {
    let now = crate::clock::now_naive();
    match before {
        None => {
            agent.created_at = now;
            agent.updated_at = now;
            agent.id = sqlx::query_scalar(
                "INSERT INTO ai_agents (name, description, system_prompt, allowed_group_ids, \
                 created_by_id, enabled, created_at, updated_at, system, priority, temperature, \
                 top_p, user_id, vision_enabled, vision_max_pixels, rag_chunk_tokens, \
                 rag_chunk_overlap_tokens, rag_conversation_chunks, tools, forced_tool_count, \
                 allow_chat_channel_mentions, allow_chat_direct_messages, allow_topic_mentions, \
                 allow_personal_messages, force_default_llm, rag_llm_model_id, default_llm_id, \
                 response_format, examples, show_thinking, max_turn_tokens, compression_threshold, \
                 require_approval, thinking_effort, subagent_ids, external_bot, title_llm_model_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, \
                 $17, $18::text::json, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, $30, \
                 $31, $32, $33, $34, $35, $36) RETURNING id",
            )
            .bind(&agent.name)
            .bind(&agent.description)
            .bind(&agent.system_prompt)
            .bind(&agent.allowed_group_ids)
            .bind(agent.created_by_id)
            .bind(agent.enabled)
            .bind(now)
            .bind(agent.system)
            .bind(agent.priority)
            .bind(agent.temperature)
            .bind(agent.top_p)
            .bind(agent.user_id)
            .bind(agent.vision_enabled)
            .bind(agent.vision_max_pixels)
            .bind(agent.rag_chunk_tokens)
            .bind(agent.rag_chunk_overlap_tokens)
            .bind(agent.rag_conversation_chunks)
            .bind(crate::web_hooks::to_json(&agent.tools))
            .bind(agent.forced_tool_count)
            .bind(agent.allow_chat_channel_mentions)
            .bind(agent.allow_chat_direct_messages)
            .bind(agent.allow_topic_mentions)
            .bind(agent.allow_personal_messages)
            .bind(agent.force_default_llm)
            .bind(agent.rag_llm_model_id)
            .bind(agent.default_llm_id)
            .bind(&agent.response_format)
            .bind(&agent.examples)
            .bind(agent.show_thinking)
            .bind(agent.max_turn_tokens)
            .bind(agent.compression_threshold)
            .bind(agent.require_approval)
            .bind(&agent.thinking_effort)
            .bind(&agent.subagent_ids)
            .bind(agent.external_bot)
            .bind(agent.title_llm_model_id)
            .fetch_one(&mut *conn)
            .await?;
            sync_bot_user_activation(conn, agent, None, false).await?;
        }
        Some(before) => {
            let unchanged = AiAgent {
                updated_at: before.updated_at,
                ..agent.clone()
            };
            if &unchanged == before {
                return Ok(());
            }
            agent.updated_at = now;
            sqlx::query(
                "UPDATE ai_agents SET name = $2, description = $3, system_prompt = $4, \
                 allowed_group_ids = $5, enabled = $6, priority = $7, temperature = $8, top_p = $9, \
                 user_id = $10, vision_enabled = $11, vision_max_pixels = $12, rag_chunk_tokens = $13, \
                 rag_chunk_overlap_tokens = $14, rag_conversation_chunks = $15, \
                 tools = $16::text::json, forced_tool_count = $17, allow_chat_channel_mentions = $18, \
                 allow_chat_direct_messages = $19, allow_topic_mentions = $20, \
                 allow_personal_messages = $21, force_default_llm = $22, rag_llm_model_id = $23, \
                 default_llm_id = $24, response_format = $25, examples = $26, show_thinking = $27, \
                 max_turn_tokens = $28, compression_threshold = $29, require_approval = $30, \
                 thinking_effort = $31, subagent_ids = $32, updated_at = $33, \
                 title_llm_model_id = $34 WHERE id = $1",
            )
            .bind(agent.id)
            .bind(&agent.name)
            .bind(&agent.description)
            .bind(&agent.system_prompt)
            .bind(&agent.allowed_group_ids)
            .bind(agent.enabled)
            .bind(agent.priority)
            .bind(agent.temperature)
            .bind(agent.top_p)
            .bind(agent.user_id)
            .bind(agent.vision_enabled)
            .bind(agent.vision_max_pixels)
            .bind(agent.rag_chunk_tokens)
            .bind(agent.rag_chunk_overlap_tokens)
            .bind(agent.rag_conversation_chunks)
            .bind(crate::web_hooks::to_json(&agent.tools))
            .bind(agent.forced_tool_count)
            .bind(agent.allow_chat_channel_mentions)
            .bind(agent.allow_chat_direct_messages)
            .bind(agent.allow_topic_mentions)
            .bind(agent.allow_personal_messages)
            .bind(agent.force_default_llm)
            .bind(agent.rag_llm_model_id)
            .bind(agent.default_llm_id)
            .bind(&agent.response_format)
            .bind(&agent.examples)
            .bind(agent.show_thinking)
            .bind(agent.max_turn_tokens)
            .bind(agent.compression_threshold)
            .bind(agent.require_approval)
            .bind(&agent.thinking_effort)
            .bind(&agent.subagent_ids)
            .bind(now)
            .bind(agent.title_llm_model_id)
            .execute(&mut *conn)
            .await?;
            if agent.rag_chunk_tokens != before.rag_chunk_tokens
                || agent.rag_chunk_overlap_tokens != before.rag_chunk_overlap_tokens
            {
                regenerate_rag_fragments(conn, settings, agent.id).await?;
            }
            if agent.default_llm_id != before.default_llm_id
                && let Some(llm) = agent.default_llm_id
            {
                sqlx::query(
                    "UPDATE ai_moderation_settings SET llm_model_id = $1, updated_at = $3 \
                     WHERE id = (SELECT id FROM ai_moderation_settings WHERE setting_type = 'spam' \
                     ORDER BY id LIMIT 1) AND ai_agent_id = $2 AND llm_model_id IS DISTINCT FROM $1",
                )
                .bind(llm)
                .bind(agent.id)
                .bind(now)
                .execute(&mut *conn)
                .await?;
            }
            if agent.enabled != before.enabled || agent.user_id != before.user_id {
                sync_bot_user_activation(conn, agent, Some(before.user_id), false).await?;
            }
        }
    }
    Ok(())
}

/// `regenerate_rag_fragments`: the agent's fragments dropped; uploads a
/// pending source waits on are indexed again with embeddings on (202e).
async fn regenerate_rag_fragments(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    id: i64,
) -> Result<(), AppError> {
    let pending: Vec<i64> = sqlx::query_scalar(
        "WITH removed AS (DELETE FROM rag_document_fragments \
           WHERE target_type = 'AiAgent' AND target_id = $1 RETURNING upload_id) \
         SELECT DISTINCT pending_upload_id::bigint FROM rag_document_sources \
         WHERE target_type = 'AiAgent' AND target_id = $1 \
           AND pending_upload_id IN (SELECT upload_id FROM removed)",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    if !pending.is_empty() && super::rag::embeddings_enabled(conn, settings).await? {
        return Err(Unsupported("indexing RAG uploads for embeddings (ROADMAP 202e)").into());
    }
    Ok(())
}

/// `sync_bot_user_activation`: each bot user involved (not the system
/// user, not staff) active exactly while an enabled agent speaks as it.
async fn sync_bot_user_activation(
    conn: &mut PgConnection,
    agent: &AiAgent,
    previous_user: Option<Option<i32>>,
    destroyed: bool,
) -> Result<(), AppError> {
    if agent.external_bot {
        return Ok(());
    }
    let mut ids: Vec<i32> = agent.user_id.into_iter().collect();
    if !destroyed
        && let Some(prev) = previous_user
        && prev != agent.user_id
    {
        ids.extend(prev);
        ids.extend(agent.user_id);
    }
    ids.sort();
    ids.dedup();
    if ids.is_empty() {
        return Ok(());
    }
    let users: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT id, active FROM users WHERE id = ANY($1) AND id <= 0 AND id <> -1 \
         AND NOT admin AND NOT moderator ORDER BY id FOR UPDATE",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    for (id, active) in users {
        let want: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_agents WHERE user_id = $1 AND enabled)",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        if want != active {
            sqlx::query("UPDATE users SET active = $2, updated_at = $3 WHERE id = $1")
                .bind(id)
                .bind(want)
                .bind(crate::clock::now_naive())
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(())
}

/// What saving a bot user needs beside the connection.
pub struct BotUserContext<'a> {
    pub settings: &'a SiteSettings,
    pub defs: &'a Definitions,
    pub i18n: &'a I18n,
    pub config: &'a crate::config::Config,
}

/// `ensure_user!`: the agent's bot user, created unless it has one. The
/// caller's transaction holds the agent's lock.
pub async fn ensure_user(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    agent: &mut AiAgent,
) -> Result<(), AppError> {
    lock_and_reload(conn, agent).await?;
    if !has_user(conn, agent).await? {
        create_user(conn, cx, agent).await?;
    }
    Ok(())
}

/// `create_user!`: the same for an agent that must not have one.
pub async fn create_user_once(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    agent: &mut AiAgent,
) -> Result<(), AppError> {
    lock_and_reload(conn, agent).await?;
    if has_user(conn, agent).await? {
        return Err(Unsupported("creating a bot user an agent already has (Rails raises)").into());
    }
    create_user(conn, cx, agent).await
}

/// `with_lock { reload }`
pub async fn lock_and_reload(conn: &mut PgConnection, agent: &mut AiAgent) -> Result<(), AppError> {
    *agent = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM ai_agents WHERE id = $1 FOR UPDATE"
    ))
    .bind(agent.id)
    .fetch_one(conn)
    .await?;
    Ok(())
}

async fn has_user(conn: &mut PgConnection, agent: &AiAgent) -> Result<bool, AppError> {
    Ok(match agent.user_id {
        Some(id) => {
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                .bind(id)
                .fetch_one(conn)
                .await?
        }
        None => false,
    })
}

/// `create_user_without_lock!`: an account at trust level 4 named after
/// the agent, with a bot's id, then the agent saved as speaking as it.
async fn create_user(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    agent: &mut AiAgent,
) -> Result<(), AppError> {
    if agent.external_bot || !agent.supports_bot_user() {
        return Err(Unsupported("a bot user for an agent without one (Rails raises)").into());
    }
    let username = crate::users::name_suggester::suggest(
        conn,
        cx.settings,
        cx.i18n,
        &[Some(&format!("{}_bot", agent.name))],
        None,
        true,
        false,
    )
    .await?
    .ok_or(Unsupported("an agent name no username can be made of"))?;
    let id = crate::bot_user::next_id(conn, crate::plugins::ai::PLUGIN_NAME).await?;
    let payloads = crate::web_hooks::Payloads {
        settings: cx.settings,
        i18n: cx.i18n,
        config: cx.config,
    };
    let user_id = crate::signup::insert_user(
        conn,
        cx.settings,
        &payloads,
        &crate::signup::NewUser {
            id: Some(id),
            username: &username,
            name: Some(&crate::users::name_suggester::titleize(&agent.name)),
            email: &format!("{}@does-not-exist.invalid", crate::accounts::random_hex()),
            password: None,
            trust_level: 4,
            active: agent.enabled,
            approved: true,
            approved_by_id: None,
            approval_recorded: false,
            admin: false,
            moderator: false,
            staged: false,
            interactive_bot: false,
            locale: None,
            ip: None,
            custom_fields: &[],
        },
    )
    .await?;
    // `update!(user_id:)`, its validations run.
    let before = agent.clone();
    agent.user_id = Some(user_id);
    let errors = validate(
        conn,
        &ValidationContext {
            i18n: cx.i18n,
            defs: cx.defs,
            settings: cx.settings,
            before: Some(&before),
            raw: &Raw::new(),
            nils: &Nils::default(),
        },
        agent,
    )
    .await?;
    if !errors.is_empty() {
        return Err(Unsupported("a bot user for an agent no longer valid (Rails raises)").into());
    }
    save(conn, cx.settings, agent, Some(&before)).await
}

/// `AiAgent.ensure_users!`: while the plugin and its bot are on, a bot
/// user for each enabled agent that speaks. The users made.
pub async fn ensure_users(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
) -> Result<Vec<i32>, AppError> {
    // find_each goes by id.
    let agents: Vec<AiAgent> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM ai_agents WHERE enabled ORDER BY id"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let mut made = Vec::new();
    for mut agent in agents {
        if agent.needs_user(cx.settings)? {
            let before = agent.user_id;
            ensure_user(conn, cx, &mut agent).await?;
            made.extend(agent.user_id.filter(|id| before != Some(*id)));
        }
    }
    Ok(made)
}

/// `destroy!`: refused for a system agent; the dependents, the row, the
/// agent taken out of other agents' subagents, its bot user's activation.
pub async fn destroy(
    conn: &mut PgConnection,
    i18n: &I18n,
    agent: &AiAgent,
) -> Result<Result<(), Vec<String>>, AppError> {
    if agent.system {
        return Ok(Err(vec![t(i18n, "cannot_delete_system_agent", &[])]));
    }
    sqlx::query("SELECT id FROM ai_agents WHERE id = $1 FOR UPDATE")
        .bind(agent.id)
        .execute(&mut *conn)
        .await?;
    let mcp: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_agent_mcp_servers WHERE ai_agent_id = $1)",
    )
    .bind(agent.id)
    .fetch_one(&mut *conn)
    .await?;
    if mcp {
        return Err(Unsupported("an agent with MCP servers (the MCP admin, ROADMAP 202f)").into());
    }
    for sql in [
        "DELETE FROM rag_document_fragments WHERE target_type = 'AiAgent' AND target_id = $1",
        "DELETE FROM rag_document_sources WHERE target_type = 'AiAgent' AND target_id = $1",
        "DELETE FROM upload_references WHERE target_type = 'AiAgent' AND target_id = $1",
        "DELETE FROM ai_agents WHERE id = $1",
        "UPDATE ai_agents SET subagent_ids = array_remove(subagent_ids, $1) WHERE $1 = ANY(subagent_ids)",
    ] {
        sqlx::query(sql).bind(agent.id).execute(&mut *conn).await?;
    }
    sync_bot_user_activation(conn, agent, None, true).await?;
    Ok(Ok(()))
}

/// `AiAgent.subagent_tool_token_count`: SpawnAgent's signature over the
/// twenty agents with the longest catalog entries.
pub async fn subagent_tool_token_count(
    conn: &mut PgConnection,
    i18n: &I18n,
) -> Result<usize, AppError> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, name, description FROM ai_agents WHERE external_bot = FALSE \
         ORDER BY priority DESC, lower(name) ASC, id LIMIT $1",
    )
    .bind(MAX_AGENTS_PER_SITE)
    .fetch_all(&mut *conn)
    .await?;
    let mut scored: Vec<(usize, usize, (i64, String, String))> = rows
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let entry = format!("{}: {} {}", row.0, row.1, truncate(&row.2, 300));
            (crate::plugins::ai::tokenizer::cl100k_size(&entry), i, row)
        })
        .collect();
    // `sort_by { -size }`, ties as Ruby's sort leaves them (by position).
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let catalog: Vec<(i64, String, String)> = scored
        .into_iter()
        .take(MAX_SUBAGENTS)
        .map(|(_, _, row)| row)
        .collect();
    // Rails separates the name and description with U+2014.
    let descriptions: Vec<String> = catalog
        .iter()
        .map(|(id, name, description)| {
            format!("{id}: {name} \u{2014} {}", truncate(description, 300))
        })
        .collect();
    let mut description =
        crate::plugins::ai::t(i18n, "discourse_ai.ai_bot.spawn_agent.description", &[]);
    let joined = descriptions.join("\n");
    let parts: Vec<&str> = [description.as_str(), joined.as_str()]
        .into_iter()
        .filter(|s| !crate::ruby::is_blank(s))
        .collect();
    description = parts.join("\n\n");
    let ids: Vec<i64> = catalog.iter().map(|(id, _, _)| *id).collect();
    let signature = json!({
        "name": "spawn_agent",
        "description": description,
        "json_schema": {
            "type": "object",
            "properties": {
                "agent_id": { "type": "integer", "enum": ids },
                "prompt": {
                    "type": "string",
                    "maxLength": catalog::subagent_max_prompt_length(),
                    "description": crate::plugins::ai::t(i18n, "discourse_ai.ai_bot.spawn_agent.prompt_description", &[]),
                },
            },
            "required": ["agent_id", "prompt"],
            "additionalProperties": false,
        },
    });
    Ok(catalog::signature_tokens(&signature))
}

/// `String#truncate(n)`: n characters at most, "..." ending a cut one.
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    format!("{}...", s.chars().take(n - 3).collect::<String>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_subagent_ids() {
        assert_eq!(
            normalize_subagent_ids(&json!([1, "2", "-3", 1])).ok(),
            Some(vec![1, 2, -3])
        );
        assert!(normalize_subagent_ids(&json!(["x"])).is_err());
        assert!(normalize_subagent_ids(&json!(1.5)).is_err());
    }

    #[test]
    fn permits_tools_as_triples() {
        assert_eq!(
            permit_tools(&json!(["Search", ["Read", { "a": 1 }, "yes"]])).ok(),
            Some(json!([["Search", null, false], ["Read", { "a": 1 }, true]]))
        );
    }

    #[test]
    fn capitalizes_as_ruby_does() {
        assert_eq!(capitalize("my TOOL"), "My tool");
    }

    #[test]
    fn knows_the_system_agents() {
        assert!(system_agent(-1).unwrap().supports_bot_user);
        assert!(!system_agent(-11).unwrap().supports_bot_user);
    }
}
