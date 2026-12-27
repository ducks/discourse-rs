//! An agent as it runs (`AiAgent#class_instance` and
//! `DiscourseAi::Agents::Agent`, lib/agents/agent.rb): its tools, and the
//! prompt it makes of a conversation. A system agent runs as its class
//! says, recorded from the reference in tools.json; any other as its row
//! does.
//!
//! Refused here, each with its ROADMAP item: the admin assistant and a tool
//! echoing its artifact (202b6), a custom tool whose script adds to the
//! prompt (202b8), MCP servers (202f), and the agents of other plugins.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;
use sqlx::PgConnection;

use super::ai_agent::{AiAgent, Runtime, system_agent};
use super::ai_tool::{self, AiTool};
use super::bot_context::BotContext;
use super::catalog::{self, NATIVE_PREFIX, ToolDef};
use super::tool_availability::Availability;
use super::tool_discovery::ToolDiscovery;
use super::{date_placeholders, rag};
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::completions::prompt::{Content, Message, MessageType, Part, Prompt};
use crate::plugins::ai::completions::tool_definition::ToolDefinition;
use crate::plugins::ai::completions::upload_encoder::supported_image;
use crate::plugins::ai::llm_model::LlmModel;
use crate::pretty_text::helpers::sha1_from_short_url;
use crate::site_settings::{Definitions, SiteSettings};
use crate::topics::guardian::PostCtx;
use crate::{AppError, Unsupported};

const ADMIN_ASSISTANT: i64 = -39;
/// The agents that draw, given their tools once the site has one that does.
const GENERAL: i64 = -1;
const ARTIST: i64 = -3;
const DESIGNER: i64 = -13;
const POST_ILLUSTRATOR: i64 = -21;
/// Its one tool is not for agents to choose, so the site does not list it.
pub(super) const SHORT_SUMMARIZER: i64 = -12;

/// A tool class: one of Discourse's, or a custom tool's.
#[derive(Debug, Clone)]
pub enum RuntimeTool {
    Recorded(&'static ToolDef),
    Custom(Box<AiTool>),
}

impl PartialEq for RuntimeTool {
    fn eq(&self, other: &RuntimeTool) -> bool {
        match (self, other) {
            (RuntimeTool::Recorded(a), RuntimeTool::Recorded(b)) => a.class == b.class,
            (RuntimeTool::Custom(a), RuntimeTool::Custom(b)) => a.id == b.id,
            _ => false,
        }
    }
}

impl RuntimeTool {
    pub fn signature(&self, settings: &SiteSettings) -> Result<Value, AppError> {
        match self {
            RuntimeTool::Recorded(t) => Ok(t.signature(settings)?.clone()),
            RuntimeTool::Custom(t) => Ok(t.signature()),
        }
    }

    /// `signature[:name]`
    pub fn function_name(&self, settings: &SiteSettings) -> Result<String, AppError> {
        match self {
            RuntimeTool::Recorded(t) => t.function_name(settings),
            RuntimeTool::Custom(t) => Ok(t.function_call_name().to_string()),
        }
    }

    /// The class's `name`
    pub fn name(&self) -> &str {
        match self {
            RuntimeTool::Recorded(t) => t.name.as_deref().unwrap_or_default(),
            RuntimeTool::Custom(t) => t.function_call_name(),
        }
    }

    pub fn upfront(&self) -> bool {
        matches!(self, RuntimeTool::Recorded(t) if !t.deferable)
    }

    /// `system_message_for(context)`
    pub fn system_message(&self) -> Option<&str> {
        match self {
            RuntimeTool::Recorded(t) => t.system_message.as_deref(),
            RuntimeTool::Custom(_) => None,
        }
    }
}

/// `AiAgent#class_instance.new`
#[derive(Debug, Clone)]
pub struct Agent {
    pub row: AiAgent,
    pub system_prompt: String,
    pub tools: Vec<RuntimeTool>,
    pub force_tool_use: Vec<RuntimeTool>,
    pub forced_tool_count: i32,
    pub native_tools: Vec<String>,
    /// The options the row gives a tool, by its class.
    pub options: Vec<(String, Value)>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub response_format: Option<Value>,
    /// Turns of the user's and the model's, one after the other.
    pub examples: Vec<String>,
}

fn builtin(id: &str) -> Result<RuntimeTool, AppError> {
    catalog::builtin(id)
        .map(RuntimeTool::Recorded)
        .ok_or_else(|| Unsupported("a built-in agent tool that is not recorded").into())
}

/// The enabled custom tools that draw (`available_custom_image_tools`).
async fn image_tools(conn: &mut PgConnection) -> Result<Vec<RuntimeTool>, AppError> {
    let tools: Vec<AiTool> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_tools WHERE enabled AND is_image_generation_tool",
        ai_tool::COLUMNS
    ))
    .fetch_all(conn)
    .await?;
    Ok(tools
        .into_iter()
        .map(|t| RuntimeTool::Custom(Box::new(t)))
        .collect())
}

fn flatten_examples(examples: &Value) -> Vec<String> {
    fn walk(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            Value::String(s) => out.push(s.clone()),
            Value::Null => {}
            other => out.push(other.to_string()),
        }
    }
    let mut out = Vec::new();
    walk(examples, &mut out);
    out
}

impl Agent {
    /// `class_instance`. The tools the row names that are gone, or turned
    /// off, are left out.
    pub async fn load(
        cx: &Cx<'_>,
        defs: &Definitions,
        conn: &mut PgConnection,
        row: AiAgent,
    ) -> Result<Agent, AppError> {
        if row.external_bot {
            return Err(
                crate::plugins::ai::completions::tool_definition::ArgumentError(
                    "External agents do not run language models".into(),
                )
                .into(),
            );
        }
        let servers: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_agent_mcp_servers a \
               JOIN ai_mcp_servers s ON s.id = a.ai_mcp_server_id \
             WHERE a.ai_agent_id = $1 AND s.enabled)",
        )
        .bind(row.id)
        .fetch_one(&mut *conn)
        .await?;
        if servers {
            return Err(Unsupported("an agent with MCP servers (ROADMAP 202f)").into());
        }
        let mut agent = Agent {
            system_prompt: row.system_prompt.clone(),
            tools: Vec::new(),
            force_tool_use: Vec::new(),
            forced_tool_count: row.forced_tool_count,
            native_tools: Vec::new(),
            options: Vec::new(),
            temperature: row.temperature,
            top_p: row.top_p,
            response_format: row.response_format.clone(),
            examples: row
                .examples
                .as_ref()
                .map(flatten_examples)
                .unwrap_or_default(),
            row,
        };
        agent.read_row_tools(cx, defs, conn).await?;
        if let Some(system) = system_agent(agent.row.id) {
            if system.id == ADMIN_ASSISTANT {
                return Err(Unsupported("the admin assistant (ROADMAP 202b6)").into());
            }
            let runtime = system.runtime.as_ref().ok_or(Unsupported(
                "an agent of another plugin, which builds its own prompt",
            ))?;
            agent.run_as(cx, conn, runtime).await?;
        }
        Ok(agent)
    }

    async fn read_row_tools(
        &mut self,
        cx: &Cx<'_>,
        defs: &Definitions,
        conn: &mut PgConnection,
    ) -> Result<(), AppError> {
        let elements = self.row.tools.as_array().cloned().unwrap_or_default();
        for element in elements {
            let (name, options, force) = match &element {
                Value::Array(parts) => (
                    parts.first().and_then(Value::as_str).unwrap_or_default(),
                    parts.get(1).filter(|o| !o.is_null()).cloned(),
                    parts
                        .get(2)
                        .is_some_and(|f| !matches!(f, Value::Null | Value::Bool(false))),
                ),
                other => (other.as_str().unwrap_or_default(), None, false),
            };
            if let Some(id) = name.strip_prefix(NATIVE_PREFIX) {
                if catalog::native_valid(id) {
                    self.native_tools.push(id.to_string());
                }
                continue;
            }
            let tool = if let Some(id) = name.strip_prefix("custom-") {
                AiTool::find(&mut *conn, crate::ruby::to_i(id))
                    .await?
                    .filter(|t| t.enabled)
                    .map(|t| RuntimeTool::Custom(Box::new(t)))
            } else {
                let found = catalog::builtin_tool_by_name(name)
                    .or_else(|| catalog::external_tool_by_name(defs, cx.settings, name));
                if let (Some(tool), Some(options)) = (found, options) {
                    self.options.push((tool.class.clone(), options));
                }
                found.map(RuntimeTool::Recorded)
            };
            let Some(tool) = tool else {
                continue;
            };
            if force {
                self.force_tool_use.push(tool.clone());
            }
            self.tools.push(tool);
        }
        Ok(())
    }

    /// A system agent's class in place of what its row says.
    async fn run_as(
        &mut self,
        cx: &Cx<'_>,
        conn: &mut PgConnection,
        runtime: &Runtime,
    ) -> Result<(), AppError> {
        let recorded = |classes: &[String]| -> Result<Vec<RuntimeTool>, AppError> {
            classes
                .iter()
                .map(|class| {
                    catalog::by_class(class)
                        .map(RuntimeTool::Recorded)
                        .ok_or_else(|| Unsupported("an agent tool that is not recorded").into())
                })
                .collect()
        };
        self.tools = recorded(&runtime.tools)?;
        self.force_tool_use = recorded(&runtime.force_tool_use)?;
        if [GENERAL, ARTIST, DESIGNER, POST_ILLUSTRATOR].contains(&self.row.id) {
            let drawing = image_tools(&mut *conn).await?;
            match self.row.id {
                POST_ILLUSTRATOR => {
                    self.tools.clone_from(&drawing);
                    self.force_tool_use = drawing;
                }
                _ if drawing.is_empty() => {}
                DESIGNER => self
                    .tools
                    .extend([builtin("CreateImage")?, builtin("EditImage")?]),
                _ => self.tools.push(builtin("Image")?),
            }
        }
        if self.row.id == SHORT_SUMMARIZER {
            self.tools.clone_from(&self.force_tool_use);
        }
        self.forced_tool_count = runtime.forced_tool_count;
        self.temperature = runtime.temperature;
        self.top_p = runtime.top_p;
        self.response_format = runtime.response_format.clone();
        self.examples = flatten_examples(&runtime.examples);
        self.system_prompt = site_prompt(cx, conn, &runtime.system_prompt).await?;
        Ok(())
    }

    /// The options the row gives one of Discourse's tools.
    fn option(&self, tool: &ToolDef, name: &str) -> Option<&Value> {
        let options = self.options.iter().rfind(|(class, _)| *class == tool.class);
        options.and_then(|(_, o)| o.get(name))
    }

    /// `available_tools`: the site's that are the agent's, in the site's
    /// order, then the custom ones, then the search of its documents.
    async fn available_tools(
        &self,
        cx: &Cx<'_>,
        defs: &Definitions,
        conn: &mut PgConnection,
    ) -> Result<Vec<RuntimeTool>, AppError> {
        if self.row.id == SHORT_SUMMARIZER {
            return Ok(self.tools.clone());
        }
        let images = catalog::custom_image_tools_exist(&mut *conn).await?;
        let site = catalog::all_available_tools(defs, cx.settings, images)?;
        let mut tools: Vec<RuntimeTool> = site
            .into_iter()
            .map(RuntimeTool::Recorded)
            .filter(|t| self.tools.contains(t))
            .collect();
        for tool in &self.tools {
            if matches!(tool, RuntimeTool::Custom(_)) && !tools.contains(tool) {
                tools.push(tool.clone());
            }
        }
        let search = builtin("SearchUploadedDocuments")?;
        if !tools.contains(&search) && self.has_documents(cx, conn).await? {
            tools.push(search);
        }
        Ok(tools)
    }

    /// `rag_tool_available?`
    async fn has_documents(&self, cx: &Cx<'_>, conn: &mut PgConnection) -> Result<bool, AppError> {
        if !rag::embeddings_enabled(&mut *conn, cx.settings).await? {
            return Ok(false);
        }
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM upload_references \
             WHERE target_id = $1 AND target_type = 'AiAgent')",
        )
        .bind(self.row.id)
        .fetch_one(conn)
        .await?)
    }

    /// `runtime_tools(llm:, context:)`: those the conversation may have, and
    /// the one that looks at images for a model that cannot. An agent's
    /// subagents are offered by the reply loop, whose budget they share.
    async fn runtime_tools(
        &self,
        cx: &Cx<'_>,
        defs: &Definitions,
        conn: &mut PgConnection,
        context: &BotContext,
        delegated_vision: bool,
    ) -> Result<Vec<RuntimeTool>, AppError> {
        let mut availability = Availability::new(&mut *conn, cx.settings, context).await?;
        let mut tools: Vec<RuntimeTool> = Vec::new();
        let mut names = HashSet::new();
        for tool in self.available_tools(cx, defs, &mut *conn).await? {
            if let RuntimeTool::Recorded(def) = &tool
                && !availability.check(&mut *conn, def).await?
            {
                continue;
            }
            let name = tool.function_name(cx.settings)?.to_lowercase();
            let reserved = name == "spawn_agent" && !self.row.subagent_ids.is_empty();
            if name != "view_image" && !reserved && names.insert(name) {
                tools.push(tool);
            }
        }
        if delegated_vision {
            tools.push(builtin("ViewImage")?);
        }
        Ok(tools)
    }

    /// `craft_prompt(context, llm:)`: the agent's instructions with what its
    /// tools say, its examples, and the conversation. The context keeps the
    /// tools given.
    pub async fn craft_prompt(
        &self,
        cx: &Cx<'_>,
        defs: &Definitions,
        conn: &mut PgConnection,
        context: &mut BotContext,
        model: Option<&LlmModel>,
    ) -> Result<Prompt, AppError> {
        // A model that cannot see has another look at the images it is told of.
        let delegated = context.server_owned_tools
            && self.row.vision_enabled
            && match model {
                Some(m) => delegated_vision(&mut *conn, m).await?,
                None => false,
            };
        let all = self
            .runtime_tools(cx, defs, &mut *conn, context, delegated)
            .await?;
        let hidden: Vec<String> = self
            .force_tool_use
            .iter()
            .filter(|t| !all.contains(t))
            .map(|t| {
                format!(
                    "The {} tool is not available in this conversation. Do not call it. If the \
                     user asks for something that needs it, tell them it is not available here.",
                    t.name()
                )
            })
            .collect();
        let selected = self.row.tools.as_array().map_or(0, Vec::len);
        context.tool_discovery = if context.allow_tool_discovery
            && context.server_owned_tools
            && system_agent(self.row.id).is_none()
            && i64::try_from(selected)? >= catalog::tool_discovery_minimum()
        {
            ToolDiscovery::new(&all, &self.force_tool_use, cx.settings)?
        } else {
            None
        };
        let given = match &context.tool_discovery {
            Some(discovery) => discovery.active_tools(),
            None => all.clone(),
        };
        context.runtime_tools.clone_from(&given);
        context.runtime_tools_llm_model_id = model.map(|m| m.id);

        let messages = if delegated {
            name_images(cx, &mut *conn, context).await?
        } else {
            context.messages.clone()
        };
        for tool in &all {
            self.refuse_unported_context(tool, context)?;
        }
        let instructions = self
            .replace_placeholders(cx, &mut *conn, &self.system_prompt, context)
            .await?;
        let told: Vec<&str> = given
            .iter()
            .filter_map(RuntimeTool::system_message)
            .filter(|m| !crate::ruby::is_blank(m))
            .collect();
        // The blank line is `unavailable_feature_messages`, which only the
        // admin assistant has.
        let text = format!(
            "{instructions}\n{}\n\n{}",
            told.join("\n"),
            hidden.join("\n")
        );
        let mut system = crate::ruby::strip(&text).to_string();
        let names = context
            .tool_discovery
            .as_ref()
            .map(ToolDiscovery::prompt_catalog)
            .unwrap_or_default();
        if !names.is_empty() {
            system.push_str("\nDeferred tool names (search discovery for others): ");
            system.push_str(&names);
        }
        if let Some(custom) = &context.custom_instructions
            && !crate::ruby::is_blank(custom)
        {
            system.push('\n');
            system.push_str(custom);
        }

        let mut turns = Vec::with_capacity(self.examples.len() + messages.len());
        for (i, example) in self.examples.iter().enumerate() {
            let kind = if i % 2 == 0 {
                MessageType::User
            } else {
                MessageType::Model
            };
            let example = self
                .replace_placeholders(cx, &mut *conn, example, context)
                .await?;
            turns.push(Message::new(kind, example));
        }
        turns.extend(messages);
        let mut prompt = Prompt::new(Some(&system), turns);
        prompt.topic_id = context.topic_id;
        prompt.post_id = context.post_id;
        if self.row.vision_enabled {
            prompt.max_pixels = self.row.vision_max_pixels.into();
        }
        prompt.tools = definitions(&given, cx.settings)?;
        prompt.native_tools.clone_from(&self.native_tools);
        Ok(prompt)
    }

    /// `system_message_for` and `inject_prompt` that run what is not ported.
    fn refuse_unported_context(
        &self,
        tool: &RuntimeTool,
        context: &BotContext,
    ) -> Result<(), AppError> {
        match tool {
            RuntimeTool::Custom(t)
                if t.script.contains("customContext")
                    || t.script.contains("customSystemMessage") =>
            {
                Err(Unsupported("a custom tool that adds to the prompt (ROADMAP 202b8)").into())
            }
            RuntimeTool::Recorded(t) if t.injects_prompt && t.id == "UpdateArtifact" => {
                // `tool_options[:do_not_echo_artifact].to_s == "false"`
                let echo = match self.option(t, "do_not_echo_artifact") {
                    Some(Value::Bool(b)) => !b,
                    Some(Value::String(s)) => s == "false",
                    _ => false,
                };
                if echo && context.topic_id.is_some() {
                    return Err(Unsupported("an artifact told to the model (ROADMAP 202b6)").into());
                }
                Ok(())
            }
            RuntimeTool::Recorded(t) if t.injects_prompt => {
                Err(Unsupported("an agent tool that adds to the prompt (ROADMAP 202b6)").into())
            }
            _ => Ok(()),
        }
    }

    /// `replace_placeholders(content, context)`
    async fn replace_placeholders(
        &self,
        cx: &Cx<'_>,
        conn: &mut PgConnection,
        content: &str,
        context: &BotContext,
    ) -> Result<String, AppError> {
        static PARAM: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\{([A-Za-z0-9_]+)\}").expect("a valid pattern"));
        let urls = crate::url::Urls {
            config: cx.config,
            settings: cx.settings,
        };
        let base_url = urls.base_url()?;
        let mut out = String::with_capacity(content.len());
        let mut at = 0;
        for found in PARAM.captures_iter(content) {
            let (Some(whole), Some(key)) = (found.get(0), found.get(1)) else {
                continue;
            };
            out.push_str(&content[at..whole.start()]);
            let value = context
                .template_param(&mut *conn, cx.settings, &base_url, key.as_str())
                .await?;
            out.push_str(value.as_deref().unwrap_or(whole.as_str()));
            at = whole.end();
        }
        out.push_str(&content[at..]);
        if !context.format_dates || !out.contains("{{") {
            return Ok(out);
        }
        let zone: Option<String> =
            sqlx::query_scalar("SELECT timezone FROM user_options WHERE user_id = $1")
                .bind(context.user.as_ref().map(|u| u.id))
                .fetch_optional(conn)
                .await?
                .flatten();
        let name = zone.as_deref().unwrap_or("UTC");
        let zone: chrono_tz::Tz = name.parse()?;
        let now = crate::clock::now().with_timezone(&zone);
        Ok(date_placeholders::process(&out, name, now)?)
    }
}

/// The tools as a prompt has them.
pub(super) fn definitions(
    tools: &[RuntimeTool],
    settings: &SiteSettings,
) -> Result<Vec<ToolDefinition>, AppError> {
    let definition = |tool: &RuntimeTool| -> Result<ToolDefinition, AppError> {
        let signature = tool.signature(settings)?;
        let signature = signature
            .as_object()
            .ok_or(Unsupported("an agent tool without a signature"))?;
        Ok(ToolDefinition::from_hash(signature)?)
    };
    tools.iter().map(definition).collect()
}

/// A recorded prompt with what it reads of the site.
async fn site_prompt(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    prompt: &str,
) -> Result<String, AppError> {
    let mut prompt = prompt.to_string();
    if prompt.contains("%{default_locale}") {
        let locale = cx.settings.get("default_locale")?.to_s();
        prompt = prompt.replace("%{default_locale}", &locale);
    }
    if prompt.contains("%{configured_locale_lines}") {
        let locales = cx
            .settings
            .get("content_localization_supported_locales")?
            .to_s();
        prompt = prompt.replace("%{configured_locale_lines}", &locale_lines(&locales));
    }
    if prompt.contains("%{other_tables}") {
        let (priority, other) = schema(conn).await?;
        prompt = prompt
            .replace("%{other_tables}", &other)
            .replace("%{priority_tables}", &priority);
    }
    Ok(prompt)
}

/// `LocaleDetector#configured_locale_lines`: the site's languages that the
/// prompt does not already name.
fn locale_lines(locales: &str) -> String {
    const NAMED: [&str; 10] = [
        "en", "es", "fr", "de", "it", "pt-BR", "ru", "zh-CN", "ja", "ko",
    ];
    let mut out = String::new();
    for locale in locales.split('|').filter(|l| !crate::ruby::is_blank(l)) {
        let language = locale.split('_').next().unwrap_or_default();
        let name = catalog::language_name(locale).or_else(|| catalog::language_name(language));
        let code = locale.replace('_', "-");
        if let Some(name) = name.filter(|n| !n.is_empty() && !NAMED.contains(&code.as_str())) {
            out.push_str(&format!("- {name}: {code}\n"));
        }
    }
    out
}

/// `SqlHelper.schema`: the tables most queries read with their columns, and
/// the names of the others.
async fn schema(conn: &mut PgConnection) -> Result<(String, String), AppError> {
    const PRIORITY: [&str; 8] = [
        "posts",
        "topics",
        "notifications",
        "users",
        "user_actions",
        "user_emails",
        "categories",
        "groups",
    ];
    let rows: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT table_name::text, array_agg(column_name::text ORDER BY ordinal_position) \
         FROM information_schema.columns WHERE table_schema = 'public' \
         GROUP BY table_name ORDER BY table_name",
    )
    .fetch_all(conn)
    .await?;
    let priority: Vec<String> = PRIORITY
        .iter()
        .map(|name| {
            let columns = rows.iter().find(|(t, _)| t == name);
            format!(
                "{name}({})",
                columns.map(|(_, c)| c.join(",")).unwrap_or_default()
            )
        })
        .collect();
    let other: String = rows
        .iter()
        .filter(|(t, _)| !PRIORITY.contains(&t.as_str()))
        .map(|(t, _)| format!("{t} "))
        .collect();
    Ok((priority.join("\n"), other))
}

/// `delegated_vision?`
async fn delegated_vision(conn: &mut PgConnection, model: &LlmModel) -> Result<bool, AppError> {
    let Some(id) = model
        .vision_llm_model_id
        .filter(|_| model.delegated_vision_configured())
    else {
        return Ok(false);
    };
    Ok(LlmModel::find(conn, id)
        .await?
        .is_some_and(|v| v.native_vision() && v.vision_llm_model_id.is_none()))
}

#[derive(sqlx::FromRow)]
struct NamedUpload {
    id: i32,
    sha1: Option<String>,
    extension: Option<String>,
    secure: bool,
    access_control_post_id: Option<i64>,
}

/// `DELEGATED_IMAGE_PATTERN`
static DELEGATED_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"!\[[^\]]*\]\((upload://[a-zA-Z0-9]+(?:\.[a-zA-Z0-9]{1,10})?)\)")
        .expect("a valid pattern")
});

/// `delegated_vision_messages(context, llm)`: the users' images by the id
/// the view_image tool takes, each named once in a message.
async fn name_images(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    context: &mut BotContext,
) -> Result<Vec<Message>, AppError> {
    let mut messages = context.messages.clone();
    let (mut ids, mut sha1s) = (Vec::new(), Vec::new());
    let mut scan = |text: &str| {
        sha1s.extend(
            DELEGATED_IMAGE
                .captures_iter(text)
                .filter_map(|c| sha1_from_short_url(&c[1])),
        );
    };
    for message in messages.iter().filter(|m| m.kind == MessageType::User) {
        match &message.content {
            Content::Text(text) => scan(text),
            Content::Parts(parts) => {
                for part in parts {
                    match part {
                        Part::Text(text) => scan(text),
                        Part::Upload(id) => ids.push(*id),
                        Part::Encoded(_) => {}
                    }
                }
            }
        }
    }
    if ids.is_empty() && sha1s.is_empty() {
        return Ok(messages);
    }
    let uploads: Vec<NamedUpload> = sqlx::query_as(
        "SELECT id, sha1, extension, secure, access_control_post_id FROM uploads \
         WHERE id = ANY($1) OR sha1 = ANY($2)",
    )
    .bind(&ids)
    .bind(&sha1s)
    .fetch_all(&mut *conn)
    .await?;
    let guardian = context.image_guardian(&mut *conn).await?;
    // Whether each is an image the reader may see.
    let mut images: Vec<(NamedUpload, bool)> = Vec::new();
    for upload in uploads {
        if !supported_image(upload.extension.as_deref()) {
            continue;
        }
        let visible = match upload.access_control_post_id {
            None => !upload.secure,
            Some(post_id) => sees_post(cx, &mut *conn, &guardian, post_id).await?,
        };
        images.push((upload, visible));
    }
    let registered = &mut context.image_upload_ids;
    for message in messages.iter_mut().filter(|m| m.kind == MessageType::User) {
        // The images this message has named already.
        let mut named: HashSet<i32> = HashSet::new();
        match &mut message.content {
            Content::Text(text) => *text = name_in_text(text, &images, &mut named),
            Content::Parts(parts) => {
                let mut out = Vec::with_capacity(parts.len());
                for part in parts.drain(..) {
                    match part {
                        Part::Text(text) => {
                            out.push(Part::Text(name_in_text(&text, &images, &mut named)));
                        }
                        Part::Encoded(_) => out.push(part),
                        Part::Upload(id) => {
                            match images.iter().find(|(u, _)| i64::from(u.id) == id) {
                                None => out.push(Part::Upload(id)),
                                Some((u, true)) if named.insert(u.id) => {
                                    out.push(Part::Text(image_handle(u.id)));
                                }
                                Some(_) => {}
                            }
                        }
                    }
                }
                *parts = out;
            }
        }
        registered.extend(named.into_iter().map(i64::from));
    }
    Ok(messages)
}

/// `delegated_image_handle`
fn image_handle(id: i32) -> String {
    format!("[Image available through view_image: upload_id {id}]")
}

/// `replace_delegated_image_references`: an image's markdown by its handle,
/// or by nothing once it was named.
fn name_in_text(text: &str, images: &[(NamedUpload, bool)], named: &mut HashSet<i32>) -> String {
    let replaced = DELEGATED_IMAGE.replace_all(text, |c: &regex::Captures<'_>| {
        let sha1 = sha1_from_short_url(&c[1]);
        match images
            .iter()
            .find(|(u, _)| sha1.is_some() && u.sha1 == sha1)
        {
            None => c[0].to_string(),
            Some((u, _)) if named.contains(&u.id) => String::new(),
            Some((_, false)) => "[Image unavailable]".to_string(),
            Some((u, true)) => {
                named.insert(u.id);
                image_handle(u.id)
            }
        }
    });
    replaced.into_owned()
}

/// `MAX_DISCOVERED_IMAGE_REFERENCES`
const MAX_TOOL_IMAGES: usize = 20;

/// `register_tool_image_references`: the images a tool's result names that
/// the reader may see, which a model that cannot see may now ask about.
pub(super) async fn name_tool_images(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    context: &mut BotContext,
    results: &[&Value],
) -> Result<Vec<String>, AppError> {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"upload://[a-zA-Z0-9]+(?:\.[a-zA-Z0-9]{1,10})?").expect("a valid pattern")
    });
    fn scan(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(fields) => fields.values().for_each(|v| scan(v, out)),
            Value::Array(items) => items.iter().for_each(|v| scan(v, out)),
            Value::String(text) => {
                for found in REFERENCE.find_iter(text) {
                    if !out.iter().any(|known| known == found.as_str()) {
                        out.push(found.as_str().to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let mut urls = Vec::new();
    results.iter().for_each(|value| scan(value, &mut urls));
    urls.truncate(MAX_TOOL_IMAGES);
    // `index_by`: the last URL of a file, where its first was.
    let mut named: Vec<(String, String)> = Vec::new();
    for url in urls {
        let Some(sha1) = sha1_from_short_url(&url) else {
            continue;
        };
        match named.iter_mut().find(|(known, _)| *known == sha1) {
            Some(known) => known.1 = url,
            None => named.push((sha1, url)),
        }
    }
    if named.is_empty() {
        return Ok(Vec::new());
    }
    let sha1s: Vec<&String> = named.iter().map(|(sha1, _)| sha1).collect();
    let uploads: Vec<NamedUpload> = sqlx::query_as(
        "SELECT id, sha1, extension, secure, access_control_post_id FROM uploads \
         WHERE sha1 = ANY($1)",
    )
    .bind(&sha1s)
    .fetch_all(&mut *conn)
    .await?;
    let guardian = context.image_guardian(&mut *conn).await?;
    // Read for nobody in particular: a secure file only where it belongs
    // to what the bot answers about.
    let for_system = guardian.user_id().is_none_or(|id| id == -1);
    let mut out = Vec::new();
    for (sha1, url) in named {
        let Some(upload) = uploads.iter().find(|u| u.sha1.as_ref() == Some(&sha1)) else {
            continue;
        };
        if !supported_image(upload.extension.as_deref()) {
            continue;
        }
        let seen = match upload.access_control_post_id {
            _ if for_system && !upload.secure => true,
            Some(post_id) if for_system => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM posts \
                 WHERE id = $1 AND deleted_at IS NULL AND (id = $2 OR topic_id = $3))",
                )
                .bind(post_id)
                .bind(context.post_id)
                .bind(context.topic_id)
                .fetch_one(&mut *conn)
                .await?
            }
            Some(post_id) => sees_post(cx, &mut *conn, &guardian, post_id).await?,
            None => !upload.secure,
        };
        if seen {
            context.image_upload_ids.insert(upload.id.into());
            out.push(url);
        }
    }
    Ok(out)
}

/// `can_see_post?` of the post an upload goes with.
pub async fn sees_post(
    cx: &Cx<'_>,
    conn: &mut PgConnection,
    guardian: &crate::guardian::Guardian,
    post_id: i64,
) -> Result<bool, AppError> {
    let post_id = i32::try_from(post_id)?;
    let Some(post) = PostCtx::load(&mut *conn, post_id).await? else {
        return Ok(false);
    };
    let topic_id: i32 = sqlx::query_scalar("SELECT topic_id FROM posts WHERE id = $1")
        .bind(post_id)
        .fetch_one(&mut *conn)
        .await?;
    let seen = crate::plugins::post_voting::votes::can_see_post(
        conn,
        cx.settings,
        guardian,
        &post,
        topic_id,
    )
    .await?;
    Ok(seen.is_some_and(|(_, visible)| visible))
}
