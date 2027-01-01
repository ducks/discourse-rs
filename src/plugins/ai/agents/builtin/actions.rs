//! The tools that change the forum, as the user the agent answers or, once
//! approved, as the one who approved them.

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::Builtin;
use crate::categories::writes::VISIBILITY_REASON_UNKNOWN;
use crate::db::Db;
use crate::guardian::Guardian;
use crate::params::scalar;
use crate::plugins::ai::agents::bot::{Found, Invocation, Tools};
use crate::plugins::ai::agents::bot_context::BotContext;
use crate::plugins::ai::agents::runtime::RuntimeTool;
use crate::plugins::ai::completions::Cx;
use crate::plugins::ai::t;
use crate::post_destroyer;
use crate::post_mover::{self, MoveArgs, Moved};
use crate::posting::Ctx;
use crate::posting::revise::{Changes, Outcome, revise_with};
use crate::posting::revise_topic::{TopicFields, can_create_topic_on_category};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::tag_writes;
use crate::tagging::{clean_tag, create_tag_with, enqueue_tag_created, tag_name_errors};
use crate::tags::Tag;
use crate::topic_guardian::{PostCtx, TopicCtx};
use crate::topic_slow_mode;
use crate::topic_status::{self, Status, StatusOpts};
use crate::topic_timer::{SetOptions, SetOutcome, When, set_or_create_timer, types};
use crate::user_penalties::{self as penalties, Penalty};
use crate::{AppError, AppState, Unsupported};

/// `error_response(message)`
fn error(message: &str) -> Value {
    json!({ "status": "error", "error": message })
}

/// Ruby's `!!value`
fn truthy(parameters: &Map<String, Value>, name: &str) -> bool {
    !matches!(
        parameters.get(name),
        None | Some(Value::Null | Value::Bool(false))
    )
}

/// How a tool ended.
pub enum Ran {
    /// With what it returns: its success, or an error.
    Answered(Value),
    /// `Discourse::InvalidAccess`, raised rather than returned; or no such
    /// tool.
    Forbidden,
    /// `ActiveRecord::RecordInvalid`, raised likewise.
    Invalid(Vec<String>),
    /// `RateLimiter::LimitExceeded`, raised likewise.
    RateLimited(crate::rate_limiter::LimitExceeded),
}

/// Runs the tool called `name`, approved in `reviewable_id` if it was.
pub async fn run(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    acting_user_id: i32,
    name: &str,
    parameters: &Map<String, Value>,
    reviewable_id: Option<i64>,
) -> Result<Ran, AppError> {
    let call = Call {
        ctx,
        guardian,
        bot: acting_user_id,
        name,
        parameters,
    };
    // Not tools the site has without tagging.
    if matches!(name, "change_topic_tags" | "create_tag" | "edit_tag")
        && !ctx.settings.get("tagging_enabled")?.truthy()
    {
        return Ok(Ran::Forbidden);
    }
    Ok(Ran::Answered(match name {
        "close_topic" => close_topic(conn, ctx, guardian, acting_user_id, parameters).await?,
        "unlist_topic" => call.unlist_topic(conn).await?,
        "change_topic_category" => call.change_topic_category(conn).await?,
        "change_topic_tags" => call.change_topic_tags(conn).await?,
        "edit_post" => call.edit_post(conn).await?,
        "lock_post" => return call.lock_post(conn).await,
        "delete_topic" => call.delete_topic(conn).await?,
        "set_topic_timer" => call.set_topic_timer(conn).await?,
        "set_slow_mode" => call.set_slow_mode(conn).await?,
        "create_tag" => call.create_tag(conn).await?,
        "edit_tag" => call.edit_tag(conn).await?,
        "move_posts" => return call.move_posts(conn).await,
        "suspend_user" | "silence_user" => call.penalize(conn, reviewable_id).await?,
        _ => return Ok(Ran::Forbidden),
    }))
}

/// Tools::CloseTopic. The topic is closed by the bot, for whoever
/// `guardian` is.
async fn close_topic(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    acting_user_id: i32,
    parameters: &Map<String, Value>,
) -> Result<Value, AppError> {
    let say = |key: &str| {
        t(
            ctx.i18n,
            &format!("discourse_ai.ai_bot.close_topic.{key}"),
            &[],
        )
    };
    let id = i32::try_from(super::int(parameters, "topic_id")).ok();
    let found: Option<i32> =
        sqlx::query_scalar("SELECT id FROM topics WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(topic_id) = found else {
        return Ok(error(&say("errors.not_found")));
    };
    let topic = crate::topic_guardian::TopicCtx::load(&mut *conn, ctx.settings, guardian, topic_id)
        .await?
        .ok_or(Unsupported("loading a topic a bot closes"))?;
    let secure = guardian
        .secure_category_ids(&mut *conn, ctx.settings)
        .await?;
    let can_see = guardian.can_see_topic(ctx.settings, &topic, true, &secure)?;
    if !guardian.can_perform_action_available_to_group_moderators(ctx.settings, can_see)? {
        return Ok(error(&say("errors.not_allowed")));
    }
    let reason = parameters.get("reason").and_then(Value::as_str);
    let reason = reason.unwrap_or_default().trim();
    if crate::ruby::is_blank(reason) {
        return Ok(error(&say("errors.no_reason")));
    }
    let opts = StatusOpts {
        message: truthy(parameters, "public_reason").then_some(reason),
        updater_only: true,
        ..StatusOpts::default()
    };
    let closed = truthy(parameters, "closed");
    topic_status::apply(
        conn,
        ctx,
        topic_id,
        acting_user_id,
        Status::Closed,
        closed,
        &opts,
    )
    .await?;
    Ok(json!({ "status": "success", "message": say("success") }))
}

/// `Tool#guardian`: whoever is being answered, or the bot itself when it
/// answers no one.
pub async fn asker(
    conn: &mut PgConnection,
    context: &BotContext,
    call: &Invocation,
) -> Result<Guardian, AppError> {
    let user = match &context.user {
        Some(user) => user.clone(),
        None => SessionUser::load(&mut *conn, call.bot_user_id)
            .await?
            .ok_or(Unsupported("a bot without its user"))?,
    };
    Ok(Guardian::for_user(conn, &user).await?)
}

/// The site's own tools with those that change it, which take the app's
/// state.
pub struct Acting<'a> {
    pub state: &'a AppState,
}

impl Tools for Acting<'_> {
    fn summary(&self, cx: &Cx<'_>, call: &Invocation) -> String {
        Builtin.summary(cx, call)
    }

    fn invoke<'t>(
        &'t self,
        cx: &'t Cx<'_>,
        call: &'t Invocation,
        context: &'t mut BotContext,
        progress: super::OnProgress<'t>,
    ) -> BoxFuture<'t, Result<Found, AppError>> {
        let class = match &call.tool {
            RuntimeTool::Recorded(tool) => tool.class.strip_prefix("DiscourseAi::Agents::Tools::"),
            RuntimeTool::Custom(_) => None,
        };
        let Some(name) = class.and_then(name_of) else {
            return Builtin.invoke(cx, call, context, progress);
        };
        Box::pin(async move {
            let host = crate::pretty_text::Host::from_state(self.state);
            let ctx = Ctx {
                host: &host,
                settings: cx.settings,
                config: cx.config,
                i18n: cx.i18n,
                bus: &self.state.bus,
            };
            let mut tx = cx.pool.begin().await?;
            let guardian = asker(&mut tx, context, call).await?;
            let result = run(
                &mut tx,
                &ctx,
                &guardian,
                call.bot_user_id,
                name,
                &call.parameters,
                None,
            )
            .await?;
            let result = match result {
                Ran::Answered(result) => result,
                Ran::Forbidden => {
                    let key = format!("discourse_ai.ai_bot.{name}.errors.not_allowed");
                    error(&t(cx.i18n, &key, &[]))
                }
                Ran::Invalid(errors) => error(&errors.join(", ")),
                Ran::RateLimited(refused) => error(&refused.description(cx.i18n)),
            };
            // Refused halfway, it leaves nothing behind.
            if result["status"] == "success" {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
            let filled = |arg: &str| match call.parameters.get(arg) {
                _ if (name, arg) == ("edit_tag", "fields") => {
                    edited_fields(cx.settings, &call.parameters)
                }
                Some(Value::String(s)) if (name, arg) == ("create_tag", "name") => {
                    let clean = clean_tag(cx.settings, s).unwrap_or_default();
                    Some(clean).filter(|c| !c.is_empty()).unwrap_or(s.clone())
                }
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(items)) => {
                    let items: Vec<String> = items.iter().filter_map(scalar).collect();
                    items.join(", ")
                }
                None | Some(Value::Null) => String::new(),
                Some(other) => other.to_string(),
            };
            // description_args
            let args: Vec<(&str, String)> = described(name)
                .iter()
                .map(|arg| (*arg, filled(arg)))
                .collect();
            let args: Vec<(&str, &str)> = args.iter().map(|(k, v)| (*k, v.as_str())).collect();
            Ok(Found {
                details: super::details(cx, call, &args),
                result,
                ..Found::default()
            })
        })
    }
}

/// The tools that change topics and posts: the name of each, by which
/// `run` knows it, and its class.
pub const PORTED: &[(&str, &str)] = &[
    ("close_topic", "CloseTopic"),
    ("unlist_topic", "UnlistTopic"),
    ("change_topic_category", "ChangeTopicCategory"),
    ("change_topic_tags", "ChangeTopicTags"),
    ("edit_post", "EditPost"),
    ("lock_post", "LockPost"),
    ("delete_topic", "DeleteTopic"),
    ("set_topic_timer", "SetTopicTimer"),
    ("set_slow_mode", "SetSlowMode"),
    ("move_posts", "MovePosts"),
    ("suspend_user", "SuspendUser"),
    ("silence_user", "SilenceUser"),
    ("create_tag", "CreateTag"),
    ("edit_tag", "EditTag"),
];

/// `mandatory_approval?`: asked about whatever the agent's setting.
pub fn mandatory(name: &str) -> bool {
    matches!(name, "suspend_user" | "silence_user")
}

/// SuspendUser's and SilenceUser's MAX_DURATION_DAYS, about a century.
const MAX_DURATION_DAYS: i64 = 36_500;

/// `Integer(parameters[:duration_days], exception: false)`
fn duration_days(parameters: &Map<String, Value>) -> Option<i64> {
    match parameters.get("duration_days")? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => crate::ruby::integer(s),
        _ => None,
    }
}

/// `User.find_by_username(parameters[:username])`
async fn named_user(
    conn: &mut PgConnection,
    parameters: &Map<String, Value>,
) -> Result<Option<(i32, String)>, AppError> {
    let Some(name) = parameters.get("username").and_then(scalar) else {
        return Ok(None);
    };
    Ok(
        sqlx::query_as("SELECT id, username FROM users WHERE username_lower = $1")
            .bind(crate::avatar::normalize_username(&name))
            .fetch_optional(conn)
            .await?,
    )
}

/// A parameter as a string, None when it is not there or nil.
fn given(parameters: &Map<String, Value>, name: &str) -> Option<String> {
    parameters.get(name).and_then(scalar)
}

/// The same, when it isn't blank.
fn present(parameters: &Map<String, Value>, name: &str) -> Option<String> {
    given(parameters, name).filter(|v| !crate::ruby::is_blank(v))
}

/// `validation_error`: checked before anyone is asked to approve the call,
/// for whoever it is for, and again when it is run, for the approver.
pub async fn validation_error(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &crate::i18n::I18n,
    guardian: &Guardian,
    name: &str,
    parameters: &Map<String, Value>,
) -> Result<Option<Value>, AppError> {
    let fail = |key: &str, args: &[(&str, &str)]| {
        let key = format!("discourse_ai.ai_bot.{name}.errors.{key}");
        Ok(Some(error(&t(i18n, &key, args))))
    };
    let no_reason = present(parameters, "reason").is_none();
    let tagging = settings.get("tagging_enabled")?.truthy();
    match name {
        "suspend_user" | "silence_user" => {
            if named_user(conn, parameters).await?.is_none() {
                return fail("not_found", &[]);
            }
            if no_reason {
                return fail("no_reason", &[]);
            }
            let days = duration_days(parameters);
            if !days.is_some_and(|days| (1..=MAX_DURATION_DAYS).contains(&days)) {
                return fail(
                    "invalid_duration",
                    &[("max", &MAX_DURATION_DAYS.to_string())],
                );
            }
        }
        "change_topic_category" => {
            let id = |name| i32::try_from(super::int(parameters, name)).ok();
            let topic: Option<i32> =
                sqlx::query_scalar("SELECT id FROM topics WHERE id = $1 AND deleted_at IS NULL")
                    .bind(id("topic_id"))
                    .fetch_optional(&mut *conn)
                    .await?;
            let first = match topic {
                Some(topic) => first_post(&mut *conn, topic, false).await?,
                None => None,
            };
            if first.is_none() {
                return fail("not_found", &[]);
            }
            let category: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1)")
                    .bind(id("category_id"))
                    .fetch_one(conn)
                    .await?;
            if !category {
                return fail("category_not_found", &[]);
            }
            if no_reason {
                return fail("no_reason", &[]);
            }
        }
        "create_tag" | "edit_tag" if !tagging => return fail("tagging_disabled", &[]),
        "create_tag" => {
            let name = given(parameters, "name").unwrap_or_default();
            let name = clean_tag(settings, &name)?;
            if crate::ruby::is_blank(&name) {
                return fail("no_name", &[]);
            }
            // Before the tag is looked for, which would give away a hidden
            // one: can_admin_tags?
            if !guardian.is_staff() {
                return fail("not_allowed", &[]);
            }
            if Tag::find_by_name(conn, &name).await?.is_some() {
                return fail("already_exists", &[("name", &name)]);
            }
            if no_reason {
                return fail("no_reason", &[]);
            }
        }
        "edit_tag" => {
            let name = given(parameters, "name").unwrap_or_default();
            // A hidden tag is not found, either.
            let seen = match Tag::find_by_name(&mut *conn, &name).await? {
                Some(tag) => tag.visible_to(conn, guardian, settings).await?,
                None => false,
            };
            if !seen {
                return fail("not_found", &[]);
            }
            let new_name = present(parameters, "new_name");
            if new_name.is_none() && given(parameters, "description").is_none() {
                return fail("nothing_to_edit", &[]);
            }
            if let Some(new_name) = new_name
                && crate::ruby::is_blank(&clean_tag(settings, &new_name)?)
            {
                return fail("invalid_new_name", &[("name", &new_name)]);
            }
            if no_reason {
                return fail("no_reason", &[]);
            }
        }
        _ => {}
    }
    Ok(None)
}

/// EditTag's `changed_fields`
fn edited_fields(settings: &SiteSettings, parameters: &Map<String, Value>) -> String {
    let mut fields = Vec::new();
    if let Some(name) = present(parameters, "new_name") {
        let name = clean_tag(settings, &name).unwrap_or_default();
        fields.push(format!("name \u{2192} {name}"));
    }
    if given(parameters, "description").is_some() {
        fields.push("description".to_string());
    }
    fields.join(", ")
}

/// One call: who it is for (`guardian`), and the bot it is done by.
struct Call<'a> {
    ctx: &'a Ctx<'a>,
    guardian: &'a Guardian,
    bot: i32,
    name: &'a str,
    parameters: &'a Map<String, Value>,
}

/// A topic, and whether the guardian sees it.
struct Seen {
    topic: TopicCtx,
    sees: bool,
}

impl Call<'_> {
    fn say(&self, key: &str) -> String {
        let key = format!("discourse_ai.ai_bot.{}.{key}", self.name);
        t(self.ctx.i18n, &key, &[])
    }

    fn fail(&self, key: &str) -> Value {
        error(&self.say(&format!("errors.{key}")))
    }

    fn success(&self) -> Value {
        json!({ "status": "success", "message": self.say("success") })
    }

    fn id(&self, name: &str) -> Option<i32> {
        i32::try_from(super::int(self.parameters, name)).ok()
    }

    fn text(&self, name: &str) -> &str {
        let text = self.parameters.get(name).and_then(Value::as_str);
        text.unwrap_or_default()
    }

    /// `reason`, None when blank.
    fn reason(&self, name: &str) -> Option<&str> {
        Some(self.text(name).trim()).filter(|r| !crate::ruby::is_blank(r))
    }

    fn truthy(&self, name: &str) -> bool {
        truthy(self.parameters, name)
    }

    async fn seen(
        &self,
        conn: &mut PgConnection,
        guardian: &Guardian,
        id: Option<i32>,
    ) -> Result<Option<Seen>, AppError> {
        let Some(id) = id else { return Ok(None) };
        let s = self.ctx.settings;
        let Some(topic) = TopicCtx::load(&mut *conn, s, guardian, id).await? else {
            return Ok(None);
        };
        let secure = guardian.secure_category_ids(&mut *conn, s).await?;
        let sees = guardian.can_see_topic(s, &topic, true, &secure)?;
        Ok(Some(Seen { topic, sees }))
    }

    /// `Topic.find_by(id: parameters[:topic_id])`
    async fn topic(&self, conn: &mut PgConnection) -> Result<Option<Seen>, AppError> {
        let seen = self.seen(conn, self.guardian, self.id("topic_id")).await?;
        Ok(seen.filter(|t| !t.topic.trashed()))
    }

    /// The bot's own guardian, for what Rails asks of who acts.
    async fn bot_guardian(&self, conn: &mut PgConnection) -> Result<Guardian, AppError> {
        let bot = SessionUser::load(&mut *conn, self.bot)
            .await?
            .ok_or(Unsupported("a tool run by a bot without its user"))?;
        Ok(Guardian::for_user(conn, &bot).await?)
    }

    /// `can_moderate_topic?`
    fn moderates(&self, guardian: &Guardian, seen: &Seen) -> Result<bool, AppError> {
        Ok(guardian.is_staff()
            || guardian
                .can_perform_action_available_to_group_moderators(self.ctx.settings, seen.sees)?)
    }

    /// `PostRevisor.new(post, topic).revise!(editor, fields)`: the errors
    /// when it is refused.
    async fn revise(
        &self,
        conn: &mut PgConnection,
        editor: &Guardian,
        post_id: i32,
        mut changes: Changes,
    ) -> Result<Result<(), Vec<String>>, AppError> {
        changes.no_raw_key = true;
        let done = Box::pin(revise_with(
            Db::Conn(conn),
            self.ctx,
            editor,
            post_id,
            changes,
        ))
        .await?;
        Ok(match done {
            Outcome::Revised => Ok(()),
            Outcome::Invalid(errors) => Err(errors),
            Outcome::EditConflict => Err(Vec::new()),
            Outcome::RateLimited(_) => {
                return Err(Unsupported("a bot's edit past the edit rate limit").into());
            }
        })
    }

    /// Tools::UnlistTopic
    async fn unlist_topic(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let Some(seen) = self.topic(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        if !(self.guardian.can_moderate(seen.sees) || self.moderates(self.guardian, &seen)?) {
            return Ok(self.fail("not_allowed"));
        }
        let Some(reason) = self.reason("reason") else {
            return Ok(self.fail("no_reason"));
        };
        let opts = StatusOpts {
            message: self.truthy("public_reason").then_some(reason),
            visibility_reason_id: Some(VISIBILITY_REASON_UNKNOWN),
            updater_only: true,
            ..StatusOpts::default()
        };
        let listed = !self.truthy("unlisted");
        topic_status::apply(
            conn,
            self.ctx,
            seen.topic.id,
            self.bot,
            Status::Visible,
            listed,
            &opts,
        )
        .await?;
        Ok(self.success())
    }

    /// Tools::ChangeTopicCategory, whose revision is by who allowed it
    /// (`attribute_to_approver?`), not the bot.
    async fn change_topic_category(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let Some(seen) = self.topic(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        let Some(first) = first_post(conn, seen.topic.id, false).await? else {
            return Ok(self.fail("not_found"));
        };
        let category: Option<i32> = sqlx::query_scalar("SELECT id FROM categories WHERE id = $1")
            .bind(self.id("category_id"))
            .fetch_optional(&mut *conn)
            .await?;
        let Some(category) = category else {
            return Ok(self.fail("category_not_found"));
        };
        let Some(reason) = self.reason("reason") else {
            return Ok(self.fail("no_reason"));
        };
        if !self.edits_topic(conn, &seen).await? {
            return Ok(self.fail("not_allowed"));
        }
        let changes = Changes {
            edit_reason: self
                .truthy("public_edit_reason")
                .then(|| reason.to_string()),
            topic: TopicFields {
                category_id: Some(category),
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(
            match self.revise(conn, self.guardian, first, changes).await? {
                Ok(()) => self.success(),
                Err(_) => self.fail("revision_failed"),
            },
        )
    }

    /// `can_edit_topic?`
    async fn edits_topic(&self, conn: &mut PgConnection, seen: &Seen) -> Result<bool, AppError> {
        let s = self.ctx.settings;
        let anywhere = self.guardian.can_create_post_anywhere(conn, s).await?;
        Ok(self
            .guardian
            .can_edit_topic(s, &seen.topic, seen.sees, anywhere)?)
    }

    /// Tools::ChangeTopicTags: the bot's revision, of tags whoever allowed
    /// it may use.
    async fn change_topic_tags(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let s = self.ctx.settings;
        let Some(seen) = self.topic(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        let edits = self.edits_topic(conn, &seen).await?;
        let anywhere = self
            .guardian
            .can_create_post_anywhere(&mut *conn, s)
            .await?;
        let posts = self.guardian.can_create_post(s, &seen.topic, anywhere)?;
        if !self.guardian.can_edit_tags(s, &seen.topic, edits, posts)? {
            return Ok(self.fail("not_allowed"));
        }
        let Some(reason) = self.reason("reason") else {
            return Ok(self.fail("no_reason"));
        };
        let mut tags: Vec<String> = Vec::new();
        if !self.truthy("replace") {
            tags = sqlx::query_scalar(
                "SELECT tags.name FROM tags JOIN topic_tags ON topic_tags.tag_id = tags.id \
                 WHERE topic_tags.topic_id = $1 ORDER BY topic_tags.id",
            )
            .bind(seen.topic.id)
            .fetch_all(&mut *conn)
            .await?;
        }
        let had = tags.clone();
        for tag in self
            .parameters
            .get("tags")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let tag = tag.as_str().unwrap_or_default().to_string();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        let Some(first) = first_post(conn, seen.topic.id, false).await? else {
            return Ok(self.fail("not_found"));
        };
        // tag_change_noop?: nothing to revise, which has no error to give.
        if !self.truthy("replace") && tags == had {
            return Ok(error(""));
        }
        let bot = self.bot_guardian(conn).await?;
        let changes = Changes {
            edit_reason: self
                .truthy("public_edit_reason")
                .then(|| reason.to_string()),
            topic: TopicFields {
                tags: Some(tags),
                guardian: Some(self.guardian.clone()),
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(match self.revise(conn, &bot, first, changes).await? {
            Ok(()) => self.success(),
            Err(errors) => error(&errors.join(", ")),
        })
    }

    /// `Post.find_by(id: parameters[:post_id])` with its topic, and
    /// whether the guardian sees the post.
    async fn post(&self, conn: &mut PgConnection) -> Result<Option<(PostCtx, Seen)>, AppError> {
        let row: Option<(i32, i32)> =
            sqlx::query_as("SELECT id, topic_id FROM posts WHERE id = $1 AND deleted_at IS NULL")
                .bind(self.id("post_id"))
                .fetch_optional(&mut *conn)
                .await?;
        let Some((id, topic_id)) = row else {
            return Ok(None);
        };
        let Some(post) = PostCtx::load(&mut *conn, id).await? else {
            return Ok(None);
        };
        let seen = self.seen(conn, self.guardian, Some(topic_id)).await?;
        Ok(seen.map(|seen| (post, seen)))
    }

    /// Tools::EditPost
    async fn edit_post(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let s = self.ctx.settings;
        let Some((post, seen)) = self.post(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        if seen.topic.trashed() {
            return Err(Unsupported("a bot editing a post of a deleted topic").into());
        }
        let anywhere = self
            .guardian
            .can_create_post_anywhere(&mut *conn, s)
            .await?;
        let posts = self.guardian.can_create_post(s, &seen.topic, anywhere)?;
        if !self
            .guardian
            .can_edit_post(s, &seen.topic, &post, seen.sees, posts)?
        {
            return Ok(self.fail("not_allowed"));
        }
        let present = |name| Some(self.text(name)).filter(|v| !crate::ruby::is_blank(v));
        let (raw, title) = (present("raw"), present("title"));
        if let Some(title) = title {
            let current: String = sqlx::query_scalar("SELECT title FROM topics WHERE id = $1")
                .bind(seen.topic.id)
                .fetch_one(&mut *conn)
                .await?;
            if title != current && !self.edits_topic(conn, &seen).await? {
                return Ok(self.fail("title_not_allowed"));
            }
        }
        if raw.is_none() && title.is_none() {
            return Ok(self.fail("nothing_to_edit"));
        }
        let Some(reason) = self.reason("edit_reason") else {
            return Ok(self.fail("no_reason"));
        };
        let bot = self.bot_guardian(conn).await?;
        let changes = Changes {
            raw: raw.map(str::to_string),
            edit_reason: self
                .truthy("public_edit_reason")
                .then(|| reason.to_string()),
            topic: TopicFields {
                title: title.map(str::to_string),
                ..Default::default()
            },
            ..Default::default()
        };
        Ok(match self.revise(conn, &bot, post.id, changes).await? {
            Ok(()) => self.success(),
            Err(_) => self.fail("revision_failed"),
        })
    }

    /// Tools::SetSlowMode, done and logged as whoever allowed it.
    async fn set_slow_mode(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let Some(seen) = self.topic(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        if !self.guardian.can_moderate(seen.sees) {
            return Ok(self.fail("not_allowed"));
        }
        if self.reason("reason").is_none() {
            return Ok(self.fail("no_reason"));
        }
        let enabled = super::int(self.parameters, "slow_mode_seconds") > 0;
        let mut until = None;
        let hours = self.parameters.get("duration_hours").and_then(scalar);
        if enabled && hours.is_some_and(|h| !crate::ruby::is_blank(&h)) {
            let hours = super::int(self.parameters, "duration_hours");
            let Some(hours) = chrono::Duration::try_hours(hours).filter(|_| hours > 0) else {
                return Ok(self.fail("invalid_duration"));
            };
            let at = crate::clock::now() + hours;
            until = Some(at.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        }
        // The groups asked for, once each whatever their case.
        let mut names: Vec<String> = Vec::new();
        let asked = match self.parameters.get("allowed_groups") {
            Some(Value::Array(names)) => names.iter().filter_map(scalar).collect(),
            Some(one) => scalar(one).into_iter().collect(),
            None => Vec::new(),
        };
        for name in asked {
            let name = name.trim();
            let name = name.strip_prefix('@').unwrap_or(name);
            let known = |n: &String| n.to_lowercase() == name.to_lowercase();
            if !name.is_empty() && !names.iter().any(known) {
                names.push(name.to_string());
            }
        }
        let invalid_groups = |names: &[String]| {
            let key = "discourse_ai.ai_bot.set_slow_mode.errors.invalid_groups";
            error(&t(self.ctx.i18n, key, &[("groups", &names.join(", "))]))
        };
        let mut allowed_group_ids = Vec::new();
        if enabled && !names.is_empty() {
            let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
            let visible = crate::groups::visible_groups_scope(self.guardian, "g", false, false);
            let found: Vec<(String, i32)> = sqlx::query_as(&format!(
                "SELECT LOWER(g.name), g.id FROM groups g WHERE LOWER(g.name) = ANY($1) AND {visible}"
            ))
            .bind(&lower)
            .fetch_all(&mut *conn)
            .await?;
            let missing: Vec<String> = names
                .iter()
                .filter(|n| !found.iter().any(|(name, _)| *name == n.to_lowercase()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                return Ok(invalid_groups(&missing));
            }
            allowed_group_ids = found.into_iter().map(|(_, id)| id).collect();
        }
        let seconds = self.parameters.get("slow_mode_seconds").and_then(scalar);
        let params = topic_slow_mode::Params {
            seconds: seconds.as_deref(),
            enabled_until: until.as_deref(),
            allowed_group_ids,
            notice: Some(self.text("notice")),
        };
        use topic_slow_mode::Outcome;
        let id = seen.topic.id;
        Ok(
            match topic_slow_mode::set(conn, self.ctx, self.guardian, id, &params).await? {
                Outcome::Set { .. } => self.success(),
                // to_sentence, of the two a blank `seconds` has at most.
                Outcome::Invalid(errors) => error(&errors.join(" and ")),
                Outcome::NotFound => self.fail("not_found"),
                Outcome::Forbidden | Outcome::HiddenRules => self.fail("not_allowed"),
                Outcome::UnknownGroups => invalid_groups(&names),
                Outcome::InvalidTime => self.fail("failed"),
            },
        )
    }

    async fn invalid(&self, conn: &mut PgConnection) -> Result<Option<Value>, AppError> {
        let (s, i18n) = (self.ctx.settings, self.ctx.i18n);
        validation_error(conn, s, i18n, self.guardian, self.name, self.parameters).await
    }

    /// What a tag tool that succeeded says.
    fn tagged(&self, name: &str) -> Value {
        let key = format!("discourse_ai.ai_bot.{}.success", self.name);
        let message = t(self.ctx.i18n, &key, &[("name", name)]);
        json!({ "status": "success", "tag_name": name, "message": message })
    }

    /// Who the staff log names.
    fn actor(&self) -> Result<i32, AppError> {
        Ok(self
            .guardian
            .user_id()
            .ok_or(Unsupported("a tool run for no one"))?)
    }

    /// Tools::CreateTag, done by whoever allowed it.
    async fn create_tag(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        if let Some(invalid) = self.invalid(conn).await? {
            return Ok(invalid);
        }
        let ctx = self.ctx;
        let name = given(self.parameters, "name").unwrap_or_default();
        let name = clean_tag(ctx.settings, &name)?;
        let description = present(self.parameters, "description");
        let mut errors = tag_name_errors(&mut *conn, ctx.i18n, &name).await?;
        errors.extend(tag_writes::description_errors(
            ctx.i18n,
            description.as_deref(),
        ));
        if !errors.is_empty() {
            return Ok(error(&crate::plugins::ai::deletion::to_sentence(&errors)));
        }
        let described = description.as_deref().map(|d| (ctx.host, d));
        let Some(tag) = create_tag_with(&mut *conn, ctx.settings, &name, described).await? else {
            return Err(Unsupported("a valid tag that was not created").into());
        };
        tag_writes::log_custom(&mut *conn, self.actor()?, "created_tag", Some(&name), "").await?;
        enqueue_tag_created(conn, std::slice::from_ref(&tag)).await?;
        Ok(self.tagged(&name))
    }

    /// Tools::EditTag, likewise.
    async fn edit_tag(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        if let Some(invalid) = self.invalid(conn).await? {
            return Ok(invalid);
        }
        let ctx = self.ctx;
        let name = given(self.parameters, "name").unwrap_or_default();
        let Some(tag) = Tag::find_by_name(&mut *conn, &name).await? else {
            return Ok(self.fail("not_found"));
        };
        if !tag
            .editable_by(&mut *conn, self.guardian, ctx.settings)
            .await?
        {
            return Ok(self.fail("not_allowed"));
        }
        let new_name = match present(self.parameters, "new_name") {
            Some(name) => Some(clean_tag(ctx.settings, &name)?),
            None => None,
        };
        let changes = tag_writes::TagChanges {
            name: new_name.clone(),
            slug: None,
            description: given(self.parameters, "description")
                .map(|d| Some(d).filter(|d| !crate::ruby::is_blank(d))),
        };
        let payloads = crate::web_hooks::Payloads {
            settings: ctx.settings,
            i18n: ctx.i18n,
            config: ctx.config,
        };
        let saved = tag_writes::save(&mut *conn, &payloads, ctx.host, tag.id, &changes).await?;
        let renamed_from = match saved {
            tag_writes::Saved::Invalid(errors) => {
                return Ok(error(&crate::plugins::ai::deletion::to_sentence(&errors)));
            }
            tag_writes::Saved::Saved { renamed_from } => renamed_from,
        };
        let name = new_name.unwrap_or(tag.name);
        if let Some(from) = renamed_from {
            let (from, to) = (Some(from.as_str()), Some(name.as_str()));
            let actor = self.actor()?;
            crate::staff_action_logs::log_custom(conn, actor, "renamed_tag", &[], from, to).await?;
        }
        Ok(self.tagged(&name))
    }

    /// Tools::SuspendUser and Tools::SilenceUser, done by whoever
    /// approved it.
    async fn penalize(
        &self,
        conn: &mut PgConnection,
        reviewable_id: Option<i64>,
    ) -> Result<Value, AppError> {
        if let Some(invalid) = self.invalid(conn).await? {
            return Ok(invalid);
        }
        let (Some((user_id, username)), Some(days)) = (
            named_user(conn, self.parameters).await?,
            duration_days(self.parameters),
        ) else {
            return Ok(self.fail("not_found"));
        };
        if !penalties::can_penalize(conn, self.guardian, user_id).await? {
            return Ok(self.fail("not_allowed"));
        }
        let until = crate::clock::now() + chrono::Duration::days(days);
        let until = until.to_rfc3339();
        let penalty = Penalty {
            reason: self.reason("reason"),
            message: self.parameters.get("message").and_then(Value::as_str),
            until: Some(&until),
            reviewable_id,
            ..Penalty::default()
        };
        let (db, ctx, guardian) = (Db::Conn(conn), self.ctx, self.guardian);
        let done = if self.name == "suspend_user" {
            Box::pin(penalties::suspend(db, ctx, guardian, user_id, &penalty)).await?
        } else {
            Box::pin(penalties::silence(db, ctx, guardian, user_id, &penalty)).await?
        };
        use penalties::Outcome;
        Ok(match done {
            Outcome::Done(_) => {
                let key = format!("discourse_ai.ai_bot.{}.success", self.name);
                let message = t(self.ctx.i18n, &key, &[("username", &username)]);
                json!({ "status": "success", "message": message })
            }
            // Only the reason can be at fault, so there is one to say.
            Outcome::Invalid(errors) => error(&errors.join(" and ")),
            Outcome::Conflict(already) => error(&already),
            Outcome::NotFound | Outcome::Forbidden => self.fail("failed"),
        })
    }

    /// Tools::MovePosts: the bot's move, with the permission of whoever
    /// allowed it. Where a move raises InvalidParameters, for posts or a
    /// kind of topic that can't be moved so, it is said to have failed.
    async fn move_posts(&self, conn: &mut PgConnection) -> Result<Ran, AppError> {
        let s = self.ctx.settings;
        let fail = |key: &str| Ok(Ran::Answered(self.fail(key)));
        let Some(seen) = self.topic(conn).await? else {
            return fail("not_found");
        };
        let id = seen.topic.id;
        if !post_mover::can_move_posts(&mut *conn, s, self.guardian, id).await? {
            return fail("not_allowed");
        }
        if self.reason("reason").is_none() {
            return fail("no_reason");
        }
        let post_ids: Vec<i32> = match self.parameters.get("post_ids") {
            Some(Value::Array(ids)) => ids
                .iter()
                .filter_map(scalar)
                .filter_map(|id| i32::try_from(crate::ruby::to_i(&id)).ok())
                .collect(),
            _ => Vec::new(),
        };
        if post_ids.is_empty() {
            return fail("no_posts");
        }
        let destination = self.parameters.get("destination_topic_id").and_then(scalar);
        let destination = destination.filter(|d| !crate::ruby::is_blank(d));
        let title = Some(self.text("new_title")).filter(|t| !crate::ruby::is_blank(t));
        if destination.is_none() && title.is_none() {
            return fail("no_destination");
        }
        let category = self.parameters.get("category_id").and_then(scalar);
        let category_id = match category.filter(|c| !crate::ruby::is_blank(c)) {
            Some(_) if destination.is_none() => match self.id("category_id") {
                // ensure_can_create_topic_on_category!
                Some(category_id)
                    if can_create_topic_on_category(&mut *conn, s, self.guardian, category_id)
                        .await? =>
                {
                    Some(category_id)
                }
                _ => return Ok(Ran::Forbidden),
            },
            _ => None,
        };
        let args = MoveArgs {
            post_ids,
            title: title.filter(|_| destination.is_none()).map(str::to_string),
            // An id past any topic's is of none.
            destination_topic_id: destination
                .map(|_| self.id("destination_topic_id").unwrap_or_default()),
            category_id,
            ..Default::default()
        };
        let bot = self.bot_guardian(conn).await?;
        let moved = Box::pin(post_mover::move_posts(
            Db::Conn(conn),
            self.ctx,
            self.guardian,
            &bot,
            id,
            &args,
        ))
        .await?;
        Ok(match moved {
            Moved::Done(topic_id) => {
                let mut done = self.success();
                done["destination_topic_id"] = json!(topic_id);
                Ran::Answered(done)
            }
            Moved::Forbidden => Ran::Forbidden,
            Moved::Invalid(errors) => Ran::Invalid(errors),
            Moved::RateLimited(refused) => Ran::RateLimited(refused),
            Moved::Nothing | Moved::InvalidParameters(_) => Ran::Answered(self.fail("move_failed")),
        })
    }

    /// Tools::LockPost, refused when PostLocker refuses the bot, which must
    /// be staff itself.
    async fn lock_post(&self, conn: &mut PgConnection) -> Result<Ran, AppError> {
        let s = self.ctx.settings;
        let Some((post, seen)) = self.post(conn).await? else {
            return Ok(Ran::Answered(self.fail("not_found")));
        };
        if !(self.guardian.is_staff() && self.guardian.can_see_post(s, &post, seen.sees)?) {
            return Ok(Ran::Answered(self.fail("not_allowed")));
        }
        if self.reason("reason").is_none() {
            return Ok(Ran::Answered(self.fail("no_reason")));
        }
        let bot = self.bot_guardian(conn).await?;
        let sees = match self.seen(conn, &bot, Some(seen.topic.id)).await? {
            Some(seen) => bot.can_see_post(s, &post, seen.sees)?,
            None => false,
        };
        if !(bot.is_staff() && sees) {
            return Ok(Ran::Forbidden);
        }
        let locked = self.truthy("locked");
        crate::posts::admin::set_locked(conn, self.ctx, post.id, self.bot, locked).await?;
        Ok(Ran::Answered(self.success()))
    }

    /// Tools::DeleteTopic. PostDestroyer does nothing for a bot that may
    /// not moderate the topic (nor for any but staff restoring one, as no
    /// one else sees it), and Rails still answers success, so the approval
    /// is spent on nothing. Here it is refused, and stays pending.
    async fn delete_topic(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let s = self.ctx.settings;
        let id = self.id("topic_id");
        let Some(seen) = self.seen(conn, self.guardian, id).await? else {
            return Ok(self.fail("not_found"));
        };
        let delete = self.truthy("deleted");
        let allowed = if delete {
            self.guardian.can_delete_topic(s, &seen.topic)?
        } else {
            let secure = self.guardian.secure_category_ids(&mut *conn, s).await?;
            self.guardian
                .can_recover_topic(&mut *conn, s, &seen.topic, &secure)
                .await?
        };
        if !allowed {
            return Ok(self.fail("not_allowed"));
        }
        let Some(reason) = self.reason("reason") else {
            return Ok(self.fail("no_reason"));
        };
        let Some(first) = first_post(conn, seen.topic.id, true).await? else {
            return Ok(self.fail("not_found"));
        };
        let bot = self.bot_guardian(conn).await?;
        let Some(by_bot) = self.seen(conn, &bot, id).await? else {
            return Ok(self.fail("not_found"));
        };
        let moderates = self.moderates(&bot, &by_bot)? || bot.can_delete_all_posts_and_topics(s)?;
        let at_once = delete && s.get("delete_removed_posts_after")?.to_i() < 1;
        if !moderates && !at_once {
            return Ok(self.fail("not_allowed"));
        }
        if delete {
            let prepared =
                post_destroyer::prepare(&mut *conn, self.ctx, &bot, first, by_bot.sees).await?;
            let request = post_destroyer::Request {
                context: Some(reason),
                reviewable_id: None,
                deferred: None,
            };
            post_destroyer::destroy_prepared(conn, self.ctx, &bot, &prepared, &request).await?;
        } else {
            let trashed: bool =
                sqlx::query_scalar("SELECT deleted_at IS NOT NULL FROM posts WHERE id = $1")
                    .bind(first)
                    .fetch_one(&mut *conn)
                    .await?;
            if !trashed {
                return Err(
                    Unsupported("a bot restoring a topic whose first post isn't deleted").into(),
                );
            }
            post_destroyer::staff_recover_topic_in(conn, self.ctx, self.bot, first, Some(reason))
                .await?;
        }
        Ok(self.success())
    }

    /// Tools::SetTopicTimer
    async fn set_topic_timer(&self, conn: &mut PgConnection) -> Result<Value, AppError> {
        let Some(seen) = self.topic(conn).await? else {
            return Ok(self.fail("not_found"));
        };
        if !self.moderates(self.guardian, &seen)? {
            return Ok(self.fail("not_allowed"));
        }
        if self.reason("reason").is_none() {
            return Ok(self.fail("no_reason"));
        }
        let status_type = match self.text("timer_type") {
            "close" => types::CLOSE,
            "open" => types::OPEN,
            "delete" => types::DELETE,
            "silent_close" => types::SILENT_CLOSE,
            "bump" => types::BUMP,
            _ => return Ok(self.fail("invalid_timer_type")),
        };
        let when = match self.parameters.get("duration_hours") {
            None | Some(Value::Null) => When::Blank,
            Some(Value::Number(n)) => When::Hours(n.as_f64().unwrap_or_default()),
            Some(Value::String(text)) => When::Text(text),
            Some(_) => return Err(Unsupported("a timer's duration that isn't a number").into()),
        };
        let opts = SetOptions {
            by_user: Some(self.bot),
            ..Default::default()
        };
        let set =
            set_or_create_timer(conn, self.ctx, seen.topic.id, status_type, when, &opts).await?;
        match set {
            SetOutcome::Nothing | SetOutcome::Saved { .. } => Ok(self.success()),
            SetOutcome::Invalid(message) => Ok(error(&message)),
            SetOutcome::InvalidParameters => {
                Err(Unsupported("a bot's timer set for a time that has passed").into())
            }
        }
    }
}

/// The topic's first post, deleted ones only `with_deleted`.
async fn first_post(
    conn: &mut PgConnection,
    topic_id: i32,
    with_deleted: bool,
) -> Result<Option<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM posts WHERE topic_id = $1 AND post_number = 1 \
           AND ($2 OR deleted_at IS NULL)",
    )
    .bind(topic_id)
    .bind(with_deleted)
    .fetch_optional(conn)
    .await
}

/// The name of the tool of a class, when it is ported.
pub fn name_of(class: &str) -> Option<&'static str> {
    let (name, _) = PORTED.iter().find(|(_, of)| *of == class)?;
    Some(name)
}

/// The parameters a tool's description has.
fn described(name: &str) -> &'static [&'static str] {
    match name {
        "close_topic" => &["topic_id", "closed"],
        "unlist_topic" => &["topic_id", "unlisted"],
        "change_topic_category" => &["topic_id", "category_id"],
        "change_topic_tags" => &["topic_id", "tags"],
        "edit_post" => &["post_id"],
        "lock_post" => &["post_id", "locked"],
        "delete_topic" => &["topic_id", "deleted"],
        "set_slow_mode" => &["topic_id", "slow_mode_seconds"],
        "move_posts" => &["topic_id", "post_ids"],
        "create_tag" => &["name"],
        "edit_tag" => &["name", "fields"],
        "suspend_user" | "silence_user" => &["username", "duration_days"],
        "set_topic_timer" => &["topic_id", "timer_type", "duration_hours"],
        _ => &[],
    }
}
