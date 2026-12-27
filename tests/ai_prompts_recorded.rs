//! The prompts agents make of a conversation compared with Rails'
//! (tests/fixtures/ai_prompts.json, recorded by scripts/record-ai-prompts):
//! every system agent but the admin assistant, and custom agents with the
//! tools, examples and readers that change a prompt. Then what the
//! recording does not hold: images named to a model that cannot see them
//! (agent_spec.rb), and what is refused.

use crate::common;

use chrono::{TimeZone, Utc};
use common::{TestDb, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::agents::ai_agent::AiAgent;
use discourse_rs::plugins::ai::agents::bot_context::BotContext;
use discourse_rs::plugins::ai::agents::runtime::Agent;
use discourse_rs::plugins::ai::completions::Cx;
use discourse_rs::plugins::ai::completions::prompt::{Content, Message, MessageType, Part, Prompt};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::session::current::SessionUser;
use discourse_rs::site_settings::SiteSettings;
use serde_json::{Value, json};
use sqlx::PgPool;

const CUSTOM_ID: i64 = 900_001;
const IMAGE_TOOL_ID: i64 = 900_002;

async fn set(state: &AppState, name: &str, value: &str) {
    let data_type = state.site_setting_defs.get(name).unwrap().data_type as i32;
    common::set_setting(&state.pool, name, data_type, value).await;
}

async fn user(pool: &PgPool, name: &str) -> i32 {
    sqlx::query_scalar(
        "INSERT INTO users (username, username_lower, active, admin, moderator, trust_level, \
         created_at, updated_at) VALUES ($1, $1, TRUE, $2, $3, 1, now(), now()) RETURNING id",
    )
    .bind(format!("prompt_{name}"))
    .bind(name == "admin")
    .bind(name == "moderator")
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn tool(pool: &PgPool, id: i64, name: &str, parameter: &str, draws: bool) {
    sqlx::query(
        "INSERT INTO ai_tools (id, name, tool_name, description, summary, script, parameters, \
         created_by_id, is_image_generation_tool, created_at, updated_at) \
         VALUES ($1, $2, $2, 'd', 's', 'function invoke() {}', $3, -1, $4, now(), now())",
    )
    .bind(id)
    .bind(name)
    .bind(json!([{ "name": parameter, "type": "string", "description": "d", "required": true }]))
    .bind(draws)
    .execute(pool)
    .await
    .unwrap();
}

/// A private message between them.
async fn message_between(pool: &PgPool, users: [i32; 2]) -> i32 {
    let topic: i32 = sqlx::query_scalar(
        "INSERT INTO topics (title, archetype, user_id, last_post_user_id, bumped_at, created_at, \
         updated_at) VALUES ('A conversation with the bot', 'private_message', $1, $1, now(), \
         now(), now()) RETURNING id",
    )
    .bind(users[0])
    .fetch_one(pool)
    .await
    .unwrap();
    for id in users {
        sqlx::query(
            "INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at) \
             VALUES ($1, $2, now(), now())",
        )
        .bind(topic)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }
    topic
}

async fn site(db: &TestDb) -> AppState {
    let state = state(db.pool.clone(), common::config(RailsEnv::Development, &[])).await;
    for (name, value) in [
        ("discourse_ai_enabled", "t"),
        ("title", "Prompt site"),
        ("site_description", "Where prompts are made"),
        ("tagging_enabled", "t"),
        ("content_localization_supported_locales", "en|he|pt_BR|nl"),
        ("ai_artifact_security", "strict"),
    ] {
        set(&state, name, value).await;
    }
    state
}

async fn craft(
    state: &AppState,
    row: AiAgent,
    context: &mut BotContext,
    model: Option<&LlmModel>,
) -> Result<Prompt, discourse_rs::AppError> {
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let defs = &state.site_setting_defs;
    let agent = Agent::load(&cx, defs, &mut conn, row).await?;
    agent
        .craft_prompt(&cx, defs, &mut conn, context, model)
        .await
}

fn shown(prompt: &Prompt) -> Value {
    let messages: Vec<Value> = prompt
        .messages
        .iter()
        .map(|m| json!({ "type": m.kind.as_str(), "content": m.content.text() }))
        .collect();
    let tools: Vec<&str> = prompt.tools.iter().map(|t| t.name.as_str()).collect();
    json!({
        "messages": messages,
        "tools": tools,
        "native_tools": prompt.native_tools,
        "max_pixels": prompt.max_pixels,
        "topic_id": prompt.topic_id,
        "post_id": prompt.post_id,
    })
}

/// A prompt with the columns of each table it lists in name order: Rails
/// lists them as the database happens to return them.
fn columns_sorted(prompt: &Value) -> Value {
    let mut prompt = prompt.clone();
    let content = &mut prompt["messages"][0]["content"];
    let Some(text) = content.as_str() else {
        return prompt;
    };
    let tables = regex::Regex::new(r"(?m)^([a-z_]+)\(([a-z0-9_,]+)\)$").unwrap();
    let sorted = tables.replace_all(text, |c: &regex::Captures<'_>| {
        let mut columns: Vec<&str> = c[2].split(',').collect();
        columns.sort_unstable();
        format!("{}({})", &c[1], columns.join(","))
    });
    *content = json!(sorted);
    prompt
}

/// Where two texts part ways.
fn difference(expected: &Value, got: &Value) -> String {
    let (e, g) = (expected.to_string(), got.to_string());
    let at = e
        .chars()
        .zip(g.chars())
        .take_while(|(a, b)| a == b)
        .count()
        .saturating_sub(60);
    let cut = |s: &str| s.chars().skip(at).take(400).collect::<String>();
    format!("  rails: {}\n  ours:  {}", cut(&e), cut(&g))
}

#[tokio::test]
async fn agents_make_the_prompts_rails_does() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/ai_prompts.json")).unwrap();
    let db = TestDb::new().await;
    let state = site(&db).await;
    let mut users = std::collections::HashMap::new();
    for name in ["admin", "moderator", "member", "bot"] {
        users.insert(name, user(&db.pool, name).await);
    }
    tool(&db.pool, CUSTOM_ID, "weather", "city", false).await;
    let mut failures = Vec::new();
    let mut draws = false;
    for case in &cases {
        if case["image_tool"] == json!(true) && !draws {
            tool(&db.pool, IMAGE_TOOL_ID, "draw", "prompt", true).await;
            draws = true;
        }
        let mut conn = db.pool.acquire().await.unwrap();
        let row = match case["system_agent"].as_i64() {
            Some(id) => AiAgent::find(&mut conn, id).await.unwrap().unwrap(),
            None => {
                let mut row = AiAgent::new();
                row.system_prompt = case["row"]["system_prompt"].as_str().unwrap().into();
                row.tools = case["row"]["tools"].clone();
                row.examples = case["row"].get("examples").cloned();
                row.vision_enabled = case["row"]["vision_enabled"] == json!(true);
                if let Some(pixels) = case["row"]["vision_max_pixels"].as_i64() {
                    row.vision_max_pixels = i32::try_from(pixels).unwrap();
                }
                row
            }
        };
        let asking = users.get(case["user"].as_str().unwrap()).copied();
        let mut context = BotContext {
            site_url: Some("https://prompts.example.com".into()),
            time: Utc.with_ymd_and_hms(2026, 3, 4, 15, 6, 7).unwrap(),
            participants: Some("prompt_member, ann".into()),
            messages: vec![Message::new(MessageType::User, "What is {date}?")],
            custom_instructions: case["context"]["custom_instructions"]
                .as_str()
                .map(String::from),
            allow_tool_discovery: case["context"]["allow_tool_discovery"] == json!(true),
            ..BotContext::default()
        };
        if let Some(id) = asking {
            context.user = SessionUser::load(&mut conn, id).await.unwrap();
        }
        // The other one in the message answers for an agent, or does not.
        let other = case["private_message"].as_str();
        if other.is_some() {
            let topic = message_between(&db.pool, [asking.unwrap(), users["bot"]]).await;
            context.topic_id = Some(topic.into());
            context.private_message = true;
            sqlx::query("UPDATE ai_agents SET user_id = $1 WHERE id = -1")
                .bind((other == Some("agent")).then_some(users["bot"]))
                .execute(&db.pool)
                .await
                .unwrap();
        }
        drop(conn);
        let made = craft(&state, row, &mut context, None).await;
        let mut got = match &made {
            Ok(prompt) => shown(prompt),
            Err(e) => json!(e.to_string()),
        };
        if other.is_some() && made.is_ok() {
            got["topic_id"] = Value::Null;
        }
        let (expected, got) = (columns_sorted(&case["prompt"]), columns_sorted(&got));
        if got != expected {
            let different = difference(&expected, &got);
            failures.push(format!("{}\n{different}", case["name"]));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

/// A model that sees through another is told the ids of the images its user
/// may see.
#[tokio::test]
async fn images_are_named_to_a_model_that_cannot_see_them() {
    let db = TestDb::new().await;
    let state = site(&db).await;
    let member = user(&db.pool, "member").await;
    sqlx::raw_sql(
        "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, \
           url, api_key, vision_enabled, vision_llm_model_id, created_at, updated_at) VALUES \
           (941, 'sees', 'sees', 'open_ai', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 9000, 'u', \
             'k', TRUE, NULL, now(), now()), \
           (942, 'asks', 'asks', 'open_ai', 'DiscourseAi::Tokenizer::OpenAiTokenizer', 9000, 'u', \
             'k', FALSE, 941, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let mut ids = Vec::new();
    // An image, a document, and an image kept to those who see its post.
    for (n, extension, secure) in [(1, "png", false), (2, "pdf", false), (3, "jpg", true)] {
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO uploads (user_id, original_filename, filesize, url, sha1, extension, \
             secure, created_at, updated_at) \
             VALUES (-1, 'f.' || $2, 1, '/u/' || $1, $1, $2, $3, now(), now()) RETURNING id",
        )
        .bind(format!("{n:040x}"))
        .bind(extension)
        .bind(secure)
        .fetch_one(&db.pool)
        .await
        .unwrap();
        ids.push(i64::from(id));
    }
    let mut conn = db.pool.acquire().await.unwrap();
    let model = LlmModel::find(&mut conn, 942).await.unwrap().unwrap();
    let asking = SessionUser::load(&mut conn, member).await.unwrap();
    drop(conn);
    let mut row = AiAgent::new();
    row.system_prompt = "Look".into();
    row.vision_enabled = true;
    // 1, 2 and 3 in base 62, as `Upload#short_url` writes them.
    let text =
        "![a](upload://1.png) ![again](upload://1) ![b](upload://2.pdf) ![c](upload://3.jpg)";
    let mut context = BotContext {
        user: asking,
        messages: vec![
            Message::new(MessageType::User, text),
            Message::new(MessageType::Model, "![a](upload://1.png)"),
            Message::new(
                MessageType::User,
                Content::Parts(vec![
                    Part::Upload(ids[0]),
                    Part::Upload(ids[0]),
                    Part::Upload(ids[1]),
                    Part::Upload(ids[2]),
                ]),
            ),
        ],
        ..BotContext::default()
    };
    let prompt = craft(&state, row.clone(), &mut context, Some(&model))
        .await
        .unwrap();
    let handle = format!("[Image available through view_image: upload_id {}]", ids[0]);
    assert_eq!(
        prompt.messages[1].content,
        Content::Text(format!(
            "{handle}  ![b](upload://2.pdf) [Image unavailable]"
        ))
    );
    assert_eq!(prompt.messages[2].content.text(), "![a](upload://1.png)");
    assert_eq!(
        prompt.messages[3].content,
        Content::Parts(vec![Part::Text(handle), Part::Upload(ids[1])])
    );
    assert_eq!(prompt.tools.len(), 1);
    assert_eq!(prompt.tools[0].name, "view_image");
    let named: Vec<i64> = context.image_upload_ids.iter().copied().collect();
    assert_eq!(named, [ids[0]]);
    assert_eq!(context.runtime_tools_llm_model_id, Some(942));

    // Without the site's tools the images stay as they are.
    context.server_owned_tools = false;
    let prompt = craft(&state, row, &mut context, Some(&model))
        .await
        .unwrap();
    assert_eq!(prompt.messages[1].content.text(), text);
    assert!(prompt.tools.is_empty());
}

#[tokio::test]
async fn an_agent_whose_prompt_is_not_ported_is_refused() {
    let db = TestDb::new().await;
    let state = site(&db).await;
    let mut conn = db.pool.acquire().await.unwrap();
    let assistant = AiAgent::find(&mut conn, -39).await.unwrap().unwrap();
    drop(conn);
    let refused = craft(&state, assistant, &mut BotContext::default(), None).await;
    assert!(refused.unwrap_err().is_unsupported());

    tool(&db.pool, CUSTOM_ID, "weather", "city", false).await;
    sqlx::query("UPDATE ai_tools SET script = 'function customContext() {}'")
        .execute(&db.pool)
        .await
        .unwrap();
    let mut row = AiAgent::new();
    row.tools = json!([[format!("custom-{CUSTOM_ID}"), null, false]]);
    let refused = craft(&state, row.clone(), &mut BotContext::default(), None).await;
    assert!(refused.unwrap_err().is_unsupported());

    row.external_bot = true;
    let raised = craft(&state, row, &mut BotContext::default(), None).await;
    let message = raised.unwrap_err().to_string();
    assert_eq!(message, "External agents do not run language models");
}

/// An agent with documents of its own may search them, once the site
/// embeds text.
#[tokio::test]
async fn an_agent_searches_the_documents_it_was_given() {
    let db = TestDb::new().await;
    let state = site(&db).await;
    sqlx::raw_sql(
        "INSERT INTO embedding_definitions (id, display_name, dimensions, max_sequence_length, \
           pg_function, provider, tokenizer_class, url, created_at, updated_at) \
           VALUES (77, 'e', 8, 8, '<#>', 'open_ai', 't', 'u', now(), now()); \
         INSERT INTO upload_references (upload_id, target_type, target_id, created_at, updated_at) \
           VALUES (1, 'AiAgent', -6, now(), now())",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    let names = async |id: i64| {
        let mut conn = db.pool.acquire().await.unwrap();
        let row = AiAgent::find(&mut conn, id).await.unwrap().unwrap();
        drop(conn);
        let mut context = BotContext::default();
        let prompt = craft(&state, row, &mut context, None).await.unwrap();
        let names: Vec<String> = prompt.tools.iter().map(|t| t.name.to_string()).collect();
        names
    };
    let search = "search_uploaded_documents".to_string();
    assert!(!names(-6).await.contains(&search));
    set(&state, "ai_embeddings_selected_model", "77").await;
    set(&state, "ai_embeddings_enabled", "t").await;
    assert_eq!(names(-6).await.last(), Some(&search));
    // Another agent's documents are not its own.
    assert!(!names(-5).await.contains(&search));
}
