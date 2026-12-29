//! AiBotDockedComposer (components/ai-bot-docked-composer.gjs around
//! core's DockedComposer), the chat-style composer at the bottom of a
//! conversation with the bot, and the debug button's modal
//! (components/modal/debug-ai-modal.gjs). static/js/ai-docked-composer.js
//! and static/js/ai-debug-modal.js run them.

use serde_json::{Value, json};
use sqlx::PgConnection;

use crate::composer::view::{editor_toolbar, toggle_switch};
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::post_view::{PostContext, avatar_img};
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_list_view::{escape, icon, t};

/// `isBotPm`, for a member (the plugin's initializer stops without
/// `currentUser.ai_enabled_agents`).
pub fn shown(settings: &SiteSettings, view: &Value, member: bool) -> Result<bool, SettingError> {
    Ok(member
        && view["is_bot_pm"] == true
        && settings.get("ai_bot_enable_docked_composer")?.truthy())
}

/// What the component reads of the site and the member.
pub struct Options {
    min_length: i64,
    send_on_meta_enter: bool,
    emoji: bool,
}

impl Options {
    pub async fn load(
        conn: &mut PgConnection,
        settings: &SiteSettings,
        guardian: &Guardian,
    ) -> Result<Options, crate::AppError> {
        let send_shortcut: Option<i32> =
            sqlx::query_scalar("SELECT send_shortcut FROM user_options WHERE user_id = $1")
                .bind(guardian.user_id())
                .fetch_optional(conn)
                .await?;
        Ok(Options {
            min_length: settings.get("min_personal_message_post_length")?.to_i(),
            send_on_meta_enter: send_shortcut == Some(1),
            emoji: settings.get("enable_emoji")?.truthy(),
        })
    }
}

fn icon_button(cx: &PostContext, class: &str, icon_name: &str, title: &str) -> String {
    let title = escape(&t(cx.list, title));
    format!(
        "<button class=\"btn no-text btn-icon {class}\" title=\"{title}\" type=\"button\">{}<span aria-hidden=\"true\">&#8203;</span></button>",
        icon(icon_name, None)
    )
}

/// The `topic-area-bottom` outlet: the placeholder of a reply that is
/// about to come, in a template, and the composer.
pub fn html(cx: &PostContext, view: &Value, options: &Options) -> String {
    let l = cx.list;
    let conversations = |key: &str| t(l, &format!("discourse_ai.ai_bot.conversations.{key}"));
    let empty = Vec::new();
    // agentForUser
    let bot = view["details"]["allowed_users"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .find(|user| {
            user["id"]
                .as_i64()
                .is_some_and(|id| cx.topic.ai_agents.is_agent(id))
        });
    let placeholder = bot
        .map(|user| {
            let username = user["username"].as_str().unwrap_or_default();
            format!(
                "<template id=\"ai-bot-reply-placeholder-template\"><div class=\"ai-bot-reply-placeholder\"><div class=\"ai-bot-reply-placeholder__row\"><div class=\"ai-bot-reply-placeholder__avatar\">{}</div><div class=\"ai-bot-reply-placeholder__body\"><span class=\"ai-bot-reply-placeholder__username\">{}</span></div></div></div></template>",
                avatar_img(
                    user["avatar_template"].as_str().unwrap_or_default(),
                    cx.settings.avatar_size_48,
                    &format!(" title=\"{}\"", escape(username))
                ),
                escape(username)
            )
        })
        .unwrap_or_default();
    let data = json!({
        "topic_id": view["id"],
        "agent_id": view["ai_agent_id"],
        "llm_model_id": view["ai_llm_model_id"],
        "external": external(cx, view),
        "min_length": options.min_length,
        "send_on_meta_enter": options.send_on_meta_enter,
        "strings": {
            "show_toolbar": conversations("show_toolbar"),
            "hide_toolbar": conversations("hide_toolbar"),
            "send": conversations("header"),
            "stop": t(l, "discourse_ai.ai_bot.cancel_streaming"),
            "scroll_to_bottom": conversations("scroll_to_bottom"),
            "streaming_below": conversations("streaming_below"),
            "editing_post": conversations("editing_post"),
        },
    });
    format!(
        "{placeholder}<div class=\"docked-composer docked-composer--auto-resize ai-bot-docked-composer docked-composer--toolbar-hidden docked-composer--at-bottom\"><div class=\"docked-composer__header\"></div><div class=\"docked-composer__inner\"><div class=\"docked-composer__editor\"><div class=\"d-editor\"><div class=\"d-editor-container --markdown-editor-enabled\"><div class=\"d-editor-textarea-column\">{}{}<div class=\"d-editor-textarea-wrapper\"><div class=\"d-overflow-controls d-editor-button-bar__wrap\"><div class=\"d-overflow-controls__content d-editor-button-bar\" data-d-scroll-axis=\"horizontal\" role=\"toolbar\">{}{}</div></div><textarea autocomplete=\"off\" class=\"d-editor-input\" placeholder=\"{}\"></textarea></div></div><div class=\"d-editor-preview-wrapper\"><div class=\"d-editor-preview\"></div></div></div></div></div><input class=\"hidden-upload-field\" id=\"ai-bot-docked-file-uploader\" multiple=\"multiple\" type=\"file\"></div></div><script type=\"application/json\" id=\"ai-docked-composer-data\">{}</script>",
        icon_button(
            cx,
            "ai-bot-docked-composer__toolbar-toggle",
            "plus",
            "discourse_ai.ai_bot.conversations.show_toolbar"
        ),
        icon_button(
            cx,
            "docked-composer__submit-btn",
            "paper-plane",
            "discourse_ai.ai_bot.conversations.header"
        )
        .replacen("<button ", "<button disabled ", 1),
        toggle_switch(l, false),
        toolbar(cx, options),
        escape(&conversations("placeholder")),
        script_json(&data),
    )
}

/// DockedComposer's toolbar: d-editor's with the upload button, whose
/// picker and template are the page's composer's.
fn toolbar(cx: &PostContext, options: &Options) -> String {
    let upload = crate::composer::view::ToolbarUpload {
        class: "upload docked-composer-upload",
        icon: "upload",
        title: "discourse_ai.ai_bot.conversations.upload_files",
    };
    let emoji = options.emoji.then(|| crate::composer::view::EmojiPickerUi {
        src: String::new(),
        template: String::new(),
    });
    editor_toolbar(cx.list, Some(&upload), None, emoji.as_ref())
}

/// `isExternalBotPm`
pub fn external(cx: &PostContext, view: &Value) -> bool {
    view["ai_agent_id"]
        .as_i64()
        .is_some_and(|id| cx.topic.ai_agents.is_external_agent(id))
}

/// DebugAiModal's strings, for those with the debug button.
pub fn debug_strings(i18n: &I18n) -> String {
    let mut strings = serde_json::Map::new();
    for key in [
        "ai_bot.debug_ai_modal.title",
        "ai_bot.debug_ai_modal.copy_request",
        "ai_bot.debug_ai_modal.copy_response",
        "ai_bot.debug_ai_modal.payload_unavailable",
        "ai_bot.debug_ai_modal.this_turn",
        "ai_bot.debug_ai_modal.whole_conversation",
        "ai_bot.debug_ai_modal.tokens_summary",
        "ai_bot.debug_ai_modal.duration_label",
        "ai_bot.debug_ai_modal.duration",
        "ai_bot.debug_ai_modal.duration_without_first_token",
        "ai_bot.debug_ai_modal.duration_unavailable",
        "ai_bot.debug_ai_modal.cache_both",
        "ai_bot.debug_ai_modal.cache_read_only",
        "ai_bot.debug_ai_modal.cache_write_only",
        "ai_bot.debug_ai_modal.request",
        "ai_bot.debug_ai_modal.response",
        "ai_bot.debug_ai_modal.next_log",
        "ai_bot.debug_ai_modal.previous_log",
        "ai_decoded_transcript.thinking",
        "ai_decoded_transcript.tool_calls",
        "ai_decoded_transcript.tool_results",
        "ai_decoded_transcript.tool",
        "ai_decoded_transcript.arguments",
        "ai_decoded_transcript.tool_result",
        "ai_decoded_transcript.call_id",
        "ai_decoded_transcript.type",
        "ai_decoded_transcript.error",
        "ai_decoded_transcript.response",
        "copied",
        "view_raw",
        "view_decoded",
    ] {
        let full = format!("js.discourse_ai.{key}");
        let name = key.rsplit_once('.').map_or(key, |(scope, name)| {
            // Both have a "response".
            if scope == "ai_decoded_transcript" {
                key
            } else {
                name
            }
        });
        strings.insert(name.into(), json!(i18n.t(&full).unwrap_or(key)));
    }
    format!(
        "<script type=\"application/json\" id=\"ai-debug-modal-strings\">{}</script>",
        script_json(&Value::Object(strings))
    )
}

fn script_json(value: &Value) -> String {
    value.to_string().replace('<', "\\u003c")
}
