//! `BotUser` (lib/bot_user.rb): the ids bots' accounts take, below every
//! user's, with discourse-ai's extension (BotUserExtensions, prepended
//! whether or not the plugin is enabled).

use sqlx::PgConnection;

use crate::{AppError, Unsupported};

/// `BotUser::FIRST_ID`
const FIRST_ID: i64 = -1200;
/// `BotUser::FLOOR_KEY`
const FLOOR_KEY: &str = "bot_user_id_floor";
const AI_NAMESPACE: &str = "discourse-ai";

/// `BotUser.new(namespace).next_id` under its mutex (held until the
/// caller's transaction ends): one below both the lowest user id (or
/// FIRST_ID) and every namespace's reserved floor, kept as the
/// namespace's floor and as discourse-ai's.
pub async fn next_id(conn: &mut PgConnection, namespace: &str) -> Result<i32, AppError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind(FLOOR_KEY)
        .execute(&mut *conn)
        .await?;
    let floors: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM plugin_store_rows WHERE key = $1 AND type_name IN ('Integer', 'Fixnum')",
    )
    .bind(FLOOR_KEY)
    .fetch_all(&mut *conn)
    .await?;
    let floor = floors
        .iter()
        .map(|v| crate::ruby::to_i(v.as_deref().unwrap_or_default()))
        .min();
    // claimed_id: the agents' and LLMs' users are claimed too.
    let lowest: Option<i32> = sqlx::query_scalar(
        "SELECT LEAST((SELECT min(id) FROM users), (SELECT min(user_id) FROM ai_agents), \
         (SELECT min(user_id) FROM llm_models))",
    )
    .fetch_one(&mut *conn)
    .await?;
    let claimed = lowest.map_or(FIRST_ID, |id| i64::from(id).min(FIRST_ID));
    let id = floor.map_or(claimed, |f| f.min(claimed)) - 1;
    // PluginStore#set: the namespace's floor, then discourse-ai's (its
    // extension keeps both allocators' reservations visible).
    let mut namespaces = vec![namespace];
    if namespace != AI_NAMESPACE {
        namespaces.push(AI_NAMESPACE);
    }
    for namespace in namespaces {
        // Not an upsert, which would use up a row id on each update.
        for sql in [
            "UPDATE plugin_store_rows SET type_name = 'Integer', value = $3 \
             WHERE plugin_name = $1 AND key = $2",
            "INSERT INTO plugin_store_rows (plugin_name, key, type_name, value) \
             VALUES ($1, $2, 'Integer', $3)",
        ] {
            let done = sqlx::query(sql)
                .bind(namespace)
                .bind(FLOOR_KEY)
                .bind(id.to_string())
                .execute(&mut *conn)
                .await?;
            if done.rows_affected() > 0 {
                break;
            }
        }
    }
    Ok(i32::try_from(id).map_err(|_| Unsupported("a bot id below the integer range"))?)
}
