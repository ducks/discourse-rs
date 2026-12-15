//! The editor's automatic section: AutoIndexer::AddTopic, RemoveTopic and
//! Sync (the documentation_auto_index job's actions), and HandleAutoIndex,
//! the topic events that enqueue them.

use sqlx::PgConnection;

use super::{Ctx, DIRECT, Index, IndexRow, MAX_LINKS_PER_SECTION};
use crate::AppError;

/// `topic_qualifies`: a live, listed, regular topic that isn't a shared
/// draft.
async fn qualifies(
    conn: &mut PgConnection,
    topic_id: i64,
) -> Result<Option<(Option<i32>, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT category_id, CASE WHEN slug IS NULL THEN '' ELSE slug END FROM topics t \
         WHERE id = $1 AND deleted_at IS NULL AND visible AND archetype = 'regular' \
           AND NOT EXISTS (SELECT 1 FROM shared_drafts sd WHERE sd.topic_id = t.id)",
    )
    .bind(topic_id)
    .fetch_optional(conn)
    .await
}

/// The editor indexes with an automatic section.
async fn auto_indexes(conn: &mut PgConnection) -> Result<Vec<IndexRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT DISTINCT i.id, i.category_id, i.index_topic_id, i.auto_index_include_subcategories \
         FROM doc_categories_indexes i JOIN doc_categories_sidebar_sections s ON s.index_id = i.id \
         WHERE s.auto_index AND i.index_topic_id = $1 ORDER BY i.id",
    )
    .bind(DIRECT)
    .fetch_all(conn)
    .await
}

/// `AutoIndexer::AddTopic`
pub async fn add_topic(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i64,
) -> Result<(), AppError> {
    if qualifies(&mut *conn, topic_id).await?.is_none() {
        return Ok(());
    }
    let mut matching = Vec::new();
    for index in auto_indexes(&mut *conn).await? {
        let ids = super::matching_category_ids(&mut *conn, &index).await?;
        let topic_category = qualifies(&mut *conn, topic_id).await?.and_then(|t| t.0);
        if topic_category.is_some_and(|c| ids.contains(&i64::from(c))) {
            matching.push(index.category_id);
        }
    }
    let locked = super::lock_categories(&mut *conn, &matching).await?;
    let Some((category, slug)) = qualifies(&mut *conn, topic_id).await? else {
        return Ok(());
    };
    let mut affected = Vec::new();
    for category_id in locked {
        let Some(index) = Index::load(&mut *conn, &ctx.urls, category_id).await? else {
            continue;
        };
        if !index.mode_direct() {
            continue;
        }
        let ids = super::matching_category_ids(&mut *conn, &index.row).await?;
        if !category.is_some_and(|c| ids.contains(&i64::from(c))) {
            continue;
        }
        let Some(section) = index.auto_index_section() else {
            continue;
        };
        if index.topic_linked(topic_id) {
            continue;
        }
        let links: Vec<i32> = index
            .links
            .iter()
            .filter(|l| l.sidebar_section_id == section.id)
            .map(|l| l.position)
            .collect();
        if links.len() >= MAX_LINKS_PER_SECTION {
            continue;
        }
        let position = links.iter().max().map_or(0, |p| p + 1);
        super::writes::insert_topic_link(
            &mut *conn,
            section.id,
            &ctx.urls.topic_url(&slug, topic_id),
            topic_id,
            position,
            true,
        )
        .await?;
        affected.push(category_id);
    }
    if !affected.is_empty() {
        super::publish_sidebar_changes(&mut *conn, ctx, &affected).await?;
    }
    Ok(())
}

/// `AutoIndexer::RemoveTopic`: the topic's auto-indexed links go.
pub async fn remove_topic(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i64,
) -> Result<(), AppError> {
    let category_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT i.category_id FROM doc_categories_sidebar_links l \
         JOIN doc_categories_sidebar_sections s ON s.id = l.sidebar_section_id \
         JOIN doc_categories_indexes i ON i.id = s.index_id \
         WHERE l.auto_indexed AND l.topic_id = $1",
    )
    .bind(topic_id)
    .fetch_all(&mut *conn)
    .await?;
    let locked = super::lock_categories(&mut *conn, &category_ids).await?;
    if locked.is_empty() {
        return Ok(());
    }
    let affected: Vec<i64> = sqlx::query_scalar(
        "DELETE FROM doc_categories_sidebar_links l USING doc_categories_sidebar_sections s, doc_categories_indexes i \
         WHERE s.id = l.sidebar_section_id AND i.id = s.index_id \
           AND l.auto_indexed AND l.topic_id = $1 AND i.category_id = ANY($2) \
         RETURNING i.category_id",
    )
    .bind(topic_id)
    .bind(&locked)
    .fetch_all(&mut *conn)
    .await?;
    let mut affected = affected;
    affected.sort_unstable();
    affected.dedup();
    if !affected.is_empty() {
        super::publish_sidebar_changes(&mut *conn, ctx, &affected).await?;
    }
    Ok(())
}

/// `AutoIndexer::Sync`: the stale auto-indexed links of one index go and
/// its categories' newest unlinked topics are added, as room allows.
pub async fn sync(conn: &mut PgConnection, ctx: &Ctx<'_>, index_id: i64) -> Result<(), AppError> {
    let category_id: Option<i64> =
        sqlx::query_scalar("SELECT category_id FROM doc_categories_indexes WHERE id = $1")
            .bind(index_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(category_id) = category_id else {
        return Ok(());
    };
    super::lock_categories(&mut *conn, &[category_id]).await?;
    let Some(index) = Index::load(&mut *conn, &ctx.urls, category_id).await? else {
        return Ok(());
    };
    let Some(section) = index.auto_index_section().cloned() else {
        return Ok(());
    };
    let matching = super::matching_category_ids(&mut *conn, &index.row).await?;
    let indexed = index.indexed_topic_ids();
    let to_add: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id::bigint, COALESCE(slug, '') FROM topics t WHERE category_id = ANY($1) AND visible \
           AND archetype = 'regular' AND deleted_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM shared_drafts sd WHERE sd.topic_id = t.id) \
           AND NOT (id = ANY($2)) ORDER BY created_at DESC LIMIT $3",
    )
    .bind(&matching)
    .bind(&indexed)
    .bind(MAX_LINKS_PER_SECTION as i64)
    .fetch_all(&mut *conn)
    .await?;
    let stale: Vec<i64> = sqlx::query_scalar(
        "SELECT l.id FROM doc_categories_sidebar_links l \
         JOIN doc_categories_sidebar_sections s ON s.id = l.sidebar_section_id \
         LEFT JOIN topics ON topics.id = l.topic_id \
         WHERE l.auto_indexed AND s.index_id = $1 AND ( \
           topics.id IS NULL OR topics.deleted_at IS NOT NULL OR topics.visible = false \
           OR topics.archetype != 'regular' OR NOT (topics.category_id = ANY($2)) \
           OR EXISTS (SELECT 1 FROM shared_drafts WHERE shared_drafts.topic_id = topics.id))",
    )
    .bind(index.row.id)
    .bind(&matching)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM doc_categories_sidebar_links WHERE id = ANY($1)")
        .bind(&stale)
        .execute(&mut *conn)
        .await?;
    let (count, max): (i64, Option<i32>) = sqlx::query_as(
        "SELECT count(*), max(position) FROM doc_categories_sidebar_links WHERE sidebar_section_id = $1",
    )
    .bind(section.id)
    .fetch_one(&mut *conn)
    .await?;
    let slots = (MAX_LINKS_PER_SECTION as i64 - count).max(0) as usize;
    let start = max.unwrap_or(-1) + 1;
    let mut added = 0;
    for (offset, (id, slug)) in to_add.iter().take(slots).enumerate() {
        super::writes::insert_topic_link(
            &mut *conn,
            section.id,
            &ctx.urls.topic_url(slug, *id),
            *id,
            start + offset as i32,
            true,
        )
        .await?;
        added += 1;
    }
    if added > 0 || !stale.is_empty() {
        super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
    }
    Ok(())
}

/// `has_auto_index_for_category?`: an automatic section in the
/// category's own index, or an ancestor's that includes subcategories.
async fn has_auto_index_for(
    conn: &mut PgConnection,
    category_id: i64,
) -> Result<bool, sqlx::Error> {
    let exists = |subcategories: bool| {
        format!(
            "SELECT EXISTS (SELECT 1 FROM doc_categories_indexes i \
               JOIN doc_categories_sidebar_sections s ON s.index_id = i.id \
               WHERE i.category_id = $1 AND i.index_topic_id = -1 AND s.auto_index{})",
            if subcategories {
                " AND i.auto_index_include_subcategories"
            } else {
                ""
            }
        )
    };
    let own: bool = sqlx::query_scalar(&exists(false))
        .bind(category_id)
        .fetch_one(&mut *conn)
        .await?;
    if own {
        return Ok(true);
    }
    let mut ancestor: Option<i64> = sqlx::query_scalar::<_, Option<i32>>(
        "SELECT parent_category_id FROM categories WHERE id = $1::bigint",
    )
    .bind(category_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten()
    .map(i64::from);
    let mut depth = 0;
    while let Some(id) = ancestor {
        depth += 1;
        if depth > 10 {
            break;
        }
        let found: bool = sqlx::query_scalar(&exists(true))
            .bind(id)
            .fetch_one(&mut *conn)
            .await?;
        if found {
            return Ok(true);
        }
        ancestor = sqlx::query_scalar::<_, Option<i32>>(
            "SELECT parent_category_id FROM categories WHERE id = $1::bigint",
        )
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
        .map(i64::from);
    }
    Ok(false)
}

/// HandleAutoIndex's `enqueue_add`: for a topic in a category with an
/// automatic section, while the plugin is enabled.
pub async fn topic_added(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    topic_id: i64,
    category_id: Option<i64>,
) -> Result<(), crate::plugins::PluginError> {
    if !super::enabled(settings)? {
        return Ok(());
    }
    let Some(category_id) = category_id else {
        return Ok(());
    };
    if has_auto_index_for(&mut *conn, category_id).await? {
        super::refresh::enqueue_auto_index(conn, "add", topic_id).await?;
    }
    Ok(())
}

/// HandleAutoIndex's `enqueue_remove`, while the plugin is enabled.
pub async fn topic_removed(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    topic_id: i64,
) -> Result<(), crate::plugins::PluginError> {
    if !super::enabled(settings)? {
        return Ok(());
    }
    Ok(super::refresh::enqueue_auto_index(conn, "remove", topic_id).await?)
}
