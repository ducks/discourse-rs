//! `Llm#prompt_capacity` (llm.rb): what a prompt weighs as its provider
//! will read it, untrimmed, against what the model has room for once its
//! answer is reserved. Estimates err on the side of too much.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use serde_json::{Map, Value, json};

use super::context_preparation::ContextError;
use super::dialects::{Dialect, DialectKind, Translated, Uploads};
use super::prompt::{
    Content, EncodedUpload, Message, MessageType, Part, Prompt, UploadKind, rails_json,
};
use super::work_budget::Ceilings;
use super::{Cx, EndpointKind, Llm, endpoints, upload_encoder};
use crate::AppError;
use crate::plugins::ai::tokenizer::Tokenizer;

/// What a page of a PDF takes besides its text: it is sent as an image too.
const PDF_PAGE_TOKENS: i64 = 4096;
const PDF_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capacity {
    /// The prompt's tokens.
    pub size: i64,
    /// Those it may have.
    pub room: i64,
    /// Those kept for the answer.
    pub output: i64,
}

/// A model asked again and again how a prompt fits, as one is cut down.
pub struct Measure<'a> {
    pub llm: &'a Llm<'a>,
    pub tokenizer: Tokenizer,
    pub custom: endpoints::CustomParams,
    api_key: Option<String>,
    pub response_format: Option<Value>,
    pub ceilings: Ceilings,
    strict: bool,
    /// The uploads read so far; None for one that cannot be sent.
    uploads: tokio::sync::Mutex<HashMap<i64, Option<EncodedUpload>>>,
    sha1s: Mutex<HashMap<i64, String>>,
    pages: Mutex<HashMap<String, i64>>,
}

impl<'a> Measure<'a> {
    pub async fn new(cx: &Cx<'_>, llm: &'a Llm<'a>) -> Result<Measure<'a>, AppError> {
        let (custom, api_key) = llm.credentials(cx).await?;
        Ok(Measure {
            llm,
            tokenizer: Tokenizer::for_class(&llm.model.tokenizer, &cx.config.ai_tokenizers_dir)?,
            custom,
            api_key,
            response_format: None,
            ceilings: Ceilings::default(),
            strict: cx.settings.get("ai_strict_token_counting")?.truthy(),
            uploads: tokio::sync::Mutex::default(),
            sha1s: Mutex::default(),
            pages: Mutex::default(),
        })
    }

    /// `max_prompt_tokens.to_i`
    pub fn window(&self) -> i64 {
        i64::from(self.llm.model.max_prompt_tokens.unwrap_or(0))
    }

    /// `prompt_capacity(prompt, **options)`
    pub async fn capacity(&self, cx: &Cx<'_>, prompt: &Prompt) -> Result<Capacity, AppError> {
        if self.window() <= 0 {
            return Ok(Capacity {
                size: 0,
                room: 0,
                output: 0,
            });
        }
        let mut params = endpoints::Params::new();
        if let Some(max) = self.ceilings.max_tokens {
            params.insert("max_tokens".into(), json!(max));
        }
        if let Some(effort) = &self.ceilings.thinking_effort {
            params.insert("thinking_effort".into(), json!(effort));
        }
        params.insert(
            "max_tokens_is_total".into(),
            json!(self.ceilings.max_tokens_is_total),
        );
        if self.llm.endpoint != EndpointKind::Fake {
            let (mut converse, mut provider) = self
                .llm
                .gateway(
                    cx,
                    &self.custom,
                    self.api_key.clone(),
                    self.tokenizer,
                    false,
                )
                .await?;
            if let Some(c) = converse.as_mut() {
                params = endpoints::Provider::prepare_model_params(c, &params);
            }
            if let Some(p) = provider.as_mut() {
                params = p.prepare_model_params(&params);
            }
        }
        let model = self.llm.model;
        let output = params
            .get("reserved_output_tokens")
            .and_then(Value::as_i64)
            .or(self.ceilings.max_tokens)
            .or_else(|| model.max_output_tokens.map(i64::from))
            .unwrap_or(2500);
        let mut measured = prompt.clone();
        measured.skip_trim = true;
        let uploads = self.sendable(cx, prompt).await?;
        let dialect = Dialect {
            kind: self.llm.dialect,
            prompt: &measured,
            model,
            uploads: &uploads,
            opts: &params,
            tokenizer: self.tokenizer,
            strict: self.strict,
            disable_native_tools: self.custom.truthy("disable_native_tools"),
            enable_native_tool: self.custom.truthy("enable_native_tool"),
            disable_system_prompt: self.custom.truthy("disable_system_prompt"),
        };
        let mut payload = Map::new();
        payload.insert(
            "messages".into(),
            translated_json(self.llm.dialect, dialect.translate()?),
        );
        payload.insert("tools".into(), dialect.listed_tools());
        payload.insert("native_tools".into(), json!(dialect.native_tools()));
        if let Some(format) = &self.response_format {
            payload.insert("response_format".into(), format.clone());
        }
        let mut attachments = 0;
        for upload in self.attached(cx, prompt).await? {
            attachments += self.attachment_tokens(prompt, &upload).await?;
        }
        let text = rails_json(&without_blobs(Value::Object(payload), false, ""));
        let room = dialect.max_prompt_tokens().min(self.window() - output);
        Ok(Capacity {
            size: self.tokenizer.size(&text) as i64 + attachments,
            room: (room - 128).max(0),
            output,
        })
    }

    /// Whether these messages, under the prompt's tools, fit.
    pub async fn fits(
        &self,
        cx: &Cx<'_>,
        prompt: &Prompt,
        messages: Vec<Message>,
    ) -> Result<bool, AppError> {
        let capacity = self.capacity(cx, &prompt.with_messages(messages)).await?;
        Ok(capacity.size <= capacity.room)
    }

    /// `prompt.encode_upload(id, allow_images: true, allow_documents: true)`
    pub async fn upload(
        &self,
        cx: &Cx<'_>,
        prompt: &Prompt,
        id: i64,
    ) -> Result<Option<EncodedUpload>, AppError> {
        let mut read = self.uploads.lock().await;
        if let Some(upload) = read.get(&id) {
            return Ok(upload.clone());
        }
        let mut one = prompt.with_messages(vec![Message::new(
            MessageType::User,
            Content::Parts(vec![Part::Upload(id)]),
        )]);
        one.max_pixels = prompt.max_pixels;
        let mut skips = Vec::new();
        let mut found =
            upload_encoder::for_prompt(cx, &one, true, self.llm.model, &mut skips).await?;
        self.sha1s
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(found.sha1s);
        let upload = found.encoded.remove(&id);
        read.insert(id, upload.clone());
        Ok(upload)
    }

    /// The prompt's uploads the model is sent: images only when it sees.
    async fn sendable(&self, cx: &Cx<'_>, prompt: &Prompt) -> Result<Uploads, AppError> {
        let images = self.llm.model.native_vision() || self.llm.dialect == DialectKind::Ollama;
        let mut uploads = Uploads::default();
        for part in parts(prompt) {
            if let Part::Upload(id) = part
                && let Some(upload) = self.upload(cx, prompt, *id).await?
                && (images || upload.kind != UploadKind::Image)
            {
                uploads.encoded.insert(*id, upload);
            }
        }
        uploads.sha1s = self
            .sha1s
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(uploads)
    }

    /// `encoded_uploads` of every message, images whatever the model sees.
    async fn attached(&self, cx: &Cx<'_>, prompt: &Prompt) -> Result<Vec<EncodedUpload>, AppError> {
        let mut out = Vec::new();
        for part in parts(prompt) {
            match part {
                Part::Encoded(upload) => out.push(upload.clone()),
                Part::Upload(id) => out.extend(self.upload(cx, prompt, *id).await?),
                Part::Text(_) => {}
            }
        }
        Ok(out)
    }

    async fn attachment_tokens(
        &self,
        prompt: &Prompt,
        upload: &EncodedUpload,
    ) -> Result<i64, AppError> {
        let text = upload.text.as_deref().unwrap_or_default();
        match upload.kind {
            UploadKind::Image => Ok(image_tokens(
                &self.llm.model.provider,
                upload,
                prompt.max_pixels,
            )),
            // A document sent as text was counted with the messages.
            UploadKind::Document if !crate::ruby::is_blank(text) => Ok(0),
            UploadKind::Document => {
                if matches!(
                    self.llm.dialect,
                    DialectKind::Converse | DialectKind::Command
                ) {
                    return Err(ContextError::new("unsupported_document_provider").into());
                }
                self.document_tokens(upload).await
            }
        }
    }

    /// `document_capacity_tokens(upload)`
    async fn document_tokens(&self, upload: &EncodedUpload) -> Result<i64, AppError> {
        if upload.mime_type != "application/pdf" {
            return Err(ContextError::new("unsupported_document_type").into());
        }
        let known = |pages: &Mutex<HashMap<String, i64>>| {
            let pages = pages.lock().unwrap_or_else(PoisonError::into_inner);
            pages.get(&upload.base64).copied()
        };
        if let Some(tokens) = known(&self.pages) {
            return Ok(tokens);
        }
        let invalid = || ContextError::new("invalid_document");
        let bytes = BASE64_STANDARD
            .decode(&upload.base64)
            .map_err(|_| invalid())?;
        if bytes.len() > upload_encoder::MAX_RAW_DOCUMENT_BYTES {
            return Err(ContextError::new("document_size_limit").into());
        }
        // A reader that panics on a broken file fails it, as one that does
        // not end in time.
        let read = tokio::task::spawn_blocking(move || pdf_pages(&bytes));
        let pages = match tokio::time::timeout(PDF_TIMEOUT, read).await {
            Ok(Ok(Some(pages))) => pages,
            _ => return Err(invalid().into()),
        };
        let tokens = pages
            .iter()
            .map(|text| self.tokenizer.size(text) as i64 + PDF_PAGE_TOKENS)
            .sum();
        self.pages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(upload.base64.clone(), tokens);
        Ok(tokens)
    }
}

fn parts(prompt: &Prompt) -> impl Iterator<Item = &Part> {
    prompt.messages.iter().flat_map(|m| match &m.content {
        Content::Parts(parts) => parts.as_slice(),
        Content::Text(_) => &[],
    })
}

/// Each page's text, blank where it cannot be read.
fn pdf_pages(bytes: &[u8]) -> Option<Vec<String>> {
    let document = lopdf::Document::load_mem(bytes).ok()?;
    let pages = document.get_pages();
    Some(
        pages
            .keys()
            .map(|page| {
                // lopdf ends each page with a newline, pdf-reader does not.
                let text = document.extract_text(&[*page]).unwrap_or_default();
                text.trim_end().to_string()
            })
            .collect(),
    )
}

/// `image_capacity_tokens(upload, max_pixels)`
fn image_tokens(provider: &str, upload: &EncodedUpload, max_pixels: i64) -> i64 {
    let size = BASE64_STANDARD
        .decode(&upload.base64)
        .ok()
        .and_then(|bytes| crate::images::info(&bytes))
        .map(|info| (f64::from(info.width), f64::from(info.height)));
    let pixels = size.map_or(max_pixels as f64, |(w, h)| w * h);
    let per = |n: f64| (pixels / n).ceil() as i64;
    match provider {
        "anthropic" | "aws_bedrock" | "aws_bedrock_converse" => per(750.0) + 128,
        "open_ai" | "azure" => {
            let (w, h) = size.unwrap_or((pixels.sqrt(), pixels.sqrt()));
            let scale = 1.0_f64.min(2048.0 / w.max(h)).min(768.0 / w.min(h));
            let tiles = (w * scale / 512.0).ceil() * (h * scale / 512.0).ceil();
            (per(256.0) + 256).max(85 + 170 * tiles as i64)
        }
        "google" | "google_vertex_ai" | "gemini_interactions" => {
            let tiles = size.map_or(1.0, |(w, h)| (w / 768.0).ceil() * (h / 768.0).ceil());
            (per(256.0) + 256).max(tiles as i64 * 258 + 256)
        }
        _ => 8192 * per(1_048_576.0).max(1),
    }
}

/// `dialect.translate.as_json`
fn translated_json(kind: DialectKind, translated: Translated) -> Value {
    match translated {
        Translated::Messages(messages) => Value::Array(messages),
        Translated::Claude(p) => json!({
            "system_prompt": p.system_prompt,
            "messages": p.messages,
            "tools": p.tools,
            "tool_choice": p.tool_choice.map(|choice| match choice {
                super::prompt::ToolChoice::None => "none".to_string(),
                super::prompt::ToolChoice::Tool(name) => name,
            }),
        }),
        Translated::Gemini {
            messages,
            system_instruction,
        } => json!({ "messages": messages, "system_instruction": system_instruction }),
        Translated::Command(prompt) => Value::Object(prompt),
        Translated::Bedrock {
            system,
            messages,
            tool_config,
        } if kind == DialectKind::Nova => json!({
            "system": system, "messages": messages, "inference_config": null,
            "tool_config": tool_config,
        }),
        Translated::Bedrock {
            system,
            messages,
            tool_config,
        } => json!({ "system": system, "messages": messages, "tool_config": tool_config }),
        Translated::Interactions {
            input,
            system_instruction,
        } => json!({ "input": input, "system_instruction": system_instruction }),
    }
}

/// `capacity_payload(value)`: files as a word, since they are counted by
/// what they show and not by their base64.
fn without_blobs(value: Value, image_source: bool, parent: &str) -> Value {
    let blob = || json!("[binary upload]");
    match value {
        Value::Array(items) => items
            .into_iter()
            .map(|v| without_blobs(v, false, ""))
            .collect(),
        Value::Object(fields) => {
            let text = |key: &str| fields.get(key).and_then(Value::as_str).unwrap_or_default();
            let attachment = matches!(text("kind"), "image" | "document")
                || text("type") == "base64"
                || ["mimeType", "mime_type", "media_type"]
                    .iter()
                    .any(|k| fields.contains_key(*k));
            let formatted = fields
                .get("format")
                .is_some_and(|f| !matches!(f, Value::Null | Value::Bool(false)))
                && fields.get("source").is_some_and(Value::is_object);
            let input_image = text("type") == "input_image";
            let named = fields.contains_key("filename");
            let user = text("role") == "user";
            fields
                .into_iter()
                .map(|(key, part)| {
                    let is_blob = part.as_str().is_some_and(|s| {
                        attachment && matches!(key.as_str(), "data" | "base64")
                            || image_source && key == "bytes"
                            || matches!(key.as_str(), "url" | "image_url" | "file_data")
                                && (s.starts_with("data:image/")
                                    || s.starts_with("data:application/pdf"))
                                && s.contains(";base64,")
                                && (parent == "image_url"
                                    || key == "image_url" && input_image
                                    || named)
                    });
                    let part = match part {
                        _ if is_blob => blob(),
                        Value::Array(items) if key == "images" && user => {
                            items.iter().map(|_| blob()).collect()
                        }
                        part => {
                            let source = formatted && key == "source";
                            without_blobs(part, source, &key)
                        }
                    };
                    (key, part)
                })
                .collect()
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_are_taken_out_of_the_payload() {
        let given = json!({
            "messages": [
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" },
                { "type": "input_file", "filename": "a.pdf",
                  "file_data": "data:application/pdf;base64,AAAA" },
                { "source": { "type": "base64", "data": "AAAA", "media_type": "image/png" } },
                { "format": "png", "source": { "bytes": "AAAA" } },
                { "role": "user", "images": ["AAAA", "BBBB"] },
                // Not files, whatever they look like.
                { "text": "data:image/png;base64,AAAA", "url": "data:image/png;base64,AAAA" },
                { "data": "kept", "bytes": "kept" },
            ]
        });
        let out = without_blobs(given, false, "").to_string();
        assert_eq!(out.matches("[binary upload]").count(), 7, "{out}");
        assert_eq!(out.matches("AAAA").count(), 2, "{out}");
        assert_eq!(out.matches("kept").count(), 2, "{out}");
    }

    #[test]
    fn an_image_costs_what_its_provider_charges() {
        let bytes = include_bytes!("../../../../tests/fixtures/ai_uploads/100x100.jpg");
        let image = EncodedUpload {
            kind: UploadKind::Image,
            mime_type: "image/jpeg".into(),
            base64: BASE64_STANDARD.encode(bytes),
            filename: None,
            text: None,
        };
        assert_eq!(image_tokens("anthropic", &image, 1), 14 + 128);
        assert_eq!(image_tokens("open_ai", &image, 1), 40 + 256);
        assert_eq!(image_tokens("google", &image, 1), 258 + 256);
        assert_eq!(image_tokens("ollama", &image, 1), 8192);
        let broken = EncodedUpload {
            base64: "AAAA".into(),
            ..image
        };
        assert_eq!(image_tokens("anthropic", &broken, 750), 1 + 128);
    }
}
