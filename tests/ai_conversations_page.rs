//! discourse-ai's conversations page and what leads to it, from the
//! plugin's specs (spec/system/ai_bot/homepage_spec.rb,
//! anonymous_preview_spec.rb and header_icon_spec.rb): the page, the
//! visitor's preview, the panel in the sidebar's place, the header icon,
//! the community link and the ai-conversations homepage. What the scripts
//! do on it is tests/browser/ai-bot.spec.js's.

use crate::common;

use common::chat_client::Client;
use common::{TestDb, config, set_setting, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use serde_json::json;

const PATH: &str = "/discourse-ai/ai-bot/conversations";
const PANEL: &str = "sidebar-sections ai-conversations-panel";

async fn exec(db: &TestDb, sql: &str) {
    sqlx::raw_sql(sql).execute(&db.pool).await.unwrap();
}

/// The bot on for members, with one agent and one model.
async fn site() -> (TestDb, AppState) {
    let db = TestDb::new().await;
    exec(
        &db,
        "INSERT INTO users (id, username, username_lower, trust_level, active, approved, interactive_bot, created_at, updated_at)
           VALUES (-9501, 'spec_bot', 'spec_bot', 4, true, true, true, now(), now());
         INSERT INTO user_options (user_id) VALUES (-9501);
         INSERT INTO user_profiles (user_id) VALUES (-9501);
         INSERT INTO user_stats (user_id, new_since) VALUES (-9501, now());
         INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, url, api_key, provider_params, created_at, updated_at)
           VALUES (9501, 'Fake', 'fake', 'fake', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 32000, 'fake', 'sk', '{}', now(), now());
         INSERT INTO ai_agents (id, name, description, system_prompt, allowed_group_ids, enabled, tools, allow_personal_messages, user_id, created_at, updated_at)
           VALUES (9501, 'Spec Helper', 'Helps', 'You help.', '{10}', true, '[]', true, -9501, now(), now());",
    )
    .await;
    set_setting(&db.pool, "discourse_ai_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_enabled", 5, "t").await;
    set_setting(&db.pool, "ai_bot_allowed_groups", 20, "10").await;
    set_setting(&db.pool, "ai_default_llm_model", 7, "9501").await;
    set_setting(&db.pool, "ai_bot_enabled_llms", 8, "9501").await;
    set_setting(&db.pool, "ai_bot_add_to_header", 5, "t").await;
    let state = state(db.pool.clone(), config(RailsEnv::Test, &[])).await;
    (db, state)
}

async fn visitor(state: &AppState) -> Client {
    Client::logged_in(state.clone(), "nobody_by_this_name").await
}

#[tokio::test]
async fn a_member_gets_the_page_with_the_conversations_panel() {
    let (_db, st) = site().await;
    let mut user = Client::logged_in(st, "user1").await;
    let (status, html) = user.page(PATH).await;
    assert_eq!(status, 200);
    for part in [
        "ai-bot-conversations-index",
        "What can I help with?",
        "id=\"ai-bot-conversations-input\"",
        "class=\"agent-llm-selector\"",
        "ai-new-question-button",
        PANEL,
        "has-ai-conversations-sidebar",
        "ai-bot-conversations-page",
        // Out of the conversations again.
        "d-icon-shuffle",
        "&#38;ai=1",
    ] {
        assert!(html.contains(part), "{part}");
    }
    assert!(!html.contains("data-section-name=\"categories\""));
    assert!(!html.contains("ai-bot-anonymous-card"));
    // The header has the way back.
    assert!(!html.contains("sidebar-sections__back-to-forum"));
    let data = html
        .split("id=\"ai-bot-conversations-data\">")
        .nth(1)
        .unwrap();
    let data: serde_json::Value =
        serde_json::from_str(data.split("</script>").next().unwrap()).unwrap();
    assert_eq!(data["agents"][0]["username"], "spec_bot");

    // The same path answers a request for JSON with the list.
    let (status, list) = user.get(&format!("{PATH}?format=json")).await;
    assert_eq!((status, &list["conversations"]), (200, &json!([])));
}

#[tokio::test]
async fn visitors_get_the_preview_or_the_login_page() {
    let (db, st) = site().await;
    let (_, html) = visitor(&st).await.page(PATH).await;
    assert!(!html.contains("ai-bot-conversations-index"));
    assert!(html.contains("login-page"));

    // anonymous_users
    set_setting(&db.pool, "ai_bot_allowed_groups", 20, "4").await;
    let (status, html) = visitor(&st).await.page(PATH).await;
    assert_eq!(status, 200);
    assert!(html.contains("ai-bot-conversations --preview"));
    assert!(html.contains("Log in to ask a question"));
    assert!(html.contains(PANEL));
    assert!(!html.contains("ai-new-question-button"));
    assert!(!html.contains("ai-bot-conversations-data"));
}

#[tokio::test]
async fn no_page_without_the_plugin() {
    let (db, st) = site().await;
    set_setting(&db.pool, "discourse_ai_enabled", 5, "f").await;
    let mut user = Client::logged_in(st, "user1").await;
    assert_eq!(user.page(PATH).await.0, 404);
    let (_, html) = user.page("/latest").await;
    assert!(!html.contains("ai-bot-button"));
}

#[tokio::test]
async fn the_header_icon_and_the_community_link_lead_to_the_page() {
    let (db, st) = site().await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let icon = format!("href=\"{PATH}\"><svg class=\"fa d-icon d-icon-far-discobot");
    let link = "data-link-name=\"ai-bot\"";
    set_setting(&db.pool, "ai_bot_add_to_community_section", 5, "t").await;
    let (_, html) = user.page("/latest").await;
    assert!(html.contains(&icon));
    assert!(html.contains(link));
    let (_, html) = visitor(&st).await.page("/latest").await;
    assert!(!html.contains(&icon) && !html.contains(link));

    set_setting(&db.pool, "ai_bot_add_to_header", 5, "f").await;
    set_setting(&db.pool, "ai_bot_add_to_community_section", 5, "f").await;
    let (_, html) = user.page("/latest").await;
    assert!(!html.contains(&icon) && !html.contains(link));
    // Without the icon, the panel has the way back.
    let (_, html) = user.page(PATH).await;
    assert!(html.contains("class=\"sidebar-sections__back-to-forum\" href=\"/\""));

    // No agent to talk to.
    set_setting(&db.pool, "ai_bot_add_to_header", 5, "t").await;
    exec(&db, "UPDATE ai_agents SET allow_personal_messages = false").await;
    let (_, html) = user.page("/latest").await;
    assert!(!html.contains(&icon));
}

#[tokio::test]
async fn my_messages_has_a_bot_chats_tab() {
    let (db, st) = site().await;
    let mut user = Client::logged_in(st, "user1").await;
    let tab = "user-nav__messages-ai-bot-chats";
    assert!(user.page("/u/user1/messages").await.1.contains(tab));
    set_setting(&db.pool, "ai_bot_enabled", 5, "f").await;
    assert!(!user.page("/u/user1/messages").await.1.contains(tab));
}

#[tokio::test]
async fn a_conversation_shows_the_panel_to_its_member_only() {
    let (db, st) = site().await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let (status, post) = user
        .request(
            "POST",
            &format!("{PATH}.json"),
            "raw=What+is+a+good+question+to+ask&target_username=spec_bot&ai_agent_id=9501&ai_llm_model_id=9501",
        )
        .await;
    assert_eq!(status, 200, "{post}");
    let path = format!(
        "/t/{}/{}",
        post["topic_slug"].as_str().unwrap(),
        post["topic_id"]
    );
    let (_, html) = user.page(&path).await;
    assert!(html.contains(PANEL));
    assert!(html.contains(&format!("\"topic_id\":{}", post["topic_id"])));

    // Its topic map has the Invite button and who is in it.
    let map = html.split("ai-conversation__participants").nth(1).unwrap();
    assert!(map.contains("ai-conversations__invite-button"));
    assert!(map.contains("title=\"user1\"") && map.contains("title=\"spec_bot\""));
    assert!(html.contains("Invite to AI conversation"));

    // Another member invited to it keeps their own sidebar.
    exec(
        &db,
        &format!(
            "INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at)
             SELECT {}, id, now(), now() FROM users WHERE username = 'user2'",
            post["topic_id"]
        ),
    )
    .await;
    let mut other = Client::logged_in(st, "user2").await;
    let (status, html) = other.page(&path).await;
    assert_eq!(status, 200);
    assert!(!html.contains(PANEL));
}

#[tokio::test]
async fn the_conversations_can_be_the_homepage() {
    let (db, st) = site().await;
    set_setting(&db.pool, "default_homepage", 7, "ai-conversations").await;
    let mut user = Client::logged_in(st.clone(), "user1").await;
    let index = "ai-bot-conversations-index";
    let (status, html) = user.page("/").await;
    assert_eq!(status, 200);
    assert!(html.contains(index));
    // Leaving leads to the topics, not back here.
    assert!(html.contains("title=\"exit AI bot\" href=\"/latest\""));
    let (_, site) = user.get("/site.json").await;
    assert!(
        site["homepage_options"]
            .as_array()
            .unwrap()
            .contains(&json!({ "id": "ai-conversations", "path": PATH, "server_side": false }))
    );

    // Visitors only with the preview.
    assert!(!visitor(&st).await.page("/").await.1.contains(index));
    set_setting(&db.pool, "ai_bot_allowed_groups", 20, "4|10").await;
    assert!(visitor(&st).await.page("/").await.1.contains("--preview"));

    // Nobody to talk to: the topics.
    exec(&db, "UPDATE ai_agents SET enabled = false").await;
    assert!(!user.page("/").await.1.contains(index));
}
