//! `AiTool` (app/models/ai_tool.rb): a custom tool an admin writes for the
//! agents, its validations and callbacks, its secret contracts and
//! bindings (`AiToolSecretBinding`), the presets the admin starts from,
//! and AiCustomToolSerializer.
//!
//! Running a tool's script (AiTool#runner, Rails' mini_racer) is not
//! ported: ROADMAP 202b lists it as an open question.

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::catalog;
use super::errors::{Errors, Numericality};
use crate::i18n::I18n;
use crate::plugins::ai::llm_model::{cast_integer, cast_string, permitted_scalar, value_to_s};
use crate::site_settings::{Definitions, SiteSettings};
use crate::url::Urls;
use crate::{AppError, Unsupported};

/// `CUSTOM_CONTEXT_HOOK` and `CUSTOM_SYSTEM_MESSAGE_HOOK`
const CUSTOM_CONTEXT_HOOK: &str = "customContext";
const CUSTOM_SYSTEM_MESSAGE_HOOK: &str = "customSystemMessage";

/// An ai_tools row.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct AiTool {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub summary: String,
    pub parameters: Value,
    pub script: String,
    pub created_by_id: i32,
    pub enabled: bool,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
    pub rag_chunk_tokens: i32,
    pub rag_chunk_overlap_tokens: i32,
    pub tool_name: String,
    pub rag_llm_model_id: Option<i64>,
    pub is_image_generation_tool: bool,
    pub secret_contracts: Value,
}

pub const COLUMNS: &str = "id, name, description, summary, parameters, script, created_by_id, \
     enabled, created_at, updated_at, rag_chunk_tokens, rag_chunk_overlap_tokens, tool_name, \
     rag_llm_model_id, is_image_generation_tool, secret_contracts";

/// The attributes as assigned, nil kept apart from the columns' NOT NULL
/// (a nil name fails presence before it reaches the database).
#[derive(Debug, Clone, Default)]
pub struct Draft {
    pub name: Option<String>,
    pub description: Option<String>,
    pub summary: Option<String>,
    pub script: Option<String>,
    pub tool_name: Option<String>,
    /// The raw values the numericality validations read.
    pub raw_chunk_tokens: Option<Value>,
    pub raw_overlap_tokens: Option<Value>,
}

impl AiTool {
    /// A tool not yet saved, with the columns' defaults.
    pub fn new(created_by_id: i32) -> AiTool {
        let now = crate::clock::now_naive();
        AiTool {
            id: 0,
            name: String::new(),
            description: String::new(),
            summary: String::new(),
            parameters: json!({}),
            script: String::new(),
            created_by_id,
            enabled: true,
            created_at: now,
            updated_at: now,
            rag_chunk_tokens: 374,
            rag_chunk_overlap_tokens: 10,
            tool_name: String::new(),
            rag_llm_model_id: None,
            is_image_generation_tool: false,
            secret_contracts: json!([]),
        }
    }

    pub fn draft(&self) -> Draft {
        Draft {
            name: Some(self.name.clone()),
            description: Some(self.description.clone()),
            summary: Some(self.summary.clone()),
            script: Some(self.script.clone()),
            tool_name: Some(self.tool_name.clone()),
            raw_chunk_tokens: None,
            raw_overlap_tokens: None,
        }
    }

    pub async fn find(conn: &mut PgConnection, id: i64) -> Result<Option<AiTool>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM ai_tools WHERE id = $1"))
            .bind(id)
            .fetch_optional(conn)
            .await
    }

    pub async fn all(conn: &mut PgConnection) -> Result<Vec<AiTool>, sqlx::Error> {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM ai_tools ORDER BY id"))
            .fetch_all(conn)
            .await
    }

    /// `function_call_name`: tool_name, or the name for tools saved
    /// before tool names.
    pub fn function_call_name(&self) -> &str {
        if crate::ruby::is_blank(&self.tool_name) {
            &self.name
        } else {
            &self.tool_name
        }
    }

    /// `signature`: the function name, description and parameters (a
    /// hash's pairs for a tool whose parameters are not a list).
    pub fn signature(&self) -> Value {
        let parameters = match &self.parameters {
            Value::Array(items) => Value::Array(items.clone()),
            Value::Object(o) => Value::Array(
                o.iter()
                    .map(|(k, v)| Value::Array(vec![json!(k), v.clone()]))
                    .collect(),
            ),
            _ => json!([]),
        };
        json!({
            "name": self.function_call_name(),
            "description": self.description,
            "parameters": parameters,
        })
    }

    /// `deferable?`: the script has no prompt hooks to run up front.
    pub fn deferable(&self) -> bool {
        !crate::ruby::is_blank(&self.script)
            && !self.script.contains(CUSTOM_CONTEXT_HOOK)
            && !self.script.contains(CUSTOM_SYSTEM_MESSAGE_HOOK)
    }

    /// `secret_aliases`
    pub fn secret_aliases(&self) -> Vec<String> {
        self.secret_contracts
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|c| c.as_object().map(contract_alias))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `secret_contract_for(alias).present?`
    fn declares(&self, alias: &str) -> bool {
        !alias.is_empty() && self.secret_aliases().iter().any(|a| a == alias)
    }
}

/// `contract.fetch("alias", contract[:alias]).to_s`
fn contract_alias(contract: &Map<String, Value>) -> String {
    contract
        .get("alias")
        .and_then(value_to_s)
        .unwrap_or_default()
}

/// The `ai_tool` params as `ai_tool_params` permits them, each present key
/// with its value as given.
#[derive(Debug, Clone, Default)]
pub struct Permitted {
    pub attrs: Map<String, Value>,
}

/// Why `ai_tool_params` raised instead (400s).
pub enum ParamsError {
    /// ActionController::ParameterMissing
    Missing,
    /// Discourse::InvalidParameters(:parameters)
    InvalidParameters,
}

/// Rails' deep_munge: nils dropped from arrays.
fn munge(items: &[Value]) -> Vec<Value> {
    items.iter().filter(|v| !v.is_null()).cloned().collect()
}

/// `permit(key: [fields..., enum: []])` of one hash: its permitted
/// scalars in the filter's order, then a list of scalars under `enum`.
fn permit_hash(o: &Map<String, Value>, fields: &[&str], with_enum: bool) -> Value {
    let mut out = Map::new();
    for field in fields {
        if let Some(v) = o.get(*field).filter(|v| permitted_scalar(v)) {
            out.insert(field.to_string(), v.clone());
        }
    }
    if with_enum && let Some(Value::Array(items)) = o.get("enum") {
        let items = munge(items);
        if items.iter().all(permitted_scalar) {
            out.insert("enum".into(), Value::Array(items));
        }
    }
    Value::Object(out)
}

/// Whether a hash is a `fields_for` style one (all keys integers).
fn fields_for_style(o: &Map<String, Value>) -> bool {
    !o.is_empty()
        && o.iter().all(|(k, v)| {
            let body = k.strip_prefix('-').unwrap_or(k);
            !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit()) && v.is_object()
        })
}

/// `permit(key: [...])` of a value: an array keeps its hashes, a hash is
/// permitted itself (or each of a fields_for hash's), a scalar is dropped.
fn permit_nested(v: &Value, fields: &[&str], with_enum: bool) -> Option<Value> {
    match v {
        Value::Array(items) => Some(Value::Array(
            munge(items)
                .iter()
                .filter_map(|el| el.as_object().map(|o| permit_hash(o, fields, with_enum)))
                .collect(),
        )),
        Value::Object(o) if fields_for_style(o) => Some(Value::Object(
            o.iter()
                .map(|(k, v)| {
                    let inner = v
                        .as_object()
                        .map_or(Value::Null, |o| permit_hash(o, fields, with_enum));
                    (k.clone(), inner)
                })
                .collect(),
        )),
        Value::Object(o) => Some(permit_hash(o, fields, with_enum)),
        _ => None,
    }
}

/// The scalar attributes `ai_tool_params` permits.
const SCALARS: [&str; 8] = [
    "name",
    "tool_name",
    "description",
    "script",
    "summary",
    "rag_chunk_tokens",
    "rag_chunk_overlap_tokens",
    "rag_llm_model_id",
];

/// `params.require(:ai_tool)`: present, else ParameterMissing.
pub fn require(params: &Map<String, Value>) -> Result<&Value, ParamsError> {
    match params.get("ai_tool") {
        Some(v) if catalog::present(v) => Ok(v),
        _ => Err(ParamsError::Missing),
    }
}

/// `ai_tool_params(editor:)`: `item_type` only for the editor and import;
/// for an update from the editor, a parameter whose enum holds lists keeps
/// the saved one's (refused when it has none).
pub fn permit(
    given: &Value,
    item_type: bool,
    editing: Option<&AiTool>,
) -> Result<Permitted, ParamsError> {
    let Value::Object(o) = given else {
        // A scalar `ai_tool`: `permit` on a String raises (a 500 in Rails).
        return Ok(Permitted::default());
    };
    let mut attrs = Map::new();
    for key in SCALARS {
        if let Some(v) = o.get(key).filter(|v| permitted_scalar(v)) {
            attrs.insert(key.to_string(), v.clone());
        }
    }
    let mut fields = vec!["name", "type", "description", "required"];
    if item_type {
        fields.push("item_type");
    }
    if let Some(p) = o
        .get("parameters")
        .and_then(|v| permit_nested(v, &fields, true))
    {
        attrs.insert("parameters".into(), p);
    }
    if let Some(c) = o
        .get("secret_contracts")
        .and_then(|v| permit_nested(v, &["alias"], false))
    {
        attrs.insert("secret_contracts".into(), c);
    }
    if let Some(tool) = editing
        && let (Some(Value::Array(raw)), Some(Value::Array(permitted))) =
            (o.get("parameters"), attrs.get_mut("parameters"))
    {
        let saved: Vec<&Map<String, Value>> = tool
            .parameters
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_object).collect())
            .unwrap_or_default();
        let key_of = |p: &Map<String, Value>| {
            ["name", "type", "item_type"].map(|k| p.get(k).cloned().unwrap_or(Value::Null))
        };
        let raw_hashes = munge(raw);
        let raw_hashes: Vec<&Map<String, Value>> = raw_hashes
            .iter()
            .filter_map(Value::as_object)
            .collect::<Vec<_>>();
        for (raw, parameter) in raw_hashes.iter().zip(permitted.iter_mut()) {
            let Some(Value::Array(e)) = raw.get("enum") else {
                continue;
            };
            if !e.iter().any(Value::is_array) {
                continue;
            }
            let Some(p) = parameter.as_object_mut() else {
                continue;
            };
            let want = key_of(p);
            // `index_by`: the last saved parameter with that key.
            let choices = saved
                .iter()
                .rev()
                .find(|s| key_of(s) == want)
                .and_then(|s| s.get("enum"))
                .filter(|c| c.as_array().is_some_and(|a| a.iter().any(Value::is_array)));
            let Some(choices) = choices else {
                return Err(ParamsError::InvalidParameters);
            };
            p.insert("enum".into(), choices.clone());
        }
    }
    Ok(Permitted { attrs })
}

/// `assign_attributes(permitted)` with the columns' casts.
pub fn assign(tool: &mut AiTool, draft: &mut Draft, permitted: &Permitted) {
    for (key, value) in &permitted.attrs {
        match key.as_str() {
            "name" => draft.name = cast_string(value),
            "tool_name" => draft.tool_name = cast_string(value),
            "description" => draft.description = cast_string(value),
            "script" => draft.script = cast_string(value),
            "summary" => draft.summary = cast_string(value),
            "rag_chunk_tokens" => {
                draft.raw_chunk_tokens = Some(value.clone());
                if let Some(i) = cast_integer(value) {
                    tool.rag_chunk_tokens = i as i32;
                }
            }
            "rag_chunk_overlap_tokens" => {
                draft.raw_overlap_tokens = Some(value.clone());
                if let Some(i) = cast_integer(value) {
                    tool.rag_chunk_overlap_tokens = i as i32;
                }
            }
            "rag_llm_model_id" => tool.rag_llm_model_id = cast_integer(value),
            "parameters" => tool.parameters = value.clone(),
            "secret_contracts" => tool.secret_contracts = value.clone(),
            _ => {}
        }
    }
    tool.name = draft.name.clone().unwrap_or_default();
    tool.tool_name = draft.tool_name.clone().unwrap_or_default();
    tool.description = draft.description.clone().unwrap_or_default();
    tool.script = draft.script.clone().unwrap_or_default();
    tool.summary = draft.summary.clone().unwrap_or_default();
}

/// AiTool's validations, in their declaration order.
pub async fn validate(
    conn: &mut PgConnection,
    i18n: &I18n,
    tool: &AiTool,
    draft: &Draft,
) -> Result<Vec<String>, AppError> {
    let mut e = Errors::new(i18n, "ai_tool");
    if e.presence("name", draft.name.as_deref()) {
        e.max_length("name", draft.name.as_deref(), 100);
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_tools WHERE name = $1 AND id <> $2)",
        )
        .bind(&tool.name)
        .bind(tool.id)
        .fetch_one(&mut *conn)
        .await?;
        if taken {
            e.add("name", "taken", &[]);
        }
    }
    if e.presence("tool_name", draft.tool_name.as_deref()) {
        e.max_length("tool_name", draft.tool_name.as_deref(), 100);
    }
    if e.presence("description", draft.description.as_deref()) {
        e.max_length("description", draft.description.as_deref(), 1000);
    }
    if e.presence("summary", draft.summary.as_deref()) {
        e.max_length("summary", draft.summary.as_deref(), 255);
    }
    if e.presence("script", draft.script.as_deref()) {
        e.max_length("script", draft.script.as_deref(), 100_000);
    }
    let chunk = draft
        .raw_chunk_tokens
        .clone()
        .unwrap_or(json!(tool.rag_chunk_tokens));
    e.numericality(
        "rag_chunk_tokens",
        &chunk,
        false,
        &Numericality {
            greater_than: Some(0.0),
            ..Default::default()
        },
    );
    let overlap = draft
        .raw_overlap_tokens
        .clone()
        .unwrap_or(json!(tool.rag_chunk_overlap_tokens));
    e.numericality(
        "rag_chunk_overlap_tokens",
        &overlap,
        false,
        &Numericality {
            greater_than_or_equal_to: Some(0.0),
            ..Default::default()
        },
    );
    // `format: { with: ALPHANUMERIC_PATTERN }` (a nil tool name is skipped
    // by no option, and fails as an empty one).
    let tool_name = draft.tool_name.as_deref().unwrap_or_default();
    if !alphanumeric(tool_name) {
        let message = super::super::t(i18n, "discourse_ai.tools.name.characters", &[]);
        e.add_message("tool_name", &message);
    }
    validate_parameters_enum(&mut e, &tool.parameters);
    validate_secret_contracts(&mut e, i18n, &tool.secret_contracts);
    Ok(e.messages)
}

/// `/\A[a-zA-Z0-9_]+\z/`
pub fn alphanumeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn validate_parameters_enum(e: &mut Errors<'_>, parameters: &Value) {
    let Value::Array(params) = parameters else {
        return;
    };
    for (index, param) in params.iter().enumerate() {
        let Some(p) = param.as_object() else {
            continue;
        };
        let Some(values) = p.get("enum") else {
            continue;
        };
        let name = p.get("name").and_then(value_to_s).unwrap_or_default();
        let items = match values {
            Value::Array(a) => a.clone(),
            // `empty?` of a string or hash; anything else raises in Rails.
            Value::String(s) if s.is_empty() => Vec::new(),
            Value::Object(o) if o.is_empty() => Vec::new(),
            _ => continue,
        };
        if items.is_empty() {
            e.add_message(
                "parameters",
                &format!("Parameter '{name}' at index {index}: enum cannot be empty"),
            );
            continue;
        }
        let mut unique: Vec<&Value> = Vec::new();
        for item in &items {
            if !unique.contains(&item) {
                unique.push(item);
            }
        }
        if unique.len() != items.len() {
            e.add_message(
                "parameters",
                &format!("Parameter '{name}' at index {index}: enum values must be unique"),
            );
        }
    }
}

fn validate_secret_contracts(e: &mut Errors<'_>, i18n: &I18n, contracts: &Value) {
    if !catalog::present(contracts) {
        return;
    }
    let t = |key: &str, args: &[(&str, &str)]| {
        super::super::t(
            i18n,
            &format!("discourse_ai.tools.secret_contracts.{key}"),
            args,
        )
    };
    let Value::Array(items) = contracts else {
        e.add_message("secret_contracts", &t("invalid_payload", &[]));
        return;
    };
    let mut aliases: Vec<String> = Vec::new();
    for (index, contract) in items.iter().enumerate() {
        let index = index.to_string();
        let Some(o) = contract.as_object() else {
            e.add_message(
                "secret_contracts",
                &t("invalid_contract", &[("index", &index)]),
            );
            continue;
        };
        let alias = contract_alias(o);
        if crate::ruby::is_blank(&alias) {
            e.add_message(
                "secret_contracts",
                &t("alias_required", &[("index", &index)]),
            );
            continue;
        }
        if alias.chars().count() > 100 {
            e.add_message(
                "secret_contracts",
                &t("alias_too_long", &[("alias", &alias)]),
            );
        }
        if !alphanumeric(&alias) {
            e.add_message(
                "secret_contracts",
                &t("alias_invalid", &[("alias", &alias)]),
            );
        }
        if aliases.contains(&alias) {
            e.add_message(
                "secret_contracts",
                &t("alias_not_unique", &[("alias", &alias)]),
            );
        } else {
            aliases.push(alias);
        }
    }
}

/// `validate_editor_tool_name!`: a changed tool name may not be a built-in
/// tool's (or a native one's) or another custom tool's, ignoring case.
/// The message when it is.
pub async fn validate_editor_tool_name(
    conn: &mut PgConnection,
    defs: &Definitions,
    settings: &SiteSettings,
    i18n: &I18n,
    tool: &AiTool,
    saved: Option<&AiTool>,
) -> Result<Option<String>, AppError> {
    if crate::ruby::is_blank(&tool.tool_name) {
        return Ok(None);
    }
    if let Some(saved) = saved {
        let current = if crate::ruby::is_blank(&saved.tool_name) {
            &saved.name
        } else {
            &saved.tool_name
        };
        if &tool.tool_name == current {
            return Ok(None);
        }
    }
    let normalized = tool.tool_name.to_lowercase();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(format!("discourse-ai-tool-name:{normalized}"))
        .execute(&mut *conn)
        .await?;
    let image_tools = catalog::custom_image_tools_exist(conn).await?;
    let mut e = Errors::new(i18n, "ai_tool");
    if catalog::reserved_tool_names(defs, settings, image_tools)?.contains(&normalized) {
        e.add("tool_name", "reserved", &[]);
    } else {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM ai_tools WHERE id <> $1 \
             AND LOWER(COALESCE(NULLIF(tool_name, ''), name)) = $2)",
        )
        .bind(tool.id)
        .bind(&normalized)
        .fetch_one(&mut *conn)
        .await?;
        if taken {
            e.add("tool_name", "taken", &[]);
        }
    }
    Ok(e.messages.into_iter().next())
}

/// `set_image_generation_tool_flag`: a prompt parameter, an upload created
/// and the custom raw set.
fn image_generation_tool(tool: &AiTool) -> bool {
    let prompt = tool.parameters.as_array().is_some_and(|ps| {
        ps.iter()
            .any(|p| p.get("name").and_then(Value::as_str) == Some("prompt"))
    });
    prompt && tool.script.contains("upload.create") && tool.script.contains("chain.setCustomRaw")
}

/// `save!` once valid: the before_save flag, the insert or (with the
/// before_update fragments reset when the chunking changed) the update.
pub async fn save(
    conn: &mut PgConnection,
    tool: &mut AiTool,
    saved: Option<&AiTool>,
) -> Result<(), AppError> {
    tool.is_image_generation_tool = image_generation_tool(tool);
    let now = crate::clock::now_naive();
    match saved {
        None => {
            tool.created_at = now;
            tool.updated_at = now;
            tool.id = sqlx::query_scalar(
                "INSERT INTO ai_tools (name, description, summary, parameters, script, \
                 created_by_id, enabled, created_at, updated_at, rag_chunk_tokens, \
                 rag_chunk_overlap_tokens, tool_name, rag_llm_model_id, \
                 is_image_generation_tool, secret_contracts) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8, $9, $10, $11, $12, $13, $14) \
                 RETURNING id",
            )
            .bind(&tool.name)
            .bind(&tool.description)
            .bind(&tool.summary)
            .bind(&tool.parameters)
            .bind(&tool.script)
            .bind(tool.created_by_id)
            .bind(tool.enabled)
            .bind(now)
            .bind(tool.rag_chunk_tokens)
            .bind(tool.rag_chunk_overlap_tokens)
            .bind(&tool.tool_name)
            .bind(tool.rag_llm_model_id)
            .bind(tool.is_image_generation_tool)
            .bind(&tool.secret_contracts)
            .fetch_one(&mut *conn)
            .await?;
        }
        Some(before) => {
            let unchanged = AiTool {
                updated_at: before.updated_at,
                ..tool.clone()
            };
            if &unchanged == before {
                return Ok(());
            }
            if tool.rag_chunk_tokens != before.rag_chunk_tokens
                || tool.rag_chunk_overlap_tokens != before.rag_chunk_overlap_tokens
            {
                sqlx::query(
                    "DELETE FROM rag_document_fragments WHERE target_type = 'AiTool' AND target_id = $1",
                )
                .bind(tool.id)
                .execute(&mut *conn)
                .await?;
            }
            tool.updated_at = now;
            sqlx::query(
                "UPDATE ai_tools SET name = $2, description = $3, summary = $4, parameters = $5, \
                 script = $6, rag_chunk_tokens = $7, rag_chunk_overlap_tokens = $8, tool_name = $9, \
                 rag_llm_model_id = $10, is_image_generation_tool = $11, secret_contracts = $12, \
                 updated_at = $13 WHERE id = $1",
            )
            .bind(tool.id)
            .bind(&tool.name)
            .bind(&tool.description)
            .bind(&tool.summary)
            .bind(&tool.parameters)
            .bind(&tool.script)
            .bind(tool.rag_chunk_tokens)
            .bind(tool.rag_chunk_overlap_tokens)
            .bind(&tool.tool_name)
            .bind(tool.rag_llm_model_id)
            .bind(tool.is_image_generation_tool)
            .bind(&tool.secret_contracts)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

/// A secret binding as the serializer shows it.
#[derive(Debug, Clone)]
pub struct Binding {
    pub alias: String,
    pub ai_secret_id: i64,
}

/// `secret_bindings`, by id.
pub async fn bindings(conn: &mut PgConnection, tool_id: i64) -> Result<Vec<Binding>, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT alias, ai_secret_id FROM ai_tool_secret_bindings WHERE ai_tool_id = $1 ORDER BY id",
    )
    .bind(tool_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(alias, ai_secret_id)| Binding {
            alias,
            ai_secret_id,
        })
        .collect())
}

/// `secret_bindings_params`: `Array(permit(secret_bindings: [:alias,
/// :ai_secret_id])[:secret_bindings])`.
pub fn binding_params(ai_tool: &Value) -> Result<Vec<Map<String, Value>>, AppError> {
    let Some(v) = ai_tool.get("secret_bindings") else {
        return Ok(Vec::new());
    };
    match permit_nested(v, &["alias", "ai_secret_id"], false) {
        None => Ok(Vec::new()),
        Some(Value::Array(items)) => Ok(items
            .into_iter()
            .filter_map(|i| match i {
                Value::Object(o) => Some(o),
                _ => None,
            })
            .collect()),
        // `Array(hash)` is its pairs, which the bindings then index with a
        // symbol (a TypeError in Rails).
        Some(_) => Err(Unsupported("secret bindings given as a hash (Rails raises)").into()),
    }
}

/// `replace_secret_bindings!`: the tool's bindings replaced by those with a
/// secret, each validated as AiToolSecretBinding validates it. The
/// messages of the first invalid one.
pub async fn replace_bindings(
    conn: &mut PgConnection,
    i18n: &I18n,
    tool: &AiTool,
    given: &[Map<String, Value>],
    created_by: i32,
) -> Result<Result<Vec<Binding>, Vec<String>>, AppError> {
    sqlx::query("DELETE FROM ai_tool_secret_bindings WHERE ai_tool_id = $1")
        .bind(tool.id)
        .execute(&mut *conn)
        .await?;
    let mut created: Vec<Binding> = Vec::new();
    for binding in given {
        let alias = binding
            .get("alias")
            .and_then(value_to_s)
            .unwrap_or_default();
        let secret_id = match binding.get("ai_secret_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if crate::ruby::is_blank(s) => None,
            Some(Value::Bool(false)) => None,
            Some(v) => Some(cast_integer(v).unwrap_or(0)),
        };
        let Some(secret_id) = secret_id else {
            continue;
        };
        let mut e = Errors::new(i18n, "ai_tool_secret_binding");
        if e.presence("alias", Some(&alias)) {
            e.max_length("alias", Some(&alias), 100);
        }
        if !alphanumeric(&alias) {
            let message = super::super::t(i18n, "discourse_ai.tools.name.characters", &[]);
            e.add_message("alias", &message);
        }
        if !alias.is_empty() && created.iter().any(|b| b.alias == alias) {
            e.add("alias", "taken", &[]);
        }
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM ai_secrets WHERE id = $1)")
                .bind(secret_id)
                .fetch_one(&mut *conn)
                .await?;
        if !exists {
            e.add_message(
                "ai_secret_id",
                &super::super::t(
                    i18n,
                    "discourse_ai.tools.secret_bindings.secret_not_found",
                    &[],
                ),
            );
        }
        if !alias.is_empty() && !tool.declares(&alias) {
            e.add_message(
                "alias",
                &super::super::t(
                    i18n,
                    "discourse_ai.tools.secret_bindings.alias_not_declared",
                    &[("alias", &alias)],
                ),
            );
        }
        if !e.is_empty() {
            return Ok(Err(e.messages));
        }
        let now = crate::clock::now_naive();
        sqlx::query(
            "INSERT INTO ai_tool_secret_bindings (ai_tool_id, alias, ai_secret_id, created_by_id, \
             created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $5)",
        )
        .bind(tool.id)
        .bind(&alias)
        .bind(secret_id)
        .bind(created_by)
        .bind(now)
        .execute(&mut *conn)
        .await?;
        created.push(Binding {
            alias,
            ai_secret_id: secret_id,
        });
    }
    Ok(Ok(created))
}

/// `prune_orphan_bindings!`: the bindings whose alias the tool no longer
/// declares.
pub async fn prune_orphan_bindings(
    conn: &mut PgConnection,
    tool: &AiTool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM ai_tool_secret_bindings WHERE ai_tool_id = $1 AND NOT (alias = ANY($2))",
    )
    .bind(tool.id)
    .bind(tool.secret_aliases())
    .execute(conn)
    .await?;
    Ok(())
}

/// `destroy`: the dependents (fragments, upload references, secret
/// bindings), then the row.
pub async fn destroy(conn: &mut PgConnection, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM rag_document_fragments WHERE target_type = 'AiTool' AND target_id = $1",
    )
    .bind(id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM upload_references WHERE target_type = 'AiTool' AND target_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM ai_tool_secret_bindings WHERE ai_tool_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM ai_tools WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `uploads` of a target (upload references), serialized.
pub async fn rag_uploads(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    urls: &Urls<'_>,
    target_type: &str,
    target_id: i64,
) -> Result<Vec<Value>, AppError> {
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT upload_id::int FROM upload_references WHERE target_type = $1 AND target_id = $2 \
         ORDER BY id",
    )
    .bind(target_type)
    .bind(target_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(crate::uploads::serialize(conn, settings, urls, id).await?);
    }
    Ok(out)
}

/// AiCustomToolSerializer: the bindings shown unless left out (export).
pub async fn serialize(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    urls: &Urls<'_>,
    tool: &AiTool,
    bindings: Option<&[Binding]>,
) -> Result<Value, AppError> {
    let mut out = Map::new();
    out.insert("id".into(), json!(tool.id));
    out.insert("name".into(), json!(tool.name));
    out.insert("tool_name".into(), json!(tool.tool_name));
    out.insert("description".into(), json!(tool.description));
    out.insert("summary".into(), json!(tool.summary));
    out.insert("parameters".into(), tool.parameters.clone());
    out.insert("script".into(), json!(tool.script));
    out.insert("secret_contracts".into(), tool.secret_contracts.clone());
    if let Some(bindings) = bindings {
        let list: Vec<Value> = bindings
            .iter()
            .map(|b| json!({ "alias": b.alias, "ai_secret_id": b.ai_secret_id }))
            .collect();
        out.insert("secret_bindings".into(), Value::Array(list));
    }
    out.insert("rag_chunk_tokens".into(), json!(tool.rag_chunk_tokens));
    out.insert(
        "rag_chunk_overlap_tokens".into(),
        json!(tool.rag_chunk_overlap_tokens),
    );
    out.insert("rag_llm_model_id".into(), json!(tool.rag_llm_model_id));
    out.insert("created_by_id".into(), json!(tool.created_by_id));
    out.insert(
        "created_at".into(),
        json!(crate::topics::list::time_json(tool.created_at)),
    );
    out.insert(
        "updated_at".into(),
        json!(crate::topics::list::time_json(tool.updated_at)),
    );
    let uploads = rag_uploads(conn, settings, urls, "AiTool", tool.id).await?;
    out.insert("rag_uploads".into(), Value::Array(uploads));
    Ok(Value::Object(out))
}

/// The custom tool scripts (lib/ai_tool_scripts).
mod scripts {
    macro_rules! script {
        ($path:literal) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/vendor/discourse/plugins/discourse-ai/lib/ai_tool_scripts/",
                $path
            ))
        };
    }
    pub const PREAMBLE: &str = script!("preamble.js");
    pub const BROWSE_WEB_JINA: &str = script!("presets/browse_web_jina.js");
    pub const EXCHANGE_RATE: &str = script!("presets/exchange_rate.js");
    pub const STOCK_QUOTE: &str = script!("presets/stock_quote.js");
    pub const EMPTY_TOOL: &str = script!("presets/empty_tool.js");
    pub const IMAGE_CUSTOM: &str = script!("presets/image_generation/custom.js");
    pub const IMAGE_OPENAI: &str = script!("presets/image_generation/openai.js");
    pub const IMAGE_GEMINI: &str = script!("presets/image_generation/gemini.js");
    pub const IMAGE_FLUX2: &str = script!("presets/image_generation/flux_2_bfl.js");
}

fn with_preamble(script: &str) -> String {
    format!("{}\n{script}", scripts::PREAMBLE)
}

/// `AiTool.image_urls_parameter`
fn image_urls_parameter() -> Value {
    json!({
        "name": "image_urls",
        "type": "array",
        "item_type": "string",
        "required": false,
        "description": "Optional array of image upload short URLs for image editing mode (e.g. upload://abc123def456.jpeg)",
    })
}

fn prompt_parameter(description: &str) -> Value {
    json!({ "name": "prompt", "type": "string", "required": true, "description": description })
}

/// `AiTool.openai_image_preset`
fn openai_image_preset(
    preset_id: &str,
    tool_name: &str,
    model: &str,
    model_name: &str,
    strength: &str,
) -> Value {
    json!({
        "preset_id": preset_id,
        "name": model_name,
        "provider": "OpenAI",
        "model_name": model_name,
        "tool_name": tool_name,
        "description": format!("Generate and edit images using OpenAI's {model_name}, best for {strength}"),
        "parameters": [
            prompt_parameter("The text prompt for image generation"),
            {
                "name": "size",
                "type": "string",
                "required": false,
                "description": "Image size: 1024x1024 (square), 1536x1024 (landscape) or 1024x1536 (portrait)",
            },
            {
                "name": "quality",
                "type": "string",
                "required": false,
                "description": "Image quality: low, medium, high or auto (default)",
            },
            image_urls_parameter(),
        ],
        "secret_contracts": [{ "alias": "openai_api_key" }],
        "script": format!("{}\nconst model = {};\n{}", scripts::PREAMBLE, json!(model), scripts::IMAGE_OPENAI),
        "summary": format!("Generate images with OpenAI {model_name}"),
        "category": "image_generation",
    })
}

/// `AiTool.gemini_image_preset`
fn gemini_image_preset(
    preset_id: &str,
    tool_name: &str,
    model: &str,
    name: &str,
    strength: &str,
) -> Value {
    json!({
        "preset_id": preset_id,
        "name": name,
        "provider": "Google",
        "model_name": name,
        "tool_name": tool_name,
        "description": format!("Generate and edit images using Google's {name}, best for {strength}"),
        "parameters": [
            prompt_parameter("The text prompt for image generation"),
            {
                "name": "aspect_ratio",
                "type": "string",
                "required": false,
                "description": "Aspect ratio such as 1:1 (default), 16:9, 9:16, 4:3, 3:4 or 21:9",
            },
            image_urls_parameter(),
        ],
        "secret_contracts": [{ "alias": "google_api_key" }],
        "script": format!("{}\nconst model = {};\n{}", scripts::PREAMBLE, json!(model), scripts::IMAGE_GEMINI),
        "summary": format!("Generate images with Google {name}"),
        "category": "image_generation",
    })
}

/// `AiTool.presets`, each with its localized `preset_name`.
pub fn presets(i18n: &I18n) -> Vec<Value> {
    let mut presets = vec![
        json!({
            "preset_id": "browse_web_jina",
            "name": "Browse Web",
            "tool_name": "browse_web",
            "description": "Browse the web as a markdown document",
            "parameters": [
                { "name": "url", "type": "string", "required": true, "description": "The URL to browse" },
            ],
            "script": with_preamble(scripts::BROWSE_WEB_JINA),
        }),
        json!({
            "preset_id": "exchange_rate",
            "name": "Exchange Rate",
            "tool_name": "exchange_rate",
            "description": "Get current exchange rates for various currencies",
            "parameters": [
                {
                    "name": "base_currency",
                    "type": "string",
                    "required": true,
                    "description": "The base currency code (e.g., USD, EUR)",
                },
                {
                    "name": "target_currency",
                    "type": "string",
                    "required": true,
                    "description": "The target currency code (e.g., EUR, JPY)",
                },
                { "name": "amount", "type": "number", "description": "Amount to convert eg: 123.45" },
            ],
            "script": with_preamble(scripts::EXCHANGE_RATE),
            "summary": "Get current exchange rates between two currencies",
        }),
        json!({
            "preset_id": "stock_quote",
            "name": "Stock Quote (AlphaVantage)",
            "tool_name": "stock_quote",
            "description": "Get real-time stock quote information using AlphaVantage API",
            "parameters": [
                {
                    "name": "symbol",
                    "type": "string",
                    "required": true,
                    "description": "The stock symbol (e.g., AAPL, GOOGL)",
                },
            ],
            "secret_contracts": [{ "alias": "alphavantage_api_key" }],
            "script": with_preamble(scripts::STOCK_QUOTE),
            "summary": "Get real-time stock quotes using AlphaVantage API",
        }),
        json!({ "preset_id": "image_generation_category", "is_category": true, "category": "image_generation" }),
        json!({
            "preset_id": "image_generation_custom",
            "name": "Custom",
            "tool_name": "image_generation_custom",
            "description": "Configure a custom image generation API",
            "parameters": [prompt_parameter("The text prompt for image generation")],
            "script": with_preamble(scripts::IMAGE_CUSTOM),
            "summary": "Custom image generation",
            "category": "image_generation",
        }),
        openai_image_preset(
            "image_generation_openai",
            "image_generation_openai",
            "gpt-image-2.6-flare",
            "GPT Image 2.6 Flare",
            "fast, high quality everyday images",
        ),
        openai_image_preset(
            "image_generation_openai_sunburst",
            "image_generation_openai_sunburst",
            "gpt-image-2.6-sunburst",
            "GPT Image 2.6 Sunburst",
            "detailed images and precise edits",
        ),
        gemini_image_preset(
            "image_generation_gemini",
            "image_generation_gemini",
            "gemini-nano-banana-2.1",
            "Nano Banana 2.1",
            "fast, efficient image generation and editing",
        ),
        gemini_image_preset(
            "image_generation_gemini_pro",
            "image_generation_gemini_pro",
            "gemini-3-pro-image",
            "Nano Banana Pro",
            "complex compositions and accurate text in images",
        ),
        json!({
            "preset_id": "image_generation_flux2",
            "name": "FLUX 2 Pro",
            "provider": "Black Forest Labs",
            "model_name": "FLUX 2 Pro",
            "tool_name": "image_generation_flux2",
            "description": "Generate and edit images using FLUX 2 Pro directly via Black Forest Labs API. Supports multi-image editing.",
            "parameters": [
                prompt_parameter("The text prompt for image generation or editing"),
                {
                    "name": "seed",
                    "type": "number",
                    "required": false,
                    "description": "Optional seed for reproducible results",
                },
                image_urls_parameter(),
            ],
            "secret_contracts": [{ "alias": "bfl_api_key" }],
            "script": with_preamble(scripts::IMAGE_FLUX2),
            "summary": "Generate and edit images with FLUX 2 Pro",
            "category": "image_generation",
        }),
        json!({ "preset_id": "empty_tool", "script": with_preamble(scripts::EMPTY_TOOL) }),
    ];
    for preset in &mut presets {
        let id = preset["preset_id"].as_str().unwrap_or_default().to_string();
        let name = catalog::t_or_missing(i18n, &format!("discourse_ai.tools.presets.{id}.name"));
        preset["preset_name"] = json!(name);
    }
    presets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_parameters_in_the_filters_order() {
        let given = json!({
            "name": "x",
            "enabled": false,
            "parameters": [
                { "enum": ["a", null, "b"], "required": true, "name": "p", "extra": 1, "item_type": "string" },
                "dropped",
            ],
            "secret_contracts": [{ "alias": "k", "other": 1 }],
        });
        let p = permit(&given, false, None).ok().unwrap();
        assert_eq!(
            serde_json::to_string(&p.attrs["parameters"]).unwrap(),
            r#"[{"name":"p","required":true,"enum":["a","b"]}]"#
        );
        assert_eq!(p.attrs["secret_contracts"], json!([{ "alias": "k" }]));
        assert!(!p.attrs.contains_key("enabled"));
    }

    #[test]
    fn signature_uses_the_name_for_old_tools() {
        let mut tool = AiTool::new(1);
        tool.name = "legacy".into();
        assert_eq!(tool.signature()["name"], "legacy");
        tool.tool_name = "fresh".into();
        assert_eq!(tool.signature()["name"], "fresh");
    }
}
