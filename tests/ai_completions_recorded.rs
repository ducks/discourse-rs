//! discourse-ai's completions compared with what Rails did
//! (tests/fixtures/ai_completions.json, recorded by
//! scripts/record-ai-completions): the request each provider is sent for a
//! set of prompts, and what is made of its answers, streamed and whole.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::completions::endpoints::OutputOptions;
use discourse_rs::plugins::ai::completions::prompt::{Message, MessageType, ToolChoice};
use discourse_rs::plugins::ai::completions::tool_definition::ToolDefinition;
use discourse_rs::plugins::ai::completions::{Cx, GenerateOptions, Llm, Partial, Prompt};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::site_settings::SiteSettings;
use serde_json::{Map, Value, json};

fn object(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn message(m: &Value) -> Message {
    let kind = match m["type"].as_str().unwrap() {
        "user" => MessageType::User,
        "model" => MessageType::Model,
        "tool" => MessageType::Tool,
        "tool_call" => MessageType::ToolCall,
        other => panic!("{other}"),
    };
    let mut message = Message::new(kind, m["content"].as_str().unwrap());
    let text = |key: &str| m[key].as_str().map(str::to_string);
    message.id = text("id");
    message.name = text("name");
    message.thinking = text("thinking");
    message.thinking_provider_info = m["thinking_provider_info"].as_object().cloned();
    message.provider_data = m["provider_data"].as_object().cloned();
    message
}

fn prompt(spec: &Value) -> Prompt {
    let messages = spec["messages"].as_array().unwrap();
    let mut prompt = Prompt::new(
        Some("You are a helpful bot"),
        messages.iter().map(message).collect(),
    );
    prompt.tools = spec["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| ToolDefinition::from_hash(&object(t)).unwrap())
        .collect();
    prompt.tool_choice = spec["tool_choice"].as_str().map(|c| match c {
        "none" => ToolChoice::None,
        name => ToolChoice::Tool(name.into()),
    });
    prompt.native_tools = spec["native_tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    prompt
}

fn partial(p: &Partial) -> Value {
    match p {
        Partial::Text(text) => json!({ "text": text }),
        Partial::ToolCall(t) => json!({
            "tool": t.name, "id": t.id, "parameters": t.parameters, "partial": t.partial,
            "provider_data": t.provider_data,
        }),
        Partial::Thinking(t) => json!({
            "thinking": t.message, "partial": t.partial, "provider_info": t.full_provider_info(),
        }),
        Partial::Structured(s) => {
            let s = s.lock();
            json!({ "structured": s.raw(), "finished": s.finished(), "broken": s.broken() })
        }
        other => json!({ "other": format!("{other:?}") }),
    }
}

/// Random ids by the order they come in: Gemini's batches and the uploads'
/// short urls.
fn steady(v: &Value) -> String {
    let random =
        regex::Regex::new(r#""batch_id":"[0-9a-f]{16}"|upload://[0-9A-Za-z]+\.\w+"#).unwrap();
    let text = v.to_string();
    let mut seen: Vec<String> = Vec::new();
    random
        .replace_all(&text, |c: &regex::Captures<'_>| {
            let at = seen.iter().position(|s| s == &c[0]).unwrap_or_else(|| {
                seen.push(c[0].to_string());
                seen.len() - 1
            });
            format!("<{at}>")
        })
        .into_owned()
}

/// The stub answers with the case's body, whatever is asked: a stream an
/// event a chunk, as it was recorded.
async fn stub() -> (Arc<Mutex<String>>, String) {
    let body: Arc<Mutex<String>> = Arc::default();
    let app = Router::new()
        .fallback(axum::routing::any(
            |State(body): State<Arc<Mutex<String>>>| async move {
                let body = body.lock().unwrap().clone();
                let end = if body.contains("\n\n") { "\n\n" } else { "\n" };
                let events: Vec<Result<String, std::io::Error>> = body
                    .split_inclusive(end)
                    .map(|e| Ok(e.to_string()))
                    .collect();
                Body::from_stream(futures_util::stream::iter(events))
            },
        ))
        .with_state(body.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (body, base)
}

#[tokio::test]
async fn every_provider_is_sent_and_read_as_rails_does() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/ai_completions.json")).unwrap();
    let db = TestDb::new().await;
    let (body, base) = stub().await;
    let mut config = config(RailsEnv::Development, &[]);
    config.auth_provider_hosts = vec![(
        "https://bedrock-runtime.us-east-1.amazonaws.com".to_string(),
        base.clone(),
    )];
    let state = state(db.pool.clone(), config).await;
    for (name, value) in [
        ("discourse_ai_enabled", "t"),
        ("allowed_internal_hosts", "127.0.0.1"),
    ] {
        let data_type = state.site_setting_defs.get(name).unwrap().data_type as i32;
        common::set_setting(&state.pool, name, data_type, value).await;
    }
    let mut conn = state.pool.acquire().await.unwrap();
    let settings = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals)
        .await
        .unwrap();
    drop(conn);
    let cx = Cx {
        pool: &state.pool,
        config: &state.config,
        settings: &settings,
        i18n: &state.i18n,
    };

    let mut models: Map<String, Value> = Map::new();
    for (at, (key, spec)) in fixture["models"].as_object().unwrap().iter().enumerate() {
        let provider = spec[0].as_str().unwrap();
        let path = spec[2].as_str().unwrap();
        let tokenizer = if provider == "anthropic" {
            "DiscourseAi::Tokenizer::AnthropicTokenizer"
        } else {
            "DiscourseAi::Tokenizer::OpenAiTokenizer"
        };
        sqlx::query(
            "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, \
             url, api_key, provider_params, vision_enabled, created_at, updated_at) \
             VALUES ($1, $2, $2, $3, $4, 200000, $5, 'the-key', $6, FALSE, now(), now())",
        )
        .bind(5000 + at as i64)
        .bind(spec[1].as_str().unwrap())
        .bind(provider)
        .bind(tokenizer)
        .bind((!path.is_empty()).then(|| format!("{base}{path}")))
        .bind(&spec[3])
        .execute(&state.pool)
        .await
        .unwrap();
        models.insert(key.clone(), json!(5000 + at as i64));
    }

    let mut different = Vec::new();
    let mut compared = 0;
    for case in fixture["cases"].as_array().unwrap() {
        // Rails hands Converse bare strings its SDK refuses; they are sent
        // as text blocks here.
        if !case["error"].is_null() {
            continue;
        }
        compared += 1;
        let model_key = case["model"].as_str().unwrap();
        let mut conn = state.pool.acquire().await.unwrap();
        let model = LlmModel::find(&mut conn, models[model_key].as_i64().unwrap())
            .await
            .unwrap()
            .unwrap();
        drop(conn);
        let spec = &fixture["prompts"][case["prompt"].as_str().unwrap()];
        let mut options = object(&spec["options"]);
        options.extend(object(&case["options"]));
        let on = |key: &str| options.get(key) == Some(&json!(true));
        let opts = GenerateOptions {
            user_id: Some(-1),
            feature_name: Some("recorded"),
            max_tokens: options.get("max_tokens").and_then(Value::as_i64),
            output: OutputOptions {
                partial_tool_calls: on("partial_tool_calls"),
                thinking: on("output_thinking"),
            },
            response_format: options.get("response_format").cloned(),
            thinking_effort: options
                .get("thinking_effort")
                .and_then(Value::as_str)
                .map(str::to_string),
            extra_model_params: options
                .get("extra_model_params")
                .map(object)
                .unwrap_or_default(),
            ..Default::default()
        };
        *body.lock().unwrap() = case["answer"].as_str().unwrap().to_string();
        let mut streamed = Vec::new();
        let mut collect = |p: &Partial| streamed.push(partial(p));
        let stream = case["stream"] == true;
        let llm = Llm::proxy(&model, RailsEnv::Development).unwrap();
        let outcome = llm
            .generate(
                &cx,
                &prompt(spec),
                &opts,
                if stream { Some(&mut collect) } else { None },
            )
            .await;
        let returned: Vec<Value> = match &outcome {
            // Rails answers "" for nothing.
            Ok(Ok(output)) if output.0.is_empty() => vec![json!({ "text": "" })],
            Ok(Ok(output)) => output.0.iter().map(partial).collect(),
            other => vec![json!({ "error": format!("{other:?}") })],
        };
        let log: Option<(String, Value)> = sqlx::query_as(
            "DELETE FROM ai_api_audit_logs WHERE feature_name = 'recorded' \
             RETURNING raw_request_payload, jsonb_build_object('request_tokens', request_tokens, \
               'response_tokens', response_tokens, 'cache_read_tokens', cache_read_tokens, \
               'completion_state', completion_state, 'stop_reason', stop_reason)",
        )
        .fetch_optional(&state.pool)
        .await
        .unwrap();
        let (request, log) = log.unwrap_or_default();
        let mut check = |what: &str, ours: String, rails: String| {
            if ours != rails {
                different.push(format!(
                    "{model_key} / {} / {} / stream {stream} / {what}\n  rails {rails}\n  ours  {ours}",
                    case["prompt"].as_str().unwrap(),
                    case["answer_case"].as_str().unwrap_or("-"),
                ));
            }
        };
        check(
            "request",
            request,
            case["request"].as_str().unwrap_or_default().to_string(),
        );
        if stream {
            check(
                "streamed",
                steady(&json!(streamed)),
                steady(&case["streamed"]),
            );
        }
        check(
            "returned",
            steady(&json!(returned)),
            steady(&case["returned"]),
        );
        for (key, rails) in object(&case["log"]) {
            check(&key, log[&key].to_string(), rails.to_string());
        }
    }
    if let Ok(path) = std::env::var("AI_COMPLETIONS_DIFF") {
        std::fs::write(path, different.join("\n")).unwrap();
    }
    assert!(
        different.is_empty(),
        "{} differences in {compared} cases:\n{}",
        different.len(),
        different
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
