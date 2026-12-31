//! What agents reply to a conversation compared with Rails
//! (tests/fixtures/ai_replies.json, recorded by scripts/record-ai-replies):
//! what is sent to the model, what is shown as the reply comes, and what is
//! saved. The model and the tools are stand-ins that do what the case says.

use crate::common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{TimeZone, Utc};
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::guardian::Guardian;
use discourse_rs::plugins::ai::agents::ai_agent::AiAgent;
use discourse_rs::plugins::ai::agents::bot::{Bot, Found, Invocation, Progress, Tools, Update};
use discourse_rs::plugins::ai::agents::bot_context::BotContext;
use discourse_rs::plugins::ai::agents::builtin::Builtin;
use discourse_rs::plugins::ai::agents::runtime::Agent;
use discourse_rs::plugins::ai::completions::execution_context::ExecutionContext;
use discourse_rs::plugins::ai::completions::history_snapshot::{HistorySnapshot, Source};
use discourse_rs::plugins::ai::completions::prompt::{Message, MessageType};
use discourse_rs::plugins::ai::completions::{Cx, GenerateOptions};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::session::current::SessionUser;
use discourse_rs::site_settings::SiteSettings;
use discourse_rs::{AppError, AppState};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

fn expand(value: &Value) -> Value {
    match value {
        Value::Object(fields) => match fields.get("times") {
            Some(times) => {
                let n = times[1].as_u64().unwrap() as usize;
                json!(times[0].as_str().unwrap().repeat(n))
            }
            None => fields
                .iter()
                .map(|(k, v)| (k.clone(), expand(v)))
                .collect::<Map<_, _>>()
                .into(),
        },
        Value::Array(items) => items.iter().map(expand).collect(),
        other => other.clone(),
    }
}

fn digest(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let length = text.chars().count();
            if length <= 400 {
                return value.clone();
            }
            let hash: String = Sha256::digest(text.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let end: String = text.chars().skip(length - 80).collect();
            json!({ "sha256": hash, "length": length, "end": end })
        }
        Value::Object(fields) => fields
            .iter()
            .map(|(k, v)| (k.clone(), digest(v)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(digest).collect(),
        other => other.clone(),
    }
}

/// A request with its tools by name, as the recorder keeps it.
fn request_h(request: &Value) -> Value {
    let mut out = request.clone();
    let names = request["tools"].as_array().map(|tools| {
        let named = |t: &Value| match t["functionDeclarations"].as_array() {
            Some(list) => list.iter().map(|d| d["name"].clone()).collect(),
            None if t["name"].is_null() => vec![t["function"]["name"].clone()],
            None => vec![t["name"].clone()],
        };
        tools.iter().flat_map(named).collect::<Vec<_>>()
    });
    out["tools"] = json!(names);
    digest(&out)
}

#[derive(Default)]
struct Provider {
    answers: VecDeque<Value>,
    requests: Vec<Value>,
}

type Stub = Arc<Mutex<Provider>>;

/// Each request takes the next answer, the last one again and again.
async fn stub() -> (Stub, String) {
    let provider = Stub::default();
    let answer = |State(provider): State<Stub>, body: String| async move {
        let mut provider = provider.lock().unwrap();
        provider.requests.push(serde_json::from_str(&body).unwrap());
        let answer = if provider.answers.len() > 1 {
            provider.answers.pop_front()
        } else {
            provider.answers.front().cloned()
        }
        .unwrap();
        match answer["status"].as_u64() {
            Some(status) => {
                let status = StatusCode::from_u16(status as u16).unwrap();
                (status, "no").into_response()
            }
            None => {
                let events = answer.as_array().unwrap().iter();
                let body: String = events.map(|e| format!("data: {e}\n\n")).collect();
                Response::new(body.into())
            }
        }
    };
    let app = Router::new()
        .fallback(axum::routing::any(answer))
        .with_state(provider.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (provider, base)
}

/// Tools that do what the case says.
struct StandIns {
    found: Mutex<HashMap<String, VecDeque<Value>>>,
    calls: Mutex<Vec<Value>>,
}

impl Tools for StandIns {
    fn summary(&self, _: &Cx<'_>, call: &Invocation) -> String {
        format!("Summary of {}", call.name)
    }

    fn invoke<'t>(
        &'t self,
        _: &'t Cx<'_>,
        call: &'t Invocation,
        context: &'t mut BotContext,
        progress: &'t mut (dyn for<'p> FnMut(Progress<'p>) + Send),
    ) -> BoxFuture<'t, Result<Found, AppError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(json!([call.name, call.parameters]));
            let found = {
                let mut found = self.found.lock().unwrap();
                let list = found.get_mut(&call.name).unwrap();
                match list.len() {
                    1 => list[0].clone(),
                    _ => list.pop_front().unwrap(),
                }
            };
            for step in found["progress"].as_array().into_iter().flatten() {
                match step["raw"].as_str() {
                    Some(raw) => progress(Progress::Raw(raw)),
                    None => progress(Progress::Text(step["text"].as_str().unwrap())),
                }
            }
            if let Some(message) = found["raise"].as_str() {
                return Err(std::io::Error::other(message.to_string()).into());
            }
            if found["cancel"] == true {
                context.cancel.cancel();
            }
            Ok(Found {
                result: found["result"].clone(),
                details: format!("Details of {}", call.name),
                custom_raw: found["raw"].as_str().map(String::from),
                last: found["last"] == true,
            })
        })
    }
}

fn message(m: &Value) -> Message {
    let kind = match m["type"].as_str().unwrap() {
        "user" => MessageType::User,
        "model" => MessageType::Model,
        other => panic!("{other}"),
    };
    let mut message = Message::new(kind, m["content"].as_str().unwrap());
    message.id = m["id"].as_str().map(String::from);
    message
}

struct Site {
    state: AppState,
    models: HashMap<String, i64>,
    user_id: i32,
}

async fn site(db: &TestDb, fixture: &Value, base: &str) -> Site {
    let state = state(db.pool.clone(), config(RailsEnv::Development, &[])).await;
    for (name, value) in [
        ("discourse_ai_enabled", "t"),
        ("title", "Reply site"),
        ("allowed_internal_hosts", "127.0.0.1"),
    ] {
        let data_type = state.site_setting_defs.get(name).unwrap().data_type as i32;
        common::set_setting(&state.pool, name, data_type, value).await;
    }
    let uploads: &str = fixture["uploads_sql"].as_str().unwrap();
    sqlx::raw_sql(uploads).execute(&db.pool).await.unwrap();
    let user_id = sqlx::query_scalar(
        "INSERT INTO users (username, username_lower, active, trust_level, created_at, updated_at) \
         VALUES ('reply_member', 'reply_member', TRUE, 1, now(), now()) RETURNING id",
    )
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let mut models = HashMap::new();
    for (key, spec) in fixture["models"].as_object().unwrap() {
        let id = 6000 + models.len() as i64;
        let provider = spec[0].as_str().unwrap();
        let tokenizer = if provider == "anthropic" {
            "DiscourseAi::Tokenizer::AnthropicTokenizer"
        } else {
            "DiscourseAi::Tokenizer::OpenAiTokenizer"
        };
        sqlx::query(
            "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, \
             max_prompt_tokens, max_output_tokens, url, api_key, provider_params, vision_enabled, \
             created_at, updated_at) \
             VALUES ($1, $2, $2, $3, $4, $5, 2000, $6, 'the-key', '{}', $7, now(), now())",
        )
        .bind(id)
        .bind(spec[1].as_str().unwrap())
        .bind(provider)
        .bind(tokenizer)
        .bind(spec[3].as_i64().unwrap() as i32)
        .bind(format!("{base}{}", spec[2].as_str().unwrap()))
        .bind(key == "open_ai")
        .execute(&db.pool)
        .await
        .unwrap();
        models.insert(key.clone(), id);
    }
    sqlx::query("UPDATE llm_models SET vision_llm_model_id = $1 WHERE id = $2")
        .bind(models["open_ai"])
        .bind(models["asks"])
        .execute(&db.pool)
        .await
        .unwrap();
    Site {
        state,
        models,
        user_id,
    }
}

async fn agent_row(db: &TestDb, spec: &Value) -> AiAgent {
    let own = &spec["agent"];
    let mut row = match spec["system_agent"].as_i64() {
        Some(id) => {
            let mut conn = db.pool.acquire().await.unwrap();
            AiAgent::find(&mut conn, id).await.unwrap().unwrap()
        }
        None => {
            let mut row = AiAgent::new();
            row.system_prompt = "You are helpful".into();
            row.tools = own.get("tools").cloned().unwrap_or(json!([]));
            row
        }
    };
    let int = |key: &str| own[key].as_i64().map(|n| n as i32);
    row.vision_enabled |= own["vision_enabled"] == true;
    row.temperature = own["temperature"].as_f64().or(row.temperature);
    row.top_p = own["top_p"].as_f64().or(row.top_p);
    row.thinking_effort = own["thinking_effort"]
        .as_str()
        .map(String::from)
        .or(row.thinking_effort);
    row.response_format = own.get("response_format").cloned().or(row.response_format);
    row.max_turn_tokens = int("max_turn_tokens").or(row.max_turn_tokens);
    row.forced_tool_count = int("forced_tool_count").unwrap_or(row.forced_tool_count);
    row.compression_threshold = int("compression_threshold").unwrap_or(row.compression_threshold);
    row
}

/// The reply of one case, as the recorder describes it.
async fn reply(
    db: &TestDb,
    site: &Site,
    provider: &Stub,
    spec: &Value,
    unported: bool,
    post_id: Option<i64>,
) -> Result<Value, AppError> {
    let state = &site.state;
    let mut conn = db.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };
    let row = agent_row(db, spec).await;
    let agent = Agent::load(&cx, &mut conn, row).await.unwrap();
    let model = site.models[spec["model"].as_str().unwrap_or("open_ai")];
    let model = LlmModel::find(&mut conn, model).await.unwrap().unwrap();
    *provider.lock().unwrap() = Provider {
        answers: spec["answers"]
            .as_array()
            .unwrap()
            .iter()
            .cloned()
            .collect(),
        requests: Vec::new(),
    };
    let found = expand(&spec["found"]);
    let tools = StandIns {
        found: Mutex::new(
            found
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.as_array().unwrap().iter().cloned().collect()))
                .collect(),
        ),
        calls: Mutex::default(),
    };
    let asked = json!([{ "type": "user", "content": "What is new?", "id": "ann" }]);
    let messages = expand(spec.get("messages").unwrap_or(&asked));
    let options = &spec["context"];
    let mut context = BotContext {
        site_url: Some("https://replies.example.com".into()),
        time: Utc.with_ymd_and_hms(2026, 3, 4, 15, 6, 7).unwrap(),
        user: SessionUser::load(&mut conn, site.user_id).await.unwrap(),
        participants: Some("ann".into()),
        messages: messages.as_array().unwrap().iter().map(message).collect(),
        feature_name: "bot".into(),
        skip_show_thinking: options["skip_show_thinking"].as_bool(),
        allow_tool_discovery: options["allow_tool_discovery"] == true,
        bypass_response_format: options["bypass_response_format"] == true,
        turn_token_budget: options["turn_token_budget"].as_i64(),
        ..BotContext::default()
    };
    if let Some(count) = spec["completions"].as_u64() {
        let execution = ExecutionContext::default();
        let turn = execution.begin_turn(500_000);
        for _ in 0..count {
            turn.completions.reserve_final();
        }
        assert_eq!(u64::from(turn.completions.get()), count);
        context.execution_context = Some(Arc::new(execution));
    }
    let mut snapshot = None;
    if let Some(id) = post_id {
        let source = Source::load(&mut conn, id).await.unwrap();
        let reader = Guardian::for_user(&mut conn, context.user.as_ref().unwrap())
            .await
            .unwrap();
        let bots = ["reply_bot".to_string()];
        let taken = HistorySnapshot::post(&mut conn, &settings, source, reader, &bots, true).await;
        snapshot = Some(taken.unwrap());
    }
    drop(conn);
    let args = GenerateOptions {
        temperature: spec["args"]["temperature"].as_f64(),
        max_tokens: spec["args"]["max_tokens"].as_i64(),
        max_response_tokens: spec["args"]["max_response_tokens"].as_i64(),
        ..GenerateOptions::default()
    };
    let bot = Bot {
        agent: &agent,
        model: &model,
        username: Some("reply_bot"),
        user_id: -1,
        tools: if unported { &Builtin } else { &tools },
    };
    let mut updates = Vec::new();
    let mut title = None::<String>;
    let mut tags = None;
    let mut update = |update: Update| {
        updates.push(match update {
            Update::Text(text) => json!(["text", text, null]),
            Update::Thinking(text) => json!(["thinking", text, null]),
            Update::ThinkingPlaceholder(text) => json!(["thinking", "", text]),
            Update::PartialInvoke(text) => json!(["partial_invoke", "", text]),
            Update::CustomRaw(text) => json!(["custom_raw", text, null]),
            Update::Structured(output) => {
                let mut output = output.lock();
                if let Some(Value::String(more)) = output.read_buffered_property("title") {
                    title.get_or_insert_default().push_str(&more);
                }
                tags = output.read_buffered_property("tags").or(tags.take());
                return;
            }
        });
    };
    let outcome = bot
        .reply(&cx, &mut context, snapshot.as_mut(), &args, &mut update)
        .await;
    let (error, raw_context) = match outcome {
        Ok(raw_context) => (None, raw_context),
        Err(failed) if unported => return Err(failed.error),
        Err(failed) => (Some(failed.error.to_string()), failed.raw_context),
    };
    let mut structured = Map::new();
    if title.is_some() || tags.is_some() {
        structured.insert("title".into(), json!(title));
        structured.insert("tags".into(), json!(tags));
    }
    let requests: Vec<Value> = provider
        .lock()
        .unwrap()
        .requests
        .iter()
        .map(request_h)
        .collect();
    Ok(json!({
        "requests": requests,
        "calls": *tools.calls.lock().unwrap(),
        "updates": digest(&json!(updates)),
        "structured": structured,
        "completion_limit_reached": context.completion_limit_reached,
        "images": context.image_upload_ids,
        "message": error,
        "raw_context": digest(&json!(raw_context)),
    }))
}

/// Where two values part ways, one line each.
fn differences(at: &str, rails: &Value, ours: &Value, out: &mut Vec<String>) {
    match (rails, ours) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for key in keys {
                let of = |fields: &Map<String, Value>| fields.get(key).cloned().unwrap_or_default();
                differences(&format!("{at}.{key}"), &of(a), &of(b), out);
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (index, (a, b)) in a.iter().zip(b).enumerate() {
                differences(&format!("{at}[{index}]"), a, b, out);
            }
        }
        _ if rails == ours => {}
        _ => out.push(format!("  {at}\n    rails: {rails}\n    ours:  {ours}")),
    }
}

#[tokio::test]
async fn agents_reply_as_rails_does() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/ai_replies.json")).unwrap();
    let db = TestDb::new().await;
    let (provider, base) = stub().await;
    let site = site(&db, &fixture, &base).await;
    let mut failures = Vec::new();
    let replies = fixture["replies"].as_array().unwrap();
    for rails in replies {
        let name = rails["case"].as_str().unwrap();
        let ours = reply(&db, &site, &provider, &fixture["cases"][name], false, None)
            .await
            .unwrap();
        let mut rails = rails.clone();
        let fields = rails.as_object_mut().unwrap();
        // The errors have classes of their own here.
        fields.remove("error");
        fields.remove("case");
        let mut different = Vec::new();
        differences("", &rails, &ours, &mut different);
        // Made up for each answer.
        different.retain(|d| !d.contains(".batch_id\n"));
        if !different.is_empty() {
            failures.push(format!("{name}\n{}", different.join("\n")));
        }
    }
    if let Ok(path) = std::env::var("AI_REPLIES_DIFF") {
        std::fs::write(path, failures.join("\n\n")).unwrap();
    }
    assert!(
        failures.is_empty(),
        "{} of {} differ:\n{}",
        failures.len(),
        replies.len(),
        failures.join("\n\n")
    );
}

/// A reply that calls a tool that is not ported says so.
#[tokio::test]
async fn a_tool_that_is_not_ported_is_refused() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/ai_replies.json")).unwrap();
    let db = TestDb::new().await;
    let (provider, base) = stub().await;
    let site = site(&db, &fixture, &base).await;
    let spec = fixture["cases"]["a tool"].to_string();
    let spec = spec
        .replace(r#""Search""#, r#""WebBrowser""#)
        .replace(r#""search""#, r#""web_browser""#);
    let spec: Value = serde_json::from_str(&spec).unwrap();
    let refused = reply(&db, &site, &provider, &spec, true, None).await;
    assert!(refused.unwrap_err().is_unsupported());
}

/// What is saved says whom it was read for, a reply that failed too; the
/// summary such a reply made of the conversation is not kept (bot_spec.rb).
#[tokio::test]
async fn a_reply_to_a_post_is_marked_with_what_it_came_from() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/ai_replies.json")).unwrap();
    let db = TestDb::new().await;
    let (provider, base) = stub().await;
    let site = site(&db, &fixture, &base).await;
    let topic: i32 = sqlx::query_scalar(
        "INSERT INTO topics (title, archetype, user_id, last_post_user_id, bumped_at, created_at, \
         updated_at) VALUES ('A conversation with the bot', 'private_message', $1, $1, now(), now(), \
         now()) RETURNING id",
    )
    .bind(site.user_id)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO topic_allowed_users (topic_id, user_id, created_at, updated_at) \
         VALUES ($1, $2, now(), now())",
    )
    .bind(topic)
    .bind(site.user_id)
    .execute(&db.pool)
    .await
    .unwrap();
    let post: i32 = sqlx::query_scalar(
        "INSERT INTO posts (user_id, topic_id, post_number, raw, cooked, sort_order, \
         last_version_at, created_at, updated_at) \
         VALUES ($1, $2, 1, 'What is new?', '', 1, now(), now(), now()) RETURNING id",
    )
    .bind(site.user_id)
    .bind(topic)
    .fetch_one(&db.pool)
    .await
    .unwrap();
    let cases = &fixture["cases"];
    let mut outgrown = cases["a conversation that outgrew its model"].clone();
    let whole = outgrown.clone();
    outgrown["answers"][3] = json!({ "status": 400 });
    let summary = |entries: &Value| {
        let entries = entries.as_array().unwrap().iter();
        entries
            .filter(|e| {
                e[0].as_str()
                    .is_some_and(|t| t.starts_with("<compressed_context>"))
            })
            .count()
    };
    for (spec, summaries, failed) in [
        (&cases["a tool"], 0, false),
        (&cases["a tool that fails"], 0, true),
        (&whole, 1, false),
        (&outgrown, 0, true),
    ] {
        let reply = reply(&db, &site, &provider, spec, false, Some(post.into()))
            .await
            .unwrap();
        let entries = &reply["raw_context"];
        assert_eq!(reply["message"].is_string(), failed, "{reply}");
        assert_eq!(summary(entries), summaries, "{entries}");
        assert!(entries.as_array().unwrap().len() > 1, "{entries}");
        for entry in entries.as_array().unwrap() {
            assert_eq!(entry[7]["user_id"], json!(site.user_id), "{entry}");
        }
    }
}
