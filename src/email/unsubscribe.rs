//! EmailController's unsubscribe flow: UnsubscribeKey, the strategies
//! (EmailControllerHelper::{Base,Unknown,UserOption,Digest,Topic}
//! EmailUnsubscriber, and the plugins' `register_email_unsubscribe_option`)
//! and the views email/unsubscribe.html.erb and email/unsubscribed.html.erb.
//!
//! The page asks two yes/no questions: stop this type of email (ticked),
//! or stop all of them. A topic key offers to stop watching (or mute) the
//! topic, its category and its watched tags instead of the type.
//!
//! The views are written out by hand with Erubi's trimming: a line holding
//! only a `<% %>` statement leaves nothing, everything else is kept as is.

use sqlx::PgConnection;

use crate::category_badge::html_escape;
use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::posting::{notification_levels, notification_reasons};
use crate::session::current::SessionUser;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// `UnsubscribeKey`'s types (plugins add theirs).
pub const DIGEST_TYPE: &str = "digest";
pub const TOPIC_TYPE: &str = "topic";
pub const ALL_TYPE: &str = "all";
/// chat's `register_email_unsubscribe_option("chat_summary", ...)`
pub const CHAT_SUMMARY_TYPE: &str = "chat_summary";
/// discourse-assign's `register_email_unsubscribe_option("assignment", ...)`
pub const ASSIGNMENT_TYPE: &str = "assignment";

/// `UnsubscribeKey.create_key_for(user, type, post:)`: a random key
/// (`SecureRandom.hex(32)`), the post and its topic for a topic key.
pub async fn create_key_for(
    conn: &mut PgConnection,
    user_id: i32,
    key_type: &str,
    post: Option<(i32, i32)>,
) -> Result<String, AppError> {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let (topic_id, post_id) = match post {
        Some((topic_id, post_id)) if key_type == TOPIC_TYPE => (Some(topic_id), Some(post_id)),
        _ => (None, None),
    };
    sqlx::query(
        "INSERT INTO unsubscribe_keys (key, user_id, unsubscribe_key_type, topic_id, post_id, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, clock_timestamp(), clock_timestamp())",
    )
    .bind(&key)
    .bind(user_id)
    .bind(key_type)
    .bind(topic_id)
    .bind(post_id)
    .execute(&mut *conn)
    .await?;
    Ok(key)
}

/// `UnsubscribeKey.create_url_for(user, type, post:)`: a new key's page
/// under `Discourse.base_url` (which carries the subfolder).
pub async fn create_url_for(
    conn: &mut PgConnection,
    base_url: &str,
    user_id: i32,
    key_type: &str,
    post: Option<(i32, i32)>,
) -> Result<String, AppError> {
    let key = create_key_for(conn, user_id, key_type, post).await?;
    Ok(format!("{base_url}/email/unsubscribe/{key}"))
}

/// An unsubscribe key row.
#[derive(sqlx::FromRow)]
pub struct Key {
    pub user_id: i32,
    pub unsubscribe_key_type: Option<String>,
    pub topic_id: Option<i32>,
    pub post_id: Option<i32>,
}

pub async fn find_key(conn: &mut PgConnection, key: &str) -> Result<Option<Key>, AppError> {
    Ok(sqlx::query_as(
        "SELECT user_id, unsubscribe_key_type, topic_id, post_id FROM unsubscribe_keys WHERE key = $1",
    )
    .bind(key)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The key's owner and the user options the flow reads.
#[derive(sqlx::FromRow)]
pub struct Owner {
    pub id: i32,
    pub email: Option<String>,
    pub mailing_list_mode: bool,
    pub email_digests: Option<bool>,
    pub email_level: i32,
    pub email_messages_level: i32,
}

pub async fn owner(conn: &mut PgConnection, user_id: i32) -> Result<Option<Owner>, AppError> {
    Ok(sqlx::query_as(
        "SELECT u.id, \
           (SELECT email FROM user_emails e WHERE e.user_id = u.id AND e.primary) AS email, \
           o.mailing_list_mode, o.email_digests, o.email_level, o.email_messages_level \
         FROM users u JOIN user_options o ON o.user_id = u.id WHERE u.id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// A plugin's `register_email_unsubscribe_option(type, user_option)`: its
/// email type and the user option (an enum whose `never` is 0) that turns
/// those emails off.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PluginOption {
    pub key_type: &'static str,
    pub column: &'static str,
}

/// `DiscoursePluginRegistry.email_unsubscribe_options`: those of the
/// enabled plugins (a filtered register), in load order.
pub fn plugin_options(settings: &SiteSettings) -> Result<Vec<PluginOption>, AppError> {
    let mut options = Vec::new();
    if crate::plugins::chat::enabled(settings)? {
        options.push(PluginOption {
            key_type: CHAT_SUMMARY_TYPE,
            column: "chat_email_frequency",
        });
    }
    if crate::plugins::assign::enabled(settings)? {
        options.push(PluginOption {
            key_type: ASSIGNMENT_TYPE,
            column: "email_level_when_assigned",
        });
    }
    if crate::plugins::policy::enabled(settings)? {
        options.push(PluginOption {
            key_type: crate::plugins::policy::email::EMAIL_TYPE,
            column: "policy_email_frequency",
        });
    }
    Ok(options)
}

/// The strategy a key's type picks (`get_unsubscribe_strategy_for`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Strategy {
    /// BaseEmailUnsubscriber, for `all` keys.
    Base,
    /// UnknownEmailUnsubscriber: a type nothing registers (a disabled
    /// plugin's among them), the base page without One-Click's changes.
    Unknown,
    /// DigestEmailUnsubscriber, a UserOptionUnsubscriber on email_digests.
    Digest,
    Topic,
    /// UserOptionUnsubscriber for an enabled plugin's option.
    Plugin(PluginOption),
}

pub fn strategy_for(key: &Key, settings: &SiteSettings) -> Result<Strategy, AppError> {
    Ok(match key.unsubscribe_key_type.as_deref() {
        Some(DIGEST_TYPE) => Strategy::Digest,
        Some(TOPIC_TYPE) => Strategy::Topic,
        Some(ALL_TYPE) => Strategy::Base,
        Some(other) => plugin_options(settings)?
            .into_iter()
            .find(|o| o.key_type == other)
            .map_or(Strategy::Unknown, Strategy::Plugin),
        None => Strategy::Unknown,
    })
}

/// A topic as the views link it.
#[derive(sqlx::FromRow)]
pub struct KeyTopic {
    pub id: i32,
    pub title: String,
    pub slug: Option<String>,
    pub category_id: Option<i32>,
    pub archetype: String,
}

impl KeyTopic {
    pub fn private_message(&self) -> bool {
        self.archetype == "private_message"
    }
}

const TOPIC_COLUMNS: &str = "t.id, t.title, t.slug, t.category_id, t.archetype";

/// `associated_topic`: the key's topic, else its post's (Trashable's
/// default scope leaves deleted ones out).
pub async fn associated_topic(
    conn: &mut PgConnection,
    key: &Key,
) -> Result<Option<KeyTopic>, AppError> {
    if let Some(id) = key.topic_id {
        let topic = sqlx::query_as(&format!(
            "SELECT {TOPIC_COLUMNS} FROM topics t WHERE t.id = $1 AND t.deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        if topic.is_some() {
            return Ok(topic);
        }
    }
    let Some(post_id) = key.post_id else {
        return Ok(None);
    };
    Ok(sqlx::query_as(&format!(
        "SELECT {TOPIC_COLUMNS} FROM posts p JOIN topics t ON t.id = p.topic_id \
         WHERE p.id = $1 AND p.deleted_at IS NULL AND t.deleted_at IS NULL"
    ))
    .bind(post_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// TopicEmailUnsubscriber#topic: the associated topic, else the key's
/// topic even when deleted.
async fn key_topic(conn: &mut PgConnection, key: &Key) -> Result<Option<KeyTopic>, AppError> {
    if let Some(topic) = associated_topic(conn, key).await? {
        return Ok(Some(topic));
    }
    let Some(id) = key.topic_id else {
        return Ok(None);
    };
    Ok(sqlx::query_as(&format!(
        "SELECT {TOPIC_COLUMNS} FROM topics t WHERE t.id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// What TopicEmailUnsubscriber asks of the owner's subscriptions to the
/// key's topic (`topic&.id` and friends: none without a topic).
struct TopicWatch {
    /// `watching_topic?`: `TopicUser.watching(topic_id)`, a level of
    /// watching or more (a missing level counts as regular).
    watching_topic: bool,
    /// `watching_category?`: watching or watching first post.
    watching_category: bool,
    /// `watched_tags`: the owner's tag users watching (or watching the
    /// first post of) the topic's tags.
    watched_tag_ids: Vec<i32>,
    /// `mailing_list_email?`: mailing list mode (as UserOption reads it),
    /// unless the topic is a message.
    mailing_list_email: bool,
}

async fn topic_watch(
    conn: &mut PgConnection,
    owner_id: i32,
    mailing_list_mode: bool,
    topic: Option<&KeyTopic>,
) -> Result<TopicWatch, AppError> {
    let mailing_list_email = mailing_list_mode && !topic.is_some_and(KeyTopic::private_message);
    let Some(topic) = topic else {
        return Ok(TopicWatch {
            watching_topic: false,
            watching_category: false,
            watched_tag_ids: Vec::new(),
            mailing_list_email,
        });
    };
    let (watching_topic, watching_category): (bool, bool) = sqlx::query_as(
        "SELECT \
           EXISTS (SELECT 1 FROM topic_users WHERE topic_id = $2 AND user_id = $1 \
                     AND COALESCE(notification_level, 1) >= 3), \
           EXISTS (SELECT 1 FROM category_users WHERE user_id = $1 AND category_id = $3 \
                     AND notification_level IN (3, 4))",
    )
    .bind(owner_id)
    .bind(topic.id)
    .bind(topic.category_id)
    .fetch_one(&mut *conn)
    .await?;
    let watched_tag_ids: Vec<i32> = sqlx::query_scalar(
        "SELECT tag_id FROM tag_users WHERE user_id = $1 AND notification_level IN (3, 4) \
           AND tag_id IN (SELECT tag_id FROM topic_tags WHERE topic_id = $2)",
    )
    .bind(owner_id)
    .bind(topic.id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(TopicWatch {
        watching_topic,
        watching_category,
        watched_tag_ids,
        mailing_list_email,
    })
}

/// `UserOption#mailing_list_mode`: false while the site disables it.
fn mailing_list_mode(settings: &SiteSettings, owner: &Owner) -> Result<bool, AppError> {
    Ok(owner.mailing_list_mode && !settings.get("disable_mailing_list_mode")?.truthy())
}

/// `UserOption#unsubscribed_from_all?`: nothing on, every enabled
/// plugin's option at never (an unset one is not).
async fn unsubscribed_from_all(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    owner: &Owner,
) -> Result<bool, AppError> {
    // email_level never is 2.
    if mailing_list_mode(settings, owner)?
        || owner.email_digests == Some(true)
        || owner.email_level != 2
        || owner.email_messages_level != 2
    {
        return Ok(false);
    }
    let options = plugin_options(settings)?;
    if options.is_empty() {
        return Ok(true);
    }
    let all_never = options
        .iter()
        .map(|o| format!("COALESCE({} = 0, FALSE)", o.column))
        .collect::<Vec<_>>()
        .join(" AND ");
    Ok(sqlx::query_scalar(&format!(
        "SELECT {all_never} FROM user_options WHERE user_id = $1"
    ))
    .bind(owner.id)
    .fetch_one(&mut *conn)
    .await?)
}

/// What the page's form shows, as the strategy's
/// `prepare_unsubscribe_options` sets it.
pub struct Options {
    pub key_type: String,
    pub email: String,
    pub mailing_list_mode: bool,
    pub unsubscribed_from_all: bool,
    /// A topic key's topic, when the owner may see it.
    pub topic: Option<KeyTopic>,
    pub unwatch_topic: bool,
    pub watching_category: bool,
    /// The topic's tags the owner watches and sees, by name.
    pub watched_tag_names: Vec<String>,
    /// UserOptionUnsubscriber's `unsubscribe.types.<type>`.
    pub unsubscribe_type_label: Option<String>,
}

fn translated(i18n: &I18n, key: &str) -> Result<String, AppError> {
    Ok(i18n
        .t(key)
        .ok_or(Unsupported("a missing unsubscribe translation"))?
        .to_string())
}

fn translated_with(i18n: &I18n, key: &str, args: &[(&str, &str)]) -> Result<String, AppError> {
    Ok(i18n
        .t_with(key, args)
        .ok_or(Unsupported("a missing unsubscribe translation"))?)
}

/// The key owner's guardian (`key_owner.guardian`).
async fn owner_guardian(conn: &mut PgConnection, owner_id: i32) -> Result<Guardian, AppError> {
    let session = SessionUser::load(&mut *conn, owner_id)
        .await?
        .ok_or(Unsupported(
            "an unsubscribe key whose owner cannot be loaded",
        ))?;
    Ok(Guardian::for_user(&mut *conn, &session).await?)
}

/// `prepare_unsubscribe_options` of the key's strategy.
pub async fn prepare(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    key: &Key,
    owner: &Owner,
) -> Result<Options, AppError> {
    let strategy = strategy_for(key, settings)?;
    let mailing_list_mode = mailing_list_mode(settings, owner)?;
    let mut options = Options {
        key_type: key.unsubscribe_key_type.clone().unwrap_or_default(),
        email: owner.email.clone().unwrap_or_default(),
        mailing_list_mode,
        unsubscribed_from_all: unsubscribed_from_all(conn, settings, owner).await?,
        topic: None,
        unwatch_topic: false,
        watching_category: false,
        watched_tag_names: Vec::new(),
        unsubscribe_type_label: None,
    };
    match strategy {
        Strategy::Base | Strategy::Unknown => {}
        Strategy::Digest | Strategy::Plugin(_) => {
            options.unsubscribe_type_label = Some(translated(
                i18n,
                &format!("unsubscribe.types.{}", options.key_type),
            )?);
        }
        Strategy::Topic => {
            let Some(topic) = key_topic(conn, key).await? else {
                return Ok(options);
            };
            let guardian = owner_guardian(conn, owner.id).await?;
            let visible =
                match crate::topics::guardian::TopicCtx::load(conn, settings, &guardian, topic.id)
                    .await?
                {
                    Some(ctx) => {
                        let secure = guardian.secure_category_ids(conn, settings).await?;
                        guardian.can_see_topic(settings, &ctx, true, &secure)?
                    }
                    None => false,
                };
            if !visible {
                return Ok(options);
            }
            let watch = topic_watch(conn, owner.id, mailing_list_mode, Some(&topic)).await?;
            options.unwatch_topic = watch.watching_topic && !watch.mailing_list_email;
            options.watching_category = watch.watching_category;
            // topic.visible_tags(guardian) the owner watches, by name.
            let tags: Vec<crate::tags::Tag> = sqlx::query_as(
                "SELECT tags.id, tags.name, tags.slug, tags.description, tags.description_cooked, \
                        tags.public_topic_count, tags.staff_topic_count, tags.pm_topic_count, \
                        tags.target_tag_id \
                 FROM tags JOIN topic_tags ON topic_tags.tag_id = tags.id \
                 WHERE topic_tags.topic_id = $1 AND tags.id = ANY($2)",
            )
            .bind(topic.id)
            .bind(&watch.watched_tag_ids)
            .fetch_all(&mut *conn)
            .await?;
            let mut names = Vec::new();
            for tag in tags {
                if tag.visible_to(&mut *conn, &guardian).await? {
                    names.push(tag.name);
                }
            }
            names.sort();
            options.watched_tag_names = names;
            options.topic = Some(topic);
        }
    }
    Ok(options)
}

/// `render_topic_title(topic)`: a link to the topic with its title's emoji
/// as unicode.
pub fn render_topic_title(
    base_path: &str,
    emojis: &crate::emojis::Emojis,
    topic: &KeyTopic,
) -> String {
    format!(
        "<a href=\"{}\">{}</a>",
        html_escape(&format!(
            "{base_path}/t/{}/{}",
            topic.slug.as_deref().unwrap_or(""),
            topic.id
        )),
        html_escape(&emojis.gsub_to_unicode(&topic.title))
    )
}

/// `check_box_tag(name, value = "1", checked = false)`
fn check_box(name: &str, checked: bool) -> String {
    format!(
        "<input type=\"checkbox\" name=\"{name}\" id=\"{name}\" value=\"1\"{} />",
        if checked { " checked=\"checked\"" } else { "" }
    )
}

/// `submit_tag(text, class: "btn btn-primary")`
fn submit(text: &str) -> String {
    let text = html_escape(text);
    format!(
        "<input type=\"submit\" name=\"commit\" value=\"{text}\" class=\"btn btn-primary\" data-disable-with=\"{text}\" />"
    )
}

/// The token form_tag adds (`token_tag`), empty when forgery protection
/// is off.
fn token_tag(csrf: Option<&str>) -> String {
    csrf.map(|t| {
        format!(
            "<input type=\"hidden\" name=\"authenticity_token\" value=\"{}\" />",
            html_escape(t)
        )
    })
    .unwrap_or_default()
}

/// A `simple-page__checkbox` label: the check box and its text (HTML),
/// at the view's indent.
fn checkbox_label(indent: &str, check_box: &str, text: &str) -> String {
    format!(
        "{indent}<label class=\"simple-page__checkbox checkbox-label\">\n\
         {indent}  {check_box}\n\
         {indent}  <span>{text}</span>\n\
         {indent}</label>\n"
    )
}

/// What email/unsubscribe.html.erb shows.
pub enum Page<'a> {
    NotFound,
    UserNotFound,
    /// Logged in as someone else: the log out form (its action the current
    /// user's session, the return url this page).
    DifferentUser {
        username_lower: &'a str,
        return_url: &'a str,
    },
    Form(&'a Options),
}

/// email/unsubscribe.html.erb; a form's `</form>` lands where its `<%- end %>`
/// line was, before the next line.
pub fn render_unsubscribe(
    settings: &SiteSettings,
    i18n: &I18n,
    urls: &crate::url::Urls<'_>,
    key: &str,
    page: &Page<'_>,
    csrf: Option<&str>,
    category_badge: &str,
) -> Result<String, AppError> {
    let base_path = urls.config.globals.relative_url_root();
    let mut out = String::from("<div class=\"container unsubscribe simple-page\">\n");
    let options = match page {
        Page::NotFound => {
            out.push_str(&format!(
                "    <p>{}</p>\n",
                html_escape(&translated(i18n, "unsubscribe.not_found_description")?)
            ));
            None
        }
        Page::UserNotFound => {
            out.push_str(&format!(
                "    <p>{}</p>\n",
                html_escape(&translated(i18n, "unsubscribe.user_not_found_description")?)
            ));
            None
        }
        Page::DifferentUser {
            username_lower,
            return_url,
        } => {
            out.push_str(&format!(
                "    <p>{}</p>\n",
                translated(i18n, "unsubscribe.different_user_description")?
            ));
            out.push_str(&format!(
                "    <form action=\"{}\" accept-charset=\"UTF-8\" method=\"post\">\
                 <input type=\"hidden\" name=\"_method\" value=\"delete\" />{}\n",
                html_escape(&format!("{base_path}/session/{username_lower}")),
                token_tag(csrf)
            ));
            out.push_str(&format!(
                "      <input type=\"hidden\" name=\"return_url\" id=\"return_url\" value=\"{}\" />\n",
                html_escape(return_url)
            ));
            out.push_str(&format!(
                "      <div class=\"simple-page__actions\">\n        {}\n      </div>\n</form>",
                submit(&translated(i18n, "unsubscribe.log_out")?)
            ));
            None
        }
        Page::Form(options) => Some(*options),
    };
    let Some(o) = options else {
        out.push_str("</div>\n");
        return Ok(out);
    };
    out.push_str(&format!(
        "    <h1>{}</h1>\n\n",
        html_escape(&translated_with(
            i18n,
            "unsubscribe.title",
            &[("email", &o.email)]
        )?)
    ));
    out.push_str(&format!(
        "    <form action=\"{}\" accept-charset=\"UTF-8\" method=\"post\">{}\n",
        html_escape(&format!("{base_path}/email/unsubscribe/{key}")),
        token_tag(csrf)
    ));
    if o.topic.is_some() || o.unsubscribe_type_label.is_some() || o.mailing_list_mode {
        out.push_str("        <div class=\"simple-page__options\">\n");
        if let Some(topic) = &o.topic {
            let kind = if topic.private_message() {
                "message"
            } else {
                "topic"
            };
            let link = render_topic_title(base_path, settings.emojis(), topic);
            let (name, text) = if o.unwatch_topic {
                ("unwatch_topic", format!("unsubscribe.stop_watching_{kind}"))
            } else {
                ("mute_topic", format!("unsubscribe.mute_{kind}"))
            };
            out.push('\n');
            out.push_str(&checkbox_label(
                "              ",
                &check_box(name, true),
                &translated_with(i18n, &text, &[("link", &link)])?,
            ));
            out.push('\n');
            if o.watching_category {
                out.push_str(&checkbox_label(
                    "              ",
                    &check_box("unwatch_category", false),
                    &translated_with(
                        i18n,
                        "unsubscribe.unwatch_category",
                        &[("category", category_badge)],
                    )?,
                ));
            }
            out.push('\n');
            if !o.watched_tag_names.is_empty() {
                let text = i18n
                    .t_count(
                        "unsubscribe.unwatch_tags",
                        o.watched_tag_names.len() as i64,
                        &[("tags", &o.watched_tag_names.join(", "))],
                    )
                    .ok_or(Unsupported("a missing unsubscribe translation"))?;
                out.push_str(&checkbox_label(
                    "              ",
                    &check_box("unwatch_tags", false),
                    &html_escape(&text),
                ));
            }
        }
        out.push('\n');
        if let Some(label) = &o.unsubscribe_type_label {
            out.push_str(&checkbox_label(
                "            ",
                &check_box("unsubscribe_type", true),
                &html_escape(label),
            ));
        }
        out.push('\n');
        if o.mailing_list_mode {
            out.push_str(&checkbox_label(
                "            ",
                &check_box("disable_mailing_list", false),
                &html_escape(&translated(i18n, "unsubscribe.mailing_list_mode")?),
            ));
        }
        out.push_str("        </div>\n");
    }
    // server_plugin_outlet "unsubscribe_options": no bundled plugin draws
    // into it since the plugins register their user options instead.
    out.push_str("\n      \n\n");
    if !o.unsubscribed_from_all {
        out.push_str(&checkbox_label(
            "        ",
            &check_box("unsubscribe_all", o.key_type == ALL_TYPE),
            &html_escape(&translated_with(
                i18n,
                "unsubscribe.all",
                &[("sitename", &settings.get("title")?.to_s())],
            )?),
        ));
    }
    out.push_str(&format!(
        "\n      <p>{}</p>\n",
        translated_with(
            i18n,
            "unsubscribe.fewer_emails",
            &[("url", &format!("{base_path}/my/preferences/emails"))]
        )?
    ));
    out.push_str(&format!(
        "\n      <div class=\"simple-page__actions\">\n        {}\n      </div>\n</form></div>\n",
        submit(&translated(i18n, "unsubscribe.unsubscribe")?)
    ));
    Ok(out)
}

/// email/unsubscribed.html.erb; `topic` the topic when anyone may see
/// it, `topic_id` whether one was named.
pub fn render_unsubscribed(
    i18n: &I18n,
    settings: &SiteSettings,
    base_path: &str,
    email: &str,
    topic: Option<&KeyTopic>,
    topic_id: bool,
) -> Result<String, AppError> {
    let mut out = String::from("<div class=\"container unsubscribe simple-page\">\n");
    out.push_str(&format!(
        "  <h1>{}</h1>\n",
        html_escape(&translated(i18n, "unsubscribed.title")?)
    ));
    out.push_str(&format!(
        "  <p>{}</p>\n\n",
        translated_with(
            i18n,
            "unsubscribed.description",
            &[
                ("email", email),
                ("url", &format!("{base_path}/my/preferences/emails"))
            ]
        )?
    ));
    if let Some(topic) = topic {
        out.push_str(&format!(
            "    <p>{}</p>\n",
            translated_with(
                i18n,
                "unsubscribed.topic_description",
                &[(
                    "link",
                    &render_topic_title(base_path, settings.emojis(), topic)
                )]
            )?
        ));
    } else if topic_id {
        out.push_str(&format!(
            "    <p>{}</p>\n",
            html_escape(&translated(i18n, "unsubscribed.private_topic_description")?)
        ));
    }
    out.push_str("</div>\n");
    Ok(out)
}

/// A param as Ruby tests it: present and neither nil nor false.
fn given(params: &serde_json::Map<String, serde_json::Value>, name: &str) -> bool {
    !matches!(
        params.get(name),
        None | Some(serde_json::Value::Null) | Some(serde_json::Value::Bool(false))
    )
}

/// The strategy's `one_click_params`, merged over the request's when the
/// mail app's List-Unsubscribe button posts (it can't ask): only what the
/// email was about stops.
pub async fn one_click_params(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    key: &Key,
    owner: &Owner,
) -> Result<serde_json::Map<String, serde_json::Value>, AppError> {
    use serde_json::json;
    let mut params = serde_json::Map::new();
    match strategy_for(key, settings)? {
        Strategy::Base => {
            params.insert("unsubscribe_all".into(), json!(true));
        }
        Strategy::Unknown => {}
        Strategy::Digest | Strategy::Plugin(_) => {
            params.insert("unsubscribe_type".into(), json!(true));
        }
        Strategy::Topic => {
            let topic = key_topic(conn, key).await?;
            let watch = topic_watch(
                conn,
                owner.id,
                mailing_list_mode(settings, owner)?,
                topic.as_ref(),
            )
            .await?;
            params.insert("unwatch_topic".into(), json!(watch.watching_topic));
            params.insert(
                "mute_topic".into(),
                json!(!watch.watching_topic && !watch.mailing_list_email),
            );
            params.insert("unwatch_category".into(), json!(watch.watching_category));
            params.insert(
                "unwatch_tags".into(),
                json!(!watch.watched_tag_ids.is_empty()),
            );
            params.insert(
                "disable_mailing_list".into(),
                json!(watch.mailing_list_email),
            );
        }
    }
    Ok(params)
}

/// `UserOption#unsubscribe_from_all!`: digests, notifications, messages,
/// mailing list mode and every enabled plugin's option off
/// (update_columns: no callbacks).
async fn unsubscribe_from_all(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    owner_id: i32,
) -> Result<(), AppError> {
    let plugins: String = plugin_options(settings)?
        .iter()
        .map(|o| format!(", {} = 0", o.column))
        .collect();
    sqlx::query(&format!(
        "UPDATE user_options SET email_digests = false, email_level = 2, \
         email_messages_level = 2, mailing_list_mode = false{plugins} WHERE user_id = $1"
    ))
    .bind(owner_id)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The strategy's `unsubscribe(params)`, after One-Click's params are
/// merged: whether any preference changed. The option writes are
/// update_columns (no callbacks, no updated_at); a topic's level goes
/// through TopicUser.change.
pub async fn unsubscribe(
    bus: &pg_bus::Bus,
    conn: &mut PgConnection,
    key: &Key,
    owner_id: i32,
    params: &serde_json::Map<String, serde_json::Value>,
    settings: &SiteSettings,
) -> Result<bool, AppError> {
    let strategy = strategy_for(key, settings)?;
    let mut updated = false;
    // BaseEmailUnsubscriber
    if given(params, "disable_mailing_list") {
        sqlx::query("UPDATE user_options SET mailing_list_mode = false WHERE user_id = $1")
            .bind(owner_id)
            .execute(&mut *conn)
            .await?;
        updated = true;
    }
    if given(params, "unsubscribe_all") {
        unsubscribe_from_all(conn, settings, owner_id).await?;
        updated = true;
    }
    match strategy {
        Strategy::Base | Strategy::Unknown => {}
        Strategy::Digest | Strategy::Plugin(_) => {
            // UserOptionUnsubscriber#unsubscribed_options
            if given(params, "unsubscribe_type") {
                let set = match strategy {
                    Strategy::Plugin(option) => format!("{} = 0", option.column),
                    _ => "email_digests = false".to_string(),
                };
                sqlx::query(&format!("UPDATE user_options SET {set} WHERE user_id = $1"))
                    .bind(owner_id)
                    .execute(&mut *conn)
                    .await?;
                updated = true;
            }
        }
        Strategy::Topic => {
            let Some(topic) = key_topic(conn, key).await? else {
                return Ok(updated);
            };
            let mute = given(params, "mute_topic");
            if mute || given(params, "unwatch_topic") {
                let level = if mute {
                    notification_levels::MUTED
                } else {
                    notification_levels::TRACKING
                };
                crate::posting::change_topic_user(
                    bus,
                    conn,
                    owner_id,
                    topic.id,
                    &[crate::posting::TopicUserAttr::NotificationLevel(
                        level,
                        notification_reasons::USER_CHANGED,
                    )],
                )
                .await?;
                updated = true;
            }
            if given(params, "unwatch_category")
                && let Some(category_id) = topic.category_id
            {
                // joins(:topic): the topics' default scope applies.
                sqlx::query(
                    "UPDATE topic_users tu SET notification_level = 2 FROM topics t \
                     WHERE t.id = tu.topic_id AND t.deleted_at IS NULL AND tu.user_id = $1 \
                       AND tu.notification_level = 3 AND t.category_id = $2",
                )
                .bind(owner_id)
                .bind(category_id)
                .execute(&mut *conn)
                .await?;
                sqlx::query(
                    "DELETE FROM category_users WHERE user_id = $1 AND category_id = $2 \
                     AND notification_level IN (3, 4)",
                )
                .bind(owner_id)
                .bind(category_id)
                .execute(&mut *conn)
                .await?;
                updated = true;
            }
            if given(params, "unwatch_tags") {
                // watched_tags.destroy_all, then TagUser.auto_watch(user_id:).
                sqlx::query(
                    "DELETE FROM tag_users WHERE user_id = $1 AND notification_level IN (3, 4) \
                       AND tag_id IN (SELECT tag_id FROM topic_tags WHERE topic_id = $2)",
                )
                .bind(owner_id)
                .bind(topic.id)
                .execute(&mut *conn)
                .await?;
                crate::tagging::auto_watch(&mut *conn, None, &[owner_id]).await?;
                updated = true;
            }
        }
    }
    Ok(updated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_new_page_strings_are_vendored() {
        let i18n = I18n::vendored().unwrap();
        for key in [
            "unsubscribe.types.digest",
            "unsubscribe.types.chat_summary",
            "unsubscribe.types.assignment",
            "unsubscribe.types.policy_email",
            "unsubscribe.stop_watching_message",
            "unsubscribe.mute_message",
            "unsubscribe.fewer_emails",
        ] {
            assert!(i18n.t(key).is_some(), "{key}");
        }
        assert_eq!(
            i18n.t_count("unsubscribe.unwatch_tags", 2, &[("tags", "a, b")])
                .as_deref(),
            Some("Stop watching these tags: a, b")
        );
    }
}
