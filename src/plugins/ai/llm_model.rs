//! `LlmModel` (app/models/llm_model.rb): a language model the AI features
//! call, with its provider settings (`provider_params`), vision mode,
//! costs and group quotas (`LlmQuota`), its validations, and the admin's
//! serializers (LlmModelSerializer, LlmQuotaSerializer).
//!
//! A model with a negative id is seeded (CDCK's hosted models): its
//! provider, URL and key are hidden, it cannot be deleted, and only its
//! quotas and credits (super::credits) change.

use std::collections::HashMap;
use std::sync::LazyLock;

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::completions::{EndpointKind, TOKENIZER_NAMES, provider_names};
use super::credits;
use crate::config::RailsEnv;
use crate::i18n::I18n;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// A llm_models row (`enabled_chat_bot` is an ignored column).
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct LlmModel {
    pub id: i64,
    pub display_name: Option<String>,
    pub name: String,
    pub provider: String,
    pub tokenizer: String,
    pub max_prompt_tokens: Option<i32>,
    pub url: Option<String>,
    pub api_key: Option<String>,
    pub user_id: Option<i32>,
    pub provider_params: Option<Value>,
    pub vision_enabled: bool,
    pub input_cost: Option<f64>,
    pub cached_input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub max_output_tokens: Option<i32>,
    pub cache_write_cost: Option<f64>,
    pub allowed_attachment_types: Vec<String>,
    pub ai_secret_id: Option<i64>,
    pub vision_llm_model_id: Option<i64>,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

pub const COLUMNS: &str = "id, display_name, name, provider, tokenizer, max_prompt_tokens, url, \
     api_key, user_id, provider_params, vision_enabled, input_cost, cached_input_cost, output_cost, \
     max_output_tokens, cache_write_cost, allowed_attachment_types, ai_secret_id, \
     vision_llm_model_id, created_at, updated_at";

/// `BEDROCK_PROVIDER_NAME` and the others the model checks for.
const BEDROCK: &str = "aws_bedrock";
const BEDROCK_CONVERSE: &str = "aws_bedrock_converse";
const GOOGLE_VERTEX_AI: &str = "google_vertex_ai";
const OPEN_AI: &str = "open_ai";

/// `ATTACHMENT_TYPE_ALIASES`
pub const ATTACHMENT_TYPE_ALIASES: [(&str, &str); 4] = [
    ("markdown", "md"),
    ("md", "md"),
    ("htm", "html"),
    ("text", "txt"),
];

impl LlmModel {
    /// A model not yet saved, with the columns' defaults.
    pub fn new() -> LlmModel {
        let now = crate::clock::now_naive();
        LlmModel {
            id: 0,
            display_name: None,
            name: String::new(),
            provider: String::new(),
            tokenizer: String::new(),
            max_prompt_tokens: None,
            url: None,
            api_key: None,
            user_id: None,
            provider_params: Some(json!({})),
            vision_enabled: false,
            input_cost: None,
            cached_input_cost: None,
            output_cost: None,
            max_output_tokens: None,
            cache_write_cost: Some(0.0),
            allowed_attachment_types: Vec::new(),
            ai_secret_id: None,
            vision_llm_model_id: None,
            created_at: now,
            updated_at: now,
        }
    }

    pub async fn find(conn: &mut PgConnection, id: i64) -> Result<Option<LlmModel>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM llm_models WHERE id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await
    }

    /// `LlmModel.all.order(:display_name)`
    pub async fn all_by_display_name(
        conn: &mut PgConnection,
    ) -> Result<Vec<LlmModel>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM llm_models ORDER BY display_name, id"
        ))
        .fetch_all(conn)
        .await
    }

    /// `seeded?`
    pub fn seeded(&self) -> bool {
        self.id < 0
    }

    /// `native_vision?`
    pub fn native_vision(&self) -> bool {
        self.vision_enabled
    }

    /// `delegated_vision_configured?`
    pub fn delegated_vision_configured(&self) -> bool {
        !self.native_vision() && self.vision_llm_model_id.is_some()
    }

    /// `vision_mode`
    pub fn vision_mode(&self) -> &'static str {
        if self.native_vision() {
            "native"
        } else if self.delegated_vision_configured() {
            "delegated"
        } else {
            "disabled"
        }
    }

    /// `allowed_attachment_types=` and its reader: lowercased, stripped,
    /// aliased, blanks dropped, each once.
    pub fn normalize_attachment_types(values: &[String]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for v in values {
            let v = crate::ruby::strip(&v.to_lowercase()).to_string();
            let v = ATTACHMENT_TYPE_ALIASES
                .iter()
                .find(|(from, _)| *from == v)
                .map_or(v, |(_, to)| to.to_string());
            if !crate::ruby::is_blank(&v) && !out.contains(&v) {
                out.push(v);
            }
        }
        out
    }

    /// The endpoint (`llm_endpoint`): None for UNKNOWN_MODEL.
    pub fn endpoint(&self, env: RailsEnv) -> Option<EndpointKind> {
        EndpointKind::for_model(&self.provider, self.url.as_deref(), env)
    }

    /// `api_key`: a seeded model's from the environment, else its secret's
    /// when it names one, else its own column.
    pub async fn resolved_api_key(
        &self,
        conn: &mut PgConnection,
    ) -> Result<Option<String>, sqlx::Error> {
        if self.seeded() {
            let env = std::env::var(format!(
                "DISCOURSE_AI_SEEDED_LLM_API_KEY_{}",
                self.id.unsigned_abs()
            ))
            .ok();
            return Ok(env.or_else(|| self.api_key.clone()));
        }
        if let Some(secret_id) = self.ai_secret_id
            && let Some(secret) = secret_value(conn, secret_id).await?
        {
            return Ok(Some(secret));
        }
        Ok(self.api_key.clone())
    }

    /// `lookup_custom_param(key)`: the provider param, nil while a param it
    /// depends on is off, a secret param's id resolved to the secret.
    pub async fn lookup_custom_param(
        &self,
        conn: &mut PgConnection,
        settings: &SiteSettings,
        key: &str,
    ) -> Result<Option<Value>, AppError> {
        let Some(value) = self
            .provider_params
            .as_ref()
            .and_then(|p| p.get(key))
            .filter(|v| !v.is_null())
        else {
            return Ok(None);
        };
        let defs = provider_params(settings)?;
        let def = defs.get(&self.provider).and_then(|p| p.get(key));
        if let Some(def) = def {
            let deps = depends_on(def);
            if deps.iter().any(|dep| !self.param_active(dep)) {
                return Ok(None);
            }
            if field_type(def) == Some("secret")
                && let Some(s) = value_to_s(value)
                && !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && let Ok(id) = s.parse::<i64>()
                && let Some(secret) = secret_value(conn, id).await?
            {
                return Ok(Some(Value::String(secret)));
            }
        }
        Ok(Some(value.clone()))
    }

    /// `param_active?(key)`
    fn param_active(&self, key: &str) -> bool {
        let value = self.provider_params.as_ref().and_then(|p| p.get(key));
        !param_inactive(value)
    }
}

impl Default for LlmModel {
    fn default() -> Self {
        LlmModel::new()
    }
}

/// A parent provider param that leaves its dependents off: missing, false,
/// "false", "default" or blank.
fn param_inactive(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => true,
        Some(Value::String(s)) => s == "false" || s == "default" || s.is_empty(),
        _ => false,
    }
}

/// The secret an `ai_secrets` row holds.
async fn secret_value(conn: &mut PgConnection, id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT secret FROM ai_secrets WHERE id = $1")
        .bind(id)
        .fetch_optional(conn)
        .await
}

/// `LlmModel.provider_params`: per provider, the settings its form shows
/// (a type, or a hash with the type, its values, default and what it
/// depends on), less the temperature and top_p switches unless
/// ai_llm_temperature_top_p_enabled.
pub fn provider_params(settings: &SiteSettings) -> Result<Value, AppError> {
    static ALL: LazyLock<Value> = LazyLock::new(|| {
        serde_json::from_str(include_str!("provider_params.json"))
            .expect("provider_params.json is JSON")
    });
    let mut params = ALL.clone();
    if !settings.get("ai_llm_temperature_top_p_enabled")?.truthy()
        && let Value::Object(providers) = &mut params
    {
        for config in providers.values_mut() {
            if let Value::Object(config) = config {
                config.shift_remove("disable_temperature");
                config.shift_remove("disable_top_p");
            }
        }
    }
    Ok(params)
}

/// A provider param's type: the bare symbol or the hash's `type`.
pub fn field_type(def: &Value) -> Option<&str> {
    match def {
        Value::String(s) => Some(s),
        Value::Object(o) => o.get("type").and_then(Value::as_str),
        _ => None,
    }
}

/// `Array(field_def[:depends_on])`
fn depends_on(def: &Value) -> Vec<String> {
    match def.get("depends_on") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// `value.to_s` of a scalar.
pub(crate) fn value_to_s(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => Some(String::new()),
        _ => None,
    }
}

/// `present?` of a JSON value.
fn present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !crate::ruby::is_blank(s),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => true,
    }
}

/// `ActionController::Parameters#permit`'s permitted scalars.
pub(crate) fn permitted_scalar(v: &Value) -> bool {
    !matches!(v, Value::Array(_) | Value::Object(_))
}

/// `ActiveModel::Type::Boolean.new.cast`: nil for nil and "", false for
/// the false values, true otherwise.
pub fn cast_boolean(v: &Value) -> Option<bool> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(*b),
        Value::String(s) => crate::ruby::cast_boolean(Some(s)),
        Value::Number(n) => Some(!(n.as_f64() == Some(0.0))),
        _ => Some(true),
    }
}

/// The attributes the admin's form sends (`ai_llm_params`), as Rails has
/// them after permit and normalize_vision_params!: each attribute's raw
/// value, assigned with its column's cast.
#[derive(Debug, Clone, Default)]
pub struct Permitted {
    pub attrs: Map<String, Value>,
    /// `requested_vision_mode` (an attr_accessor): the vision mode asked
    /// for, "" for a null one.
    pub requested_vision_mode: Option<String>,
}

/// The scalar attributes `ai_llm_params` permits.
const PERMITTED_SCALARS: [&str; 15] = [
    "display_name",
    "name",
    "provider",
    "tokenizer",
    "max_prompt_tokens",
    "max_output_tokens",
    "api_key",
    "ai_secret_id",
    "vision_enabled",
    "vision_llm_model_id",
    "vision_mode",
    "input_cost",
    "cached_input_cost",
    "cache_write_cost",
    "output_cost",
];

/// `ai_llm_params(updating:)` over `params[:ai_llm]` (None when blank).
pub fn permit(
    ai_llm: Option<&Value>,
    updating: Option<&LlmModel>,
    settings: &SiteSettings,
) -> Result<Permitted, AppError> {
    let Some(Value::Object(given)) = ai_llm.filter(|v| present(Some(v))) else {
        return Ok(Permitted::default());
    };
    let mut attrs = Map::new();
    for key in PERMITTED_SCALARS {
        if let Some(v) = given.get(key).filter(|v| permitted_scalar(v)) {
            attrs.insert(key.to_string(), v.clone());
        }
    }
    // allowed_attachment_types: [] permits an array of scalars only.
    if let Some(Value::Array(items)) = given.get("allowed_attachment_types")
        && items.iter().all(permitted_scalar)
    {
        attrs.insert(
            "allowed_attachment_types".into(),
            Value::Array(items.clone()),
        );
    }

    let requested_vision_mode = normalize_vision_params(&mut attrs, updating);

    let provider = match updating {
        Some(model) => Some(model.provider.clone()),
        None => attrs.get("provider").and_then(value_to_s),
    };
    let permit_url = provider.as_deref() != Some(BEDROCK);
    // `params.dig(:ai_llm, :url)`, whatever it is.
    if permit_url && let Some(url) = given.get("url").filter(|v| !v.is_null()) {
        attrs.insert("url".into(), url.clone());
    }

    let defs = provider_params(settings)?;
    if let Some(Value::Object(fields)) = provider.as_deref().and_then(|p| defs.get(p))
        && !fields.is_empty()
        && let Some(Value::Object(received)) = given.get("provider_params")
    {
        // `slice(*extra_field_names.keys)`: the provider's, in its order.
        let mut sliced: Vec<(String, Value)> = fields
            .keys()
            .filter_map(|k| received.get(k).map(|v| (k.clone(), v.clone())))
            .collect();
        if !sliced.is_empty() {
            for (name, value) in sliced.iter_mut() {
                if fields.get(name).and_then(field_type) == Some("checkbox") {
                    *value = cast_boolean(value).map_or(Value::Null, Value::Bool);
                }
            }
            sanitize_dependent_params(&mut sliced, fields);
            let permitted: Map<String, Value> = sliced
                .into_iter()
                .filter(|(_, v)| permitted_scalar(v))
                .collect();
            attrs.insert("provider_params".into(), Value::Object(permitted));
        }
    }
    Ok(Permitted {
        attrs,
        requested_vision_mode,
    })
}

/// `sanitize_dependent_params!`: a param whose parent is off takes its
/// default (or nil).
fn sanitize_dependent_params(params: &mut [(String, Value)], fields: &Map<String, Value>) {
    let snapshot: HashMap<String, Value> = params.iter().cloned().collect();
    for (name, value) in params.iter_mut() {
        let Some(def) = fields.get(name.as_str()).filter(|d| d.is_object()) else {
            continue;
        };
        let deps = depends_on(def);
        if deps.is_empty() {
            continue;
        }
        let inactive = deps.iter().any(|dep| param_inactive(snapshot.get(dep)));
        if inactive {
            *value = def.get("default").cloned().unwrap_or(Value::Null);
        }
    }
}

/// `normalize_vision_params!`: the vision mode turned into the columns.
/// Returns `requested_vision_mode` when a mode was given.
fn normalize_vision_params(
    attrs: &mut Map<String, Value>,
    updating: Option<&LlmModel>,
) -> Option<String> {
    let mode_supplied = attrs.contains_key("vision_mode");
    let target_supplied = attrs.contains_key("vision_llm_model_id");
    let legacy_supplied = attrs.contains_key("vision_enabled");
    let mode = attrs
        .shift_remove("vision_mode")
        .and_then(|v| if v.is_null() { None } else { value_to_s(&v) });
    let presence = |v: Option<&Value>| {
        v.filter(|v| present(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };

    if mode_supplied {
        match mode.as_deref() {
            Some("native") => {
                attrs.insert("vision_enabled".into(), Value::Bool(true));
                attrs.insert("vision_llm_model_id".into(), Value::Null);
            }
            Some("delegated") => {
                attrs.insert("vision_enabled".into(), Value::Bool(false));
                let target = presence(attrs.get("vision_llm_model_id"));
                attrs.insert("vision_llm_model_id".into(), target);
            }
            Some("disabled") => {
                attrs.insert("vision_enabled".into(), Value::Bool(false));
                attrs.insert("vision_llm_model_id".into(), Value::Null);
            }
            _ => {}
        }
        return Some(mode.unwrap_or_default());
    }

    if let Some(updating) = updating {
        if target_supplied {
            let target = presence(attrs.get("vision_llm_model_id"));
            let set = !target.is_null();
            attrs.insert("vision_llm_model_id".into(), target);
            if set {
                attrs.insert("vision_enabled".into(), Value::Bool(false));
            }
        } else if legacy_supplied && updating.delegated_vision_configured() {
            attrs.shift_remove("vision_enabled");
        } else if legacy_supplied {
            let cast = attrs
                .get("vision_enabled")
                .and_then(cast_boolean)
                .map_or(Value::Null, Value::Bool);
            attrs.insert("vision_enabled".into(), cast);
            attrs.insert("vision_llm_model_id".into(), Value::Null);
        }
    } else if target_supplied && present(attrs.get("vision_llm_model_id")) && !legacy_supplied {
        attrs.insert("vision_enabled".into(), Value::Bool(false));
    } else {
        let cast = attrs
            .get("vision_enabled")
            .and_then(cast_boolean)
            .unwrap_or(false);
        attrs.insert("vision_enabled".into(), Value::Bool(cast));
        attrs.insert("vision_llm_model_id".into(), Value::Null);
    }
    None
}

/// An attribute assigned from the request, before its type cast, for the
/// numericality validations (`<attr>_before_type_cast`).
pub type Raw = HashMap<&'static str, Value>;

/// The numeric attributes and whether each is an integer column.
const NUMERIC: [(&str, bool); 7] = [
    ("max_prompt_tokens", true),
    ("max_output_tokens", true),
    ("input_cost", false),
    ("cached_input_cost", false),
    ("cache_write_cost", false),
    ("output_cost", false),
    ("vision_llm_model_id", true),
];

/// `ActiveModel::Type::String` cast.
pub(crate) fn cast_string(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Bool(true) => Some("t".into()),
        Value::Bool(false) => Some("f".into()),
        other => value_to_s(other),
    }
}

/// `ActiveModel::Type::Integer` cast (blank strings nil).
pub(crate) fn cast_integer(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(crate::ruby::to_i(s)),
        _ => None,
    }
}

/// `ActiveModel::Type::Float` cast (blank strings nil).
pub(crate) fn cast_float(v: &Value) -> Option<f64> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(crate::ruby::to_f(s)),
        _ => None,
    }
}

/// Assigns the permitted attributes to `model` with their columns' casts,
/// returning the raw values the numericality validations read.
pub fn assign(model: &mut LlmModel, permitted: &Permitted) -> Raw {
    let mut raw = Raw::new();
    for (key, value) in &permitted.attrs {
        match key.as_str() {
            "display_name" => model.display_name = cast_string(value),
            "name" => model.name = cast_string(value).unwrap_or_default(),
            "provider" => model.provider = cast_string(value).unwrap_or_default(),
            "tokenizer" => model.tokenizer = cast_string(value).unwrap_or_default(),
            "url" => model.url = cast_string(value),
            "api_key" => model.api_key = cast_string(value),
            "vision_enabled" => model.vision_enabled = cast_boolean(value).unwrap_or(false),
            "ai_secret_id" => model.ai_secret_id = cast_integer(value),
            "provider_params" => model.provider_params = Some(value.clone()),
            "allowed_attachment_types" => {
                let items: Vec<String> = value
                    .as_array()
                    .map(|a| a.iter().filter_map(value_to_s).collect())
                    .unwrap_or_default();
                model.allowed_attachment_types = LlmModel::normalize_attachment_types(&items);
            }
            _ => {}
        }
        if let Some((name, integer)) = NUMERIC.iter().find(|(n, _)| *n == key) {
            raw.insert(name, value.clone());
            match *name {
                "max_prompt_tokens" => {
                    model.max_prompt_tokens = cast_integer(value).map(|i| i as i32)
                }
                "max_output_tokens" => {
                    model.max_output_tokens = cast_integer(value).map(|i| i as i32)
                }
                "vision_llm_model_id" => model.vision_llm_model_id = cast_integer(value),
                _ => {
                    let f = cast_float(value);
                    match *name {
                        "input_cost" => model.input_cost = f,
                        "cached_input_cost" => model.cached_input_cost = f,
                        "cache_write_cost" => model.cache_write_cost = f,
                        _ => model.output_cost = f,
                    }
                }
            }
            debug_assert!(*integer || !matches!(*name, "max_prompt_tokens"));
        }
    }
    raw
}

/// The error messages ActiveModel builds (`errors.full_messages`).
pub(crate) struct Errors<'a> {
    i18n: &'a I18n,
    pub messages: Vec<String>,
}

impl<'a> Errors<'a> {
    pub fn new(i18n: &'a I18n) -> Self {
        Errors {
            i18n,
            messages: Vec::new(),
        }
    }

    /// `errors.add(attr, key, count:)` as a full message: the attribute's
    /// human name, then the message.
    pub fn add(&mut self, attr: &str, key: &str, count: Option<&str>) {
        let message = match count {
            Some(count) => super::t(
                self.i18n,
                &format!("errors.messages.{key}"),
                &[("count", count)],
            ),
            None => super::t(self.i18n, &format!("errors.messages.{key}"), &[]),
        };
        self.add_message(attr, &message);
    }

    /// `errors.add(attr, key, count:)` on another model, its attribute's
    /// human name given.
    pub fn add_named(&mut self, human_name: &str, key: &str, count: Option<&str>) {
        let message = match count {
            Some(count) => super::t(
                self.i18n,
                &format!("errors.messages.{key}"),
                &[("count", count)],
            ),
            None => super::t(self.i18n, &format!("errors.messages.{key}"), &[]),
        };
        self.messages.push(format!("{human_name} {message}"));
    }

    /// `errors.add(attr, message)` with a message of its own (`:base` has
    /// no attribute name).
    pub fn add_message(&mut self, attr: &str, message: &str) {
        if attr == "base" {
            self.messages.push(message.to_string());
        } else {
            self.messages.push(format!(
                "{} {message}",
                human_attribute_name(self.i18n, attr)
            ));
        }
    }
}

/// `human_attribute_name`: the plugin's names (llm_model's `name` is
/// "Model ID"), else the attribute humanized.
fn human_attribute_name(i18n: &I18n, attr: &str) -> String {
    if let Some(name) = i18n.t(&format!("activerecord.attributes.llm_model.{attr}")) {
        return name.to_string();
    }
    let base = attr.strip_suffix("_id").unwrap_or(attr).replace('_', " ");
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// `Kernel.Float(string)` succeeding: digits with single underscores
/// between them, an optional fraction and exponent, surrounding
/// whitespace; no hexadecimal (NumericalityValidator refuses it).
fn kernel_float(s: &str) -> Option<f64> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace());
    let digits_ok = |part: &str| {
        !part.is_empty()
            && !part.starts_with('_')
            && !part.ends_with('_')
            && !part.contains("__")
            && part.chars().all(|c| c.is_ascii_digit() || c == '_')
    };
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(i) => (&body[..i], Some(&body[i + 1..])),
        None => (body, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((int, frac)) => (int, Some(frac)),
        None => (mantissa, None),
    };
    let int_ok = digits_ok(int) || (int.is_empty() && frac.is_some());
    if !int_ok || frac.is_some_and(|f| !digits_ok(f)) {
        return None;
    }
    if let Some(exp) = exponent {
        let exp = exp.strip_prefix(['+', '-']).unwrap_or(exp);
        if !digits_ok(exp) {
            return None;
        }
    }
    t.replace('_', "").parse().ok()
}

/// NumericalityValidator's reading of a raw value: Some(number) when it
/// is one, None for "is not a number".
pub(crate) fn parse_number(raw: &Value) -> Option<f64> {
    match raw {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => kernel_float(s),
        _ => None,
    }
}

/// `/\A[+-]?\d+\z/` over the raw value's `to_s`.
pub(crate) fn is_integer(raw: &Value) -> bool {
    let s = match raw {
        Value::Number(n) if n.is_i64() || n.is_u64() => return true,
        Value::Number(_) => return false,
        other => value_to_s(other).unwrap_or_default(),
    };
    let body = s.strip_prefix(['+', '-']).unwrap_or(&s);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

/// The value a numericality validation reads: the raw one when the
/// attribute was assigned, else the column's.
fn numeric_value(model: &LlmModel, raw: &Raw, attr: &str) -> Value {
    if let Some(v) = raw.get(attr) {
        return v.clone();
    }
    match attr {
        "max_prompt_tokens" => model.max_prompt_tokens.map_or(Value::Null, |v| json!(v)),
        "max_output_tokens" => model.max_output_tokens.map_or(Value::Null, |v| json!(v)),
        "input_cost" => model.input_cost.map_or(Value::Null, |v| json!(v)),
        "cached_input_cost" => model.cached_input_cost.map_or(Value::Null, |v| json!(v)),
        "cache_write_cost" => model.cache_write_cost.map_or(Value::Null, |v| json!(v)),
        "output_cost" => model.output_cost.map_or(Value::Null, |v| json!(v)),
        "vision_llm_model_id" => model.vision_llm_model_id.map_or(Value::Null, |v| json!(v)),
        _ => Value::Null,
    }
}

/// Whether the cast value is nil (`allow_nil` skips the validation).
fn cast_is_nil(model: &LlmModel, attr: &str) -> bool {
    match attr {
        "max_prompt_tokens" => model.max_prompt_tokens.is_none(),
        "max_output_tokens" => model.max_output_tokens.is_none(),
        "input_cost" => model.input_cost.is_none(),
        "cached_input_cost" => model.cached_input_cost.is_none(),
        "cache_write_cost" => model.cache_write_cost.is_none(),
        "output_cost" => model.output_cost.is_none(),
        "vision_llm_model_id" => model.vision_llm_model_id.is_none(),
        _ => true,
    }
}

/// `validates attr, numericality: { greater_than(_or_equal_to): bound,
/// only_integer:, allow_nil: }`
fn validate_numericality(
    errors: &mut Errors<'_>,
    model: &LlmModel,
    raw: &Raw,
    attr: &str,
    bound: Option<(&str, f64)>,
    only_integer: bool,
    allow_nil: bool,
) {
    if allow_nil && cast_is_nil(model, attr) {
        return;
    }
    let value = numeric_value(model, raw, attr);
    let Some(number) = parse_number(&value) else {
        errors.add(attr, "not_a_number", None);
        return;
    };
    if only_integer && !is_integer(&value) {
        errors.add(attr, "not_an_integer", None);
        return;
    }
    if let Some((key, limit)) = bound {
        let ok = match key {
            "greater_than" => number > limit,
            _ => number >= limit,
        };
        if !ok {
            errors.add(attr, key, Some(&format!("{}", limit as i64)));
        }
    }
}

/// What the validations compare the model against.
pub struct ValidationContext<'a> {
    pub env: RailsEnv,
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
    /// The row as it was, for an update (`will_save_change_to_...?`).
    pub before: Option<&'a LlmModel>,
    pub requested_vision_mode: Option<&'a str>,
    /// `validate_associated_records_for_llm_quotas`: a new quota invalid.
    pub quotas_invalid: bool,
}

/// `blank?` of a string column.
fn blank(s: Option<&str>) -> bool {
    s.is_none_or(crate::ruby::is_blank)
}

/// The model's validations, in their declaration order (the quotas'
/// autosave check first: `has_many :llm_quotas` comes before them).
pub async fn validate(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    model: &LlmModel,
    raw: &Raw,
) -> Result<Vec<String>, AppError> {
    let mut errors = Errors::new(cx.i18n);
    if cx.quotas_invalid {
        errors.add("llm_quotas", "invalid", None);
    }
    let display_name = model.display_name.as_deref();
    if blank(display_name) {
        errors.add("display_name", "blank", None);
    } else if display_name.is_some_and(|d| d.chars().count() > 100) {
        errors.add_message(
            "display_name",
            &super::t_count(cx.i18n, "errors.messages.too_long", 100, &[]),
        );
    }
    if blank(Some(&model.tokenizer)) {
        errors.add("tokenizer", "blank", None);
    } else if !TOKENIZER_NAMES.contains(&model.tokenizer.as_str()) {
        errors.add("tokenizer", "inclusion", None);
    }
    if blank(Some(&model.provider)) {
        errors.add("provider", "blank", None);
    } else if !provider_names(cx.env).contains(&model.provider.as_str()) {
        errors.add("provider", "inclusion", None);
    }
    let endpoint = model.endpoint(cx.env);
    if endpoint.is_none_or(EndpointKind::requires_configured_url) && blank(model.url.as_deref()) {
        errors.add("url", "blank", None);
    }
    if blank(Some(&model.name)) {
        errors.add("name", "blank", None);
    }
    // api_key_or_secret_present
    if !model.seeded() && !endpoint.is_some_and(EndpointKind::supports_environment_credentials) {
        if let Some(secret_id) = model.ai_secret_id {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ai_secrets WHERE id = $1)")
                    .bind(secret_id)
                    .fetch_one(&mut *conn)
                    .await?;
            if !exists {
                errors.add_message(
                    "ai_secret_id",
                    &super::t(cx.i18n, "discourse_ai.llm_models.secret_not_found", &[]),
                );
            }
        } else if blank(model.api_key.as_deref()) {
            errors.add_message(
                "base",
                &super::t(cx.i18n, "discourse_ai.llm_models.secret_required", &[]),
            );
        }
    }
    validate_numericality(
        &mut errors,
        model,
        raw,
        "max_prompt_tokens",
        Some(("greater_than", 0.0)),
        false,
        false,
    );
    for attr in [
        "input_cost",
        "cached_input_cost",
        "cache_write_cost",
        "output_cost",
        "max_output_tokens",
    ] {
        validate_numericality(
            &mut errors,
            model,
            raw,
            attr,
            Some(("greater_than_or_equal_to", 0.0)),
            false,
            true,
        );
    }
    required_provider_params(conn, cx, model, &mut errors).await?;
    // user_association_is_legacy_only: the controller never assigns a user.
    valid_vision_configuration(conn, cx, model, &mut errors).await?;
    vision_dependents_require_native_vision(conn, cx, model, &mut errors).await?;
    if let Some(mode) = cx.requested_vision_mode
        && !["disabled", "delegated", "native"].contains(&mode)
    {
        errors.add("requested_vision_mode", "inclusion", None);
    }
    validate_numericality(
        &mut errors,
        model,
        raw,
        "vision_llm_model_id",
        None,
        true,
        true,
    );
    Ok(errors.messages)
}

/// `GOOGLE_VERTEX_AI_REGION_FORMAT`: /\A[a-z](?:[a-z0-9-]*[a-z0-9])?\z/
fn vertex_region(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && (b.len() == 1 || b[b.len() - 1] != b'-')
}

/// `GOOGLE_VERTEX_AI_PROJECT_ID_FORMAT`: /\A[a-z][a-z0-9-]{4,28}[a-z0-9]\z/
fn vertex_project_id(s: &str) -> bool {
    let b = s.as_bytes();
    (6..=30).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..b.len() - 1]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && (b[b.len() - 1].is_ascii_lowercase() || b[b.len() - 1].is_ascii_digit())
}

/// `required_provider_params`
async fn required_provider_params(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    model: &LlmModel,
    errors: &mut Errors<'_>,
) -> Result<(), AppError> {
    let lookup = async |conn: &mut PgConnection, key: &str| {
        model.lookup_custom_param(conn, cx.settings, key).await
    };
    let missing = |errors: &mut Errors<'_>, param: &str| {
        errors.add_message(
            "base",
            &super::t(
                cx.i18n,
                "discourse_ai.llm_models.missing_provider_param",
                &[("param", param)],
            ),
        );
    };
    let invalid = |errors: &mut Errors<'_>, param: &str| {
        errors.add_message(
            "base",
            &super::t(
                cx.i18n,
                "discourse_ai.llm_models.invalid_provider_param",
                &[("param", param)],
            ),
        );
    };
    let reasoning_mode = lookup(conn, "reasoning_mode").await?;
    if model.provider == OPEN_AI && reasoning_mode.as_ref().and_then(Value::as_str) == Some("pro") {
        if !model
            .url
            .as_deref()
            .unwrap_or_default()
            .contains("/v1/responses")
        {
            errors.add_message(
                "base",
                &super::t(
                    cx.i18n,
                    "discourse_ai.llm_models.reasoning_mode_requirements",
                    &[],
                ),
            );
        }
    } else if model.provider == BEDROCK {
        if !present(lookup(conn, "region").await?.as_ref()) {
            missing(errors, "region");
        }
        if !present(lookup(conn, "access_key_id").await?.as_ref())
            && !present(lookup(conn, "role_arn").await?.as_ref())
        {
            errors.add_message(
                "base",
                &super::t(cx.i18n, "discourse_ai.llm_models.bedrock_missing_auth", &[]),
            );
        }
    } else if model.provider == BEDROCK_CONVERSE {
        if !present(lookup(conn, "region").await?.as_ref()) {
            missing(errors, "region");
        }
    } else if model.provider == GOOGLE_VERTEX_AI {
        let region = lookup(conn, "region").await?;
        let project_id = lookup(conn, "project_id").await?;
        match region.as_ref().filter(|v| present(Some(v))) {
            None => missing(errors, "region"),
            Some(v) if !vertex_region(&value_to_s(v).unwrap_or_default()) => {
                invalid(errors, "region")
            }
            _ => {}
        }
        match project_id.as_ref().filter(|v| present(Some(v))) {
            None => missing(errors, "project_id"),
            Some(v) if !vertex_project_id(&value_to_s(v).unwrap_or_default()) => {
                invalid(errors, "project_id")
            }
            _ => {}
        }
    }
    Ok(())
}

/// `valid_vision_configuration`
async fn valid_vision_configuration(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    model: &LlmModel,
    errors: &mut Errors<'_>,
) -> Result<(), AppError> {
    let message = |key: &str| super::t(cx.i18n, &format!("discourse_ai.llm_models.{key}"), &[]);
    if cx.requested_vision_mode == Some("delegated") && model.vision_llm_model_id.is_none() {
        errors.add_message("vision_llm_model_id", &message("vision_model_required"));
        return Ok(());
    }
    if model.vision_enabled && model.vision_llm_model_id.is_some() {
        errors.add_message("base", &message("native_vision_cannot_delegate"));
        return Ok(());
    }
    let Some(target_id) = model.vision_llm_model_id else {
        return Ok(());
    };
    match LlmModel::find(conn, target_id).await? {
        None => errors.add_message("vision_llm_model_id", &message("vision_model_not_found")),
        Some(target) if model.id != 0 && target.id == model.id => errors.add_message(
            "vision_llm_model_id",
            &message("vision_model_cannot_be_self"),
        ),
        Some(target) if !target.native_vision() || target.vision_llm_model_id.is_some() => errors
            .add_message(
                "vision_llm_model_id",
                &message("vision_model_must_be_native"),
            ),
        Some(_) => {}
    }
    Ok(())
}

/// The display names of the models delegating their vision to `id`, in
/// order.
pub async fn vision_dependent_names(
    conn: &mut PgConnection,
    id: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let names: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT display_name FROM llm_models WHERE vision_llm_model_id = $1 ORDER BY display_name",
    )
    .bind(id)
    .fetch_all(conn)
    .await?;
    Ok(names.into_iter().map(Option::unwrap_or_default).collect())
}

/// `vision_dependents_require_native_vision`
async fn vision_dependents_require_native_vision(
    conn: &mut PgConnection,
    cx: &ValidationContext<'_>,
    model: &LlmModel,
    errors: &mut Errors<'_>,
) -> Result<(), AppError> {
    let Some(before) = cx.before else {
        return Ok(());
    };
    if before.vision_enabled == model.vision_enabled
        && before.vision_llm_model_id == model.vision_llm_model_id
    {
        return Ok(());
    }
    if model.vision_enabled && model.vision_llm_model_id.is_none() {
        return Ok(());
    }
    let names = vision_dependent_names(conn, model.id).await?;
    if !names.is_empty() {
        errors.add_message(
            "base",
            &super::t(
                cx.i18n,
                "discourse_ai.llm_models.vision_model_has_dependents",
                &[("models", &names.join(", "))],
            ),
        );
    }
    Ok(())
}

/// An llm_quotas row.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Quota {
    pub id: i64,
    pub group_id: i64,
    pub llm_model_id: i64,
    pub max_tokens: Option<i32>,
    pub max_usages: Option<i32>,
    /// `max_cost` as the numeric column's text.
    pub max_cost: Option<String>,
    pub duration_seconds: i32,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

pub const QUOTA_COLUMNS: &str = "id, group_id, llm_model_id, max_tokens, max_usages, \
     max_cost::text AS max_cost, duration_seconds, created_at, updated_at";

impl Quota {
    /// The model's quotas, by id (the association loads them without an
    /// ORDER BY, so cases compare them unordered).
    pub async fn for_model(
        conn: &mut PgConnection,
        model_id: i64,
    ) -> Result<Vec<Quota>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {QUOTA_COLUMNS} FROM llm_quotas WHERE llm_model_id = $1 ORDER BY id"
        ))
        .bind(model_id)
        .fetch_all(conn)
        .await
    }

    /// The model's quotas as a sequential scan reads them back (physical
    /// order), which is the order Rails' `llm_quotas.map(&:attributes)`
    /// sees and the staff log's quota summaries keep.
    pub async fn in_table_order(
        conn: &mut PgConnection,
        model_id: i64,
    ) -> Result<Vec<Quota>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {QUOTA_COLUMNS} FROM llm_quotas WHERE llm_model_id = $1 ORDER BY ctid"
        ))
        .bind(model_id)
        .fetch_all(conn)
        .await
    }
}

/// A quota as the controller's `quota_params` maps it: `group_id` and
/// `duration_seconds` cast with to_i, the limits only when given (blank is
/// nil).
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaParams {
    pub group_id: i64,
    pub max_tokens: Option<Option<i64>>,
    pub max_usages: Option<Option<i64>>,
    /// The raw `max_cost.presence`.
    pub max_cost: Option<Option<Value>>,
    pub duration_seconds: i64,
}

/// `to_i` of a param value.
fn to_i(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => crate::ruby::to_i(s),
        _ => 0,
    }
}

/// `quota_params`: None when `params[:ai_llm][:llm_quotas]` is blank.
pub fn quota_params(ai_llm: &Value) -> Result<Option<Vec<QuotaParams>>, AppError> {
    let given = ai_llm.get("llm_quotas");
    if !present(given) {
        return Ok(None);
    }
    let Some(Value::Array(items)) = given else {
        return Err(Unsupported("llm_quotas that are not a list").into());
    };
    let mut out = Vec::with_capacity(items.len());
    for quota in items {
        let Value::Object(q) = quota else {
            return Err(Unsupported("llm_quotas items that are not hashes").into());
        };
        let optional_integer =
            |key: &str| q.get(key).map(|v| present(Some(v)).then(|| to_i(Some(v))));
        out.push(QuotaParams {
            group_id: to_i(q.get("group_id")),
            max_tokens: optional_integer("max_tokens"),
            max_usages: optional_integer("max_usages"),
            max_cost: q
                .get("max_cost")
                .map(|v| present(Some(v)).then(|| v.clone())),
            duration_seconds: to_i(q.get("duration_seconds")),
        });
    }
    Ok(Some(out))
}

/// A quota's values after assignment: what LlmQuota validates and saves.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaValues {
    pub group_id: i64,
    pub max_tokens: Option<i64>,
    pub max_usages: Option<i64>,
    /// The raw max_cost (numericality reads it) and its decimal text.
    pub max_cost: Option<Value>,
    pub duration_seconds: i64,
}

impl QuotaValues {
    /// `build(params)` on a new quota, or `update!(params)` over `existing`.
    pub fn assign(existing: Option<&Quota>, p: &QuotaParams) -> QuotaValues {
        QuotaValues {
            group_id: p.group_id,
            max_tokens: match &p.max_tokens {
                Some(v) => *v,
                None => existing.and_then(|q| q.max_tokens.map(i64::from)),
            },
            max_usages: match &p.max_usages {
                Some(v) => *v,
                None => existing.and_then(|q| q.max_usages.map(i64::from)),
            },
            max_cost: match &p.max_cost {
                Some(v) => v.clone(),
                None => existing.and_then(|q| q.max_cost.clone()).map(Value::String),
            },
            duration_seconds: p.duration_seconds,
        }
    }

    /// LlmQuota's validations: full messages, in declaration order.
    pub fn errors(&self, i18n: &I18n) -> Vec<String> {
        let mut out = Vec::new();
        let t = |key: &str, count: Option<&str>| match count {
            Some(c) => super::t(i18n, &format!("errors.messages.{key}"), &[("count", c)]),
            None => super::t(i18n, &format!("errors.messages.{key}"), &[]),
        };
        // group_id presence: to_i never leaves it nil. llm_model_id is
        // there on update and set on save for a new one.
        if self.duration_seconds <= 0 {
            out.push(format!("Duration seconds {}", t("greater_than", Some("0"))));
        }
        if let Some(v) = self.max_tokens
            && v <= 0
        {
            out.push(format!("Max tokens {}", t("greater_than", Some("0"))));
        }
        if let Some(v) = self.max_usages
            && v <= 0
        {
            out.push(format!("Max usages {}", t("greater_than", Some("0"))));
        }
        if let Some(raw) = &self.max_cost {
            match parse_number(raw) {
                None => out.push(format!("Max cost {}", t("not_a_number", None))),
                Some(n) if n <= 0.0 => {
                    out.push(format!("Max cost {}", t("greater_than", Some("0"))))
                }
                Some(_) => {}
            }
        }
        if self.max_tokens.is_none() && self.max_usages.is_none() && self.max_cost.is_none() {
            out.push(super::t(i18n, "discourse_ai.errors.quota_required", &[]));
        }
        out
    }

    /// The max_cost the decimal column stores, as text for `::numeric`.
    pub fn max_cost_text(&self) -> Option<String> {
        self.max_cost.as_ref().map(|v| match v {
            Value::String(s) => crate::ruby::strip(s).to_string(),
            other => value_to_s(other).unwrap_or_default(),
        })
    }
}

/// The quota summary the staff log keeps (`quota_summary`).
pub fn quota_summary(
    group_id: i64,
    max_tokens: Option<i64>,
    max_usages: Option<i64>,
    max_cost: Option<&str>,
    duration_seconds: i64,
) -> String {
    let mut limits = Vec::new();
    if let Some(t) = max_tokens {
        limits.push(format!("{t} tokens"));
    }
    if let Some(u) = max_usages {
        limits.push(format!("{u} usages"));
    }
    if let Some(c) = max_cost {
        limits.push(format!("${} cost", super::decimal_to_s(c)));
    }
    limits.push(format!("{duration_seconds}s"));
    format!("Group {group_id}: {}", limits.join(", "))
}

/// LlmQuotaSerializer
pub async fn quota_json(conn: &mut PgConnection, q: &Quota) -> Result<Value, sqlx::Error> {
    let group_name: Option<String> = sqlx::query_scalar("SELECT name FROM groups WHERE id = $1")
        .bind(q.group_id)
        .fetch_optional(conn)
        .await?;
    Ok(json!({
        "id": q.id,
        "group_id": q.group_id,
        "llm_model_id": q.llm_model_id,
        "max_tokens": q.max_tokens,
        "max_usages": q.max_usages,
        "max_cost": q.max_cost.as_deref().map(super::decimal_to_s),
        "duration_seconds": q.duration_seconds,
        "group_name": group_name,
    }))
}

/// What LlmModelSerializer needs besides the model.
pub struct SerializeContext<'a> {
    pub urls: &'a crate::url::Urls<'a>,
    /// `scope[:llm_usage]`: LlmEnumerator.global_usage.
    pub usage: &'a HashMap<i64, Vec<Value>>,
    /// The credit associations an update left loaded.
    pub credits: Option<&'a credits::Loaded>,
}

/// LlmModelSerializer (root `ai_llm` added by the caller).
pub async fn model_json(
    conn: &mut PgConnection,
    cx: &SerializeContext<'_>,
    model: &LlmModel,
) -> Result<Value, AppError> {
    let seeded = model.seeded();
    let masked = |v: Option<&str>| {
        if seeded { json!("********") } else { json!(v) }
    };
    let api_key = if seeded {
        Some("********".to_string())
    } else {
        model.resolved_api_key(conn).await?
    };
    let loaded = cx.credits.cloned().unwrap_or_default();
    let allocation = match loaded.allocation {
        Some((a, _destroyed)) => Some(a),
        None => credits::allocation(conn, model.id).await?,
    };
    let allocation = match allocation {
        Some(a) => credits::allocation_json(conn, model.id, &a).await?,
        None => Value::Null,
    };
    let costs = match loaded.costs {
        Some(costs) => costs,
        None => credits::costs(conn, model.id).await?,
    };
    let costs: Vec<Value> = costs.iter().map(credits::cost_json).collect();
    let mut quotas = Vec::new();
    for q in Quota::for_model(conn, model.id).await? {
        quotas.push(quota_json(conn, &q).await?);
    }
    let user = match model.user_id {
        Some(user_id) => basic_user(conn, cx.urls, user_id).await?,
        None => Value::Null,
    };
    Ok(json!({
        "id": model.id,
        "display_name": model.display_name,
        "name": model.name,
        "provider": if seeded { "CDCK" } else { model.provider.as_str() },
        "max_prompt_tokens": model.max_prompt_tokens,
        "max_output_tokens": model.max_output_tokens,
        "tokenizer": model.tokenizer,
        "api_key": api_key,
        "ai_secret_id": model.ai_secret_id,
        "url": masked(model.url.as_deref()),
        "provider_params": model.provider_params,
        "vision_enabled": model.vision_enabled,
        "vision_mode": model.vision_mode(),
        "vision_llm_model_id": model.vision_llm_model_id,
        "input_cost": model.input_cost,
        "output_cost": model.output_cost,
        "cached_input_cost": model.cached_input_cost,
        "cache_write_cost": model.cache_write_cost,
        "used_by": cx.usage.get(&model.id).cloned().unwrap_or_default(),
        "seeded": seeded,
        "allowed_attachment_types": LlmModel::normalize_attachment_types(&model.allowed_attachment_types),
        "user": user,
        "llm_quotas": quotas,
        // `if: :include_credit_allocation?` is not an option AMS's has_one
        // and has_many take, so both keys are always there.
        "llm_credit_allocation": allocation,
        "llm_feature_credit_costs": costs,
    }))
}

/// BasicUserSerializer for the model's legacy bot user.
async fn basic_user(
    conn: &mut PgConnection,
    urls: &crate::url::Urls<'_>,
    user_id: i32,
) -> Result<Value, AppError> {
    let row: Option<(String, Option<String>, Option<i32>)> =
        sqlx::query_as("SELECT username, name, uploaded_avatar_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((username, name, uploaded_avatar_id)) = row else {
        return Ok(Value::Null);
    };
    let mut out = Map::new();
    out.insert("id".into(), json!(user_id));
    out.insert("username".into(), json!(username));
    if urls.settings.get("enable_names")?.truthy() {
        out.insert("name".into(), json!(name));
    }
    let avatar =
        crate::avatar::avatar_template(urls, user_id, &username, uploaded_avatar_id, None)?;
    out.insert("avatar_template".into(), json!(avatar));
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_types_are_normalized() {
        let given: Vec<String> = ["PDF", "markdown", "", " pdf ", "text", "htm"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            LlmModel::normalize_attachment_types(&given),
            ["pdf", "md", "txt", "html"]
        );
    }

    #[test]
    fn numbers_are_read_as_kernel_float_reads_them() {
        assert_eq!(kernel_float("12"), Some(12.0));
        assert_eq!(kernel_float(" 1_000.5 "), Some(1000.5));
        assert_eq!(kernel_float("1e3"), Some(1000.0));
        assert_eq!(kernel_float(".5"), Some(0.5));
        assert_eq!(kernel_float("abc"), None);
        assert_eq!(kernel_float("0x1A"), None);
        assert_eq!(kernel_float("5."), None);
        assert_eq!(kernel_float(""), None);
    }

    #[test]
    fn vertex_ids_follow_their_formats() {
        assert!(vertex_region("us-central1"));
        assert!(!vertex_region("us-central1-"));
        assert!(!vertex_region("1us"));
        assert!(vertex_project_id("my-project-1"));
        assert!(!vertex_project_id("short"));
        assert!(!vertex_project_id("Upper-case-id"));
    }

    #[test]
    fn legacy_create_maps_vision_enabled_to_a_mode() {
        let mut attrs = Map::new();
        attrs.insert("vision_enabled".into(), json!("true"));
        assert_eq!(normalize_vision_params(&mut attrs, None), None);
        assert_eq!(attrs["vision_enabled"], json!(true));
        assert_eq!(attrs["vision_llm_model_id"], Value::Null);

        let mut attrs = Map::new();
        attrs.insert("vision_mode".into(), Value::Null);
        assert_eq!(
            normalize_vision_params(&mut attrs, None),
            Some(String::new())
        );
    }

    #[test]
    fn dependent_params_fall_back_while_their_parent_is_off() {
        let fields: Map<String, Value> = serde_json::from_value(json!({
            "enable_reasoning": "checkbox",
            "adaptive_thinking": { "type": "checkbox", "depends_on": "enable_reasoning" },
            "effort": { "type": "enum", "values": ["default", "high"], "default": "default" },
        }))
        .unwrap();
        let mut params = vec![
            ("enable_reasoning".to_string(), json!(false)),
            ("adaptive_thinking".to_string(), json!(true)),
            ("effort".to_string(), json!("high")),
        ];
        sanitize_dependent_params(&mut params, &fields);
        assert_eq!(params[1].1, Value::Null);
        assert_eq!(params[2].1, json!("high"));
    }

    #[test]
    fn quota_summaries_read_as_rails_writes_them() {
        assert_eq!(
            quota_summary(10, Some(1000), None, Some("1.2500000000"), 86400),
            "Group 10: 1000 tokens, $1.25 cost, 86400s"
        );
    }
}
