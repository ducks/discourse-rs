//! What a completion is charged against: the group quotas
//! (`LlmQuota.check_quotas!` and `log_usage`, app/models/llm_quota.rb and
//! llm_quota_usage.rb) and a seeded model's daily credits
//! (`LlmCreditAllocation.check_credits!` and `deduct_credits!`,
//! llm_credit_allocation.rb, llm_credit_daily_usage.rb and
//! llm_feature_credit_cost.rb).

use chrono::NaiveDateTime;
use sqlx::PgConnection;

use super::llm_model::LlmModel;
use crate::AppError;
use crate::i18n::I18n;

/// `LlmQuotaUsage::QuotaExceededError`, which the callers do not rescue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuotaExceeded(pub String);

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QuotaExceeded {}

/// `LlmCreditAllocation::CreditLimitExceeded`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreditLimitExceeded;

impl std::fmt::Display for CreditLimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credit limit exceeded")
    }
}

impl std::error::Error for CreditLimitExceeded {}

#[derive(Debug, sqlx::FromRow)]
struct QuotaRow {
    id: i64,
    duration_seconds: i32,
    max_tokens: Option<i32>,
    max_usages: Option<i32>,
    max_cost: Option<String>,
}

/// `joins(:group).where(llm_model: llm).where(group: user.groups)`
async fn quotas_for(
    conn: &mut PgConnection,
    model: &LlmModel,
    user_id: i64,
) -> Result<Vec<QuotaRow>, AppError> {
    // A model not saved yet has no quotas (`where(llm_model: nil)`).
    if model.id == 0 {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        "SELECT q.id, q.duration_seconds, q.max_tokens, q.max_usages, q.max_cost::text AS max_cost \
         FROM llm_quotas q JOIN groups g ON g.id = q.group_id \
         WHERE q.llm_model_id = $1 \
           AND q.group_id IN (SELECT group_id FROM group_users WHERE user_id = $2) \
         ORDER BY q.id",
    )
    .bind(model.id)
    .bind(user_id as i32)
    .fetch_all(conn)
    .await?)
}

#[derive(Debug, sqlx::FromRow)]
struct Usage {
    id: i64,
    input_tokens_used: i32,
    output_tokens_used: i32,
    usages: i32,
    cost_used: String,
    reset_at: NaiveDateTime,
}

/// `LlmQuotaUsage.find_or_create_for(user:, llm_quota:)`, reset once its
/// window is over (`reset_if_needed!`).
async fn usage_for(
    conn: &mut PgConnection,
    user_id: i64,
    quota: &QuotaRow,
) -> Result<Usage, AppError> {
    let now = crate::clock::now_naive();
    let window = chrono::Duration::seconds(i64::from(quota.duration_seconds));
    sqlx::query(
        "INSERT INTO llm_quota_usages (user_id, llm_quota_id, input_tokens_used, \
            output_tokens_used, cache_read_tokens_used, cache_write_tokens_used, cost_used, \
            usages, started_at, reset_at, created_at, updated_at) \
         VALUES ($1, $2, 0, 0, 0, 0, 0, 0, $3, $4, $3, $3) \
         ON CONFLICT (user_id, llm_quota_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(quota.id)
    .bind(now)
    .bind(now + window)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE llm_quota_usages SET input_tokens_used = 0, output_tokens_used = 0, \
            cache_read_tokens_used = 0, cache_write_tokens_used = 0, cost_used = 0, usages = 0, \
            started_at = $3, reset_at = $4, updated_at = $3 \
         WHERE user_id = $1 AND llm_quota_id = $2 AND reset_at <= $3",
    )
    .bind(user_id)
    .bind(quota.id)
    .bind(now)
    .bind(now + window)
    .execute(&mut *conn)
    .await?;
    Ok(sqlx::query_as(
        "SELECT id, input_tokens_used, output_tokens_used, usages, cost_used::text AS cost_used, \
            reset_at FROM llm_quota_usages WHERE user_id = $1 AND llm_quota_id = $2",
    )
    .bind(user_id)
    .bind(quota.id)
    .fetch_one(conn)
    .await?)
}

/// `quota_exceeded?`: over the tokens, the usages or the cost.
async fn exceeded(
    conn: &mut PgConnection,
    quota: &QuotaRow,
    usage: &Usage,
) -> Result<bool, AppError> {
    let tokens = i64::from(usage.input_tokens_used) + i64::from(usage.output_tokens_used);
    if quota.max_tokens.is_some_and(|m| tokens > i64::from(m)) {
        return Ok(true);
    }
    if quota.max_usages.is_some_and(|m| usage.usages > m) {
        return Ok(true);
    }
    if let Some(max_cost) = &quota.max_cost {
        let over: bool = sqlx::query_scalar("SELECT $1::numeric > $2::numeric")
            .bind(&usage.cost_used)
            .bind(max_cost)
            .fetch_one(conn)
            .await?;
        return Ok(over);
    }
    Ok(false)
}

/// `LlmQuota.check_quotas!(llm, user)`: allowed when any of the user's
/// groups' quotas has room, else the first quota's error.
pub async fn check_quotas(
    conn: &mut PgConnection,
    i18n: &I18n,
    model: &LlmModel,
    user_id: Option<i64>,
) -> Result<(), AppError> {
    let Some(user_id) = user_id else {
        return Ok(());
    };
    let quotas = quotas_for(conn, model, user_id).await?;
    if quotas.is_empty() {
        return Ok(());
    }
    let mut first_error = None;
    for quota in &quotas {
        let usage = usage_for(conn, user_id, quota).await?;
        if !exceeded(conn, quota, &usage).await? {
            return Ok(());
        }
        if first_error.is_none() {
            let relative = crate::age_words::distance_of_time_in_words(
                i18n,
                "datetime.distance_in_words",
                usage.reset_at,
                crate::clock::now_naive(),
                false,
            );
            first_error = Some(super::t(
                i18n,
                "discourse_ai.errors.quota_exceeded",
                &[("relative_time", &relative)],
            ));
        }
    }
    Err(QuotaExceeded(first_error.unwrap_or_default()).into())
}

/// `LlmQuota.log_usage`: each of the user's groups' quotas counts the
/// call, its tokens and cost (`increment_usage!`, reset first when due).
#[allow(clippy::too_many_arguments)]
pub async fn log_usage(
    conn: &mut PgConnection,
    model: &LlmModel,
    user_id: Option<i64>,
    request_tokens: Option<i64>,
    response_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    estimated_cost: Option<&str>,
) -> Result<(), AppError> {
    let Some(user_id) = user_id else {
        return Ok(());
    };
    for quota in quotas_for(conn, model, user_id).await? {
        let usage = usage_for(conn, user_id, &quota).await?;
        sqlx::query(
            "UPDATE llm_quota_usages SET usages = usages + 1, \
                input_tokens_used = input_tokens_used + $2, \
                output_tokens_used = output_tokens_used + $3, \
                cache_read_tokens_used = cache_read_tokens_used + $4, \
                cache_write_tokens_used = cache_write_tokens_used + $5, \
                cost_used = cost_used + COALESCE($6::numeric, 0), updated_at = $7 \
             WHERE id = $1",
        )
        .bind(usage.id)
        .bind(request_tokens.unwrap_or(0) as i32)
        .bind(response_tokens.unwrap_or(0) as i32)
        .bind(cache_read_tokens.unwrap_or(0) as i32)
        .bind(cache_write_tokens.unwrap_or(0) as i32)
        .bind(estimated_cost)
        .bind(crate::clock::now_naive())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// `credit_system_enabled?`: a seeded model with an allocation.
async fn allocation(conn: &mut PgConnection, model: &LlmModel) -> Result<Option<i64>, AppError> {
    if !model.seeded() {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "SELECT daily_credits FROM llm_credit_allocations WHERE llm_model_id = $1",
    )
    .bind(model.id)
    .fetch_optional(conn)
    .await?)
}

/// `LlmFeatureCreditCost.credit_cost_for`: the feature's credits per
/// token, else the model's default, else 1.
async fn credit_cost_for(
    conn: &mut PgConnection,
    model: &LlmModel,
    feature_name: Option<&str>,
) -> Result<f64, AppError> {
    let Some(feature) = feature_name.filter(|f| !crate::ruby::is_blank(f)) else {
        return Ok(1.0);
    };
    let cost: Option<f64> = sqlx::query_scalar(
        "SELECT credits_per_token::float8 FROM llm_feature_credit_costs \
         WHERE llm_model_id = $1 AND feature_name = $2 LIMIT 1",
    )
    .bind(model.id)
    .bind(feature)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(c) = cost {
        return Ok(c);
    }
    let default: Option<f64> = sqlx::query_scalar(
        "SELECT credits_per_token::float8 FROM llm_feature_credit_costs \
         WHERE llm_model_id = $1 AND feature_name = 'default' LIMIT 1",
    )
    .bind(model.id)
    .fetch_optional(conn)
    .await?;
    Ok(default.unwrap_or(1.0))
}

/// `LlmCreditDailyUsage` for today (`Date.current`, the site's day).
async fn daily_used(conn: &mut PgConnection, model: &LlmModel) -> Result<i64, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT credits_used FROM llm_credit_daily_usages WHERE llm_model_id = $1 AND usage_date = $2",
    )
    .bind(model.id)
    .bind(crate::clock::now_naive().date())
    .fetch_optional(conn)
    .await?
    .unwrap_or(0))
}

/// `LlmCreditAllocation.check_credits!(llm_model, feature_name)`: a
/// feature that costs nothing passes; else the day's credits must not be
/// used up (`hard_limit_reached?`).
pub async fn check_credits(
    conn: &mut PgConnection,
    model: &LlmModel,
    feature_name: Option<&str>,
) -> Result<(), AppError> {
    let Some(daily_credits) = allocation(conn, model).await? else {
        return Ok(());
    };
    if feature_name.is_some_and(|f| !crate::ruby::is_blank(f))
        && credit_cost_for(conn, model, feature_name).await? == 0.0
    {
        return Ok(());
    }
    if daily_used(conn, model).await? >= daily_credits {
        return Err(CreditLimitExceeded.into());
    }
    Ok(())
}

/// `LlmCreditAllocation.deduct_credits!`: the call's tokens at the
/// feature's cost, rounded up, added to the day's usage (`increment!`,
/// which leaves updated_at as the row's creation set it).
pub async fn deduct_credits(
    conn: &mut PgConnection,
    model: &LlmModel,
    feature_name: Option<&str>,
    request_tokens: Option<i64>,
    response_tokens: Option<i64>,
) -> Result<(), AppError> {
    if allocation(conn, model).await?.is_none() {
        return Ok(());
    }
    let total = request_tokens.unwrap_or(0) + response_tokens.unwrap_or(0);
    let credits = (total as f64 * credit_cost_for(conn, model, feature_name).await?).ceil() as i64;
    let now = crate::clock::now_naive();
    sqlx::query(
        "INSERT INTO llm_credit_daily_usages (llm_model_id, usage_date, credits_used, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $4) \
         ON CONFLICT (llm_model_id, usage_date) \
         DO UPDATE SET credits_used = llm_credit_daily_usages.credits_used + EXCLUDED.credits_used",
    )
    .bind(model.id)
    .bind(now.date())
    .bind(credits)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}
