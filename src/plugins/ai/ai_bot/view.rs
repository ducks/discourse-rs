//! What discourse-ai's bot draws on the topic page
//! (initializers/ai-bot-replies.js): the agent's name in the poster's
//! place (AiAgentFlair), a conversation's Invite button and participants in
//! the topic map, and a reply's Stop and Retry buttons, which
//! static/js/discourse-ai-bot.js runs. The rest of that initializer comes
//! with what it opens: the docked composer and the debug button with
//! ROADMAP 202b5c3, the share button with 202b5e. The header icon is
//! page.rs's.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::PgConnection;

use super::keys::enabled_agents;
use crate::AppError;
use crate::guardian::Guardian;
use crate::header_topic_view::participant_html;
use crate::plugins::ai::enabled;
use crate::post_view::{PostContext, button, d_icon, user_link_attrs};
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list_view::{escape, t};

/// `MAX_AGENT_USER_ID`
const MAX_AGENT_USER_ID: i64 = -1200;

/// discourse-ai's settings the posts read, when it is on.
#[derive(Debug, Clone)]
pub struct AiBotUi {
    pub show_model_name: bool,
}

impl AiBotUi {
    pub fn load(settings: &SiteSettings) -> Result<Option<AiBotUi>, SettingError> {
        if !enabled(settings)? {
            return Ok(None);
        }
        Ok(Some(AiBotUi {
            show_model_name: settings.get("ai_bot_show_model_name")?.truthy(),
        }))
    }
}

/// AiConversationInvite (connectors/topic-map-participants-after): a
/// conversation's Invite button, which opens AddPmParticipants
/// (static/js/add-pm-participants.js), and who is in it. The panel's
/// stylesheet hides the map's own participants for it.
pub fn conversation_invite(cx: &PostContext, view: &Value) -> String {
    let details = &view["details"];
    let participants: String = ["allowed_users", "allowed_groups"]
        .iter()
        .filter_map(|key| details[key].as_array())
        .flatten()
        .map(|p| participant_html(cx, p, cx.settings.avatar_size_48))
        .collect();
    format!(
        "<div class=\"ai-conversation__participants\"><button class=\"btn btn-icon-text btn-default ai-conversations__invite-button\" type=\"button\">{}<span class=\"d-button-label\">{}</span></button>{participants}</div>",
        d_icon("user-plus", None),
        escape(&t(
            cx.list,
            "discourse_ai.ai_bot.invite_ai_conversation.button"
        ))
    )
}

/// `currentUser.ai_enabled_agents`, by the user each speaks as
/// (`agentForUser`): whether it is an external bot.
#[derive(Debug, Default, Clone)]
pub struct ViewerAgents(HashMap<i64, bool>);

impl ViewerAgents {
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        guardian: &Guardian,
    ) -> Result<ViewerAgents, AppError> {
        if !enabled(settings)? || !guardian.is_authenticated() {
            return Ok(ViewerAgents::default());
        }
        Ok(ViewerAgents(
            enabled_agents(conn, settings, guardian)
                .await?
                .into_iter()
                .map(|(agent, user_id, _)| (user_id.into(), agent.external_bot))
                .collect(),
        ))
    }

    fn external(&self, p: &Value) -> Option<bool> {
        self.0.get(&p["user_id"].as_i64()?).copied()
    }
}

/// AiAgentFlair, which stands in the poster name's place: None when it
/// leaves it as it is. `default` is what it would replace.
pub fn flair(cx: &PostContext, p: &Value, default: &str) -> Option<String> {
    let ui = cx.settings.ai_bot.as_ref()?;
    let agent = p["ai_agent_name"].as_str().filter(|n| !n.is_empty());
    let model = p["llm_name"]
        .as_str()
        .filter(|n| ui.show_model_name && !n.is_empty());
    if agent.is_none() && model.is_none() {
        return None;
    }
    let mut out = match agent {
        Some(name) => format!(
            "<span class=\"agent-flair\"><a{}>{}</a></span>",
            user_link_attrs(cx, p["username"].as_str().unwrap_or(""), false),
            escape(name)
        ),
        None => default.to_string(),
    };
    if let Some(name) = model {
        out.push_str(&format!(
            "<span class=\"agent-flair__model\">{}</span>",
            escape(name)
        ));
    }
    Some(out)
}

/// AiCancelStreaming, before the date while a reply is written.
pub fn cancel_info(cx: &PostContext, p: &Value) -> String {
    if cx.topic.ai_agents.external(p).is_none() {
        return String::new();
    }
    let label = escape(&t(cx.list, "discourse_ai.ai_bot.cancel_streaming"));
    format!(
        "<div class=\"post-info ai-cancel-streaming-container\"><button class=\"btn btn-icon-text btn-transparent ai-cancel-streaming\" type=\"button\">{}<span class=\"d-button-label\">{label}</span></button></div>",
        d_icon("pause", None)
    )
}

/// The post menu's AiCancelStreamingButton and AiRetryStreamingButton.
pub fn menu_buttons(cx: &PostContext, p: &Value) -> String {
    if cx.settings.ai_bot.is_none() || cx.viewer.is_none() {
        return String::new();
    }
    let agent = cx.topic.ai_agents.external(p);
    let mut out = String::new();
    let from_bot = agent.is_some()
        || p["llm_name"].as_str().is_some_and(|n| !n.is_empty())
        || p["user_id"]
            .as_i64()
            .is_some_and(|id| id <= MAX_AGENT_USER_ID);
    if from_bot {
        let title = t(cx.list, "discourse_ai.ai_bot.cancel_streaming");
        out.push_str(&button(
            "btn no-text btn-icon post-action-menu__ai-cancel-streaming cancel-streaming btn-flat",
            &title,
            &title,
            "pause",
            "",
        ));
    }
    if agent == Some(false) {
        let title = t(cx.list, "discourse_ai.ai_bot.try_again");
        out.push_str(&button(
            "btn no-text btn-icon post-action-menu__ai-retry-streaming ai-retry-streaming btn-flat",
            &title,
            &title,
            "arrow-rotate-right",
            "",
        ));
    }
    out
}
