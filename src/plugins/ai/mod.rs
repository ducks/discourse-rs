//! discourse-ai (plugins/discourse-ai), ported in slices (ROADMAP item
//! 202). This one is the foundation: the language models the other
//! features run on, with their admin (DiscourseAi::Admin::AiLlmsController,
//! crate::routes::ai_llms), and the completions layer they call
//! (`completions`: the dialects and endpoints of lib/completions, Rails'
//! Fake endpoint among them so tests and recordings never reach a real
//! provider). Its site settings come with the other bundled plugins'
//! (vendor/discourse/config/plugin_settings.yml).
//!
//! Later slices add to this module: agents and the AI bot, summaries,
//! the composer helper, embeddings and the rest of the features
//! (`Configuration::Module`), each a submodule here.

pub mod agents;
pub mod ai_bot;
pub mod audit_log;
pub mod audit_log_decoder;
pub mod aws;
pub mod aws_credentials;
pub mod aws_login;
pub mod aws_shared_config;
pub mod aws_sso;
pub mod completions;
pub mod credits;
pub mod deletion;
pub mod dns_srv;
pub mod llm_model;
pub mod llm_validator;
pub mod problem_checks;
pub mod quotas;
pub mod setting_validators;
pub mod staff_log;
pub mod tokenizer;
pub mod usage;
pub mod user_flair;

use serde_json::{Value, json};

use crate::i18n::I18n;
use crate::site_settings::{SettingError, SiteSettings};

/// `PLUGIN_NAME`, the name `requires_plugin` and the settings know it by.
pub const PLUGIN_NAME: &str = "discourse-ai";

/// `enabled_site_setting :discourse_ai_enabled`
pub fn enabled(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("discourse_ai_enabled")?.truthy())
}

/// DiscourseAi::Configuration::Module's ids, as the admin lists features.
pub mod module_ids {
    pub const SUMMARIZATION: i64 = 1;
    pub const AI_HELPER: i64 = 5;
    pub const BOT: i64 = 7;
    pub const SPAM: i64 = 8;
    pub const EMBEDDINGS: i64 = 9;
    pub const IMAGE_CAPTION: i64 = 13;
}

/// `DiscourseAi::AiBot::HISTORICAL_AI_USER_CUSTOM_FIELD`: marks a user
/// that once spoke for a model, so its posts keep their bot identity.
pub const HISTORICAL_AI_USER_CUSTOM_FIELD: &str = "discourse_ai_historical_user";

/// discourse-ai's `on_enabled_change` and `on(:site_setting_changed)`
/// handlers not ported yet, refused where they would act (enabling the
/// plugin or the bot is `ensure_users_on_change`'s): the translation, spam and
/// review queue handlers set settings, create the flagging user or queue
/// backfills; a new embeddings model drops the RAG fragments.
pub fn site_setting_changed(
    defs: &crate::site_settings::Definitions,
    settings: &SiteSettings,
    name: &str,
    new: &crate::site_settings::Value,
) -> Result<(), crate::AppError> {
    // `settings` is from before the change.
    let on = |setting: &str| -> Result<bool, SettingError> {
        Ok(if setting == name {
            new.truthy()
        } else {
            settings.get(setting)?.truthy()
        })
    };
    if !on("discourse_ai_enabled")? {
        return Ok(());
    }
    let refused = match name {
        "ai_translation_enabled" if new.truthy() => {
            Some("discourse-ai's translation backfill start")
        }
        "ai_spam_detection_enabled" if new.truthy() => Some("discourse-ai's spam flagging user"),
        "ai_reviewable_action_suggestions_enabled" | "ai_reviewable_action_decision_model" => {
            Some("discourse-ai's reviewable suggestions backfill")
        }
        "ai_embeddings_selected_model" if defs.get(name).is_some() => {
            Some("changing discourse-ai's embeddings model")
        }
        _ => None,
    };
    match refused {
        Some(what) => Err(crate::Unsupported(what).into()),
        None => Ok(()),
    }
}

/// The handlers giving agents their bot users (`AiAgent.ensure_users!`) when
/// the plugin or its bot is turned on, with the settings after the change;
/// the users made, for `user_flair` once they are committed.
pub async fn ensure_users_on_change(
    conn: &mut sqlx::PgConnection,
    cx: &agents::ai_agent::BotUserContext<'_>,
) -> Result<Vec<i32>, crate::AppError> {
    if enabled(cx.settings)? && cx.settings.get("ai_bot_enabled")?.truthy() {
        return agents::ai_agent::ensure_users(conn, cx).await;
    }
    Ok(Vec::new())
}

/// `I18n.t(key, args)`, the key itself when it is missing (as Rails'
/// "translation missing" never reaches these responses).
pub(crate) fn t(i18n: &I18n, key: &str, args: &[(&str, &str)]) -> String {
    i18n.t_with(key, args).unwrap_or_else(|| key.to_string())
}

/// `I18n.t(key, count:, ...)` with English pluralization.
pub(crate) fn t_count(i18n: &I18n, key: &str, count: i64, args: &[(&str, &str)]) -> String {
    i18n.t_count(key, count, args)
        .unwrap_or_else(|| key.to_string())
}

/// `render_json_error(message, status:, skip_error_prefix: true)`: the
/// option is rendered into the body too, as Rails' create_errors_json
/// merges the options it is given.
pub(crate) fn json_error_skip_prefix(message: &str) -> Value {
    json!({ "errors": [message], "skip_error_prefix": true })
}

/// Ruby's `Float#to_s`: the shortest round-trip digits, `.0` on whole
/// numbers, exponent form (`1.0e-05`, `1.0e+16`) outside 1e-4 to 1e16.
pub(crate) fn float_to_s(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "NaN".into()
        } else if f > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    let abs = f.abs();
    if f == 0.0 || (1e-4..1e16).contains(&abs) {
        let s = format!("{f}");
        return if s.contains('.') { s } else { format!("{s}.0") };
    }
    // `{:e}` gives the shortest mantissa ("1e-5", "1.5e20").
    let e = format!("{f:e}");
    let (mantissa, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let mantissa = if mantissa.contains('.') {
        mantissa.to_string()
    } else {
        format!("{mantissa}.0")
    };
    let exp: i32 = exp.parse().unwrap_or(0);
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{:02}", exp.abs())
}

/// Ruby 3.4's `inspect` of a value parsed from JSON with string keys
/// (`{"a" => 1}`).
pub(crate) fn ruby_inspect(v: &Value) -> String {
    inspect(v, false)
}

/// Ruby 3.4's `inspect` of a hash whose keys (and its nested hashes')
/// are symbols (`{role: "user"}`).
pub(crate) fn ruby_inspect_symbol_hash(m: &serde_json::Map<String, Value>) -> String {
    inspect(&Value::Object(m.clone()), true)
}

/// Ruby 3.4's `inspect` of a value whose hashes have symbol keys.
pub(crate) fn ruby_inspect_symbol(v: &Value) -> String {
    inspect(v, true)
}

/// Ruby 3.4's `inspect` of an array of symbol-keyed hashes, as a
/// translated prompt's messages print (`to_s`).
pub(crate) fn ruby_inspect_symbol_list(list: &[Value]) -> String {
    inspect(&Value::Array(list.to_vec()), true)
}

fn inspect(v: &Value, symbol_keys: bool) -> String {
    match v {
        Value::Null => "nil".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)) {
            Some(i) if !n.is_f64() => i.to_string(),
            _ => float_to_s(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => inspect_str(s),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|i| inspect(i, symbol_keys))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(m) if m.is_empty() => "{}".into(),
        Value::Object(m) => format!(
            "{{{}}}",
            m.iter()
                .map(|(k, v)| {
                    let v = inspect(v, symbol_keys);
                    if !symbol_keys {
                        format!("{} => {v}", inspect_str(k))
                    } else if simple_symbol(k) {
                        format!("{k}: {v}")
                    } else {
                        format!("{}: {v}", inspect_str(k))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A symbol Ruby prints bare as a hash key.
fn simple_symbol(k: &str) -> bool {
    let mut chars = k.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    let rest: Vec<char> = chars.collect();
    let body = match rest.last() {
        Some('?' | '!') => &rest[..rest.len() - 1],
        _ => &rest[..],
    };
    body.iter().all(|c| c.is_alphanumeric() || *c == '_')
}

/// `String#inspect` of a UTF-8 string.
fn inspect_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            '\u{8}' => out.push_str("\\b"),
            '\u{7}' => out.push_str("\\a"),
            '\u{1b}' => out.push_str("\\e"),
            '#' if matches!(chars.peek(), Some('{' | '$' | '@')) => out.push_str("\\#"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `BigDecimal#to_s("F")` of a numeric column's text: the digits without
/// trailing zeros, at least one after the point.
pub(crate) fn decimal_to_s(text: &str) -> String {
    match text.split_once('.') {
        Some((int, frac)) => {
            let frac = frac.trim_end_matches('0');
            format!("{int}.{}", if frac.is_empty() { "0" } else { frac })
        }
        None => format!("{text}.0"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_as_ruby_does() {
        assert_eq!(float_to_s(2.0), "2.0");
        assert_eq!(float_to_s(0.5), "0.5");
        assert_eq!(float_to_s(2.5e-5), "2.5e-05");
        assert_eq!(float_to_s(1e16), "1.0e+16");
        assert_eq!(float_to_s(123456.75), "123456.75");
    }

    #[test]
    fn decimals_print_as_bigdecimal_does() {
        assert_eq!(decimal_to_s("1.2500000000"), "1.25");
        assert_eq!(decimal_to_s("3.0000000000"), "3.0");
        assert_eq!(decimal_to_s("2"), "2.0");
    }
}
