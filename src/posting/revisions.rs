//! posts#revisions and posts#latest_revision: finding the post and the
//! revision as PostsController does, and PostRevisionSerializer.

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::Ctx;
use crate::discourse_diff::{body_changes, html_diff};
use crate::guardian::Guardian;
use crate::topic_guardian::{PostCtx, TopicCtx};
use crate::topic_list::time_json;
use crate::url::Urls;
use crate::{AppError, Unsupported, avatar, modifications};

/// A post with what the guardian answers about it for this viewer.
pub struct PostAccess {
    pub topic: TopicCtx,
    pub post: PostCtx,
    pub topic_id: i32,
    pub can_see_topic: bool,
    pub can_see_post: bool,
    pub can_create_post: bool,
}

/// `find_post_from_params`: the post when the viewer can see it.
pub async fn find_post(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    post_id: i32,
) -> Result<Option<PostAccess>, AppError> {
    find(conn, ctx.settings, guardian, post_id, false).await
}

/// `find_post_from_params` as `find_post_using` does it in full: a deleted
/// post, or one in a deleted topic, for those who can moderate the topic.
pub async fn find_post_with_deleted(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    post_id: i32,
) -> Result<Option<PostAccess>, AppError> {
    find(conn, ctx.settings, guardian, post_id, true).await
}

/// `find_post_with_deleted` with the site's settings alone.
pub async fn find_post_with_deleted_in(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    guardian: &Guardian,
    post_id: i32,
) -> Result<Option<PostAccess>, AppError> {
    find(conn, settings, guardian, post_id, true).await
}

async fn find(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    guardian: &Guardian,
    post_id: i32,
    with_deleted: bool,
) -> Result<Option<PostAccess>, AppError> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: i32,
        user_id: Option<i32>,
        topic_id: i32,
        post_number: i32,
        post_type: i32,
        hidden: bool,
        hidden_at: Option<NaiveDateTime>,
        locked_by_id: Option<i32>,
        deleted_at: Option<NaiveDateTime>,
        user_deleted: bool,
        wiki: bool,
        created_at: NaiveDateTime,
        author_staff: Option<bool>,
    }
    let row: Option<Row> = sqlx::query_as(
        "SELECT p.id, p.user_id, p.topic_id, p.post_number, p.post_type, p.hidden, p.hidden_at, p.locked_by_id, \
                p.deleted_at, p.user_deleted, p.wiki, p.created_at, (u.admin OR u.moderator) AS author_staff \
         FROM posts p LEFT JOIN users u ON u.id = p.user_id WHERE p.id = $1",
    )
    .bind(post_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let s = settings;
    let Some(topic) = TopicCtx::load(&mut *conn, s, guardian, row.topic_id).await? else {
        return Ok(None);
    };
    let secure = guardian.secure_category_ids(&mut *conn, s).await?;
    let can_see_topic = guardian.can_see_topic(s, &topic, true, &secure)?;
    if row.deleted_at.is_some() || topic.trashed() {
        if !with_deleted {
            // A trashed topic staff cannot see either way (a message they
            // are not in): nothing to find, whatever the deleted rules.
            if guardian.is_staff() && can_see_topic {
                return Err(Unsupported("deleted posts for staff").into());
            }
            return Ok(None);
        }
        // can_moderate_topic?
        let can_moderate_topic = guardian.is_staff()
            || guardian.can_perform_action_available_to_group_moderators(s, can_see_topic)?;
        if !can_moderate_topic {
            return Ok(None);
        }
    }
    let post = PostCtx {
        id: row.id,
        user_id: row.user_id,
        post_number: row.post_number,
        post_type: row.post_type,
        hidden: row.hidden,
        hidden_at: row.hidden_at,
        locked_by_id: row.locked_by_id,
        deleted_at: row.deleted_at,
        user_deleted: row.user_deleted,
        wiki: row.wiki,
        created_at: row.created_at,
        author_staff: row.author_staff.unwrap_or(false),
    };
    let can_see_post = guardian.can_see_post(s, &post, can_see_topic)?;
    if !can_see_post {
        return Ok(None);
    }
    let can_post_anywhere = guardian.can_create_post_anywhere(&mut *conn, s).await?;
    let can_create_post = guardian.can_create_post(s, &topic, can_post_anywhere)?;
    Ok(Some(PostAccess {
        topic_id: row.topic_id,
        topic,
        post,
        can_see_topic,
        can_see_post,
        can_create_post,
    }))
}

impl PostAccess {
    pub fn can_edit(&self, ctx: &Ctx<'_>, guardian: &Guardian) -> Result<bool, AppError> {
        Ok(guardian.is_authenticated()
            && guardian.can_edit_post(
                ctx.settings,
                &self.topic,
                &self.post,
                self.can_see_topic,
                self.can_create_post,
            )?)
    }
}

/// Which revision was asked for.
pub enum Which {
    Number(String),
    Latest,
}

pub enum RevisionResult {
    Found(Value),
    NotFound,
    InvalidRevision,
    Forbidden,
}

#[derive(sqlx::FromRow)]
struct RevisionRow {
    number: i32,
    user_id: Option<i32>,
    hidden: bool,
    /// Skipped when navigating (Discourse eb607b16c60).
    unlisted: bool,
    modifications: Option<String>,
    created_at: NaiveDateTime,
}

/// A revision as the serializer flattens it: field values by name.
struct Flat {
    revision: i32,
    hidden: bool,
    fields: Map<String, Value>,
}

/// posts#revisions (`Which::Number`) and posts#latest_revision.
pub async fn show(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    post_id: i32,
    which: Which,
) -> Result<RevisionResult, AppError> {
    let Some(access) = find_post(conn, ctx, guardian, post_id).await? else {
        return Ok(RevisionResult::NotFound);
    };
    let staff = guardian.is_staff();
    if access.post.hidden && !staff {
        return Ok(RevisionResult::NotFound);
    }
    let revision: Option<RevisionRow> = match which {
        Which::Number(n) => {
            let n = crate::ruby::to_i(&n);
            if n < 2 {
                return Ok(RevisionResult::InvalidRevision);
            }
            sqlx::query_as(
                "SELECT number, user_id, hidden, unlisted, modifications, created_at FROM post_revisions \
                 WHERE post_id = $1 AND number = $2",
            )
            .bind(post_id)
            .bind(n as i32)
            .fetch_optional(&mut *conn)
            .await?
        }
        Which::Latest => {
            sqlx::query_as(
                "SELECT number, user_id, hidden, unlisted, modifications, created_at FROM post_revisions \
                 WHERE post_id = $1 AND (NOT hidden OR $2) ORDER BY number DESC LIMIT 1",
            )
            .bind(post_id)
            .bind(staff)
            .fetch_optional(&mut *conn)
            .await?
        }
    };
    let Some(revision) = revision else {
        return Ok(RevisionResult::NotFound);
    };
    // ensure_can_see!(post_revision)
    let can_see = (staff || !revision.hidden)
        && guardian.can_view_edit_history(ctx.settings, &access.post, access.can_see_post)?;
    if !can_see {
        return Ok(RevisionResult::Forbidden);
    }
    serialize(conn, ctx, guardian, &access, &revision).await
}

async fn serialize(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    access: &PostAccess,
    object: &RevisionRow,
) -> Result<RevisionResult, AppError> {
    let s = ctx.settings;
    let staff = guardian.is_staff();
    let rows: Vec<RevisionRow> = sqlx::query_as(
        "SELECT number, user_id, hidden, unlisted, modifications, created_at FROM post_revisions \
         WHERE post_id = $1 ORDER BY number DESC LIMIT 99",
    )
    .bind(access.post.id)
    .fetch_all(&mut *conn)
    .await?;
    // navigable_revisions skips unlisted revisions for who may not see
    // them (Discourse eb607b16c60): not ported.
    if rows.iter().any(|r| r.unlisted) {
        return Err(crate::Unsupported("navigating post revisions with unlisted ones").into());
    }
    #[derive(sqlx::FromRow)]
    struct Latest {
        raw: String,
        cooked: String,
        edit_reason: Option<String>,
        wiki: bool,
        post_type: i32,
        user_id: Option<i32>,
        locale: Option<String>,
        reply_to_post_number: Option<i32>,
        version: i32,
        hidden: bool,
        title: String,
        archetype: String,
        category_id: Option<i32>,
        featured_link: Option<String>,
        tags: Vec<String>,
    }
    let latest: Latest = sqlx::query_as(
        "SELECT p.raw, p.cooked, p.edit_reason, p.wiki, p.post_type, p.user_id, p.locale, p.reply_to_post_number, \
                p.version, p.hidden, t.title, t.archetype, t.category_id, t.featured_link, \
                COALESCE(ARRAY(SELECT tg.name FROM topic_tags tt JOIN tags tg ON tg.id = tt.tag_id \
                  WHERE tt.topic_id = t.id ORDER BY tg.name COLLATE \"C\"), '{}') AS tags \
         FROM posts p JOIN topics t ON t.id = p.topic_id WHERE p.id = $1",
    )
    .bind(access.post.id)
    .fetch_one(&mut *conn)
    .await?;

    // all_revisions: each stored revision's "before" values, then the
    // post as it is now, gaps filled from the next one.
    let mut all: Vec<Flat> = Vec::new();
    for r in rows.iter().rev() {
        let mut fields = Map::new();
        for (field, [before, _]) in
            modifications::load(r.modifications.as_deref().unwrap_or("--- {}\n"))?
        {
            fields.insert(field, before);
        }
        all.push(Flat {
            revision: r.number,
            hidden: r.hidden,
            fields,
        });
    }
    let mut now = Map::new();
    now.insert("raw".into(), json!(latest.raw));
    now.insert("cooked".into(), json!(latest.cooked));
    now.insert("edit_reason".into(), json!(latest.edit_reason));
    now.insert("wiki".into(), json!(latest.wiki));
    now.insert("post_type".into(), json!(latest.post_type));
    now.insert("user_id".into(), json!(latest.user_id));
    now.insert("locale".into(), json!(latest.locale));
    now.insert(
        "reply_to_post_number".into(),
        json!(latest.reply_to_post_number),
    );
    now.insert("title".into(), json!(latest.title));
    now.insert("archetype".into(), json!(latest.archetype));
    now.insert("category_id".into(), json!(latest.category_id));
    now.insert("featured_link".into(), json!(latest.featured_link));
    now.insert("tags".into(), json!(latest.tags));
    let last_number = all.last().map(|r| r.revision).unwrap_or(1);
    all.push(Flat {
        revision: last_number + 1,
        hidden: latest.hidden,
        fields: now,
    });
    for r in (1..all.len()).rev() {
        let later = all[r].fields.clone();
        for (k, v) in later {
            all[r - 1].fields.entry(k).or_insert(v);
        }
    }
    let revisions: Vec<&Flat> = all.iter().filter(|r| staff || !r.hidden).collect();
    let current_revision = object.number;
    let previous = revisions
        .iter()
        .rfind(|r| r.revision <= current_revision)
        .ok_or(Unsupported("a revision with nothing before it"))?;
    let current = revisions
        .iter()
        .find(|r| r.revision > current_revision)
        .ok_or(Unsupported("a revision with nothing after it"))?;
    let first_revision = revisions[0].revision;
    let last_revision = revisions
        .iter()
        .rfind(|r| r.revision <= latest.version)
        .map(|r| r.revision)
        .ok_or(Unsupported("a revision past the post's version"))?;
    let previous_revision = revisions
        .iter()
        .rfind(|r| r.revision >= first_revision && r.revision < current_revision)
        .map(|r| r.revision);
    let next_revision = revisions
        .iter()
        .find(|r| r.revision <= last_revision && r.revision > current_revision)
        .map(|r| r.revision);
    let current_version = revisions
        .iter()
        .filter(|r| r.revision <= current_revision)
        .count()
        + 1;
    // Hidden revisions: the neighbours among all of them decide whether
    // a viewer who can't see hidden revisions gets the diffs at all.
    let adjacent_previous = all.iter().rfind(|r| r.revision < current_revision);
    let adjacent_current = all.iter().find(|r| r.revision > current_revision);
    // can_view_post_version?: what a hidden revision held is also in the
    // diffs of those after it, up to the next that changed the same.
    let hidden_before = rows
        .iter()
        .any(|r| r.hidden && r.number <= current_revision);
    let previous_side_hidden =
        previous.hidden || adjacent_previous.is_some_and(|r| r.hidden) || (!staff && hidden_before);
    let current_hidden = adjacent_current.is_some_and(|r| r.hidden);
    let suppress = !staff && (previous_side_hidden || current_hidden);

    let field = |r: &Flat, k: &str| r.fields.get(k).cloned().unwrap_or(Value::Null);
    for k in ["user_id", "locale"] {
        if !suppress && field(previous, k) != field(current, k) {
            return Err(Unsupported(
                "revisions changing more than the body, title, edit reason, wiki, post type and reply target",
            )
            .into());
        }
    }

    let user_id = object
        .user_id
        .ok_or(Unsupported("revisions without a user"))?;
    if user_id <= 0 {
        return Err(Unsupported("revisions by the system user").into());
    }
    let (username, name, uploaded_avatar_id): (String, Option<String>, Option<i32>) =
        sqlx::query_as("SELECT username, name, uploaded_avatar_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_one(&mut *conn)
            .await?;
    let urls = Urls {
        config: ctx.config,
        settings: s,
    };
    let avatar_template =
        avatar::avatar_template(&urls, user_id, &username, uploaded_avatar_id, None)?;

    let mut out = Map::new();
    out.insert("created_at".into(), json!(time_json(object.created_at)));
    out.insert("post_id".into(), json!(access.post.id));
    out.insert(
        "previous_hidden".into(),
        json!(if staff {
            previous.hidden
        } else {
            previous_side_hidden
        }),
    );
    out.insert("current_hidden".into(), json!(current_hidden));
    out.insert("unlisted".into(), json!(object.unlisted));
    out.insert(
        "unlisted_revision_count".into(),
        json!(rows.iter().filter(|r| r.unlisted).count()),
    );
    out.insert("first_revision".into(), json!(first_revision));
    out.insert("previous_revision".into(), json!(previous_revision));
    out.insert("current_revision".into(), json!(current_revision));
    out.insert("next_revision".into(), json!(next_revision));
    out.insert("last_revision".into(), json!(last_revision));
    out.insert("current_version".into(), json!(current_version));
    out.insert("version_count".into(), json!(revisions.len()));
    out.insert("username".into(), json!(username.to_lowercase()));
    out.insert("display_username".into(), json!(username));
    if s.get("enable_names")?.truthy() {
        out.insert("acting_user_name".into(), json!(name));
    }
    out.insert("avatar_template".into(), json!(avatar_template));
    if staff || current.revision == previous.revision + 1 {
        out.insert("edit_reason".into(), field(current, "edit_reason"));
    }
    let mut diff_error = false;
    let text = |v: Value| v.as_str().unwrap_or("").to_string();
    if suppress {
        out.insert("body_changes".into(), Value::Null);
    } else {
        match body_changes(
            &text(field(previous, "cooked")),
            &text(field(current, "cooked")),
            &text(field(previous, "raw")),
            &text(field(current, "raw")),
        ) {
            Ok(b) => {
                out.insert(
                    "body_changes".into(),
                    json!({
                        "inline": b.inline,
                        "inline_markdown": b.inline_markdown,
                        "side_by_side": b.side_by_side,
                        "side_by_side_markdown": b.side_by_side_markdown,
                    }),
                );
            }
            Err(_) => {
                out.insert("body_changes".into(), Value::Null);
                diff_error = true;
            }
        }
    }
    if access.post.post_number == 1 && !suppress {
        let escape = |v: Value| {
            v.as_str()
                .map(crate::discourse_diff::escape_html)
                .unwrap_or_default()
        };
        let prev = format!("<div>{}</div>", escape(field(previous, "title")));
        let cur = format!("<div>{}</div>", escape(field(current, "title")));
        match html_diff(&prev, &cur) {
            Ok((inline, side_by_side)) => {
                out.insert(
                    "title_changes".into(),
                    json!({"inline": inline, "side_by_side": side_by_side}),
                );
            }
            Err(_) => {
                out.insert("title_changes".into(), Value::Null);
                diff_error = true;
            }
        }
    }
    // reply_to_post_number_changes: each side's post (reply_to_info),
    // null for none or one the viewer can't see.
    let (prev_reply_to, cur_reply_to) = (
        field(previous, "reply_to_post_number"),
        field(current, "reply_to_post_number"),
    );
    if !suppress && prev_reply_to != cur_reply_to {
        let mut sides = Vec::new();
        for v in [&prev_reply_to, &cur_reply_to] {
            sides.push(reply_to_info(&mut *conn, ctx, guardian, access.topic_id, v).await?);
        }
        out.insert(
            "reply_to_post_number_changes".into(),
            json!({"previous": sides[0], "current": sides[1]}),
        );
    }
    out.insert("can_edit".into(), json!(access.can_edit(ctx, guardian)?));
    if diff_error {
        out.insert("diff_error".into(), json!(true));
    }
    // category_id_changes: each side as the viewer may see it
    // (filter_category_id), null when both come out the same.
    let (prev_category, cur_category) = (
        field(previous, "category_id"),
        field(current, "category_id"),
    );
    if !suppress && prev_category != cur_category {
        let secure = guardian.secure_category_ids(&mut *conn, s).await?;
        let mut visible = Vec::new();
        for v in [&prev_category, &cur_category] {
            let id = v.as_i64().map(|i| i as i32);
            let seen: Option<i32> = match id {
                Some(id) => {
                    sqlx::query_scalar(
                        "SELECT id FROM categories WHERE id = $1 \
                           AND (NOT read_restricted OR id = ANY($2))",
                    )
                    .bind(id)
                    .bind(&secure)
                    .fetch_optional(&mut *conn)
                    .await?
                }
                None => None,
            };
            visible.push(seen);
        }
        let changes = if visible[0] == visible[1] {
            Value::Null
        } else {
            json!({"previous": visible[0], "current": visible[1]})
        };
        out.insert("category_id_changes".into(), changes);
    }
    // tags_changes: each side less the tags hidden from the viewer, null
    // when both come out the same; for those who can see the topic's
    // tags (can_see_tags?).
    let (prev_tags, cur_tags) = (field(previous, "tags"), field(current, "tags"));
    let can_see_tags = s.get("tagging_enabled")?.truthy()
        && (latest.archetype != "private_message" || guardian.can_tag_pms(s)?);
    if !suppress && prev_tags != cur_tags && can_see_tags {
        let hidden = crate::tagging::hidden_tag_names(&mut *conn, s, guardian).await?;
        let filter = |v: &Value| match v {
            Value::Array(tags) if !tags.is_empty() => Value::Array(
                tags.iter()
                    .filter(|t| t.as_str().is_none_or(|n| !hidden.iter().any(|h| h == n)))
                    .cloned()
                    .collect(),
            ),
            other => other.clone(),
        };
        let (pre, cur) = (filter(&prev_tags), filter(&cur_tags));
        let changes = if pre == cur {
            Value::Null
        } else {
            json!({"previous": pre, "current": cur})
        };
        out.insert("tags_changes".into(), changes);
    }
    // The compared fields: the serializer's own (wiki, post_type) and
    // those PostRevisor's track_topic_field adds.
    for k in ["wiki", "post_type", "archetype", "featured_link"] {
        if !suppress && field(previous, k) != field(current, k) {
            out.insert(
                format!("{k}_changes"),
                json!({"previous": field(previous, k), "current": field(current, k)}),
            );
        }
    }
    Ok(RevisionResult::Found(Value::Object(out)))
}

/// PostRevisionSerializer#reply_to_info: the post replied to on one side
/// of a revision, deleted or not, with its author, when the viewer can see
/// it.
async fn reply_to_info(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    topic_id: i32,
    post_number: &Value,
) -> Result<Value, AppError> {
    let Some(post_number) = post_number.as_i64() else {
        return Ok(Value::Null);
    };
    let target: Option<(i32, i32)> = sqlx::query_as(
        "SELECT id, post_number FROM posts WHERE topic_id = $1 AND post_number = $2 ORDER BY id LIMIT 1",
    )
    .bind(topic_id)
    .bind(post_number as i32)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((id, number)) = target else {
        return Ok(Value::Null);
    };
    let seen = find_post_with_deleted(&mut *conn, ctx, guardian, id)
        .await?
        .is_some_and(|access| access.can_see_post);
    if !seen {
        return Ok(Value::Null);
    }
    let mut info = Map::new();
    info.insert("post_number".into(), json!(number));
    let user: Option<(i32, String, String, Option<i32>)> = sqlx::query_as(
        "SELECT u.id, u.username, u.username_lower, u.uploaded_avatar_id \
         FROM posts p JOIN users u ON u.id = p.user_id WHERE p.id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((user_id, username, username_lower, uploaded_avatar_id)) = user {
        let urls = Urls {
            config: ctx.config,
            settings: ctx.settings,
        };
        info.insert("username".into(), json!(username_lower));
        info.insert("display_username".into(), json!(username));
        info.insert(
            "avatar_template".into(),
            json!(avatar::avatar_template(
                &urls,
                user_id,
                &username,
                uploaded_avatar_id,
                None
            )?),
        );
    }
    Ok(Value::Object(info))
}
