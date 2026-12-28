//! `DiscourseAi::AiBot::ConversationRoute` (lib/ai_bot/conversation_route.rb):
//! which agent answers a conversation, as which user and with which model.

use sqlx::PgConnection;

use super::{
    BOT_USER_PREF_ID_CUSTOM_FIELD, FIELD_ID_MAX_LENGTH, POST_AI_LLM_MODEL_ID_FIELD,
    TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD,
};
use crate::AppError;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::plugins::ai::agents::ai_agent::{self, AiAgent, MAX_AGENTS_PER_SITE};
use crate::plugins::ai::agents::{catalog, external_bot};
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::usage::enabled_chat_bot_ids;
use crate::site_settings::SiteSettings;

/// `Agent.system_agents[General]`
const GENERAL: i64 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Modality {
    PersonalMessage,
    TopicMention,
    ChatDirectMessage,
    ChatChannelMention,
    Automation,
    Streaming,
    Retry,
}

impl Modality {
    /// `DISCUSSION_MODALITIES`
    fn discussion(self) -> bool {
        !matches!(
            self,
            Modality::Automation | Modality::Streaming | Modality::Retry
        )
    }

    fn allowed(self, agent: &AiAgent) -> bool {
        match self {
            Modality::PersonalMessage => agent.allow_personal_messages,
            Modality::TopicMention => agent.allow_topic_mentions,
            Modality::ChatDirectMessage => agent.allow_chat_direct_messages,
            Modality::ChatChannelMention => agent.allow_chat_channel_mentions,
            Modality::Automation | Modality::Streaming | Modality::Retry => true,
        }
    }
}

/// Where a model came from (`model_source`, `selection_source:`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Request,
    Topic,
    Snapshot,
    Legacy,
    Forced,
    AgentDefault,
    SiteDefault,
}

impl Source {
    const ALL: [(Source, &'static str); 7] = [
        (Source::Request, "request"),
        (Source::Topic, "topic"),
        (Source::Snapshot, "snapshot"),
        (Source::Legacy, "legacy"),
        (Source::Forced, "forced"),
        (Source::AgentDefault, "agent_default"),
        (Source::SiteDefault, "site_default"),
    ];

    pub fn as_str(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(s, _)| *s == self)
            .map_or("", |(_, name)| name)
    }

    pub fn parse(name: &str) -> Option<Source> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(s, _)| *s)
    }
}

/// `ConversationRoute::Error`, or an error of the port's own.
#[derive(Debug)]
pub enum RouteError {
    Refused {
        message: String,
        param: &'static str,
    },
    App(AppError),
}

impl From<AppError> for RouteError {
    fn from(e: AppError) -> Self {
        RouteError::App(e)
    }
}

impl From<sqlx::Error> for RouteError {
    fn from(e: sqlx::Error) -> Self {
        RouteError::App(e.into())
    }
}

impl From<crate::site_settings::SettingError> for RouteError {
    fn from(e: crate::site_settings::SettingError) -> Self {
        RouteError::App(e.into())
    }
}

/// `I18n.t("discourse_ai.ai_bot.errors.<key>")` as the refusal of `param`.
pub fn refusal(i18n: &I18n, param: &'static str, key: &str) -> RouteError {
    RouteError::Refused {
        message: crate::plugins::ai::t(i18n, &format!("discourse_ai.ai_bot.errors.{key}"), &[]),
        param,
    }
}

const AGENT_PARAM: &str = "ai_agent_id";
const MODEL_PARAM: &str = "ai_llm_model_id";
const RECIPIENT_PARAM: &str = "target_username";

/// `Result`: the model is None for an external bot, which answers itself.
#[derive(Debug, Clone)]
pub struct Route {
    pub agent: AiAgent,
    pub speaker_id: i32,
    pub model: Option<(LlmModel, Source)>,
    pub replaced_topic_model: bool,
}

pub struct Request<'a> {
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
    /// `authorization_user:`
    pub user: &'a Guardian,
    pub modality: Modality,
    /// Ids as they were given, which may not be ids at all.
    pub agent_id: Option<String>,
    pub llm_model_id: Option<String>,
    pub topic_id: Option<i32>,
    pub recipient_user_id: Option<i32>,
    pub speaker_id: Option<i32>,
    pub selection_source: Source,
    pub allow_general_fallback: bool,
}

/// `user.in_any_groups?(agent.allowed_group_ids)`
pub fn may_use(
    user: &Guardian,
    settings: &SiteSettings,
    agent: &AiAgent,
) -> Result<bool, AppError> {
    let ids: Vec<i64> = agent
        .effective_allowed_group_ids(settings)?
        .into_iter()
        .map(i64::from)
        .collect();
    Ok(user.in_any_groups(settings, &ids)?)
}

/// `AiAgent.external_for_conversation(id, user:)`
pub async fn external_for_conversation(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user: &Guardian,
    id: i64,
) -> Result<Option<AiAgent>, AppError> {
    if user.is_anonymous() {
        return Ok(None);
    }
    let Some(agent) = AiAgent::find(conn, id).await? else {
        return Ok(None);
    };
    let found = agent.external_bot && agent.enabled && may_use(user, settings, &agent)?;
    Ok(found.then_some(agent))
}

/// `Agents::Agent.all(user:)`: the enabled agents that run a model and that
/// the user may use, a system one only with the tools it cannot do without.
pub async fn agents_for(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    user: &Guardian,
) -> Result<Vec<AiAgent>, AppError> {
    let images = catalog::custom_image_tools_exist(&mut *conn).await?;
    let tools = catalog::all_available_tools(settings, images)?;
    let mut out = Vec::new();
    for agent in AiAgent::ordered(conn)
        .await?
        .into_iter()
        .take(MAX_AGENTS_PER_SITE as usize)
    {
        if agent.enabled
            && !agent.external_bot
            && may_use(user, settings, &agent)?
            && external_bot::required_tools_available(&agent, &tools)
        {
            out.push(agent);
        }
    }
    Ok(out)
}

/// A topic's custom field, None when blank.
pub async fn topic_field(
    conn: &mut PgConnection,
    topic_id: i32,
    name: &str,
) -> Result<Option<String>, sqlx::Error> {
    let value: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM topic_custom_fields WHERE topic_id = $1 AND name = $2 \
         ORDER BY id LIMIT 1",
    )
    .bind(topic_id)
    .bind(name)
    .fetch_optional(conn)
    .await?;
    Ok(value.flatten().filter(|v| !crate::ruby::is_blank(v)))
}

/// An id as `normalized_id` reads one; None when it is not one.
pub fn parse_id(raw: &str) -> Option<i64> {
    let digits = raw.strip_prefix('-').unwrap_or(raw);
    if raw.len() > FIELD_ID_MAX_LENGTH
        || digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(crate::ruby::to_i(raw)).filter(|id| *id != 0)
}

impl Request<'_> {
    fn refuse(&self, param: &'static str, key: &str) -> RouteError {
        refusal(self.i18n, param, key)
    }

    fn agent_id_of(&self, raw: &str) -> Result<i64, RouteError> {
        parse_id(raw).ok_or_else(|| self.refuse(AGENT_PARAM, "invalid_agent_id"))
    }

    fn model_id_of(&self, raw: &str) -> Result<i64, RouteError> {
        parse_id(raw).ok_or_else(|| self.refuse(MODEL_PARAM, "invalid_model_id"))
    }

    /// `ConversationRoute.resolve`
    pub async fn resolve(&self, conn: &mut PgConnection) -> Result<Route, RouteError> {
        self.validate_global_access()?;
        let agent = self.resolve_agent(&mut *conn).await?;
        if !self.modality.allowed(&agent) {
            return Err(self.refuse(AGENT_PARAM, "invalid_agent_modality"));
        }
        let speaker_id = self.speaker(&mut *conn, &agent).await?;
        self.validate_recipient(&mut *conn, &agent).await?;
        if agent.external_bot {
            return Ok(Route {
                agent,
                speaker_id,
                model: None,
                replaced_topic_model: false,
            });
        }
        let (model, source, replaced_topic_model) = self.resolve_model(conn, &agent).await?;
        Ok(Route {
            agent,
            speaker_id,
            model: Some((model, source)),
            replaced_topic_model,
        })
    }

    fn validate_global_access(&self) -> Result<(), RouteError> {
        if self.modality.discussion() && !self.settings.get("ai_bot_enabled")?.truthy() {
            return Err(self.refuse(AGENT_PARAM, "bot_disabled"));
        }
        if self.modality != Modality::PersonalMessage
            || self
                .user
                .in_setting_groups(self.settings, "ai_bot_allowed_groups")?
        {
            return Ok(());
        }
        Err(self.refuse(AGENT_PARAM, "bot_not_allowed"))
    }

    async fn speaker(&self, conn: &mut PgConnection, agent: &AiAgent) -> Result<i32, RouteError> {
        let none = || self.refuse(AGENT_PARAM, "no_user_for_agent");
        let id = self.speaker_id.or(agent.user_id).ok_or_else(none)?;
        let active: Option<bool> = sqlx::query_scalar("SELECT active FROM users WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
        let speaks = match active {
            None => false,
            Some(active) => self.speaker_id.is_some() || active,
        };
        if !speaks
            || (agent.external_bot && !ai_agent::interactive_speaker(conn, agent, true).await?)
        {
            return Err(none());
        }
        Ok(id)
    }

    async fn resolve_agent(&self, conn: &mut PgConnection) -> Result<AiAgent, RouteError> {
        let given = self
            .agent_id
            .as_deref()
            .filter(|id| !crate::ruby::is_blank(id));
        let mut id = given.map(|raw| self.agent_id_of(raw)).transpose()?;
        if id.is_none()
            && let Some(topic_id) = self.topic_id
            && let Some(raw) = topic_field(&mut *conn, topic_id, TOPIC_AI_AGENT_ID_FIELD).await?
        {
            id = Some(self.agent_id_of(&raw)?);
        }
        if id.is_none() {
            id = self.recipient_agent_id(&mut *conn).await?;
        }
        let invalid = || self.refuse(AGENT_PARAM, "invalid_agent_id");
        if let Some(id) = id {
            if self.modality == Modality::Automation {
                let agent = AiAgent::find(conn, id).await?;
                return agent
                    .filter(|a| a.enabled && !a.external_bot)
                    .ok_or_else(invalid);
            }
            if self.modality.discussion()
                && let Some(agent) =
                    external_for_conversation(&mut *conn, self.settings, self.user, id).await?
            {
                return Ok(agent);
            }
            let agents = agents_for(conn, self.settings, self.user).await?;
            return agents.into_iter().find(|a| a.id == id).ok_or_else(invalid);
        }

        let mut agents = agents_for(&mut *conn, self.settings, self.user).await?;
        if let Some(topic_id) = self.topic_id
            && let Some(name) = topic_field(conn, topic_id, "ai_agent").await?
            && let Some(at) = agents
                .iter()
                .position(|a| a.localized_name(self.i18n) == name)
        {
            return Ok(agents.swap_remove(at));
        }
        if self.allow_general_fallback
            && let Some(at) = agents.iter().position(|a| a.id == GENERAL)
        {
            return Ok(agents.swap_remove(at));
        }
        Err(self.refuse(AGENT_PARAM, "agent_required"))
    }

    async fn recipient_agent_id(&self, conn: &mut PgConnection) -> Result<Option<i64>, RouteError> {
        let Some(recipient) = self.recipient_user_id else {
            return Ok(None);
        };
        let ids: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM ai_agents WHERE enabled AND user_id = $1")
                .bind(recipient)
                .fetch_all(conn)
                .await?;
        match ids[..] {
            [] => Ok(None),
            [id] => Ok(Some(id)),
            _ => Err(self.refuse(RECIPIENT_PARAM, "ambiguous_agent")),
        }
    }

    async fn validate_recipient(
        &self,
        conn: &mut PgConnection,
        agent: &AiAgent,
    ) -> Result<(), RouteError> {
        let Some(recipient) = self.recipient_user_id else {
            return Ok(());
        };
        if agent.user_id == Some(recipient) {
            return Ok(());
        }
        if !agent.external_bot && model_of_user(conn, recipient).await?.is_some() {
            return Ok(());
        }
        Err(self.refuse(RECIPIENT_PARAM, "agent_recipient_mismatch"))
    }

    async fn resolve_model(
        &self,
        conn: &mut PgConnection,
        agent: &AiAgent,
    ) -> Result<(LlmModel, Source, bool), RouteError> {
        let given = self
            .llm_model_id
            .as_deref()
            .filter(|id| !crate::ruby::is_blank(id));
        let requested = given.map(|raw| self.model_id_of(raw)).transpose()?;
        let persisted = match self.topic_id {
            Some(id) => topic_field(&mut *conn, id, TOPIC_AI_LLM_MODEL_ID_FIELD)
                .await?
                .map(|raw| self.model_id_of(&raw))
                .transpose()?,
            None => None,
        };
        let from_topic = persisted.filter(|_| requested.is_none());
        let legacy = if requested.is_none() && from_topic.is_none() {
            self.legacy_model_id(&mut *conn).await?
        } else {
            None
        };
        // The client sends back the conversation's model.
        let echoed = self.selection_source == Source::Request
            && requested.is_some()
            && requested == persisted;

        if agent.force_default_llm {
            let forced = agent
                .default_llm_id
                .ok_or_else(|| self.refuse(MODEL_PARAM, "no_model_available"))?;
            if requested.is_some_and(|id| id != forced) && !echoed {
                return Err(self.refuse(MODEL_PARAM, "model_conflicts_with_agent"));
            }
            return Ok((self.find_model(conn, forced).await?, Source::Forced, false));
        }

        let Some(selected) = requested.or(from_topic).or(legacy) else {
            let (model, source) = self.default_model(conn, agent).await?;
            return Ok((model, source, false));
        };
        let mut source = self.model_selection_source(requested, from_topic);
        let model = LlmModel::find(&mut *conn, selected).await?;
        if model.is_none() && (from_topic.is_some() || echoed) {
            let (model, source) = self.default_model(conn, agent).await?;
            return Ok((model, source, true));
        }
        if (source == Source::Topic || echoed)
            && let Some(configured) = self.configured_source(selected, agent)?
        {
            source = configured;
        }
        if matches!(source, Source::Request | Source::Topic)
            && !enabled_chat_bot_ids(self.settings)?.contains(&selected)
        {
            return Err(self.refuse(MODEL_PARAM, "model_not_selectable"));
        }
        let model = model.ok_or_else(|| self.refuse(MODEL_PARAM, "model_unavailable"))?;
        Ok((model, source, false))
    }

    /// `ai_default_llm_model`, None when blank.
    fn site_default(&self) -> Result<Option<i64>, RouteError> {
        let value = self.settings.get("ai_default_llm_model")?;
        let value = value.to_s();
        Ok((!crate::ruby::is_blank(&value)).then(|| crate::ruby::to_i(&value)))
    }

    async fn default_model(
        &self,
        conn: &mut PgConnection,
        agent: &AiAgent,
    ) -> Result<(LlmModel, Source), RouteError> {
        let (id, source) = match (agent.default_llm_id, self.site_default()?) {
            (Some(id), _) => (id, Source::AgentDefault),
            (None, Some(id)) => (id, Source::SiteDefault),
            (None, None) => return Err(self.refuse(MODEL_PARAM, "no_model_available")),
        };
        Ok((self.find_model(conn, id).await?, source))
    }

    /// `configured_model_source`
    fn configured_source(&self, id: i64, agent: &AiAgent) -> Result<Option<Source>, RouteError> {
        Ok(match agent.default_llm_id {
            Some(default) => (default == id).then_some(Source::AgentDefault),
            None => (self.site_default()? == Some(id)).then_some(Source::SiteDefault),
        })
    }

    fn model_selection_source(&self, requested: Option<i64>, topic: Option<i64>) -> Source {
        if requested.is_some() {
            self.selection_source
        } else if topic.is_some() {
            Source::Topic
        } else if self.recipient_user_id.is_some()
            && self.topic_id.is_none()
            && self.selection_source == Source::Request
        {
            Source::Request
        } else {
            Source::Legacy
        }
    }

    /// What conversations from before agents had their own users say of
    /// their model: the user written to, the topic's preference, the last
    /// answer's, then the one model taking part.
    async fn legacy_model_id(&self, conn: &mut PgConnection) -> Result<Option<i64>, RouteError> {
        if let Some(recipient) = self.recipient_user_id
            && let Some(id) = model_of_user(&mut *conn, recipient).await?
        {
            return Ok(Some(id));
        }
        let Some(topic_id) = self.topic_id else {
            return Ok(None);
        };
        let preferred = topic_field(&mut *conn, topic_id, BOT_USER_PREF_ID_CUSTOM_FIELD).await?;
        if let Some(user_id) = preferred
            .and_then(|v| i32::try_from(crate::ruby::to_i(&v)).ok())
            .filter(|id| *id != 0)
            && let Some(id) = model_of_user(&mut *conn, user_id).await?
        {
            return Ok(Some(id));
        }
        let answered: Option<Option<String>> = sqlx::query_scalar(
            "SELECT f.value FROM post_custom_fields f JOIN posts p ON p.id = f.post_id \
             WHERE p.deleted_at IS NULL AND p.topic_id = $1 AND f.name = $2 \
             ORDER BY p.post_number DESC LIMIT 1",
        )
        .bind(topic_id)
        .bind(POST_AI_LLM_MODEL_ID_FIELD)
        .fetch_optional(&mut *conn)
        .await?;
        let answered = answered.flatten().map_or(0, |v| crate::ruby::to_i(&v));
        if answered != 0 {
            return Ok(Some(answered));
        }
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT id FROM llm_models WHERE user_id IN \
               (SELECT user_id FROM topic_allowed_users WHERE topic_id = $1)",
        )
        .bind(topic_id)
        .fetch_all(conn)
        .await?;
        match ids[..] {
            [] => Ok(None),
            [id] => Ok(Some(id)),
            _ => Err(self.refuse(MODEL_PARAM, "ambiguous_model")),
        }
    }

    async fn find_model(&self, conn: &mut PgConnection, id: i64) -> Result<LlmModel, RouteError> {
        LlmModel::find(conn, id)
            .await?
            .ok_or_else(|| self.refuse(MODEL_PARAM, "model_unavailable"))
    }
}

/// `LlmModel.where(user_id:).pick(:id)`
pub async fn model_of_user(
    conn: &mut PgConnection,
    user_id: i32,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM llm_models WHERE user_id = $1 LIMIT 1")
        .bind(user_id)
        .fetch_optional(conn)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_whole_numbers_of_twenty_bytes_at_most() {
        assert_eq!(parse_id("12"), Some(12));
        assert_eq!(parse_id("-7"), Some(-7));
        for raw in [
            "",
            "-",
            "0",
            "1a",
            " 1",
            "+1",
            "1_0",
            "123456789012345678901",
        ] {
            assert_eq!(parse_id(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn sources_read_back() {
        for (source, name) in Source::ALL {
            assert_eq!(source.as_str(), name);
            assert_eq!(Source::parse(name), Some(source));
        }
    }
}
