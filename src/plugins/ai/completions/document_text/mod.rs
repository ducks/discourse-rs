//! A document's text for a prompt: discourse-ai's converters
//! (lib/completions/*_to_text.rb and script/document_extractors), each with
//! the limits the plugin gives it.
//!
//! Rails extracts in a sandboxed Ruby process, since the libraries it
//! parses with are C; these parse in this one.

mod codepages;
mod docx;
mod html;
mod legacy;
mod open_document;
mod rtf;
mod text;
mod xlsx;
mod xml;
mod zip_reader;

pub use text::{first_chars, force_utf8};

/// `TextNormalization::DOCUMENT_TEXT_BUDGET`
pub const DOCUMENT_TEXT_BUDGET: usize = 100_000;
/// `MAX_EXTRACTED_TEXT_CHARS`: one more, so a document cut short shows.
pub const MAX_EXTRACTED_TEXT_CHARS: usize = DOCUMENT_TEXT_BUDGET + 1;

/// Why a document has no text, for the log and the upload's skip.
#[derive(Debug)]
pub struct ConvertError(pub String);

/// `TEXT_CONVERTERS`' types.
pub fn converts(kind: &str) -> bool {
    matches!(
        kind,
        "doc" | "docx" | "xls" | "xlsx" | "odt" | "ods" | "rtf" | "html"
    )
}

/// The converter of that attachment type's `convert`; None when it needs a
/// command that is not installed.
pub async fn convert(
    kind: &str,
    bytes: Vec<u8>,
    allowed_href_schemes: String,
) -> Result<Option<String>, ConvertError> {
    let max = MAX_EXTRACTED_TEXT_CHARS;
    let failed = |e: std::io::Error| ConvertError(format!("Discourse::Utils::CommandError: {e}"));
    match kind {
        "doc" | "xls" => {
            let out = if kind == "doc" {
                legacy::doc(&bytes).await
            } else {
                legacy::xls(&bytes).await
            };
            Ok(out.map_err(failed)?.map(|o| force_utf8(&o)))
        }
        _ => {
            let kind = kind.to_string();
            tokio::task::spawn_blocking(move || {
                match kind.as_str() {
                    "docx" => docx::convert(&bytes, max),
                    "xlsx" => xlsx::convert(&bytes, max),
                    "odt" => open_document::odt(&bytes, max),
                    "ods" => open_document::ods(&bytes, max),
                    "rtf" => rtf::convert(&bytes, max),
                    "html" => html::convert(&bytes, &allowed_href_schemes, max),
                    _ => Err(ConvertError(format!("Unsupported format: {kind}"))),
                }
                .map_err(|e| {
                    ConvertError(format!(
                        "Discourse::Utils::CommandError: Failed to extract {kind} document text\n{}",
                        e.0
                    ))
                })
                .map(Some)
            })
            .await
            .map_err(|e| ConvertError(e.to_string()))?
        }
    }
}
