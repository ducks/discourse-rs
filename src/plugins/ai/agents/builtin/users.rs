//! Tools::ListUsers, over Agents::UserFinder.

use serde_json::{Map, Value, json};
use sqlx::{PgConnection, Postgres, QueryBuilder};

use super::counted;
use crate::AppError;
use crate::categories::serializer::GuardedCategory;
use crate::groups::can_see_group_and_members;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::bot::{Found, Invocation, integer};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::llm_model::cast_boolean;
use crate::posting::revise_topic::can_create_topic_on_category;
use crate::ruby::{is_blank, sanitize_sql_like, strip, to_i};
use crate::session::current::SessionUser;

const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 100;
const MAX_CATEGORY_PERMISSION_CANDIDATES: i64 = 500;

const SYSTEM_USER_ID: i32 = -1;

pub(super) async fn users(
    cx: &Cx<'_>,
    call: &Invocation,
    context: &BotContext,
) -> Result<Found, AppError> {
    let mut conn = cx.pool.acquire().await?;
    // `context.guardian || guardian`: whoever asks, whatever the agent's
    // options, or nobody's stand-in (`acting_user`).
    let guardian = match (&context.guardian, &context.user) {
        (Some(guardian), _) => guardian.clone(),
        (None, Some(user)) => Guardian::for_user(&mut conn, user).await?,
        (None, None) => match SessionUser::load(&mut conn, SYSTEM_USER_ID).await? {
            Some(system) => Guardian::for_user(&mut conn, &system).await?,
            None => Guardian::anonymous(),
        },
    };
    let (result, count) = match find(&mut conn, cx, &guardian, &call.parameters).await? {
        Err(error) => (json!({ "status": "error", "error": error }), 0),
        Ok(rows) => {
            let mut columns = vec!["id", "username", "active", "staged", "suspended", "real"];
            if cx.settings.get("enable_names")?.truthy() {
                columns.push("name");
            }
            if rows.is_empty() {
                columns.clear();
            }
            let count = rows.len();
            (json!({ "column_names": columns, "rows": rows }), count)
        }
    };
    Ok(Found {
        result,
        details: counted(cx, call, count, &[]),
        ..Found::default()
    })
}

fn string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `UserFinder#call`: the users' rows, or what was wrong.
async fn find(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    guardian: &Guardian,
    given: &Map<String, Value>,
) -> Result<Result<Vec<Value>, String>, AppError> {
    let limit = given.get("limit").map_or(DEFAULT_LIMIT, integer);
    if limit <= 0 {
        return Ok(Err("limit must be greater than 0".into()));
    }
    let limit = limit.min(MAX_LIMIT);
    let groups = match requested_groups(conn, guardian, given).await? {
        Ok(groups) => groups,
        Err(error) => return Ok(Err(error)),
    };
    let category = match requested_category(conn, cx, guardian, given).await? {
        Ok(category) => category,
        Err(error) => return Ok(Err(error)),
    };

    let names = cx.settings.get("enable_names")?.truthy();
    let anonymous = "EXISTS (SELECT 1 FROM anonymous_users a WHERE a.user_id = users.id)";
    let mut sql = QueryBuilder::<Postgres>::new(format!(
        "SELECT users.id, users.username, users.active, users.staged, \
         COALESCE(users.suspended_till > now(), false), NOT {anonymous}, users.name \
         FROM users WHERE users.id > 0"
    ));
    for column in ["active", "staged"] {
        if let Some(value) = given.get(column) {
            // One that casts to nil matches nobody.
            sql.push(format!(" AND users.{column} = "));
            sql.push_bind(cast_boolean(value));
        }
    }
    let on = |name: &str| given.get(name).map(|v| cast_boolean(v).unwrap_or(false));
    match on("suspended") {
        Some(true) => {
            sql.push(" AND users.suspended_till > now()");
        }
        Some(false) => {
            sql.push(" AND (users.suspended_till IS NULL OR users.suspended_till <= now())");
        }
        None => {}
    }
    match on("real") {
        Some(true) => {
            sql.push(format!(" AND NOT {anonymous}"));
        }
        Some(false) => {
            sql.push(format!(" AND {anonymous}"));
        }
        None => {}
    }
    let query = given.get("query").map(string).unwrap_or_default();
    let query = strip(&query);
    if !query.is_empty() {
        let like = format!("%{}%", sanitize_sql_like(&query.to_lowercase()));
        sql.push(" AND (users.username_lower LIKE ");
        sql.push_bind(like.clone());
        if names {
            sql.push(" OR users.name ILIKE ");
            sql.push_bind(like);
        }
        sql.push(")");
    }
    if !groups.is_empty() {
        sql.push(" AND users.id IN (SELECT user_id FROM group_users WHERE group_id = ANY(");
        sql.push_bind(groups);
        sql.push("))");
    }
    let candidates = match category {
        None => limit,
        Some(_) => (limit * 10).min(MAX_CATEGORY_PERMISSION_CANDIDATES),
    };
    sql.push(" ORDER BY users.username_lower LIMIT ");
    sql.push_bind(candidates);
    type Row = (i32, String, bool, bool, bool, bool, Option<String>);
    let found: Vec<Row> = sql.build_query_as().fetch_all(&mut *conn).await?;

    let mut rows = Vec::new();
    for (id, username, active, staged, suspended, real, name) in found {
        if rows.len() as i64 == limit {
            break;
        }
        if let Some(category) = &category
            && !may_post(conn, cx, id, category).await?
        {
            continue;
        }
        let mut row = vec![
            json!(id),
            json!(username),
            json!(active),
            json!(staged),
            json!(suspended),
            json!(real),
        ];
        if names {
            row.push(json!(name));
        }
        rows.push(Value::Array(row));
    }
    Ok(Ok(rows))
}

/// `Guardian.new(user).can_create?(Topic, category)`
async fn may_post(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    user_id: i32,
    category: &GuardedCategory,
) -> Result<bool, AppError> {
    let Some(user) = SessionUser::load(conn, user_id).await? else {
        return Ok(false);
    };
    let guardian = Guardian::for_user(conn, &user).await?;
    Ok(
        crate::categories::serializer::can_see(conn, cx.settings, &guardian, category).await?
            && can_create_topic_on_category(conn, cx.settings, &guardian, category.id).await?,
    )
}

/// `requested_groups`: one whose members can't be seen is not found.
async fn requested_groups(
    conn: &mut PgConnection,
    guardian: &Guardian,
    given: &Map<String, Value>,
) -> Result<Result<Vec<i32>, String>, AppError> {
    let asked: Vec<String> = match given.get("groups") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => list.iter().map(string).collect(),
        Some(one) => vec![string(one)],
    };
    let asked = asked.iter().flat_map(|names| names.split(','));
    let mut groups = Vec::new();
    let mut missing = Vec::new();
    for name in asked.map(strip).filter(|name| !is_blank(name)) {
        let by_id = name.bytes().all(|b| b.is_ascii_digit());
        // An automatic group answers to its English name too.
        let group: Option<(i32, i32, i32)> = sqlx::query_as(
            "SELECT id, visibility_level, members_visibility_level FROM groups \
             WHERE CASE WHEN $1 THEN id::text = ltrim($2, '0') OR (id = 0 AND ltrim($2, '0') = '') \
                   ELSE name = $2 OR id = $3 END \
             ORDER BY name = $2 DESC LIMIT 1",
        )
        .bind(by_id)
        .bind(name)
        .bind(crate::roles::automatic_group_id(name))
        .fetch_optional(&mut *conn)
        .await?;
        match group {
            Some((id, visibility, members))
                if can_see_group_and_members(conn, guardian, id, visibility, members).await? =>
            {
                groups.push(id);
            }
            _ => missing.push(name),
        }
    }
    if !missing.is_empty() {
        return Ok(Err(format!("Group not found: {}", missing.join(", "))));
    }
    Ok(Ok(groups))
}

async fn requested_category(
    conn: &mut PgConnection,
    cx: &Cx<'_>,
    guardian: &Guardian,
    given: &Map<String, Value>,
) -> Result<Result<Option<GuardedCategory>, String>, AppError> {
    let asked = ["category_id", "category_name"].map(|name| given.get(name).map(string));
    let Some(asked) = asked.into_iter().flatten().find(|v| !is_blank(v)) else {
        return Ok(Ok(None));
    };
    let id: Option<i32> = if to_i(&asked).to_string() == asked {
        i32::try_from(to_i(&asked)).ok()
    } else {
        sqlx::query_scalar(
            "SELECT id FROM categories WHERE name = $1 OR slug = $1 ORDER BY id LIMIT 1",
        )
        .bind(&asked)
        .fetch_optional(&mut *conn)
        .await?
    };
    let category = match id {
        Some(id) => GuardedCategory::load(conn, id).await?,
        None => None,
    };
    if let Some(category) = category
        && crate::categories::serializer::can_see(conn, cx.settings, guardian, &category).await?
    {
        return Ok(Ok(Some(category)));
    }
    Ok(Err("Category not found".into()))
}
