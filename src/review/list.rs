//! The review queue: ReviewablesController#index as `Reviewable.list_for`
//! pages it, each reviewable through its serializer (with
//! ReviewableSerializer): ReviewableFlaggedPostSerializer,
//! ReviewableQueuedPostSerializer (a post held for approval: its payload,
//! the raw cooked, the editable fields) and ReviewablePostSerializer
//! (review_every_post), with the records they side-load (users, topics,
//! scores, score types, bundled actions and their actions, notes,
//! histories, claims), and the meta the controller adds.
//!
//! Viewers see `Reviewable.viewable_by` (reviewables.rs). Refused: category
//! group moderators (before the list), user reviewables (must_approve_users)
//! and plugin ones on a page, the `ids`, date and additional filters, score
//! conversations, watched word scores without their words, reasons whose
//! text the restricted cook would change, posts the user deleted, potential
//! spam and illegal content (the delete user actions), bot users, and
//! content localization.

use std::collections::HashSet;

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::guardian::Guardian;
use crate::params;
use crate::plugins::ai::ai_bot::tool_approval::ToolAction;
use crate::pretty_text::Host;
use crate::topic_list::{Mode, TopicListSerializer, time_json};
use crate::topic_query::{TOPIC_COLUMNS, TopicRow};
use crate::url::Urls;
use crate::web_hooks::Payloads as Ctx;
use crate::{AppError, Unsupported};

/// `ReviewablesController::PER_PAGE`
const PER_PAGE: i64 = 10;

/// `Reviewable.statuses`
const STATUSES: [(&str, i32); 5] = [
    ("pending", 0),
    ("approved", 1),
    ("rejected", 2),
    ("ignored", 3),
    ("deleted", 4),
];
const APPROVED: i32 = 1;
const REJECTED: i32 = 2;

/// `ReviewableHistory.types[:transitioned]`
const HISTORY_TRANSITIONED: i32 = 1;

/// `ReviewableScore.types[:needs_approval]`
const NEEDS_APPROVAL_SCORE: i32 = 9;

/// `UserHistory.actions`
const SUSPEND_USER: i32 = 10;
const SILENCE_USER: i32 = 30;

/// Staff user custom fields plugins on the reference allow
/// (`allow_staff_user_custom_field`: discourse-events, discourse-user-notes),
/// each with its plugin's enabled setting: the register is filtered.
const PLUGIN_STAFF_USER_CUSTOM_FIELDS: [(&str, &str); 2] = [
    ("on_holiday", "discourse_events_enabled"),
    ("user_notes_count", "user_notes_enabled"),
];

/// The filters the controller echoes in `meta`, in its order.
const ECHOED: [&str; 10] = [
    "priority",
    "username",
    "reviewed_by",
    "claimed_by",
    "from_date",
    "to_date",
    "type",
    "sort_order",
    "flagged_by",
    "score_type",
];

/// How the request ends when it is not a page.
pub enum Listed {
    Page(Value),
    /// `Discourse::InvalidParameters` for the named param.
    InvalidParameter(&'static str),
}

/// A bound value for the list query.
enum Bind {
    Int(i64),
    Float(f64),
    Text(String),
}

/// `Reviewable.list_for`'s WHERE clause and joins, with its binds.
#[derive(Default)]
struct Query {
    joins: String,
    wheres: Vec<String>,
    binds: Vec<Bind>,
    /// A filter named a user that does not exist: `none`.
    none: bool,
}

impl Query {
    fn bind(&mut self, value: Bind) -> String {
        self.binds.push(value);
        format!("${}", self.binds.len())
    }

    fn sql(&self, select: &str, tail: &str) -> String {
        let wheres = if self.wheres.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", self.wheres.join(" AND "))
        };
        format!(
            "SELECT {select} FROM reviewables {} {wheres} {tail}",
            self.joins
        )
    }

    fn query<'q>(
        &'q self,
        sql: &'q str,
    ) -> sqlx::query::QueryScalar<'q, sqlx::Postgres, i64, sqlx::postgres::PgArguments> {
        let mut q = sqlx::query_scalar(sql);
        for b in &self.binds {
            q = match b {
                Bind::Int(v) => q.bind(*v),
                Bind::Float(v) => q.bind(*v),
                Bind::Text(v) => q.bind(v.clone()),
            };
        }
        q
    }
}

async fn user_id_by_username(
    conn: &mut PgConnection,
    username: &str,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
        .bind(username.to_lowercase())
        .fetch_optional(conn)
        .await
}

/// `Reviewable.min_score_for_priority(priority)`
async fn min_score(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    priority: Option<&str>,
) -> Result<f64, AppError> {
    let priority = match priority.filter(|p| !p.is_empty()) {
        Some(p) => p.to_string(),
        None => ctx.settings.get("reviewable_default_visibility")?.to_s(),
    };
    let id = match priority.as_str() {
        "low" => 0,
        "medium" => 5,
        "high" => 10,
        _ => return Ok(0.0),
    };
    let value: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM plugin_store_rows WHERE plugin_name = 'reviewables' AND key = $1",
    )
    .bind(format!("priority_{id}"))
    .fetch_optional(conn)
    .await?;
    Ok(value
        .flatten()
        .map(|v| crate::ruby::to_f(&v))
        .unwrap_or(0.0))
}

/// ReviewablesController#index.
pub async fn index(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    host: &Host,
    guardian: &Guardian,
    p: &Map<String, Value>,
) -> Result<Listed, AppError> {
    let s = ctx.settings;
    if guardian.is_anonymous() {
        return Err(Unsupported("the review queue for anonymous users").into());
    }
    if s.get("content_localization_enabled")?.truthy() {
        return Err(Unsupported("content localization in the review queue").into());
    }
    let text = |k: &str| p.get(k).and_then(params::scalar).filter(|v| !v.is_empty());
    let offset = text("offset").map(|v| crate::ruby::to_i(&v)).unwrap_or(0);

    // valid_filter_type?: a registered class's name, filtering on its
    // sti_name, or a plugin's Type option (custom_filter_type_options),
    // applying its filter with :all.
    use crate::plugins::workflows;
    let types = crate::reviewables::types(s)?;
    let workflows_on = workflows::enabled(s)?;
    let mut type_filter = None;
    let mut custom_clauses: Vec<workflows::Clause> = Vec::new();
    match text("type") {
        Some(t) if workflows_on && t == workflows::TYPE_FILTER_ID => {
            custom_clauses.extend(workflows::clause(
                workflows::Filter::WorkflowId,
                workflows::FilterValue::All,
            ));
        }
        Some(t) => match types.iter().find(|(class, _)| *class == t) {
            Some((_, sti)) => type_filter = Some(*sti),
            None => return Ok(Listed::InvalidParameter("type")),
        },
        None => {}
    }
    // custom_reason_filter_options: the plugins' Reason options.
    let reason_options = if workflows_on {
        workflows::reason_filter_options(&mut *conn).await?
    } else {
        Vec::new()
    };
    let status = p
        .get("status")
        .and_then(params::scalar)
        .unwrap_or_else(|| "pending".into());
    // by_status; problem_confirmed / no_problem_found (by_outcome) read the
    // status by type, since it means the opposite for approval-style ones.
    let mut outcome: Option<(i32, i32)> = None;
    let status_ids: Option<Vec<i32>> = match status.as_str() {
        "all" => None,
        "reviewed" => Some(STATUSES[1..].iter().map(|(_, i)| *i).collect()),
        "problem_confirmed" => {
            outcome = Some((REJECTED, APPROVED));
            None
        }
        "no_problem_found" => {
            outcome = Some((APPROVED, REJECTED));
            None
        }
        other => match STATUSES.iter().find(|(n, _)| *n == other) {
            Some((_, i)) => Some(vec![*i]),
            None => return Ok(Listed::InvalidParameter("status")),
        },
    };
    // ids: `where(id: ids)`, each cast as an integer column casts it (a
    // value that isn't one matches nothing).
    let ids_filter: Option<Vec<i64>> = match p.get("ids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(values)) => Some(
            values
                .iter()
                .filter_map(params::scalar)
                .filter_map(|v| v.trim().parse().ok())
                .collect(),
        ),
        Some(v) => Some(
            params::scalar(v)
                .and_then(|v| v.trim().parse().ok())
                .into_iter()
                .collect(),
        ),
    };
    if text("from_date").is_some() || text("to_date").is_some() {
        return Err(Unsupported("the review queue's date filters").into());
    }
    // additional_filters: the JSON's custom filter keys (sliced in the
    // order the filters registered), blank values dropped. Only
    // discourse-workflows' filters are ported. `sliced` keeps the blanks
    // for the next page's link.
    let mut additional = Map::new();
    let mut sliced = Map::new();
    if let Some(filters) = text("additional_filters") {
        let Some(sent) = serde_json::from_str::<Value>(&filters)
            .ok()
            .and_then(|v| v.as_object().cloned())
        else {
            return Err(Unsupported("additional_filters that aren't a JSON object").into());
        };
        if sent.keys().any(|k| {
            matches!(
                k.as_str(),
                "ai_triage_automation_id"
                    | "assigned_to"
                    | "ai_spam_false_negative"
                    | "ai_outcome"
                    | "ai_reason"
            )
        }) {
            return Err(Unsupported("discourse-ai's and discourse-assign's review filters").into());
        }
        for key in workflows::FILTER_KEYS {
            if let Some(v) = sent.get(key) {
                sliced.insert(key.into(), v.clone());
                if !json_blank(v) {
                    additional.insert(key.into(), v.clone());
                }
            }
        }
    }
    for (key, value) in &additional {
        if let Some(filter) = workflows::Filter::by_key(key) {
            custom_clauses.extend(workflows::clause(
                filter,
                workflows::FilterValue::Sent(value),
            ));
        }
    }
    let topic_id = p
        .get("topic_id")
        .and_then(params::scalar)
        .map(|v| crate::ruby::to_i(&v));
    let category_id = p
        .get("category_id")
        .and_then(params::scalar)
        .map(|v| crate::ruby::to_i(&v));

    let mut q = Query::default();
    // Reviewable.viewable_by(user)
    if let Some(v) = crate::reviewables::viewable_by(&mut *conn, s, guardian).await? {
        q.joins.push_str(v.joins);
        q.wheres.push(v.clause);
    }
    let order = match text("sort_order").as_deref() {
        Some("score_asc") => "reviewables.score ASC, reviewables.created_at DESC",
        Some("created_at") => "reviewables.created_at DESC, reviewables.score DESC",
        Some("created_at_asc") => "reviewables.created_at ASC, reviewables.score DESC",
        _ => "reviewables.score DESC, reviewables.created_at DESC",
    };
    let username_id = match text("username") {
        Some(u) => match user_id_by_username(&mut *conn, &u).await? {
            Some(id) => Some(id),
            None => {
                q.none = true;
                None
            }
        },
        None => None,
    };
    if let Some(ids) = &status_ids {
        let list = ids
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        q.wheres.push(format!("reviewables.status IN ({list})"));
    }
    if let Some((approval_style_status, other_status)) = outcome {
        // `type IN (:approval_style_types)` with an empty list is `IN (NULL)`.
        let types = crate::reviewables::approval_style_sql(s)?;
        let types = if types.is_empty() {
            "NULL".into()
        } else {
            types
        };
        q.wheres.push(format!(
            "((reviewables.status = {approval_style_status} AND reviewables.type IN ({types})) OR \
             (reviewables.status = {other_status} AND reviewables.type NOT IN ({types})))"
        ));
    }
    if let Some(ids) = &ids_filter {
        if ids.is_empty() {
            q.wheres.push("FALSE".into());
        } else {
            let list = ids
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            q.wheres.push(format!("reviewables.id IN ({list})"));
        }
    }
    if let Some(t) = type_filter {
        let b = q.bind(Bind::Text(t.to_string()));
        q.wheres.push(format!("reviewables.type = {b}"));
    }
    if let Some(id) = category_id {
        let b = q.bind(Bind::Int(id));
        q.wheres.push(format!("reviewables.category_id = {b}"));
    }
    if let Some(id) = topic_id {
        let b = q.bind(Bind::Int(id));
        q.wheres.push(format!("reviewables.topic_id = {b}"));
    }
    if let Some(name) = text("flagged_by") {
        match user_id_by_username(&mut *conn, &name).await? {
            Some(id) => {
                let b = q.bind(Bind::Int(id.into()));
                q.wheres.push(format!(
                    "EXISTS (SELECT 1 FROM reviewable_scores WHERE reviewable_scores.reviewable_id = reviewables.id \
                     AND reviewable_scores.user_id = {b})"
                ));
            }
            None => q.none = true,
        }
    }
    if let Some(score_type) = text("score_type") {
        // A plugin's Reason option applies its filter with its value.
        if let Some(option) = reason_options.iter().find(|o| o.id == score_type) {
            custom_clauses.extend(workflows::clause(
                option.filter,
                workflows::FilterValue::Sent(&json!(option.value)),
            ));
        } else {
            let b = q.bind(Bind::Int(crate::ruby::to_i(&score_type)));
            q.wheres.push(format!(
                "EXISTS (SELECT 1 FROM reviewable_scores WHERE reviewable_scores.reviewable_id = reviewables.id \
                 AND reviewable_scores.reviewable_score_type = {b})"
            ));
        }
    }
    for clause in custom_clauses {
        match clause {
            workflows::Clause::ScoreContextLike(context) => {
                let b = q.bind(Bind::Text(context));
                q.wheres.push(format!(
                    "EXISTS (SELECT 1 FROM reviewable_scores WHERE reviewable_scores.reviewable_id = reviewables.id \
                     AND reviewable_scores.context LIKE {b})"
                ));
            }
            workflows::Clause::ReviewAgent(agent_id) => {
                let b = q.bind(Bind::Int(agent_id));
                q.wheres.push(format!(
                    "reviewables.id IN (SELECT reviewable_id FROM discourse_workflows_reviewable_agents \
                     WHERE ai_agent_id = {b})"
                ));
            }
        }
    }
    if let Some(name) = text("reviewed_by") {
        match user_id_by_username(&mut *conn, &name).await? {
            Some(id) => q.joins.push_str(&format!(
                " INNER JOIN (SELECT reviewable_id FROM reviewable_histories \
                   WHERE reviewable_history_type = {HISTORY_TRANSITIONED} AND status <> 0 \
                   AND created_by_id = {id}) AS rh ON rh.reviewable_id = reviewables.id"
            )),
            None => q.none = true,
        }
    }
    if let Some(name) = text("claimed_by") {
        match user_id_by_username(&mut *conn, &name).await? {
            Some(id) => {
                q.joins.push_str(
                    " INNER JOIN reviewable_claimed_topics rct_filter \
                      ON rct_filter.topic_id = reviewables.topic_id",
                );
                q.wheres.push(format!("rct_filter.user_id = {id}"));
            }
            None => q.none = true,
        }
    }
    let min = min_score(&mut *conn, ctx, text("priority").as_deref()).await?;
    if min > 0.0 {
        let b = q.bind(Bind::Float(min));
        q.wheres.push(format!(
            "(reviewables.score >= {b} OR reviewables.force_review)"
        ));
    }
    if let Some(id) = username_id {
        q.wheres.push(format!(
            "((reviewables.target_id IS NULL AND reviewables.created_by_id = {id}) \
             OR (reviewables.target_created_by_id = {id}))"
        ));
    }
    q.wheres.push(format!(
        "reviewables.type IN ({})",
        crate::reviewables::sti_names_sql(s)?
    ));

    let (total, ids): (i64, Vec<i64>) = if q.none {
        (0, Vec::new())
    } else {
        let count_sql = q.sql("COUNT(*)", "");
        let total = q.query(&count_sql).fetch_one(&mut *conn).await?;
        let page_sql = q.sql(
            "reviewables.id",
            &format!("ORDER BY {order} LIMIT {PER_PAGE} OFFSET {}", offset.max(0)),
        );
        let ids = q.query(&page_sql).fetch_all(&mut *conn).await?;
        (total, ids)
    };

    let mut out = Out::default();
    let mut reviewables = Vec::new();
    for id in ids {
        reviewables
            .push(serialize(&mut *conn, ctx, guardian, id, &mut out, false, Some(host)).await?);
    }

    // meta: the filters as the controller holds them, then the rest.
    let mut meta = Map::new();
    meta.insert("ids".into(), p.get("ids").cloned().unwrap_or(Value::Null));
    meta.insert("status".into(), json!(status));
    meta.insert("category_id".into(), json!(category_id));
    meta.insert("topic_id".into(), json!(topic_id));
    meta.insert("additional_filters".into(), Value::Object(additional));
    for key in ECHOED {
        meta.insert(key.into(), p.get(key).cloned().unwrap_or(Value::Null));
    }
    meta.insert("total_rows_reviewables".into(), json!(total));
    meta.insert("types".into(), meta_types());
    meta.insert(
        "reviewable_types".into(),
        json!(
            types
                .iter()
                .map(|(class, _)| *class)
                .chain(workflows_on.then_some(workflows::TYPE_FILTER_ID))
                .collect::<Vec<_>>()
        ),
    );
    // Reviewable.unknown_types_and_sources: the pending types and sources
    // no registered type accounts for, unknown sources last.
    let mut unknown: Vec<(String, String)> = sqlx::query_as::<_, (String, String)>(
        "SELECT DISTINCT type, type_source FROM reviewables WHERE status = 0",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .filter(|(t, source)| {
        !types
            .iter()
            .any(|(_, sti)| sti == t && crate::reviewables::source_for(sti) == source)
    })
    .collect();
    unknown.sort_by(|a, b| ((a.1 == "unknown"), &a.1, &a.0).cmp(&((b.1 == "unknown"), &b.1, &b.0)));
    meta.insert(
        "unknown_reviewable_types_and_sources".into(),
        Value::Array(
            unknown
                .into_iter()
                .map(|(t, source)| json!({ "type": t, "source": source }))
                .collect(),
        ),
    );
    meta.insert("score_types".into(), {
        let mut score_types = meta_score_types(&mut *conn, ctx).await?;
        if let Value::Array(list) = &mut score_types {
            list.extend(
                reason_options
                    .iter()
                    .map(|o| json!({ "id": o.id, "name": o.name })),
            );
        }
        score_types
    });
    let (count, unseen) = crate::reviewables::staff_counts(&mut *conn, s, guardian).await?;
    meta.insert("reviewable_count".into(), json!(count));
    meta.insert("unseen_reviewable_count".into(), json!(unseen));
    if offset + PER_PAGE < total {
        meta.insert(
            "load_more_reviewables".into(),
            json!(load_more_path(ctx, &meta, &sliced, offset + PER_PAGE)),
        );
    }

    let any = !reviewables.is_empty();
    let mut doc = Map::new();
    doc.insert("reviewables".into(), Value::Array(reviewables));
    doc.insert("meta".into(), Value::Object(meta));
    if any {
        out.side_load(&mut doc);
    }
    doc.insert("__rest_serializer".into(), json!("1"));
    doc.insert(
        "extras".into(),
        json!({ "dsa_classification": crate::review::dsa::classification_options(ctx)? }),
    );
    Ok(Listed::Page(Value::Object(doc)))
}

/// `meta_types`
fn meta_types() -> Value {
    json!({
        "created_by": "user",
        "target_created_by": "user",
        "target_deleted_by": "user",
        "reviewed_by": "user",
        "claimed_by": "claimed_by",
    })
}

/// ReviewablesController#show, of one the viewer may see.
pub async fn show(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    host: &Host,
    guardian: &Guardian,
    id: i64,
) -> Result<Value, AppError> {
    if ctx.settings.get("content_localization_enabled")?.truthy() {
        return Err(Unsupported("content localization in the review queue").into());
    }
    let mut out = Out::default();
    let reviewable = serialize(conn, ctx, guardian, id, &mut out, false, Some(host)).await?;
    let mut doc = Map::new();
    out.side_load(&mut doc);
    doc.insert("reviewable".into(), reviewable);
    doc.insert("meta".into(), json!({ "types": meta_types() }));
    doc.insert("__rest_serializer".into(), json!("1"));
    doc.insert(
        "extras".into(),
        json!({ "dsa_classification": crate::review::dsa::classification_options(ctx)? }),
    );
    Ok(Value::Object(doc))
}

/// `blank?` for a parsed JSON value.
fn json_blank(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => true,
        Value::String(s) => crate::ruby::is_blank(s),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        _ => false,
    }
}

/// `review_path(filters.merge(offset:))`: the filters that hold a value,
/// sorted as `to_query` sorts them. Sent additional filters (blanks
/// included) ride along as their `to_json`, not as a hash.
fn load_more_path(
    ctx: &Ctx<'_>,
    meta: &Map<String, Value>,
    sliced: &Map<String, Value>,
    offset: i64,
) -> String {
    let mut pairs: Vec<(String, String)> = vec![("offset".into(), offset.to_string())];
    if !sliced.is_empty() {
        pairs.push((
            "additional_filters".into(),
            crate::plugins::local_dates::active_support_json(&Value::Object(sliced.clone())),
        ));
    }
    for key in [
        "ids",
        "status",
        "category_id",
        "topic_id",
        "additional_filters",
    ]
    .into_iter()
    .chain(ECHOED)
    {
        if key == "additional_filters" && !sliced.is_empty() {
            continue;
        }
        match meta.get(key) {
            // A hash's: key[name]=value for each.
            Some(Value::Object(values)) => {
                for (name, v) in values {
                    if let Some(v) = params::scalar(v) {
                        pairs.push((format!("{key}[{name}]"), v));
                    }
                }
            }
            // An array's `to_query`: key[]=value for each.
            Some(Value::Array(values)) => {
                for v in values.iter().filter_map(params::scalar) {
                    pairs.push((format!("{key}[]"), v));
                }
            }
            Some(v) => {
                if let Some(v) = params::scalar(v) {
                    pairs.push((key.to_string(), v));
                }
            }
            None => {}
        }
    }
    pairs.sort();
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish();
    format!("{}/review?{query}", ctx.config.globals.relative_url_root())
}

/// meta `score_types`: every score type but notify_user, with its title.
async fn meta_score_types(conn: &mut PgConnection, ctx: &Ctx<'_>) -> Result<Value, AppError> {
    let types = score_types(conn).await?;
    Ok(Value::Array(
        types
            .iter()
            .filter(|t| t.key != "notify_user")
            .map(|t| json!({ "id": t.id, "name": type_title(ctx, t) }))
            .collect(),
    ))
}

struct ScoreType {
    id: i64,
    key: String,
    name: String,
}

/// `ReviewableScore.types`: the flag types by position, then the score
/// types.
async fn score_types(conn: &mut PgConnection) -> Result<Vec<ScoreType>, sqlx::Error> {
    let rows: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id::bigint, name_key, name FROM flags WHERE id <> 2 ORDER BY score_type, position",
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(id, key, name)| ScoreType { id, key, name })
        .collect())
}

/// `ReviewableScore.type_title(type)`
fn type_title(ctx: &Ctx<'_>, t: &ScoreType) -> String {
    ctx.i18n
        .t(&format!("post_action_types.{}.title", t.key))
        .or_else(|| {
            ctx.i18n
                .t(&format!("reviewable_score_types.{}.title", t.key))
        })
        .map(str::to_string)
        .unwrap_or_else(|| t.name.clone())
}

/// The reviewable types the queue serializes: ReviewableFlaggedPost,
/// ReviewableQueuedPost, ReviewablePost (review_every_post), chat's
/// Chat::ReviewableMessage and discourse-ai's ReviewableAiToolAction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Flagged,
    Queued,
    Post,
    ChatMessage,
    ToolAction,
}

/// A Chat::ReviewableMessage's message (`chat_message`, with deleted).
#[derive(sqlx::FromRow)]
struct ChatMessage {
    id: i64,
    cooked: Option<String>,
    deleted_at: Option<NaiveDateTime>,
    chat_channel_id: i64,
}

/// `Chat::ReviewableMessageSerializer.payload_attributes`
const CHAT_MESSAGE_PAYLOAD: [&str; 3] =
    ["transcript_topic_id", "message_cooked", "message_uploads"];

/// `ReviewableAiToolActionSerializer.payload_attributes`
const TOOL_ACTION_PAYLOAD: [&str; 3] = ["agent_name", "reason", "llm_model_id"];

/// What a page side-loads, in the order the serializers add it.
#[derive(Default)]
struct Out {
    users: Vec<Value>,
    topics: Vec<Value>,
    scores: Vec<Value>,
    score_types: Vec<Value>,
    bundles: Vec<Value>,
    actions: Vec<Value>,
    notes: Vec<Value>,
    histories: Vec<Value>,
    claims: Vec<Value>,
}

impl Out {
    /// The roots beside the reviewables. One appears once a serializer adds
    /// to it: the reviewable's own associations with any reviewable, score
    /// types with a score, actions with a bundle.
    fn side_load(self, doc: &mut Map<String, Value>) {
        doc.insert("users".into(), Value::Array(self.users));
        doc.insert("topics".into(), Value::Array(self.topics));
        doc.insert("reviewable_scores".into(), Value::Array(self.scores));
        if !self.score_types.is_empty() {
            doc.insert("score_types".into(), Value::Array(self.score_types));
        }
        let bundled = !self.bundles.is_empty();
        doc.insert("bundled_actions".into(), Value::Array(self.bundles));
        if bundled {
            doc.insert("actions".into(), Value::Array(self.actions));
        }
        doc.insert("reviewable_notes".into(), Value::Array(self.notes));
        doc.insert("reviewable_histories".into(), Value::Array(self.histories));
        doc.insert("claimed_bies".into(), Value::Array(self.claims));
    }
}

/// One reviewable's side-loads: each user and topic once (AMS's
/// `unique_values` hold per serializer, so across reviewables they repeat).
#[derive(Default)]
struct Seen {
    users: HashSet<i32>,
    topics: HashSet<i32>,
    /// A web hook's payload: the root object alone, no side-loaded users.
    web_hook: bool,
}

impl Seen {
    /// Whether to side-load this user: the first time it is seen.
    fn user(&mut self, id: i32) -> bool {
        !self.web_hook && self.users.insert(id)
    }
}

#[derive(sqlx::FromRow)]
struct Reviewable {
    id: i64,
    #[sqlx(rename = "type")]
    kind: String,
    type_source: Option<String>,
    status: i32,
    created_by_id: i32,
    category_id: Option<i32>,
    topic_id: Option<i32>,
    score: f64,
    potential_spam: bool,
    potentially_illegal: Option<bool>,
    target_id: Option<i32>,
    target_type: Option<String>,
    target_created_by_id: Option<i32>,
    version: i32,
    created_at: NaiveDateTime,
    payload: Option<Value>,
}

#[derive(sqlx::FromRow)]
struct Post {
    id: i32,
    topic_id: i32,
    post_number: i32,
    cooked: String,
    raw: String,
    reply_count: i32,
    reply_to_post_number: Option<i32>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
    deleted_at: Option<NaiveDateTime>,
    deleted_by_id: Option<i32>,
    user_deleted: bool,
    hidden: bool,
    version: i32,
}

/// `reviewable.serializer` for one reviewable (ReviewableFlaggedPostSerializer,
/// ReviewableQueuedPostSerializer or ReviewablePostSerializer), its
/// side-loads added to `out`. `host` cooks a queued post's raw.
async fn serialize(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    id: i64,
    out: &mut Out,
    web_hook: bool,
    host: Option<&Host>,
) -> Result<Value, AppError> {
    let s = ctx.settings;
    let urls = Urls {
        config: ctx.config,
        settings: s,
    };
    let r: Reviewable = sqlx::query_as(
        "SELECT id, type, type_source, status, created_by_id, category_id, topic_id, score, potential_spam, \
                potentially_illegal, target_id, target_type, target_created_by_id, version, created_at, \
                payload::json AS payload \
         FROM reviewables WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    let kind = match r.kind.as_str() {
        "ReviewableFlaggedPost" => Kind::Flagged,
        "ReviewableQueuedPost" => Kind::Queued,
        "ReviewablePost" => Kind::Post,
        crate::reviewables::CHAT_MESSAGE => Kind::ChatMessage,
        crate::reviewables::AI_TOOL_ACTION => Kind::ToolAction,
        "ReviewableUser" => {
            return Err(Unsupported(
                "user reviewables (must_approve_users, suspect users) in the queue",
            )
            .into());
        }
        // The list holds the registered types alone.
        _ => return Err(Unsupported("reviewable types the port does not register").into()),
    };
    if web_hook && !matches!(kind, Kind::Flagged | Kind::ToolAction) {
        return Err(Unsupported("web hook payloads of queued and reviewed posts").into());
    }
    // A flagged post's delete user actions (only it reads the flags).
    if kind == Kind::Flagged && (r.potential_spam || r.potentially_illegal == Some(true)) {
        return Err(Unsupported("potential spam and illegal content in the queue").into());
    }
    let post: Option<Post> = match (r.target_type.as_deref(), r.target_id) {
        (Some("Post"), Some(target)) => {
            sqlx::query_as(
                "SELECT id, topic_id, post_number, cooked, raw, reply_count, reply_to_post_number, created_at, \
                        updated_at, deleted_at, deleted_by_id, user_deleted, hidden, version \
                 FROM posts WHERE id = $1",
            )
            .bind(target)
            .fetch_optional(&mut *conn)
            .await?
        }
        _ => None,
    };
    if post.as_ref().is_some_and(|p| p.user_deleted) {
        return Err(Unsupported("posts the user deleted in the queue").into());
    }
    let chat_message: Option<ChatMessage> =
        match (kind, r.target_id) {
            (Kind::ChatMessage, Some(target)) => sqlx::query_as(
                "SELECT id, cooked, deleted_at, chat_channel_id FROM chat_messages WHERE id = $1",
            )
            .bind(i64::from(target))
            .fetch_optional(&mut *conn)
            .await?,
            _ => None,
        };
    let tool_action = match kind {
        Kind::ToolAction => ToolAction::of(&mut *conn, r.id).await?,
        _ => None,
    };
    // `target`: Chat::Message is Trashable, so a trashed one is none.
    let chat_target = chat_message.as_ref().filter(|m| m.deleted_at.is_none());
    // target_deleted_by / target_deleted_at read target_post_with_deleted.
    let deleted_by = post.as_ref().and_then(|p| p.deleted_by_id);
    let target_deleted_at = post
        .as_ref()
        .and_then(|p| p.deleted_by_id.and(p.deleted_at));
    // target_post (with deleted), which a penalty may have been for.
    let target_post_id = post.as_ref().map(|p| p.id);
    // A web hook's serializer runs outside `with_deleted_content`: a
    // trashed post or topic is no target.
    let post = post.filter(|p| !web_hook || p.deleted_at.is_none());
    let topic: Option<TopicRow> = match r.topic_id {
        Some(tid) => sqlx::query_as(&format!(
            "SELECT {TOPIC_COLUMNS} FROM topics WHERE id = $1 AND (NOT $2 OR deleted_at IS NULL)"
        ))
        .bind(tid)
        .bind(web_hook)
        .fetch_optional(&mut *conn)
        .await?,
        None => None,
    };
    let author = match r.target_created_by_id {
        Some(uid) => Some(load_user(&mut *conn, ctx, uid).await?),
        None => None,
    };
    // author_penalties: AuthorPenalty.all_for(target_created_by,
    // target_post:, reviewable_id:).
    let penalties = match &author {
        Some(a) => author_penalties(&mut *conn, a).await?,
        None => Vec::new(),
    };

    let mut seen = Seen {
        web_hook,
        ..Seen::default()
    };
    let mut d = Map::new();
    d.insert("id".into(), json!(r.id));
    d.insert("type".into(), json!(r.kind));
    d.insert("type_source".into(), json!(r.type_source));
    if let Some(tid) = r.topic_id {
        d.insert("topic_id".into(), json!(tid));
    }
    let topic_url = match &topic {
        Some(t) => {
            let Some(slug) = &t.slug else {
                return Err(Unsupported("topics without a stored slug (Slug.for)").into());
            };
            Some(format!("{}/t/{slug}/{}", urls.base_url()?, t.id))
        }
        None => None,
    };
    if let Some(u) = &topic_url {
        d.insert("topic_url".into(), json!(u));
    }
    d.insert("target_type".into(), json!(r.target_type));
    // Chat::ReviewableMessageSerializer#target_id: `object.target&.id`.
    if kind == Kind::ChatMessage {
        d.insert("target_id".into(), json!(chat_target.map(|m| m.id)));
    } else {
        d.insert("target_id".into(), json!(r.target_id));
    }
    // target_url: `Discourse.base_url + post.url`, else the topic's URL.
    // Deleted content is loaded (`with_deleted_content`).
    let target_url = match (&post, &topic) {
        (Some(p), Some(t)) => {
            let slug = t.slug.as_deref().unwrap_or_default();
            Some(format!(
                "{}/t/{slug}/{}/{}",
                urls.base_url()?,
                p.topic_id,
                p.post_number
            ))
        }
        _ => topic_url.clone(),
    };
    if let Some(u) = &target_url {
        d.insert("target_url".into(), json!(u));
    }
    if r.target_type.as_deref() == Some("Post") {
        d.insert(
            "target_created_at".into(),
            json!(post.as_ref().map(|p| time_json(p.created_at))),
        );
    }
    // target_deleted_by / target_deleted_at (posts the user deleted are
    // refused above).
    if let Some(at) = target_deleted_at {
        d.insert("target_deleted_at".into(), json!(time_json(at)));
    }
    // topic_tags: when the viewer may see the topic's tags (can_see_tags?),
    // those visible to them (680364e5401).
    let can_see_tags = match &topic {
        Some(t) => {
            s.get("tagging_enabled")?.truthy()
                && (t.archetype != "private_message" || guardian.can_tag_pms(s)?)
        }
        None => false,
    };
    if can_see_tags {
        let visible = crate::tags::visible_tags_where(guardian, s)?;
        let tags: Vec<(i32, String, Option<String>)> = sqlx::query_as(&format!(
            "SELECT tags.id, tags.name, tags.slug FROM topic_tags JOIN tags ON tags.id = topic_tags.tag_id \
             WHERE topic_tags.topic_id = $1 AND {visible} ORDER BY topic_tags.id"
        ))
        .bind(r.topic_id)
        .fetch_all(&mut *conn)
        .await?;
        d.insert(
            "topic_tags".into(),
            Value::Array(
                tags.into_iter()
                    .map(|(id, name, slug)| json!({ "id": id, "name": name, "slug": slug }))
                    .collect(),
            ),
        );
    }
    if let Some(cid) = r.category_id {
        d.insert("category_id".into(), json!(cid));
    }
    d.insert("created_at".into(), json!(time_json(r.created_at)));
    // editable_fields (ReviewableQueuedPost#build_editable_fields; the
    // others have none), and can_edit from them.
    let editable = match kind {
        Kind::Queued if r.status == crate::reviewables::PENDING => {
            let mut fields = Vec::new();
            if r.topic_id.is_none() {
                fields.push(json!({ "id": "payload.title", "type": "text" }));
                if guardian.is_staff() {
                    fields.push(json!({ "id": "category_id", "type": "category" }));
                }
                fields.push(json!({ "id": "payload.tags", "type": "tags" }));
            }
            fields.push(json!({ "id": "payload.raw", "type": "editor" }));
            fields
        }
        _ => Vec::new(),
    };
    d.insert("can_edit".into(), json!(!editable.is_empty()));
    d.insert("score".into(), json!(r.score));
    d.insert("version".into(), json!(r.version));
    d.insert(
        "target_created_by_trust_level".into(),
        json!(author.as_ref().map(|a| a.trust_level)),
    );
    d.insert(
        "created_from_flag".into(),
        json!(matches!(kind, Kind::Flagged | Kind::ChatMessage)),
    );
    d.insert("status".into(), json!(r.status));
    d.insert(
        "approval_style".into(),
        json!(crate::reviewables::approval_style(&r.kind)),
    );
    if let Some(dsa) = super::dsa::statement_ids(&mut *conn, s, guardian, r.id).await? {
        d.insert("dsa_classification".into(), dsa);
    }
    match kind {
        Kind::Flagged | Kind::Post => match &post {
            // target_attributes: each when present.
            Some(p) => {
                for (key, value) in [
                    ("cooked", json!(p.cooked)),
                    ("raw", json!(p.raw)),
                    ("reply_count", json!(p.reply_count)),
                ] {
                    if !value.as_str().is_some_and(|v| v.trim().is_empty()) {
                        d.insert(key.into(), value);
                    }
                }
                if let Some(n) = p.reply_to_post_number {
                    d.insert("reply_to_post_number".into(), json!(n));
                }
                if kind == Kind::Flagged
                    && let Some(at) = p.deleted_at
                {
                    d.insert("deleted_at".into(), json!(time_json(at)));
                }
                d.insert("post_updated_at".into(), json!(time_json(p.updated_at)));
                d.insert("post_version".into(), json!(p.version));
            }
            None => {
                d.insert("blank_post".into(), json!(true));
                d.insert("post_updated_at".into(), Value::Null);
                d.insert("post_version".into(), Value::Null);
            }
        },
        Kind::Queued => {
            let payload = r.payload.as_ref();
            let field = |k: &str| payload.and_then(|p| p.get(k)).filter(|v| !v.is_null());
            // reply_to_post_number: the payload's, to_i, when present.
            if let Some(n) = field("reply_to_post_number").filter(|v| present(v)) {
                let n = match n {
                    Value::Number(n) => n.as_i64().unwrap_or_default(),
                    Value::String(s) => crate::ruby::to_i(s),
                    _ => return Err(Unsupported("a queued post's reply_to_post_number").into()),
                };
                d.insert("reply_to_post_number".into(), json!(n));
            }
            // fancy_title: the payload's title, escaped.
            let title = match field("title") {
                Some(Value::String(t)) => Some(crate::category_badge::html_escape(t)),
                Some(_) => return Err(Unsupported("a queued post's title that isn't text").into()),
                None => None,
            };
            d.insert("fancy_title".into(), json!(title));
            // cooked: PrettyText.cook(payload["raw"]).
            let cooked = match field("raw") {
                Some(Value::String(raw)) => {
                    let host =
                        host.ok_or(Unsupported("cooking a queued post outside the queue"))?;
                    Some(
                        crate::pretty_text::cook(
                            host,
                            raw,
                            &crate::pretty_text::MarkdownOptions::default(),
                        )
                        .await?,
                    )
                }
                Some(_) => return Err(Unsupported("a queued post's raw that isn't text").into()),
                None => None,
            };
            d.insert("cooked".into(), json!(cooked));
        }
        // target_attributes :cooked, when present.
        Kind::ChatMessage => {
            if let Some(cooked) = chat_target
                .and_then(|m| m.cooked.as_deref())
                .filter(|c| !c.trim().is_empty())
            {
                d.insert("cooked".into(), json!(cooked));
            }
        }
        // target_attributes, each when present, then the post's cooked.
        Kind::ToolAction => {
            let mut cooked: Option<String> = None;
            if let Some(a) = &tool_action {
                d.insert("tool_name".into(), json!(a.tool_name));
                if a.tool_parameters.as_object().is_some_and(|p| !p.is_empty()) {
                    d.insert("tool_parameters".into(), a.tool_parameters.clone());
                }
                if let Some(post_id) = a.post_id {
                    d.insert("post_id".into(), json!(post_id));
                    cooked = sqlx::query_scalar(
                        "SELECT cooked FROM posts WHERE id = $1 AND (NOT $2 OR deleted_at IS NULL)",
                    )
                    .bind(post_id)
                    .bind(web_hook)
                    .fetch_optional(&mut *conn)
                    .await?;
                }
                d.insert("bot_user_id".into(), json!(a.bot_user_id));
                d.insert("ai_agent_id".into(), json!(a.ai_agent_id));
            }
            d.insert("cooked".into(), json!(cooked));
        }
    }
    if topic.is_none() {
        d.insert("removed_topic_id".into(), json!(r.topic_id));
    }
    // The target's id under a good name (`post_id`).
    if let Some(p) = &post {
        d.insert("post_id".into(), json!(p.id));
    }
    if let Some(m) = chat_target {
        d.insert("chatmessage_id".into(), json!(m.id));
    }
    if tool_action.is_some() {
        d.insert("aitoolaction_id".into(), json!(r.target_id));
    }
    // payload_attributes, sliced in their order; raw_email for those who
    // may see raw emails.
    if kind == Kind::Queued {
        let mut payload = Map::new();
        let stored = r.payload.as_ref().and_then(Value::as_object);
        let raw_emails = guardian.in_setting_groups(s, "view_raw_email_allowed_groups")?;
        for key in QUEUED_PAYLOAD {
            if key == "raw_email" && !raw_emails {
                continue;
            }
            if let Some(v) = stored.and_then(|p| p.get(key)) {
                payload.insert(key.into(), v.clone());
            }
        }
        // ReviewableQueuedPostSerializer: the tags the viewer may see
        // (visible_tag_names, 680364e5401).
        if payload.get("tags").is_some_and(Value::is_array) {
            let names = crate::tagging::visible_payload_tag_names(
                &mut *conn,
                s,
                guardian,
                r.payload.as_ref(),
            )
            .await?;
            payload.insert("tags".into(), json!(names));
        }
        d.insert("payload".into(), Value::Object(payload));
    }
    let sliced: Option<&[&str]> = match kind {
        Kind::ChatMessage => Some(&CHAT_MESSAGE_PAYLOAD),
        Kind::ToolAction => Some(&TOOL_ACTION_PAYLOAD),
        _ => None,
    };
    if let Some(keys) = sliced {
        let stored = r.payload.as_ref().and_then(Value::as_object);
        let payload: Map<String, Value> = keys
            .iter()
            .filter_map(|key| Some((key.to_string(), stored?.get(*key)?.clone())))
            .collect();
        d.insert("payload".into(), Value::Object(payload));
    }

    // has_one :target_created_by (FlaggedUserSerializer)
    d.insert("target_created_by_id".into(), json!(r.target_created_by_id));
    if let Some(a) = &author
        && seen.user(a.id)
    {
        out.users
            .push(flagged_user(&mut *conn, ctx, guardian, &urls, a).await?);
    }
    // has_one :created_by (UserWithCustomFieldsSerializer)
    d.insert("created_by_id".into(), json!(r.created_by_id));
    if seen.user(r.created_by_id) {
        let u = load_user(&mut *conn, ctx, r.created_by_id).await?;
        let mut v = basic_user(ctx, &urls, &u)?;
        v["custom_fields"] = custom_fields(&mut *conn, ctx, guardian, u.id).await?;
        out.users.push(v);
    }
    // has_one :target_deleted_by (BasicUserSerializer)
    if let Some(uid) = deleted_by {
        d.insert("target_deleted_by_id".into(), json!(uid));
        if seen.user(uid) {
            let u = load_user(&mut *conn, ctx, uid).await?;
            out.users.push(basic_user(ctx, &urls, &u)?);
        }
    }
    // has_one :topic (ListableTopicSerializer); a reviewable without a
    // topic (a queued topic) gets its null id here.
    if r.topic_id.is_none() {
        d.insert("topic_id".into(), Value::Null);
    }
    if let Some(t) = &topic
        && seen.topics.insert(t.id)
    {
        let mut ser = TopicListSerializer {
            conn: &mut *conn,
            settings: s,
            i18n: ctx.i18n,
            guardian,
            urls: &urls,
            more_topics_url: None,
            category_id: None,
            group_id: None,
            prefetched: Default::default(),
        };
        out.topics
            .push(ser.serialize_topic(t, &[], false, Mode::Reviewable).await?);
    }
    d.insert("editable_fields".into(), Value::Array(editable));

    // has_many :reviewable_scores, newest first
    let score_ids = scores(&mut *conn, ctx, &urls, &r, &mut seen, out).await?;
    d.insert("reviewable_score_ids".into(), json!(score_ids));

    // has_many :bundled_actions
    let bundle_ids = match kind {
        Kind::Flagged => match &post {
            Some(p) if r.status == crate::reviewables::PENDING => {
                let effects = match &author {
                    Some(a) if !penalties.is_empty() => Some(FlagPenaltyEffects {
                        // disagree_lifts_silence?
                        disagree_lifts: p.hidden
                            && p.deleted_at.is_none()
                            && a.silenced()
                            && was_silenced_for(&mut *conn, p.id).await?,
                        author_silenced: a.silenced(),
                    }),
                    _ => None,
                };
                actions(
                    &mut *conn,
                    ctx,
                    guardian,
                    &r,
                    p,
                    author.as_ref(),
                    effects,
                    out,
                )
                .await?
            }
            _ => Vec::new(),
        },
        Kind::Queued => {
            queued_actions(
                &mut *conn,
                ctx,
                guardian,
                &r,
                topic.as_ref(),
                author.as_ref(),
                out,
            )
            .await?
        }
        Kind::Post => match &post {
            Some(p) if r.status == crate::reviewables::PENDING => {
                post_actions(&mut *conn, ctx, guardian, &r, p, author.as_ref(), out).await?
            }
            Some(_) => Vec::new(),
            None => return Err(Unsupported("a post review without its post").into()),
        },
        Kind::ChatMessage => {
            chat_actions(&mut *conn, ctx, guardian, &r, !penalties.is_empty(), out).await?
        }
        Kind::ToolAction => tool_actions(ctx, &r, out),
    };
    d.insert("bundled_action_ids".into(), json!(bundle_ids));
    // has_many :reviewable_notes, oldest first (ReviewableNoteSerializer,
    // its author embedded).
    let notes: Vec<(i64, String, NaiveDateTime, NaiveDateTime, i32)> = sqlx::query_as(
        "SELECT id, content, created_at, updated_at, user_id::integer FROM reviewable_notes \
         WHERE reviewable_id = $1 ORDER BY created_at, id",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    // ReviewableSerializer#initialize: the users the notes mention, read
    // once for them all (with enable_mentions).
    let unicode = s.get("unicode_usernames")?.truthy();
    let known = if !web_hook && s.get("enable_mentions")?.truthy() {
        let contents: Vec<&str> = notes.iter().map(|n| n.1.as_str()).collect();
        Some(super::mentions::known_usernames(&mut *conn, &contents, unicode).await?)
    } else {
        None
    };
    let base_path = ctx.config.globals.relative_url_root();
    let mut note_ids = Vec::new();
    for (nid, content, created_at, updated_at, user_id) in notes {
        if !web_hook {
            let u = load_user(&mut *conn, ctx, user_id).await?;
            let cooked = super::mentions::render(&content, known.as_ref(), unicode, base_path);
            out.notes.push(json!({
                "id": nid,
                "content": content,
                "cooked": cooked,
                "created_at": time_json(created_at),
                "updated_at": time_json(updated_at),
                "user": basic_user(ctx, &urls, &u)?,
            }));
        }
        note_ids.push(nid);
    }
    d.insert("reviewable_note_ids".into(), json!(note_ids));

    // has_many :reviewable_histories
    let histories: Vec<(i64, NaiveDateTime, i32, i32, i32)> = sqlx::query_as(
        "SELECT id, created_at, reviewable_history_type, status, created_by_id \
         FROM reviewable_histories WHERE reviewable_id = $1 ORDER BY ctid",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut history_ids = Vec::new();
    for (hid, at, kind, status, by) in histories {
        if seen.user(by) {
            let u = load_user(&mut *conn, ctx, by).await?;
            out.users.push(basic_user(ctx, &urls, &u)?);
        }
        out.histories.push(json!({
            "id": hid,
            "created_at": time_json(at),
            "reviewable_history_type": kind,
            "status": status,
            "created_by_id": by,
        }));
        history_ids.push(hid);
    }
    d.insert("reviewable_history_ids".into(), json!(history_ids));
    // has_many :author_penalties (ReviewableAuthorPenaltySerializer,
    // embedded).
    let mut penalty_json = Vec::new();
    if let Some(a) = &author {
        for p in &penalties {
            penalty_json.push(
                penalty_value(&mut *conn, ctx, guardian, &urls, a, p, r.id, target_post_id).await?,
            );
        }
    }
    d.insert("author_penalties".into(), Value::Array(penalty_json));
    // has_one :claimed_by: ReviewableClaimedTopic.claimed_hash, automatic
    // claims alone while claiming is off (ReviewableClaimedTopicSerializer,
    // its user side-loaded with custom fields).
    let claim: Option<(i64, bool, i32)> = match r.topic_id {
        Some(topic_id) => {
            sqlx::query_as(
                "SELECT id, automatic, user_id FROM reviewable_claimed_topics \
                 WHERE topic_id = $1 AND (automatic OR $2) ORDER BY id LIMIT 1",
            )
            .bind(topic_id)
            .bind(s.get("reviewable_claiming")?.to_s() != "disabled")
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    match claim {
        Some((cid, automatic, user_id)) if !web_hook => {
            d.insert("claimed_by_id".into(), json!(cid));
            out.claims
                .push(json!({ "id": cid, "automatic": automatic, "user_id": user_id }));
            if seen.user(user_id) {
                let u = load_user(&mut *conn, ctx, user_id).await?;
                let mut v = basic_user(ctx, &urls, &u)?;
                v["custom_fields"] = custom_fields(&mut *conn, ctx, guardian, u.id).await?;
                out.users.push(v);
            }
        }
        _ => {
            d.insert("claimed_by_id".into(), Value::Null);
        }
    }
    // has_one :chat_channel (Chat::ChannelSerializer, embedded): the
    // message's channel, unless trashed.
    if kind == Kind::ChatMessage {
        let channel: Option<crate::plugins::chat::channels::ChannelRow> = match &chat_message {
            Some(m) => {
                sqlx::query_as(&format!(
                    "SELECT {} FROM chat_channels WHERE id = $1 AND deleted_at IS NULL",
                    crate::plugins::chat::channels::CHANNEL_COLUMNS
                ))
                .bind(m.chat_channel_id)
                .fetch_optional(&mut *conn)
                .await?
            }
            None => None,
        };
        let channel = match channel {
            Some(c) => {
                let mut chat = crate::plugins::chat::channels::Context {
                    conn: &mut *conn,
                    settings: s,
                    i18n: ctx.i18n,
                    guardian,
                    base_path: ctx.config.globals.relative_url_root(),
                    config: ctx.config,
                };
                chat.channel(&c, None, None, None).await?
            }
            None => Value::Null,
        };
        d.insert("chat_channel".into(), channel);
    }
    Ok(Value::Object(d))
}

/// `ReviewableAiToolAction#build_actions`; the bundles' ids.
fn tool_actions(ctx: &Ctx<'_>, r: &Reviewable, out: &mut Out) -> Vec<String> {
    let mut b = Actions::new(ctx, r);
    if r.status == crate::reviewables::PENDING {
        for (id, icon, label) in [
            (
                "approve",
                "check",
                "discourse_ai.reviewables.ai_tool_action.approve.title",
            ),
            (
                "reject",
                "xmark",
                "discourse_ai.reviewables.ai_tool_action.reject.title",
            ),
        ] {
            let bundle = b.add_bundle(id, Some(icon), label);
            let spec = ActionSpec {
                icon: Some(icon),
                label: label.to_string(),
                ..ActionSpec::default()
            };
            b.push(id, spec, Some(bundle), false);
        }
    }
    b.finish(out)
}

/// `Chat::ReviewableMessage#build_combined_actions` through
/// `build_action` with the type's source (chat's translations); the
/// bundles' ids.
async fn chat_actions(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    r: &Reviewable,
    has_penalties: bool,
    out: &mut Out,
) -> Result<Vec<String>, AppError> {
    use crate::plugins::chat::review::{BUNDLES, Target, penalty_effect};
    let target = Target::load(&mut *conn, r.id).await?;
    let silenced_for = has_penalties && target.silenced_for_this_message(&mut *conn).await?;
    let source = r
        .type_source
        .clone()
        .unwrap_or_else(|| crate::reviewables::source_for(&r.kind).to_string());
    let mut b = Actions::new(ctx, r);
    let bundles: Vec<(&str, usize)> = BUNDLES
        .iter()
        .map(|(id, icon, label)| (*id, b.add_bundle(id, Some(icon), label)))
        .collect();
    for a in target.actions(guardian) {
        let bundle = a
            .bundle
            .and_then(|name| bundles.iter().find(|(n, _)| *n == name).map(|(_, i)| *i));
        let mut spec = ActionSpec::sourced(&source, a.id, a.icon, a.client_action);
        spec.penalty_effect = has_penalties.then(|| penalty_effect(a.id, silenced_for));
        b.push(a.id, spec, bundle, a.secondary);
    }
    Ok(b.finish(out))
}

/// The reviewable's scores (ReviewableScoreSerializer), newest first; their
/// ids.
async fn scores(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    urls: &Urls<'_>,
    r: &Reviewable,
    seen: &mut Seen,
    out: &mut Out,
) -> Result<Vec<i64>, AppError> {
    #[derive(sqlx::FromRow)]
    struct Score {
        id: i64,
        user_id: i32,
        reviewable_score_type: i32,
        status: i32,
        score: f64,
        reviewed_by_id: Option<i32>,
        reviewed_at: Option<NaiveDateTime>,
        meta_topic_id: Option<i32>,
        created_at: NaiveDateTime,
        reason: Option<String>,
        context: Option<String>,
    }
    let rows: Vec<Score> = sqlx::query_as(
        "SELECT id, user_id, reviewable_score_type, status, score, reviewed_by_id, reviewed_at, meta_topic_id, \
                created_at, reason, context \
         FROM reviewable_scores WHERE reviewable_id = $1 ORDER BY created_at DESC",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    let types = score_types(&mut *conn).await?;
    let mut ids = Vec::new();
    for sc in rows {
        if sc.meta_topic_id.is_some() {
            return Err(Unsupported("score conversations in the queue").into());
        }
        let (reason, reason_type, reason_data) = match sc.reason.as_deref() {
            None => (None, Value::Null, Value::Null),
            Some("watched_word") => {
                let words = match sc.context.as_deref() {
                    Some(context) => watched_words_found(context),
                    None => watched_words_guessed(&mut *conn, ctx, r).await?,
                };
                (
                    Some(watched_word_reason(ctx, urls, &words)?),
                    json!("watched_word"),
                    json!(words),
                )
            }
            Some(other) => (
                Some(score_reason(&mut *conn, ctx, urls, r, other).await?),
                json!(other),
                Value::Null,
            ),
        };
        let stats: (i32, i32, i32) = sqlx::query_as(
            "SELECT flags_agreed, flags_disagreed, flags_ignored FROM user_stats WHERE user_id = $1",
        )
        .bind(sc.user_id)
        .fetch_one(&mut *conn)
        .await?;
        let mut score = Map::new();
        score.insert("id".into(), json!(sc.id));
        score.insert("score".into(), json!(sc.score));
        score.insert(
            "agree_stats".into(),
            json!({ "agreed": stats.0, "disagreed": stats.1, "ignored": stats.2 }),
        );
        // include_reason?: only when present.
        if let Some(reason) = reason {
            score.insert("reason".into(), json!(reason));
        }
        score.insert("reason_type".into(), reason_type);
        score.insert("reason_data".into(), reason_data);
        score.insert("created_at".into(), json!(time_json(sc.created_at)));
        score.insert("reviewed_at".into(), json!(sc.reviewed_at.map(time_json)));
        score.insert("status".into(), json!(sc.status));
        score.insert("user_id".into(), json!(sc.user_id));
        score.insert("score_type_id".into(), json!(sc.reviewable_score_type));
        score.insert("reviewed_by_id".into(), json!(sc.reviewed_by_id));
        out.scores.push(Value::Object(score));
        // has_one :user, :score_type, :reviewed_by in that order.
        if seen.user(sc.user_id) {
            let u = load_user(&mut *conn, ctx, sc.user_id).await?;
            out.users.push(basic_user(ctx, urls, &u)?);
        }
        let Some(t) = types
            .iter()
            .find(|t| t.id == i64::from(sc.reviewable_score_type))
        else {
            return Err(Unsupported("score types not in the flags table").into());
        };
        out.score_types.push(json!({
            "id": t.id,
            "title": type_title(ctx, t),
            "icon": "flag",
            "type": t.key,
        }));
        if let Some(by) = sc.reviewed_by_id
            && seen.user(by)
        {
            let u = load_user(&mut *conn, ctx, by).await?;
            out.users.push(basic_user(ctx, urls, &u)?);
        }
        ids.push(sc.id);
    }
    Ok(ids)
}

/// `ReviewableScoreSerializer::REASONS_AND_SETTINGS`: the site setting a
/// reason links to.
const REASONS_AND_SETTINGS: [(&str, &str); 13] = [
    ("post_count", "approve_post_count"),
    ("trust_level", "approve_unless_trust_level"),
    ("group", "approve_unless_allowed_groups"),
    (
        "new_topics_unless_trust_level",
        "approve_new_topics_unless_trust_level",
    ),
    (
        "new_topics_unless_allowed_groups",
        "approve_new_topics_unless_allowed_groups",
    ),
    ("fast_typer", "first_post_typing_time"),
    ("auto_silence_regex", "auto_silence_first_post_regex"),
    ("staged", "approve_unless_staged"),
    ("must_approve_users", "must_approve_users"),
    ("invite_only", "invite_only"),
    ("email_spam", "email_in_spam_header"),
    ("suspect_user", "approve_suspect_users"),
    ("contains_media", "skip_review_media_groups"),
];

/// ReviewableScoreSerializer#reason for a reason other than a watched
/// word, as staff see it: the reason's text with a link to its setting
/// (or the category's settings), cooked with REASON_COOK_OPTIONS.
async fn score_reason(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    urls: &Urls<'_>,
    r: &Reviewable,
    reason: &str,
) -> Result<String, AppError> {
    let i18n = ctx.i18n;
    let setting = REASONS_AND_SETTINGS
        .iter()
        .find(|(k, _)| *k == reason)
        .map(|(_, v)| v.to_string());
    let link_text = setting.or_else(|| {
        i18n.t(&format!("reviewables.reasons.links.{reason}"))
            .map(str::to_string)
    });
    let key = format!("reviewables.reasons.{reason}");
    let Some(link_text) = link_text else {
        let text = i18n.t(&key).unwrap_or(reason).to_string();
        return reason_cook(&text, "");
    };
    // url_for
    let url = if reason == "category" {
        let slug: Option<String> = match r.category_id {
            Some(id) => {
                sqlx::query_scalar("SELECT slug FROM categories WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *conn)
                    .await?
            }
            None => None,
        };
        format!(
            "{}/c/{}/edit/settings",
            urls.base_url()?,
            slug.unwrap_or_default()
        )
    } else {
        format!(
            "{}/admin/site_settings/category/all_results?filter={link_text}",
            urls.base_url()?
        )
    };
    let link = format!("<a href=\"{url}\">{}</a>", link_text.replace('_', " "));
    let text = if reason == "fast_typer" {
        // fast_typer_reason: the payload's typing time, in seconds to one
        // decimal place.
        let msecs = r
            .payload
            .as_ref()
            .and_then(|p| p.get("typing_duration_msecs"))
            .filter(|v| present(v));
        match msecs {
            Some(v) => {
                let msecs = match v {
                    Value::Number(n) => n.as_f64().unwrap_or_default().trunc() as i64,
                    Value::String(s) => crate::ruby::to_i(s),
                    _ => return Err(Unsupported("a typing duration that isn't a number").into()),
                };
                let seconds = (msecs as f64 / 1000.0 * 10.0).round() / 10.0;
                let (count, form) = if seconds.fract() == 0.0 {
                    let whole = seconds as i64;
                    (whole.to_string(), if whole == 1 { "one" } else { "other" })
                } else {
                    (crate::ruby::float_to_s(seconds), "other")
                };
                let typing_time = i18n
                    .t_with(
                        &format!("reviewables.reasons.fast_typer_time.{form}"),
                        &[("count", &count)],
                    )
                    .unwrap_or_default();
                i18n.t_with(
                    "reviewables.reasons.fast_typer_with_time",
                    &[("link", &link), ("typing_time", &typing_time)],
                )
            }
            None => i18n.t_with(&key, &[("link", &link)]),
        }
    } else {
        i18n.t_with(&key, &[("link", &link)])
    };
    reason_cook(&text.unwrap_or_else(|| reason.to_string()), &link)
}

/// `PrettyText.cook(text, REASON_COOK_OPTIONS)` for a reason: no features,
/// a handful of markdown rules. A reason's text outside its link is plain
/// prose, a paragraph; text the cook would change is refused.
fn reason_cook(text: &str, link: &str) -> Result<String, AppError> {
    let plain = if link.is_empty() {
        text.to_string()
    } else {
        text.replace(link, "")
    };
    if plain.chars().any(|c| "*_`[]<>&\\~#|!\"\n".contains(c))
        || plain.contains("://")
        || plain.contains("www.")
        || plain.trim() != plain
        || plain.is_empty()
    {
        return Err(Unsupported("score reasons with markdown in their text").into());
    }
    Ok(format!("<p>{text}</p>"))
}

/// Ruby's `present?` for a JSON value.
fn present(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !crate::ruby::is_blank(s),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// `watched_words_found` with a context: the score's context split on
/// commas, downcased and unique.
fn watched_words_found(context: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    // Ruby's split drops trailing empty strings.
    let mut parts: Vec<&str> = context.split(',').collect();
    while parts.last() == Some(&"") {
        parts.pop();
    }
    for w in parts {
        let w = w.to_lowercase();
        if !words.contains(&w) {
            words.push(w);
        }
    }
    words
}

/// `watched_words_found` without a context, which is how NewPostManager
/// queues a post (add_score passes no context): the words of every action
/// matched in the payload's raw (and title), or the post's raw (and its
/// topic's title on the first post), as `word_matches_across_all_actions`
/// finds them, downcased and unique.
async fn watched_words_guessed(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    r: &Reviewable,
) -> Result<Vec<String>, AppError> {
    let text = if r.kind == "ReviewableQueuedPost" {
        let payload = r.payload.as_ref().and_then(Value::as_object);
        let raw = payload
            .and_then(|p| p.get("raw"))
            .and_then(Value::as_str)
            .ok_or(Unsupported(
                "a watched word score on a queued post without its raw",
            ))?;
        let mut s = raw.to_string();
        // `s << " #{payload["title"]}" if payload.key?("title")`
        if let Some(title) = payload.and_then(|p| p.get("title")) {
            s.push(' ');
            s.push_str(title.as_str().unwrap_or(""));
        }
        s
    } else if r.target_type.as_deref() == Some("Post") {
        let (raw, post_number, title): (String, i32, String) = sqlx::query_as(
            "SELECT p.raw, p.post_number, t.title FROM posts p JOIN topics t ON t.id = p.topic_id \
             WHERE p.id = $1",
        )
        .bind(r.target_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(Unsupported("a watched word score on a post that is gone"))?;
        if post_number == 1 {
            format!("{raw} {title}")
        } else {
            raw
        }
    } else {
        return Err(Unsupported("watched word scores on reviewables without a post").into());
    };
    let mut found: Vec<String> = Vec::new();
    for (_, action) in crate::word_watcher::ACTIONS {
        let compiled =
            crate::word_watcher::compiled_for_action(&mut *conn, ctx.settings, action).await?;
        found.extend(crate::word_watcher::matches(&text, &compiled, true)?);
    }
    found.sort();
    found.dedup();
    let mut words: Vec<String> = Vec::new();
    for w in found {
        let w = w.to_lowercase();
        if !words.contains(&w) {
            words.push(w);
        }
    }
    Ok(words)
}

/// ReviewableScoreSerializer#reason for "watched_word", as staff see it:
/// `PrettyText.sanitize("<p>#{watched_word_reason(link)}</p>")`.
fn watched_word_reason(
    ctx: &Ctx<'_>,
    urls: &Urls<'_>,
    words: &[String],
) -> Result<String, AppError> {
    let link_text = ctx
        .t("reviewables.reasons.links.watched_word")
        .replace('_', " ");
    let link = format!(
        "<a href=\"{}/admin/customize/watched_words\">{link_text}</a>",
        urls.base_url()?
    );
    let text = if words.is_empty() {
        ctx.i18n
            .t_with(
                "reviewables.reasons.no_context.watched_word",
                &[("link", &link)],
            )
            .unwrap_or_default()
    } else {
        let escaped: Vec<String> = words
            .iter()
            .map(|w| crate::category_badge::html_escape(w))
            .collect();
        let form = if words.len() == 1 { "one" } else { "other" };
        ctx.i18n
            .t_with(
                &format!("reviewables.reasons.watched_word.{form}"),
                &[
                    ("link", &link),
                    ("words", &escaped.join(", ")),
                    ("count", &words.len().to_string()),
                ],
            )
            .unwrap_or_default()
    };
    Ok(discourse_markdown::sanitizer::sanitize(
        &format!("<p>{text}</p>"),
        &discourse_markdown::sanitizer::AllowList::new(),
    ))
}

/// A bundle being built: its id, icon, label key, secondary flag and the
/// actions' ids.
struct Bundle {
    id: String,
    icon: Option<&'static str>,
    label: Option<&'static str>,
    secondary: bool,
    actions: Vec<String>,
}

/// One action as `Reviewable::Actions#add` builds it: translation keys
/// for its label, description, confirmation (with its arguments) and
/// completed message, read by ReviewableActionSerializer.
#[derive(Default)]
struct ActionSpec {
    icon: Option<&'static str>,
    label: String,
    description: Option<String>,
    /// `confirm_title` (e077161ff34): shown when it translates, with the
    /// confirmation's arguments.
    confirm_title: Option<String>,
    confirm: Option<(String, Vec<(&'static str, String)>)>,
    confirm_destructive: bool,
    client_action: Option<&'static str>,
    completed: Option<String>,
    /// `penalty_effect_for(id)`, when the type works it out itself.
    penalty_effect: Option<&'static str>,
}

impl ActionSpec {
    /// `build_action` for a core reviewable: the keys under
    /// `reviewables.actions.<id>`.
    fn core(
        id: &str,
        icon: &'static str,
        client_action: Option<&'static str>,
        confirm: bool,
    ) -> Self {
        Self::prefixed(
            &format!("reviewables.actions.{id}"),
            icon,
            client_action,
            confirm,
        )
    }

    /// `build_action(translation_prefix:)`: the keys under `prefix`.
    fn prefixed(
        prefix: &str,
        icon: &'static str,
        client_action: Option<&'static str>,
        confirm: bool,
    ) -> Self {
        ActionSpec {
            icon: Some(icon),
            label: format!("{prefix}.title"),
            description: Some(format!("{prefix}.description")),
            confirm_title: confirm.then(|| format!("{prefix}.confirm_title")),
            confirm: confirm.then(|| (format!("{prefix}.confirm"), Vec::new())),
            confirm_destructive: false,
            client_action,
            completed: Some(format!("{prefix}.complete")),
            penalty_effect: None,
        }
    }

    /// `build_action` for a type from `source`: a plugin's keys are under
    /// `<source>.reviewables.actions.<id>`, core's as above.
    fn sourced(
        source: &str,
        id: &str,
        icon: &'static str,
        client_action: Option<&'static str>,
    ) -> Self {
        if source == "core" {
            return Self::core(id, icon, client_action, false);
        }
        let prefix = format!("{source}.reviewables.actions.{id}");
        ActionSpec {
            icon: Some(icon),
            label: format!("{prefix}.title"),
            description: Some(format!("{prefix}.description")),
            client_action,
            completed: Some(format!("{prefix}.complete")),
            ..ActionSpec::default()
        }
    }
}

/// `Reviewable::Actions` for one reviewable: ids are scoped to it and
/// named after its target's type (`post-agree_and_keep`, or
/// `approve_post` for a queued post without a post yet).
struct Actions<'a> {
    ctx: &'a Ctx<'a>,
    reviewable_id: i64,
    /// `target_type&.underscore`
    target: Option<&'static str>,
    bundles: Vec<Bundle>,
    actions: Vec<Value>,
    /// A flagged post's `penalty_effect_for`, when its author has penalties.
    effects: Option<FlagPenaltyEffects>,
}

impl<'a> Actions<'a> {
    fn new(ctx: &'a Ctx<'a>, r: &Reviewable) -> Actions<'a> {
        Actions {
            ctx,
            reviewable_id: r.id,
            target: match r.target_type.as_deref() {
                Some("Post") => Some("post"),
                Some("ChatMessage") => Some("chat_message"),
                Some("AiToolAction") => Some("ai_tool_action"),
                _ => None,
            },
            bundles: Vec::new(),
            actions: Vec::new(),
            effects: None,
        }
    }

    fn add_bundle(
        &mut self,
        suffix: &str,
        icon: Option<&'static str>,
        label: &'static str,
    ) -> usize {
        self.bundles.push(Bundle {
            id: format!("{}-{suffix}", self.reviewable_id),
            icon,
            label: Some(label),
            secondary: false,
            actions: Vec::new(),
        });
        self.bundles.len() - 1
    }

    /// `build_action` for a core reviewable.
    fn add(
        &mut self,
        id: &str,
        icon: &'static str,
        bundle: Option<usize>,
        client_action: Option<&'static str>,
        confirm: bool,
        secondary: bool,
    ) {
        self.push(
            id,
            ActionSpec::core(id, icon, client_action, confirm),
            bundle,
            secondary,
        );
    }

    /// `Actions#add` with the action's attributes set.
    fn push(&mut self, id: &str, spec: ActionSpec, bundle: Option<usize>, secondary: bool) {
        let i18n = self.ctx.i18n;
        let action_name = match self.target {
            Some(t) => format!("{t}-{id}"),
            None => id.to_string(),
        };
        let scoped = format!("{}-{action_name}", self.reviewable_id);
        let mut a = Map::new();
        a.insert("id".into(), json!(scoped));
        a.insert("action_name".into(), json!(action_name));
        a.insert("icon".into(), json!(spec.icon));
        a.insert("button_class".into(), Value::Null);
        a.insert(
            "label".into(),
            json!(i18n.t(&spec.label).unwrap_or_default()),
        );
        if let Some((key, args)) = &spec.confirm {
            let args: Vec<(&str, &str)> = args.iter().map(|(k, v)| (*k, v.as_str())).collect();
            if let Some(title) = spec
                .confirm_title
                .as_deref()
                .and_then(|t| i18n.t_with(t, &args))
                .filter(|t| !t.is_empty())
            {
                a.insert("confirm_title".into(), json!(title));
            }
            a.insert(
                "confirm_message".into(),
                json!(i18n.t_with(key, &args).unwrap_or_default()),
            );
        }
        if spec.confirm_destructive {
            a.insert("confirm_destructive".into(), json!(true));
        }
        if let Some(desc) = spec.description.as_deref().and_then(|k| i18n.t(k)) {
            a.insert("description".into(), json!(desc));
        }
        a.insert("server_action".into(), json!(id));
        if let Some(c) = spec.client_action {
            a.insert("client_action".into(), json!(c));
        }
        a.insert(
            "completed_message".into(),
            json!(spec.completed.as_deref().and_then(|k| i18n.t(k))),
        );
        if let Some(e) = spec.penalty_effect {
            a.insert("penalty_effect".into(), json!(e));
        } else if let Some(e) = &self.effects {
            a.insert("penalty_effect".into(), json!(e.effect(id)));
        }
        self.actions.push(Value::Object(a));
        let bundle = match bundle {
            Some(b) => b,
            None => {
                self.bundles.push(Bundle {
                    id: scoped.clone(),
                    icon: None,
                    label: None,
                    secondary,
                    actions: Vec::new(),
                });
                self.bundles.len() - 1
            }
        };
        self.bundles[bundle].actions.push(scoped);
    }

    /// `build_penalty_actions` for the author, when can_suspend? (staff on
    /// a regular user): each penalty the author isn't under already.
    fn penalties(
        &mut self,
        guardian: &Guardian,
        author: Option<&UserRow>,
        bundle: usize,
        silence: &str,
        suspend: &str,
    ) {
        self.penalties_prefixed(guardian, author, bundle, (silence, None), (suspend, None));
    }

    /// `build_penalty_actions` with `silence_options` / `suspend_options`
    /// giving each action its own `translation_prefix`.
    fn penalties_prefixed(
        &mut self,
        guardian: &Guardian,
        author: Option<&UserRow>,
        bundle: usize,
        silence: (&str, Option<&str>),
        suspend: (&str, Option<&str>),
    ) {
        if let Some(a) = author
            && guardian.is_staff()
            && !a.admin
            && !a.moderator
        {
            let spec = |(id, prefix): (&str, Option<&str>), icon, client_action| match prefix {
                Some(p) => ActionSpec::prefixed(p, icon, Some(client_action), false),
                None => ActionSpec::core(id, icon, Some(client_action), false),
            };
            if !a.silenced() {
                let s = spec(silence, "microphone-slash", "silence");
                self.push(silence.0, s, Some(bundle), false);
            }
            if !a.suspended() {
                let s = spec(suspend, "ban", "suspend");
                self.push(suspend.0, s, Some(bundle), false);
            }
        }
    }

    /// `delete_user_actions(actions, bundle)` without a reject reason: each
    /// confirmed, naming the user.
    fn delete_user(&mut self, author: &UserRow, bundle: usize) {
        for (id, icon, key) in [
            ("delete_user", "user-xmark", "delete"),
            ("delete_user_block", "ban", "block"),
        ] {
            let prefix = format!("reviewables.actions.reject_user.{key}");
            self.push(
                id,
                ActionSpec {
                    icon: Some(icon),
                    label: format!("{prefix}.title"),
                    description: Some(format!("{prefix}.description")),
                    confirm_title: Some(format!("{prefix}.confirm_title")),
                    confirm: Some((
                        format!("{prefix}.confirm"),
                        vec![("username", author.username.clone())],
                    )),
                    confirm_destructive: true,
                    ..ActionSpec::default()
                },
                Some(bundle),
                false,
            );
        }
    }

    /// Empty bundles are dropped; the rest and their actions go to `out`.
    fn finish(self, out: &mut Out) -> Vec<String> {
        let i18n = self.ctx.i18n;
        let mut ids = Vec::new();
        for bundle in self.bundles.into_iter().filter(|b| !b.actions.is_empty()) {
            let mut v = Map::new();
            v.insert("id".into(), json!(bundle.id));
            if let Some(icon) = bundle.icon {
                v.insert("icon".into(), json!(icon));
            }
            if let Some(label) = bundle.label.and_then(|l| i18n.t(l)) {
                v.insert("label".into(), json!(label));
            }
            if bundle.secondary {
                v.insert("secondary".into(), json!(true));
            }
            v.insert("action_ids".into(), json!(bundle.actions));
            ids.push(bundle.id);
            out.bundles.push(Value::Object(v));
        }
        out.actions.extend(self.actions);
        ids
    }
}

/// `ReviewableQueuedPostSerializer.payload_attributes`
const QUEUED_PAYLOAD: [&str; 14] = [
    "raw",
    "title",
    "archetype",
    "category",
    "visible",
    "is_warning",
    "first_post_checks",
    "featured_link",
    "is_poll",
    "typing_duration_msecs",
    "composer_open_duration_msecs",
    "tags",
    "via_email",
    "raw_email",
];

/// `ReviewableQueuedPost#build_combined_actions`; the bundles' ids.
async fn queued_actions(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    r: &Reviewable,
    topic: Option<&TopicRow>,
    author: Option<&UserRow>,
    out: &mut Out,
) -> Result<Vec<String>, AppError> {
    // actions_for: none without can_review_target?.
    if !crate::reviewables::can_review_target(
        &mut *conn,
        ctx.settings,
        guardian,
        r.target_type.as_deref(),
        r.target_id,
    )
    .await?
    {
        return Ok(Vec::new());
    }
    let pending = r.status == crate::reviewables::PENDING;
    let consistent =
        crate::reviewables::consistent_answers_for(&mut *conn, ctx.settings, guardian).await?;
    // build_approve_action: none once approved.
    let mut approve = if r.status == APPROVED {
        None
    } else {
        // `topic`: the association leaves a deleted topic out.
        let closed = match topic.filter(|t| t.closed) {
            Some(t) => {
                sqlx::query_scalar::<_, bool>("SELECT deleted_at IS NULL FROM topics WHERE id = $1")
                    .bind(t.id)
                    .fetch_one(&mut *conn)
                    .await?
            }
            None => false,
        };
        let id = if closed {
            Some("approve_post_closed")
        } else if author.is_some() {
            Some("approve_post")
        } else {
            None
        };
        id.map(|id| {
            let mut spec = ActionSpec::core(id, "check", None, closed);
            if consistent {
                // A pending new topic (no topic_id yet) is approved as one.
                spec.label = if pending && r.topic_id.is_none() {
                    "reviewables.actions.approve_topic.title".into()
                } else {
                    "reviewables.actions.approve_post.action_title".into()
                };
            }
            (id, spec)
        })
    };
    let mut b = Actions::new(ctx, r);
    if !consistent && let Some((id, spec)) = approve.take() {
        b.push(id, spec, None, false);
    }
    if pending {
        let deny_label = consistent.then(|| {
            if r.topic_id.is_some() {
                "reviewables.actions.deny_post.title"
            } else {
                "reviewables.actions.deny_topic.title"
            }
        });
        let reject = b.add_bundle(
            "reject-post",
            None,
            deny_label.unwrap_or("reviewables.actions.reject_post_bundle.title"),
        );
        let mut spec = ActionSpec::core("reject_post", "xmark", None, false);
        if let Some(label) = deny_label {
            spec.label = label.to_string();
        }
        b.push("reject_post", spec, Some(reject), false);
        if author.is_some() {
            b.add(
                "revise_and_reject_post",
                "envelope",
                Some(reject),
                None,
                false,
                false,
            );
        }
        b.penalties(
            guardian,
            author,
            reject,
            "reject_and_silence",
            "reject_and_suspend",
        );
        if let Some(a) = author
            && can_delete_user_row(&mut *conn, ctx, guardian, a).await?
        {
            b.delete_user(a, reject);
        }
    }
    if let Some((id, spec)) = approve {
        b.push(id, spec, None, false);
    }
    // can_delete_reviewable_queued_post?: the author's own.
    if r.target_created_by_id.is_some() && r.target_created_by_id == guardian.user_id() {
        b.push(
            "delete",
            ActionSpec {
                label: "reviewables.actions.delete.title".into(),
                description: Some("reviewables.actions.delete.description".into()),
                completed: Some("reviewables.actions.delete.complete".into()),
                ..ActionSpec::default()
            },
            None,
            false,
        );
    }
    Ok(b.finish(out))
}

/// `ReviewablePost#build_combined_actions` (pending only); the bundles' ids.
async fn post_actions(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    r: &Reviewable,
    post: &Post,
    author: Option<&UserRow>,
    out: &mut Out,
) -> Result<Vec<String>, AppError> {
    let s = ctx.settings;
    if !crate::reviewables::can_review_target(
        &mut *conn,
        s,
        guardian,
        r.target_type.as_deref(),
        r.target_id,
    )
    .await?
    {
        return Ok(Vec::new());
    }
    let consistent = crate::reviewables::consistent_answers_for(&mut *conn, s, guardian).await?;
    let mut b = Actions::new(ctx, r);
    let trashed = post.deleted_at.is_some();
    let first_post = post.post_number == 1;
    // build_approve_action; can_recover_post?: staff moderate every topic.
    // With consistent answers each approval is worded for what it does,
    // a first post whose topic is gone (`post.topic` skips a trashed one)
    // restoring the topic.
    let (approve_id, wording) = if trashed && guardian.is_staff() {
        let topic_gone = first_post
            && sqlx::query_scalar::<_, Option<NaiveDateTime>>(
                "SELECT deleted_at FROM topics WHERE id = $1",
            )
            .bind(post.topic_id)
            .fetch_optional(&mut *conn)
            .await?
            .is_none_or(|deleted_at| deleted_at.is_some());
        (
            "approve_and_restore",
            topic_gone.then_some("approve_and_restore_topic"),
        )
    } else if post.hidden {
        ("approve_and_unhide", None)
    } else {
        ("approve", Some("approve_post"))
    };
    let mut approve = Some(if consistent {
        let prefix = format!("reviewables.actions.{}", wording.unwrap_or(approve_id));
        let mut spec = ActionSpec::prefixed(&prefix, "check", None, false);
        spec.label = format!("{prefix}.action_title");
        spec
    } else {
        ActionSpec::core(approve_id, "check", None, false)
    });
    if !consistent && let Some(spec) = approve.take() {
        b.push(approve_id, spec, None, false);
    }
    let reject = b.add_bundle(
        "reject-post",
        Some("xmark"),
        if consistent {
            "reviewables.actions.deny_post.title"
        } else {
            "reviewables.actions.reject_post_bundle.title"
        },
    );
    let removal = if trashed {
        Some(("reject_and_keep_deleted", "deny_and_keep_deleted"))
    } else if can_delete_post_or_topic(&mut *conn, ctx, guardian, post).await? {
        Some((
            "reject_and_delete",
            if first_post {
                "deny_and_delete_topic"
            } else {
                "deny_and_delete_post"
            },
        ))
    } else {
        None
    };
    let can_penalize = author.is_some_and(|a| guardian.is_staff() && !a.admin && !a.moderator);
    if let Some((id, wording)) = removal {
        let spec = if consistent {
            ActionSpec::prefixed(
                &format!("reviewables.actions.{wording}"),
                "trash-can",
                None,
                false,
            )
        } else if can_penalize {
            ActionSpec::core(id, "trash-can", None, false)
        } else {
            // Without a penalty to offer, the reject reads on its own.
            ActionSpec {
                icon: Some("trash-can"),
                label: format!("reviewables.actions.{id}_standalone.title"),
                ..ActionSpec::default()
            }
        };
        b.push(id, spec, Some(reject), false);
    }
    b.penalties_prefixed(
        guardian,
        author,
        reject,
        (
            "reject_and_silence",
            consistent.then_some("reviewables.actions.silence_user"),
        ),
        (
            "reject_and_suspend",
            consistent.then_some("reviewables.actions.suspend_user"),
        ),
    );
    if let Some(spec) = approve {
        b.push(approve_id, spec, None, false);
    }
    Ok(b.finish(out))
}

/// `can_delete_post_or_topic?(post)`: the topic for a first post.
async fn can_delete_post_or_topic(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    post: &Post,
) -> Result<bool, AppError> {
    let s = ctx.settings;
    let access =
        crate::posting::revisions::find_post_with_deleted_in(&mut *conn, s, guardian, post.id)
            .await?;
    Ok(match &access {
        Some(a) if post.post_number == 1 => guardian.can_delete_topic(s, &a.topic)?,
        Some(a) => guardian.can_delete_post(s, &a.topic, &a.post, a.can_see_post)?,
        None => false,
    })
}

/// `can_delete_user?(target_created_by)` from the user's stats.
async fn can_delete_user_row(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    u: &UserRow,
) -> Result<bool, AppError> {
    let stats: (i32, i32, i32, i32, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT post_count, topic_count, flags_agreed, flags_disagreed, flags_ignored, first_post_created_at \
         FROM user_stats WHERE user_id = $1",
    )
    .bind(u.id)
    .fetch_one(&mut *conn)
    .await?;
    can_delete_user(conn, ctx, guardian, u, &stats).await
}

/// `ReviewableFlaggedPost#build_combined_actions`; the bundles' ids.
#[allow(clippy::too_many_arguments)]
async fn actions(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    r: &Reviewable,
    post: &Post,
    author: Option<&UserRow>,
    effects: Option<FlagPenaltyEffects>,
    out: &mut Out,
) -> Result<Vec<String>, AppError> {
    let mut b = Actions::new(ctx, r);
    b.effects = effects;
    let trashed = post.deleted_at.is_some();
    let agree = b.add_bundle(
        "agree",
        Some("thumbs-up"),
        "reviewables.actions.agree.title",
    );
    if trashed {
        b.add(
            "agree_and_keep_deleted",
            "far-eye-slash",
            Some(agree),
            None,
            false,
            false,
        );
    } else if post.hidden {
        b.add(
            "agree_and_keep_hidden",
            "far-eye-slash",
            Some(agree),
            None,
            false,
            false,
        );
    } else {
        b.add(
            "agree_and_hide",
            "far-eye-slash",
            Some(agree),
            None,
            false,
            false,
        );
        b.add("agree_and_keep", "far-eye", Some(agree), None, false, false);
        b.add(
            "agree_and_edit",
            "pencil",
            Some(agree),
            Some("edit"),
            false,
            false,
        );
    }

    let can_delete = can_delete_post_or_topic(&mut *conn, ctx, guardian, post).await?;
    let can_delete_existing = can_delete && !trashed;
    if can_delete_existing {
        b.add(
            "delete_and_agree",
            "trash-can",
            Some(agree),
            None,
            false,
            false,
        );
        if post.reply_count > 0 {
            b.add(
                "delete_and_agree_replies",
                "trash-can",
                Some(agree),
                None,
                true,
                false,
            );
        }
    }
    b.penalties(
        guardian,
        author,
        agree,
        "agree_and_silence",
        "agree_and_suspend",
    );

    let can_ignore = trashed || !post.hidden || guardian.user_id() == Some(-1);
    if can_delete || can_ignore {
        let disagree = b.add_bundle(
            "disagree",
            Some("far-eye"),
            "reviewables.actions.disagree_bundle.title",
        );
        if trashed {
            b.add(
                "disagree_and_keep_deleted",
                "far-eye-slash",
                Some(disagree),
                None,
                false,
                false,
            );
        } else if post.hidden {
            b.add(
                "disagree_and_restore",
                "far-eye",
                Some(disagree),
                None,
                false,
                false,
            );
        } else {
            b.add("disagree", "far-eye", Some(disagree), None, false, false);
        }
        if can_ignore {
            b.add(
                "ignore_and_do_nothing",
                "xmark",
                Some(disagree),
                None,
                false,
                false,
            );
        }
        if can_delete_existing {
            b.add(
                "delete_and_ignore",
                "trash-can",
                Some(disagree),
                None,
                false,
                false,
            );
            if post.reply_count > 0 {
                b.add(
                    "delete_and_ignore_replies",
                    "trash-can",
                    Some(disagree),
                    None,
                    true,
                    false,
                );
            }
        }
    }
    // build_unsilence_action: a silenced author, can_unsilence_user?.
    if let Some(a) = author
        && a.silenced()
        && can_lift_penalty(guardian, a)
    {
        b.add(
            "unsilence_user",
            "microphone-slash",
            None,
            None,
            false,
            true,
        );
    }

    Ok(b.finish(out))
}

/// `ReviewableFlaggedPost#penalty_effect_for` while the author has a
/// penalty (a post the user deleted is refused before, so
/// user_silenced_for_post? is false).
struct FlagPenaltyEffects {
    /// `disagree_lifts_silence?`
    disagree_lifts: bool,
    /// `author_silenced?`
    author_silenced: bool,
}

impl FlagPenaltyEffects {
    fn effect(&self, action_id: &str) -> &'static str {
        let lifts = match action_id {
            "disagree" | "disagree_and_restore" => self.disagree_lifts,
            "unsilence_user_and_ignore" => false,
            "unsilence_user" => self.author_silenced,
            _ => false,
        };
        if lifts {
            "lifts_penalty"
        } else {
            "retains_penalty"
        }
    }
}

/// `UserSilencer.was_silenced_for?(post)`
pub(super) async fn was_silenced_for(
    conn: &mut PgConnection,
    post_id: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM user_histories WHERE action = $1 AND post_id = $2)",
    )
    .bind(SILENCE_USER)
    .bind(post_id)
    .fetch_one(conn)
    .await
}

/// `can_unsilence_user?` and `can_unsuspend?`: staff, on a user who isn't
/// staff unless the viewer is an admin.
fn can_lift_penalty(guardian: &Guardian, u: &UserRow) -> bool {
    guardian.is_staff() && (!(u.admin || u.moderator) || guardian.is_admin())
}

/// One `Reviewable::AuthorPenalty`: its kind, when it ends and its
/// UserHistory (`silenced_record`, `suspend_record`).
struct Penalty {
    kind: &'static str,
    expires_at: Option<NaiveDateTime>,
    history: Option<PenaltyRecord>,
}

#[derive(sqlx::FromRow)]
struct PenaltyRecord {
    created_at: NaiveDateTime,
    acting_user_id: Option<i32>,
    details: Option<String>,
    reviewable_id: Option<i64>,
    post_id: Option<i32>,
}

/// `AuthorPenalty.all_for(user)`: a silence, then a suspension, each
/// with the user's latest record of it.
async fn author_penalties(
    conn: &mut PgConnection,
    u: &UserRow,
) -> Result<Vec<Penalty>, sqlx::Error> {
    let mut out = Vec::new();
    for (kind, active, till, action) in [
        ("silence", u.silenced(), u.silenced_till, SILENCE_USER),
        ("suspension", u.suspended(), u.suspended_till, SUSPEND_USER),
    ] {
        if !active {
            continue;
        }
        let history: Option<PenaltyRecord> = sqlx::query_as(
            "SELECT created_at, acting_user_id, details, reviewable_id, post_id FROM user_histories \
             WHERE target_user_id = $1 AND action = $2 ORDER BY id DESC LIMIT 1",
        )
        .bind(u.id)
        .bind(action)
        .fetch_optional(&mut *conn)
        .await?;
        out.push(Penalty {
            kind,
            expires_at: till,
            history,
        });
    }
    Ok(out)
}

/// `ReviewableAuthorPenaltySerializer`
#[allow(clippy::too_many_arguments)]
async fn penalty_value(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    urls: &Urls<'_>,
    author: &UserRow,
    p: &Penalty,
    reviewable_id: i64,
    target_post_id: Option<i32>,
) -> Result<Value, AppError> {
    // forever: past AuthorPenalty::FOREVER_THRESHOLD (100.years.from_now).
    let threshold = crate::clock::now_naive()
        .checked_add_months(chrono::Months::new(1200))
        .ok_or(Unsupported("a penalty threshold past the calendar"))?;
    let forever = p.expires_at.is_some_and(|t| t > threshold);
    let mut v = Map::new();
    v.insert("kind".into(), json!(p.kind));
    v.insert("forever".into(), json!(forever));
    if !forever {
        v.insert("expires_at".into(), json!(p.expires_at.map(time_json)));
    }
    let h = p.history.as_ref();
    let reason = crate::admin::users::format_penalty_reason(h.map(|h| &h.details))?;
    if !reason.is_null() {
        v.insert("reason".into(), reason);
    }
    v.insert(
        "applied_at".into(),
        json!(h.map(|h| time_json(h.created_at))),
    );
    let applied_by = match h.and_then(|h| h.acting_user_id) {
        Some(uid) => {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                    .bind(uid)
                    .fetch_one(&mut *conn)
                    .await?;
            if exists {
                Some(load_user(&mut *conn, ctx, uid).await?)
            } else {
                None
            }
        }
        None => None,
    };
    // automatic: applied by a bot (a user id below 1).
    v.insert(
        "automatic".into(),
        json!(applied_by.as_ref().is_some_and(|u| u.id <= 0)),
    );
    let from_this_target = match h {
        None => false,
        Some(h) if h.reviewable_id == Some(reviewable_id) => true,
        Some(h) => target_post_id.is_some() && h.post_id == target_post_id,
    };
    v.insert("from_this_target".into(), json!(from_this_target));
    v.insert("can_lift".into(), json!(can_lift_penalty(guardian, author)));
    v.insert(
        "applied_by".into(),
        match &applied_by {
            Some(u) => basic_user(ctx, urls, u)?,
            None => Value::Null,
        },
    );
    Ok(Value::Object(v))
}

#[derive(sqlx::FromRow)]
struct UserRow {
    id: i32,
    username: String,
    name: Option<String>,
    uploaded_avatar_id: Option<i32>,
    admin: bool,
    moderator: bool,
    trust_level: i32,
    created_at: NaiveDateTime,
    ip_address: Option<String>,
    silenced_till: Option<NaiveDateTime>,
    suspended_till: Option<NaiveDateTime>,
    /// The small logo's url, for the system user (its avatar when the site
    /// uses it).
    logo_small_url: Option<String>,
}

impl UserRow {
    fn silenced(&self) -> bool {
        self.silenced_till
            .is_some_and(|t| t > crate::clock::now_naive())
    }

    fn suspended(&self) -> bool {
        self.suspended_till
            .is_some_and(|t| t > crate::clock::now_naive())
    }
}

async fn load_user(conn: &mut PgConnection, ctx: &Ctx<'_>, id: i32) -> Result<UserRow, AppError> {
    Ok(sqlx::query_as(
        "SELECT id, username, name, uploaded_avatar_id, admin, moderator, trust_level, created_at, \
                host(ip_address) AS ip_address, silenced_till, suspended_till, \
                CASE WHEN id = -1 THEN (SELECT url FROM uploads WHERE id = $2) END AS logo_small_url \
         FROM users WHERE id = $1",
    )
    .bind(id)
    .bind(ctx.settings.get("logo_small")?.to_i() as i32)
    .fetch_one(conn)
    .await?)
}

/// `BasicUserSerializer`
fn basic_user(ctx: &Ctx<'_>, urls: &Urls<'_>, u: &UserRow) -> Result<Value, AppError> {
    let mut v = Map::new();
    v.insert("id".into(), json!(u.id));
    v.insert("username".into(), json!(u.username));
    if ctx.settings.get("enable_names")?.truthy() {
        v.insert("name".into(), json!(u.name));
    }
    v.insert(
        "avatar_template".into(),
        json!(crate::avatar::avatar_template(
            urls,
            u.id,
            &u.username,
            u.uploaded_avatar_id,
            u.logo_small_url.as_deref()
        )?),
    );
    Ok(Value::Object(v))
}

/// `User.allowed_user_custom_fields(guardian)`
pub(crate) fn allowed_user_custom_fields(
    s: &crate::site_settings::SiteSettings,
    guardian: &Guardian,
) -> Result<Vec<String>, crate::site_settings::SettingError> {
    let mut fields: Vec<String> = Vec::new();
    let split = |v: String| -> Vec<String> {
        v.split('|')
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect()
    };
    fields.extend(split(s.get("public_user_custom_fields")?.to_s()));
    if guardian.is_staff() {
        fields.extend(split(s.get("staff_user_custom_fields")?.to_s()));
        for (field, enabled) in PLUGIN_STAFF_USER_CUSTOM_FIELDS {
            if s.get(enabled)?.truthy() {
                fields.push(field.to_string());
            }
        }
    }
    Ok(fields)
}

/// `User.allowed_user_custom_fields(guardian)` with the user's values
/// that are present.
async fn custom_fields(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    user_id: i32,
) -> Result<Value, AppError> {
    let fields = allowed_user_custom_fields(ctx.settings, guardian)?;
    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT name, value FROM user_custom_fields WHERE user_id = $1 AND name = ANY($2) ORDER BY id",
    )
    .bind(user_id)
    .bind(&fields)
    .fetch_all(conn)
    .await?;
    let mut out = Map::new();
    for (name, value) in rows {
        if out.contains_key(&name) {
            return Err(Unsupported("multi-valued user custom fields").into());
        }
        if value.as_deref().is_some_and(|v| !v.trim().is_empty()) {
            out.insert(name, json!(value));
        }
    }
    Ok(Value::Object(out))
}

/// `FlaggedUserSerializer`
async fn flagged_user(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    urls: &Urls<'_>,
    u: &UserRow,
) -> Result<Value, AppError> {
    let mut v = basic_user(ctx, urls, u)?;
    let stats: (i32, i32, i32, i32, i32, Option<NaiveDateTime>) = sqlx::query_as(
        "SELECT post_count, topic_count, flags_agreed, flags_disagreed, flags_ignored, first_post_created_at \
         FROM user_stats WHERE user_id = $1",
    )
    .bind(u.id)
    .fetch_one(&mut *conn)
    .await?;
    let (post_count, topic_count, agreed, disagreed, ignored, first_post) = stats;
    let s = ctx.settings;
    // can_delete_all_posts?
    let max_age = chrono::Duration::days(s.get("delete_user_max_post_age")?.to_i());
    let can_delete_all = guardian.is_staff()
        && !u.admin
        && (!u.moderator || guardian.is_admin())
        && (guardian.is_admin()
            || (first_post.is_none_or(|t| t >= crate::clock::now_naive() - max_age)
                && i64::from(post_count) <= s.get("delete_all_posts_max")?.to_i()));
    v["can_delete_all_posts"] = json!(can_delete_all);
    v["can_be_deleted"] = json!(can_delete_user(&mut *conn, ctx, guardian, u, &stats).await?);
    v["post_count"] = json!(post_count);
    v["topic_count"] = json!(topic_count);
    if crate::admin::users::can_see_ip(s, guardian)? {
        v["ip_address"] = json!(u.ip_address);
    }
    // can_check_emails?(scope.user)
    if guardian.is_admin() || (guardian.is_staff() && s.get("moderators_view_emails")?.truthy()) {
        let email: Option<String> =
            sqlx::query_scalar("SELECT email FROM user_emails WHERE user_id = $1 AND \"primary\"")
                .bind(u.id)
                .fetch_optional(&mut *conn)
                .await?;
        v["email"] = json!(email);
    }
    v["custom_fields"] = custom_fields(&mut *conn, ctx, guardian, u.id).await?;
    v["flags_agreed"] = json!(agreed);
    v["flags_disagreed"] = json!(disagreed);
    v["flags_ignored"] = json!(ignored);
    v["created_at"] = json!(time_json(u.created_at));
    v["trust_level"] = json!(u.trust_level);
    let count = |action: i32| {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM user_histories WHERE target_user_id = $1 AND action = $2",
        )
        .bind(u.id)
        .bind(action)
    };
    v["silenced_count"] = json!(count(SILENCE_USER).fetch_one(&mut *conn).await?);
    v["suspended_count"] = json!(count(SUSPEND_USER).fetch_one(&mut *conn).await?);
    let rejected: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM reviewables WHERE type = 'ReviewableQueuedPost' AND status = $2 \
         AND target_created_by_id = $1",
    )
    .bind(u.id)
    .bind(REJECTED)
    .fetch_one(&mut *conn)
    .await?;
    v["rejected_posts_count"] = json!(rejected);
    // silenced_till and silence_reason while silenced, suspended_till and
    // suspend_reason while suspended (each reason when present).
    for (active, till, action, till_key, reason_key) in [
        (
            u.silenced(),
            u.silenced_till,
            SILENCE_USER,
            "silenced_till",
            "silence_reason",
        ),
        (
            u.suspended(),
            u.suspended_till,
            SUSPEND_USER,
            "suspended_till",
            "suspend_reason",
        ),
    ] {
        if !active {
            continue;
        }
        v[till_key] = json!(till.map(time_json));
        let details: Option<Option<String>> = sqlx::query_scalar(
            "SELECT details FROM user_histories WHERE target_user_id = $1 AND action = $2 \
             ORDER BY id DESC LIMIT 1",
        )
        .bind(u.id)
        .bind(action)
        .fetch_optional(&mut *conn)
        .await?;
        let reason = crate::admin::users::format_penalty_reason(details.as_ref())?;
        if !reason.is_null() {
            v[reason_key] = reason;
        }
    }
    Ok(v)
}

/// `can_delete_user?(user)`
async fn can_delete_user(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    u: &UserRow,
    stats: &(i32, i32, i32, i32, i32, Option<NaiveDateTime>),
) -> Result<bool, AppError> {
    let (post_count, topic_count, .., first_post) = *stats;
    let user = crate::guardian::DeletableUser {
        id: u.id,
        admin: u.admin,
        moderator: u.moderator,
        topic_count: Some(topic_count),
        post_count: Some(post_count),
        first_post_created_at: first_post,
    };
    Ok(guardian.can_delete_user(conn, ctx.settings, &user).await?)
}

/// `reviewable.serializer` (root: false) for a web hook's payload, seen by
/// the system user: flagged posts (the queue's serializer, without what it
/// side-loads) and users.
pub async fn web_hook_json(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    id: i64,
) -> Result<Value, AppError> {
    let kind: String = sqlx::query_scalar("SELECT type FROM reviewables WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    match kind.as_str() {
        "ReviewableFlaggedPost" | crate::reviewables::AI_TOOL_ACTION => {
            let mut out = Out::default();
            let mut v = serialize(conn, ctx, guardian, id, &mut out, true, None).await?;
            if let Some(m) = v.as_object_mut() {
                m.shift_remove("claimed_by_id");
            }
            Ok(v)
        }
        "ReviewableUser" => user_json(conn, ctx, guardian, id).await,
        _ => Err(Unsupported(
            "web hook payloads of reviewables other than flagged posts, users and bots' tools",
        )
        .into()),
    }
}

/// ReviewableUserSerializer, root: false.
async fn user_json(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    id: i64,
) -> Result<Value, AppError> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: i64,
        type_source: Option<String>,
        target_id: Option<i32>,
        target_type: Option<String>,
        created_at: NaiveDateTime,
        score: f64,
        version: i32,
        status: i32,
        reject_reason: Option<String>,
        payload: Option<Value>,
        created_by_id: i32,
        topic_id: Option<i32>,
    }
    let r: Row = sqlx::query_as(
        "SELECT id, type_source, target_id, target_type, created_at, score, version, status, reject_reason, \
                payload::json AS payload, created_by_id, topic_id \
         FROM reviewables WHERE id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    if r.topic_id.is_some() {
        return Err(Unsupported("user reviewables with a topic in web hook payloads").into());
    }
    let urls = Urls {
        config: ctx.config,
        settings: ctx.settings,
    };
    let target_user = match r.target_id {
        Some(uid) => {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                    .bind(uid)
                    .fetch_one(&mut *conn)
                    .await?;
            if exists {
                Some(load_user(&mut *conn, ctx, uid).await?)
            } else {
                None
            }
        }
        None => None,
    };
    let target = match &target_user {
        Some(u) => Some(flagged_user(&mut *conn, ctx, guardian, &urls, u).await?),
        None => None,
    };
    let score_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM reviewable_scores WHERE reviewable_id = $1 ORDER BY created_at DESC",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    let history_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM reviewable_histories WHERE reviewable_id = $1 ORDER BY ctid",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    // build_actions (ReviewableUser#build_combined_actions) for the system
    // user, an admin: nothing once approved; scrub for a rejected review
    // whose user is gone or renamed; removing a pending user's avatar,
    // approving them, rejecting them.
    let suspect: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM reviewable_scores WHERE reviewable_id = $1 AND reason = 'suspect_user')",
    )
    .bind(r.id)
    .fetch_one(&mut *conn)
    .await?;
    if suspect && r.status == crate::reviewables::PENDING {
        return Err(Unsupported("suspect user reviewables in web hook payloads").into());
    }
    let target_row: Option<(String, bool, Option<i32>)> = match r.target_id {
        Some(uid) => {
            sqlx::query_as("SELECT username, approved, uploaded_avatar_id FROM users WHERE id = $1")
                .bind(uid)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let mut bundles: Vec<String> = Vec::new();
    if r.status != APPROVED {
        let payload_username = r
            .payload
            .as_ref()
            .and_then(|p| p.get("username"))
            .and_then(Value::as_str)
            .filter(|u| !u.trim().is_empty());
        if guardian.is_admin()
            && r.status == REJECTED
            && let Some(username) = payload_username
            && target_row
                .as_ref()
                .is_none_or(|(name, _, _)| name != username)
        {
            bundles.push(format!("{}-user-scrub", r.id));
        }
        let pending = r.status == crate::reviewables::PENDING;
        // With consistent answers the "Yes, there's a problem" bundle goes
        // first.
        let consistent = pending
            && crate::reviewables::consistent_answers_for(&mut *conn, ctx.settings, guardian)
                .await?;
        if consistent {
            bundles.push(format!("{}-reject_user", r.id));
        }
        if pending && target_row.as_ref().is_some_and(|t| t.2.is_some()) {
            bundles.push(format!("{}-user-remove_avatar", r.id));
        }
        if pending && target_row.as_ref().is_some_and(|t| !t.1) && guardian.is_staff() {
            bundles.push(format!("{}-user-approve_user", r.id));
        } else if consistent && target_row.as_ref().is_some_and(|t| t.1) && guardian.is_staff() {
            // An approved user's account review is approved as one.
            bundles.push(format!("{}-user-approve_account_review", r.id));
        }
        if pending && !consistent {
            bundles.push(format!("{}-reject_user", r.id));
        }
    }
    let bundles = json!(bundles);
    let mut d = Map::new();
    d.insert("id".into(), json!(r.id));
    d.insert("type".into(), json!("ReviewableUser"));
    d.insert("type_source".into(), json!(r.type_source));
    d.insert("target_type".into(), json!(r.target_type));
    d.insert("target_id".into(), json!(r.target_id));
    d.insert("created_at".into(), json!(time_json(r.created_at)));
    d.insert("can_edit".into(), json!(false));
    d.insert("score".into(), json!(r.score));
    d.insert("version".into(), json!(r.version));
    d.insert("target_created_by_trust_level".into(), Value::Null);
    d.insert("created_from_flag".into(), json!(false));
    d.insert("status".into(), json!(r.status));
    d.insert("approval_style".into(), json!(true));
    if let Some(dsa) = super::dsa::statement_ids(&mut *conn, ctx.settings, guardian, r.id).await? {
        d.insert("dsa_classification".into(), dsa);
    }
    d.insert(
        "link_admin".into(),
        json!(guardian.is_staff() && target.is_some()),
    );
    d.insert("reject_reason".into(), json!(r.reject_reason));
    let present = target.is_some();
    if let Some(target) = target {
        d.insert("target_user".into(), target);
    }
    // signup_approval?: a pending review of an unapproved user whose every
    // score asks approval for signing up.
    let signup_approval = r.status == crate::reviewables::PENDING
        && target_row.as_ref().is_some_and(|t| !t.1)
        && sqlx::query_scalar::<_, Option<bool>>(
            "SELECT bool_and(reviewable_score_type = $2 AND (btrim(coalesce(reason, '')) = '' \
                    OR reason IN ('must_approve_users', 'invite_only'))) \
             FROM reviewable_scores WHERE reviewable_id = $1",
        )
        .bind(r.id)
        .bind(NEEDS_APPROVAL_SCORE)
        .fetch_one(&mut *conn)
        .await?
        .unwrap_or(true);
    d.insert("signup_approval".into(), json!(signup_approval));
    d.insert("removed_topic_id".into(), Value::Null);
    if present {
        d.insert("user_id".into(), json!(r.target_id));
    }
    // payload_attributes, sliced in their order (the system user may
    // check emails).
    let stored = r.payload.unwrap_or(Value::Null);
    let mut payload = Map::new();
    for key in [
        "username",
        "email",
        "name",
        "bio",
        "website",
        "avatar_url",
        "scrubbed_by",
        "scrubbed_reason",
        "scrubbed_at",
    ] {
        if let Some(v) = stored.get(key) {
            payload.insert(key.into(), v.clone());
        }
    }
    d.insert("payload".into(), Value::Object(payload));
    // has_one :target_created_by: a user reviewable's is its target.
    d.insert(
        "target_created_by_id".into(),
        json!(target_row.as_ref().and(r.target_id)),
    );
    d.insert("created_by_id".into(), json!(r.created_by_id));
    d.insert("topic_id".into(), Value::Null);
    d.insert("editable_fields".into(), json!([]));
    d.insert("reviewable_score_ids".into(), json!(score_ids));
    d.insert("bundled_action_ids".into(), bundles);
    let note_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM reviewable_notes WHERE reviewable_id = $1 ORDER BY ctid",
    )
    .bind(r.id)
    .fetch_all(&mut *conn)
    .await?;
    d.insert("reviewable_note_ids".into(), json!(note_ids));
    d.insert("reviewable_history_ids".into(), json!(history_ids));
    // author_penalties: the target user's (target_created_by), no post.
    let mut penalty_json = Vec::new();
    if let Some(u) = &target_user {
        for p in &author_penalties(&mut *conn, u).await? {
            penalty_json
                .push(penalty_value(&mut *conn, ctx, guardian, &urls, u, p, r.id, None).await?);
        }
    }
    d.insert("author_penalties".into(), Value::Array(penalty_json));
    Ok(Value::Object(d))
}
