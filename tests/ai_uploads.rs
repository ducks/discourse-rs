//! A prompt's uploads read from the store
//! (spec/lib/completions/upload_encoder_spec.rb), and how a completion
//! sends them.

use crate::common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use common::{TestDb, state};
use discourse_rs::AppState;
use discourse_rs::config::RailsEnv;
use discourse_rs::plugins::ai::completions::execution_context::ExecutionContext;
use discourse_rs::plugins::ai::completions::prompt::{
    Content, EncodedUpload, Message, MessageType, Part, UploadKind,
};
use discourse_rs::plugins::ai::completions::upload_encoder::{Allowed, UploadSkip, encode};
use discourse_rs::plugins::ai::completions::{Cx, GenerateOptions, Llm, Prompt};
use discourse_rs::plugins::ai::llm_model::LlmModel;
use discourse_rs::site_settings::SiteSettings;
use serde_json::{Value, json};

const MAX_PIXELS: i64 = 1_048_576;

struct Site {
    db: TestDb,
    state: AppState,
    public: PathBuf,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.public);
    }
}

async fn site(name: &str) -> Site {
    let db = TestDb::new().await;
    let public = std::env::temp_dir().join(format!("ai-uploads-{}-{name}", std::process::id()));
    let mut config = common::config(RailsEnv::Development, &[]);
    config.public_dir = public.clone();
    let state = state(db.pool.clone(), config).await;
    for (name, value) in [
        ("discourse_ai_enabled", "t"),
        ("allowed_internal_hosts", "127.0.0.1"),
    ] {
        let data_type = state.site_setting_defs.get(name).unwrap().data_type as i32;
        common::set_setting(&state.pool, name, data_type, value).await;
    }
    Site { db, state, public }
}

impl Site {
    /// An upload's row, and its file when there are bytes.
    async fn upload(&self, filename: &str, bytes: Option<&[u8]>, size: Option<(i32, i32)>) -> i64 {
        let extension = Path::new(filename).extension().unwrap().to_str().unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COALESCE(max(id), 0)::bigint + 1 FROM uploads")
            .fetch_one(&self.db.pool)
            .await
            .unwrap();
        let sha1 = format!("{n:040x}");
        let dir = self.public.join("uploads/default/original/1X");
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(bytes) = bytes {
            std::fs::write(dir.join(format!("{sha1}.{extension}")), bytes).unwrap();
        }
        sqlx::query_scalar::<_, i32>(
            "INSERT INTO uploads (user_id, original_filename, filesize, width, height, url, sha1, \
             extension, created_at, updated_at) \
             VALUES (-1, $1, $2, $3, $4, $5, $6, $7, now(), now()) RETURNING id",
        )
        .bind(filename)
        .bind(bytes.map_or(1, <[u8]>::len) as i64)
        .bind(size.map(|s| s.0))
        .bind(size.map(|s| s.1))
        .bind(format!("/uploads/default/original/1X/{sha1}.{extension}"))
        .bind(&sha1)
        .bind(extension)
        .fetch_one(&self.db.pool)
        .await
        .unwrap()
        .into()
    }

    async fn settings(&self) -> SiteSettings {
        let mut conn = self.state.pool.acquire().await.unwrap();
        SiteSettings::load(
            &mut conn,
            &self.state.site_setting_defs,
            &self.state.config.globals,
        )
        .await
        .unwrap()
    }

    async fn encode(
        &self,
        ids: &[i64],
        max_pixels: i64,
        images: bool,
        types: Option<&[&str]>,
    ) -> (Vec<EncodedUpload>, Vec<UploadSkip>) {
        let settings = self.settings().await;
        let cx = Cx {
            pool: &self.state.pool,
            config: &self.state.config,
            settings: &settings,
            i18n: &self.state.i18n,
        };
        let types: Option<Vec<String>> = types.map(|t| t.iter().map(|t| t.to_string()).collect());
        let allowed = Allowed {
            images,
            documents: types.is_some(),
            attachment_types: types.as_deref(),
        };
        let mut skips = Vec::new();
        let encoded = encode(&cx, ids, max_pixels, allowed, &mut skips)
            .await
            .unwrap();
        (encoded.into_iter().map(|(_, e)| e).collect(), skips)
    }

    async fn image(&self, ids: &[i64], max_pixels: i64) -> (Vec<EncodedUpload>, Vec<UploadSkip>) {
        self.encode(ids, max_pixels, true, None).await
    }
}

#[tokio::test]
async fn images_are_sent_as_jpeg_or_png_within_the_pixels() {
    let site = site("images").await;
    let one = Some((1, 1));
    let gif = include_bytes!("fixtures/ai_uploads/1x1.gif").as_slice();
    let webp = include_bytes!("fixtures/ai_uploads/1x1.webp").as_slice();
    let jpg = include_bytes!("fixtures/ai_uploads/1x1.jpg").as_slice();
    let large = include_bytes!("fixtures/ai_uploads/100x100.jpg").as_slice();
    let ids = [
        site.upload("1x1.gif", Some(gif), one).await,
        site.upload("1x1.webp", Some(webp), one).await,
        site.upload("1x1.JPG", Some(jpg), one).await,
    ];
    let (encoded, skips) = site.image(&ids, MAX_PIXELS).await;
    assert_eq!(skips, []);
    let types: Vec<&str> = encoded.iter().map(|e| e.mime_type.as_str()).collect();
    assert_eq!(types, ["image/png", "image/png", "image/jpeg"]);
    assert!(encoded.iter().all(|e| e.kind == UploadKind::Image));
    for png in &encoded[..2] {
        let bytes = BASE64_STANDARD.decode(&png.base64).unwrap();
        assert!(bytes.starts_with(b"\x89PNG"));
    }
    // Rails makes a "jpeg" of a "jpg", so only one named that goes as it is.
    let bytes = BASE64_STANDARD.decode(&encoded[2].base64).unwrap();
    assert!(bytes.starts_with(&[0xff, 0xd8]));
    let id = site.upload("1x1.jpeg", Some(jpg), one).await;
    let (encoded, _) = site.image(&[id], MAX_PIXELS).await;
    assert_eq!(BASE64_STANDARD.decode(&encoded[0].base64).unwrap(), jpg);

    let id = site
        .upload("100x100.jpg", Some(large), Some((100, 100)))
        .await;
    let (encoded, _) = site.image(&[id], 2_500).await;
    assert_eq!(encoded[0].mime_type, "image/jpeg");
    let sizes: Vec<(i32, i32)> =
        sqlx::query_as("SELECT width, height FROM optimized_images WHERE upload_id = $1")
            .bind(id)
            .fetch_all(&site.db.pool)
            .await
            .unwrap();
    assert_eq!(sizes, [(50, 50)]);
}

#[tokio::test]
async fn what_cannot_be_sent_is_skipped_and_recorded() {
    let site = site("skips").await;
    let jxl = site.upload("avatar.jxl", None, Some((1, 1))).await;
    let (encoded, skips) = site.encode(&[jxl], MAX_PIXELS, true, Some(&["pdf"])).await;
    assert_eq!(encoded, []);
    assert_eq!(skips.len(), 1);
    assert_eq!(
        (skips[0].upload_id, skips[0].filename.as_str()),
        (jxl, "avatar.jxl")
    );
    assert!(skips[0].message.contains("unsupported image format"));

    let unknown = site.upload("avatar.png", None, Some((0, 1))).await;
    let gone = site.upload("gone.png", None, Some((1, 1))).await;
    let broken = site
        .upload("bad.webp", Some(b"no image"), Some((1, 1)))
        .await;
    let messages =
        |skips: Vec<UploadSkip>| -> Vec<String> { skips.into_iter().map(|s| s.message).collect() };
    let (encoded, skips) = site
        .image(&[unknown, gone, broken, broken + 1], MAX_PIXELS)
        .await;
    assert_eq!(encoded, []);
    assert_eq!(
        messages(skips),
        [
            "image dimensions are unknown",
            "file is not available in the store",
            "could not be converted to png",
        ]
    );

    let pdf = site
        .upload("report.pdf", Some(b"%PDF raw bytes"), None)
        .await;
    let (_, skips) = site.encode(&[pdf], MAX_PIXELS, true, Some(&["docx"])).await;
    assert_eq!(
        messages(skips),
        ["pdf attachments are not accepted by this model"]
    );
}

#[tokio::test]
async fn documents_are_sent_as_their_text() {
    let site = site("documents").await;
    let ids = [
        site.upload("notes.txt", Some("plain café".as_bytes()), None)
            .await,
        site.upload("guide.md", Some(b"# Heading\n\nbody"), None)
            .await,
        site.upload("data.csv", Some(b"name,value\nAlice,1"), None)
            .await,
        site.upload(
            "page.html",
            Some(b"<html><body><h1>Heading</h1></body></html>"),
            None,
        )
        .await,
        site.upload(
            "a.rtf",
            Some(b"{\\rtf1\\ansi RTF {\\b document}\\par text}"),
            None,
        )
        .await,
        site.upload("blank.txt", Some(b"  \n\n"), None).await,
        site.upload("broken.docx", Some(b"no zip"), None).await,
        site.upload("sample.pdf", Some(b"%PDF raw bytes"), None)
            .await,
    ];
    let types = ["text", "markdown", "csv", "html", "rtf", "docx", "pdf"];
    let (encoded, skips) = site.encode(&ids, MAX_PIXELS, false, Some(&types)).await;
    let texts: Vec<Option<&str>> = encoded.iter().map(|e| e.text.as_deref()).collect();
    assert_eq!(
        texts,
        [
            Some("Uploaded document: notes.txt (11 Bytes)\n\nplain café"),
            Some("Uploaded document: guide.md (15 Bytes)\n\n# Heading\n\nbody"),
            Some("Uploaded document: data.csv (18 Bytes)\n\nname,value\nAlice,1"),
            Some("Uploaded document: page.html (42 Bytes)\n\n# Heading"),
            Some("Uploaded document: a.rtf (39 Bytes)\n\nRTF document\ntext"),
            None,
        ]
    );
    assert!(encoded.iter().all(|e| e.kind == UploadKind::Document));
    // A PDF goes as it is.
    assert_eq!(encoded[5].mime_type, "application/pdf");
    assert_eq!(
        BASE64_STANDARD.decode(&encoded[5].base64).unwrap(),
        b"%PDF raw bytes"
    );
    let skipped: Vec<i64> = skips.iter().map(|s| s.upload_id).collect();
    assert_eq!(skipped, [ids[5], ids[6]]);
    assert_eq!(skips[0].message, "TXT converter returned blank output");
}

/// Anthropic on loopback, and the bodies it was sent.
async fn anthropic() -> (String, Arc<Mutex<Vec<Value>>>) {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let bodies = seen.clone();
    let app = axum::Router::new().fallback(axum::routing::any(
        move |axum::Json(body): axum::Json<Value>| async move {
            bodies.lock().unwrap().push(body);
            axum::Json(json!({
                "id": "msg_1", "type": "message", "role": "assistant", "model": "claude",
                "content": [{ "type": "text", "text": "done" }],
                "usage": { "input_tokens": 1, "output_tokens": 1 },
            }))
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

#[tokio::test]
async fn a_completion_reads_its_prompts_uploads_and_tells_of_the_skipped() {
    let site = site("completion").await;
    let (url, seen) = anthropic().await;
    sqlx::query(
        "INSERT INTO llm_models (id, display_name, name, provider, tokenizer, max_prompt_tokens, \
         url, api_key, vision_enabled, allowed_attachment_types, created_at, updated_at) \
         VALUES (930, 'c', 'claude-3-opus', 'anthropic', 'DiscourseAi::Tokenizer::AnthropicTokenizer', \
         200000, $1, 'k', TRUE, '{txt}', now(), now())",
    )
    .bind(url)
    .execute(&site.db.pool)
    .await
    .unwrap();
    let mut conn = site.db.pool.acquire().await.unwrap();
    let model = LlmModel::find(&mut conn, 930).await.unwrap().unwrap();
    drop(conn);
    let jpg = include_bytes!("fixtures/ai_uploads/1x1.jpg").as_slice();
    let shown = site.upload("1x1.jpeg", Some(jpg), Some((1, 1))).await;
    let notes = site.upload("notes.txt", Some(b"plain"), None).await;
    let skipped = site.upload("avatar.jxl", None, Some((1, 1))).await;
    let mut prompt = Prompt::new(
        Some("system"),
        vec![Message::new(
            MessageType::User,
            Content::Parts(vec![
                Part::Text("look".into()),
                Part::Upload(shown),
                Part::Upload(notes),
                Part::Upload(skipped),
            ]),
        )],
    );
    prompt.topic_id = Some(12);
    prompt.post_id = Some(34);
    let settings = site.settings().await;
    let cx = Cx {
        pool: &site.state.pool,
        config: &site.state.config,
        settings: &settings,
        i18n: &site.state.i18n,
    };
    let context = ExecutionContext::default();
    let opts = GenerateOptions {
        execution_context: Some(&context),
        feature_context: Some(json!({ "tool": "x" })),
        ..Default::default()
    };
    let llm = Llm::proxy(&model, RailsEnv::Development).unwrap();
    let output = llm.generate(&cx, &prompt, &opts, None).await.unwrap();
    assert_eq!(output.unwrap().text(), "done");
    let sent = seen.lock().unwrap()[0]["messages"][0]["content"].to_string();
    assert!(sent.contains(&BASE64_STANDARD.encode(jpg)), "{sent}");
    assert!(sent.contains("Uploaded document: notes.txt"), "{sent}");
    let ids: Vec<i64> = context.upload_skips().iter().map(|s| s.upload_id).collect();
    assert_eq!(ids, [skipped]);
    let logged: (Option<i32>, Option<i32>, Option<Value>) =
        sqlx::query_as("SELECT topic_id, post_id, feature_context FROM ai_api_audit_logs")
            .fetch_one(&site.db.pool)
            .await
            .unwrap();
    assert_eq!(logged, (Some(12), Some(34), Some(json!({ "tool": "x" }))));
}
