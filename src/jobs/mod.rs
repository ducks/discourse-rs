//! Background jobs: Sidekiq's role, on Postgres.
//!
//! Jobs live in `discourse_rs.jobs`, the one table the port owns. It is
//! kept in its own schema so Rails never sees it, and created at startup
//! (`migrate`). Enqueueing is an insert, so a job enqueued inside a
//! transaction exists exactly when the rows it is about do. Workers claim
//! due jobs with `FOR UPDATE SKIP LOCKED`, run them, and delete them;
//! failures are retried with Sidekiq's backoff, and a job whose kind is not
//! ported fails at once with the reason kept on the row.

pub mod accounts;
pub mod badges;
pub mod bookmark_reminders;
pub mod cleanup;
pub mod consistency;
pub mod crawl_topic_link;
pub mod dashboard;
pub mod group_messages;
pub(crate) mod handlers;
pub mod heat;
pub mod hotlinked_images;
pub mod housekeeping;
pub mod list_stats;
pub mod moderation;
pub mod periodical;
pub mod problem_checks;
pub mod rollups;
pub mod scores;
pub mod search_jobs;
pub mod topic_timers;
pub mod upload_cleanup;
pub mod upload_jobs;
pub mod user_cleanup;
pub(crate) use handlers::choose_featured_users;
pub(crate) mod post_alert;
mod user_email;

use std::time::Duration;

use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::{AppError, AppState};

/// Sidekiq's default retry count.
const MAX_ATTEMPTS: i32 = 25;
/// How long a claimed job stays locked before another worker may take it.
const LOCK_SECONDS: i64 = 300;

/// `Jobs.enqueue(name, args)`
pub async fn enqueue(conn: &mut PgConnection, name: &str, args: Value) -> Result<(), sqlx::Error> {
    insert(conn, 0, false, name, args).await
}

/// `Jobs.enqueue_in(seconds, name, args)`, due after the delay (marked
/// delayed even for none, as Rails' scheduled set has it).
pub async fn enqueue_in(
    conn: &mut PgConnection,
    seconds: i64,
    name: &str,
    args: Value,
) -> Result<(), sqlx::Error> {
    insert(conn, seconds, true, name, args).await
}

async fn insert(
    conn: &mut PgConnection,
    seconds: i64,
    delayed: bool,
    name: &str,
    args: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO discourse_rs.jobs (name, args, run_at, created_at, delayed) \
         SELECT $1, $2, now + make_interval(secs => $3), now, $4 FROM clock_timestamp() AS now",
    )
    .bind(name)
    .bind(args)
    .bind(seconds as f64)
    .bind(delayed)
    .execute(conn)
    .await?;
    Ok(())
}

/// `Jobs.enqueue_at(time, name, args)`: due at `at` (now, if it has passed).
pub async fn enqueue_at(
    conn: &mut PgConnection,
    at: chrono::NaiveDateTime,
    name: &str,
    args: Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO discourse_rs.jobs (name, args, run_at, created_at, at_time) \
         SELECT $1, $2, GREATEST($3, now), now, TRUE FROM clock_timestamp() AS now",
    )
    .bind(name)
    .bind(args)
    .bind(at)
    .execute(conn)
    .await?;
    Ok(())
}

/// A claimed job.
#[derive(Debug, sqlx::FromRow)]
pub struct Job {
    pub id: i64,
    pub name: String,
    pub args: Value,
    pub attempts: i32,
}

/// Why a job did not complete.
#[derive(Debug)]
pub enum JobError {
    /// The job (or a case it hit) is not ported: failed without retries.
    Unported(String),
    /// Anything else: retried.
    Failed(String),
}

impl From<AppError> for JobError {
    fn from(e: AppError) -> Self {
        if e.is_unsupported() {
            JobError::Unported(e.to_string())
        } else {
            JobError::Failed(e.to_string())
        }
    }
}

/// Jobs with `sidekiq_options retry: false`: a failure is their last, and
/// one whose worker died is not run again.
const NO_RETRY: &[&str] = &[
    crate::plugins::ai::ai_bot::schedule::CREATE_AI_REPLY,
    crate::plugins::ai::ai_bot::tool_approval::RESUME,
];

/// Keeps a running job's lock ahead of the clock, for as long as it is
/// held: a job may run longer than `LOCK_SECONDS`.
struct Heartbeat(tokio::task::JoinHandle<()>);

impl Heartbeat {
    fn start(pool: PgPool, id: i64) -> Heartbeat {
        Heartbeat(tokio::spawn(async move {
            let every = Duration::from_secs(LOCK_SECONDS as u64 / 5);
            loop {
                tokio::time::sleep(every).await;
                let kept = sqlx::query(
                    "UPDATE discourse_rs.jobs SET \
                       locked_until = clock_timestamp() + make_interval(secs => $2) \
                     WHERE id = $1 AND locked_until IS NOT NULL",
                )
                .bind(id)
                .bind(LOCK_SECONDS as f64)
                .execute(&pool)
                .await;
                if let Err(error) = kept {
                    tracing::warn!(id, %error, "could not extend a job's lock");
                }
            }
        }))
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Claims the next due job, if any.
pub async fn claim(pool: &PgPool) -> Result<Option<Job>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE discourse_rs.jobs SET locked_until = clock_timestamp() + make_interval(secs => $1), \
                attempts = attempts + 1 \
         WHERE id = (SELECT id FROM discourse_rs.jobs \
                     WHERE failed_at IS NULL AND run_at <= clock_timestamp() \
                       AND (locked_until IS NULL OR locked_until < clock_timestamp()) \
                     ORDER BY run_at, id FOR UPDATE SKIP LOCKED LIMIT 1) \
         RETURNING id, name, args, attempts",
    )
    .bind(LOCK_SECONDS as f64)
    .fetch_optional(pool)
    .await
}

/// Runs a claimed job and records how it ended.
pub async fn perform(state: &AppState, job: Job) -> Result<(), sqlx::Error> {
    stamp_performed(&state.pool).await?;
    state
        .i18n
        .refresh_overrides(&mut *state.pool.acquire().await?)
        .await?;
    let pool = &state.pool;
    let no_retry = NO_RETRY.contains(&job.name.as_str());
    let result = if no_retry && job.attempts > 1 {
        Err(JobError::Failed(
            "its worker stopped before it ended".into(),
        ))
    } else {
        let _lock = Heartbeat::start(pool.clone(), job.id);
        handlers::run(state, &job).await
    };
    match result {
        Ok(()) => {
            sqlx::query("DELETE FROM discourse_rs.jobs WHERE id = $1")
                .bind(job.id)
                .execute(pool)
                .await?;
        }
        Err(JobError::Unported(reason)) => {
            tracing::warn!(job = %job.name, id = job.id, %reason, "job not ported");
            fail(pool, job.id, &reason).await?;
        }
        Err(JobError::Failed(reason)) if no_retry || job.attempts >= MAX_ATTEMPTS => {
            tracing::error!(job = %job.name, id = job.id, %reason, "job failed for good");
            fail(pool, job.id, &reason).await?;
        }
        Err(JobError::Failed(reason)) => {
            // Sidekiq's backoff: attempts^4 + 15 seconds (its random jitter
            // left out).
            let delay = i64::from(job.attempts).pow(4) + 15;
            tracing::warn!(job = %job.name, id = job.id, %reason, delay, "job failed, retrying");
            sqlx::query(
                "UPDATE discourse_rs.jobs SET locked_until = NULL, last_error = $2, \
                        run_at = clock_timestamp() + make_interval(secs => $3) WHERE id = $1",
            )
            .bind(job.id)
            .bind(&reason)
            .bind(delay as f64)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

async fn fail(pool: &PgPool, id: i64, reason: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE discourse_rs.jobs SET locked_until = NULL, last_error = $2, failed_at = clock_timestamp() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(())
}

/// Runs every due job until none is left; the number run.
pub async fn drain(state: &AppState) -> Result<usize, sqlx::Error> {
    let mut count = 0;
    while let Some(job) = claim(&state.pool).await? {
        perform(state, job).await?;
        count += 1;
    }
    Ok(count)
}

/// `last_job_perform_at`, which Jobs::Base sets as each job starts (read
/// by the sidekiq_check problem check): the epoch second, kept a year.
async fn stamp_performed(pool: &PgPool) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    crate::owned_schema::cached_setex(
        &mut conn,
        crate::problem_checks::LAST_JOB_PERFORMED_KEY,
        365 * 24 * 3600,
        &crate::clock::now().timestamp().to_string(),
    )
    .await
}

/// Jobs::Scheduled the port runs: the name and how often. They run when
/// the worker starts and then on their interval; with one worker per site
/// there is no lock between workers as MiniScheduler keeps.
const SCHEDULED: &[(&str, Duration)] = &[
    ("regenerate_sitemaps", Duration::from_secs(3600)),
    (
        crate::plugins::chat::summary_email::EMAIL_NOTIFICATIONS_JOB,
        Duration::from_secs(300),
    ),
    // Jobs::PresenceChannelAutoLeave, every DEFAULT_TIMEOUT.
    ("presence_channel_auto_leave", Duration::from_secs(60)),
    (topic_timers::ENQUEUER, Duration::from_secs(60)),
    (
        crate::badge_granter::PROCESS_BADGE_BACKLOG,
        Duration::from_secs(60),
    ),
    (badges::BADGE_GRANT, Duration::from_secs(24 * 3600)),
    (
        badges::ENSURE_BADGES_CONSISTENCY,
        Duration::from_secs(24 * 3600),
    ),
    (
        badges::GRANT_ANNIVERSARY_BADGES,
        Duration::from_secs(24 * 3600),
    ),
    (
        badges::GRANT_NEW_USER_OF_THE_MONTH_BADGES,
        Duration::from_secs(24 * 3600),
    ),
    (bookmark_reminders::JOB, Duration::from_secs(300)),
    (
        crate::new_features::CHECK_JOB,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::do_not_disturb::PROCESS_SHELVED_NOTIFICATIONS,
        Duration::from_secs(300),
    ),
    (
        crate::notification_schedule::PROCESS_USER_NOTIFICATION_SCHEDULES,
        Duration::from_secs(24 * 3600),
    ),
    (housekeeping::UNSILENCE_USERS, Duration::from_secs(15 * 60)),
    (crate::bot_roles::EXPIRE_JOB, Duration::from_secs(300)),
    (
        housekeeping::PURGE_EXPIRED_IGNORED_USERS,
        Duration::from_secs(24 * 3600),
    ),
    (
        housekeeping::PURGE_OLD_NOTIFICATIONS,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (list_stats::TOP_REFRESH_TODAY, Duration::from_secs(3600)),
    (
        list_stats::TOP_REFRESH_OLDER,
        Duration::from_secs(24 * 3600),
    ),
    (
        list_stats::UPDATE_TOPIC_HOT_SCORES,
        Duration::from_secs(10 * 60),
    ),
    (list_stats::CATEGORY_STATS, Duration::from_secs(24 * 3600)),
    (crate::about::JOB, Duration::from_secs(30 * 60)),
    (crate::directory::JOB, Duration::from_secs(3600)),
    (
        crate::plugins::chat::scheduled::PERIODICAL_UPDATES,
        Duration::from_secs(15 * 60),
    ),
    (
        crate::plugins::chat::scheduled::AUTO_JOIN_USERS,
        Duration::from_secs(3600),
    ),
    (
        crate::plugins::policy::check::JOB,
        Duration::from_secs(6 * 3600),
    ),
    // Rails runs it daily at midnight; here, daily from the worker's start.
    (
        crate::plugins::chat::scheduled::DELETE_OLD_MESSAGES,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::plugins::reactions::like_sync::SCHEDULED_JOB,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::plugins::gamification::jobs::UPDATE_SCORES_FOR_TODAY,
        Duration::from_secs(3600),
    ),
    (
        crate::plugins::gamification::jobs::UPDATE_SCORES_FOR_TEN_DAYS,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::plugins::assign::jobs::ENQUEUE_REMINDERS,
        Duration::from_secs(24 * 3600),
    ),
    (moderation::TL3_PROMOTIONS, Duration::from_secs(24 * 3600)),
    (
        group_messages::IGNORED_USERS_SUMMARY,
        Duration::from_secs(24 * 3600),
    ),
    (
        group_messages::PENDING_REVIEWABLES_REMINDER,
        Duration::from_secs(15 * 60),
    ),
    (
        moderation::REVIEWABLE_PRIORITIES,
        Duration::from_secs(24 * 3600),
    ),
    (
        moderation::AUTO_QUEUE_HANDLER,
        Duration::from_secs(24 * 3600),
    ),
    (
        moderation::DESTROY_OLD_DELETION_STUBS,
        Duration::from_secs(30 * 60),
    ),
    (
        moderation::DESTROY_OLD_HIDDEN_POSTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::ACTIVATION_REMINDER_EMAILS,
        Duration::from_secs(2 * 3600),
    ),
    (
        user_cleanup::PURGE_UNACTIVATED,
        Duration::from_secs(24 * 3600),
    ),
    (
        user_cleanup::CLEAN_UP_INACTIVE_USERS,
        Duration::from_secs(24 * 3600),
    ),
    (
        user_cleanup::CLEAN_UP_UNUSED_STAGED_USERS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::INVALIDATE_INACTIVE_ADMINS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_API_KEYS_MAX_LIFE,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_UNUSED_API_KEYS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_UNUSED_USER_API_KEYS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_USER_API_KEYS_MAX_LIFE,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_UNUSED_REGISTERED_USER_API_KEY_CLIENTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_EMAIL_TOKENS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_EMAIL_LOGIN_CODES,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_EMAIL_CHANGE_REQUESTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_UNSUBSCRIBE_KEYS,
        Duration::from_secs(24 * 3600),
    ),
    (accounts::ENQUEUE_DIGEST_EMAILS, Duration::from_secs(1800)),
    (
        accounts::CLEAN_UP_POST_REPLY_KEYS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::CLEAN_UP_EMAIL_LOGS,
        Duration::from_secs(24 * 3600),
    ),
    (
        accounts::DELETE_REJECTED_EMAILS,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (
        cleanup::CLEAN_DISMISSED_TOPIC_USERS,
        Duration::from_secs(24 * 3600),
    ),
    (cleanup::CLEAN_UP_DRAFTS, Duration::from_secs(7 * 24 * 3600)),
    (
        cleanup::CLEAN_UP_BOOKMARKS,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (
        cleanup::CLEAN_UP_USER_AUTH_TOKENS,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (
        cleanup::CLEAN_UP_SEARCH_LOGS,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (cleanup::CLEAN_UP_TAGS, Duration::from_secs(24 * 3600)),
    (
        cleanup::CLEAN_UP_UNMATCHED_EMAILS,
        Duration::from_secs(24 * 3600),
    ),
    (
        cleanup::CLEAN_UP_UNMATCHED_IPS,
        Duration::from_secs(24 * 3600),
    ),
    (
        heat::UPDATE_HEAT_SETTINGS,
        Duration::from_secs(30 * 24 * 3600),
    ),
    (search_jobs::REINDEX_SEARCH, Duration::from_secs(2 * 3600)),
    (
        search_jobs::CREATE_RECENT_POST_SEARCH_INDEXES,
        Duration::from_secs(24 * 3600),
    ),
    (scores::CALCULATE_SCORES, Duration::from_secs(7 * 24 * 3600)),
    (periodical::PERIODICAL_UPDATES, Duration::from_secs(15 * 60)),
    (
        consistency::ENSURE_DB_CONSISTENCY,
        Duration::from_secs(12 * 3600),
    ),
    (
        upload_jobs::UPDATE_ANIMATED_UPLOADS,
        Duration::from_secs(3600),
    ),
    (
        upload_jobs::BACKFILL_DOMINANT_COLORS,
        Duration::from_secs(15 * 60),
    ),
    (upload_cleanup::CLEAN_UP_UPLOADS, Duration::from_secs(3600)),
    (
        upload_cleanup::PURGE_DELETED_UPLOADS,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::username_changer::FIX_CLASH,
        Duration::from_secs(7 * 24 * 3600),
    ),
    (
        crate::web_hooks::jobs::PURGE_OLD_WEB_HOOK_EVENTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::web_hooks::jobs::PURGE_OLD_WEB_HOOK_EVENTS_DAILY_AGGREGATE,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::web_hooks::jobs::AGGREGATE_WEB_HOOKS_EVENTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::web_hooks::jobs::CLEANUP_REDELIVERING_WEB_HOOK_EVENTS,
        Duration::from_secs(3600),
    ),
    (
        crate::web_hooks::jobs::REDELIVER_WEB_HOOK_EVENTS,
        Duration::from_secs(60),
    ),
    (
        problem_checks::RUN_PROBLEM_CHECKS,
        Duration::from_secs(10 * 60),
    ),
    (
        dashboard::WARM_DASHBOARD_REPORTS,
        Duration::from_secs(30 * 60),
    ),
    (
        rollups::MAINTAIN_USER_VISIT_DAILY_ROLLUPS,
        Duration::from_secs(3 * 3600),
    ),
    (
        rollups::MAINTAIN_CATEGORY_ACTIVITY_DAILY_ROLLUPS,
        Duration::from_secs(3 * 3600),
    ),
    // Rails runs it daily at 5am; here, daily from the worker's start.
    (
        rollups::REBUILD_CATEGORY_ACTIVITY_DAILY_ROLLUPS,
        Duration::from_secs(24 * 3600),
    ),
    (
        rollups::MAINTAIN_BROWSER_PAGEVIEW_ROLLUPS,
        Duration::from_secs(10 * 60),
    ),
    (
        rollups::CLEAN_UP_BROWSER_PAGEVIEW_EVENTS,
        Duration::from_secs(24 * 3600),
    ),
    (
        rollups::CLEAN_UP_CRAWLER_STATS,
        Duration::from_secs(24 * 3600),
    ),
    (
        rollups::DETECT_CRAWLER_PAGEVIEWS,
        Duration::from_secs(10 * 60),
    ),
    (
        rollups::FLUSH_BROWSER_PAGEVIEW_EVENTS,
        Duration::from_secs(5 * 60),
    ),
    (
        problem_checks::NOTIFY_ADMINS_OF_PROBLEMS,
        Duration::from_secs(30 * 60),
    ),
    (
        problem_checks::CLEANUP_PROBLEM_CHECK_TRACKERS,
        Duration::from_secs(10 * 60),
    ),
    // The rate limiters' expired lists (Redis expires them itself).
    ("rate_limits_cleanup", Duration::from_secs(15 * 60)),
    // Jobs::ScheduleBackup, daily (from the worker's start; Rails: midnight).
    (
        crate::backup_restore::jobs::SCHEDULE_BACKUP,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::backup_restore::jobs::DROP_BACKUP_SCHEMA,
        Duration::from_secs(24 * 3600),
    ),
    (
        crate::theme_import::CHECK_OUT_OF_DATE_THEMES,
        Duration::from_secs(24 * 3600),
    ),
];

/// A SCHEDULED job's name: it runs from the queue too (a case enqueues
/// it, as Jobs.enqueue would).
pub fn is_scheduled(name: &str) -> bool {
    SCHEDULED.iter().any(|(n, _)| *n == name)
}

/// Runs one of the SCHEDULED jobs now.
pub async fn run_scheduled(state: &AppState, name: &str) -> Result<(), AppError> {
    // Jobs::Scheduled#perform: skipped while the site is read only (no
    // core job sets perform_when_readonly).
    {
        let mut conn = state.pool.acquire().await?;
        if crate::readonly::mode(&mut conn).await?.site_readonly() {
            return Ok(());
        }
        state.i18n.refresh_overrides(&mut conn).await?;
    }
    scheduled_job(state, name).await
}

/// A job's work as one boxed future, not an arm of one async fn: in a
/// debug build that fn's poll frame holds every arm's future side by side,
/// hundreds of KB under the job that runs, and a system message posted
/// from a job overflowed the 2 MiB of a worker thread.
pub(crate) type JobFuture<'a, E> =
    std::pin::Pin<Box<dyn Future<Output = Result<(), E>> + Send + 'a>>;

fn scheduled_job<'a>(state: &'a AppState, name: &'a str) -> JobFuture<'a, AppError> {
    match name {
        "regenerate_sitemaps" => {
            Box::pin(async move { crate::routes::regenerate_sitemaps(state).await })
        }
        "presence_channel_auto_leave" => {
            Box::pin(async move { crate::presence::auto_leave_all(state).await })
        }
        bookmark_reminders::JOB => Box::pin(async move { bookmark_reminders::run(state).await }),
        crate::new_features::CHECK_JOB => {
            Box::pin(async move { crate::new_features::check(state).await })
        }
        topic_timers::ENQUEUER => {
            Box::pin(async move { topic_timers::enqueue_pending(state).await })
        }
        crate::badge_granter::PROCESS_BADGE_BACKLOG => {
            Box::pin(async move { crate::badge_granter::process_badge_backlog(state).await })
        }
        badges::BADGE_GRANT => Box::pin(async move { badges::badge_grant(state).await }),
        badges::ENSURE_BADGES_CONSISTENCY => {
            Box::pin(async move { badges::ensure_badges_consistency(state).await })
        }
        badges::GRANT_ANNIVERSARY_BADGES => {
            Box::pin(async move { badges::grant_anniversary_badges(state).await })
        }
        badges::GRANT_NEW_USER_OF_THE_MONTH_BADGES => {
            Box::pin(async move { badges::grant_new_user_of_the_month_badges(state).await })
        }
        crate::do_not_disturb::PROCESS_SHELVED_NOTIFICATIONS => {
            Box::pin(
                async move { crate::do_not_disturb::process_shelved_notifications(state).await },
            )
        }
        crate::notification_schedule::PROCESS_USER_NOTIFICATION_SCHEDULES => Box::pin(async move {
            crate::notification_schedule::process_user_notification_schedules(state).await
        }),
        housekeeping::UNSILENCE_USERS => {
            Box::pin(async move { housekeeping::unsilence_users(state).await })
        }
        crate::bot_roles::EXPIRE_JOB => {
            Box::pin(async move { crate::bot_roles::expire(state).await })
        }
        housekeeping::PURGE_EXPIRED_IGNORED_USERS => {
            Box::pin(async move { housekeeping::purge_expired_ignored_users(state).await })
        }
        housekeeping::PURGE_OLD_NOTIFICATIONS => {
            Box::pin(async move { housekeeping::purge_old_notifications(state).await })
        }
        list_stats::TOP_REFRESH_TODAY => {
            Box::pin(async move { list_stats::top_refresh_today(state).await })
        }
        list_stats::TOP_REFRESH_OLDER => {
            Box::pin(async move { list_stats::top_refresh_older(state).await })
        }
        list_stats::UPDATE_TOPIC_HOT_SCORES => {
            Box::pin(async move { list_stats::update_topic_hot_scores(state).await })
        }
        list_stats::CATEGORY_STATS => {
            Box::pin(async move { list_stats::category_stats(state).await })
        }
        crate::about::JOB => Box::pin(async move { crate::about::refresh(state).await }),
        crate::directory::JOB => {
            Box::pin(async move { crate::directory::refresh_job(state).await })
        }
        crate::plugins::chat::scheduled::PERIODICAL_UPDATES => {
            Box::pin(
                async move { crate::plugins::chat::scheduled::periodical_updates(state).await },
            )
        }
        crate::plugins::policy::check::JOB => {
            Box::pin(async move { crate::plugins::policy::check::run(state).await })
        }
        crate::plugins::gamification::jobs::UPDATE_SCORES_FOR_TODAY
        | crate::plugins::gamification::jobs::UPDATE_SCORES_FOR_TEN_DAYS => {
            Box::pin(
                async move { crate::plugins::gamification::jobs::run_scheduled(state, name).await },
            )
        }
        crate::plugins::chat::scheduled::AUTO_JOIN_USERS => Box::pin(async move {
            crate::plugins::chat::scheduled::auto_join_users(state, &serde_json::Value::Null).await
        }),
        crate::plugins::chat::scheduled::DELETE_OLD_MESSAGES => {
            Box::pin(
                async move { crate::plugins::chat::scheduled::delete_old_messages(state).await },
            )
        }
        crate::plugins::reactions::like_sync::SCHEDULED_JOB => {
            Box::pin(
                async move { crate::plugins::reactions::like_sync::run_scheduled(state).await },
            )
        }
        crate::plugins::assign::jobs::ENQUEUE_REMINDERS => {
            Box::pin(async move { crate::plugins::assign::jobs::enqueue_reminders(state).await })
        }
        crate::plugins::chat::summary_email::EMAIL_NOTIFICATIONS_JOB => Box::pin(async move {
            crate::plugins::chat::summary_email::send_unread_mentions_summary(state).await
        }),
        moderation::TL3_PROMOTIONS => {
            Box::pin(async move { moderation::tl3_promotions(state).await })
        }
        user_cleanup::PURGE_UNACTIVATED => {
            Box::pin(async move { user_cleanup::purge_unactivated(state).await })
        }
        user_cleanup::CLEAN_UP_INACTIVE_USERS => {
            Box::pin(async move { user_cleanup::clean_up_inactive_users(state).await })
        }
        user_cleanup::CLEAN_UP_UNUSED_STAGED_USERS => {
            Box::pin(async move { user_cleanup::clean_up_unused_staged_users(state).await })
        }
        group_messages::IGNORED_USERS_SUMMARY => {
            Box::pin(async move { group_messages::ignored_users_summary(state).await })
        }
        group_messages::PENDING_REVIEWABLES_REMINDER => {
            Box::pin(async move { group_messages::pending_reviewables_reminder(state).await })
        }
        moderation::REVIEWABLE_PRIORITIES => {
            Box::pin(async move { moderation::reviewable_priorities(state).await })
        }
        moderation::AUTO_QUEUE_HANDLER => {
            Box::pin(async move { moderation::auto_queue_handler(state).await })
        }
        moderation::DESTROY_OLD_DELETION_STUBS => {
            Box::pin(async move { moderation::destroy_old_deletion_stubs(state).await })
        }
        moderation::DESTROY_OLD_HIDDEN_POSTS => {
            Box::pin(async move { moderation::destroy_old_hidden_posts(state).await })
        }
        accounts::ACTIVATION_REMINDER_EMAILS => {
            Box::pin(async move { accounts::activation_reminder_emails(state).await })
        }
        accounts::INVALIDATE_INACTIVE_ADMINS => {
            Box::pin(async move { accounts::invalidate_inactive_admins(state).await })
        }
        accounts::CLEAN_UP_API_KEYS_MAX_LIFE => {
            Box::pin(async move { accounts::clean_up_api_keys_max_life(state).await })
        }
        accounts::CLEAN_UP_UNUSED_API_KEYS => {
            Box::pin(async move { accounts::clean_up_unused_api_keys(state).await })
        }
        accounts::CLEAN_UP_UNUSED_USER_API_KEYS => {
            Box::pin(async move { accounts::clean_up_unused_user_api_keys(state).await })
        }
        accounts::CLEAN_UP_USER_API_KEYS_MAX_LIFE => {
            Box::pin(async move { accounts::clean_up_user_api_keys_max_life(state).await })
        }
        accounts::CLEAN_UP_UNUSED_REGISTERED_USER_API_KEY_CLIENTS => Box::pin(async move {
            accounts::clean_up_unused_registered_user_api_key_clients(state).await
        }),
        accounts::CLEAN_UP_EMAIL_TOKENS => {
            Box::pin(async move { accounts::clean_up_email_tokens(state).await })
        }
        accounts::CLEAN_UP_EMAIL_LOGIN_CODES => {
            Box::pin(async move { accounts::clean_up_email_login_codes(state).await })
        }
        accounts::CLEAN_UP_EMAIL_CHANGE_REQUESTS => {
            Box::pin(async move { accounts::clean_up_email_change_requests(state).await })
        }
        accounts::CLEAN_UP_UNSUBSCRIBE_KEYS => {
            Box::pin(async move { accounts::clean_up_unsubscribe_keys(state).await })
        }
        accounts::ENQUEUE_DIGEST_EMAILS => {
            Box::pin(async move { accounts::enqueue_digest_emails(state).await })
        }
        accounts::CLEAN_UP_POST_REPLY_KEYS => {
            Box::pin(async move { accounts::clean_up_post_reply_keys(state).await })
        }
        accounts::CLEAN_UP_EMAIL_LOGS => {
            Box::pin(async move { accounts::clean_up_email_logs(state).await })
        }
        accounts::DELETE_REJECTED_EMAILS => {
            Box::pin(async move { accounts::delete_rejected_emails(state).await })
        }
        cleanup::CLEAN_DISMISSED_TOPIC_USERS => {
            Box::pin(async move { cleanup::clean_dismissed_topic_users(state).await })
        }
        cleanup::CLEAN_UP_DRAFTS => Box::pin(async move { cleanup::clean_up_drafts(state).await }),
        cleanup::CLEAN_UP_BOOKMARKS => {
            Box::pin(async move { cleanup::clean_up_bookmarks(state).await })
        }
        cleanup::CLEAN_UP_USER_AUTH_TOKENS => {
            Box::pin(async move { cleanup::clean_up_user_auth_tokens(state).await })
        }
        cleanup::CLEAN_UP_SEARCH_LOGS => {
            Box::pin(async move { cleanup::clean_up_search_logs(state).await })
        }
        cleanup::CLEAN_UP_TAGS => Box::pin(async move { cleanup::clean_up_tags(state).await }),
        cleanup::CLEAN_UP_UNMATCHED_EMAILS => {
            Box::pin(async move { cleanup::clean_up_unmatched_emails(state).await })
        }
        cleanup::CLEAN_UP_UNMATCHED_IPS => {
            Box::pin(async move { cleanup::clean_up_unmatched_ips(state).await })
        }
        heat::UPDATE_HEAT_SETTINGS => {
            Box::pin(async move { heat::update_heat_settings(state).await })
        }
        search_jobs::REINDEX_SEARCH => {
            Box::pin(async move { search_jobs::reindex_search(state).await })
        }
        search_jobs::CREATE_RECENT_POST_SEARCH_INDEXES => {
            Box::pin(async move { search_jobs::create_recent_post_search_indexes(state).await })
        }
        scores::CALCULATE_SCORES => Box::pin(async move { scores::calculate_scores(state).await }),
        periodical::PERIODICAL_UPDATES => {
            Box::pin(async move { periodical::periodical_updates(state).await })
        }
        consistency::ENSURE_DB_CONSISTENCY => {
            Box::pin(async move { consistency::ensure_db_consistency(state).await })
        }
        upload_jobs::UPDATE_ANIMATED_UPLOADS => {
            Box::pin(async move { upload_jobs::update_animated_uploads(state).await })
        }
        upload_jobs::BACKFILL_DOMINANT_COLORS => {
            Box::pin(async move { upload_jobs::backfill_dominant_colors(state).await })
        }
        upload_cleanup::CLEAN_UP_UPLOADS => {
            Box::pin(async move { upload_cleanup::clean_up_uploads(state).await })
        }
        upload_cleanup::PURGE_DELETED_UPLOADS => {
            Box::pin(async move { upload_cleanup::purge_deleted_uploads(state).await })
        }
        crate::username_changer::FIX_CLASH => {
            Box::pin(async move { crate::username_changer::fix_clash(state).await })
        }
        crate::web_hooks::jobs::PURGE_OLD_WEB_HOOK_EVENTS => {
            Box::pin(async move { crate::web_hooks::jobs::purge_old_web_hook_events(state).await })
        }
        crate::web_hooks::jobs::PURGE_OLD_WEB_HOOK_EVENTS_DAILY_AGGREGATE => Box::pin(async move {
            crate::web_hooks::jobs::purge_old_web_hook_events_daily_aggregate(state).await
        }),
        crate::web_hooks::jobs::AGGREGATE_WEB_HOOKS_EVENTS => Box::pin(async move {
            crate::web_hooks::jobs::aggregate_web_hooks_events(state, &serde_json::Value::Null)
                .await
        }),
        crate::web_hooks::jobs::CLEANUP_REDELIVERING_WEB_HOOK_EVENTS => Box::pin(async move {
            crate::web_hooks::jobs::cleanup_redelivering_web_hook_events(state).await
        }),
        crate::web_hooks::jobs::REDELIVER_WEB_HOOK_EVENTS => {
            Box::pin(async move { crate::web_hooks::jobs::redeliver_web_hook_events(state).await })
        }
        problem_checks::RUN_PROBLEM_CHECKS => {
            Box::pin(async move { problem_checks::run_problem_checks(state).await })
        }
        dashboard::WARM_DASHBOARD_REPORTS => {
            Box::pin(async move { dashboard::warm_dashboard_reports(state).await })
        }
        rollups::MAINTAIN_USER_VISIT_DAILY_ROLLUPS => {
            Box::pin(async move { rollups::maintain_user_visit_daily_rollups(state).await })
        }
        rollups::MAINTAIN_CATEGORY_ACTIVITY_DAILY_ROLLUPS => {
            Box::pin(async move { rollups::maintain_category_activity_daily_rollups(state).await })
        }
        rollups::REBUILD_CATEGORY_ACTIVITY_DAILY_ROLLUPS => {
            Box::pin(async move { rollups::rebuild_category_activity_daily_rollups(state).await })
        }
        rollups::MAINTAIN_BROWSER_PAGEVIEW_ROLLUPS => {
            Box::pin(async move { rollups::maintain_browser_pageview_rollups(state).await })
        }
        rollups::CLEAN_UP_BROWSER_PAGEVIEW_EVENTS => {
            Box::pin(async move { rollups::clean_up_browser_pageview_events(state).await })
        }
        rollups::CLEAN_UP_CRAWLER_STATS => {
            Box::pin(async move { rollups::clean_up_crawler_stats(state).await })
        }
        rollups::DETECT_CRAWLER_PAGEVIEWS => {
            Box::pin(async move { rollups::detect_crawler_pageviews(state).await })
        }
        rollups::FLUSH_BROWSER_PAGEVIEW_EVENTS => {
            Box::pin(async move { rollups::flush_browser_pageview_events(state).await })
        }
        problem_checks::NOTIFY_ADMINS_OF_PROBLEMS => {
            Box::pin(async move { problem_checks::notify_admins_of_problems(state).await })
        }
        problem_checks::CLEANUP_PROBLEM_CHECK_TRACKERS => {
            Box::pin(async move { problem_checks::cleanup_problem_check_trackers(state).await })
        }
        "rate_limits_cleanup" => {
            Box::pin(async move { Ok(crate::rate_limiter::cleanup(&state.pool).await?) })
        }
        crate::backup_restore::jobs::SCHEDULE_BACKUP => {
            Box::pin(async move { crate::backup_restore::jobs::schedule_backup(state).await })
        }
        crate::backup_restore::jobs::DROP_BACKUP_SCHEMA => {
            Box::pin(
                async move { crate::backup_restore::restorer::drop_backup_schema(state).await },
            )
        }
        crate::theme_import::CHECK_OUT_OF_DATE_THEMES => {
            Box::pin(async move { crate::theme_import::check_out_of_date_themes(state).await })
        }
        _ => Box::pin(async move { unreachable!("every SCHEDULED job has a handler") }),
    }
}

/// `Sidekiq.paused?`: SidekiqPauser's key is set.
async fn paused(pool: &PgPool) -> bool {
    let Ok(mut conn) = pool.acquire().await else {
        return false;
    };
    crate::owned_schema::cached_get(&mut conn, crate::backup_restore::restorer::PAUSED_KEY)
        .await
        .is_ok_and(|v| v.is_some())
}

/// An installed plugin's scheduled job, while the plugin is enabled.
async fn run_plugin_scheduled(
    state: &AppState,
    plugin: &dyn crate::plugin_api::Plugin,
    name: &str,
) -> Result<(), AppError> {
    let settings = {
        let mut conn = state.pool.acquire().await?;
        crate::site_settings::SiteSettings::load(
            &mut conn,
            &state.site_setting_defs,
            &state.config.globals,
        )
        .await?
    };
    if !crate::plugin_api::is_enabled(plugin, &settings)? {
        return Ok(());
    }
    stamp_performed(&state.pool).await?;
    plugin.run_job(state, name, &Value::Null).await
}

/// A site's worker: drains the queue, then polls once a second, until
/// `stop` resolves. Scheduled jobs run between polls when due, the first
/// time once `stagger` has passed, so several sites do not all run every
/// scheduled job at once when the process starts.
pub async fn work(state: AppState, stop: impl std::future::Future<Output = ()>, stagger: Duration) {
    tokio::pin!(stop);
    let scheduled_from = std::time::Instant::now() + stagger;
    let mut last_run: Vec<Option<std::time::Instant>> = vec![None; SCHEDULED.len()];
    let plugin_scheduled: Vec<_> = crate::plugin_api::registered()
        .iter()
        .flat_map(|p| p.scheduled().into_iter().map(move |(n, e)| (p, n, e)))
        .collect();
    let mut plugin_last_run: Vec<Option<std::time::Instant>> = vec![None; plugin_scheduled.len()];
    loop {
        // Sidekiq.pause! (a backup restore): no job, scheduled or not.
        if paused(&state.pool).await {
            tokio::select! {
                _ = &mut stop => return,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            continue;
        }
        // Job by job rather than `drain`, so a stop waits for the running
        // job only: a seeded site's backlog outlasted systemd's 90 s.
        loop {
            if requested(&mut stop).await {
                return;
            }
            let result = match claim(&state.pool).await {
                Ok(Some(job)) => perform(&state, job).await,
                Ok(None) => break,
                Err(e) => Err(e),
            };
            if let Err(e) = result {
                tracing::error!("job queue: {e}");
                break;
            }
        }
        for (i, (name, every)) in SCHEDULED.iter().enumerate() {
            if std::time::Instant::now() < scheduled_from {
                break;
            }
            if requested(&mut stop).await {
                return;
            }
            if last_run[i].is_some_and(|at| at.elapsed() < *every) {
                continue;
            }
            last_run[i] = Some(std::time::Instant::now());
            if let Err(e) = stamp_performed(&state.pool).await {
                tracing::error!("job queue: {e}");
            }
            if let Err(e) = run_scheduled(&state, name).await {
                tracing::error!("scheduled job {name}: {e}");
            }
        }
        // The installed plugins' scheduled jobs, on the same terms.
        for (i, (plugin, name, every)) in plugin_scheduled.iter().enumerate() {
            if std::time::Instant::now() < scheduled_from {
                break;
            }
            if plugin_last_run[i].is_some_and(|at| at.elapsed() < *every) {
                continue;
            }
            if requested(&mut stop).await {
                return;
            }
            plugin_last_run[i] = Some(std::time::Instant::now());
            if let Err(e) = run_plugin_scheduled(&state, plugin.as_ref(), name).await {
                tracing::error!("scheduled job {name}: {e}");
            }
        }
        tokio::select! {
            _ = &mut stop => return,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
    }
}

/// Whether `stop` has resolved, without waiting for it.
async fn requested<F: std::future::Future<Output = ()>>(stop: &mut std::pin::Pin<&mut F>) -> bool {
    tokio::select! {
        biased;
        _ = stop.as_mut() => true,
        _ = std::future::ready(()) => false,
    }
}

/// Runs one job now, whether due or not (a recording runs every job its
/// requests enqueued, delayed ones too). Its row ends as `perform` leaves it.
pub async fn perform_now(state: &AppState, id: i64) -> Result<(), sqlx::Error> {
    let job: Option<Job> = sqlx::query_as(
        "UPDATE discourse_rs.jobs SET locked_until = clock_timestamp() + make_interval(secs => $2), \
                attempts = attempts + 1 \
         WHERE id = $1 AND failed_at IS NULL RETURNING id, name, args, attempts",
    )
    .bind(id)
    .bind(LOCK_SECONDS as f64)
    .fetch_optional(&state.pool)
    .await?;
    if let Some(job) = job {
        perform(state, job).await?;
    }
    Ok(())
}
