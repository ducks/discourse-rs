//! The bot's conversations page and what leads to it, drawn as Ember draws
//! them: the page (AiBotConversations) and its anonymous preview
//! (AiBotConversationsPreview), the conversations panel in the sidebar's
//! place (ai-conversations-sidebar-manager.js), the header icon
//! (AiBotHeaderIcon) and the community section's link
//! (add-ai-bot-to-community-section.gjs). static/js/ai-conversations.js
//! lists the conversations and runs the page.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::keys::{anonymous_preview, current_user_keys, personal_message_bots};
use crate::AppError;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::plugin_api::Homepage;
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list_view::{escape, icon};

pub const PATH: &str = "/discourse-ai/ai-bot/conversations";
/// The page's Ember route.
pub const ROUTE: &str = "discourse-ai-bot-conversations";

/// `register_homepage("ai-conversations", ...)`
pub const HOMEPAGE: Homepage = Homepage {
    id: "ai-conversations",
    name: "discourse_ai.ai_bot.conversations.homepage_option",
    path: PATH,
    anonymous: true,
    server_side: false,
};

/// The homepage's `enabled`: while the bot is on.
pub fn homepage_offered(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(super::super::enabled(settings)? && settings.get("ai_bot_enabled")?.truthy())
}

/// The homepage's `available`: for members with a bot to talk to, and
/// visitors shown the preview; crawlers get the topics instead.
pub async fn homepage_available(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    crawler: bool,
) -> Result<bool, AppError> {
    if guardian.is_anonymous() {
        return Ok(!crawler && anonymous_preview(settings, guardian)?);
    }
    Ok(!personal_message_bots(conn, settings, guardian)
        .await?
        .is_empty())
}

fn t(i18n: &I18n, key: &str) -> String {
    i18n.t(&format!("js.{key}")).unwrap_or(key).to_string()
}

fn te(i18n: &I18n, key: &str) -> String {
    escape(&t(i18n, key))
}

/// JSON for a script block.
fn script_json(value: &Value) -> String {
    value.to_string().replace('<', "\\u003c")
}

/// Where the site leads the viewer to the page.
#[derive(Debug, Clone, Copy, Default)]
pub struct Entry {
    pub header: bool,
    pub community: bool,
}

/// The header icon and community link settings, for a viewer
/// `hasAvailableConversationAgent` holds for.
pub async fn entry(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
) -> Result<Entry, AppError> {
    if guardian.is_anonymous() || !homepage_offered(settings)? {
        return Ok(Entry::default());
    }
    let header = settings.get("ai_bot_add_to_header")?.truthy();
    let community = settings.get("ai_bot_add_to_community_section")?.truthy();
    if !header && !community {
        return Ok(Entry::default());
    }
    let mut keys = Map::new();
    current_user_keys(conn, settings, i18n, guardian, &mut keys).await?;
    let available = has_available_agent(&keys);
    Ok(Entry {
        header: header && available,
        community: community && available,
    })
}

/// `hasAvailableConversationAgent`, over the current user's keys.
fn has_available_agent(keys: &Map<String, Value>) -> bool {
    let models = keys.get("ai_available_llm_models");
    if models.is_none() && !keys.contains_key("ai_enabled_chat_bots") {
        return false;
    }
    let models = models
        .and_then(Value::as_array)
        .is_some_and(|m| !m.is_empty());
    keys.get("ai_enabled_agents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|agent| {
            agent["allow_personal_messages"] == true
                && (agent["external_bot"] == true || agent["has_default_llm"] == true || models)
        })
}

/// AiBotHeaderIcon: to the page or, with the panel shown, out of it to
/// `exit`.
pub fn header_icon(i18n: &I18n, base_path: &str, exit: Option<&str>) -> String {
    let (href, icon_name, title) = match exit {
        Some(path) => (path, "shuffle", "discourse_ai.ai_bot.exit"),
        None => (PATH, "far-discobot", "discourse_ai.ai_bot.shortcut_title"),
    };
    format!(
        "<li><a class=\"btn no-text btn-icon ai-bot-button icon btn-flat\" title=\"{}\" href=\"{base_path}{}\">{}<span aria-hidden=\"true\"> &#8203; </span></a></li>",
        te(i18n, title),
        escape(href),
        icon(icon_name, None)
    )
}

/// The community section's link (`addCommunitySectionLink`, primary).
pub(crate) fn community_link(cx: &crate::sidebar::Context) -> Option<crate::sidebar::Link> {
    use crate::sidebar::{Active, Link, Prefix};
    cx.ai_bot_link.then(|| Link {
        link_name: Some("ai-bot".into()),
        href: format!("{}{PATH}", cx.base_path),
        title: Some(t(cx.i18n, "discourse_ai.ai_bot.shortcut_title")),
        content: te(cx.i18n, "discourse_ai.ai_bot.shortcut_link"),
        prefix: Prefix::Icon {
            name: "discobot".into(),
            color: None,
        },
        active: *cx.active == Active::Route(ROUTE.into()),
        ..Default::default()
    })
}

/// `isAiConversationFor`: the topic is one of the member's conversations
/// with the bot, over the topic view's JSON.
pub fn is_conversation_of(topic: &Value, user_id: Option<i32>) -> bool {
    let Some(me) = user_id.map(i64::from) else {
        return false;
    };
    if topic["archetype"] != "private_message" || topic["is_bot_pm"] != true {
        return false;
    }
    match topic["user_id"].as_i64() {
        Some(id) if id == me => true,
        Some(id) if id <= 0 => topic["details"]["allowed_users"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|user| user["id"].as_i64() == Some(me)),
        _ => false,
    }
}

/// What the panel is drawn from (Chrome::use_ai_conversations_panel).
pub struct Panel {
    member: bool,
    back_to_forum: bool,
    /// Where leaving the conversations leads when no page of the forum
    /// came before (`lastKnownAppURL`), without the subfolder.
    pub exit: String,
    /// ai-conversations.js's `#ai-conversations-data`.
    pub data: String,
    /// ai-share.js's, for the menu's Share.
    pub share: String,
}

impl Panel {
    /// `topic_id` is the conversation the page shows.
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        i18n: &I18n,
        guardian: &Guardian,
        topic_id: Option<i64>,
    ) -> Result<Panel, AppError> {
        let homepage = crate::homepage::current(&mut *conn, settings, guardian).await?;
        let exit = crate::homepage::discovery_path(settings, guardian, &homepage)?;
        let may_share = super::sharing::may_share(settings, guardian)?;
        let strings: Map<String, Value> = [
            "sidebar.toggle_section",
            "discourse_ai.ai_bot.sidebar_empty",
            "discourse_ai.ai_bot.conversations.starred",
            "discourse_ai.ai_bot.conversations.star_conversation",
            "discourse_ai.ai_bot.conversations.unstar_conversation",
            "discourse_ai.ai_bot.conversations.open_conversation_menu",
            "discourse_ai.ai_bot.conversations.today",
            "discourse_ai.ai_bot.conversations.last_7_days",
            "discourse_ai.ai_bot.conversations.last_30_days",
            "discourse_ai.ai_bot.share_ai_conversation.name",
            "discourse_ai.ai_bot.share_ai_conversation.title",
        ]
        .into_iter()
        .map(|key| {
            let name = key.rsplit('.').next().unwrap_or(key);
            let name = match name {
                "name" | "title" => format!("share_{name}"),
                _ => name.to_string(),
            };
            (name, json!(t(i18n, key)))
        })
        .collect();
        Ok(Panel {
            member: guardian.is_authenticated(),
            share: if may_share {
                super::sharing::dialogs_config(i18n, true)
            } else {
                String::new()
            },
            back_to_forum: !settings.get("ai_bot_add_to_header")?.truthy(),
            data: script_json(&json!({
                "user_id": guardian.user_id(),
                "topic_id": topic_id,
                "homepage": homepage == HOMEPAGE.id,
                "strings": strings,
            })),
            exit,
        })
    }

    /// The `ai-conversations` panel: AiBotSidebarNewConversation (the
    /// before-sidebar-sections outlet), the sections, which
    /// ai-conversations.js draws, and the footer.
    pub fn html(&self, i18n: &I18n, base_path: &str, color_selector: &str) -> String {
        let mut out = String::new();
        if self.back_to_forum {
            out.push_str(&format!(
                "<a class=\"sidebar-sections__back-to-forum\" href=\"{base_path}{}\">{}<span>{}</span></a>",
                escape(&self.exit),
                icon("arrow-left", None),
                te(i18n, "sidebar.back_to_forum")
            ));
        }
        if self.member {
            out.push_str(&format!(
                "<div class=\"ai-new-question-button__wrapper\"><button class=\"btn btn-icon-text ai-new-question-button btn-default\" type=\"button\">{}<span class=\"d-button-label\">{}</span></button></div>",
                icon("plus", None),
                te(i18n, "discourse_ai.ai_bot.conversations.new")
            ));
        } else {
            out.push_str(&anonymous_card(i18n));
        }
        out.push_str("<div class=\"sidebar-sections ai-conversations-panel\"></div>");
        out.push_str(&crate::sidebar::footer(i18n, false, color_selector));
        out
    }
}

/// AiBotAnonymousCard
fn anonymous_card(i18n: &I18n) -> String {
    format!(
        "<button class=\"ai-bot-anonymous-card\" type=\"button\"><span class=\"ai-bot-anonymous-card__icon\">{}</span><span class=\"ai-bot-anonymous-card__title\">{}</span><span class=\"ai-bot-anonymous-card__body\">{}</span></button>",
        icon("lock", None),
        te(i18n, "discourse_ai.ai_bot.conversations.preview.title"),
        te(i18n, "discourse_ai.ai_bot.conversations.preview.body"),
    )
}

/// AiBotConversationsLayout around an input: `controls` beside the
/// disclaimer, which otherwise stands alone below.
fn layout(i18n: &I18n, class: &str, input: &str, controls: Option<&str>, footer: &str) -> String {
    let disclaimer = format!(
        "<p class=\"ai-disclaimer\">{}</p>",
        te(i18n, "discourse_ai.ai_bot.conversations.disclaimer")
    );
    let (inside, outside) = match controls {
        Some(controls) => (
            format!("<div class=\"ai-bot-conversations__controls\">{controls}{disclaimer}</div>"),
            String::new(),
        ),
        None => (String::new(), disclaimer),
    };
    format!(
        "<div class=\"ai-bot-conversations-index\"><div class=\"ai-bot-conversations{class}\"><div class=\"ai-bot-conversations__content-wrapper\"><div class=\"ai-bot-conversations__title\">{}{}</div><div class=\"ai-bot-conversations__input-container\">{input}{inside}</div>{outside}{footer}</div></div></div>",
        icon("far-discobot", None),
        te(i18n, "discourse_ai.ai_bot.conversations.header"),
    )
}

fn icon_button(i18n: &I18n, class: &str, icon_name: &str, title: &str, disabled: bool) -> String {
    let title = te(i18n, title);
    format!(
        "<button aria-label=\"{title}\" class=\"btn no-text btn-icon {class}\" title=\"{title}\" type=\"button\"{}>{}<span aria-hidden=\"true\"> &#8203; </span></button>",
        if disabled { " disabled" } else { "" },
        icon(icon_name, None)
    )
}

fn submit_button(i18n: &I18n, disabled: bool) -> String {
    icon_button(
        i18n,
        "ai-bot-button btn-transparent ai-conversation-submit",
        "paper-plane",
        "discourse_ai.ai_bot.conversations.header",
        disabled,
    )
}

/// AiBotConversationsPreview: what a visitor types waits for them to log in.
pub fn preview_html(i18n: &I18n) -> String {
    let input = format!(
        "<div class=\"ai-bot-conversations__input-wrapper\"><textarea id=\"ai-bot-conversations-input\" placeholder=\"{}\" rows=\"1\"></textarea>{}</div>",
        te(i18n, "discourse_ai.ai_bot.conversations.placeholder"),
        submit_button(i18n, false)
    );
    layout(i18n, " --preview", &input, None, &anonymous_card(i18n))
}

/// AiBotConversations. The agent and the model come from what the member
/// last chose, so ai-conversations.js draws their menus and enables the
/// input.
pub async fn page_html(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
) -> Result<String, AppError> {
    let mut keys = Map::new();
    current_user_keys(&mut *conn, settings, i18n, guardian, &mut keys).await?;
    let send_shortcut: Option<i32> =
        sqlx::query_scalar("SELECT send_shortcut FROM user_options WHERE user_id = $1")
            .bind(guardian.user_id())
            .fetch_optional(&mut *conn)
            .await?;
    let tagging = settings.get("tagging_enabled")?.truthy();
    let min_length = settings.get("min_personal_message_post_length")?.to_i();
    let count = min_length.to_string();
    let too_short = i18n
        .t_with(
            &format!(
                "js.discourse_ai.ai_bot.conversations.min_input_length_message.{}",
                if min_length == 1 { "one" } else { "other" }
            ),
            &[("count", &count)],
        )
        .unwrap_or_default();
    let data = json!({
        "agents": keys.get("ai_enabled_agents"),
        "models": keys.get("ai_available_llm_models"),
        "admin": guardian.is_admin(),
        "min_length": min_length,
        "send_on_meta_enter": send_shortcut == Some(1),
        "mentions": settings.get("enable_mentions")?.truthy(),
        "hashtag_order": crate::site::hashtag_configurations(settings, tagging)?["topic-composer"],
        "strings": {
            "too_short": too_short,
            "uploads_in_progress": t(i18n, "discourse_ai.ai_bot.conversations.uploads_in_progress"),
            "untitled": t(i18n, "discourse_ai.ai_bot.default_pm_prefix"),
            "agent_heading": t(i18n, "discourse_ai.ai_bot.agent_menu_heading"),
            "model_heading": t(i18n, "discourse_ai.ai_bot.model_menu_heading"),
            "manage_agents": t(i18n, "discourse_ai.ai_agent.manage_agents"),
            "manage_models": t(i18n, "discourse_ai.ai_bot.manage_language_models"),
            "filter": t(i18n, "select_kit.filter_placeholder"),
            "no_content": t(i18n, "select_kit.no_content"),
        },
    });
    let input = format!(
        "<div class=\"ai-bot-conversations__input-wrapper --disabled\">{}<textarea id=\"ai-bot-conversations-input\" minlength=\"10\" placeholder=\"{}\" rows=\"1\" disabled></textarea>{}<input class=\"hidden-upload-field\" id=\"ai-bot-file-uploader\" multiple=\"multiple\" type=\"file\"></div>",
        icon_button(
            i18n,
            "btn-transparent ai-bot-upload-btn",
            "upload",
            "discourse_ai.ai_bot.conversations.upload_files",
            true,
        ),
        te(i18n, "discourse_ai.ai_bot.conversations.placeholder"),
        submit_button(i18n, true)
    );
    let footer = format!(
        "<div class=\"ai-bot-conversations__uploads-container\" hidden></div><script type=\"application/json\" id=\"ai-bot-conversations-data\">{}</script>",
        script_json(&data)
    );
    Ok(layout(
        i18n,
        "",
        &input,
        Some("<div class=\"agent-llm-selector\"></div>"),
        &footer,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn an_agent_needs_a_model_and_messages() {
        let agent = |messages: bool, external: bool, default: bool| json!([{ "allow_personal_messages": messages, "external_bot": external, "has_default_llm": default }]);
        let with = |agents: Value, models: Value| {
            has_available_agent(&keys(
                json!({ "ai_enabled_agents": agents, "ai_available_llm_models": models }),
            ))
        };
        assert!(with(agent(true, false, true), json!([])));
        assert!(with(agent(true, true, false), json!([])));
        assert!(with(agent(true, false, false), json!([{ "id": 1 }])));
        assert!(!with(agent(true, false, false), json!([])));
        assert!(!with(agent(false, true, true), json!([{ "id": 1 }])));
        // Outside the bot's groups neither key is there.
        assert!(!has_available_agent(&keys(
            json!({ "ai_enabled_agents": agent(true, true, true) })
        )));
    }

    #[test]
    fn a_conversation_the_bot_started_is_its_invited_members() {
        let topic = |user_id: i64, bot: bool| {
            json!({
                "archetype": "private_message",
                "is_bot_pm": bot,
                "user_id": user_id,
                "details": { "allowed_users": [{ "id": 3 }] },
            })
        };
        assert!(is_conversation_of(&topic(5, true), Some(5)));
        assert!(is_conversation_of(&topic(-2, true), Some(3)));
        assert!(!is_conversation_of(&topic(-2, true), Some(5)));
        // Invited to another member's conversation.
        assert!(!is_conversation_of(&topic(5, true), Some(3)));
        assert!(!is_conversation_of(&topic(5, false), Some(5)));
        assert!(!is_conversation_of(&topic(5, true), None));
    }
}
