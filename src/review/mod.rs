//! Acting on the review queue: `Reviewable#perform` for a
//! ReviewableFlaggedPost (agree and keep, agree and hide, disagree,
//! ignore, and agreeing as the client edits the post or penalizes its
//! author: agree_and_edit, agree_and_silence, agree_and_suspend), with
//! the flag actions it settles, the transition, the flaggers' stats, and
//! `Post#hide!`; on a hidden post, agree_and_keep_hidden and
//! disagree_and_restore (the post shown again with `Post#unhide!`, its
//! author told and unsilenced when silenced for it); ReviewableUser's
//! delete actions (user.rs) and the queued and reviewed posts' actions
//! (posts.rs).
//!
//! Refused for flagged posts: posts that are deleted (restoring),
//! deleting posts, unsilencing, deleting users, flags with
//! a message (their moderator replies); for every type, category group
//! moderation. The claim check (claim_error?) and the manual claim
//! released at the transition are claims.rs's.

pub mod claims;
pub mod dsa;
pub mod edit;
pub mod list;
pub mod mentions;
pub mod posts;
pub mod reviewables;
pub mod user;
pub mod view;

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::PgConnection;

use self::reviewables::PENDING;
use crate::db::Db;
use crate::guardian::Guardian;
use crate::post_actions::ActionTypes;
use crate::posting::Ctx;
use crate::{AppError, Unsupported};

/// `Reviewable.statuses`
const APPROVED: i32 = 1;
const REJECTED: i32 = 2;
const IGNORED: i32 = 3;
/// `ReviewableHistory.types[:transitioned]`
const HISTORY_TRANSITIONED: i32 = 1;
/// `ReviewableScore.statuses`
const SCORE_AGREED: i32 = 1;
const SCORE_DISAGREED: i32 = 2;
const SCORE_IGNORED: i32 = 3;
/// `Post.hidden_reasons`
const FLAG_THRESHOLD_REACHED: i32 = 1;
const FLAG_THRESHOLD_REACHED_AGAIN: i32 = 2;
/// `Topic.visibility_reasons`
pub(crate) const OP_FLAG_THRESHOLD_REACHED: i32 = 0;
/// `Post.types`
const REGULAR: i32 = 1;
const WHISPER: i32 = 4;

/// The ported perform methods of ReviewableFlaggedPost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlagAction {
    AgreeAndKeep,
    AgreeAndHide,
    Disagree,
    Ignore,
}

/// How a perform request ends when it isn't a server error.
pub enum Outcome {
    /// The ReviewablePerformResultSerializer body.
    Done(Value),
    /// `Discourse::NotFound`
    NotFound,
    /// `Reviewable::InvalidAction` or not being able to see the queue:
    /// `Discourse::InvalidAccess`.
    Forbidden,
    /// `Discourse::InvalidAccess` with a message of its own.
    Refused(String),
    /// `Reviewable::UpdateConflict`
    Conflict,
    /// `Discourse::NotFound` with a message: a handled account review
    /// whose user is gone.
    NotFoundMessage(&'static str),
    /// `claim_error?`: render_json_error with the message's key (422).
    ClaimError(&'static str),
    /// `Discourse::InvalidParameters` for the named param (400).
    InvalidParameters(&'static str),
    /// A failed result: render_json_error with its errors (422).
    Errors(Vec<String>),
    /// `ActiveRecord::RecordInvalid` out of the action (422).
    RecordInvalid(Vec<String>),
    /// `RateLimiter::LimitExceeded` out of the action (429).
    RateLimited(crate::rate_limiter::LimitExceeded),
}

/// The type's `additional_args` from the request (ReviewableUser's and
/// ReviewableQueuedPost's), and the mailer a perform may send with.
pub struct ExtraArgs<'a> {
    pub reject_reason: Option<String>,
    /// `params[:send_email] != "false"`
    pub send_email: bool,
    pub posts: crate::review_posts::Args,
    pub mailer: &'a crate::email::Mailer,
    /// ReviewableFlaggedPost's `post_version`, sent with agree_and_edit.
    pub post_version: Option<String>,
    /// ReviewableAiToolAction's `post_id`: the post its card is in.
    pub post_id: Option<i64>,
}

/// `ReviewableActionBuilder.penalty_args`: the penalty dialog's fields,
/// sent with the action that suspends or silences (Discourse
/// fe97c2951fd).
#[derive(Debug, Clone, Default)]
pub struct PenaltyArgs {
    pub reason: Option<String>,
    pub message: Option<String>,
    pub suspend_until: Option<String>,
    pub silenced_till: Option<String>,
    pub post_action: Option<String>,
    pub post_edit: Option<String>,
    pub other_user_ids: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PenaltyKind {
    Suspend,
    Silence,
}

/// `ReviewableActionBuilder#perform_penalty` (suspend_user, silence_user):
/// User::Suspend or User::Silence on the reviewable's target user, its
/// post the one the post action applies to. None when it succeeded and
/// the action goes on; else how the request ends (the failed contract
/// and the already-penalized policy are the result's errors, 422).
///
/// The service runs on `conn`, inside the reviewable's transaction as in
/// Rails: when the action after it fails, the penalty, its staff log and
/// the silenced_by_staff message roll back with it.
pub(crate) async fn penalize(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    reviewable_id: i64,
    kind: PenaltyKind,
    args: &PenaltyArgs,
) -> Result<Option<Outcome>, AppError> {
    use crate::user_penalties::{self, Outcome as Penalized, Penalty};
    let (target_type, target_id, target_created_by_id): (Option<String>, Option<i32>, Option<i32>) =
        sqlx::query_as(
            "SELECT target_type, target_id, target_created_by_id FROM reviewables WHERE id = $1",
        )
        .bind(reviewable_id)
        .fetch_one(&mut *conn)
        .await?;
    // target_user: the target for a user, else target_created_by.
    let user_id = if target_type.as_deref() == Some("User") {
        target_id
    } else {
        target_created_by_id
    };
    let Some(user_id) = user_id else {
        return Err(Unsupported("a review penalty without a target user").into());
    };
    // post_id: the target when it is a post (target.try(:post_id) is nil
    // for the other targets reviewables here have).
    let post_id = (target_type.as_deref() == Some("Post"))
        .then_some(target_id)
        .flatten()
        .map(i64::from);
    let until = match kind {
        PenaltyKind::Suspend => args.suspend_until.as_deref(),
        PenaltyKind::Silence => args.silenced_till.as_deref(),
    };
    let penalty = Penalty {
        reason: args.reason.as_deref(),
        message: args.message.as_deref(),
        until,
        other_user_ids: user_penalties::cast_array(args.other_user_ids.as_ref())?,
        post_id,
        post_action: args.post_action.clone(),
        post_edit: args.post_edit.clone(),
        reviewable_id: Some(reviewable_id),
    };
    let outcome = match kind {
        PenaltyKind::Suspend => {
            crate::heap::on_heap(|| {
                user_penalties::suspend(Db::Conn(conn), ctx, guardian, user_id, &penalty)
            })
            .await?
        }
        PenaltyKind::Silence => {
            crate::heap::on_heap(|| {
                user_penalties::silence(Db::Conn(conn), ctx, guardian, user_id, &penalty)
            })
            .await?
        }
    };
    Ok(match outcome {
        Penalized::Done(_) => None,
        Penalized::Invalid(errors) => Some(Outcome::Errors(errors)),
        Penalized::Conflict(reason) => Some(Outcome::Errors(vec![reason])),
        Penalized::NotFound => Some(Outcome::NotFound),
        Penalized::Forbidden => Some(Outcome::Forbidden),
    })
}

/// The perform method an action id runs, given whether the post is
/// hidden, as `validate_action!` finds it among the built actions and
/// their aliases. None for an action that isn't built. A hidden post's
/// disagree bundle is built for who `can_delete` the post or its topic
/// (can_delete_post_or_topic?), with disagree_and_restore in place of
/// disagree, and ignore_and_do_nothing for the system user alone
/// (can_ignore).
fn flag_action(
    action_id: &str,
    hidden: bool,
    can_delete: bool,
    system: bool,
) -> Result<Option<FlagAction>, Unsupported> {
    let can_ignore = !hidden || system;
    Ok(match action_id {
        "agree_and_keep" => Some(FlagAction::AgreeAndKeep),
        "agree_and_keep_hidden" => hidden.then_some(FlagAction::AgreeAndKeep),
        "agree_and_hide" => (!hidden).then_some(FlagAction::AgreeAndHide),
        // disagree_and_restore aliases disagree, which is valid by it.
        "disagree" => (can_delete || can_ignore).then_some(FlagAction::Disagree),
        "disagree_and_restore" => {
            (hidden && (can_delete || can_ignore)).then_some(FlagAction::Disagree)
        }
        "ignore_and_do_nothing" | "ignore" => can_ignore.then_some(FlagAction::Ignore),
        // The client edits the post (the composer) before this, and the
        // penalty modal penalizes after it: both alias agree_and_keep.
        "agree_and_edit" => (!hidden).then_some(FlagAction::AgreeAndKeep),
        "agree_and_restore"
        | "agree_and_keep_deleted"
        | "disagree_and_keep_deleted"
        | "delete_and_agree"
        | "delete_and_agree_replies"
        | "delete_and_ignore"
        | "delete_and_ignore_replies"
        | "delete_user"
        | "delete_user_block"
        | "delete_and_block_user"
        | "unsilence_user"
        | "unsilence_user_and_ignore" => {
            return Err(Unsupported(
                "review actions that delete or restore, and unsilencing",
            ));
        }
        _ => None,
    })
}

/// The reviewable a perform is about.
#[derive(sqlx::FromRow)]
struct Reviewable {
    id: i64,
    #[sqlx(rename = "type")]
    kind: String,
    status: i32,
    target_id: Option<i32>,
    topic_id: Option<i32>,
}

/// The flagged post as the actions read it.
#[derive(sqlx::FromRow)]
struct FlaggedPost {
    id: i32,
    user_id: Option<i32>,
    topic_id: i32,
    post_number: i32,
    post_type: i32,
    hidden: bool,
    hidden_at: Option<chrono::NaiveDateTime>,
    deleted_at: Option<chrono::NaiveDateTime>,
    user_deleted: bool,
}

async fn flagged_post(
    conn: &mut PgConnection,
    id: i32,
) -> Result<Option<FlaggedPost>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, user_id, topic_id, post_number, post_type, hidden, hidden_at, deleted_at, user_deleted \
         FROM posts WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(conn)
    .await
}

/// `ReviewablesController#claim_error?`: the error's key when the topic
/// must be claimed first, or someone else claimed it.
pub(crate) async fn claim_error(
    conn: &mut PgConnection,
    s: &crate::site_settings::SiteSettings,
    user_id: i32,
    topic_id: Option<i32>,
) -> Result<Option<&'static str>, AppError> {
    let claiming = s.get("reviewable_claiming")?.to_s().to_string();
    let Some(topic_id) = topic_id.filter(|_| claiming != "disabled") else {
        return Ok(None);
    };
    let claimed_by: Option<i32> = sqlx::query_scalar(
        "SELECT user_id FROM reviewable_claimed_topics WHERE topic_id = $1 ORDER BY id LIMIT 1",
    )
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match claimed_by {
        None if claiming == "required" => Some("reviewables.must_claim"),
        Some(id) if id != user_id => Some("reviewables.user_claimed"),
        _ => None,
    })
}

/// `ReviewablesController#perform` with the given version.
pub async fn perform(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    reviewable_id: i64,
    action_id: &str,
    version: i64,
    extra: &ExtraArgs<'_>,
) -> Result<Outcome, AppError> {
    let s = ctx.settings;
    let Some(user) = guardian.user() else {
        return Ok(Outcome::Forbidden);
    };
    // ensure_can_see_review_queue!
    if s.get("enable_category_group_moderation")?.truthy() {
        return Err(Unsupported("category group moderation").into());
    }
    if !guardian.is_staff() {
        return Ok(Outcome::Forbidden);
    }
    // find_reviewable: Reviewable.viewable_by(current_user)
    if !reviewables::is_viewable(&mut *conn, s, guardian, reviewable_id).await? {
        return Ok(Outcome::NotFound);
    }
    let reviewable: Reviewable = sqlx::query_as(
        "SELECT id, type, status, target_id, topic_id FROM reviewables WHERE id = $1",
    )
    .bind(reviewable_id)
    .fetch_one(&mut *conn)
    .await?;
    if let Some(key) = claim_error(&mut *conn, s, user.id, reviewable.topic_id).await? {
        return Ok(Outcome::ClaimError(key));
    }
    if reviewable.kind == "ReviewableUser" {
        return crate::heap::on_heap(|| {
            perform_user(conn, ctx, guardian, &reviewable, action_id, version, extra)
        })
        .await;
    }
    if matches!(
        reviewable.kind.as_str(),
        "ReviewableQueuedPost" | "ReviewablePost"
    ) {
        let performed = crate::heap::on_heap(|| {
            crate::review_posts::perform(
                &mut *conn,
                ctx,
                guardian,
                reviewable.id,
                action_id,
                Some(version),
                &extra.posts,
                Some(extra.mailer),
                None,
            )
        })
        .await?;
        let crate::review_posts::Performed::Done {
            version,
            remove,
            updates,
            created,
        } = performed
        else {
            return Ok(match performed {
                crate::review_posts::Performed::Conflict => Outcome::Conflict,
                crate::review_posts::Performed::Failed(failed) => failed,
                _ => Outcome::Forbidden,
            });
        };
        let (count, unseen) = reviewables::staff_counts(&mut *conn, s, guardian).await?;
        let mut result = serde_json::Map::new();
        result.insert("success".into(), json!(true));
        if let Some((post_id, topic_id)) = created {
            result.insert("created_post_id".into(), json!(post_id));
            result.insert("created_post_topic_id".into(), json!(topic_id));
        }
        result.insert("remove_reviewable_ids".into(), json!(remove));
        if let Some(updates) = updates {
            let updates: serde_json::Map<String, Value> = updates
                .iter()
                .map(|(id, status)| (id.to_string(), json!({ "status": status })))
                .collect();
            result.insert("reviewable_updates".into(), Value::Object(updates));
        }
        result.insert("version".into(), json!(version));
        result.insert("reviewable_count".into(), json!(count));
        result.insert("unseen_reviewable_count".into(), json!(unseen));
        return Ok(Outcome::Done(
            json!({ "reviewable_perform_result": result }),
        ));
    }
    if reviewable.kind == reviewables::CHAT_MESSAGE {
        return crate::heap::on_heap(|| {
            crate::plugins::chat::review::perform(
                conn,
                ctx,
                guardian,
                reviewable.id,
                action_id,
                version,
            )
        })
        .await;
    }
    if reviewable.kind == reviewables::AI_TOOL_ACTION {
        return crate::heap::on_heap(|| {
            crate::plugins::ai::ai_bot::tool_approval::perform(
                conn,
                ctx,
                guardian,
                reviewable.id,
                action_id,
                version,
                extra.post_id,
            )
        })
        .await;
    }
    if reviewable.kind != "ReviewableFlaggedPost" {
        return Err(Unsupported("reviewable types other than flagged posts").into());
    }
    let post = match reviewable.target_id {
        Some(id) => flagged_post(&mut *conn, id).await?,
        None => None,
    };
    // build_actions: nothing unless pending, with a post.
    let Some(post) = post.filter(|_| reviewable.status == PENDING) else {
        return Ok(Outcome::Forbidden);
    };
    if post.deleted_at.is_some() || post.user_deleted {
        return Err(Unsupported("reviewing flags on deleted posts").into());
    }
    let action = match action_id {
        // build_penalty_actions: for an author the performer may suspend
        // (a regular user), silence while not silenced and suspend while
        // not suspended.
        "agree_and_silence" | "agree_and_suspend" => {
            let author: Option<(bool, Option<NaiveDateTime>, Option<NaiveDateTime>)> =
                sqlx::query_as(
                    "SELECT u.admin OR u.moderator, u.silenced_till, u.suspended_till \
                     FROM reviewables r JOIN users u ON u.id = r.target_created_by_id \
                     WHERE r.id = $1",
                )
                .bind(reviewable.id)
                .fetch_optional(&mut *conn)
                .await?;
            let now = crate::clock::now_naive();
            let built = author.is_some_and(|(staff, silenced_till, suspended_till)| {
                let till = if action_id == "agree_and_silence" {
                    silenced_till
                } else {
                    suspended_till
                };
                guardian.is_staff() && !staff && !till.is_some_and(|t| t > now)
            });
            built.then_some(FlagAction::AgreeAndKeep)
        }
        _ => {
            // can_delete_post_or_topic?(post): the topic for a first
            // post. Only a hidden post's actions turn on it.
            let can_delete = if post.hidden {
                let access = crate::posting::revisions::find_post_with_deleted_in(
                    &mut *conn, s, guardian, post.id,
                )
                .await?;
                match &access {
                    Some(a) if post.post_number == 1 => guardian.can_delete_topic(s, &a.topic)?,
                    Some(a) => guardian.can_delete_post(s, &a.topic, &a.post, a.can_see_post)?,
                    None => false,
                }
            } else {
                false
            };
            flag_action(action_id, post.hidden, can_delete, user.id == -1)?
        }
    };
    let Some(action) = action else {
        return Ok(Outcome::Forbidden);
    };
    // perform_agree_and_suspend / _silence / _edit do their part inside
    // the transaction, after increment_version!: its conflict first.
    let penalty = match action_id {
        "agree_and_suspend" => Some(PenaltyKind::Suspend),
        "agree_and_silence" => Some(PenaltyKind::Silence),
        _ => None,
    };
    if penalty.is_some() || action_id == "agree_and_edit" {
        let current: i32 = sqlx::query_scalar("SELECT version FROM reviewables WHERE id = $1")
            .bind(reviewable.id)
            .fetch_one(&mut *conn)
            .await?;
        if i64::from(current) != version {
            return Ok(Outcome::Conflict);
        }
    }
    if let Some(kind) = penalty
        && let Some(failed) = crate::heap::on_heap(|| {
            penalize(
                &mut *conn,
                ctx,
                guardian,
                reviewable.id,
                kind,
                &extra.posts.penalty,
            )
        })
        .await?
    {
        return Ok(failed);
    }
    if action_id == "agree_and_edit"
        && !edit_saved(
            &mut *conn,
            &reviewable,
            &post,
            extra.post_version.as_deref(),
        )
        .await?
    {
        return Ok(Outcome::InvalidParameters("post_version"));
    }
    let Some(version) = crate::heap::on_heap(|| {
        run(
            conn,
            ctx,
            user.id,
            &user.username,
            &reviewable,
            &post,
            action,
            Some(version),
            false,
        )
    })
    .await?
    else {
        return Ok(Outcome::Conflict);
    };
    let (count, unseen) = reviewables::staff_counts(&mut *conn, s, guardian).await?;
    Ok(Outcome::Done(json!({
        "reviewable_perform_result": {
            "success": true,
            "remove_reviewable_ids": [reviewable.id],
            "version": version,
            "reviewable_count": count,
            "unseen_reviewable_count": unseen,
        }
    })))
}

/// perform_agree_and_edit's evidence (Discourse e1f6bd5617c): the post
/// version the composer saved is the post's current one (`version` for
/// staff, the only performers here), and its revision was updated since
/// the latest pending flag (or the reviewable's creation) and changed
/// something.
async fn edit_saved(
    conn: &mut PgConnection,
    reviewable: &Reviewable,
    post: &FlaggedPost,
    post_version: Option<&str>,
) -> Result<bool, AppError> {
    let current: i32 = sqlx::query_scalar("SELECT version FROM posts WHERE id = $1")
        .bind(post.id)
        .fetch_one(&mut *conn)
        .await?;
    // args[:post_version].to_s == post_version.to_s
    if post_version.unwrap_or_default() != current.to_string() {
        return Ok(false);
    }
    let revision: Option<(NaiveDateTime, Option<String>)> = sqlx::query_as(
        "SELECT updated_at, modifications FROM post_revisions WHERE post_id = $1 AND number = $2 LIMIT 1",
    )
    .bind(post.id)
    .bind(current)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((updated_at, modifications)) = revision else {
        return Ok(false);
    };
    let latest_flag_at: NaiveDateTime = sqlx::query_scalar(
        "SELECT COALESCE((SELECT MAX(created_at) FROM reviewable_scores \
                          WHERE reviewable_id = $1 AND status = $2), created_at) \
         FROM reviewables WHERE id = $1",
    )
    .bind(reviewable.id)
    .bind(PENDING)
    .fetch_one(&mut *conn)
    .await?;
    if updated_at < latest_flag_at {
        return Ok(false);
    }
    // modifications.present?
    let changed = match modifications.as_deref() {
        None => false,
        Some(yaml) => !crate::modifications::load(yaml)?.is_empty(),
    };
    Ok(changed)
}

/// `ReviewableUser#perform` from the review queue: deleting the user
/// (`delete_user`, `delete_user_block`). Approving, removing the avatar,
/// scrubbing and the suspect user penalties are not ported here.
async fn perform_user(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    reviewable: &Reviewable,
    action_id: &str,
    version: i64,
    extra: &ExtraArgs<'_>,
) -> Result<Outcome, AppError> {
    let block = match action_id {
        "delete_user" => false,
        "delete_user_block" => true,
        "approve_user"
        | "approve_account_review"
        | "remove_avatar"
        | "scrub"
        | "silence_user"
        | "suspend_user" => {
            return Err(Unsupported("review actions on users other than deleting them").into());
        }
        _ => {
            // InvalidAction, or NotFound once handled and the user gone.
            let user_gone = match reviewable.target_id {
                Some(id) => {
                    !sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)",
                    )
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await?
                }
                None => true,
            };
            return Ok(if reviewable.status != PENDING && user_gone {
                Outcome::NotFoundMessage("reviewables.already_handled_and_user_not_exist")
            } else {
                Outcome::Forbidden
            });
        }
    };
    let args = crate::reviewable_user::DeleteArgs {
        block,
        reject_reason: extra.reject_reason.clone(),
        send_email: extra.send_email,
        version: Some(version),
    };
    use crate::reviewable_user::DeleteOutcome;
    let (version, resolved) = match crate::reviewable_user::perform_delete_user(
        conn,
        ctx,
        guardian,
        reviewable.id,
        &args,
    )
    .await?
    {
        DeleteOutcome::Done { version, resolved } => (version, resolved),
        DeleteOutcome::InvalidAction => return Ok(Outcome::Forbidden),
        DeleteOutcome::AlreadyHandled => {
            return Ok(Outcome::NotFoundMessage(
                "reviewables.already_handled_and_user_not_exist",
            ));
        }
        DeleteOutcome::Conflict => return Ok(Outcome::Conflict),
    };
    let (count, unseen) = reviewables::staff_counts(&mut *conn, ctx.settings, guardian).await?;
    let mut result = serde_json::Map::new();
    result.insert("success".into(), json!(true));
    result.insert("remove_reviewable_ids".into(), json!([reviewable.id]));
    if !resolved.is_empty() {
        let updates: serde_json::Map<String, Value> = resolved
            .iter()
            .map(|(id, status)| (id.to_string(), json!({ "status": status })))
            .collect();
        result.insert("reviewable_updates".into(), Value::Object(updates));
    }
    result.insert("version".into(), json!(version));
    result.insert("reviewable_count".into(), json!(count));
    result.insert("unseen_reviewable_count".into(), json!(unseen));
    Ok(Outcome::Done(
        json!({ "reviewable_perform_result": result }),
    ))
}

/// `Reviewable#perform(performed_by, action)` for a pending flagged post
/// on a live post: the version, the perform method, the transition and
/// the flag stats, then notify_reviewable. None on a version conflict.
#[allow(clippy::too_many_arguments)]
async fn run(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    performer_id: i32,
    performer_username: &str,
    reviewable: &Reviewable,
    post: &FlaggedPost,
    action: FlagAction,
    version: Option<i64>,
    expired: bool,
) -> Result<Option<i64>, AppError> {
    // increment_version!
    let version: Option<i32> = match version {
        Some(v) => sqlx::query_scalar(
            "UPDATE reviewables SET version = version + 1 WHERE id = $1 AND version = $2 RETURNING version",
        )
        .bind(reviewable.id)
        .bind(v as i32),
        None => sqlx::query_scalar(
            "UPDATE reviewables SET version = version + 1 WHERE id = $1 RETURNING version",
        )
        .bind(reviewable.id),
    }
    .fetch_optional(&mut *conn)
    .await?;
    let Some(version) = version else {
        return Ok(None);
    };

    let types = ActionTypes::load(&mut *conn).await?;
    // PostAction.active on the post, of the types that went to review.
    let actions: Vec<(i32, i32, i32, Option<i32>)> = sqlx::query_as(
        "SELECT id, user_id, post_action_type_id, related_post_id FROM post_actions \
         WHERE post_id = $1 AND agreed_at IS NULL AND disagreed_at IS NULL AND deferred_at IS NULL \
           AND deleted_at IS NULL ORDER BY id",
    )
    .bind(post.id)
    .fetch_all(&mut *conn)
    .await?;
    // perform_disagree as the system user (the automatic clear) settles
    // the flags that may hide a post, auto_action_flag_types.
    let system_clear = action == FlagAction::Disagree && performer_id == -1;
    let settles = |id: i64| {
        if system_clear {
            types.is_auto_action(id)
        } else {
            types.is_notify_flag(id)
        }
    };
    let actions: Vec<_> = actions
        .into_iter()
        .filter(|(_, _, t, _)| settles(i64::from(*t)))
        .collect();
    // An expired ignore (AutoQueueHandler) adds no moderator reply.
    if !expired && actions.iter().any(|(_, _, _, related)| related.is_some()) {
        return Err(Unsupported("settling flags that sent a message (moderator replies)").into());
    }
    let (column, transition, score_status, stat) = match action {
        FlagAction::AgreeAndKeep | FlagAction::AgreeAndHide => {
            ("agreed", APPROVED, SCORE_AGREED, "flags_agreed")
        }
        FlagAction::Disagree => ("disagreed", REJECTED, SCORE_DISAGREED, "flags_disagreed"),
        FlagAction::Ignore => ("deferred", IGNORED, SCORE_IGNORED, "flags_ignored"),
    };
    for (id, _, type_id, _) in &actions {
        sqlx::query(&format!(
            "UPDATE post_actions SET {column}_at = clock_timestamp(), {column}_by_id = $2, \
                                     updated_at = clock_timestamp() WHERE id = $1"
        ))
        .bind(id)
        .bind(performer_id)
        .execute(&mut *conn)
        .await?;
        // after_save update_counters
        crate::flags::update_counters(&mut *conn, &types, post.id, i64::from(*type_id)).await?;
    }
    match action {
        FlagAction::AgreeAndHide => {
            if let Some((_, _, type_id, _)) = actions.first() {
                hide(&mut *conn, ctx, &types, post, i64::from(*type_id), false).await?;
            }
        }
        FlagAction::Disagree => {
            // The post's counts of every flag settled here, zeroed: the
            // types with a posts column of their own (a custom flag has
            // none).
            let columns: Vec<String> = sqlx::query_scalar(
                "SELECT attname::text FROM pg_attribute \
                 WHERE attrelid = 'posts'::regclass AND attnum > 0 AND NOT attisdropped",
            )
            .fetch_all(&mut *conn)
            .await?;
            let zeroed: Vec<String> = types
                .types
                .iter()
                .filter(|(key, id)| settles(*id) && columns.contains(&format!("{key}_count")))
                .map(|(key, _)| format!("{key}_count = 0"))
                .collect();
            if !zeroed.is_empty() {
                sqlx::query(&format!(
                    "UPDATE posts SET {} WHERE id = $1",
                    zeroed.join(", ")
                ))
                .bind(post.id)
                .execute(&mut *conn)
                .await?;
            }
            // Undo hide/silence if applicable (a trashed post is refused
            // before).
            if post.hidden {
                restore_hidden(&mut *conn, ctx, performer_id, reviewable.id, post).await?;
            }
        }
        FlagAction::AgreeAndKeep | FlagAction::Ignore => {}
    }

    // transition_to: the pending reviewable's topic released from its
    // manual claim first.
    if let Some(topic_id) = reviewable.topic_id
        && reviewable.status == PENDING
    {
        let performer = crate::session::current::SessionUser::load(&mut *conn, performer_id)
            .await?
            .ok_or(Unsupported("a performer who is gone"))?;
        crate::reviewable_claims::release_manual_claim(&mut *conn, ctx, topic_id, &performer)
            .await?;
    }
    // transition_to: the status saved, its history, the scores settled.
    sqlx::query("UPDATE reviewables SET status = $2, updated_at = clock_timestamp() WHERE id = $1")
        .bind(reviewable.id)
        .bind(transition)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO reviewable_histories (reviewable_id, reviewable_history_type, status, created_by_id, \
                                           edited, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, NULL, clock_timestamp(), clock_timestamp())",
    )
    .bind(reviewable.id)
    .bind(HISTORY_TRANSITIONED)
    .bind(transition)
    .bind(performer_id)
    .execute(&mut *conn)
    .await?;
    // DiscourseEvent :reviewable_transitioned_to: its web hooks.
    crate::web_hooks::enqueue_reviewable_hooks(
        &mut *conn,
        &crate::web_hooks::Payloads {
            settings: ctx.settings,
            i18n: ctx.i18n,
            config: ctx.config,
        },
        "reviewable_transitioned_to",
        reviewable.id,
    )
    .await?;
    sqlx::query(
        "UPDATE reviewable_scores SET status = $2, reviewed_by_id = $3, reviewed_at = clock_timestamp() \
         WHERE reviewable_id = $1 AND status IN ($4, $5)",
    )
    .bind(reviewable.id)
    .bind(score_status)
    .bind(performer_id)
    .bind(PENDING)
    .bind(SCORE_DISAGREED)
    .execute(&mut *conn)
    .await?;

    // update_flag_stats, self-flags not counted.
    let flaggers: Vec<i32> = actions
        .iter()
        .map(|(_, user_id, _, _)| *user_id)
        .filter(|id| Some(*id) != post.user_id)
        .collect();
    reviewables::update_flag_stats(&mut *conn, stat, &flaggers).await?;

    crate::jobs::enqueue(
        &mut *conn,
        "notify_reviewable",
        json!({
            "reviewable_id": reviewable.id,
            "performing_username": performer_username,
            "updated_reviewable_ids": [reviewable.id],
        }),
    )
    .await?;
    Ok(Some(i64::from(version)))
}

/// `post.reviewable_flag.perform(created_by, :agree_and_keep)`: the
/// agreeing that taking action on a flag does, without a version.
pub async fn agree_with_flags(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    performer_id: i32,
    performer_username: &str,
    post_id: i32,
) -> Result<(), AppError> {
    let reviewable: Option<Reviewable> = sqlx::query_as(
        "SELECT id, type, status, target_id, topic_id FROM reviewables \
         WHERE type = 'ReviewableFlaggedPost' AND status = $2 AND target_type = 'Post' AND target_id = $1",
    )
    .bind(post_id)
    .bind(PENDING)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(reviewable) = reviewable else {
        return Ok(());
    };
    let post = flagged_post(&mut *conn, post_id)
        .await?
        .ok_or(Unsupported("agreeing with flags on a missing post"))?;
    if post.deleted_at.is_some() || post.user_deleted {
        return Err(Unsupported("reviewing flags on deleted posts").into());
    }
    run(
        conn,
        ctx,
        performer_id,
        performer_username,
        &reviewable,
        &post,
        FlagAction::AgreeAndKeep,
        None,
        false,
    )
    .await?;
    Ok(())
}

/// `reviewable.perform(Discourse.system_user, :ignore_and_do_nothing,
/// expired: true)`, as Jobs::AutoQueueHandler runs it on a pending flagged
/// post's reviewable older than auto_handle_queued_age.
pub async fn expire_flags(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    reviewable_id: i64,
) -> Result<(), AppError> {
    let reviewable: Option<Reviewable> = sqlx::query_as(
        "SELECT id, type, status, target_id, topic_id FROM reviewables WHERE id = $1",
    )
    .bind(reviewable_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(reviewable) = reviewable else {
        return Ok(());
    };
    let post = match reviewable.target_id {
        Some(id) => flagged_post(&mut *conn, id).await?,
        None => None,
    };
    let Some(post) = post.filter(|_| reviewable.status == PENDING) else {
        return Ok(());
    };
    if post.deleted_at.is_some() || post.user_deleted {
        return Err(Unsupported("reviewing flags on deleted posts").into());
    }
    // A hidden post stays hidden: the system user can_ignore it.
    let system: String = sqlx::query_scalar("SELECT username FROM users WHERE id = -1")
        .fetch_one(&mut *conn)
        .await?;
    run(
        conn,
        ctx,
        -1,
        &system,
        &reviewable,
        &post,
        FlagAction::Ignore,
        None,
        true,
    )
    .await?;
    Ok(())
}

/// `Post#url`: the topic's path at the post, without the base path (the
/// system messages' templates put base_url before it).
async fn post_url(conn: &mut PgConnection, post: &FlaggedPost) -> Result<String, sqlx::Error> {
    let slug: Option<String> = sqlx::query_scalar("SELECT slug FROM topics WHERE id = $1")
        .bind(post.topic_id)
        .fetch_one(conn)
        .await?;
    Ok(format!(
        "/t/{}/{}/{}",
        slug.as_deref().filter(|s| !s.is_empty()).unwrap_or("topic"),
        post.topic_id,
        post.post_number
    ))
}

/// `perform_disagree`'s undo of a hide: notify_poster (the
/// flags_disagreed system message, from a human staff member),
/// `Post#unhide!`, and `UserSilencer.unsilence` for an author silenced
/// for this post. The unsilencing writes outside this transaction (its
/// system message is PostCreator's), so it runs before the unhide, while
/// the transaction holds no row it writes; Rails unsilences after.
async fn restore_hidden(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    performer_id: i32,
    reviewable_id: i64,
    post: &FlaggedPost,
) -> Result<(), AppError> {
    // Post#topic is nil for a trashed topic, which unhide! raises on.
    let topic_trashed: bool =
        sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM topics WHERE id = $1")
            .bind(post.topic_id)
            .fetch_one(&mut *conn)
            .await?;
    if topic_trashed {
        return Err(Unsupported("restoring a hidden post of a deleted topic").into());
    }
    let silenced_till = if list::was_silenced_for(&mut *conn, post.id).await? {
        let author = post
            .user_id
            .ok_or(Unsupported("unsilencing an author who is gone"))?;
        let till: Option<Option<NaiveDateTime>> =
            sqlx::query_scalar("SELECT silenced_till FROM users WHERE id = $1")
                .bind(author)
                .fetch_optional(&mut *conn)
                .await?;
        let till = till.ok_or(Unsupported("unsilencing an author who is gone"))?;
        till.map(|_| author)
    } else {
        None
    };
    // notify_poster: performed_by.human? && performed_by.staff?
    let staff: bool = sqlx::query_scalar("SELECT admin OR moderator FROM users WHERE id = $1")
        .bind(performer_id)
        .fetch_one(&mut *conn)
        .await?;
    // Without an author Rails enqueues a job that raises
    // InvalidParameters: nothing is sent either way.
    if performer_id > 0
        && staff
        && let Some(user_id) = post.user_id
    {
        let raw: String = sqlx::query_scalar("SELECT raw FROM posts WHERE id = $1")
            .bind(post.id)
            .fetch_one(&mut *conn)
            .await?;
        let url = post_url(&mut *conn, post).await?;
        crate::jobs::enqueue(
            &mut *conn,
            "send_system_message",
            json!({
                "user_id": user_id,
                "message_type": "flags_disagreed",
                "message_options": {
                    "flagged_post_raw_content": raw,
                    "url": url,
                },
            }),
        )
        .await?;
    }
    // UserSilencer#unsilence: nothing for a silence already lifted.
    if let Some(author) = silenced_till {
        crate::user_penalties::lift_silence_for_reviewable(
            &mut *conn,
            ctx,
            performer_id,
            author,
            reviewable_id,
        )
        .await?;
    }
    crate::posts::admin::unhide(&mut *conn, ctx, post.id).await
}

/// `Post#hide!(post_action_type_id)`: hidden with the reason, the
/// author's post count down, the post_hidden system message, and the
/// topic's bumped_at reset when it was the last reply. A first post, or
/// the topic's last visible regular one, unlists the topic
/// (op_flag_threshold_reached). `queued_by_staff` is PostActionCreator's
/// hide of a post queued for review (reason flag_threshold_reached,
/// `custom_message: :queued_by_staff`).
pub async fn hide_post(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    types: &ActionTypes,
    post_id: i32,
    type_id: i64,
    queued_by_staff: bool,
) -> Result<(), AppError> {
    let post = flagged_post(&mut *conn, post_id)
        .await?
        .ok_or(Unsupported("hiding a missing post"))?;
    hide(conn, ctx, types, &post, type_id, queued_by_staff).await
}

async fn hide(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    types: &ActionTypes,
    post: &FlaggedPost,
    type_id: i64,
    queued_by_staff: bool,
) -> Result<(), AppError> {
    if post.hidden {
        return Ok(());
    }
    let hiding_again = post.hidden_at.is_some();
    let reason = if hiding_again && !queued_by_staff {
        FLAG_THRESHOLD_REACHED_AGAIN
    } else {
        FLAG_THRESHOLD_REACHED
    };
    let highest: i32 = sqlx::query_scalar("SELECT highest_post_number FROM topics WHERE id = $1")
        .bind(post.topic_id)
        .fetch_one(&mut *conn)
        .await?;
    // is_last_reply? && !whisper?
    let reset_bumped_at =
        highest == post.post_number && post.post_number != 1 && post.post_type != WHISPER;
    sqlx::query(
        "UPDATE posts SET hidden = TRUE, hidden_at = clock_timestamp(), hidden_reason_id = $2, \
                          updated_at = clock_timestamp() WHERE id = $1",
    )
    .bind(post.id)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    if post.post_number == 1 {
        crate::topics::excerpt::clear(&mut *conn, post.topic_id).await?;
    }
    let any_visible: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM posts WHERE topic_id = $1 AND NOT hidden AND post_type = $2 \
                        AND deleted_at IS NULL)",
    )
    .bind(post.topic_id)
    .bind(REGULAR)
    .fetch_one(&mut *conn)
    .await?;
    // A first post, or the topic's last visible regular post: the topic
    // unlisted by the system user, which takes the first post's author's
    // topic count itself (TopicStatusUpdater).
    let unlists = post.post_number == 1 || !any_visible;
    if unlists {
        crate::topics::status::apply(
            &mut *conn,
            ctx,
            post.topic_id,
            -1,
            crate::topics::status::Status::Visible,
            false,
            &crate::topics::status::StatusOpts {
                visibility_reason_id: Some(OP_FLAG_THRESHOLD_REACHED),
                ..Default::default()
            },
        )
        .await?;
    }
    // UserStatCountUpdater.decrement!: a regular reply's post count, not
    // below zero.
    if !unlists
        && let Some(user_id) = post.user_id
        && post.post_type == REGULAR
    {
        sqlx::query("UPDATE user_stats SET post_count = post_count - 1 WHERE user_id = $1 AND post_count >= 1")
            .bind(user_id)
            .execute(&mut *conn)
            .await?;
    }
    // Inform the author.
    let author_exists = match post.user_id {
        Some(id) => {
            sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
                .bind(id)
                .fetch_one(&mut *conn)
                .await?
        }
        None => false,
    };
    if let (true, Some(user_id)) = (author_exists, post.user_id) {
        let base_path = ctx.config.globals.relative_url_root();
        let key = types.name(type_id).unwrap_or_default();
        let flag_reason = ctx
            .i18n
            .t_with(&format!("flag_reasons.{key}"), &[("base_path", base_path)])
            .ok_or(Unsupported("flag reasons without a translation"))?;
        let url = post_url(&mut *conn, post).await?;
        crate::jobs::enqueue_in(
            &mut *conn,
            5,
            "send_system_message",
            json!({
                "user_id": user_id,
                "message_type": if queued_by_staff {
                    "queued_by_staff"
                } else if hiding_again {
                    "post_hidden_again"
                } else {
                    "post_hidden"
                },
                "message_options": {
                    "url": url,
                    "edit_delay": ctx.settings.get("cooldown_minutes_after_hiding_posts")?.to_i(),
                    "flag_reason": flag_reason,
                },
            }),
        )
        .await?;
    }
    if reset_bumped_at {
        // Topic#reset_bumped_at: the last visible regular post's date, the
        // first post's without one; saved without validation when it
        // changed.
        sqlx::query(
            "UPDATE topics t SET bumped_at = p.created_at, updated_at = clock_timestamp() \
             FROM (SELECT COALESCE( \
                     (SELECT created_at FROM posts WHERE topic_id = $1 AND deleted_at IS NULL \
                        AND NOT user_deleted AND NOT hidden AND post_type = $2 \
                      ORDER BY post_number DESC LIMIT 1), \
                     (SELECT created_at FROM posts WHERE topic_id = $1 AND deleted_at IS NULL \
                        AND post_number = 1 ORDER BY id LIMIT 1)) AS created_at) p \
             WHERE t.id = $1 AND p.created_at IS NOT NULL \
               AND t.bumped_at IS DISTINCT FROM p.created_at",
        )
        .bind(post.topic_id)
        .bind(REGULAR)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
