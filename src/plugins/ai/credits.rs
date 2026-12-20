//! A seeded model's credit admin: `LlmCreditAllocation` (the hosted plan's
//! daily credits, app/models/llm_credit_allocation.rb) and
//! `LlmFeatureCreditCost` (credits per token by feature,
//! llm_feature_credit_cost.rb) as LlmModelSerializer embeds them
//! (LlmCreditAllocationSerializer, LlmFeatureCreditCostSerializer), and
//! AiLlmsController#update's `handle_credit_allocation_update` and
//! `handle_feature_credit_costs_update`.
//!
//! The update leaves the model's associations as ActiveRecord leaves them
//! for the serializer: a destroyed allocation is still the one loaded (its
//! usage gone with it), and costs deleted with `where(...).destroy_all`
//! are still in the loaded list beside the ones built.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::llm_model::Errors;
use crate::i18n::I18n;
use crate::{AppError, Unsupported};

/// A llm_credit_allocations row.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Allocation {
    pub id: i64,
    pub daily_credits: i64,
    pub soft_limit_percentage: i32,
}

/// A llm_feature_credit_costs row; `credits_per_token` as the decimal's
/// text.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct FeatureCost {
    pub id: i64,
    pub feature_name: String,
    pub credits_per_token: String,
}

/// What the update left loaded on the model, for the serializer; None
/// where the serializer loads the association itself.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    /// The allocation, and whether the update destroyed it.
    pub allocation: Option<(Allocation, bool)>,
    pub costs: Option<Vec<FeatureCost>>,
}

pub async fn allocation(
    conn: &mut PgConnection,
    model_id: i64,
) -> Result<Option<Allocation>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, daily_credits, soft_limit_percentage FROM llm_credit_allocations \
         WHERE llm_model_id = $1",
    )
    .bind(model_id)
    .fetch_optional(conn)
    .await
}

/// `llm_model.llm_feature_credit_costs`: no ORDER BY, read in id order as
/// Postgres returns a small table's rows.
pub async fn costs(
    conn: &mut PgConnection,
    model_id: i64,
) -> Result<Vec<FeatureCost>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, feature_name, credits_per_token::text AS credits_per_token \
         FROM llm_feature_credit_costs WHERE llm_model_id = $1 ORDER BY id",
    )
    .bind(model_id)
    .fetch_all(conn)
    .await
}

/// `daily_used`: today's LlmCreditDailyUsage (`Date.current`), else 0.
async fn daily_used(conn: &mut PgConnection, model_id: i64) -> Result<i64, sqlx::Error> {
    Ok(sqlx::query_scalar(
        "SELECT credits_used FROM llm_credit_daily_usages WHERE llm_model_id = $1 AND usage_date = $2",
    )
    .bind(model_id)
    .bind(crate::clock::now_naive().date())
    .fetch_optional(conn)
    .await?
    .unwrap_or(0))
}

/// Ruby's `Float#round(2)`.
fn round2(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// LlmCreditAllocationSerializer.
pub async fn allocation_json(
    conn: &mut PgConnection,
    model_id: i64,
    a: &Allocation,
) -> Result<Value, sqlx::Error> {
    let used = daily_used(conn, model_id).await?;
    let credits = a.daily_credits;
    let remaining = (credits - used).max(0);
    // `[x.round(2), 100].min` is the Integer 100 once usage passes it, and
    // `percentage_used` is the Integer 0 for no credits.
    let percentage_used = if credits == 0 {
        json!(0)
    } else {
        let p = round2(used as f64 / credits as f64 * 100.0);
        if p > 100.0 { json!(100) } else { json!(p) }
    };
    let percentage_remaining = if credits == 0 {
        json!(100.0)
    } else {
        let p = round2(remaining as f64 / credits as f64 * 100.0);
        if p < 0.0 { json!(0) } else { json!(p) }
    };
    let used_pct = percentage_used.as_f64().unwrap_or(0.0);
    let tomorrow = crate::clock::now_naive().date() + chrono::Duration::days(1);
    Ok(json!({
        "id": a.id,
        "daily_credits": credits,
        "daily_used": used,
        "credits_remaining": remaining,
        "percentage_used": percentage_used,
        "percentage_remaining": percentage_remaining,
        "next_reset_at": format!("{}T00:00:00.000Z", tomorrow.format("%Y-%m-%d")),
        "soft_limit_percentage": a.soft_limit_percentage,
        "soft_limit_reached": used_pct >= f64::from(a.soft_limit_percentage),
        "hard_limit_reached": used >= credits,
    }))
}

/// LlmFeatureCreditCostSerializer.
pub fn cost_json(c: &FeatureCost) -> Value {
    json!({
        "id": c.id,
        "feature_name": c.feature_name,
        "credits_per_token": super::decimal_to_s(&c.credits_per_token),
    })
}

/// `present?` of a param.
fn present(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !crate::ruby::is_blank(s),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        _ => true,
    }
}

/// A param's `to_i`.
fn to_i(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => crate::ruby::to_i(s),
        _ => 0,
    }
}

/// A param's `to_f`.
fn to_f(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => crate::ruby::to_f(s),
        _ => 0.0,
    }
}

/// A param's string as ActiveRecord casts it into a string column.
fn to_string(v: Option<&Value>) -> Option<String> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        Some(_) => None,
    }
}

/// `handle_credit_allocation_update(llm_model)`: a seeded model's
/// allocation saved from the params (`daily_credits` and
/// `soft_limit_percentage`, each `to_i`), or destroyed (with its daily
/// usage) when they are blank. The errors are update!'s RecordInvalid.
pub async fn update_allocation(
    conn: &mut PgConnection,
    i18n: &I18n,
    model_id: i64,
    given: &Value,
) -> Result<Result<Option<(Allocation, bool)>, Vec<String>>, AppError> {
    let existing = allocation(conn, model_id).await?;
    if !present(Some(given)) {
        let Some(a) = existing else {
            return Ok(Ok(None));
        };
        // dependent: :destroy on daily_usages.
        sqlx::query("DELETE FROM llm_credit_daily_usages WHERE llm_model_id = $1")
            .bind(model_id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM llm_credit_allocations WHERE id = $1")
            .bind(a.id)
            .execute(&mut *conn)
            .await?;
        return Ok(Ok(Some((a, true))));
    }
    let Value::Object(params) = given else {
        return Err(
            Unsupported("an llm_credit_allocation that is not a hash (Rails raises)").into(),
        );
    };
    let daily_credits = to_i(params.get("daily_credits"));
    let soft_limit = to_i(params.get("soft_limit_percentage"));
    let mut errors = Errors::new(i18n);
    if daily_credits <= 0 {
        errors.add_named("Daily credits", "greater_than", Some("0"));
    }
    if soft_limit < 0 {
        errors.add_named(
            "Soft limit percentage",
            "greater_than_or_equal_to",
            Some("0"),
        );
    } else if soft_limit > 100 {
        errors.add_named(
            "Soft limit percentage",
            "less_than_or_equal_to",
            Some("100"),
        );
    }
    if !errors.messages.is_empty() {
        return Ok(Err(errors.messages));
    }
    // The column is a bigint, the percentage an integer.
    let soft_limit = soft_limit as i32;
    let saved: Allocation = match existing {
        None => {
            sqlx::query_as(
                "INSERT INTO llm_credit_allocations (llm_model_id, daily_credits, \
                 soft_limit_percentage, created_at, updated_at) \
                 SELECT $1, $2, $3, at, at FROM clock_timestamp() AS at \
                 RETURNING id, daily_credits, soft_limit_percentage",
            )
            .bind(model_id)
            .bind(daily_credits)
            .bind(soft_limit)
            .fetch_one(&mut *conn)
            .await?
        }
        Some(a) if a.daily_credits == daily_credits && a.soft_limit_percentage == soft_limit => a,
        Some(a) => {
            sqlx::query_as(
                "UPDATE llm_credit_allocations SET daily_credits = $2, soft_limit_percentage = $3, \
                 updated_at = clock_timestamp() WHERE id = $1 \
                 RETURNING id, daily_credits, soft_limit_percentage",
            )
            .bind(a.id)
            .bind(daily_credits)
            .bind(soft_limit)
            .fetch_one(&mut *conn)
            .await?
        }
    };
    Ok(Ok(Some((saved, false))))
}

/// `handle_feature_credit_costs_update(llm_model)`: the features not given
/// are deleted, each given one saved (found by name or built), in order;
/// blank params delete them all. The list returned is the association as
/// the serializer then reads it.
pub async fn update_costs(
    conn: &mut PgConnection,
    i18n: &I18n,
    model_id: i64,
    given: &Value,
) -> Result<Result<Vec<FeatureCost>, Vec<String>>, AppError> {
    if !present(Some(given)) {
        sqlx::query("DELETE FROM llm_feature_credit_costs WHERE llm_model_id = $1")
            .bind(model_id)
            .execute(&mut *conn)
            .await?;
        return Ok(Ok(Vec::new()));
    }
    let Value::Array(items) = given else {
        return Err(
            Unsupported("llm_feature_credit_costs that are not a list (Rails raises)").into(),
        );
    };
    let mut params = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(cost) = item else {
            return Err(Unsupported("llm_feature_credit_costs items that are not hashes").into());
        };
        params.push((
            to_string(cost.get("feature_name")),
            to_f(cost.get("credits_per_token")),
        ));
    }
    // `existing_costs`: the association loaded, indexed by name (a later
    // duplicate name wins the index).
    let mut loaded = costs(conn, model_id).await?;
    let original = loaded.len();
    let new_names: Vec<String> = params.iter().filter_map(|(n, _)| n.clone()).collect();
    let gone: Vec<String> = loaded
        .iter()
        .map(|c| c.feature_name.clone())
        .filter(|n| !new_names.contains(n))
        .collect();
    sqlx::query(
        "DELETE FROM llm_feature_credit_costs WHERE llm_model_id = $1 AND feature_name = ANY($2)",
    )
    .bind(model_id)
    .bind(&gone)
    .execute(&mut *conn)
    .await?;
    for (name, credits) in params {
        let index = name.as_ref().and_then(|n| {
            loaded[..original]
                .iter()
                .rposition(|c| &c.feature_name == n)
        });
        let mut errors = Errors::new(i18n);
        let blank_name = name.as_deref().is_none_or(crate::ruby::is_blank);
        if blank_name {
            errors.add_named("Feature name", "blank", None);
        }
        if credits < 0.0 {
            errors.add_named("Credits per token", "greater_than_or_equal_to", Some("0"));
        }
        if !blank_name && index.is_none() {
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM llm_feature_credit_costs \
                 WHERE llm_model_id = $1 AND feature_name = $2)",
            )
            .bind(model_id)
            .bind(name.as_deref())
            .fetch_one(&mut *conn)
            .await?;
            if taken {
                errors.add_named("Feature name", "taken", None);
            }
        }
        if !errors.messages.is_empty() {
            return Ok(Err(errors.messages));
        }
        let name = name.unwrap_or_default();
        let credits_text = crate::ruby::float_to_s(credits);
        match index {
            Some(i) => {
                let row = &loaded[i];
                let changed: bool =
                    sqlx::query_scalar("SELECT $1::numeric IS DISTINCT FROM round($2::numeric, 4)")
                        .bind(&row.credits_per_token)
                        .bind(&credits_text)
                        .fetch_one(&mut *conn)
                        .await?;
                if changed {
                    loaded[i] = sqlx::query_as(
                        "UPDATE llm_feature_credit_costs SET credits_per_token = round($2::numeric, 4), \
                         updated_at = clock_timestamp() WHERE id = $1 \
                         RETURNING id, feature_name, credits_per_token::text AS credits_per_token",
                    )
                    .bind(row.id)
                    .bind(&credits_text)
                    .fetch_one(&mut *conn)
                    .await?;
                }
            }
            None => {
                let row: FeatureCost = sqlx::query_as(
                    "INSERT INTO llm_feature_credit_costs (llm_model_id, feature_name, \
                     credits_per_token, created_at, updated_at) \
                     SELECT $1, $2, round($3::numeric, 4), at, at FROM clock_timestamp() AS at \
                     RETURNING id, feature_name, credits_per_token::text AS credits_per_token",
                )
                .bind(model_id)
                .bind(&name)
                .bind(&credits_text)
                .fetch_one(&mut *conn)
                .await?;
                loaded.push(row);
            }
        }
    }
    Ok(Ok(loaded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_as_ruby_does() {
        assert_eq!(round2(100.0 / 3.0), 33.33);
        assert_eq!(round2(12.5), 12.5);
    }
}
