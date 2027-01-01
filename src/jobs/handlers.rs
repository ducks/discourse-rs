//! The jobs: `Jobs::<Name>#execute(args)` ports, by name.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::{Job, JobError};
use crate::posting::links::{self, LinkPost};
use crate::pretty_text::cooked_post_processor;
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, AppState, Unsupported};

/// Runs a job by its Sidekiq name.
pub async fn run(state: &AppState, job: &Job) -> Result<(), JobError> {
    Ok(handler(state, job)?.await?)
}

/// The job's work, boxed as [`super::JobFuture`] says why.
fn handler<'a>(
    state: &'a AppState,
    job: &'a Job,
) -> Result<super::JobFuture<'a, AppError>, JobError> {
    Ok(match job.name.as_str() {
        "post_update_topic_tracking_state" => {
            Box::pin(async move { post_update_topic_tracking_state(state, &job.args).await })
        }
        "notify_reviewable" => {
            Box::pin(async move { reviewable_counts_job(state, &job.args, false).await })
        }
        "refresh_users_reviewable_counts" => {
            Box::pin(async move { reviewable_counts_job(state, &job.args, true).await })
        }
        "truncate_user_flag_stats" => Box::pin(async move {
            let mut conn = state.pool.acquire().await?;
            crate::reviewables::truncate_user_flag_stats(&mut conn, &job.args).await
        }),
        "cleanup_acls_for_deleted" => {
            Box::pin(async move { cleanup_acls_for_deleted(state, &job.args).await })
        }
        "bulk_grant_trust_level" => {
            Box::pin(async move { bulk_grant_trust_level(state, &job.args).await })
        }
        "notify_users_added_to_group" => {
            Box::pin(async move { notify_users_added_to_group(state, &job.args).await })
        }
        "automatic_group_membership" => {
            Box::pin(async move { automatic_group_membership(state, &job.args).await })
        }
        "update_group_mentions" => {
            Box::pin(async move { update_group_mentions(state, &job.args).await })
        }
        crate::plugins::chat::membership::DELETE_USER_MESSAGES_JOB => {
            Box::pin(async move { chat_delete_user_messages(state, &job.args).await })
        }
        crate::user_merger::MERGE_USER => {
            Box::pin(async move { crate::user_merger::merge_user_job(state, &job.args).await })
        }
        crate::user_anonymizer::ANONYMIZE_USER => {
            Box::pin(
                async move { crate::user_anonymizer::anonymize_user_job(state, &job.args).await },
            )
        }
        crate::username_changer::UPDATE_USERNAME => {
            Box::pin(
                async move { crate::username_changer::run_update_username(state, &job.args).await },
            )
        }
        crate::custom_emoji::REBAKE_JOB => {
            Box::pin(async move { crate::custom_emoji::rebake_posts(state, &job.args).await })
        }
        crate::plugins::reactions::like_sync::JOB => {
            Box::pin(async move { crate::plugins::reactions::like_sync::run(state).await })
        }
        crate::plugins::assign::jobs::ASSIGN_NOTIFICATION => Box::pin(async move {
            crate::plugins::assign::jobs::assign_notification(state, &job.args).await
        }),
        crate::plugins::assign::jobs::UNASSIGN_NOTIFICATION => Box::pin(async move {
            crate::plugins::assign::jobs::unassign_notification(state, &job.args).await
        }),
        crate::plugins::assign::jobs::REMIND_USER => {
            Box::pin(
                async move { crate::plugins::assign::jobs::remind_user(state, &job.args).await },
            )
        }
        crate::plugins::ai::ai_bot::schedule::CREATE_AI_REPLY => {
            Box::pin(async move { crate::plugins::ai::ai_bot::job::run(state, &job.args).await })
        }
        crate::plugins::ai::ai_bot::tool_approval::RESUME => Box::pin(async move {
            crate::plugins::ai::ai_bot::tool_approval::resume(state, &job.args).await
        }),
        crate::plugins::ai::ai_bot::external_title::TITLE_EXTERNAL_BOT_CONVERSATION => {
            Box::pin(async move {
                crate::plugins::ai::ai_bot::external_title::run(state, &job.args).await
            })
        }
        crate::plugins::ai::ai_bot::sharing::ADJUST_UPLOAD_SECURITY => Box::pin(async move {
            crate::plugins::ai::ai_bot::sharing::adjust_upload_security(state, &job.args).await
        }),
        "feature_topic_users" => {
            Box::pin(async move { feature_topic_users(state, &job.args).await })
        }
        "unpin_topic" => Box::pin(async move {
            let mut conn = state.pool.acquire().await?;
            crate::topic_status::unpin_topic_job(&mut conn, &job.args).await
        }),
        "remove_banner" => Box::pin(async move {
            let mut tx = state.pool.begin().await?;
            let s = settings(state, &mut tx).await?;
            let host = crate::pretty_text::Host::from_state(state);
            let ctx = crate::posting::Ctx {
                host: &host,
                settings: &s,
                config: &state.config,
                i18n: &state.i18n,
                bus: &state.bus,
            };
            crate::topics::banner::remove_banner_job(&mut tx, &ctx, &job.args).await?;
            tx.commit().await?;
            Ok(())
        }),
        "sync_topic_user_bookmarked" => {
            Box::pin(async move { sync_topic_user_bookmarked(state, &job.args).await })
        }
        "process_post" => Box::pin(async move { process_post(state, &job.args).await }),
        "generate_topic_thumbnails" => {
            Box::pin(async move { generate_topic_thumbnails(state, &job.args).await })
        }
        "generate_topic_og_image" => {
            Box::pin(async move { generate_topic_og_image(state, &job.args).await })
        }
        super::crawl_topic_link::CRAWL_TOPIC_LINK => {
            Box::pin(
                async move { super::crawl_topic_link::crawl_topic_link(state, &job.args).await },
            )
        }
        super::hotlinked_images::PULL_HOTLINKED_IMAGES => Box::pin(async move {
            super::hotlinked_images::pull_hotlinked_images(state, &job.args).await
        }),
        "rebake_quoted_posts_for_user" => {
            Box::pin(async move { rebake_quoted_posts_for_user(state, &job.args).await })
        }
        super::badges::BACKFILL_BADGE => {
            Box::pin(async move { super::badges::backfill_badge(state, &job.args).await })
        }
        crate::admin::badges::MASS_AWARD_BADGE => {
            Box::pin(async move { crate::admin::badges::mass_award_badge(state, &job.args).await })
        }
        crate::admin::badges::BULK_USER_TITLE_UPDATE => {
            Box::pin(
                async move { crate::admin::badges::bulk_user_title_update(state, &job.args).await },
            )
        }
        crate::sidebar_backfill::JOB => {
            Box::pin(async move { crate::sidebar_backfill::run(state, &job.args).await })
        }
        "post_alert" => Box::pin(async move { post_alert(state, &job.args).await }),
        "notify_tag_change" => {
            Box::pin(async move { notify_job(state, &job.args, NotifyJob::TagChange).await })
        }
        "notify_category_change" => {
            Box::pin(async move { notify_job(state, &job.args, NotifyJob::CategoryChange).await })
        }
        "notify_post_revision" => {
            Box::pin(async move { notify_job(state, &job.args, NotifyJob::PostRevision).await })
        }
        super::problem_checks::RUN_PROBLEM_CHECK => {
            Box::pin(
                async move { super::problem_checks::run_problem_check(state, &job.args).await },
            )
        }
        "group_pm_update_summary" => {
            Box::pin(async move { group_pm_update_summary(state, &job.args).await })
        }
        "group_pm_alert" => Box::pin(async move { group_pm_alert(state, &job.args).await }),
        "close_poll" => Box::pin(async move { close_poll(state, &job.args).await }),
        "delete_inaccessible_notifications" => {
            Box::pin(async move { delete_inaccessible_notifications(state, &job.args).await })
        }
        "user_email" => Box::pin(async move { user_email(state, &job.args, false).await }),
        // UserSuspender enqueues it by class.
        "critical_user_email" | "Jobs::CriticalUserEmail" => {
            Box::pin(async move { user_email(state, &job.args, true).await })
        }
        "send_system_message" => {
            Box::pin(async move { send_system_message(state, &job.args).await })
        }
        "send_email_login_code" => {
            Box::pin(async move { send_email_login_code(state, &job.args).await })
        }
        "send_session_confirmation_code" => {
            Box::pin(async move { send_session_confirmation_code(state, &job.args).await })
        }
        crate::bulk_invite::BULK_INVITE => {
            Box::pin(async move { crate::bulk_invite::bulk_invite(state, &job.args).await })
        }
        crate::bulk_invite::PROCESS_BULK_INVITE_EMAILS => {
            Box::pin(async move { crate::bulk_invite::process_bulk_invite_emails(state).await })
        }
        crate::invite_mailer::INVITE_PASSWORD_INSTRUCTIONS_EMAIL => Box::pin(async move {
            crate::invite_mailer::invite_password_instructions_email(state, &job.args).await
        }),
        crate::invite_mailer::INVITE_EMAIL => {
            Box::pin(async move { crate::invite_mailer::invite_email(state, &job.args).await })
        }
        "admin_confirmation_email" => {
            Box::pin(async move { admin_confirmation_email(state, &job.args).await })
        }
        crate::bot_roles::confirmation::EMAIL_JOB => {
            Box::pin(async move { bot_admin_confirmation_email(state, &job.args).await })
        }
        crate::backup_restore::jobs::DOWNLOAD_BACKUP_EMAIL => Box::pin(async move {
            crate::backup_restore::jobs::download_backup_email(state, &job.args).await
        }),
        crate::backup_restore::jobs::BACKUP_CHUNKS_MERGER => Box::pin(async move {
            crate::backup_restore::jobs::backup_chunks_merger(state, &job.args).await
        }),
        crate::backup_restore::jobs::SPAWN_BACKUP_RESTORE => Box::pin(async move {
            crate::backup_restore::jobs::spawn_backup_restore(state, &job.args).await
        }),
        crate::backup_restore::jobs::CREATE_BACKUP => {
            Box::pin(async move { crate::backup_restore::jobs::create_backup(state).await })
        }
        // Fires user_added_to_group / user_removed_from_group, which core
        // only hands to web hooks (user_added_to_group's: the removal's
        // come from GroupManager alone).
        "publish_group_membership_updates" => {
            Box::pin(async move { publish_group_membership_updates(state, &job.args).await })
        }
        // UserAuthToken.is_suspicious compares the login's location with the
        // user's earlier ones, through MaxMind's databases; without them
        // (no license key to download them) no login is suspicious.
        "suspicious_login" => Box::pin(async move {
            if std::env::var("DISCOURSE_MAXMIND_LICENSE_KEY").is_ok_and(|k| !k.is_empty()) {
                Err(Unsupported("suspicious logins by location (MaxMind)").into())
            } else {
                Ok(())
            }
        }),
        "process_email" => Box::pin(async move { process_email(state, &job.args).await }),
        crate::new_features::REFRESH_JOB => {
            Box::pin(async move { refresh_latest_new_feature(state).await })
        }
        "index_user_fields_for_search" => {
            Box::pin(async move { index_user_fields_for_search(state, &job.args).await })
        }
        "create_avatar_thumbnails" => {
            Box::pin(async move { create_avatar_thumbnails(state, &job.args).await })
        }
        "update_gravatar" => Box::pin(async move { update_gravatar(state, &job.args).await }),
        "download_avatar_from_url" => {
            Box::pin(async move { download_avatar_from_url(state, &job.args).await })
        }
        name if crate::plugins::documentation::refresh::JOBS.contains(&name) => {
            Box::pin(async move {
                crate::plugins::documentation::refresh::run_job(state, name, &job.args).await
            })
        }
        name if crate::plugins::gamification::jobs::REGULAR.contains(&name) => {
            Box::pin(async move {
                crate::plugins::gamification::jobs::run(state, name, &job.args).await
            })
        }
        name if crate::plugins::narrative_bot::jobs::JOBS.contains(&name) => Box::pin(async move {
            crate::plugins::narrative_bot::jobs::run_boxed(state, name, &job.args).await
        }),
        crate::plugins::cakeday::jobs::FIX_INVALID_DATE_OF_BIRTH
        | crate::plugins::cakeday::jobs::MIGRATE_DATE_OF_BIRTH => Box::pin(async move {
            crate::plugins::cakeday::jobs::run(state, &job.name, &job.args).await
        }),
        "Jobs::DiscourseTopicVoting::BackfillBadges" => {
            Box::pin(async move { topic_voting_backfill_badges(state, &job.args).await })
        }
        "Jobs::DiscourseTopicVoting::VoteRelease" => {
            Box::pin(async move { topic_voting_vote_release(state, &job.args).await })
        }
        crate::plugins::chat::auto_join::UPDATE_USER_COUNT_JOB => {
            Box::pin(async move { chat_update_channel_user_count(state, &job.args).await })
        }
        crate::plugins::chat::create::PROCESS_MESSAGE_JOB => {
            Box::pin(async move { chat_process_message(state, &job.args).await })
        }
        crate::plugins::chat::processor::PULL_HOTLINKED_IMAGES_JOB => Box::pin(async move {
            crate::plugins::chat::processor::pull_hotlinked_images(state, &job.args).await
        }),
        crate::plugins::chat::create::UPDATE_THREAD_REPLY_COUNT_JOB => {
            Box::pin(async move { chat_update_thread_reply_count(state, &job.args).await })
        }
        crate::plugins::chat::threads::MARK_ALL_CHANNEL_THREADS_READ_JOB => Box::pin(async move {
            crate::plugins::chat::threads::mark_all_channel_threads_read(&state.pool, &job.args)
                .await
        }),
        crate::plugins::chat::notify::NOTIFY_MENTIONED_JOB => {
            Box::pin(async move { chat_notify_mentioned(state, &job.args).await })
        }
        crate::plugins::chat::notify::NOTIFY_WATCHING_JOB => {
            Box::pin(async move { chat_notify_watching(state, &job.args).await })
        }
        crate::plugins::chat::summary_email::EMAIL_NOTIFICATIONS_JOB => Box::pin(async move {
            crate::plugins::chat::summary_email::send_unread_mentions_summary(state).await
        }),
        crate::plugins::chat::scheduled::AUTO_JOIN_USERS => Box::pin(async move {
            crate::plugins::chat::scheduled::auto_join_users(state, &job.args).await
        }),
        crate::plugins::chat::channel_settings::CHANNEL_DELETE_JOB => Box::pin(async move {
            crate::plugins::chat::channel_settings::channel_delete(state, &job.args).await
        }),
        crate::plugins::chat::archive::ARCHIVE_JOB => Box::pin(async move {
            crate::plugins::chat::archive::channel_archive_job(state, &job.args).await
        }),
        crate::plugins::chat::scheduled::KICK_USERS_FROM_CHANNEL => Box::pin(async move {
            crate::plugins::chat::scheduled::kick_users_from_channel(state, &job.args).await
        }),
        name if super::topic_timers::JOBS.contains(&name) => {
            Box::pin(async move { super::topic_timers::run(state, name, &job.args).await })
        }
        crate::web_hooks::emit::EMIT_WEB_HOOK_EVENT => {
            Box::pin(
                async move { crate::web_hooks::emit::emit_web_hook_event(state, &job.args).await },
            )
        }
        // Scheduled, but it takes a date.
        crate::web_hooks::jobs::AGGREGATE_WEB_HOOKS_EVENTS => Box::pin(async move {
            crate::web_hooks::jobs::aggregate_web_hooks_events(state, &job.args).await
        }),
        name if super::is_scheduled(name) => {
            Box::pin(async move { super::run_scheduled(state, name).await })
        }
        "Jobs::DiscourseTopicVoting::VoteReclaim" => Box::pin(async move {
            let mut tx = match state.pool.begin().await {
                Ok(tx) => tx,
                Err(e) => return Err(AppError::from(e)),
            };
            match crate::plugins::topic_voting::lifecycle::vote_reclaim(&mut tx, &job.args).await {
                Ok(()) => tx.commit().await.map_err(AppError::from),
                Err(e) => Err(e),
            }
        }),
        other => match crate::plugin_api::job_owner(other) {
            Some(plugin) => Box::pin(async move { plugin.run_job(state, other, &job.args).await }),
            None => {
                return Err(JobError::Unported(format!(
                    "not ported yet: the {other} job"
                )));
            }
        },
    })
}

/// `Jobs::RefreshLatestNewFeature`
async fn refresh_latest_new_feature(state: &AppState) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    crate::new_features::refresh_latest(&mut conn, state).await
}

/// `Jobs::CreateAvatarThumbnails`
async fn create_avatar_thumbnails(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(upload_id) = int_arg(args, "upload_id")? else {
        return Err(Unsupported(
            "create_avatar_thumbnails without an upload_id (InvalidParameters)",
        )
        .into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    let store = crate::file_store::FileStore::for_site(&state.config, &s)?;
    crate::optimized_images::create_avatar_thumbnails(&mut conn, &s, &store, upload_id).await
}

/// `Jobs::UpdateGravatar`, outside a transaction as in Rails: the attempt
/// stays recorded when the download fails.
async fn update_gravatar(state: &AppState, args: &Value) -> Result<(), AppError> {
    let (Some(user_id), Some(avatar_id)) = (int_arg(args, "user_id")?, int_arg(args, "avatar_id")?)
    else {
        return Ok(());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    crate::user_avatar::update_gravatar_job(state, &mut conn, &s, user_id, avatar_id).await
}

/// `Jobs::DownloadAvatarFromUrl`
async fn download_avatar_from_url(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::user_avatar::download_avatar_from_url_job(state, &mut tx, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::AutomaticGroupMembership (group_manager).
async fn automatic_group_membership(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(group_id) = int_arg(args, "group_id")? else {
        return Err(Unsupported(
            "automatic_group_membership without a group_id (InvalidParameters)",
        )
        .into());
    };
    let mut tx = state.pool.begin().await?;
    let s = SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let host = crate::pretty_text::Host::from_state(state);
    let promotion = crate::promotion::Ctx {
        settings: &s,
        i18n: &state.i18n,
        host: &host,
        config: &state.config,
    };
    let cx = crate::group_manager::Cx {
        state,
        promotion: &promotion,
    };
    crate::group_manager::automatic_group_membership(&mut tx, &cx, group_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::NotifyUsersAddedToGroup: each user (by id) sent the
/// user_added_to_group_as_member system message.
async fn notify_users_added_to_group(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(group_id) = int_arg(args, "group_id")? else {
        return Ok(());
    };
    let user_ids: Vec<i32> = args["user_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_i64().map(|n| n as i32))
        .collect();
    if user_ids.is_empty() {
        return Ok(());
    }
    let mut conn = state.pool.acquire().await?;
    let group: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT name, full_name FROM groups WHERE id = $1")
            .bind(group_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((name, full_name)) = group else {
        return Ok(());
    };
    let users: Vec<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) ORDER BY id")
        .bind(&user_ids)
        .fetch_all(&mut *conn)
        .await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let preferred = full_name
        .filter(|f| !f.trim().is_empty())
        .unwrap_or_else(|| name.clone());
    // Group#notify_added_to_group(user, owner:)
    let message = if args["owner"] == json!(true) {
        "user_added_to_group_as_owner"
    } else {
        "user_added_to_group_as_member"
    };
    for user_id in users {
        crate::system_message::create_from_system_user(
            &state.pool,
            &ctx,
            user_id,
            message,
            &[
                ("group_name".to_string(), preferred.clone()),
                ("group_path".to_string(), format!("/g/{name}")),
            ],
        )
        .await?;
    }
    Ok(())
}

/// Jobs::UpdateGroupMentions (GroupMentionsUpdater): the renamed group's
/// mentions rewritten in the posts that have one. Rewriting a post's raw
/// (a save without validation or revision) is not ported, so a group
/// with mentions to rewrite is refused.
async fn update_group_mentions(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(group_id) = int_arg(args, "group_id")? else {
        return Ok(());
    };
    let previous = args["previous_name"].as_str().unwrap_or_default();
    let mut conn = state.pool.acquire().await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1)")
        .bind(group_id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    let posts: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE cooked LIKE '%class=\"mention-group%' AND raw LIKE $1)",
    )
    .bind(format!("%@{previous}%"))
    .fetch_one(&mut *conn)
    .await?;
    if posts {
        return Err(
            Unsupported("rewriting a renamed group's mentions (GroupMentionsUpdater)").into(),
        );
    }
    Ok(())
}

/// Jobs::BulkGrantTrustLevel: each user (by id) recalculated from their
/// previous trust level, or granted the level (TrustLevelGranter).
/// Jobs::IndexUserFieldsForSearch
async fn index_user_fields_for_search(state: &AppState, args: &Value) -> Result<(), AppError> {
    // `"user_field_#{nil}"` matches no row.
    let Some(id) = int_arg(args, "user_field_id")? else {
        return Ok(());
    };
    let mut conn = state.pool.acquire().await?;
    crate::user_fields::index_for_search(&mut conn, id).await?;
    Ok(())
}

async fn bulk_grant_trust_level(state: &AppState, args: &Value) -> Result<(), AppError> {
    let user_ids: Vec<i32> = args["user_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_i64().map(|n| n as i32))
        .collect();
    if user_ids.is_empty() {
        return Err(
            Unsupported("bulk_grant_trust_level without user_ids (InvalidParameters)").into(),
        );
    }
    let recalculate = bool_arg(args, "recalculate");
    let level = int_arg(args, "trust_level")?;
    if level.is_none() && !recalculate {
        return Err(Unsupported(
            "bulk_grant_trust_level without a trust_level (InvalidParameters)",
        )
        .into());
    }
    let mut tx = state.pool.begin().await?;
    let settings =
        SiteSettings::load(&mut tx, &state.site_setting_defs, &state.config.globals).await?;
    let host = crate::pretty_text::Host::from_state(state);
    let cx = crate::promotion::Ctx {
        settings: &settings,
        i18n: &state.i18n,
        host: &host,
        config: &state.config,
    };
    let existing: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) ORDER BY id")
            .bind(&user_ids)
            .fetch_all(&mut *tx)
            .await?;
    for user_id in existing {
        if recalculate {
            crate::promotion::recalculate_with(&mut tx, &cx, user_id, None, true).await?;
        } else if let Some(level) = level {
            crate::group_manager::grant_trust_level(&mut tx, &cx, user_id, level).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Jobs::PublishGroupMembershipUpdates: user_added_to_group or
/// user_removed_from_group for each human user, which core hands only to
/// web hooks (and only additions: the removals' come from GroupManager).
async fn publish_group_membership_updates(state: &AppState, args: &Value) -> Result<(), AppError> {
    let added = match args["type"].as_str() {
        Some("add") => true,
        Some("remove") => false,
        _ => {
            return Err(std::io::Error::other("Discourse::InvalidParameters: type").into());
        }
    };
    let mut conn = state.pool.acquire().await?;
    let Some(group_id) = args["group_id"].as_i64().map(|id| id as i32) else {
        return Ok(());
    };
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM groups WHERE id = $1)")
        .bind(group_id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists || !added || !crate::web_hooks::active(&mut conn, "user_added_to_group").await? {
        return Ok(());
    }
    let user_ids: Vec<i32> = args["user_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_i64().map(|id| id as i32))
        .collect();
    let users: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) AND id > 0 ORDER BY ctid")
            .bind(&user_ids)
            .fetch_all(&mut *conn)
            .await?;
    let s = SiteSettings::load(&mut conn, &state.site_setting_defs, &state.config.globals).await?;
    let payloads = crate::web_hooks::Payloads {
        settings: &s,
        i18n: &state.i18n,
        config: &state.config,
    };
    for user_id in users {
        let group_user_id: Option<i64> = sqlx::query_scalar(
            "SELECT id::int8 FROM group_users WHERE group_id = $1 AND user_id = $2",
        )
        .bind(group_id)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(group_user_id) = group_user_id else {
            return Err(
                Unsupported("a membership update for a user no longer in the group").into(),
            );
        };
        crate::web_hooks::enqueue_group_user_hooks(
            &mut conn,
            &payloads,
            "user_added_to_group",
            group_user_id,
            group_id,
            None,
        )
        .await?;
    }
    Ok(())
}

/// Jobs::CleanupAclsForDeleted: a deleted group or user taken out of the
/// access control lists, the lists left with no one deleted.
async fn cleanup_acls_for_deleted(state: &AppState, args: &Value) -> Result<(), AppError> {
    let group_id = int_arg(args, "group_id")?;
    let user_id = int_arg(args, "user_id")?;
    if group_id.is_none() && user_id.is_none() {
        return Ok(());
    }
    let mut tx = state.pool.begin().await?;
    for (column, id) in [
        ("allowed_group_ids", group_id),
        ("allowed_user_ids", user_id),
    ] {
        if let Some(id) = id {
            sqlx::query(&format!(
                "UPDATE access_control_lists SET {column} = array_remove({column}, $1::bigint), \
                                                 updated_at = clock_timestamp() \
                 WHERE {column} @> ARRAY[$1::bigint]"
            ))
            .bind(id)
            .execute(&mut *tx)
            .await?;
        }
    }
    sqlx::query(
        "DELETE FROM access_control_lists \
         WHERE allowed_group_ids = '{}'::bigint[] AND allowed_user_ids = '{}'::bigint[]",
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::Chat::DeleteUserMessages
async fn chat_delete_user_messages(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(user_id) = int_arg(args, "user_id")? else {
        return Ok(());
    };
    crate::plugins::chat::scheduled::delete_user_messages(state, user_id).await
}

/// Jobs::DiscourseTopicVoting::VoteRelease
async fn topic_voting_vote_release(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::plugins::topic_voting::lifecycle::vote_release(&mut tx, &state.bus, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::Chat::UpdateChannelUserCount
async fn chat_update_channel_user_count(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::plugins::chat::auto_join::update_user_count(&mut tx, &state.bus, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::DiscourseTopicVoting::BackfillBadges: the voting badges
/// backfilled for the topic's first post.
async fn topic_voting_backfill_badges(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(topic_id) = int_arg(args, "topic_id")? else {
        return Ok(());
    };
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    if !s.get("enable_badges")?.truthy() {
        return Ok(());
    }
    let first_post: Option<i32> =
        sqlx::query_scalar("SELECT id FROM posts WHERE topic_id = $1 AND post_number = 1")
            .bind(topic_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(first_post) = first_post else {
        return Ok(());
    };
    let badges = crate::badge_granter::Badge::enabled_named(
        &mut tx,
        &crate::plugins::topic_voting::BADGE_NAMES,
    )
    .await?;
    for badge in &badges {
        crate::badge_granter::backfill(
            &mut tx,
            &state.bus,
            &s,
            &state.i18n,
            badge,
            Some(crate::badge_granter::Scope::Posts(&[first_post])),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

fn int_arg(args: &Value, key: &str) -> Result<Option<i32>, AppError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v
            .as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        {
            Some(n) => Ok(Some(n as i32)),
            None => Err(Unsupported("job arguments that are not ids").into()),
        },
    }
}

fn bool_arg(args: &Value, key: &str) -> bool {
    matches!(args.get(key), Some(Value::Bool(true)))
}

async fn settings(state: &AppState, conn: &mut PgConnection) -> Result<SiteSettings, AppError> {
    Ok(SiteSettings::load(conn, &state.site_setting_defs, &state.config.globals).await?)
}

/// `Jobs::PostUpdateTopicTrackingState`: a regular topic's lists and
/// counts told about a post, in one transaction. Messages
/// (PrivateMessageTopicTrackingState, TopicGroup.new_message_update) are
/// not ported and left alone, as before.
/// Jobs::NotifyReviewable, or Jobs::RefreshUsersReviewableCounts with
/// `refresh`: staff's reviewable counts on MessageBus.
async fn reviewable_counts_job(
    state: &AppState,
    args: &Value,
    refresh: bool,
) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    if refresh {
        crate::reviewables::refresh_users_reviewable_counts(&mut conn, &state.bus, &s, args).await
    } else {
        crate::reviewables::notify_reviewable(&mut conn, &state.bus, &s, args).await
    }
}

async fn post_update_topic_tracking_state(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(post_id) = args.get("post_id").and_then(Value::as_i64) else {
        return Ok(());
    };
    let mut tx = state.pool.begin().await?;
    let post: Option<(i32, i32, i32, String)> = sqlx::query_as(
        "SELECT p.topic_id, p.post_number, p.post_type, t.archetype FROM posts p \
         JOIN topics t ON t.id = p.topic_id WHERE p.id = $1",
    )
    .bind(post_id as i32)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((topic_id, post_number, post_type, archetype)) = post else {
        return Ok(());
    };
    if post_type == crate::posting::post_types::SMALL_ACTION {
        return Ok(());
    }
    let s = settings(state, &mut tx).await?;
    if archetype == "private_message" {
        if post_number > 1 {
            crate::pm_tracking_state::publish_unread(&state.bus, &s, &mut tx, post_id as i32)
                .await?;
        }
        // TopicGroup.new_message_update for the topic's last poster.
        let last_poster: Option<i32> =
            sqlx::query_scalar("SELECT last_post_user_id FROM topics WHERE id = $1")
                .bind(topic_id)
                .fetch_one(&mut *tx)
                .await?;
        if let Some(last_poster) = last_poster {
            crate::posting::group_messages::new_message_update(
                &state.bus,
                &mut tx,
                last_poster,
                topic_id,
                post_number,
            )
            .await?;
        }
        tx.commit().await?;
        return Ok(());
    }
    use crate::topic_tracking_state as tracking;
    tracking::publish_unmuted(&state.bus, &mut tx, topic_id).await?;
    if post_number > 1 {
        tracking::publish_muted(&state.bus, &mut tx, topic_id).await?;
        tracking::publish_unread(&state.bus, &s, &mut tx, post_id as i32).await?;
    }
    if post_type != crate::posting::post_types::WHISPER {
        tracking::publish_latest(&state.bus, &s, &mut tx, topic_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `Jobs::FeatureTopicUsers` -> `TopicFeaturedUsers#choose`: the four
/// featured posters and the participant count.
async fn feature_topic_users(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(topic_id) = int_arg(args, "topic_id")? else {
        return Err(
            Unsupported("feature_topic_users without a topic_id (InvalidParameters)").into(),
        );
    };
    let mut conn = state.pool.acquire().await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1)")
        .bind(topic_id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    choose_featured_users(&mut conn, topic_id).await
}

/// `Jobs::SyncTopicUserBookmarked`: each topic user's bookmarked flag
/// from their live bookmarks in the topic. Flags are cleared only when
/// someone still has one there: the clearing update joins the counts.
async fn sync_topic_user_bookmarked(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(topic_id) = int_arg(args, "topic_id")? else {
        return Err(Unsupported(
            "sync_topic_user_bookmarked without a topic_id (InvalidParameters)",
        )
        .into());
    };
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "CREATE TEMP TABLE tmp_sync_topic_user_bookmarks ON COMMIT DROP AS \
         SELECT bookmarks.user_id, COUNT(*) AS count FROM bookmarks \
         LEFT JOIN posts ON posts.id = bookmarks.bookmarkable_id AND bookmarks.bookmarkable_type = 'Post' \
         LEFT JOIN topics ON (topics.id = bookmarks.bookmarkable_id AND bookmarks.bookmarkable_type = 'Topic') \
           OR (topics.id = posts.topic_id) \
         WHERE (topics.id = $1 OR posts.topic_id = $1) \
           AND posts.deleted_at IS NULL AND topics.deleted_at IS NULL \
         GROUP BY bookmarks.user_id",
    )
    .bind(topic_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE topic_users SET bookmarked = true FROM tmp_sync_topic_user_bookmarks t \
         WHERE topic_users.user_id = t.user_id AND topic_users.topic_id = $1 AND t.count > 0",
    )
    .bind(topic_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE topic_users SET bookmarked = false FROM tmp_sync_topic_user_bookmarks \
         WHERE topic_users.topic_id = $1 AND topic_users.bookmarked = true \
           AND topic_users.user_id NOT IN (SELECT user_id FROM tmp_sync_topic_user_bookmarks)",
    )
    .bind(topic_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// `TopicFeaturedUsers#choose` (what Topic#feature_topic_users runs).
pub(crate) async fn choose_featured_users(
    conn: &mut sqlx::PgConnection,
    topic_id: i32,
) -> Result<(), AppError> {
    featured_users(&mut *conn, Some(topic_id)).await?;
    // update_participant_count
    sqlx::query(
        "UPDATE topics SET participant_count = (SELECT COUNT(DISTINCT user_id) FROM posts \
           WHERE topic_id = $1 AND NOT hidden AND post_type IN (1, 2, 3) AND deleted_at IS NULL) \
         WHERE id = $1",
    )
    .bind(topic_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `TopicFeaturedUsers.ensure_consistency!(topic_id)` (every topic for
/// None): two frequent and two recent posters other than the topic's
/// creator and last poster.
pub(crate) async fn featured_users(
    conn: &mut sqlx::PgConnection,
    topic_id: Option<i32>,
) -> Result<(), AppError> {
    sqlx::query(
        "WITH poster_stats AS ( \
           SELECT t.id, t.user_id AS topic_user_id, t.last_post_user_id, p.user_id, COUNT(*) post_count, \
                  MAX(p.created_at) last_post_date, MAX(p.id) last_post_id, \
                  ROW_NUMBER() OVER (PARTITION BY t.id ORDER BY MAX(p.created_at) DESC, MAX(p.id) DESC) AS recent_rank \
           FROM topics t JOIN posts p ON p.topic_id = t.id \
           WHERE p.deleted_at IS NULL AND NOT p.hidden AND p.post_type IN (1, 2, 3) \
             AND p.user_id <> t.user_id AND p.user_id <> t.last_post_user_id AND ($1::int IS NULL OR t.id = $1) \
           GROUP BY t.id, t.user_id, t.last_post_user_id, p.user_id), \
         selected_recent_posters AS ( \
           SELECT id, user_id, recent_rank + 2 AS rank FROM poster_stats \
           WHERE topic_user_id = last_post_user_id AND recent_rank <= 2 \
           UNION ALL \
           SELECT id, user_id, recent_rank + 2 AS rank FROM poster_stats \
           WHERE topic_user_id <> last_post_user_id AND recent_rank <= 1), \
         selected_frequent_posters AS ( \
           SELECT id, user_id, ROW_NUMBER() OVER (PARTITION BY id ORDER BY post_count DESC, last_post_date DESC, last_post_id DESC) AS rank \
           FROM poster_stats WHERE topic_user_id = last_post_user_id AND recent_rank > 2 \
           UNION ALL \
           SELECT id, user_id, ROW_NUMBER() OVER (PARTITION BY id ORDER BY post_count DESC, last_post_date DESC, last_post_id DESC) AS rank \
           FROM poster_stats WHERE topic_user_id <> last_post_user_id AND recent_rank > 1), \
         selected_topic_posters AS ( \
           SELECT id, user_id, rank FROM selected_frequent_posters WHERE rank <= 2 \
           UNION ALL \
           SELECT id, user_id, rank FROM selected_recent_posters) \
         UPDATE topics tt SET \
           featured_user1_id = x.featured_user1, featured_user2_id = x.featured_user2, \
           featured_user3_id = x.featured_user3, featured_user4_id = x.featured_user4 \
         FROM topics AS tt2 \
         LEFT OUTER JOIN ( \
           SELECT id, \
             MAX(CASE WHEN rank = 1 THEN user_id END) featured_user1, \
             MAX(CASE WHEN rank = 2 THEN user_id END) featured_user2, \
             MAX(CASE WHEN rank = 3 THEN user_id END) featured_user3, \
             MAX(CASE WHEN rank = 4 THEN user_id END) featured_user4 \
           FROM selected_topic_posters GROUP BY id) x ON x.id = tt2.id \
         WHERE tt.id = tt2.id AND ( \
           COALESCE(tt.featured_user1_id, -99) <> COALESCE(x.featured_user1, -99) OR \
           COALESCE(tt.featured_user2_id, -99) <> COALESCE(x.featured_user2, -99) OR \
           COALESCE(tt.featured_user3_id, -99) <> COALESCE(x.featured_user3, -99) OR \
           COALESCE(tt.featured_user4_id, -99) <> COALESCE(x.featured_user4, -99)) \
         AND ($1::int IS NULL OR tt.id = $1)",
    )
    .bind(topic_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `Badge::FirstEmoji`
const FIRST_EMOJI_BADGE: i32 = 41;
/// `Badge::FirstOnebox`
const FIRST_ONEBOX_BADGE: i32 = 42;
/// `Badge::FirstReplyByEmail`
const FIRST_REPLY_BY_EMAIL_BADGE: i32 = 43;

/// `has_emoji?`: an emoji image outside the quotes.
fn has_emoji_outside_quotes(html: &str) -> bool {
    use crate::pretty_text::cleanup::{all_elements, element_name, has_class, parse};
    let dom = parse(html);
    let mut in_quote = std::collections::HashSet::new();
    for e in all_elements(&dom) {
        if has_class(&e, "quote") {
            for inner in crate::pretty_text::cleanup::all_elements_within(&e) {
                in_quote.insert(std::rc::Rc::as_ptr(&inner));
            }
        }
    }
    all_elements(&dom).iter().any(|e| {
        element_name(e) == Some("img")
            && has_class(e, "emoji")
            && !in_quote.contains(&std::rc::Rc::as_ptr(e))
    })
}

/// `Jobs::RebakeQuotedPostsForUser` -> `Post.rebake_all_quoted_posts`: the
/// posts quoting the user's posts are left for Post.rebake_old to bake
/// again (their baked_version cleared).
async fn rebake_quoted_posts_for_user(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(user_id) = int_arg(args, "user_id")? else {
        return Ok(());
    };
    sqlx::query(
        "WITH user_quoted_posts AS ( \
           SELECT post_id FROM quoted_posts \
           WHERE quoted_post_id IN (SELECT id FROM posts WHERE user_id = $1)) \
         UPDATE posts SET baked_version = NULL \
         WHERE baked_version IS NOT NULL AND id IN (SELECT post_id FROM user_quoted_posts)",
    )
    .bind(user_id)
    .execute(&state.pool)
    .await?;
    Ok(())
}

/// For remove_full_quote_on_direct_reply: when the cooked has exactly one
/// top-level quote (`@doc.xpath("aside[contains(@class, 'quote')]")`),
/// the stripped text of `@doc.css("aside.quote:first-child blockquote")
/// .first` (the first blockquote, in document order, inside a quote no
/// element precedes; empty without one).
fn single_quote_text(cooked: &str) -> Option<String> {
    use crate::pretty_text::cleanup::{
        all_elements, attr, element_name, fragment_root, has_class, parse, text,
    };
    use markup5ever_rcdom::Handle;
    let dom = parse(cooked);
    let top_quotes = fragment_root(&dom)
        .children
        .borrow()
        .iter()
        .filter(|n| {
            element_name(n) == Some("aside")
                && attr(n, "class").is_some_and(|c| c.contains("quote"))
        })
        .count();
    if top_quotes != 1 {
        return None;
    }
    fn parent(node: &Handle) -> Option<Handle> {
        let weak = node.parent.take();
        node.parent.set(weak.clone());
        weak.and_then(|w| w.upgrade())
    }
    let first_child = |node: &Handle| {
        parent(node).is_some_and(|p| {
            p.children
                .borrow()
                .iter()
                .find(|c| element_name(c).is_some())
                .is_some_and(|c| std::rc::Rc::ptr_eq(c, node))
        })
    };
    let in_first_quote = |node: &Handle| {
        let mut current = parent(node);
        while let Some(ancestor) = current {
            if element_name(&ancestor) == Some("aside")
                && has_class(&ancestor, "quote")
                && first_child(&ancestor)
            {
                return true;
            }
            current = parent(&ancestor);
        }
        false
    };
    Some(
        all_elements(&dom)
            .into_iter()
            .find(|n| element_name(n) == Some("blockquote") && in_first_quote(n))
            .map(|n| crate::ruby::strip(&text(&n)).to_string())
            .unwrap_or_default(),
    )
}

/// `only_the_quote_is_removed?`: the cut, made without parsing the raw,
/// leaves the rest of the post cooked as it was with the quote in place.
/// Otherwise it took markup that held something back (a code fence).
async fn only_the_quote_is_removed(
    host: &crate::pretty_text::Host,
    topic_id: i32,
    raw: &str,
    quoteless: &str,
) -> Result<bool, AppError> {
    use crate::pretty_text::cleanup::{attr, element_name, fragment_root, node_html, parse};
    let options = crate::pretty_text::MarkdownOptions {
        topic_id: Some(i64::from(topic_id)),
        ..Default::default()
    };
    let with_quote = crate::pretty_text::cook(host, raw, &options).await?;
    let without = crate::pretty_text::cook(host, quoteless, &options).await?;
    // canonical_cooked
    let canonical = |html: &str, drop_quotes: bool| {
        static BETWEEN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r">[ \t\n\x0B\x0C\r]+<").expect("valid regex")
        });
        let dom = parse(html);
        let kept: String = fragment_root(&dom)
            .children
            .borrow()
            .iter()
            .filter(|n| {
                !(drop_quotes
                    && element_name(n) == Some("aside")
                    && attr(n, "class").is_some_and(|c| c.contains("quote")))
            })
            .map(node_html)
            .collect();
        crate::ruby::strip(&BETWEEN.replace_all(&kept, "><")).to_string()
    };
    Ok(canonical(&without, false) == canonical(&with_quote, true))
}

/// `CookedPostProcessor#remove_full_quote_on_direct_reply`: a reply whose
/// only top-level quote holds the whole of the post before it (the last
/// regular one shown) loses that quote, revised by the system user; the
/// new raw when it was.
#[allow(clippy::too_many_arguments)]
async fn remove_full_quote_on_direct_reply(
    state: &AppState,
    conn: &mut PgConnection,
    s: &SiteSettings,
    post_id: i32,
    topic_id: i32,
    post_number: i32,
    raw: &str,
    cooked: &str,
) -> Result<Option<String>, AppError> {
    use std::sync::LazyLock;
    let Some(quoted_text) = single_quote_text(cooked) else {
        return Ok(None);
    };
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT cooked FROM posts WHERE post_number < $1 AND topic_id = $2 AND post_type = 1 \
         AND NOT hidden AND deleted_at IS NULL ORDER BY post_number DESC LIMIT 1",
    )
    .bind(post_number)
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(previous) = previous.filter(|p| !crate::ruby::is_blank(p)) else {
        return Ok(None);
    };
    let previous_text = {
        use crate::pretty_text::cleanup::{fragment_root, parse, text};
        crate::ruby::strip(&text(&fragment_root(&parse(&previous)))).to_string()
    };
    // gsub(/(\s){2,}/, '\1'): a run of whitespace becomes its last one.
    static RUNS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[ \t\n\x0B\x0C\r]{2,}").expect("valid regex"));
    let squeeze = |s: &str| {
        RUNS.replace_all(s, |caps: &regex::Captures| {
            caps[0].chars().last().map(String::from).unwrap_or_default()
        })
        .into_owned()
    };
    if squeeze(&previous_text) != squeeze(&quoted_text) {
        return Ok(None);
    }
    // %r{\A\s*\[quote.+\[/quote\]}im
    static QUOTE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?is)\A[ \t\n\x0B\x0C\r]*\[quote.+\[/quote\]").expect("valid regex")
    });
    let quoteless = crate::ruby::strip(&QUOTE.replace(raw, "")).to_string();
    if crate::ruby::strip(raw) == quoteless {
        return Ok(None);
    }
    let host = crate::pretty_text::Host::from_state(state);
    if !only_the_quote_is_removed(&host, topic_id, raw, &quoteless).await? {
        return Ok(None);
    }
    let system = crate::session::current::SessionUser::load(&mut *conn, -1)
        .await?
        .ok_or(Unsupported("a site without its system user"))?;
    let guardian = crate::guardian::Guardian::for_user(&mut *conn, &system).await?;
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let reason = ctx.t("removed_direct_reply_full_quotes");
    let outcome = crate::posting::revise::revise(
        &state.pool,
        &ctx,
        &guardian,
        post_id,
        crate::posting::revise::Changes {
            raw: Some(quoteless.clone()),
            edit_reason: Some(reason),
            skip_validations: true,
            bypass_bump: true,
            ..Default::default()
        },
    )
    .await?;
    match outcome {
        crate::posting::revise::Outcome::Revised => Ok(Some(quoteless)),
        _ => Err(Unsupported("a full quote removal the revisor refused").into()),
    }
}

/// `Jobs::GenerateTopicOgImage` (crate::og_image::job); a blank topic_id
/// raises InvalidParameters while the setting is on.
async fn generate_topic_og_image(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    if !s.get("generate_topic_og_image")?.truthy() {
        return Ok(());
    }
    let Some(topic_id) = int_arg(args, "topic_id")? else {
        return Err(std::io::Error::other("InvalidParameters: topic_id").into());
    };
    let cx = crate::og_image::Cx {
        config: &state.config,
        settings: &s,
        i18n: &state.i18n,
    };
    crate::og_image::job(&mut conn, &cx, topic_id).await
}

/// `Jobs::GenerateTopicThumbnails`: `topic.generate_thumbnails!(extra_sizes:)`
/// for the topic when it exists.
async fn generate_topic_thumbnails(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(topic_id) = int_arg(args, "topic_id")? else {
        return Err(Unsupported(
            "generate_topic_thumbnails without a topic_id (InvalidParameters)",
        )
        .into());
    };
    // `extra_sizes = [] unless extra_sizes.kind_of?(Array)`
    let extra = args
        .get("extra_sizes")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
        .then_some("generate_topic_thumbnails with extra sizes");
    let mut conn = state.pool.acquire().await?;
    let image_upload_id: Option<Option<i64>> =
        sqlx::query_scalar("SELECT image_upload_id FROM topics WHERE id = $1")
            .bind(topic_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(Some(upload_id)) = image_upload_id else {
        return Ok(());
    };
    let Ok(upload_id) = i32::try_from(upload_id) else {
        return Ok(());
    };
    let Some(upload) = crate::optimized_images::Upload::find(&mut conn, upload_id).await? else {
        return Ok(());
    };
    let s = settings(state, &mut conn).await?;
    let store = crate::file_store::FileStore::for_site(&state.config, &s)?;
    crate::optimized_images::generate_thumbnails(&mut conn, &s, &store, &upload, extra)
        .await
        .map_err(crate::optimized_images::app_error)
}

/// `Jobs::ProcessPost`: CookedPostProcessor over the post's cooked HTML,
/// the cooked column updated when it changes, then pull_hotlinked_images.
async fn process_post(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(post_id) = int_arg(args, "post_id")? else {
        return Ok(());
    };
    if args
        .get("cook")
        .is_some_and(|c| !c.is_null() && c != &json!(false))
    {
        return Err(Unsupported("process_post with cook (recooking)").into());
    }
    if args.get("image_sizes").is_some() {
        return Err(Unsupported("process_post with image sizes").into());
    }
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    #[derive(sqlx::FromRow)]
    struct Row {
        raw: String,
        cooked: String,
        topic_id: i32,
        post_number: i32,
        user_id: Option<i32>,
        image_upload_id: Option<i64>,
        topic_image_upload_id: Option<i64>,
        omit_nofollow: bool,
        author_staff_or_staged: bool,
        reply_to_post_number: Option<i32>,
        reply_quoted: bool,
        post_type: i32,
        hidden: bool,
        via_email: bool,
    }
    let tl3_no_follow = s.get("tl3_links_no_follow")?.truthy();
    let post: Option<Row> = sqlx::query_as(
        "SELECT p.raw, p.cooked, p.topic_id, p.post_number, p.user_id, p.image_upload_id, \
                t.image_upload_id AS topic_image_upload_id, \
                COALESCE(u.admin OR u.moderator OR (NOT $2 AND (u.staged OR u.trust_level >= 3)), FALSE) AS omit_nofollow, \
                COALESCE(u.admin OR u.moderator OR u.staged, FALSE) AS author_staff_or_staged, \
                p.reply_to_post_number, p.reply_quoted, p.post_type, p.hidden, p.via_email \
         FROM posts p JOIN topics t ON t.id = p.topic_id AND t.deleted_at IS NULL \
         LEFT JOIN users u ON u.id = p.user_id \
         WHERE p.id = $1",
    )
    .bind(post_id)
    .bind(tl3_no_follow)
    .fetch_optional(&mut *conn)
    .await?;
    // Nothing to do for a missing post or one whose topic is gone.
    let Some(mut post) = post else {
        return Ok(());
    };
    // remove_full_quote_on_direct_reply: the revision changes the post's
    // raw (which the word watcher reads below) and cooked, but the
    // processor goes on with the html it started from, as Rails' @doc.
    if bool_arg(args, "new_post")
        && s.get("remove_full_quote")?.truthy()
        && post.post_number > 1
        && let Some(raw) = remove_full_quote_on_direct_reply(
            state,
            &mut conn,
            &s,
            post_id,
            post.topic_id,
            post.post_number,
            &post.raw,
            &post.cooked,
        )
        .await?
    {
        post.raw = raw;
    }
    // DiscourseEvent :before_post_process_cooked, on the cooked html as
    // the processor starts with it (footnote's handler runs inside
    // post_process, on its document).
    crate::plugins::local_dates::before_post_process_cooked(&mut conn, &s, post_id, &post.cooked)
        .await?;
    let html = cooked_post_processor::post_process(
        &mut conn,
        &s,
        &state.config,
        &state.i18n,
        &post.cooked,
        post.omit_nofollow,
        Some(post_id),
    )
    .await?;
    // DiscourseEvent :post_process_cooked, as post_process ends.
    crate::plugins::policy::lifecycle::post_process_cooked(
        state,
        &mut conn,
        &s,
        post_id,
        post.user_id,
        &html,
    )
    .await?;
    // update_post_image: the post's (and a first post's topic's) image.
    let hostname = Urls {
        config: &state.config,
        settings: &s,
    }
    .current_hostname()?;
    let store = crate::file_store::FileStore::for_site(&state.config, &s)?;
    let image =
        crate::upload_references::post_image_upload(&mut conn, &hostname, &store, &html).await?;
    match image {
        Some(upload_id) => {
            sqlx::query("UPDATE posts SET image_upload_id = $2 WHERE id = $1")
                .bind(post_id)
                .bind(i64::from(upload_id))
                .execute(&mut *conn)
                .await?;
            if post.post_number == 1 {
                sqlx::query("UPDATE topics SET image_upload_id = $2 WHERE id = $1")
                    .bind(post.topic_id)
                    .bind(i64::from(upload_id))
                    .execute(&mut *conn)
                    .await?;
                // clear_generated_og_image!
                let og: Option<i64> =
                    sqlx::query_scalar("SELECT og_image_upload_id FROM topics WHERE id = $1")
                        .bind(post.topic_id)
                        .fetch_one(&mut *conn)
                        .await?;
                if let Some(og) = og {
                    sqlx::query("UPDATE topics SET og_image_upload_id = NULL WHERE id = $1")
                        .bind(post.topic_id)
                        .execute(&mut *conn)
                        .await?;
                    sqlx::query(
                        "DELETE FROM upload_references WHERE target_type = 'Topic' AND target_id = $1 \
                         AND upload_id = $2",
                    )
                    .bind(post.topic_id)
                    .bind(og)
                    .execute(&mut *conn)
                    .await?;
                }
                if let Some(upload) =
                    crate::optimized_images::Upload::find(&mut conn, upload_id).await?
                {
                    crate::optimized_images::generate_topic_thumbnails(
                        &mut conn, &s, &store, &upload,
                    )
                    .await?;
                }
            }
        }
        None => {
            if post.image_upload_id.is_some() {
                sqlx::query("UPDATE posts SET image_upload_id = NULL WHERE id = $1")
                    .bind(post_id)
                    .execute(&mut *conn)
                    .await?;
            }
            if post.post_number == 1 {
                if post.topic_image_upload_id.is_some() {
                    sqlx::query("UPDATE topics SET image_upload_id = NULL WHERE id = $1")
                        .bind(post.topic_id)
                        .execute(&mut *conn)
                        .await?;
                }
                if s.get("generate_topic_og_image")?.truthy() {
                    let og: Option<i64> =
                        sqlx::query_scalar("SELECT og_image_upload_id FROM topics WHERE id = $1")
                            .bind(post.topic_id)
                            .fetch_one(&mut *conn)
                            .await?;
                    if og.is_none()
                        && crate::og_image::eligible(&mut conn, &s, post.topic_id).await?
                            == Some(true)
                    {
                        crate::og_image::enqueue(&mut conn, post.topic_id).await?;
                    }
                }
            }
        }
    }
    // grant_badges: the first emoji badge is a write.
    // grant_badges: for a post anyone may see.
    if let Some(user_id) = post.user_id {
        let anonymous = crate::guardian::Guardian::anonymous();
        let visible = [1, 2, 3].contains(&post.post_type)
            && !post.hidden
            && crate::onebox::can_see_topic(&mut conn, &s, &anonymous, post.topic_id).await?;
        if visible {
            let mut badges = Vec::new();
            if has_emoji_outside_quotes(&html) {
                badges.push(FIRST_EMOJI_BADGE);
            }
            if crate::onebox::has_oneboxes(&post.cooked, s.get("max_oneboxes_per_post")?.to_i()) {
                badges.push(FIRST_ONEBOX_BADGE);
            }
            // is_reply_by_email?
            if post.via_email && post.post_number > 1 {
                badges.push(FIRST_REPLY_BY_EMAIL_BADGE);
            }
            for badge_id in badges {
                // Badge.find: a missing badge fails the job.
                let badge = crate::badge_granter::Badge::find(&mut conn, badge_id)
                    .await?
                    .ok_or(sqlx::Error::RowNotFound)?;
                crate::badge_granter::grant(
                    &mut conn,
                    &state.bus,
                    &s,
                    &state.i18n,
                    &badge,
                    user_id,
                    &crate::badge_granter::GrantOpts::system(Some(post_id)),
                )
                .await?;
            }
        }
    }
    // @post.link_post_uploads(fragments: @doc)
    crate::upload_references::link_post_uploads(&mut conn, &s, &hostname, &store, post_id, &html)
        .await?;
    if html != post.cooked {
        sqlx::query("UPDATE posts SET cooked = $2 WHERE id = $1")
            .bind(post_id)
            .bind(&html)
            .execute(&mut *conn)
            .await?;
        // sync_first_post_caches: the topic's excerpt from the new html; a
        // category's description is not synced from its definition here.
        if post.post_number == 1 {
            let definition: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE topic_id = $1)")
                    .bind(post.topic_id)
                    .fetch_one(&mut *conn)
                    .await?;
            if definition {
                return Err(
                    Unsupported("syncing a category description after post processing").into(),
                );
            }
            let excerpt = crate::excerpt::excerpt(
                &html,
                s.get("topic_excerpt_maxlength")?.to_i().max(0) as usize,
                &crate::excerpt::Options {
                    strip_links: true,
                    image_mode: crate::excerpt::ImageMode::Strip,
                    ..Default::default()
                },
                crate::excerpt::Plugins::from_settings(&s)?,
            );
            sqlx::query("UPDATE topics SET excerpt = $2 WHERE id = $1")
                .bind(post.topic_id)
                .bind(excerpt)
                .execute(&mut *conn)
                .await?;
        }
        if let Some(user_id) = post.user_id {
            let urls = Urls {
                config: &state.config,
                settings: &s,
            };
            let hostname = urls.current_hostname()?;
            links::extract_from(
                &mut conn,
                &links::Site {
                    hostname: &hostname,
                    base_path: state.config.globals.relative_url_root(),
                    base_url_no_prefix: &urls.base_url_no_prefix()?,
                    settings: &s,
                },
                &LinkPost {
                    id: post_id,
                    user_id,
                    topic_id: post.topic_id,
                    cooked: &html,
                },
            )
            .await?;
        }
        let host = crate::pretty_text::Host::from_state(state);
        let ctx = crate::posting::Ctx {
            host: &host,
            settings: &s,
            config: &state.config,
            i18n: &state.i18n,
            bus: &state.bus,
        };
        // QuotedPost.extract_from: oneboxes may have quoted posts.
        crate::posting::rebake::extract_quoted_posts(
            &mut conn,
            post_id,
            post.topic_id,
            post.post_number,
            post.reply_to_post_number,
            post.reply_quoted,
            &html,
        )
        .await?;
        crate::bus::publish_post_change(
            &ctx,
            &mut conn,
            post_id,
            "revised",
            Default::default(),
            false,
        )
        .await?;
    }
    if !bool_arg(args, "skip_pull_hotlinked_images") {
        // Jobs.cancel_scheduled_job, then enqueue.
        sqlx::query(
            "DELETE FROM discourse_rs.jobs WHERE name = 'pull_hotlinked_images' AND failed_at IS NULL \
             AND locked_until IS NULL AND args = $1",
        )
        .bind(json!({"post_id": post_id}))
        .execute(&mut *conn)
        .await?;
        super::enqueue(
            &mut conn,
            "pull_hotlinked_images",
            json!({"post_id": post_id}),
        )
        .await?;
    }
    // WordWatcher flags (watched words) for non-staff authors.
    if !post.author_staff_or_staged && !bool_arg(args, "bypass_bump") {
        use crate::word_watcher as ww;
        let flag = ww::compiled_for_action(&mut conn, &s, ww::FLAG).await?;
        let mut text = post.raw.clone();
        if post.post_number == 1 {
            let title: String = sqlx::query_scalar("SELECT title FROM topics WHERE id = $1")
                .bind(post.topic_id)
                .fetch_one(&mut *conn)
                .await?;
            text.push(' ');
            text.push_str(&title);
        }
        let words = ww::matches(&text, &flag, true)?;
        if !words.is_empty() {
            // PostActionCreator.create(Discourse.system_user, post,
            // :inappropriate, reason: :watched_word, context: words).
            drop(conn);
            let system =
                crate::session::current::SessionUser::load(&mut *state.pool.acquire().await?, -1)
                    .await?
                    .ok_or(Unsupported("a site without its system user"))?;
            let guardian =
                crate::guardian::Guardian::for_user(&mut *state.pool.acquire().await?, &system)
                    .await?;
            let types =
                crate::post_actions::ActionTypes::load(&mut *state.pool.acquire().await?).await?;
            let type_id = types
                .types
                .iter()
                .find(|(k, _)| k == "inappropriate")
                .map(|(_, id)| *id)
                .ok_or(Unsupported("a site without the inappropriate flag"))?;
            let host = crate::pretty_text::Host::from_state(state);
            let ctx = crate::posting::Ctx {
                host: &host,
                settings: &s,
                config: &state.config,
                i18n: &state.i18n,
                bus: &state.bus,
            };
            let request = crate::flags::FlagRequest {
                type_id,
                take_action: false,
                queue_for_review: false,
                message: None,
                is_warning: false,
                flag_topic: false,
                reason: Some("watched_word"),
                context: Some(words.join(",")),
            };
            match crate::flags::flag(&state.pool, &ctx, &guardian, post_id, &request).await? {
                crate::likes::Outcome::Done => {}
                _ => {
                    return Err(Unsupported("a watched word flag PostActionCreator refuses").into());
                }
            }
        }
    }
    Ok(())
}

/// `Jobs::PostAlert`, in one transaction so a refused case writes nothing.
async fn post_alert(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let mut tx = state.pool.begin().await?;
    super::post_alert::run(&ctx, &mut tx, args).await?;
    tx.commit().await?;
    Ok(())
}

enum NotifyJob {
    TagChange,
    CategoryChange,
    PostRevision,
}

/// `Jobs::NotifyTagChange`, `NotifyCategoryChange` and
/// `NotifyPostRevision` (the latter in its transaction, the others'
/// notifications each committed as they go in Rails, here together).
async fn notify_job(state: &AppState, args: &Value, job: NotifyJob) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let mut tx = state.pool.begin().await?;
    match job {
        NotifyJob::TagChange => super::post_alert::notify_tag_change(&ctx, &mut tx, args).await?,
        NotifyJob::CategoryChange => {
            super::post_alert::notify_category_change(&ctx, &mut tx, args).await?
        }
        NotifyJob::PostRevision => {
            super::post_alert::notify_post_revision(&ctx, &mut tx, args).await?
        }
    }
    tx.commit().await?;
    Ok(())
}

/// `Jobs::GroupPmAlert`, in one transaction.
async fn group_pm_alert(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let id = |key: &str| args.get(key).and_then(Value::as_i64).map(|v| v as i32);
    let (Some(user_id), Some(group_id), Some(post_id)) =
        (id("user_id"), id("group_id"), id("post_id"))
    else {
        return Ok(());
    };
    let mut tx = state.pool.begin().await?;
    crate::pm_invite::group_pm_alert(&mut tx, &ctx, user_id, group_id, post_id).await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::ClosePoll`: the poll closed by the system user, quietly not
/// when it may not be.
async fn close_poll(state: &AppState, args: &Value) -> Result<(), AppError> {
    let post_id = args.get("post_id").and_then(Value::as_i64);
    let poll_name = args.get("poll_name").and_then(Value::as_str);
    let (Some(post_id), Some(poll_name)) = (post_id, poll_name.filter(|n| !n.is_empty())) else {
        return Err(Unsupported("ClosePoll without its post_id or poll_name").into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    let system = crate::session::current::SessionUser::load(&mut conn, -1)
        .await?
        .ok_or(Unsupported("a site without its system user"))?;
    let guardian = crate::guardian::Guardian::for_user(&mut conn, &system).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let mut tx = state.pool.begin().await?;
    crate::plugins::poll::vote::toggle_status(
        &mut tx, &ctx, &guardian, post_id, poll_name, "closed", false,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::DeleteInaccessibleNotifications`: the notifications on a topic
/// of the given users (or of everyone notified on it) who can no longer
/// see it go, and those users' counts are published. For a message,
/// those outside `all_allowed_users` (admins see it unless secured
/// categories are hidden from them); otherwise each user's guardian.
async fn delete_inaccessible_notifications(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(topic_id) = args
        .get("topic_id")
        .and_then(Value::as_i64)
        .map(|v| v as i32)
    else {
        return Err(Unsupported(
            "delete_inaccessible_notifications without a topic (InvalidParameters)",
        )
        .into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    let mut tx = state.pool.begin().await?;
    // Topic.find_by: Trashable's default scope leaves a deleted topic out
    // (so the job's deleted_at branch never runs).
    let archetype: Option<String> =
        sqlx::query_scalar("SELECT archetype FROM topics WHERE id = $1 AND deleted_at IS NULL")
            .bind(topic_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(archetype) = archetype else {
        return Ok(());
    };
    let given: Option<Vec<i32>> = args.get("user_ids").and_then(Value::as_array).map(|ids| {
        ids.iter()
            .filter_map(Value::as_i64)
            .map(|v| v as i32)
            .collect()
    });
    let user_ids: Vec<i32> = match given.filter(|ids| !ids.is_empty()) {
        Some(ids) => ids,
        None => {
            sqlx::query_scalar("SELECT DISTINCT user_id FROM notifications WHERE topic_id = $1")
                .bind(topic_id)
                .fetch_all(&mut *tx)
                .await?
        }
    };
    if user_ids.is_empty() {
        return Ok(());
    }
    let mut inaccessible: Vec<i32> = Vec::new();
    if archetype == "private_message" {
        let mut accessible: Vec<i32> = sqlx::query_scalar(
            "SELECT user_id FROM topic_allowed_users WHERE topic_id = $1 AND user_id = ANY($2) \
             UNION SELECT gu.user_id FROM topic_allowed_groups tag JOIN group_users gu ON gu.group_id = tag.group_id \
                   WHERE tag.topic_id = $1 AND gu.user_id = ANY($2)",
        )
        .bind(topic_id)
        .bind(&user_ids)
        .fetch_all(&mut *tx)
        .await?;
        // all_allowed_users: moderators too on a PM that has_flags?
        // (pending_and_default_visible) or is an official warning.
        let min_score = crate::reviewables::min_score_for_priority(&mut tx, &s).await?;
        let flagged_or_warning: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND subtype = 'moderator_warning') \
             OR EXISTS (SELECT 1 FROM reviewables WHERE topic_id = $1 \
                        AND type = 'ReviewableFlaggedPost' AND status = 0 AND score >= $2)",
        )
        .bind(topic_id)
        .bind(min_score)
        .fetch_one(&mut *tx)
        .await?;
        if flagged_or_warning {
            let moderators: Vec<i32> =
                sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) AND moderator")
                    .bind(&user_ids)
                    .fetch_all(&mut *tx)
                    .await?;
            accessible.extend(moderators);
        }
        if !s.get("suppress_secured_categories_from_admin")?.truthy() {
            let admins: Vec<i32> =
                sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1) AND admin")
                    .bind(&user_ids)
                    .fetch_all(&mut *tx)
                    .await?;
            accessible.extend(admins);
        }
        inaccessible = user_ids
            .into_iter()
            .filter(|u| !accessible.contains(u))
            .collect();
    } else {
        for user_id in user_ids {
            let Some(user) = crate::session::current::SessionUser::load(&mut tx, user_id).await?
            else {
                continue;
            };
            let guardian = crate::guardian::Guardian::for_user(&mut tx, &user).await?;
            let topic = crate::topic_guardian::TopicCtx::load(&mut tx, &s, &guardian, topic_id)
                .await?
                .ok_or(Unsupported("checking access to a topic that is gone"))?;
            let secure = guardian.secure_category_ids(&mut tx, &s).await?;
            if !guardian.can_see_topic(&s, &topic, true, &secure)? {
                inaccessible.push(user_id);
            }
        }
    }
    if inaccessible.is_empty() {
        return Ok(());
    }
    sqlx::query("DELETE FROM notifications WHERE user_id = ANY($1) AND topic_id = $2")
        .bind(&inaccessible)
        .bind(topic_id)
        .execute(&mut *tx)
        .await?;
    let mut ids: Vec<i32> = sqlx::query_scalar("SELECT id FROM users WHERE id = ANY($1)")
        .bind(&inaccessible)
        .fetch_all(&mut *tx)
        .await?;
    ids.sort_unstable();
    for user_id in ids {
        crate::bus::publish_notifications_state(&state.bus, &mut tx, &s, user_id).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `Jobs::GroupPmUpdateSummary`: the group's members get their default
/// levels on the message (but those with one already), then those
/// tracking by default get their summary of its inbox.
async fn group_pm_update_summary(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let id = |key: &str| args.get(key).and_then(Value::as_i64).map(|v| v as i32);
    let (Some(group_id), Some(topic_id)) = (id("group_id"), id("topic_id")) else {
        return Ok(());
    };
    let mut tx = state.pool.begin().await?;
    let group: Option<(String, i32)> =
        sqlx::query_as("SELECT name, user_count FROM groups WHERE id = $1")
            .bind(group_id)
            .fetch_optional(&mut *tx)
            .await?;
    let topic: Option<Option<i32>> =
        sqlx::query_scalar("SELECT user_id FROM topics WHERE id = $1 AND deleted_at IS NULL")
            .bind(topic_id)
            .fetch_optional(&mut *tx)
            .await?;
    let (Some((name, user_count)), Some(author)) = (group, topic) else {
        return Ok(());
    };
    let limit = s.get("group_pm_user_limit")?.to_i();
    if i64::from(user_count) > limit {
        // GroupPmUserLimitExceededError
        let message = state
            .i18n
            .t_with(
                "groups.errors.default_notification_level_users_limit",
                &[("count", &limit.to_string()), ("group_name", &name)],
            )
            .unwrap_or_default();
        return Err(std::io::Error::other(message).into());
    }
    crate::posting::group_messages::apply_default_levels(
        &state.bus, &mut tx, group_id, topic_id, author, true,
    )
    .await?;
    let tracking: Vec<i32> = sqlx::query_scalar(
        "SELECT users.id FROM users INNER JOIN group_users ON users.id = group_users.user_id \
         WHERE group_users.group_id = $1 AND group_users.notification_level = 2 ORDER BY users.id",
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    let stats = crate::posting::group_messages::group_stats(&mut tx, topic_id).await?;
    let acting = id("acting_user_id");
    for user_id in tracking {
        crate::posting::group_messages::notify_group_summary(
            &ctx, &mut tx, &stats, user_id, topic_id, acting,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// `Jobs::UserEmail`, in one transaction: a refused case writes no
/// unsubscribe key or log, and nothing is delivered before it commits.
async fn user_email(state: &AppState, args: &Value, critical: bool) -> Result<(), AppError> {
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let posting = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    let ctx = crate::email::sender::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        mailer: &state.mailer,
    };
    let mut tx = state.pool.begin().await?;
    super::user_email::run(&mut tx, &ctx, &posting, args, critical).await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::SendEmailLoginCode`: EmailLoginCodeMailer's code email, sent
/// with no user (`Email::Sender.new(message, :email_login_code)`).
async fn send_email_login_code(state: &AppState, args: &Value) -> Result<(), AppError> {
    let (Some(to), Some(code)) = (
        args.get("to_address").and_then(Value::as_str),
        args.get("code").and_then(Value::as_str),
    ) else {
        return Err(Unsupported(
            "send_email_login_code without an address or code (InvalidParameters)",
        )
        .into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    if !s.get("enable_local_logins_via_code")?.truthy() {
        return Ok(());
    }
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::email::sender::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        mailer: &state.mailer,
    };
    let template = if bool_arg(args, "password_reset") {
        "password_reset_code_mailer"
    } else {
        "email_login_code_mailer"
    };
    let mut tx = state.pool.begin().await?;
    let built = crate::email::account::build_template(
        &mut tx,
        &ctx,
        template,
        to,
        &[("code", code), ("minutes", "10")],
        None,
    )
    .await?;
    crate::email::sender::send(&mut tx, &ctx, built, "email_login_code", None).await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::SendSessionConfirmationCode`: the code ConfirmSession asked
/// for, mailed (EmailLoginCodeMailer, purpose: :session_confirmation) in
/// the user's locale, while email logins are on.
async fn send_session_confirmation_code(state: &AppState, args: &Value) -> Result<(), AppError> {
    let present = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|v| !crate::ruby::is_blank(v))
    };
    let (Some(to), Some(code)) = (present("to_address"), present("code")) else {
        return Err(Unsupported(
            "send_session_confirmation_code without an address or code (InvalidParameters)",
        )
        .into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    if s.get("enable_discourse_connect")?.truthy()
        || !s.get("enable_local_logins")?.truthy()
        || !s.get("enable_local_logins_via_email")?.truthy()
    {
        return Ok(());
    }
    let user: Option<(String, Option<String>)> = match args.get("user_id").and_then(Value::as_i64) {
        Some(id) => {
            sqlx::query_as("SELECT username, locale FROM users WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let mut extra: Vec<(&str, &str)> = vec![("code", code), ("minutes", "10")];
    if let Some((username, locale)) = &user {
        // I18n.with_locale(user.effective_locale)
        if s.effective_locale(locale.as_deref())? != s.get("default_locale")?.to_s() {
            return Err(Unsupported("account emails in a user's own locale").into());
        }
        extra.push(("recipient_username", username));
    }
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::email::sender::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        mailer: &state.mailer,
    };
    let user_id = args
        .get("user_id")
        .and_then(Value::as_i64)
        .and_then(|id| i32::try_from(id).ok())
        .filter(|_| user.is_some());
    let mut tx = state.pool.begin().await?;
    let built = crate::email::account::build_template(
        &mut tx,
        &ctx,
        "session_confirmation_code_mailer",
        to,
        &extra,
        user_id,
    )
    .await?;
    crate::email::sender::send(&mut tx, &ctx, built, "session_confirmation_code", None).await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::AdminConfirmationEmail`: AdminConfirmationMailer's email to the
/// admin who asked to grant admin, with the link that confirms it.
async fn admin_confirmation_email(state: &AppState, args: &Value) -> Result<(), AppError> {
    let arg = |k: &str| {
        args.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
    };
    let (Some(to), Some(target_email), Some(target_username), Some(token)) = (
        arg("to_address"),
        arg("target_email"),
        arg("target_username"),
        arg("token"),
    ) else {
        return Err(Unsupported(
            "admin_confirmation_email with a blank argument (InvalidParameters)",
        )
        .into());
    };
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::email::sender::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        mailer: &state.mailer,
    };
    let base_url = crate::url::Urls {
        config: &state.config,
        settings: &s,
    }
    .base_url()?;
    let admin_confirm_url = format!("{base_url}/u/confirm-admin/{token}");
    let mut tx = state.pool.begin().await?;
    let built = crate::email::account::build_template(
        &mut tx,
        &ctx,
        "admin_confirmation_mailer",
        to,
        &[
            ("target_email", target_email),
            ("target_username", target_username),
            ("admin_confirm_url", &admin_confirm_url),
        ],
        None,
    )
    .await?;
    crate::email::sender::send(&mut tx, &ctx, built, "admin_confirmation_message", None).await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::BotAdminConfirmationEmail`: BotAdminConfirmationMailer's email to
/// the admin who asked to make a bot admin.
async fn bot_admin_confirmation_email(state: &AppState, args: &Value) -> Result<(), AppError> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str);
    let (Some(to), Some(username), Some(token), Some(timeframe)) = (
        arg("to_address"),
        arg("username"),
        arg("token"),
        arg("timeframe"),
    ) else {
        return Err(Unsupported("bot_admin_confirmation_email without its arguments").into());
    };
    let expires_at = arg("expires_at");
    let mut conn = state.pool.acquire().await?;
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::email::sender::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        mailer: &state.mailer,
    };
    let base_url = crate::url::Urls {
        config: &state.config,
        settings: &s,
    }
    .base_url()?;
    let label = crate::bot_roles::timeframe_label(&state.i18n, timeframe, expires_at);
    let timing = state
        .i18n
        .t(if expires_at.is_some() {
            "bot_roles.confirm.custom_timing"
        } else {
            "bot_roles.confirm.default_timing"
        })
        .unwrap_or_default();
    let mut tx = state.pool.begin().await?;
    let built = crate::email::account::build_template(
        &mut tx,
        &ctx,
        "bot_admin_confirmation_mailer",
        to,
        &[
            ("username", username),
            ("timeframe", &label),
            ("timing", timing),
            (
                "confirm_url",
                &format!("{base_url}/u/confirm-bot-admin/{token}"),
            ),
        ],
        None,
    )
    .await?;
    crate::email::sender::send(&mut tx, &ctx, built, "bot_admin_confirmation_message", None)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// `Jobs::ProcessEmail`: Email::Processor.process!(mail, source:).
async fn process_email(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mail = args.get("mail").and_then(Value::as_str).unwrap_or("");
    let source = args.get("source").and_then(Value::as_str);
    crate::email::receiver::process(state, mail, source).await
}

/// `Jobs::SendSystemMessage`: SystemMessage.create for the user, the
/// message options interpolated into the templates.
async fn send_system_message(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(user_id) = int_arg(args, "user_id")? else {
        return Err(
            Unsupported("send_system_message without a user_id (InvalidParameters)").into(),
        );
    };
    let Some(message_type) = args
        .get("message_type")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    else {
        return Err(
            Unsupported("send_system_message without a message_type (InvalidParameters)").into(),
        );
    };
    let mut conn = state.pool.acquire().await?;
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    if !exists {
        return Ok(());
    }
    let s = settings(state, &mut conn).await?;
    drop(conn);
    let mut params = Vec::new();
    let mut post_alert_options = None;
    if let Some(options) = args.get("message_options").and_then(Value::as_object) {
        for (key, value) in options {
            if key == "post_alert_options" {
                post_alert_options = Some(value.clone());
                continue;
            }
            // Ruby's string interpolation of the value.
            let text = match value {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => {
                    return Err(
                        Unsupported("system message options that are lists or hashes").into(),
                    );
                }
            };
            params.push((key.clone(), text));
        }
    }
    let host = crate::pretty_text::Host::from_state(state);
    let ctx = crate::posting::Ctx {
        host: &host,
        settings: &s,
        config: &state.config,
        i18n: &state.i18n,
        bus: &state.bus,
    };
    crate::system_message::create(
        &state.pool,
        &ctx,
        user_id,
        message_type,
        &params,
        post_alert_options,
    )
    .await?;
    Ok(())
}

/// Jobs::Chat::NotifyWatching
async fn chat_notify_watching(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::plugins::chat::notify::notify_watching(state, &mut tx, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::Chat::NotifyMentioned
async fn chat_notify_mentioned(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::plugins::chat::notify::notify_mentioned(state, &mut tx, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::Chat::ProcessMessage
async fn chat_process_message(state: &AppState, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let s = settings(state, &mut tx).await?;
    crate::plugins::chat::create::process_message(state, &mut tx, &s, args).await?;
    tx.commit().await?;
    Ok(())
}

/// Jobs::Chat::UpdateThreadReplyCount: the thread's replies (its live
/// messages but the original) counted into replies_count. Rails throttles
/// it through Redis and enqueues it again on each update, a run that
/// returns early; here it runs once.
async fn chat_update_thread_reply_count(state: &AppState, args: &Value) -> Result<(), AppError> {
    let Some(thread_id) = args["thread_id"].as_i64() else {
        return Ok(());
    };
    let mut tx = state.pool.begin().await?;
    sqlx::query(
        "UPDATE chat_threads SET replies_count = (SELECT COUNT(*) FROM chat_messages m \
           WHERE m.thread_id = chat_threads.id AND m.deleted_at IS NULL AND m.id <> chat_threads.original_message_id), \
         updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(thread_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}
