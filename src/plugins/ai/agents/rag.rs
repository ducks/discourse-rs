//! `RagDocumentFragment.link_target_and_uploads` and
//! `update_target_uploads` as the agents and tools admin call them: both
//! do nothing unless embeddings are on (`DiscourseAi::Embeddings.enabled?`),
//! and with embeddings on they index the uploads, which is the embeddings
//! slice's (ROADMAP 202e).

use serde_json::Value;
use sqlx::PgConnection;

use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// `DiscourseAi::Embeddings.enabled?`: embeddings on with a selected
/// definition that exists.
pub async fn embeddings_enabled(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<bool, AppError> {
    if !settings.get("ai_embeddings_enabled")?.truthy() {
        return Ok(false);
    }
    let selected = settings.get("ai_embeddings_selected_model")?.to_s();
    if crate::ruby::is_blank(&selected) {
        return Ok(false);
    }
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM embedding_definitions WHERE id = $1)")
            .bind(crate::ruby::to_i(&selected))
            .fetch_one(conn)
            .await?,
    )
}

/// `link_target_and_uploads(target, upload_ids)`
pub async fn link_target_and_uploads(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    upload_ids: &[Value],
) -> Result<(), AppError> {
    if upload_ids.is_empty() || !embeddings_enabled(conn, settings).await? {
        return Ok(());
    }
    Err(Unsupported("indexing RAG uploads for embeddings (ROADMAP 202e)").into())
}

/// `update_target_uploads(target, upload_ids)`
pub async fn update_target_uploads(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    _upload_ids: &[Value],
) -> Result<(), AppError> {
    if !embeddings_enabled(conn, settings).await? {
        return Ok(());
    }
    Err(Unsupported("indexing RAG uploads for embeddings (ROADMAP 202e)").into())
}
