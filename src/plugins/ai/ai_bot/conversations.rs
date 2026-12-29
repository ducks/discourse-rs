//! A member's conversations with the bot: `ConversationStar`
//! (app/models/discourse_ai/ai_bot/conversation_star.rb), and the services
//! that list and star them, ListConversations and UpdateConversationStar.

use std::collections::HashMap;

use chrono::NaiveDateTime;
use sqlx::PgConnection;

use super::TOPIC_AI_BOT_PM_FIELD;
use crate::topic_query::{TOPIC_COLUMNS, TopicRow};

/// `MAX_STARS_PER_USER`
pub const MAX_STARS: i64 = 200;
pub const DEFAULT_PER_PAGE: i64 = 40;
pub const MAX_PER_PAGE: f64 = 100.0;

/// `conversations_query_for(user)` over `topics`, the user being $1. One
/// the bot started belongs to everyone invited to it directly.
fn conversations() -> String {
    format!(
        "topics.archetype = 'private_message' AND topics.deleted_at IS NULL \
         AND topics.id IN (SELECT topic_id FROM topic_allowed_users WHERE user_id = $1) \
         AND (topics.user_id = $1 OR topics.user_id <= 0) \
         AND EXISTS (SELECT 1 FROM topic_custom_fields tcf WHERE tcf.topic_id = topics.id \
            AND tcf.name = '{TOPIC_AI_BOT_PM_FIELD}' AND tcf.value = 't')"
    )
}

pub struct List {
    pub topics: Vec<TopicRow>,
    pub starred_at: HashMap<i32, NaiveDateTime>,
    pub has_more: bool,
}

/// `ConversationStar.list`: the first page opens with all the starred ones.
pub async fn list(
    conn: &mut PgConnection,
    user_id: i32,
    page: i64,
    per_page: i64,
) -> Result<List, sqlx::Error> {
    let conversations = conversations();
    let mut topics: Vec<TopicRow> = Vec::new();
    if page == 0 {
        topics = sqlx::query_as(&format!(
            "SELECT {TOPIC_COLUMNS} FROM topics \
             JOIN discourse_ai_ai_bot_conversation_stars stars \
               ON stars.topic_id = topics.id AND stars.user_id = $1 \
             WHERE {conversations} ORDER BY stars.created_at DESC LIMIT $2"
        ))
        .bind(user_id)
        .bind(MAX_STARS)
        .fetch_all(&mut *conn)
        .await?;
    }
    let mut unstarred: Vec<TopicRow> = sqlx::query_as(&format!(
        "SELECT {TOPIC_COLUMNS} FROM topics WHERE {conversations} \
           AND topics.id NOT IN (SELECT topic_id FROM discourse_ai_ai_bot_conversation_stars \
             WHERE user_id = $1) \
         ORDER BY topics.last_posted_at DESC LIMIT $2 OFFSET $3"
    ))
    .bind(user_id)
    .bind(per_page + 1)
    .bind(page.saturating_mul(per_page))
    .fetch_all(&mut *conn)
    .await?;
    let has_more = unstarred.len() as i64 > per_page;
    unstarred.truncate(per_page as usize);
    topics.append(&mut unstarred);

    let ids: Vec<i32> = topics.iter().map(|t| t.id).collect();
    let starred_at = sqlx::query_as(
        "SELECT topic_id, created_at FROM discourse_ai_ai_bot_conversation_stars \
         WHERE user_id = $1 AND topic_id = ANY($2)",
    )
    .bind(user_id)
    .bind(&ids)
    .fetch_all(conn)
    .await?
    .into_iter()
    .collect();
    Ok(List {
        topics,
        starred_at,
        has_more,
    })
}

/// `conversations_query_for(user).exists?(topic)`
pub async fn owned(
    conn: &mut PgConnection,
    user_id: i32,
    topic_id: i32,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM topics WHERE topics.id = $2 AND {})",
        conversations()
    ))
    .bind(user_id)
    .bind(topic_id)
    .fetch_one(conn)
    .await
}

/// Stars a conversation, in the caller's transaction: false when the user
/// has starred as many as they may.
pub async fn star(
    conn: &mut PgConnection,
    user_id: i32,
    topic_id: i32,
) -> Result<bool, sqlx::Error> {
    // `lock :user`
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    let (starred, count): (bool, i64) = sqlx::query_as(
        "SELECT COALESCE(bool_or(topic_id = $2), FALSE), count(*) \
         FROM discourse_ai_ai_bot_conversation_stars WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(topic_id)
    .fetch_one(&mut *conn)
    .await?;
    if starred {
        return Ok(true);
    }
    if count >= MAX_STARS {
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO discourse_ai_ai_bot_conversation_stars \
            (user_id, topic_id, created_at, updated_at) VALUES ($1, $2, $3, $3)",
    )
    .bind(user_id)
    .bind(topic_id)
    .bind(crate::clock::now_naive())
    .execute(conn)
    .await?;
    Ok(true)
}

pub async fn unstar(
    conn: &mut PgConnection,
    user_id: i32,
    topic_id: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM discourse_ai_ai_bot_conversation_stars WHERE user_id = $1 AND topic_id = $2",
    )
    .bind(user_id)
    .bind(topic_id)
    .execute(conn)
    .await?;
    Ok(())
}
