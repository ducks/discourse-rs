//! `UploadEncoder` and `DocumentEncoder` (lib/completions): a prompt's
//! uploads read from the store and made what a provider takes, an image
//! within the prompt's `max_pixels` as a JPEG or PNG, a document as its
//! text (or a PDF as it is). What cannot be sent is skipped, and the skip
//! recorded for whoever asked.

use base64::Engine;
use base64::prelude::BASE64_STANDARD;

use super::Cx;
use super::dialects::Uploads;
use super::document_text::{
    self, ConvertError, DOCUMENT_TEXT_BUDGET, converts, first_chars, force_utf8,
};
use super::prompt::{Content, EncodedUpload, Part, Prompt, UploadKind};
use super::uploads::attachment_type_for;
use crate::AppError;
use crate::file_store::{self, FileStore};
use crate::optimized_images::{self, Upload};
use crate::plugins::ai::llm_model::LlmModel;
use crate::uploads::{human_size, is_supported_image};

/// `MAX_IMAGE_RESPONSE_BYTES`: room for a 10 MiB image encoded as Base64
/// plus the provider's JSON envelope.
pub const MAX_IMAGE_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const SUPPORTED_IMAGE_EXTENSIONS: [&str; 5] = ["jpg", "jpeg", "png", "gif", "webp"];
const MAX_TEXT_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_RAW_DOCUMENT_BYTES: usize = 10 * 1024 * 1024;

/// An upload that was left out of a prompt, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadSkip {
    pub upload_id: i64,
    pub filename: String,
    pub message: String,
}

/// `UploadEncoding#record_skip`: an upload's first skip.
pub fn record_skip(skips: &mut Vec<UploadSkip>, upload_id: i64, filename: &str, message: &str) {
    if skips.iter().any(|s| s.upload_id == upload_id) {
        return;
    }
    skips.push(UploadSkip {
        upload_id,
        filename: filename.to_string(),
        message: message.to_string(),
    });
}

/// What of the uploads a model takes (`allowed_kinds:` and
/// `allowed_attachment_types:`).
#[derive(Debug, Clone, Copy)]
pub struct Allowed<'a> {
    pub images: bool,
    pub documents: bool,
    /// None takes any type.
    pub attachment_types: Option<&'a [String]>,
}

/// `supported_image_upload?`: one the encoder can send as an image.
pub fn supported_image(extension: Option<&str>) -> bool {
    extension.is_some_and(|e| SUPPORTED_IMAGE_EXTENSIONS.contains(&e.to_lowercase().as_str()))
}

/// `UploadEncoder.image?`: an image of any format.
pub fn image(extension: Option<&str>, original_filename: &str) -> bool {
    let extension = extension
        .unwrap_or("")
        .trim_start_matches('.')
        .to_lowercase();
    if is_supported_image(&format!("x.{extension}")) {
        return true;
    }
    let filename = if file_store::extname(original_filename).is_empty() && !extension.is_empty() {
        format!("upload.{extension}")
    } else {
        original_filename.to_string()
    };
    file_store::mime_type(&filename).is_some_and(|m| m.starts_with("image/"))
}

struct Encoder<'a, 'b> {
    cx: &'a Cx<'a>,
    store: FileStore,
    skips: &'b mut Vec<UploadSkip>,
}

/// `UploadEncoder.encode`: the uploads that can be sent, by id, in order.
pub async fn encode(
    cx: &Cx<'_>,
    upload_ids: &[i64],
    max_pixels: i64,
    allowed: Allowed<'_>,
    skips: &mut Vec<UploadSkip>,
) -> Result<Vec<(i64, EncodedUpload)>, AppError> {
    let types = allowed
        .attachment_types
        .map(LlmModel::normalize_attachment_types);
    let mut encoder = Encoder {
        cx,
        store: FileStore::for_site(cx.config, cx.settings)?,
        skips,
    };
    let mut out = Vec::new();
    for id in upload_ids {
        let Some(upload) = find(cx, *id).await? else {
            continue;
        };
        let encoded = encoder
            .encode(&upload, max_pixels, allowed, types.as_deref())
            .await?;
        out.extend(encoded.map(|e| (*id, e)));
    }
    Ok(out)
}

async fn find(cx: &Cx<'_>, id: i64) -> Result<Option<Upload>, AppError> {
    let Ok(id) = i32::try_from(id) else {
        return Ok(None);
    };
    let mut conn = cx.pool.acquire().await?;
    Ok(Upload::find(&mut conn, id).await?)
}

/// The uploads a prompt names, read for a dialect: Rails' dialects each ask
/// as they come to one, always for the documents, and for the images when
/// the model sees them.
pub async fn for_prompt(
    cx: &Cx<'_>,
    prompt: &Prompt,
    images: bool,
    model: &LlmModel,
    skips: &mut Vec<UploadSkip>,
) -> Result<Uploads, AppError> {
    let mut ids: Vec<i64> = Vec::new();
    for message in &prompt.messages {
        if let Content::Parts(parts) = &message.content {
            for part in parts {
                if let Part::Upload(id) = part
                    && !ids.contains(id)
                {
                    ids.push(*id);
                }
            }
        }
    }
    let mut uploads = Uploads::default();
    if ids.is_empty() {
        return Ok(uploads);
    }
    let allowed = Allowed {
        images,
        documents: true,
        attachment_types: Some(&model.allowed_attachment_types),
    };
    uploads.encoded = encode(cx, &ids, prompt.max_pixels, allowed, skips)
        .await?
        .into_iter()
        .collect();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, sha1 FROM uploads WHERE id = ANY($1) AND sha1 IS NOT NULL")
            .bind(&ids)
            .fetch_all(cx.pool)
            .await?;
    uploads.sha1s = rows.into_iter().map(|(id, s)| (i64::from(id), s)).collect();
    Ok(uploads)
}

impl Encoder<'_, '_> {
    fn skip(&mut self, upload: &Upload, message: &str) {
        record_skip(
            self.skips,
            i64::from(upload.id),
            &upload.original_filename,
            message,
        );
    }

    fn skip_image(&mut self, upload: &Upload, message: &str) {
        self.skip(upload, message);
        tracing::warn!(
            upload_id = upload.id,
            filename = %upload.original_filename,
            "Discourse AI: Skipping image upload: {message}"
        );
    }

    async fn encode(
        &mut self,
        upload: &Upload,
        max_pixels: i64,
        allowed: Allowed<'_>,
        types: Option<&[String]>,
    ) -> Result<Option<EncodedUpload>, AppError> {
        if supported_image(upload.extension.as_deref()) {
            if !allowed.images {
                return Ok(None);
            }
            return self.encode_image(upload, max_pixels).await;
        }
        if image(upload.extension.as_deref(), &upload.original_filename) {
            self.skip_image(
                upload,
                &format!(
                    "unsupported image format, supported formats are: {}",
                    SUPPORTED_IMAGE_EXTENSIONS.join(", ")
                ),
            );
            return Ok(None);
        }
        if !allowed.documents {
            return Ok(None);
        }
        let mime =
            file_store::mime_type(&upload.original_filename).unwrap_or("application/octet-stream");
        let kind = attachment_type_for(upload.extension.as_deref().unwrap_or(""), mime);
        if types.is_some_and(|t| !t.contains(&kind)) {
            self.skip(
                upload,
                &format!("{kind} attachments are not accepted by this model"),
            );
            return Ok(None);
        }
        self.encode_document(upload, mime, &kind).await
    }

    /// `fetch_path`'s file, None when the store does not have it.
    async fn read(&self, upload: &Upload, url: &str) -> Option<Vec<u8>> {
        match self.store.read(url).await {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(upload_id = upload.id, "could not read an upload: {e}");
                None
            }
        }
    }

    async fn encode_image(
        &mut self,
        upload: &Upload,
        max_pixels: i64,
    ) -> Result<Option<EncodedUpload>, AppError> {
        let (width, height) = (upload.width.unwrap_or(0), upload.height.unwrap_or(0));
        if width == 0 || height == 0 {
            self.skip_image(upload, "image dimensions are unknown");
            return Ok(None);
        }
        let extension = upload.extension.as_deref().unwrap_or("").to_lowercase();
        let format = if matches!(extension.as_str(), "jpg" | "jpeg") {
            "jpeg"
        } else {
            "png"
        };
        let pixels = i64::from(width) * i64::from(height);
        let size = if pixels > max_pixels {
            let ratio = (max_pixels as f64 / pixels as f64).sqrt();
            Some((
                (ratio * f64::from(width)) as i32,
                (ratio * f64::from(height)) as i32,
            ))
        } else {
            (extension != format).then_some((width, height))
        };
        let url = match size {
            None => upload.url.clone(),
            Some((w, h)) => {
                let mut conn = self.cx.pool.acquire().await?;
                let optimized = optimized_images::create_in_format(
                    &mut conn,
                    self.cx.settings,
                    &self.store,
                    upload,
                    w,
                    h,
                    format,
                )
                .await?;
                let Some(optimized) = optimized else {
                    self.skip_image(upload, &format!("could not be converted to {format}"));
                    return Ok(None);
                };
                optimized.url
            }
        };
        let Some(bytes) = self.read(upload, &url).await else {
            self.skip_image(upload, "file is not available in the store");
            return Ok(None);
        };
        Ok(Some(EncodedUpload {
            kind: UploadKind::Image,
            mime_type: format!("image/{format}"),
            base64: BASE64_STANDARD.encode(bytes),
            filename: Some(upload.original_filename.clone()),
            text: None,
        }))
    }

    async fn encode_document(
        &mut self,
        upload: &Upload,
        mime: &str,
        kind: &str,
    ) -> Result<Option<EncodedUpload>, AppError> {
        let Some(bytes) = self.read(upload, &upload.url).await else {
            self.skip_document(upload, kind, "file is not available in the store");
            return Ok(None);
        };
        let size = bytes.len();
        let raw = if kind == "pdf" {
            Some(bytes.clone())
        } else {
            None
        };
        let text = match kind {
            "csv" | "md" | "txt" => Some(Ok(Some(plain_text(bytes)))),
            kind if converts(kind) => {
                let schemes = self.cx.settings.get("allowed_href_schemes")?.to_s();
                Some(document_text::convert(kind, bytes, schemes).await)
            }
            _ => None,
        };
        match text {
            None => {}
            Some(Ok(text)) => {
                let text = force_utf8(text.unwrap_or_default().as_bytes());
                let text = crate::ruby::strip(&text);
                if !crate::ruby::is_blank(text) {
                    return Ok(Some(text_payload(upload, size, text)));
                }
                self.conversion_failed(
                    upload,
                    kind,
                    &format!("{} converter returned blank output", kind.to_uppercase()),
                );
            }
            Some(Err(ConvertError(message))) => self.conversion_failed(upload, kind, &message),
        }
        let Some(raw) = raw else {
            self.skip_document(
                upload,
                kind,
                "raw upload is not supported for this attachment type; it must be converted to text",
            );
            return Ok(None);
        };
        if size > MAX_RAW_DOCUMENT_BYTES {
            self.skip_document(
                upload,
                kind,
                &format!(
                    "raw upload size {} exceeds the {} limit",
                    human_size(size as i64),
                    human_size(MAX_RAW_DOCUMENT_BYTES as i64)
                ),
            );
            return Ok(None);
        }
        Ok(Some(EncodedUpload {
            kind: UploadKind::Document,
            mime_type: mime.to_string(),
            base64: BASE64_STANDARD.encode(raw),
            filename: Some(upload.original_filename.clone()),
            text: None,
        }))
    }

    fn conversion_failed(&mut self, upload: &Upload, kind: &str, message: &str) {
        self.skip(upload, message);
        tracing::warn!(
            upload_id = upload.id,
            filename = %upload.original_filename,
            "Discourse AI: Failed to convert .{kind} upload to text: {message}"
        );
    }

    fn skip_document(&mut self, upload: &Upload, kind: &str, message: &str) {
        self.skip(upload, message);
        tracing::warn!(
            upload_id = upload.id,
            filename = %upload.original_filename,
            "Discourse AI: Skipping .{kind} upload: {message}"
        );
    }
}

/// `read_utf8_text_file`
fn plain_text(mut bytes: Vec<u8>) -> String {
    let truncated = bytes.len() > MAX_TEXT_FILE_BYTES;
    bytes.truncate(MAX_TEXT_FILE_BYTES);
    let mut text = force_utf8(&bytes);
    if truncated {
        text.push_str(&format!(
            "\n\n[Document text truncated after {}.]",
            human_size(MAX_TEXT_FILE_BYTES as i64)
        ));
    }
    text
}

/// `text_document_payload`
fn text_payload(upload: &Upload, size: usize, text: &str) -> EncodedUpload {
    let filename = if crate::ruby::is_blank(&upload.original_filename) {
        "document"
    } else {
        &upload.original_filename
    };
    let filesize = if upload.filesize > 0 {
        upload.filesize
    } else {
        size as i64
    };
    let mut out = format!(
        "Uploaded document: {filename} ({})\n\n",
        human_size(filesize)
    );
    let kept = first_chars(text, DOCUMENT_TEXT_BUDGET);
    out.push_str(kept);
    if kept.len() < text.len() {
        out.push_str(&format!(
            "\n\n[Document text truncated after {DOCUMENT_TEXT_BUDGET} characters.]"
        ));
    }
    EncodedUpload {
        kind: UploadKind::Document,
        mime_type: "text/plain".to_string(),
        base64: String::new(),
        filename: Some(upload.original_filename.clone()),
        text: Some(out),
    }
}
