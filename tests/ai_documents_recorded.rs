//! The text of documents compared with what Rails extracted
//! (tests/fixtures/ai_documents.json, recorded by
//! scripts/record-ai-documents).

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use discourse_rs::plugins::ai::completions::document_text::convert;
use serde_json::Value;

/// The recorder's `allowed_href_schemes`.
const SCHEMES: &str = "tel| SMS ";

#[tokio::test]
async fn documents_have_the_text_rails_finds() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/ai_documents.json")).unwrap();
    assert!(!cases.is_empty());
    let mut failures = Vec::new();
    for case in &cases {
        let format = case["format"].as_str().unwrap();
        let bytes = BASE64_STANDARD
            .decode(case["base64"].as_str().unwrap())
            .unwrap();
        // A document Rails fails to read is recorded as null.
        let text = match convert(format, bytes, SCHEMES.to_string()).await {
            Ok(text) => Value::from(text),
            Err(_) => Value::Null,
        };
        // Rails reads an office document's parts as bytes and drops what is
        // not ASCII in them; the port keeps it.
        let expected = match (format, case["text"].as_str()) {
            ("docx" | "xlsx" | "odt" | "ods", Some(t)) => Value::from(
                t.replace("caf ncode", "café ünïcode 日本語")
                    .replace("Absolute caf", "Absolute café")
                    .replace("section  caf", "section  café"),
            ),
            _ => case["text"].clone(),
        };
        if text != expected {
            let show = |v: &Value| v.to_string().chars().take(900).collect::<String>();
            failures.push(format!(
                "{format} {}\n  rails: {}\n  ours:  {}",
                case["name"],
                show(&expected),
                show(&text)
            ));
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
