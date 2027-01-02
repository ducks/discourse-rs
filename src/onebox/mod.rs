//! Oneboxes of the site's own pages (lib/oneboxer.rb's `local_onebox`,
//! lib/inline_oneboxer.rb's local topics) and CookedPostProcessor's
//! `post_process_oneboxes` (lib/cooked_processor_mixin.rb), which puts
//! them into a post's cooked HTML.
//!
//! What `Discourse.route_for` recognizes is ported for the controllers
//! with a local onebox (topics, users, uploads, category lists) and the
//! site's other pages, which onebox as a plain link. Other sites'
//! oneboxes are fetched from the network (FinalDestination, the onebox
//! engines, external.rs) where their engine is ported; the others are
//! refused, as are own-site paths no route here knows (Rails would fetch
//! the page) and chat's local oneboxes.

pub mod api_engines;
pub mod embed;
pub mod embed_engines;
pub mod engines;
pub mod entities;
pub mod external;
pub mod fetch;
pub mod generic;
pub mod github;
pub mod html_doc;
pub mod matcher;
pub mod preview;
pub mod ruby_time;
pub mod uri;
pub mod xml;

use std::sync::LazyLock;

use markup5ever_rcdom::{Handle, NodeData, RcDom};
use regex::Regex;
use sqlx::PgConnection;

use crate::guardian::Guardian;
use crate::pretty_text::cleanup::{
    all_elements, attr, element_name, fragment_root, has_class, new_text, parse, set_attr,
};
use crate::site_settings::SiteSettings;
use crate::url::Urls;
use crate::{AppError, Unsupported};

const TOPIC_TEMPLATE: &str =
    include_str!("../../vendor/discourse/lib/onebox/templates/discourse_topic_onebox.mustache");
const USER_TEMPLATE: &str =
    include_str!("../../vendor/discourse/lib/onebox/templates/discourse_user_onebox.mustache");
const CATEGORY_TEMPLATE: &str =
    include_str!("../../vendor/discourse/lib/onebox/templates/discourse_category_onebox.mustache");

/// `Oneboxer::AUDIO_REGEX` and `VIDEO_REGEX`, on the path's extension.
const AUDIO: [&str; 11] = [
    "mp3", "oga", "ogg", "opus", "wav", "m4a", "m4b", "m4p", "m4r", "aac", "flac",
];
const VIDEO: [&str; 9] = [
    "mov", "mp4", "webm", "m4v", "3gp", "ogv", "avi", "mpeg", "ogv",
];

/// `Oneboxer::HTML5_BLOCK_ELEMENTS`
const BLOCK_ELEMENTS: [&str; 37] = [
    "address",
    "article",
    "aside",
    "blockquote",
    "canvas",
    "center",
    "dd",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "li",
    "main",
    "nav",
    "noscript",
    "ol",
    "output",
    "p",
    "pre",
    "section",
    "table",
    "tfoot",
    "ul",
    "video",
];

/// What `Discourse.route_for` gives for one of the site's URLs: the
/// controller and the parameters a local onebox reads.
#[derive(Debug, PartialEq)]
pub enum Route {
    /// topics#show (and the other topics actions a GET reaches):
    /// `route[:id] || route[:topic_id]`, `route[:post_number]`.
    Topic {
        id: String,
        post_number: Option<String>,
    },
    /// The users controller: `route[:username]`.
    User { username: String },
    /// The uploads controller.
    Upload,
    /// A list of a category: `route[:category_slug_path_with_id]`.
    Category { slug_path_with_id: String },
    /// discourse-ai's shared conversations: `route[:share_key]`.
    SharedAiConversation { share_key: String },
    /// A page whose controller has no local onebox.
    Other,
}

static USERNAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[%\w.\-]+$").unwrap());

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The top-level paths of pages with no local onebox handler.
const OTHER_PAGES: [&str; 27] = [
    "",
    "latest",
    "new",
    "unread",
    "top",
    "hot",
    "categories",
    "tags",
    "tag",
    "about",
    "faq",
    "guidelines",
    "tos",
    "privacy",
    "badges",
    "g",
    "groups",
    "search",
    "review",
    "admin",
    "login",
    "signup",
    "filter",
    "posted",
    "bookmarks",
    "read",
    "my",
];

/// `Rails.application.routes.recognize_path` for a GET of `path`, for the
/// routes a onebox can tell apart; None for a path no route here knows.
pub fn recognize(path: &str) -> Option<Route> {
    let path = path.strip_suffix('/').unwrap_or(path);
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    match segments.as_slice() {
        ["t", rest @ ..] => recognize_topic(rest),
        ["u" | "users", name, rest @ ..] => {
            // users_email#index, list#private_messages_tag and the feeds
            // are other controllers.
            let other = matches!(rest, ["preferences", "email"])
                || matches!(rest, ["messages", "tags", ..])
                || rest.last().is_some_and(|r| r.ends_with(".rss"));
            if other || !USERNAME.is_match(name) {
                Some(Route::Other)
            } else {
                Some(Route::User {
                    username: name.to_string(),
                })
            }
        }
        ["uploads" | "secure-uploads", ..] => Some(Route::Upload),
        ["c", rest @ ..] if !rest.is_empty() => Some(recognize_category(rest)),
        [
            "discourse-ai",
            "ai-bot",
            "shared-ai-conversations",
            share_key,
        ] => Some(Route::SharedAiConversation {
            share_key: share_key.to_string(),
        }),
        [first, ..] if OTHER_PAGES.contains(first) => Some(Route::Other),
        _ => None,
    }
}

fn recognize_topic(rest: &[&str]) -> Option<Route> {
    let topic = |id: &str, post_number: Option<&str>| Route::Topic {
        id: id.to_string(),
        post_number: post_number.map(str::to_string),
    };
    Some(match rest {
        // t/:id
        [id] => topic(id, None),
        ["id_for" | "external_id", _] => topic("", None),
        [id, n] if digits(id) && digits(n) => topic(id, Some(n)),
        [
            id,
            "summary" | "last" | "wordpress" | "posts" | "post_ids" | "excerpts",
        ] if digits(id) => topic(id, None),
        [_, id] if digits(id) => topic(id, None),
        [_, id, n] if digits(id) && digits(n) => topic(id, Some(n)),
        [_, id, "print" | "summary" | "last" | "wordpress"] if digits(id) => topic(id, None),
        _ => return None,
    })
}

fn recognize_category(rest: &[&str]) -> Route {
    let mut parts: Vec<&str> = rest.to_vec();
    // categories#find_by_slug, categories#index
    if parts.last() == Some(&"find_by_slug")
        || parts.contains(&"edit")
        || parts.last() == Some(&"subcategories")
    {
        return Route::Other;
    }
    // The scope's list routes: /l/:filter, /none(/l/:filter), /all.
    if parts.len() >= 2 && parts[parts.len() - 2] == "l" {
        parts.truncate(parts.len() - 2);
    }
    if matches!(parts.last(), Some(&"none") | Some(&"all")) {
        parts.pop();
    }
    Route::Category {
        slug_path_with_id: parts.join("/"),
    }
}

/// `Discourse.route_for(url)`: the route of a URL on this site (no host,
/// or the site's host under its base path), None for another site's.
fn route_for(url: &str, hostname: &str, base_path: &str) -> Result<Option<Route>, Unsupported> {
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..end];
            let host = authority.rsplit('@').next().unwrap_or(authority);
            let host = host.split(':').next().unwrap_or(host);
            (Some(host.to_lowercase()), &rest[end..])
        }
        None if url.starts_with("//") => return Err(Unsupported("protocol-relative onebox URLs")),
        None => (None, url),
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    if let Some(host) = &host
        && (host != hostname || !path.starts_with(base_path))
    {
        return Ok(None);
    }
    let path = &path[base_path.len().min(path.len())..];
    match recognize(path) {
        Some(Route::Other) if path.starts_with("/chat") => {
            Err(Unsupported("oneboxes of chat channels and messages"))
        }
        Some(route) => Ok(Some(route)),
        // A relative path no route knows: route_for gives nil and the
        // callers treat it as a URL without a host.
        None if host.is_none() => Ok(None),
        // Rails would fetch the page as another site's.
        None => Err(Unsupported(
            "oneboxing a page of the site no route recognizes",
        )),
    }
}

/// `Onebox::Helpers.normalize_url_for_output`
pub(crate) fn normalize_url_for_output(url: &str) -> String {
    let url = url
        .replace(' ', "%20")
        .replace('\'', "&apos;")
        .replace('"', "&quot;");
    let url: String = url
        .chars()
        .filter(|c| {
            // Ruby's \w is ASCII; marks (\p{M}) stay.
            c.is_ascii_alphanumeric()
                || *c == '_'
                || "-`.~:/?#[]@!$&'()*+,;=%’".contains(*c)
                || unicode_normalization::char::is_combining_mark(*c)
        })
        .collect();
    // Addressable finds a host after a scheme or in a protocol-relative URL.
    let has_host = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .or_else(|| url.strip_prefix("//"))
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'));
    if has_host { url } else { String::new() }
}

/// What `Oneboxer.onebox` is asked with during post processing.
pub struct Opts {
    /// The post's last editor (`user_id:`).
    pub editor_id: Option<i32>,
    /// The post's author, for its inline oneboxes.
    pub author_id: Option<i32>,
    /// The topic's category.
    pub category_id: Option<i32>,
    /// The topic being written in (`topic_id:`), which post processing
    /// doesn't pass; the composer's previews do.
    pub topic_id: Option<i32>,
    /// `Post#unvalidated_media_limit`: how much embedded media the post may
    /// have before a link that only turns out to be media once resolved
    /// stays a link. None for no limit.
    pub media_limit: Option<i64>,
}

/// The site the oneboxes are made for.
pub struct Site<'a> {
    pub settings: &'a SiteSettings,
    pub i18n: &'a crate::i18n::I18n,
    pub urls: Urls<'a>,
    pub base_path: &'a str,
    /// For cooking a same-topic quote (previews only).
    pub host: Option<&'a crate::pretty_text::Host>,
}

fn escape(s: &str) -> String {
    crate::discourse_diff::escape_html(s)
}

/// A template value: a blank one is nil to the template, as Rails passes
/// nil for what isn't there.
fn text(s: impl Into<String>) -> serde_json::Value {
    let s = s.into();
    if s.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(s)
    }
}

fn context(pairs: Vec<(&str, serde_json::Value)>) -> serde_json::Value {
    serde_json::Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `PrettyText.avatar_img(template, size)`: the size's pixels, the URL at
/// the avatar size twice as large (as the server renders for 2x).
pub(crate) fn avatar_img(
    settings: &SiteSettings,
    template: &str,
    size: &str,
) -> Result<String, AppError> {
    let px: i64 = match size {
        "tiny" | "small" => 24,
        "medium" | "large" => 48,
        "extra_large" => 96,
        "huge" => 144,
        _ => return Err(Unsupported("an avatar size the onebox templates don't use").into()),
    };
    let sizes: Vec<i64> = settings
        .get("avatar_sizes")?
        .to_s()
        .split('|')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    let raw = sizes
        .iter()
        .copied()
        .filter(|s| *s >= px * 2)
        .min()
        .or_else(|| sizes.iter().copied().max())
        .unwrap_or(px * 2);
    Ok(format!(
        "<img alt='' width='{px}' height='{px}' src='{}' class='avatar'>",
        escape(&template.replace("{size}", &raw.to_string()))
    ))
}

/// `Sanitize.fragment(value).strip`: the text, tags gone (block ones
/// leave a space), escaped.
fn sanitize_text(html: &str) -> String {
    let dom = parse(html);
    let mut out = String::new();
    fn walk(node: &Handle, out: &mut String) {
        match &node.data {
            NodeData::Text { contents } => out.push_str(&escape(&contents.borrow())),
            NodeData::Element { name, .. } => {
                let block = BLOCK_ELEMENTS.contains(&&*name.local) || &*name.local == "br";
                if block {
                    out.push(' ');
                }
                for child in node.children.borrow().iter() {
                    walk(child, out);
                }
                if block {
                    out.push(' ');
                }
            }
            _ => {}
        }
    }
    for child in fragment_root(&dom).children.borrow().iter() {
        walk(child, &mut out);
    }
    out.trim().to_string()
}

/// `Guardian#can_see_category?`
pub(crate) async fn can_see_category(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    category_id: i32,
) -> Result<bool, crate::guardian::GuardianError> {
    let restricted: Option<bool> =
        sqlx::query_scalar("SELECT read_restricted FROM categories WHERE id = $1")
            .bind(category_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(restricted) = restricted else {
        return Ok(false);
    };
    if guardian.is_admin()
        && !settings
            .get("suppress_secured_categories_from_admin")?
            .truthy()
    {
        return Ok(true);
    }
    if !restricted {
        return Ok(true);
    }
    Ok(guardian
        .secure_category_ids(&mut *conn, settings)
        .await?
        .contains(&category_id))
}

pub(crate) async fn guardian_for(
    conn: &mut PgConnection,
    user_id: Option<i32>,
) -> Result<Guardian, AppError> {
    let Some(id) = user_id else {
        return Ok(Guardian::anonymous());
    };
    match crate::session::current::SessionUser::load(&mut *conn, id).await? {
        Some(user) => Ok(Guardian::for_user(&mut *conn, &user).await?),
        None => Ok(Guardian::anonymous()),
    }
}

/// `Guardian#can_see_topic?(topic)`
pub(crate) async fn can_see_topic(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    topic_id: i32,
) -> Result<bool, AppError> {
    let Some(topic) =
        crate::topic_guardian::TopicCtx::load(&mut *conn, settings, guardian, topic_id).await?
    else {
        return Ok(false);
    };
    let secure = guardian.secure_category_ids(&mut *conn, settings).await?;
    Ok(guardian.can_see_topic(settings, &topic, true, &secure)?)
}

#[derive(sqlx::FromRow)]
struct TopicRow {
    id: i32,
    title: String,
    category_id: Option<i32>,
    archetype: String,
    highest_post_number: i32,
}

/// `Oneboxer.local_topic`: the topic when it may be shown, a message
/// never.
async fn local_topic(
    conn: &mut PgConnection,
    site: &Site<'_>,
    id: &str,
    viewer_id: Option<i32>,
    category_id: Option<i32>,
    current_topic_id: Option<i32>,
) -> Result<Option<TopicRow>, AppError> {
    let s = site.settings;
    let mut current_category = None;
    if let Some(viewer) = viewer_id {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE id = $1)")
            .bind(viewer)
            .fetch_one(&mut *conn)
            .await?;
        // The topic being written in must be one the viewer sees.
        if exists && let Some(current) = current_topic_id {
            let found: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NULL)",
            )
            .bind(current)
            .fetch_one(&mut *conn)
            .await?;
            if found {
                let guardian = guardian_for(conn, Some(viewer)).await?;
                if !can_see_topic(conn, s, &guardian, current).await? {
                    return Ok(None);
                }
            }
        }
        if exists && let Some(category) = category_id {
            let found: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1)")
                    .bind(category)
                    .fetch_one(&mut *conn)
                    .await?;
            if found {
                let guardian = guardian_for(conn, Some(viewer)).await?;
                if !can_see_category(conn, s, &guardian, category).await? {
                    return Ok(None);
                }
                current_category = Some(category);
            }
        }
    }
    // Topic.find_by(id:): the id cast to an integer.
    let id = crate::ruby::to_i(id);
    let Ok(id) = i32::try_from(id) else {
        return Ok(None);
    };
    let topic: Option<TopicRow> = sqlx::query_as(
        "SELECT id, title, category_id, archetype, highest_post_number FROM topics \
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(topic) = topic else {
        return Ok(None);
    };
    if topic.archetype == "private_message" {
        return Ok(None);
    }
    let guardian = if current_category.is_some() && current_category == topic.category_id {
        guardian_for(conn, viewer_id).await?
    } else {
        Guardian::anonymous()
    };
    if !can_see_topic(conn, s, &guardian, topic.id).await? {
        return Ok(None);
    }
    Ok(Some(topic))
}

/// `Oneboxer.local_topic_html`, post processing's way (no topic of its
/// own, so never the same-topic quote).
async fn local_topic_html(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    id: &str,
    post_number: Option<&str>,
    opts: &Opts,
) -> Result<Option<String>, AppError> {
    let Some(topic) = local_topic(
        conn,
        site,
        id,
        opts.editor_id,
        opts.category_id,
        opts.topic_id,
    )
    .await?
    else {
        return Ok(None);
    };
    if site.settings.get("content_localization_enabled")?.truthy() {
        return Err(Unsupported("localized topic oneboxes").into());
    }
    let post_number = post_number.map_or(0, crate::ruby::to_i);
    #[derive(sqlx::FromRow)]
    struct PostRow {
        post_number: i32,
        cooked: String,
        hidden: bool,
        post_type: i32,
        user_id: Option<i32>,
    }
    let post: Option<PostRow> = if post_number > 1 {
        sqlx::query_as(
            "SELECT post_number, cooked, hidden, post_type, user_id FROM posts \
             WHERE topic_id = $1 AND post_number = $2 AND deleted_at IS NULL ORDER BY id LIMIT 1",
        )
        .bind(topic.id)
        .bind(post_number as i32)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        sqlx::query_as(
            "SELECT post_number, cooked, hidden, post_type, user_id FROM posts \
             WHERE topic_id = $1 AND deleted_at IS NULL ORDER BY sort_order, post_number LIMIT 1",
        )
        .bind(topic.id)
        .fetch_optional(&mut *conn)
        .await?
    };
    let Some(post) = post.filter(|p| !p.hidden && [1, 2].contains(&p.post_type)) else {
        return Ok(None);
    };
    let s = site.settings;
    let excerpt = crate::excerpt::excerpt(
        &post.cooked,
        s.get("post_onebox_maxlength")?.to_i().max(0) as usize,
        &crate::excerpt::Options {
            keep_svg: true,
            ..Default::default()
        },
        crate::excerpt::Plugins::from_settings(s)?,
    );
    // post.user.avatar_template_url: absolute, without the scheme.
    let user: Option<(i32, String, Option<i32>)> =
        sqlx::query_as("SELECT id, username, uploaded_avatar_id FROM users WHERE id = $1")
            .bind(post.user_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some((user_id, username, uploaded_avatar_id)) = user else {
        return Err(Unsupported("a topic onebox of a post without its user").into());
    };
    // A later post of the topic being written in: a quote of it.
    if post_number > 1 && opts.topic_id == Some(topic.id) {
        static NEWLINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\r\n]+").unwrap());
        let excerpt = NEWLINES
            .replace_all(&excerpt, " ")
            .replace("[/quote]", "[quote]");
        let quote = format!(
            "[quote=\"{username}, topic:{}, post:{}\"]\n{excerpt}\n[/quote]",
            topic.id, post.post_number
        );
        let host = site
            .host
            .ok_or(Unsupported("a same-topic quote onebox outside a preview"))?;
        let cooked = crate::pretty_text::cook(host, &quote, &Default::default()).await?;
        return Ok(Some(cooked));
    }
    let template =
        crate::avatar::avatar_template(&site.urls, user_id, &username, uploaded_avatar_id, None)?;
    let absolute = site.urls.absolute(&template)?;
    let schemaless = absolute
        .strip_prefix("http:")
        .or_else(|| absolute.strip_prefix("https:"))
        .unwrap_or(&absolute);
    let category_html = match topic.category_id {
        Some(id) => crate::category_badge::html_for(conn, s, site.base_path, id).await?,
        None => String::new(),
    };
    let unescape = |t: &str| -> Result<String, AppError> {
        Ok(crate::topic_list_view::unescape_emoji(
            t,
            s.emojis(),
            site.base_path,
        ))
    };
    Ok(Some(crate::mustache::render(
        TOPIC_TEMPLATE,
        &context(vec![
            ("topic_id", text(topic.id.to_string())),
            ("post_number", text(post.post_number.to_string())),
            ("avatar", text(avatar_img(s, schemaless, "tiny")?)),
            ("original_url", text(url.to_string())),
            ("title", text(unescape(&escape(&topic.title))?)),
            ("category_html", text(category_html)),
            ("quote", text(unescape(&excerpt)?)),
        ]),
    )))
}

/// `Oneboxer.local_user_html`
async fn local_user_html(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    username: &str,
    opts: &Opts,
) -> Result<Option<String>, AppError> {
    let s = site.settings;
    let Some(user) = crate::users::User::find_any(&mut *conn, username).await? else {
        return Ok(None);
    };
    if s.get("allow_users_to_hide_profile")?.truthy() && user.hide_profile.unwrap_or(false) {
        return Ok(None);
    }
    let viewer = guardian_for(conn, opts.editor_id).await?;
    if !user.visible_to(s, &viewer)? {
        return Ok(None);
    }
    let name = if s.get("enable_names")?.truthy() {
        user.name.clone().unwrap_or_default()
    } else {
        String::new()
    };
    let template = crate::avatar::avatar_template(
        &site.urls,
        user.id,
        &user.username,
        user.uploaded_avatar_id,
        None,
    )?;
    // UserProfile#bio_excerpt(230)
    let bio = match user.bio_cooked.as_deref().filter(|b| !b.trim().is_empty()) {
        Some(cooked) => {
            let excerpt = crate::excerpt::excerpt(
                cooked,
                230,
                &Default::default(),
                crate::excerpt::Plugins::from_settings(s)?,
            );
            excerpt.strip_suffix("<br>").unwrap_or(&excerpt).to_string()
        }
        None => String::new(),
    };
    let location = user
        .location
        .as_deref()
        .filter(|l| !l.trim().is_empty())
        .map(sanitize_text)
        .unwrap_or_default();
    let website = user.website.clone().unwrap_or_default();
    let website_name = crate::users::website_name(&website).unwrap_or_default();
    let joined = site
        .i18n
        .t_with(
            "onebox.discourse.user_joined_community",
            &[("date", &user.created_at.format("%B %-d, %Y").to_string())],
        )
        .unwrap_or_default();
    Ok(Some(crate::mustache::render(
        USER_TEMPLATE,
        &context(vec![
            ("user_id", text(user.id.to_string())),
            ("username", text(user.username.clone())),
            ("avatar", text(avatar_img(s, &template, "huge")?)),
            ("name", text(name)),
            ("bio", text(bio)),
            ("location", text(location)),
            ("joined", text(joined)),
            ("website", text(website)),
            ("website_name", text(website_name)),
            ("original_url", text(url.to_string())),
        ]),
    )))
}

#[derive(sqlx::FromRow)]
struct CategoryRow {
    id: i32,
    name: String,
    color: String,
    slug: String,
    parent_category_id: Option<i32>,
    description: Option<String>,
    uploaded_logo_id: Option<i32>,
}

const CATEGORY_COLUMNS: &str =
    "id, name, color, slug, parent_category_id, description, uploaded_logo_id";

/// `Category#url`
async fn category_url(
    conn: &mut PgConnection,
    base_path: &str,
    category: &CategoryRow,
) -> Result<String, AppError> {
    let mut slugs = vec![slug_for(category)];
    let mut parent = category.parent_category_id;
    while let Some(id) = parent {
        let row: Option<CategoryRow> = sqlx::query_as(&format!(
            "SELECT {CATEGORY_COLUMNS} FROM categories WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else { break };
        slugs.insert(0, slug_for(&row));
        parent = row.parent_category_id;
    }
    Ok(format!("{base_path}/c/{}/{}", slugs.join("/"), category.id))
}

/// `Category#slug_for_url`
fn slug_for(category: &CategoryRow) -> String {
    if category.slug.is_empty() {
        format!("{}-category", category.id)
    } else {
        category.slug.clone()
    }
}

/// `Oneboxer.local_category_html`
async fn local_category_html(
    conn: &mut PgConnection,
    site: &Site<'_>,
    slug_path_with_id: &str,
) -> Result<Option<String>, AppError> {
    // Category.find_by_slug_path_with_id
    let mut slugs: Vec<&str> = slug_path_with_id.split('/').collect();
    let category: Option<CategoryRow> = if slugs.last().is_some_and(|s| digits(s)) {
        let id = crate::ruby::to_i(slugs.pop().unwrap_or_default());
        sqlx::query_as(&format!(
            "SELECT {CATEGORY_COLUMNS} FROM categories WHERE id = $1"
        ))
        .bind(id as i32)
        .fetch_optional(&mut *conn)
        .await?
    } else {
        // find_by_slug_path: each slug a child of the one before.
        let mut found: Option<CategoryRow> = None;
        for slug in slugs.iter().take(3) {
            let parent = found.as_ref().map(|c| c.id);
            found = sqlx::query_as(&format!(
                "SELECT {CATEGORY_COLUMNS} FROM categories WHERE lower(slug) = lower($1) \
                 AND parent_category_id IS NOT DISTINCT FROM $2"
            ))
            .bind(slug)
            .bind(parent)
            .fetch_optional(&mut *conn)
            .await?;
            if found.is_none() {
                break;
            }
        }
        found
    };
    let Some(category) = category else {
        return Ok(None);
    };
    let s = site.settings;
    let anonymous = Guardian::anonymous();
    if !can_see_category(conn, s, &anonymous, category.id).await? {
        return Ok(None);
    }
    let subcategories: Vec<CategoryRow> = sqlx::query_as(&format!(
        "SELECT {CATEGORY_COLUMNS} FROM categories WHERE parent_category_id = $1 ORDER BY id"
    ))
    .bind(category.id)
    .fetch_all(&mut *conn)
    .await?;
    let has_subcategories = !subcategories.is_empty();
    let mut visible = Vec::new();
    for sub in subcategories {
        if can_see_category(conn, s, &anonymous, sub.id).await? {
            let url = category_url(conn, site.base_path, &sub).await?;
            visible.push(context(vec![
                ("name", text(sub.name.clone())),
                ("color", text(sub.color.clone())),
                ("url", text(url)),
            ]));
        }
    }
    let logo_url = match category.uploaded_logo_id {
        Some(id) => {
            let url: Option<String> = sqlx::query_scalar("SELECT url FROM uploads WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
            url.unwrap_or_default()
        }
        None => String::new(),
    };
    let description = category
        .description
        .as_deref()
        .filter(|d| !d.trim().is_empty())
        .map(sanitize_text)
        .unwrap_or_default();
    let url = category_url(conn, site.base_path, &category).await?;
    Ok(Some(crate::mustache::render(
        CATEGORY_TEMPLATE,
        &context(vec![
            ("url", text(url)),
            ("name", text(category.name.clone())),
            ("color", text(category.color.clone())),
            ("logo_url", text(logo_url)),
            ("description", text(description)),
            (
                "has_subcategories",
                serde_json::Value::Bool(has_subcategories),
            ),
            ("subcategories", serde_json::Value::Array(visible)),
        ]),
    )))
}

/// `Oneboxer.local_upload_html`
fn local_upload_html(settings: &SiteSettings, url: &str) -> Result<Option<String>, AppError> {
    let controls = if settings
        .get("disable_onebox_media_download_controls")?
        .truthy()
    {
        "controlslist='nodownload'"
    } else {
        ""
    };
    let normalized = normalize_url_for_output(url);
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or("");
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_lowercase())
        .unwrap_or_default();
    Ok(if VIDEO.contains(&ext.as_str()) {
        Some(format!(
            "<div class=\"onebox video-onebox\">\n  <video {controls} width=\"100%\" height=\"100%\" controls=\"\">\n    <source src='{normalized}'>\n    <a href='{normalized}'>\n      {normalized}\n    </a>\n  </video>\n</div>\n"
        ))
    } else if AUDIO.contains(&ext.as_str()) {
        Some(format!(
            "<audio {controls} controls>\n  <source src='{normalized}'>\n  <a href='{normalized}'>\n    {normalized}\n  </a>\n</audio>\n"
        ))
    } else {
        None
    })
}

/// discourse-ai's local handler: a share anyone may open.
async fn shared_ai_conversation_html(
    conn: &mut PgConnection,
    site: &Site<'_>,
    share_key: &str,
) -> Result<Option<String>, AppError> {
    use crate::plugins::ai::ai_bot::sharing::Shared;
    let Some(shared) = Shared::by_key(&mut *conn, share_key).await? else {
        return Ok(None);
    };
    if !shared.publicly_visible(&mut *conn, site.settings).await? {
        return Ok(None);
    }
    let html = shared
        .onebox(conn, site.settings, site.i18n, site.base_path)
        .await?;
    Ok(Some(html))
}

/// `Oneboxer.onebox_raw(url, user_id:, category_id:)`: the site's own
/// pages' HTML (a plain link when there is none), else another site's
/// onebox (`external_onebox`).
async fn onebox_raw(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    opts: &Opts,
) -> Result<external::Onebox, AppError> {
    if !url.is_ascii() || url.chars().any(char::is_whitespace) {
        return Err(Unsupported("onebox URLs that need encoding").into());
    }
    let hostname = site.urls.current_hostname()?;
    let Some(route) = route_for(url, &hostname, site.base_path)? else {
        return external::external_onebox(conn, site, url).await;
    };
    let html = match route {
        Route::Upload => local_upload_html(site.settings, url)?,
        Route::Topic { id, post_number } => {
            local_topic_html(conn, site, url, &id, post_number.as_deref(), opts).await?
        }
        Route::User { username } => local_user_html(conn, site, url, &username, opts).await?,
        Route::Category { slug_path_with_id } => {
            local_category_html(conn, site, &slug_path_with_id).await?
        }
        Route::SharedAiConversation { share_key } => {
            shared_ai_conversation_html(conn, site, &share_key).await?
        }
        Route::Other => None,
    };
    let normalized = normalize_url_for_output(url);
    let html = html
        .filter(|h| !h.trim().is_empty())
        .unwrap_or_else(|| format!("<a href='{normalized}'>{normalized}</a>"));
    Ok(external::Onebox {
        onebox: html.clone(),
        preview: html,
    })
}

/// `InlineOneboxer.lookup(url, user_id:, category_id:)`: none when it
/// gives nil (a topic the viewer can't see, a host inline oneboxes may not
/// reach), else the onebox's title: a topic's (with the post it points
/// to), or another page's, crawled.
async fn inline_title(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    opts: &Opts,
) -> Result<Option<Option<String>>, AppError> {
    let hostname = site.urls.current_hostname()?;
    let route = route_for(url, &hostname, site.base_path)?;
    match route {
        Some(Route::Topic { id, post_number }) => {
            let Some(topic) = local_topic(
                conn,
                site,
                &id,
                opts.author_id,
                opts.category_id,
                opts.topic_id,
            )
            .await?
            else {
                return Ok(None);
            };
            let post_number = post_number
                .as_deref()
                .map_or(0, crate::ruby::to_i)
                .min(i64::from(topic.highest_post_number));
            let mut title = site.settings.emojis().gsub_to_unicode(&topic.title);
            if post_number > 1 {
                // post_author_for_title: an anonymous reader's view.
                let author: Option<(String, i32, i32)> = sqlx::query_as(
                    "SELECT u.username, p.id, p.post_type FROM posts p JOIN users u ON u.id = p.user_id \
                     WHERE p.topic_id = $1 AND p.post_number = $2 AND p.deleted_at IS NULL LIMIT 1",
                )
                .bind(topic.id)
                .bind(post_number as i32)
                .fetch_optional(&mut *conn)
                .await?;
                let n = post_number.to_string();
                let suffix = match author.filter(|(_, _, t)| *t == 1) {
                    Some((username, ..)) => site.i18n.t_with(
                        "inline_oneboxer.topic_page_title_post_number_by_user",
                        &[("post_number", &n), ("username", &username)],
                    ),
                    None => site.i18n.t_with(
                        "inline_oneboxer.topic_page_title_post_number",
                        &[("post_number", &n)],
                    ),
                };
                title = format!("{title} - {}", suffix.unwrap_or_default());
            }
            Ok(Some(Some(censored(conn, site.settings, title).await?)))
        }
        // No handler: InlineOneboxer goes on as for another site's link,
        // whose title it crawls.
        Some(_) | None => crawled_title(conn, site, url).await,
    }
}

/// `Oneboxer.onebox_locale`
fn onebox_locale(settings: &SiteSettings) -> Result<String, AppError> {
    let locale = settings.get("onebox_locale")?.to_s().to_string();
    Ok(if locale.trim().is_empty() {
        settings.get("default_locale")?.to_s().to_string()
    } else {
        locale
    })
}

/// InlineOneboxer.lookup for a link that isn't one of the site's topics:
/// its cached title, else the page's (RetrieveTitle.crawl) when inline
/// oneboxes may reach its domain, cached a day (a minute when blank).
async fn crawled_title(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
) -> Result<Option<Option<String>>, AppError> {
    let s = site.settings;
    let locale = onebox_locale(s)?;
    let key = format!("inline_onebox:{locale}:{url}");
    if let Some(cached) = crate::owned_schema::cached_get(conn, &key).await? {
        return Ok(Some(
            serde_json::from_str::<Option<String>>(&cached).unwrap_or(None),
        ));
    }
    let always = s.get("enable_inline_onebox_on_all_domains")?.truthy();
    let allowed: Vec<String> = s
        .get("allowed_inline_onebox_domains")?
        .to_s()
        .split('|')
        .map(str::to_string)
        .collect();
    let Some(uri) = crate::final_destination::Uri::parse(url) else {
        return Ok(None);
    };
    if !always && !allowed.contains(&uri.host) {
        return Ok(None);
    }
    let fetcher = crate::final_destination::Fetcher {
        settings: s,
        urls: Urls {
            config: site.urls.config,
            settings: s,
        },
    };
    if fetcher.blocked_domain(&uri.host)? {
        return Ok(None);
    }
    // Oneboxer.inline_data_for: the engines that give titles of their own
    // (Google Meet, GitHub with an access token), else the page's.
    let data_title = external::inline_data(conn, site, url, &locale).await?;
    let block_redirects = s.get("block_onebox_on_redirect")?.truthy();
    let mut headers = vec![(
        "Accept-Language".to_string(),
        external::accept_language(&locale),
    )];
    let agent = s.get("inline_onebox_user_agent")?.to_s().to_string();
    if !agent.trim().is_empty() {
        headers.push(("User-Agent".into(), agent));
    }
    let title = match data_title {
        Some(t) => Some(t),
        None => crate::retrieve_title::crawl(
            conn,
            &fetcher,
            url,
            if block_redirects { 0 } else { 5 },
            block_redirects,
            headers,
        )
        .await?
        .filter(|t| t.chars().count() >= 2),
    }
    // onebox_for
    .map(|t| truncated_title(s.emojis().gsub_to_unicode(&t)));
    let title = match title {
        Some(t) if !t.trim().is_empty() => Some(censored(conn, s, t).await?),
        t => t,
    };
    let ttl = if title.as_deref().is_none_or(str::is_empty) {
        60
    } else {
        86_400
    };
    crate::owned_schema::cached_setex(conn, &key, ttl, &serde_json::to_string(&title)?).await?;
    Ok(Some(title))
}

/// `title.truncate(InlineOneboxer::MAX_TITLE_LENGTH)`
fn truncated_title(title: String) -> String {
    const MAX_TITLE_LENGTH: usize = 500;
    if title.chars().count() <= MAX_TITLE_LENGTH {
        return title;
    }
    let kept: String = title.chars().take(MAX_TITLE_LENGTH - 3).collect();
    format!("{kept}...")
}

/// `WordWatcher.censor_text`, which onebox_for runs on a title.
async fn censored(
    conn: &mut PgConnection,
    s: &SiteSettings,
    title: String,
) -> Result<String, AppError> {
    use crate::word_watcher as ww;
    let censor = ww::compiled_for_action(conn, s, ww::CENSOR).await?;
    ww::censor_text(&title, &censor)
}

/// What the post processor would refuse to onebox, refused before the post
/// is written: another site's links, the site's paths no route knows, and
/// inline oneboxes of anything but the site's topics.
pub fn refuse_unported(
    links: &[(String, bool)],
    urls: &Urls,
    base_path: &str,
) -> Result<(), AppError> {
    let hostname = &urls.current_hostname()?;
    let iframes = matcher::origins_to_regexes(&external::allowed_iframe_origins(urls.settings)?);
    for (url, inline) in links {
        if !url.is_ascii() || url.chars().any(char::is_whitespace) {
            return Err(Unsupported("onebox URLs that need encoding").into());
        }
        if *inline {
            // A topic's title, an engine's (Oneboxer.inline_data_for), or a
            // page's crawled (RetrieveTitle).
            continue;
        }
        // Another site's: only the ported engines (a redirect to another
        // engine is refused when the post is processed).
        if route_for(url, hostname, base_path)?.is_none()
            && !matcher::oneboxed(url, None, &iframes)
                .is_some_and(|e| engines::PORTED.contains(&e.name))
        {
            return Err(Unsupported("oneboxes of other sites whose engine isn't ported").into());
        }
    }
    Ok(())
}

fn remove_class(node: &Handle, class: &str) {
    let classes: Vec<String> = attr(node, "class")
        .unwrap_or_default()
        .split_whitespace()
        .filter(|c| *c != class)
        .map(str::to_string)
        .collect();
    if let NodeData::Element { attrs, .. } = &node.data {
        let mut attrs = attrs.borrow_mut();
        if classes.is_empty() {
            attrs.retain(|a| &*a.name.local != "class");
        } else if let Some(a) = attrs.iter_mut().find(|a| &*a.name.local == "class") {
            a.value = classes.join(" ").into();
        }
    }
}

fn add_class(node: &Handle, class: &str) {
    let mut classes = attr(node, "class").unwrap_or_default();
    if !classes.split_whitespace().any(|c| c == class) {
        if !classes.is_empty() {
            classes.push(' ');
        }
        classes.push_str(class);
    }
    set_attr(node, "class", &classes);
}

fn parent_of(node: &Handle) -> Option<Handle> {
    let weak = node.parent.take();
    let parent = weak.as_ref().and_then(|w| w.upgrade());
    node.parent.set(weak);
    parent
}

fn detach(node: &Handle) {
    if let Some(parent) = parent_of(node) {
        parent
            .children
            .borrow_mut()
            .retain(|c| !std::rc::Rc::ptr_eq(c, node));
    }
    node.parent.set(None);
}

fn set_children(parent: &Handle, children: Vec<Handle>) {
    for child in parent.children.borrow().iter() {
        child.parent.set(None);
    }
    for child in &children {
        child.parent.set(Some(std::rc::Rc::downgrade(parent)));
    }
    *parent.children.borrow_mut() = children;
}

fn insert_after(anchor: &Handle, nodes: Vec<Handle>) {
    let Some(parent) = parent_of(anchor) else {
        return;
    };
    for node in &nodes {
        node.parent.set(Some(std::rc::Rc::downgrade(&parent)));
    }
    let mut children = parent.children.borrow_mut();
    let index = children
        .iter()
        .position(|c| std::rc::Rc::ptr_eq(c, anchor))
        .map_or(children.len(), |i| i + 1);
    children.splice(index..index, nodes);
}

pub(crate) fn replace_node(old: &Handle, nodes: Vec<Handle>) {
    let Some(parent) = parent_of(old) else {
        return;
    };
    for node in &nodes {
        node.parent.set(Some(std::rc::Rc::downgrade(&parent)));
    }
    let mut children = parent.children.borrow_mut();
    if let Some(index) = children.iter().position(|c| std::rc::Rc::ptr_eq(c, old)) {
        children.splice(index..=index, nodes);
    }
    old.parent.set(None);
}

/// A copy of an element without its children (`node.dup` keeps them; the
/// caller sets them).
fn shallow_clone(node: &Handle) -> Handle {
    match &node.data {
        NodeData::Element {
            name,
            attrs,
            template_contents,
            mathml_annotation_xml_integration_point,
        } => markup5ever_rcdom::Node::new(NodeData::Element {
            name: name.clone(),
            attrs: std::cell::RefCell::new(attrs.borrow().clone()),
            template_contents: std::cell::RefCell::new(template_contents.borrow().clone()),
            mathml_annotation_xml_integration_point: *mathml_annotation_xml_integration_point,
        }),
        _ => new_text(""),
    }
}

/// `first_significant_element_index`: past `<br>`s and blank text.
fn significant(children: &[Handle], mut index: isize, step: isize) -> isize {
    while index >= 0 && (index as usize) < children.len() {
        let c = &children[index as usize];
        let insignificant = match &c.data {
            NodeData::Element { name, .. } => &*name.local == "br",
            NodeData::Text { contents } => contents.borrow().trim().is_empty(),
            _ => false,
        };
        if !insignificant {
            break;
        }
        index += step;
    }
    index
}

/// `Oneboxer.apply`'s replacement of one link: a block onebox splits the
/// paragraph holding it.
fn apply(element: &Handle, onebox: &RcDom) {
    let nodes: Vec<Handle> = fragment_root(onebox).children.borrow().clone();
    if nodes.is_empty() {
        return;
    }
    for node in &nodes {
        node.parent.set(None);
    }
    let parent = parent_of(element);
    let block = nodes
        .iter()
        .any(|n| element_name(n).is_some_and(|name| BLOCK_ELEMENTS.contains(&name)));
    match parent {
        Some(p) if element_name(&p) == Some("p") && block => {
            let siblings: Vec<Handle> = p.children.borrow().clone();
            let idx = siblings
                .iter()
                .position(|c| std::rc::Rc::ptr_eq(c, element))
                .unwrap_or(0) as isize;
            let before = significant(&siblings, idx - 1, -1);
            let after = significant(&siblings, idx + 1, 1);
            let len = siblings.len() as isize;
            if before < 0 && after >= len {
                replace_node(&p, nodes);
            } else if before < 0 {
                set_children(&p, siblings[after as usize..].to_vec());
                // add_previous_sibling
                if let Some(grand) = parent_of(&p) {
                    for node in &nodes {
                        node.parent.set(Some(std::rc::Rc::downgrade(&grand)));
                    }
                    let mut children = grand.children.borrow_mut();
                    if let Some(i) = children.iter().position(|c| std::rc::Rc::ptr_eq(c, &p)) {
                        children.splice(i..i, nodes);
                    }
                }
            } else if after >= len {
                set_children(&p, siblings[..=before as usize].to_vec());
                insert_after(&p, nodes);
            } else {
                let rest = shallow_clone(&p);
                set_children(&p, siblings[..=before as usize].to_vec());
                set_children(&rest, siblings[after as usize..].to_vec());
                insert_after(&p, vec![rest]);
                insert_after(&p, nodes);
            }
            detach(element);
        }
        _ => replace_node(element, nodes),
    }
}

/// `Oneboxer.preview(url, user_id:, category_id:, topic_id:)` for the
/// composer: the same HTML as the onebox, the site's own pages only.
pub async fn preview(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    opts: &Opts,
) -> Result<String, AppError> {
    Ok(onebox_raw(conn, site, url, opts).await?.preview)
}

/// `InlineOneboxer.lookup(url, user_id:, category_id:, topic_id:)`:
/// `{url, title}`, none where it gives nil.
pub async fn inline_lookup(
    conn: &mut PgConnection,
    site: &Site<'_>,
    url: &str,
    opts: &Opts,
) -> Result<Option<serde_json::Value>, AppError> {
    Ok(inline_title(conn, site, url, opts)
        .await?
        .map(|title| serde_json::json!({ "url": url, "title": title })))
}

/// What one marked link becomes.
enum Outcome {
    /// Over the limit: the marking class goes.
    Unmark,
    /// The onebox's HTML in place of the link.
    Onebox(String),
    /// An inline onebox: the title, if any, then the loading class goes.
    Inline(Option<String>),
}

/// The links marked for a onebox (`a.onebox`) or an inline one
/// (`.inline-onebox-loading`), in document order, and how many oneboxes
/// the html has already.
fn marked_links(dom: &RcDom) -> (Vec<Handle>, i64) {
    let elements = all_elements(dom);
    let existing = elements
        .iter()
        .filter(|e| {
            (element_name(e) == Some("aside") && has_class(e, "onebox"))
                || (element_name(e) == Some("a") && has_class(e, "inline-onebox"))
        })
        .count() as i64;
    let links = elements
        .into_iter()
        .filter(|e| {
            (element_name(e) == Some("a") && has_class(e, "onebox"))
                || has_class(e, "inline-onebox-loading")
        })
        .collect();
    (links, existing)
}

/// Whether `post_process_oneboxes` puts a onebox in (`@has_oneboxes`, for
/// the FirstOnebox badge): a block onebox within the limit.
pub fn has_oneboxes(html: &str, max_oneboxes: i64) -> bool {
    let dom = parse(html);
    let (links, existing) = marked_links(&dom);
    let mut limit = max_oneboxes - existing;
    let mut seen: Vec<(String, bool)> = Vec::new();
    for link in links {
        let Some(url) = attr(&link, "href").filter(|h| !h.is_empty()) else {
            continue;
        };
        let is_onebox = attr(&link, "class").as_deref() == Some("onebox");
        let key = (url, is_onebox);
        if limit <= 0 && !seen.contains(&key) {
            continue;
        }
        limit -= 1;
        if is_onebox {
            return true;
        }
        seen.push(key);
    }
    false
}

/// `invalidate_oneboxes: true` for the links `post_process_oneboxes`
/// would onebox (within the limit): Oneboxer.onebox's `invalidate(url)`
/// for a block onebox, and for an inline one the cached title
/// InlineOneboxer.lookup's `invalidate:` reads past and writes again.
pub async fn invalidate_marked(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    html: &str,
) -> Result<(), AppError> {
    let (links, existing): (Vec<(Option<String>, bool)>, i64) = {
        let dom = parse(html);
        let (links, existing) = marked_links(&dom);
        let links = links
            .iter()
            .map(|e| {
                (
                    attr(e, "href").filter(|h| !h.is_empty()),
                    attr(e, "class").as_deref() == Some("onebox"),
                )
            })
            .collect();
        (links, existing)
    };
    let locale = onebox_locale(settings)?;
    let mut limit = settings.get("max_oneboxes_per_post")?.to_i() - existing;
    let mut seen: Vec<(String, bool)> = Vec::new();
    for (href, is_onebox) in links {
        let Some(url) = href else { continue };
        let key = (url, is_onebox);
        if limit <= 0 && !seen.contains(&key) {
            continue;
        }
        limit -= 1;
        if is_onebox {
            external::invalidate(conn, &key.0).await?;
        } else {
            crate::owned_schema::cached_del(conn, &format!("inline_onebox:{locale}:{}", key.0))
                .await?;
        }
        seen.push(key);
    }
    Ok(())
}

/// `post_process_oneboxes` up to the image pass: each marked link,
/// within `max_oneboxes_per_post`.
pub async fn post_process(
    conn: &mut PgConnection,
    site: &Site<'_>,
    html: &str,
    opts: &Opts,
) -> Result<String, AppError> {
    // The links, read without holding the document across the lookups.
    let (links, existing): (Vec<(Option<String>, bool)>, i64) = {
        let dom = parse(html);
        let (links, existing) = marked_links(&dom);
        let links = links
            .iter()
            .map(|e| {
                (
                    attr(e, "href").filter(|h| !h.is_empty()),
                    attr(e, "class").as_deref() == Some("onebox"),
                )
            })
            .collect();
        (links, existing)
    };
    let mut limit = site.settings.get("max_oneboxes_per_post")?.to_i() - existing;
    let mut oneboxes: Vec<String> = Vec::new();
    let mut inlines: Vec<String> = Vec::new();
    let mut outcomes: Vec<Option<Outcome>> = Vec::new();
    for (href, is_onebox) in links {
        let Some(url) = href else {
            outcomes.push(None);
            continue;
        };
        let seen = if is_onebox {
            oneboxes.contains(&url)
        } else {
            inlines.contains(&url)
        };
        if limit <= 0 && !seen {
            outcomes.push(Some(Outcome::Unmark));
            continue;
        }
        limit -= 1;
        if is_onebox {
            oneboxes.push(url.clone());
            outcomes.push(Some(Outcome::Onebox(
                onebox_raw(conn, site, &url, opts).await?.onebox,
            )));
        } else {
            inlines.push(url.clone());
            outcomes.push(Some(Outcome::Inline(
                inline_title(conn, site, &url, opts).await?.flatten(),
            )));
        }
    }
    let max_width = site.settings.get("max_image_width")?.to_f();
    let max_height = site.settings.get("max_image_height")?.to_f();
    let media = crate::posting::validate::MediaCounter {
        hostname: site.urls.current_hostname()?,
        base_path: site.base_path,
    };
    // The document with its oneboxes, and the oneboxed images limit_size!
    // has to read the size of (get_size), read after it is let go.
    let (mut out, to_size) = {
        let dom = parse(html);
        let (elements, _) = marked_links(&dom);
        // The onebox documents, kept until the cooked is serialized: an RcDom
        // clears its nodes' children when dropped.
        let mut fragments: Vec<RcDom> = Vec::new();
        for (element, outcome) in elements.iter().zip(outcomes) {
            let is_onebox = attr(element, "class").as_deref() == Some("onebox");
            match outcome {
                None => {}
                Some(Outcome::Unmark) => remove_class(
                    element,
                    if is_onebox {
                        "onebox"
                    } else {
                        "inline-onebox-loading"
                    },
                ),
                Some(Outcome::Onebox(html)) => {
                    // Post#onebox_allowed?
                    if let Some(limit) = opts.media_limit {
                        let url = attr(element, "href").unwrap_or_default();
                        if media.unvalidated(&html, &url)
                            && media.count(&crate::pretty_text::cleanup::to_html(&dom)) as i64
                                >= limit
                        {
                            continue;
                        }
                    }
                    let fragment = parse(&html);
                    apply(element, &fragment);
                    fragments.push(fragment);
                }
                Some(Outcome::Inline(title)) => {
                    // process_inline_onebox
                    if let Some(title) = title {
                        set_children(element, vec![new_text(&title)]);
                        add_class(element, "inline-onebox");
                    }
                    remove_class(element, "inline-onebox-loading");
                }
            }
        }
        let to_size = unsized_oneboxed_images(&dom);
        if to_size.is_empty() {
            oneboxed_images(&dom, max_width, max_height, &Default::default())?;
        }
        (crate::pretty_text::cleanup::to_html(&dom), to_size)
    };
    if !to_size.is_empty() {
        let mut sizes = std::collections::HashMap::new();
        for src in to_size {
            if sizes.contains_key(&src) {
                continue;
            }
            let size =
                crate::pretty_text::cooked_post_processor::image_size(&mut *conn, &site.urls, &src)
                    .await
                    .map_err(|e| match e {
                        crate::pretty_text::CookError::App(e) => e,
                        e => AppError::from(std::io::Error::other(e.to_string())),
                    })?;
            sizes.insert(src, size.flatten());
        }
        let dom = parse(&out);
        oneboxed_images(&dom, max_width, max_height, &sizes)?;
        out = crate::pretty_text::cleanup::to_html(&dom);
    }
    Ok(out)
}

/// `img["class"] = img["class"].to_s + " name"`: appended with its space,
/// even to no class.
fn append_class(node: &Handle, name: &str) {
    let classes = attr(node, "class").unwrap_or_default();
    set_attr(node, "class", &format!("{classes} {name}"));
}

/// The oneboxed images (`.onebox-body img, .onebox img, img.onebox`), in
/// document order.
fn oneboxed(dom: &RcDom) -> Vec<Handle> {
    all_elements(dom)
        .into_iter()
        .filter(|e| {
            element_name(e) == Some("img")
                && (has_class(e, "onebox")
                    || ancestors(e)
                        .iter()
                        .any(|a| has_class(a, "onebox") || has_class(a, "onebox-body")))
        })
        .collect()
}

/// The srcs of the oneboxed images without both a width and a height.
fn unsized_oneboxed_images(dom: &RcDom) -> Vec<String> {
    oneboxed(dom)
        .iter()
        .filter_map(|img| {
            let src = attr(img, "src").filter(|s| !crate::ruby::is_blank(s))?;
            let num = |name: &str| attr(img, name).map_or(0, |v| crate::ruby::to_i(&v));
            (num("width") <= 0 || num("height") <= 0).then_some(src)
        })
        .collect()
}

/// `ImageSizer.resize`
fn resize(w: i64, h: i64, max_width: f64, max_height: f64) -> (i64, i64) {
    let (w, h) = (w as f64, h as f64);
    if w <= max_width && h <= max_height {
        return (w.floor() as i64, h.floor() as i64);
    }
    let ratio = (max_width / w).min(max_height / h);
    ((w * ratio).floor() as i64, (h * ratio).floor() as i64)
}

fn ancestors(node: &Handle) -> Vec<Handle> {
    let mut out = Vec::new();
    let mut current = parent_of(node);
    while let Some(p) = current {
        current = parent_of(&p);
        out.push(p);
    }
    out
}

/// `post_process_oneboxes`' pass over the oneboxed images (`.onebox-body
/// img, .onebox img, img.onebox`): sized (`limit_size!`, `sizes` giving
/// get_size's answer for those without both attributes), then a square
/// one in a generic or topic onebox marked an avatar, a small one shown
/// whole, any other wrapped to keep its aspect ratio, and one in an
/// Instagram, tweet or scaled set of images sized by its parent.
fn oneboxed_images(
    dom: &RcDom,
    max_width: f64,
    max_height: f64,
    sizes: &std::collections::HashMap<String, Option<(i64, i64)>>,
) -> Result<(), Unsupported> {
    for img in oneboxed(dom) {
        let Some(src) = attr(&img, "src").filter(|s| !crate::ruby::is_blank(s)) else {
            continue;
        };
        let num = |name: &str| attr(&img, name).map_or(0, |v| crate::ruby::to_i(&v));
        let (aw, ah) = (num("width"), num("height"));
        // get_size_from_attributes(img) || get_size(src)
        let size = if aw > 0 && ah > 0 {
            Some((aw, ah))
        } else {
            let original = sizes.get(&src).copied().flatten();
            match original {
                Some((ow, oh)) if aw > 0 || ah > 0 => {
                    let (ow, oh) = (ow as f64, oh as f64);
                    Some(if aw > 0 {
                        (aw, (oh * (aw as f64 / ow)).floor() as i64)
                    } else {
                        ((ow * (ah as f64 / oh)).floor() as i64, ah)
                    })
                }
                other => other,
            }
        };
        // ImageSizer.resize gives nil without a size: empty attributes.
        let (w, h) = match size {
            Some((w, h)) => resize(w, h, max_width, max_height),
            None => (0, 0),
        };
        let shown = |n: i64| {
            if size.is_some() {
                n.to_string()
            } else {
                String::new()
            }
        };
        set_attr(&img, "width", &shown(w));
        set_attr(&img, "height", &shown(h));
        if has_class(&img, "onebox-avatar") {
            continue;
        }
        let mut parent = parent_of(&img);
        if parent.as_ref().and_then(element_name) == Some("a") {
            parent = parent.as_ref().and_then(parent_of);
        }
        let parent_class = parent
            .as_ref()
            .and_then(|p| attr(p, "class"))
            .unwrap_or_default();
        if parent_class.contains("onebox-body") && w > 0 && h > 0 {
            if w == h {
                let found = ancestors(&img).iter().any(|a| {
                    attr(a, "class").is_some_and(|c| {
                        c.split(|ch: char| !ch.is_alphanumeric())
                            .any(|word| word == "allowlistedgeneric" || word == "discoursetopic")
                    })
                });
                if found {
                    append_class(&img, "onebox-avatar");
                    continue;
                }
            }
            if w < 64 && h < 64 {
                append_class(&img, "onebox-full-image");
            } else {
                if let NodeData::Element { attrs, .. } = &img.data {
                    attrs
                        .borrow_mut()
                        .retain(|a| &*a.name.local != "width" && &*a.name.local != "height");
                }
                let wrapper = crate::pretty_text::cleanup::new_element(
                    "div",
                    &[
                        ("class", "aspect-image"),
                        ("style", &format!("--aspect-ratio:{w}/{h};")),
                    ],
                );
                insert_after(&img, vec![wrapper.clone()]);
                detach(&img);
                set_children(&wrapper, vec![img.clone()]);
            }
        } else if ["instagram-images", "tweet-images", "scale-images"]
            .iter()
            .any(|c| parent_class.contains(c))
            && w > 0
            && h > 0
        {
            if let NodeData::Element { attrs, .. } = &img.data {
                attrs
                    .borrow_mut()
                    .retain(|a| &*a.name.local != "width" && &*a.name.local != "height");
            }
            if let Some(parent) = &parent {
                set_attr(parent, "class", "aspect-image-full-size");
                set_attr(parent, "style", &format!("--aspect-ratio:{w}/{h};"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crawled_title_is_cut_at_500_characters() {
        let fits = "\u{e9}".repeat(500);
        assert_eq!(truncated_title(fits.clone()), fits);
        let cut = truncated_title(format!("{fits}x"));
        assert_eq!(cut, format!("{}...", "\u{e9}".repeat(497)));
    }

    /// CookedPostProcessor#post_process_oneboxes' image pass on the
    /// reference, the same sizes in its @size_cache (max 690x500).
    #[test]
    fn sizes_oneboxed_images_as_rails() {
        let html = "<aside class=\"onebox allowlistedgeneric\"><article class=\"onebox-body\"><img src=\"http://x.test/square.png\" class=\"thumbnail\"><img src=\"http://x.test/wide.png\" class=\"thumbnail\"><img src=\"http://x.test/tiny.png\"><img src=\"http://x.test/unknown.png\"><img src=\"http://x.test/wide.png\" width=\"320\"><a href=\"http://x.test/\"><img src=\"http://x.test/tall.png\" height=\"50\"></a></article></aside>\n<aside class=\"onebox\"><div class=\"tweet-images\"><img src=\"http://x.test/wide.png\"></div><div class=\"scale-images\"><a href=\"http://x.test/\"><img src=\"http://x.test/unknown.png\"></a></div></aside>\n<p><img class=\"onebox\" src=\"http://x.test/wide.png\"></p>";
        let rails = "<aside class=\"onebox allowlistedgeneric\"><article class=\"onebox-body\"><img src=\"http://x.test/square.png\" class=\"thumbnail onebox-avatar\" width=\"100\" height=\"100\"><div class=\"aspect-image\" style=\"--aspect-ratio:690/388;\"><img src=\"http://x.test/wide.png\" class=\"thumbnail\"></div><img src=\"http://x.test/tiny.png\" width=\"40\" height=\"30\" class=\" onebox-full-image\"><img src=\"http://x.test/unknown.png\" width=\"\" height=\"\"><div class=\"aspect-image\" style=\"--aspect-ratio:320/180;\"><img src=\"http://x.test/wide.png\"></div><a href=\"http://x.test/\"><img src=\"http://x.test/tall.png\" height=\"50\" width=\"12\" class=\" onebox-full-image\"></a></article></aside>\n<aside class=\"onebox\"><div class=\"aspect-image-full-size\" style=\"--aspect-ratio:690/388;\"><img src=\"http://x.test/wide.png\"></div><div class=\"scale-images\"><a href=\"http://x.test/\"><img src=\"http://x.test/unknown.png\" width=\"\" height=\"\"></a></div></aside>\n<p><img class=\"onebox\" src=\"http://x.test/wide.png\" width=\"690\" height=\"388\"></p>";
        let sizes: std::collections::HashMap<String, Option<(i64, i64)>> = [
            ("http://x.test/square.png", Some((100, 100))),
            ("http://x.test/wide.png", Some((1600, 900))),
            ("http://x.test/tiny.png", Some((40, 30))),
            ("http://x.test/tall.png", Some((300, 1200))),
            ("http://x.test/unknown.png", None),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let dom = parse(html);
        oneboxed_images(&dom, 690.0, 500.0, &sizes).unwrap();
        assert_eq!(crate::pretty_text::cleanup::to_html(&dom), rails);
    }

    #[test]
    fn recognizes_the_onebox_routes() {
        let topic = |id: &str, n: Option<&str>| {
            Some(Route::Topic {
                id: id.into(),
                post_number: n.map(Into::into),
            })
        };
        assert_eq!(recognize("/t/some-slug/41"), topic("41", None));
        assert_eq!(recognize("/t/some-slug/41/2"), topic("41", Some("2")));
        assert_eq!(recognize("/t/41"), topic("41", None));
        assert_eq!(recognize("/t/41/3"), topic("41", Some("3")));
        assert_eq!(
            recognize("/u/user2/summary"),
            Some(Route::User {
                username: "user2".into()
            })
        );
        assert_eq!(
            recognize("/c/general/sub-general/34/l/latest"),
            Some(Route::Category {
                slug_path_with_id: "general/sub-general/34".into()
            })
        );
        assert_eq!(recognize("/latest"), Some(Route::Other));
        assert_eq!(
            recognize("/uploads/default/original/1X/a.mp4"),
            Some(Route::Upload)
        );
        assert_eq!(recognize("/no-such-page"), None);
    }
}
