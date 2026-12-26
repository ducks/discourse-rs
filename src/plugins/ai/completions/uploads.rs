//! The files a prompt carries: which kind of attachment one is
//! (`DocumentEncoder.attachment_type_for`, document_encoder.rb).

/// `TEXT_CONVERTERS`, `PLAIN_TEXT_ATTACHMENT_TYPES` and
/// `RAW_DOCUMENT_ATTACHMENT_TYPES`
const SUPPORTED_ATTACHMENT_TYPES: [&str; 12] = [
    "doc", "docx", "xls", "xlsx", "odt", "ods", "rtf", "html", "csv", "md", "txt", "pdf",
];

/// `MIME_ATTACHMENT_TYPES`: the first a mime type contains wins.
const MIME_ATTACHMENT_TYPES: [(&str, &str); 12] = [
    ("pdf", "pdf"),
    ("wordprocessingml.document", "docx"),
    ("application/msword", "doc"),
    ("spreadsheetml.sheet", "xlsx"),
    ("application/vnd.ms-excel", "xls"),
    ("opendocument.text", "odt"),
    ("opendocument.spreadsheet", "ods"),
    ("csv", "csv"),
    ("text/plain", "txt"),
    ("rtf", "rtf"),
    ("html", "html"),
    ("markdown", "md"),
];

/// `attachment_type_for(extension, mime_type)`: the extension's type, else
/// the mime type's, else "file".
pub fn attachment_type_for(extension: &str, mime_type: &str) -> String {
    let ext = extension
        .strip_prefix('.')
        .unwrap_or(extension)
        .to_lowercase();
    let ext = crate::plugins::ai::llm_model::ATTACHMENT_TYPE_ALIASES
        .iter()
        .find(|(from, _)| *from == ext)
        .map_or(ext.as_str(), |(_, to)| to);
    if SUPPORTED_ATTACHMENT_TYPES.contains(&ext) {
        return ext.to_string();
    }
    let mime = mime_type.to_lowercase();
    MIME_ATTACHMENT_TYPES
        .iter()
        .find(|(fragment, _)| mime.contains(fragment))
        .map_or("file", |(_, kind)| kind)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::attachment_type_for;

    #[test]
    fn the_extension_then_the_mime_type() {
        for (ext, mime, kind) in [
            ("HTM", "", "html"),
            (".markdown", "application/pdf", "md"),
            ("bin", "text/csv; charset=utf-8", "csv"),
            ("", "application/octet-stream", "file"),
        ] {
            assert_eq!(attachment_type_for(ext, mime), kind);
        }
    }
}
