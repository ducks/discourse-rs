//! How a topic is read back as a prompt's messages, and to whom its earlier
//! replies' evidence is given again, compared with what Rails did
//! (tests/fixtures/ai_histories.json, recorded by
//! scripts/record-ai-histories). The scenarios are the same SQL on both
//! sides, so the digests are too.

use crate::common;

use common::{TestDb, config, state};
use discourse_rs::config::RailsEnv;
use discourse_rs::guardian::Guardian;
use discourse_rs::plugins::ai::completions::Cx;
use discourse_rs::plugins::ai::completions::context_preparation::ContextError;
use discourse_rs::plugins::ai::completions::history_snapshot::{HistorySnapshot, Source, entries};
use discourse_rs::plugins::ai::completions::prompt::{Content, Message, Part};
use discourse_rs::plugins::ai::completions::prompt_messages_builder::{
    PostOptions, Style, messages_from_post,
};
use discourse_rs::session::current::SessionUser;
use discourse_rs::site_settings::SiteSettings;
use discourse_rs::url::Urls;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

async fn guardian(conn: &mut PgConnection, id: i64) -> Guardian {
    let user = SessionUser::load(&mut *conn, id as i32)
        .await
        .unwrap()
        .unwrap();
    Guardian::for_user(conn, &user).await.unwrap()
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
    put("thinking", m.thinking.as_ref().map(|v| json!(v)));
    put(
        "thinking_provider_info",
        m.thinking_provider_info.as_ref().map(|v| json!(v)),
    );
    put("provider_data", m.provider_data.as_ref().map(|v| json!(v)));
    put("turn_separator", m.turn_separator.then(|| json!(true)));
    put(
        "content",
        Some(match &m.content {
            Content::Text(text) => json!(text),
            Content::Parts(parts) => parts
                .iter()
                .map(|p| match p {
                    Part::Text(text) => json!(text),
                    Part::Upload(id) => json!({ "upload_id": id }),
                    Part::Encoded(upload) => json!(upload.filename),
                })
                .collect(),
        }),
    );
    Value::Object(out)
}

fn ids(reads: &Value, key: &str) -> Vec<i64> {
    let list = reads[key].as_array().into_iter().flatten();
    list.filter_map(Value::as_i64).collect()
}

#[tokio::test]
async fn a_topic_is_read_back_as_rails_does() {
    let fixture: Value = serde_json::from_str(include_str!("fixtures/ai_histories.json")).unwrap();
    let db = TestDb::new().await;
    let state = state(db.pool.clone(), config(RailsEnv::Development, &[])).await;
    for sql in fixture["setup"].as_array().unwrap() {
        sqlx::query(sql.as_str().unwrap())
            .execute(&state.pool)
            .await
            .unwrap();
    }
    let bots = vec!["helper_bot".to_string()];
    let types = vec!["pdf".to_string()];
    let mut different = Vec::new();
    for case in fixture["recorded"].as_array().unwrap() {
        let name = case["scenario"].as_str().unwrap();
        let spec = &fixture["scenarios"][name];
        let mut tx = state.pool.begin().await.unwrap();
        for (key, value) in spec["settings"].as_object().into_iter().flatten() {
            let data_type = state.site_setting_defs.get(key).unwrap().data_type as i32;
            let value = match value {
                Value::Bool(true) => "t",
                Value::Bool(false) => "f",
                other => other.as_str().unwrap(),
            };
            sqlx::query("DELETE FROM site_settings WHERE name = $1")
                .bind(key)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO site_settings (name, data_type, value, created_at, updated_at) \
                 VALUES ($1, $2, $3, now(), now())",
            )
            .bind(key)
            .bind(data_type)
            .bind(value)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        let settings = SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals)
            .await
            .unwrap();
        let cx = Cx {
            pool: &state.pool,
            config: &state.config,
            settings: &settings,
            i18n: &state.i18n,
        };
        let mut check = |what: &str, ours: Value, rails: &Value| {
            if ours != *rails {
                different.push(format!("{name} {what}\n  rails {rails}\n  ours  {ours}"));
            }
        };
        let mut stamped = case["stamped"].as_array().unwrap().iter();
        for step in spec["steps"].as_array().into_iter().flatten() {
            if let Some(sql) = step.as_str() {
                sqlx::query(sql).execute(&mut *tx).await.unwrap();
                continue;
            }
            let theirs = stamped.next().unwrap().as_str().unwrap();
            if step["stamp"].is_array() {
                let source = Source::load(&mut tx, step["source"].as_i64().unwrap())
                    .await
                    .unwrap();
                let reader = guardian(&mut tx, step["reader"].as_i64().unwrap()).await;
                let mut snapshot =
                    HistorySnapshot::post(&mut tx, &settings, source, reader, &bots, true)
                        .await
                        .unwrap();
                let reads = &step["reads"];
                snapshot.record_forum_reads(
                    &ids(reads, "tag_ids"),
                    &ids(reads, "pm_topic_ids"),
                    &ids(reads, "category_ids"),
                );
                let mut ours = entries(&step["stamp"]);
                snapshot.stamp(&mut tx, &mut ours).await.unwrap();
                check("stamp", json!(ours), &serde_json::from_str(theirs).unwrap());
            }
            sqlx::query(
                "INSERT INTO post_custom_prompts (post_id, custom_prompt, created_at, updated_at) \
                 VALUES ($1, $2::json, now(), now())",
            )
            .bind(step["on"].as_i64().unwrap() as i32)
            .bind(theirs)
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        let source = Source::load(&mut tx, spec["latest"].as_i64().unwrap_or(900_003))
            .await
            .unwrap();
        let reader = guardian(&mut tx, spec["reader"].as_i64().unwrap_or(900_001)).await;
        let read = async {
            let mut snapshot = if spec["snapshot"] == false {
                None
            } else {
                Some(
                    HistorySnapshot::post(
                        &mut tx,
                        &settings,
                        source.clone(),
                        reader.clone(),
                        &bots,
                        true,
                    )
                    .await?,
                )
            };
            let options = PostOptions {
                style: match spec["style"].as_str() {
                    Some("bot") => Some(Style::Bot),
                    Some("topic") => Some(Style::Topic),
                    _ => None,
                },
                max_posts: 1000,
                bot_usernames: &bots,
                images: spec["images"] != false,
                documents: spec["documents"] != false,
                attachment_types: &types,
            };
            let messages =
                messages_from_post(&cx, &mut tx, &source, &reader, &options, snapshot.as_mut())
                    .await?;
            let mut out = Map::new();
            out.insert("messages".into(), messages.iter().map(message_h).collect());
            if let Some(snapshot) = snapshot.as_mut() {
                out.insert("metadata".into(), json!(snapshot.metadata(&mut tx).await?));
                out.insert(
                    "turns".into(),
                    json!(snapshot.user_turn_count(&mut tx).await?),
                );
                out.insert(
                    "compressed_scope".into(),
                    json!(snapshot.compressed_evidence_scope()),
                );
            }
            Ok::<_, discourse_rs::AppError>(out)
        };
        let urls = Urls {
            config: &state.config,
            settings: &settings,
        };
        match read.await {
            Ok(out) => {
                for (what, ours) in out {
                    let text = ours
                        .to_string()
                        .replace(&urls.base_url().unwrap(), "BASE_URL");
                    check(&what, serde_json::from_str(&text).unwrap(), &case[&what]);
                }
            }
            Err(e) => match e.downcast_ref::<ContextError>() {
                Some(e) => check("error", json!(e.reason), &case["error"]),
                None => panic!("{name}: {e}"),
            },
        }
        tx.rollback().await.unwrap();
    }
    assert!(
        different.is_empty(),
        "{} differences:\n{}",
        different.len(),
        different[..different.len().min(15)].join("\n")
    );
}
