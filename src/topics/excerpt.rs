//! A topic's stored excerpt (`Topic#update_excerpt`): its first post's, or
//! none while that post is hidden, so that no list can quote it.

use sqlx::PgConnection;

use crate::AppError;
use crate::site_settings::{SettingError, SiteSettings};

/// `Topic#first_post_hidden?` for `topics`, as a condition.
pub const FIRST_POST_HIDDEN: &str = "EXISTS (SELECT 1 FROM posts first_posts \
     WHERE first_posts.topic_id = topics.id AND first_posts.post_number = 1 \
       AND first_posts.deleted_at IS NULL AND first_posts.hidden)";

/// `Post#excerpt_for_topic`
pub fn for_topic(settings: &SiteSettings, cooked: &str) -> Result<String, SettingError> {
    Ok(crate::excerpt::excerpt(
        cooked,
        settings.get("topic_excerpt_maxlength")?.to_i().max(0) as usize,
        &crate::excerpt::Options {
            strip_links: true,
            image_mode: crate::excerpt::ImageMode::Strip,
            ..Default::default()
        },
        crate::excerpt::Plugins::from_settings(settings)?,
    ))
}

/// `topic.update_excerpt(excerpt_for_topic)`, from the first post's html.
pub async fn sync(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
    cooked: &str,
) -> Result<(), AppError> {
    sqlx::query(&format!(
        "UPDATE topics SET excerpt = CASE WHEN $2 <> '' AND {FIRST_POST_HIDDEN} THEN NULL ELSE $2 END \
         WHERE id = $1"
    ))
    .bind(topic_id)
    .bind(for_topic(settings, cooked)?)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The excerpt and its translations taken away: the first post was hidden.
pub async fn clear(conn: &mut PgConnection, topic_id: i32) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE topics SET excerpt = NULL WHERE id = $1")
        .bind(topic_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query("UPDATE topic_localizations SET excerpt = NULL WHERE topic_id = $1")
        .bind(topic_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `Post#restore_topic_excerpts`: the first post is shown again.
pub async fn restore(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    topic_id: i32,
) -> Result<(), AppError> {
    let first: Option<(i32, String)> = sqlx::query_as(
        "SELECT id, cooked FROM posts WHERE topic_id = $1 AND post_number = 1 AND deleted_at IS NULL",
    )
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((post_id, cooked)) = first else {
        return Ok(());
    };
    sync(&mut *conn, settings, topic_id, &cooked).await?;
    let translated: Vec<(i64, String)> = sqlx::query_as(
        "SELECT tl.id, pl.cooked FROM topic_localizations tl \
         JOIN post_localizations pl ON pl.post_id = $2 AND pl.locale = tl.locale \
         WHERE tl.topic_id = $1",
    )
    .bind(topic_id)
    .bind(post_id)
    .fetch_all(&mut *conn)
    .await?;
    for (id, cooked) in translated {
        if crate::ruby::is_blank(&cooked) {
            continue;
        }
        sqlx::query("UPDATE topic_localizations SET excerpt = $2 WHERE id = $1")
            .bind(id)
            .bind(for_topic(settings, &cooked)?)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
