//! `AiApiAuditLog` (app/models/ai_api_audit_log.rb), the row every call to
//! a provider leaves, and `AiApiRequestStat.record_from_audit_log`
//! (app/models/ai_api_request_stat.rb), the usage stat made from it.

use chrono::NaiveDateTime;
use serde_json::Value;
use sqlx::PgConnection;

use super::llm_model::LlmModel;
use crate::AppError;

/// `AiApiAuditLog::Provider`
pub mod provider {
    pub const OPEN_AI: i32 = 1;
    pub const ANTHROPIC: i32 = 2;
    pub const HUGGING_FACE: i32 = 3;
    pub const GEMINI: i32 = 4;
    pub const VLLM: i32 = 5;
    pub const COHERE: i32 = 6;
    pub const OLLAMA: i32 = 7;
    pub const SAMBA_NOVA: i32 = 8;
    pub const MISTRAL: i32 = 9;
    pub const BEDROCK_CONVERSE: i32 = 11;
}

/// `AiApiAuditLog::CompletionState`
pub mod completion_state {
    pub const COMPLETE: i32 = 1;
    pub const TRUNCATED: i32 = 2;
    pub const EMPTY: i32 = 3;
}

/// An audit log being written (`AiApiAuditLog.new`, filled in as the call
/// goes).
#[derive(Debug, Clone, Default)]
pub struct AuditLog {
    pub provider_id: i32,
    pub user_id: Option<i64>,
    pub raw_request_payload: String,
    pub raw_response_payload: Option<String>,
    pub request_tokens: Option<i64>,
    pub response_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub reasoning_tokens: Option<i64>,
    pub feature_name: Option<String>,
    pub llm_id: Option<i64>,
    pub language_model: String,
    pub response_status: Option<i32>,
    pub request_attempts: Option<Value>,
    pub completion_state: Option<i32>,
    pub stop_reason: Option<String>,
    /// `estimated_cost`, as the decimal's text.
    pub estimated_cost: Option<String>,
    pub created_at: Option<NaiveDateTime>,
    pub updated_at: Option<NaiveDateTime>,
    pub duration_msecs: Option<i64>,
    pub time_to_first_token_msecs: Option<i64>,
    pub topic_id: Option<i64>,
    pub post_id: Option<i64>,
    pub feature_context: Option<Value>,
}

/// A log's answer cut short after it was written.
pub async fn mark_truncated(
    pool: &sqlx::PgPool,
    id: i64,
    stop_reason: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE ai_api_audit_logs SET completion_state = $2, stop_reason = $3, updated_at = $4 \
         WHERE id = $1",
    )
    .bind(id)
    .bind(completion_state::TRUNCATED as i16)
    .bind(stop_reason)
    .bind(crate::clock::now_naive())
    .execute(pool)
    .await?;
    Ok(())
}

/// `llm_model.estimated_cost_for_tokens(...)`: the cost of the tokens at
/// the model's per-million prices, as BigDecimal sums it, or nil when the
/// model has no costs configured (`costs_configured?`).
pub async fn estimated_cost(
    conn: &mut PgConnection,
    model: &LlmModel,
    request_tokens: Option<i64>,
    response_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
) -> Result<Option<String>, AppError> {
    let configured = model.input_cost.is_some()
        || model.output_cost.is_some()
        || model.cached_input_cost.is_some()
        || model.cache_write_cost.unwrap_or(0.0) != 0.0;
    if !configured {
        return Ok(None);
    }
    // `BigDecimal((cost || 0).to_s)`: the float as Ruby prints it.
    let cost = |c: Option<f64>| super::float_to_s(c.unwrap_or(0.0));
    let sum: String = sqlx::query_scalar(
        "SELECT (($1::numeric * $2::numeric) / 1000000 + ($3::numeric * $4::numeric) / 1000000 \
               + ($5::numeric * $6::numeric) / 1000000 + ($7::numeric * $8::numeric) / 1000000)::text",
    )
    .bind(request_tokens.unwrap_or(0).to_string())
    .bind(cost(model.input_cost))
    .bind(response_tokens.unwrap_or(0).to_string())
    .bind(cost(model.output_cost))
    .bind(cache_read_tokens.unwrap_or(0).to_string())
    .bind(cost(model.cached_input_cost))
    .bind(cache_write_tokens.unwrap_or(0).to_string())
    .bind(cost(model.cache_write_cost))
    .fetch_one(conn)
    .await?;
    Ok(Some(sum))
}

impl AuditLog {
    /// `log.save!`: the row inserted, its id.
    pub async fn insert(&self, conn: &mut PgConnection) -> Result<i64, AppError> {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO ai_api_audit_logs (provider_id, user_id, raw_request_payload, \
                raw_response_payload, request_tokens, response_tokens, cache_read_tokens, \
                cache_write_tokens, reasoning_tokens, feature_name, llm_id, language_model, \
                response_status, request_attempts, completion_state, stop_reason, \
                estimated_cost, created_at, updated_at, duration_msecs, \
                time_to_first_token_msecs, topic_id, post_id, feature_context) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14::jsonb, $15, \
                $16, $17::numeric, $18, $19, $20, $21, $22, $23, $24::jsonb) RETURNING id",
        )
        .bind(self.provider_id)
        .bind(self.user_id.map(|u| u as i32))
        .bind(&self.raw_request_payload)
        .bind(&self.raw_response_payload)
        .bind(self.request_tokens.map(|v| v as i32))
        .bind(self.response_tokens.map(|v| v as i32))
        .bind(self.cache_read_tokens.map(|v| v as i32))
        .bind(self.cache_write_tokens.map(|v| v as i32))
        .bind(self.reasoning_tokens.map(|v| v as i32))
        .bind(&self.feature_name)
        .bind(self.llm_id)
        .bind(&self.language_model)
        .bind(self.response_status)
        .bind(self.request_attempts.as_ref().map(Value::to_string))
        .bind(self.completion_state.map(|v| v as i16))
        .bind(&self.stop_reason)
        .bind(&self.estimated_cost)
        .bind(self.created_at)
        .bind(self.updated_at)
        .bind(self.duration_msecs.map(|v| v as i32))
        .bind(self.time_to_first_token_msecs.map(|v| v as i32))
        .bind(self.topic_id.map(|v| v as i32))
        .bind(self.post_id.map(|v| v as i32))
        // `feature_context.presence`
        .bind(
            self.feature_context
                .as_ref()
                .filter(|c| c.as_object().is_none_or(|o| !o.is_empty()))
                .map(Value::to_string),
        )
        .fetch_one(conn)
        .await?;
        Ok(id)
    }

    /// `AiApiRequestStat.record_from_audit_log(log, llm_model:)`: the
    /// stat row, bucketed at the log's creation. Rails only warns when it
    /// fails.
    pub async fn record_request_stat(
        &self,
        conn: &mut PgConnection,
        model: &LlmModel,
    ) -> Result<(), AppError> {
        let timestamp = self.created_at.unwrap_or_else(crate::clock::now_naive);
        // `estimated_cost_for`: the log's, else the model's for its tokens
        // (nil again when the model has no costs).
        let cost = match &self.estimated_cost {
            Some(c) => Some(c.clone()),
            None => {
                estimated_cost(
                    conn,
                    model,
                    self.request_tokens,
                    self.response_tokens,
                    self.cache_read_tokens,
                    self.cache_write_tokens,
                )
                .await?
            }
        };
        let llm_id = self.llm_id.or((model.id != 0).then_some(model.id));
        let inserted = sqlx::query(
            "INSERT INTO ai_api_request_stats (bucket_date, user_id, provider_id, llm_id, \
                language_model, feature_name, request_tokens, response_tokens, \
                cache_read_tokens, cache_write_tokens, estimated_cost, usage_count, rolled_up, \
                created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11::numeric, 1, FALSE, $1, $12)",
        )
        .bind(timestamp)
        .bind(self.user_id)
        .bind(self.provider_id)
        .bind(llm_id)
        .bind(&self.language_model)
        .bind(
            self.feature_name
                .as_deref()
                .filter(|f| !crate::ruby::is_blank(f)),
        )
        .bind(self.request_tokens.unwrap_or(0) as i32)
        .bind(self.response_tokens.unwrap_or(0) as i32)
        .bind(self.cache_read_tokens.unwrap_or(0) as i32)
        .bind(self.cache_write_tokens.unwrap_or(0) as i32)
        .bind(cost)
        .bind(crate::clock::now_naive())
        .execute(conn)
        .await;
        if let Err(e) = inserted {
            tracing::warn!("Failed to persist AiApiRequestStat: {e}");
        }
        Ok(())
    }
}

/// What a request to a model cost in dollars, over `ai_api_audit_logs logs`
/// and `llm_models`: the log's own estimate, else its tokens at the model's
/// prices.
const SPENDING: &str = "(COALESCE(logs.request_tokens, 0) * COALESCE(llm_models.input_cost, 0) \
     + COALESCE(logs.response_tokens, 0) * COALESCE(llm_models.output_cost, 0) \
     + COALESCE(logs.cache_read_tokens, 0) * COALESCE(llm_models.cached_input_cost, 0) \
     + COALESCE(logs.cache_write_tokens, 0) * COALESCE(llm_models.cache_write_cost, 0)) \
     / 1000000.0";

/// AiApiAuditLogSerializer, for the debug window.
pub async fn serialize(conn: &mut PgConnection, id: i64) -> Result<Value, AppError> {
    let mut log: Value = sqlx::query_scalar(
        "SELECT to_jsonb(log) FROM (SELECT logs.id, logs.provider_id, logs.user_id, \
            logs.request_tokens, logs.response_tokens, logs.cache_read_tokens, \
            logs.cache_write_tokens, logs.raw_request_payload, logs.raw_response_payload, \
            logs.topic_id, logs.post_id, logs.feature_name, logs.llm_id, logs.language_model, \
            logs.response_status, logs.request_attempts, logs.duration_msecs, \
            logs.time_to_first_token_msecs, \
            (SELECT max(o.id) FROM ai_api_audit_logs o \
              WHERE o.id < logs.id AND o.topic_id = logs.topic_id) AS prev_log_id, \
            (SELECT min(o.id) FROM ai_api_audit_logs o \
              WHERE o.id > logs.id AND o.topic_id = logs.topic_id) AS next_log_id \
          FROM ai_api_audit_logs logs WHERE logs.id = $1) log",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let (created_at, spending): (NaiveDateTime, Option<f64>) = sqlx::query_as(&format!(
        "SELECT logs.created_at, CASE \
            WHEN logs.estimated_cost IS NOT NULL THEN round(logs.estimated_cost, 6)::float8 \
            WHEN llm_models.input_cost IS NOT NULL OR llm_models.output_cost IS NOT NULL \
              OR llm_models.cached_input_cost IS NOT NULL \
              OR COALESCE(llm_models.cache_write_cost, 0) <> 0 THEN {SPENDING} END \
         FROM ai_api_audit_logs logs LEFT JOIN llm_models ON llm_models.id = logs.llm_id \
         WHERE logs.id = $1"
    ))
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let dollars = |v: Option<f64>| {
        v.map_or(Value::Null, |v| {
            crate::reports::float_json(crate::reports::round_to(v, 6))
        })
    };
    let decoded = super::audit_log_decoder::decode(log["raw_response_payload"].as_str());
    log["decoded_response"] = decoded.unwrap_or(Value::Null);
    log["created_at"] = crate::topic_list::time_json(created_at).into();
    log["spending"] = dollars(spending);

    // token_and_spending_stats
    let mut stats: (Value, Value, Value, Value, Value) = Default::default();
    if let Some(topic_id) = log["topic_id"].as_i64() {
        let sums: (i64, i64, i64, i64, Option<f64>) = sqlx::query_as(&format!(
            "SELECT COALESCE(SUM(logs.request_tokens), 0), COALESCE(SUM(logs.response_tokens), 0), \
                COALESCE(SUM(logs.cache_read_tokens), 0), \
                COALESCE(SUM(logs.cache_write_tokens), 0), \
                SUM(COALESCE(logs.estimated_cost, \
                  CASE WHEN llm_models.id IS NULL THEN NULL ELSE {SPENDING} END)) \
             FROM ai_api_audit_logs logs LEFT JOIN llm_models ON llm_models.id = logs.llm_id \
             WHERE logs.topic_id = $1"
        ))
        .bind(topic_id as i32)
        .fetch_one(conn)
        .await?;
        stats = (
            sums.0.into(),
            sums.1.into(),
            sums.2.into(),
            sums.3.into(),
            dollars(sums.4),
        );
    }
    log["conversation_request_tokens"] = stats.0;
    log["conversation_response_tokens"] = stats.1;
    log["conversation_cache_read_tokens"] = stats.2;
    log["conversation_cache_write_tokens"] = stats.3;
    log["conversation_spending"] = stats.4;
    Ok(log)
}
