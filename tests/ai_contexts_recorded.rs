//! How a prompt is measured against its model, and what is made of one that
//! outgrew it, compared with what Rails did (tests/fixtures/ai_contexts.json,
//! recorded by scripts/record-ai-contexts).

use crate::common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::completions::capacity::Measure;
use discourse_rs::plugins::ai::completions::context_preparation::{
    ContextError, ContextPreparation, Maintenance, Prepared,
};
use discourse_rs::plugins::ai::completions::prompt::{
    Content, EncodedUpload, Message, MessageType, Part, ToolChoice, UploadKind,
};
use discourse_rs::plugins::ai::completions::tool_definition::ToolDefinition;
use discourse_rs::plugins::ai::completions::work_budget::{Ceilings, CompletionCount};
use discourse_rs::plugins::ai::completions::{Cx, Llm, Prompt};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::site_settings::SiteSettings;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

fn text(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_string());
    }
    let times = v["times"].as_array()?;
    let n = times[1].as_u64()? as usize;
    Some(format!(
        "{}{}{}",
        v["before"].as_str()?,
        times[0].as_str()?.repeat(n),
        v["after"].as_str()?
    ))
}

fn message(m: &Value, uploads: &Value) -> Message {
    let kind = match m["type"].as_str().unwrap() {
        "user" => MessageType::User,
        "model" => MessageType::Model,
        "tool" => MessageType::Tool,
        "tool_call" => MessageType::ToolCall,
        other => panic!("{other}"),
    };
    let part = |p: &Value| match text(p) {
        Some(text) => Part::Text(text),
        None => {
            let upload = &uploads[p["upload"].as_str().unwrap()];
            Part::Encoded(EncodedUpload {
                kind: if upload["kind"] == "image" {
                    UploadKind::Image
                } else {
                    UploadKind::Document
                },
                mime_type: upload["mime_type"].as_str().unwrap().into(),
                base64: upload["base64"].as_str().unwrap().into(),
                filename: upload["filename"].as_str().map(str::to_string),
                text: upload["text"].as_str().map(str::to_string),
            })
        }
    };
    let content = match &m["content"] {
        Value::Array(parts) => Content::Parts(parts.iter().map(part).collect()),
        one => Content::Text(text(one).unwrap()),
    };
    let mut message = Message::new(kind, content);
    message.id = text(&m["id"]);
    message.name = text(&m["name"]);
    message.thinking = text(&m["thinking"]);
    message.thinking_provider_info = m["thinking_provider_info"].as_object().cloned();
    message
}

fn prompt(spec: &Value, uploads: &Value) -> Prompt {
    let list = |key: &str| spec[key].as_array().cloned().unwrap_or_default();
    let messages = list("messages");
    let mut prompt = Prompt::new(
        Some("You are a helpful bot"),
        messages.iter().map(|m| message(m, uploads)).collect(),
    );
    prompt.tools = list("tools")
        .iter()
        .map(|t| ToolDefinition::from_hash(t.as_object().unwrap()).unwrap())
        .collect();
    prompt.tool_choice = spec["tool_choice"]
        .as_str()
        .map(|name| ToolChoice::Tool(name.into()));
    prompt.native_tools = list("native_tools")
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    let after = list("after");
    prompt
        .messages
        .extend(after.iter().map(|m| message(m, uploads)));
    prompt
}

fn digest(text: &str) -> Value {
    let length = text.chars().count();
    if length <= 300 {
        return json!(text);
    }
    let hash: String = Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let end: String = text.chars().skip(length - 80).collect();
    json!({ "sha256": hash, "length": length, "end": end })
}

fn message_h(m: &Message) -> Value {
    let mut out = Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            out.insert(key.into(), value);
        }
    };
    put("type", Some(json!(m.kind.as_str())));
    put("id", m.id.as_ref().map(|v| json!(v)));
    put("name", m.name.as_ref().map(|v| json!(v)));
    put("thinking", m.thinking.as_deref().map(digest));
    put(
        "provider_info",
        m.thinking_provider_info.as_ref().map(|v| json!(v)),
    );
    put("turn_separator", m.turn_separator.then(|| json!(true)));
    let content = match &m.content {
        Content::Text(text) => digest(text),
        Content::Parts(parts) => parts
            .iter()
            .map(|p| match p {
                Part::Text(text) => digest(text),
                Part::Encoded(upload) => json!({ "upload": upload.filename }),
                Part::Upload(id) => json!(id),
            })
            .collect(),
    };
    put("content", Some(content));
    Value::Object(out)
}

fn ceilings(options: &Value) -> Ceilings {
    Ceilings {
        max_tokens: options["max_tokens"].as_i64(),
        max_tokens_is_total: options["max_tokens_is_total"] == true,
        max_response_tokens: None,
        thinking_effort: options["thinking_effort"].as_str().map(str::to_string),
    }
}

type Answers = Arc<Mutex<VecDeque<String>>>;

/// Each request takes the next answer, the last one again and again.
async fn stub() -> (Answers, String) {
    let answers = Answers::default();
    let app = Router::new()
        .fallback(axum::routing::any(
            |State(answers): State<Answers>| async move {
                let mut answers = answers.lock().unwrap();
                let answer = if answers.len() > 1 {
                    answers.pop_front()
                } else {
                    answers.front().cloned()
                };
                let event = |choice: Value| format!("data: {}\n\n", json!({ "choices": [choice] }));
                format!(
                    "{}{}data: [DONE]\n\n",
                    event(json!({ "delta": { "content": answer } })),
                    event(json!({ "delta": {}, "finish_reason": "stop" }))
                )
            },
        ))
        .with_state(answers.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (answers, base)
}

fn reason<T: std::fmt::Debug>(outcome: Result<T, discourse_rs::AppError>) -> &'static str {
    let error = outcome.unwrap_err();
    match error.downcast_ref::<ContextError>() {
        Some(e) => e.reason,
        None => panic!("{error}"),
    }
}

#[tokio::test]
async fn a_prompt_is_measured_and_made_to_fit_as_rails_does() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/ai_contexts.json")).unwrap();
    let uploads = &fixture["uploads"];
    let db = TestDb::new().await;
    let (answers, base) = stub().await;
    let state = state(db.pool.clone(), config(RailsEnv::Development, &[])).await;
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
             max_output_tokens, url, api_key, provider_params, vision_enabled, \
             allowed_attachment_types, created_at, updated_at) \
             VALUES ($1, $2, $2, $3, $4, $5, 2000, $6, 'the-key', $7, TRUE, \
             '{pdf,docx,txt}', now(), now())",
        )
        .bind(6000 + at as i64)
        .bind(spec[1].as_str().unwrap())
        .bind(provider)
        .bind(tokenizer)
        .bind(spec[4].as_i64().unwrap() as i32)
        .bind((!path.is_empty()).then(|| format!("{base}{path}")))
        .bind(&spec[3])
        .execute(&state.pool)
        .await
        .unwrap();
        let model = LlmModel::find(&mut conn, 6000 + at as i64)
            .await
            .unwrap()
            .unwrap();
        models.insert(key.clone(), json!(6000 + at as i64));
        assert_eq!(model.allowed_attachment_types.len(), 3);
    }
    let id = |key: &Value| models[key.as_str().unwrap()].as_i64().unwrap();
    let mut different = Vec::new();

    for case in fixture["capacities"].as_array().unwrap() {
        let model = LlmModel::find(&mut conn, id(&case["model"]))
            .await
            .unwrap()
            .unwrap();
        let llm = Llm::proxy(&model, RailsEnv::Development).unwrap();
        let options = &fixture["options"][case["options"].as_str().unwrap()];
        let mut measure = Measure::new(&cx, &llm).await.unwrap();
        measure.ceilings = ceilings(options);
        measure.response_format = options.get("response_format").cloned();
        let name = case["prompt"].as_str().unwrap();
        let given = prompt(&fixture["prompts"][name], uploads);
        let ours = match measure.capacity(&cx, &given).await {
            // Without a window Rails gives no third number.
            Ok(c) if case["capacity"].as_array().is_some_and(|c| c.len() == 2) => {
                json!([c.size, c.room])
            }
            Ok(c) => json!([c.size, c.room, c.output]),
            failed => json!(reason(failed)),
        };
        let rails = case.get("capacity").unwrap_or(&case["reason"]);
        // The page's control characters are read differently by pdf-reader and
        // lopdf: a token a page.
        let close = name == "pdf"
            && ours.as_array().zip(rails.as_array()).is_some_and(|(a, b)| {
                a.len() == b.len()
                    && a.iter().zip(b).all(|(a, b)| {
                        a.as_i64()
                            .zip(b.as_i64())
                            .is_some_and(|(a, b)| (a - b).abs() <= 2)
                    })
            });
        if ours != *rails && !close {
            different.push(format!(
                "capacity {} / {name} / {}: rails {rails} ours {ours}",
                case["model"], case["options"]
            ));
        }
    }

    for case in fixture["prepared"].as_array().unwrap() {
        let name = case["case"].as_str().unwrap();
        let spec = &fixture["cases"][name];
        let key = spec.get("model").cloned().unwrap_or(json!("open_ai"));
        let model = LlmModel::find(&mut conn, id(&key)).await.unwrap().unwrap();
        let llm = Llm::proxy(&model, RailsEnv::Development).unwrap();
        *answers.lock().unwrap() = match spec["answers"].as_array() {
            Some(list) => list
                .iter()
                .map(|a| match a.as_array() {
                    Some(a) => a[0]
                        .as_str()
                        .unwrap()
                        .repeat(a[1].as_u64().unwrap() as usize),
                    None => a.as_str().unwrap().to_string(),
                })
                .collect(),
            None => VecDeque::from(["unused".to_string()]),
        };
        let mut measure = Measure::new(&cx, &llm).await.unwrap();
        measure.ceilings = ceilings(&spec["options"]);
        let completions = CompletionCount::default();
        for _ in 0..spec["completions"].as_u64().unwrap_or(0) {
            completions.reserve();
        }
        let mut given = prompt(spec, uploads);
        let outcome = ContextPreparation {
            measure: &measure,
            threshold: spec["threshold"].as_i64().unwrap_or(80),
        }
        .prepare(
            &cx,
            &mut given,
            spec["request"].as_u64().map(|r| r as usize),
            Maintenance {
                user_id: Some(-1),
                completions: Some(&completions),
                ..Maintenance::default()
            },
        )
        .await;
        let (outcome, request) = match outcome {
            Ok(Prepared::NotNeeded) => ("not_needed".to_string(), None),
            Ok(Prepared::Compressed { request }) => ("compressed".to_string(), Some(request)),
            Ok(Prepared::Skipped) => ("skipped".to_string(), None),
            Ok(Prepared::Cancelled) => ("cancelled".to_string(), None),
            failed => (format!("error: {}", reason(failed)), None),
        };
        let requests: Vec<String> = sqlx::query_scalar(
            "WITH gone AS (DELETE FROM ai_api_audit_logs WHERE feature_name = 'context_compression' \
             RETURNING id, raw_request_payload) SELECT raw_request_payload FROM gone ORDER BY id",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap();
        let mut check = |what: &str, ours: Value| {
            if ours != case[what] {
                different.push(format!(
                    "{name} {what}\n  rails {}\n  ours  {ours}",
                    case[what]
                ));
            }
        };
        check("outcome", json!(outcome));
        check("request", json!(request));
        check("messages", given.messages.iter().map(message_h).collect());
        check("summaries", requests.iter().map(|r| digest(r)).collect());
    }
    if let Ok(path) = std::env::var("AI_CONTEXTS_DIFF") {
        std::fs::write(path, different.join("\n")).unwrap();
    }
    assert!(
        different.is_empty(),
        "{} differences:\n{}",
        different.len(),
        different[..different.len().min(12)].join("\n")
    );
}
