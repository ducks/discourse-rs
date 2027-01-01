//! Port of lib/topic_view.rb, TopicViewSerializer, TopicViewDetailsSerializer
//! and PostSerializer (with BasicPostSerializer) for anonymous users.
//!
//! Plugin-added keys (reactions, solved, voting, zendesk, ...) are not
//! emitted; parity/cases ignores them. Suggested topics are served in a
//! deterministic order because Discourse's RandomTopicSelector consumes a
//! Redis list, so their content can never match a recording.

use std::collections::HashMap;

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::Unsupported;
use crate::avatar::{self, AvatarError};
use crate::guardian::{Guardian, GuardianError};
use crate::i18n::I18n;
use crate::post_actions::{self, ActOpts, ActionTypes, TakenAction};
use crate::site_settings::{SettingError, SiteSettings};
use crate::topic_guardian::{PostCtx, TopicCtx};
use crate::topic_list::{Mode, TopicListError, TopicListSerializer, time_json};
use crate::topic_query::{Filter, TOPIC_COLUMNS, TopicQuery, TopicRow};
use crate::url::{UrlError, Urls};

mod web_hook;
pub use web_hook::{Held, HeldTopic};

/// `TopicView::CHUNK_SIZE`
pub const CHUNK_SIZE: i64 = 20;

#[derive(Debug)]
pub enum TopicViewError {
    Db(sqlx::Error),
    Setting(SettingError),
    Url(UrlError),
    Unsupported(Unsupported),
    /// `Discourse::NotFound`: missing, deleted, or not visible to the viewer.
    NotFound,
    /// `Discourse::InvalidAccess`: a topic the viewer may not see, which
    /// topics#show answers in detail with detailed_404 on.
    InvalidAccess,
    /// `Discourse::NotLoggedIn`: a message for a visitor, with
    /// detailed_404 on.
    NotLoggedIn,
    /// A shared serializer's failure (the post header's badges).
    App(crate::AppError),
}

impl From<crate::AppError> for TopicViewError {
    fn from(e: crate::AppError) -> Self {
        TopicViewError::App(e)
    }
}

impl std::fmt::Display for TopicViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TopicViewError::Db(e) => write!(f, "loading topic: {e}"),
            TopicViewError::Setting(e) => e.fmt(f),
            TopicViewError::Url(e) => e.fmt(f),
            TopicViewError::Unsupported(e) => e.fmt(f),
            TopicViewError::NotFound => write!(f, "topic not found"),
            TopicViewError::InvalidAccess => write!(f, "topic not visible to the viewer"),
            TopicViewError::NotLoggedIn => write!(f, "topic needs a login"),
            TopicViewError::App(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for TopicViewError {}

impl From<sqlx::Error> for TopicViewError {
    fn from(e: sqlx::Error) -> Self {
        TopicViewError::Db(e)
    }
}

impl From<SettingError> for TopicViewError {
    fn from(e: SettingError) -> Self {
        TopicViewError::Setting(e)
    }
}

impl From<UrlError> for TopicViewError {
    fn from(e: UrlError) -> Self {
        TopicViewError::Url(e)
    }
}

impl From<Unsupported> for TopicViewError {
    fn from(e: Unsupported) -> Self {
        TopicViewError::Unsupported(e)
    }
}

impl From<crate::topic_query::TopicQueryError> for TopicViewError {
    fn from(e: crate::topic_query::TopicQueryError) -> Self {
        use crate::topic_query::TopicQueryError as E;
        match e {
            E::Db(e) => TopicViewError::Db(e),
            E::Setting(e) => TopicViewError::Setting(e),
            E::Unsupported(e) => TopicViewError::Unsupported(e),
        }
    }
}

impl From<crate::plugins::PluginError> for TopicViewError {
    fn from(e: crate::plugins::PluginError) -> Self {
        match e {
            crate::plugins::PluginError::Db(e) => TopicViewError::Db(e),
            crate::plugins::PluginError::Setting(e) => TopicViewError::Setting(e),
            crate::plugins::PluginError::Unsupported(e) => TopicViewError::Unsupported(e),
        }
    }
}

impl From<TopicListError> for TopicViewError {
    fn from(e: TopicListError) -> Self {
        match e {
            TopicListError::Db(e) => TopicViewError::Db(e),
            TopicListError::Setting(e) => TopicViewError::Setting(e),
            TopicListError::Url(e) => TopicViewError::Url(e),
            TopicListError::Unsupported(e) => TopicViewError::Unsupported(e),
        }
    }
}

impl From<AvatarError> for TopicViewError {
    fn from(e: AvatarError) -> Self {
        match e {
            AvatarError::Setting(e) => TopicViewError::Setting(e),
            AvatarError::Url(e) => TopicViewError::Url(e),
            AvatarError::Unsupported(e) => TopicViewError::Unsupported(e),
        }
    }
}

impl From<GuardianError> for TopicViewError {
    fn from(e: GuardianError) -> Self {
        match e {
            GuardianError::Db(e) => TopicViewError::Db(e),
            GuardianError::Setting(e) => TopicViewError::Setting(e),
            GuardianError::Unsupported(e) => TopicViewError::Unsupported(e),
        }
    }
}

/// The extra `topics` columns the view reads beyond TopicRow.
#[derive(Clone, sqlx::FromRow)]
struct TopicExtra {
    word_count: Option<i32>,
    deleted_at: Option<NaiveDateTime>,
    deleted_by_id: Option<i32>,
    pinned_until: Option<NaiveDateTime>,
    slow_mode_seconds: i32,
    external_id: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct PostRow {
    id: i32,
    user_id: Option<i32>,
    topic_id: i32,
    post_number: i32,
    cooked: String,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
    reply_to_post_number: Option<i32>,
    reply_count: i32,
    quote_count: i32,
    incoming_link_count: i32,
    reads: i32,
    score: Option<f64>,
    post_type: i32,
    hidden: bool,
    hidden_reason_id: Option<i32>,
    user_deleted: bool,
    reply_to_user_id: Option<i32>,
    edit_reason: Option<String>,
    wiki: bool,
    reply_quoted: bool,
    public_version: i32,
    action_code: Option<String>,
    like_count: i32,
    hidden_at: Option<NaiveDateTime>,
    locked_by_id: Option<i32>,
    deleted_at: Option<NaiveDateTime>,
    deleted_by_id: Option<i32>,
    version: i32,
    notify_user_count: i32,
    off_topic_count: i32,
    inappropriate_count: i32,
    spam_count: i32,
    illegal_count: i32,
    notify_moderators_count: i32,
    via_email: bool,
    /// discourse-post-voting's vote count.
    qa_vote_count: Option<i32>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct PostUser {
    id: i32,
    username: String,
    name: Option<String>,
    uploaded_avatar_id: Option<i32>,
    primary_group_id: Option<i32>,
    flair_group_id: Option<i32>,
    admin: bool,
    moderator: bool,
    trust_level: i32,
    title: Option<String>,
    suspended_till: Option<NaiveDateTime>,
}

/// What a logged-in viewer adds to a TopicView: the guardian's answers
/// about the topic and the per-user rows (`topic_user`, `read_posts_set`,
/// `bookmarks`, `all_post_actions`, the draft sequence).
pub struct Viewer {
    pub ctx: TopicCtx,
    pub can_see: bool,
    pub secure_category_ids: Vec<i32>,
    pub topic_user: Option<TopicUserRow>,
    pub read_post_numbers: Vec<i32>,
    pub bookmarks: Vec<BookmarkRow>,
    pub taken: HashMap<i32, HashMap<i64, TakenAction>>,
    pub can_post_anywhere: bool,
    pub can_create_post: bool,
    pub action_types: ActionTypes,
    pub draft_sequence: Option<i64>,
    pub queue_enabled: bool,
    pub has_deleted: Option<bool>,
    /// `ignored_user_like_counts`: per post, the likes by users the viewer
    /// ignores, which come off its like count.
    pub ignored_like_counts: HashMap<i32, i64>,
    filter: PostFilter,
    /// discourse-post-voting's preload for the page, in a post voting
    /// topic.
    pub post_voting: Option<crate::plugins::post_voting::Posts>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TopicUserRow {
    pub posted: bool,
    pub last_read_post_number: Option<i32>,
    pub notification_level: i32,
    pub notifications_reason_id: Option<i32>,
    pub cleared_pinned_at: Option<NaiveDateTime>,
    pub last_posted_at: Option<NaiveDateTime>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct BookmarkRow {
    pub id: i64,
    pub bookmarkable_id: i64,
    pub bookmarkable_type: String,
    pub reminder_at: Option<NaiveDateTime>,
    pub name: Option<String>,
    pub auto_delete_preference: i32,
    pub post_number: Option<i32>,
}

#[derive(Default)]
pub struct Options {
    /// `params[:page]`, 0 when absent.
    pub page: i64,
    pub post_number: Option<i64>,
    /// `params[:show_deleted]`: any value, "false" too (Ruby truthiness),
    /// keeps the deleted replies a staff member may see in the stream.
    pub show_deleted: bool,
    /// `post_ids`: these posts instead of a page (filter_posts_by_ids),
    /// what a gap loads when it is filled.
    pub post_ids: Option<Vec<i32>>,
    /// `filter_post_number` and `asc` (topics#posts' post_number): the
    /// chunk after (or before) that post (filter_posts_by_post_number).
    pub filter_post_number: Option<(i64, bool)>,
    /// `include_suggested` and `include_related`: None as topics#show
    /// leaves them (on unless there is a next page), else as given.
    pub include_suggested: Option<bool>,
    /// Discourse::NotLoggedIn and InvalidAccess as raised, not turned into
    /// NotFound while detailed_404 is off (topics#show's rescue alone does
    /// that).
    pub raise_access_errors: bool,
    /// `params[:filter]`: the plugins' (discourse-post-voting's
    /// `activity`).
    pub filter: Option<String>,
    /// `print: true` (topics#show's print route): chunks of
    /// `print_chunk_size`.
    pub print: bool,
}

/// `TopicView.print_chunk_size`
pub const PRINT_CHUNK_SIZE: i64 = 1000;

/// `setup_filtered_posts`: which of the topic's posts the view streams.
/// Every query over them binds the topic id as $1, the visible post types
/// as $2 and the ignored user ids as $3.
#[derive(Debug, Default, Clone)]
struct PostFilter {
    /// `can_see_deleted_posts?(topic.category)`: unfiltered_posts is
    /// `with_deleted`.
    see_deleted: bool,
    /// `IgnoredUser.ignored_ids_for(user)`: their replies leave the stream.
    ignored: Vec<i32>,
    /// Deleted replies leave the stream too (a staff member without
    /// show_deleted, when there are some).
    hide_deleted: bool,
    /// A plugin's custom default scope (the before query phase), applied
    /// to the filtered posts and the page's.
    scope: Option<crate::plugins::PostScope>,
}

impl PostFilter {
    /// `unfiltered_posts`: the post types, and the deleted posts only for
    /// those who may see them.
    fn unfiltered(&self) -> &'static str {
        if self.see_deleted {
            "posts.topic_id = $1 AND posts.post_type = ANY($2)"
        } else {
            "posts.topic_id = $1 AND posts.post_type = ANY($2) AND posts.deleted_at IS NULL"
        }
    }

    /// `@predelete_filtered_posts`: less the ignored users' replies, as
    /// Rails' `where.not("user_id IN (?) AND posts.post_number != 1")`
    /// (which drops a post without a user too).
    fn predelete(&self) -> String {
        format!(
            "{} AND (cardinality($3::int[]) = 0 OR NOT (posts.user_id = ANY($3) AND posts.post_number <> 1))",
            self.unfiltered()
        )
    }

    /// `@filtered_posts`
    fn filtered(&self) -> String {
        let mut sql = self.predelete();
        if self.hide_deleted {
            sql.push_str(" AND (posts.deleted_at IS NULL OR posts.post_number = 1)");
        }
        sql.push_str(&self.scope_condition());
        sql
    }

    /// `apply_default_scope`'s condition, to append.
    fn scope_condition(&self) -> String {
        match &self.scope {
            Some(scope) => format!(" AND ({})", scope.condition),
            None => String::new(),
        }
    }

    /// `apply_default_scope`'s order: sort_order unless a plugin's.
    fn order(&self) -> &'static str {
        match self.scope.as_ref().and_then(|s| s.order.as_ref()) {
            Some(order) => order.asc,
            None => "sort_order",
        }
    }

    /// [`Self::order`] reversed.
    fn reverse_order(&self) -> &'static str {
        match self.scope.as_ref().and_then(|s| s.order.as_ref()) {
            Some(order) => order.desc,
            None => "sort_order DESC",
        }
    }

    /// A plugin orders the posts other than by sort_order.
    fn custom_order(&self) -> bool {
        self.scope.as_ref().is_some_and(|s| s.order.is_some())
    }

    /// `@contains_gaps`
    fn contains_gaps(&self) -> bool {
        !self.ignored.is_empty() || self.hide_deleted
    }
}

/// Runs of post ids a stream leaves out, each keyed by a shown post id.
pub type GapRuns = Vec<(i32, Vec<i32>)>;

/// lib/gaps.rb: the runs of `original` missing from `subset`, each keyed
/// by the subset's post after it (`before`), and what follows its last
/// post (`after`).
pub fn gaps(subset: &[i32], original: &[i32]) -> (GapRuns, GapRuns) {
    let mut before = Vec::new();
    let mut after = Vec::new();
    if subset.is_empty() {
        return (before, after);
    }
    let (mut i, mut j) = (0, 0);
    let mut current: Vec<i32> = Vec::new();
    while i < subset.len() {
        let e1 = subset[i];
        let e2 = original.get(j).copied();
        if Some(e1) == e2 {
            if !current.is_empty() {
                before.push((e1, std::mem::take(&mut current)));
            }
            i += 1;
        } else if let Some(e2) = e2 {
            current.push(e2);
        }
        j += 1;
        if i == subset.len() || j >= original.len() {
            break;
        }
    }
    if j < original.len() {
        after.push((subset[i - 1], original[j..].to_vec()));
    }
    (before, after)
}

pub struct TopicView<'a> {
    pub conn: &'a mut PgConnection,
    pub settings: &'a SiteSettings,
    pub i18n: &'a I18n,
    pub guardian: &'a Guardian,
    pub urls: &'a Urls<'a>,
    pub options: Options,
    /// `Topic.visible_post_types(user)`, set by render.
    pub post_types: Vec<i32>,
    /// `logo_small`'s url once read (`logo_small_url`); None to start.
    pub logo_small_url: Option<Option<String>>,
}

/// What the controller needs from the view besides the JSON.
pub struct Rendered {
    pub json: Value,
    pub slug: String,
    /// The page's image (`TopicView#image_url` and `#image_upload`), or
    /// what it would need that is not supported.
    pub page_image: Result<PageImage, &'static str>,
}

/// `TopicView#image_url` (cooked, schemaless) and `#image_upload`'s id.
#[derive(Debug, Default)]
pub struct PageImage {
    pub url: Option<String>,
    pub upload_id: Option<i64>,
}

impl TopicView<'_> {
    /// `@chunk_size` (and `@limit`): the print chunk for a print view.
    fn chunk_size(&self) -> i64 {
        if self.options.print {
            PRINT_CHUNK_SIZE
        } else {
            CHUNK_SIZE
        }
    }

    /// `TopicView.new` + `TopicViewSerializer`: the full document, or
    /// NotFound. `Redirect` when `page` is past the end.
    pub async fn render(&mut self, topic_id: i32) -> Result<Rendered, TopicViewError> {
        let (topic, extra) = self.find_topic(topic_id).await?;
        // check_and_raise_exceptions: a PM for a visitor is NotLoggedIn and
        // what can_see? refuses InvalidAccess, both of which topics#show
        // turns into a plain 404 while detailed_404 is off.
        let detailed_404 = self.settings.get("detailed_404")?.truthy();
        let pm = topic.archetype == "private_message";
        let detailed_404 = detailed_404 || self.options.raise_access_errors;
        if pm && self.guardian.is_anonymous() {
            return Err(if detailed_404 {
                TopicViewError::NotLoggedIn
            } else {
                TopicViewError::NotFound
            });
        }
        let mut viewer = self.load_viewer(topic.id).await?;
        if !viewer.can_see {
            return Err(if detailed_404 {
                TopicViewError::InvalidAccess
            } else {
                TopicViewError::NotFound
            });
        }
        let Some(slug) = topic.slug.clone() else {
            return Err(Unsupported("topics without a stored slug (Slug.for)").into());
        };

        let filter = viewer.filter.clone();
        let stream = self.filtered_post_stream(topic.id, &filter).await?;
        // discourse-post-voting's next_page, which topics#show calls first,
        // takes the last post of its order as the highest post number.
        let highest_post_number = if filter.custom_order() {
            self.last_filtered_post_number(topic.id, &filter).await?
        } else {
            self.highest_post_number(topic.id, &filter).await?
        };
        let post_number = self.options.post_number.unwrap_or(1).max(1);
        let page = if self.options.page > 1 {
            self.options.page
        } else {
            self.calculate_page(topic.id, post_number, &filter).await?
        };
        // filter_posts: post_number, then post_ids, then filter_post_number.
        let posts = match (
            self.options.post_number,
            &self.options.post_ids,
            self.options.filter_post_number,
        ) {
            (Some(_), _, _) => {
                self.filter_posts_near(topic.id, post_number, &filter)
                    .await?
            }
            (None, Some(ids), _) if !ids.is_empty() => {
                let ids = ids.clone();
                self.filter_posts_by_ids(topic.id, &ids, &filter).await?
            }
            (None, _, Some((number, asc))) => {
                self.filter_posts_by_post_number(topic.id, number, asc, &filter)
                    .await?
            }
            _ => self.filter_posts_paged(topic.id, page, &filter).await?,
        };
        // TopicView#gaps: the filtered stream against the unfiltered one.
        let gaps = if filter.contains_gaps() {
            let sql = format!(
                "SELECT id FROM posts WHERE {}{} ORDER BY {}",
                filter.unfiltered(),
                filter.scope_condition(),
                filter.order()
            );
            let unfiltered: Vec<i32> = sqlx::query_scalar(&sql)
                .bind(topic.id)
                .bind(&self.post_types)
                .fetch_all(&mut *self.conn)
                .await?;
            let ids: Vec<i32> = stream.iter().map(|(id, _)| *id).collect();
            let (before, after) = gaps(&ids, &unfiltered);
            let object = |runs: GapRuns| {
                Value::Object(
                    runs.into_iter()
                        .map(|(id, run)| (id.to_string(), json!(run)))
                        .collect(),
                )
            };
            (!before.is_empty() || !after.is_empty())
                .then(|| json!({"before": object(before), "after": object(after)}))
        } else {
            None
        };
        viewer.ignored_like_counts = self.ignored_like_counts(&posts).await?;
        // all_post_actions: the viewer's rows on the page's posts.
        viewer.taken = post_actions::taken_actions(
            &mut *self.conn,
            &posts.iter().map(|p| p.id).collect::<Vec<_>>(),
            self.guardian.user_id(),
        )
        .await?;
        let next_page = match (posts.last(), highest_post_number) {
            (Some(last), Some(highest)) if filter.custom_order() && highest != last.post_number => {
                Some(page + 1)
            }
            (Some(last), Some(highest)) if highest > last.post_number => Some(page + 1),
            _ => None,
        };

        let mut out = Map::new();
        let post_ids: Vec<i32> = posts.iter().map(|p| p.id).collect();
        crate::plugins::post_voting::refuse_trashed_topic(
            self.settings,
            extra.deleted_at.is_some(),
        )?;
        // TopicView.on_preload: discourse-post-voting's comments and votes.
        if crate::plugins::post_voting::is_post_voting(
            &mut *self.conn,
            self.settings,
            topic.id,
            &topic.archetype,
            topic.subtype.as_deref(),
        )
        .await?
        {
            viewer.post_voting = Some(
                crate::plugins::post_voting::Posts::load(
                    &mut *self.conn,
                    self.settings,
                    self.guardian,
                    self.urls.config.globals.relative_url_root(),
                    &post_ids,
                )
                .await?,
            );
        }
        let solved = self.solved_view(&topic, extra.deleted_at.is_some()).await?;
        let can_vote = self.topic_can_vote(&topic).await?;
        let serialized_posts = self
            .serialize_posts(&topic, &slug, &posts, &viewer, solved.as_ref(), can_vote)
            .await?;
        let mut post_stream = json!({"posts": serialized_posts, "stream": stream.iter().map(|(id, _)| *id).collect::<Vec<_>>()});
        if let Some(gaps) = gaps {
            post_stream["gaps"] = gaps;
        }
        out.insert("post_stream".into(), post_stream);
        out.insert(
            "timeline_lookup".into(),
            json!(timeline_lookup(&stream, 300)),
        );
        // related_messages and suggested messages for PM participants in
        // personal_message_enabled_groups; suggested topics otherwise.
        let pm_eligible = pm
            && self.guardian.is_authenticated()
            && self
                .guardian
                .in_setting_groups(self.settings, "personal_message_enabled_groups")?;
        // perform_show_response turns both off while there is a next page.
        let include_suggested = self
            .options
            .include_suggested
            .unwrap_or(next_page.is_none());
        if pm_eligible && include_suggested {
            out.insert(
                "related_messages".into(),
                self.related_messages(&topic).await?,
            );
        }
        if include_suggested {
            if pm {
                if pm_eligible {
                    out.insert(
                        "suggested_topics".into(),
                        self.suggested_messages(&topic).await?,
                    );
                    out.insert(
                        "suggested_group_name".into(),
                        self.suggested_group_name(&topic).await?,
                    );
                }
            } else {
                out.insert(
                    "suggested_topics".into(),
                    self.suggested_topics(&topic).await?,
                );
            }
        }
        let tagging = self.settings.get("tagging_enabled")?.truthy();
        if tagging && (!pm || self.guardian.can_tag_pms(self.settings)?) {
            let (tags, descriptions) = self.list_serializer().tags(topic.id).await?;
            out.insert("tags".into(), tags);
            out.insert("tags_descriptions".into(), descriptions);
        }
        let fancy_title = crate::topic_query::fancy_title(
            &mut *self.conn,
            self.settings,
            topic.id,
            &topic.title,
            topic.fancy_title.as_deref(),
        )
        .await?;
        out.insert("fancy_title".into(), json!(fancy_title));
        out.insert("id".into(), json!(topic.id));
        out.insert("title".into(), json!(topic.title));
        out.insert("posts_count".into(), json!(topic.posts_count));
        out.insert("created_at".into(), json!(time_json(topic.created_at)));
        out.insert("views".into(), json!(topic.views));
        out.insert("reply_count".into(), json!(topic.reply_count));
        out.insert("like_count".into(), json!(topic.like_count));
        out.insert(
            "last_posted_at".into(),
            json!(topic.last_posted_at.map(time_json)),
        );
        out.insert("visible".into(), json!(topic.visible));
        out.insert("closed".into(), json!(topic.closed));
        out.insert("archived".into(), json!(topic.archived));
        out.insert("has_summary".into(), json!(topic.has_summary));
        out.insert("archetype".into(), json!(topic.archetype));
        out.insert("slug".into(), json!(slug));
        out.insert("category_id".into(), json!(topic.category_id));
        out.insert("word_count".into(), json!(extra.word_count));
        out.insert("deleted_at".into(), json!(extra.deleted_at.map(time_json)));
        out.insert("user_id".into(), json!(topic.user_id));
        if self.settings.get("topic_featured_link_enabled")?.truthy() {
            out.insert("featured_link".into(), json!(topic.featured_link));
            if let Some(link) = topic.featured_link.as_deref().filter(|l| !l.is_empty()) {
                out.insert(
                    "featured_link_root_domain".into(),
                    json!(crate::topics::featured_link::root_domain(link)),
                );
            }
        }
        out.insert("pinned_globally".into(), json!(topic.pinned_globally));
        out.insert("pinned_at".into(), json!(topic.pinned_at.map(time_json)));
        out.insert(
            "pinned_until".into(),
            json!(extra.pinned_until.map(time_json)),
        );
        // image_url is the topic's (attributes_from_topic). The page's
        // TopicView#image_url and #image_upload: that image for the first
        // post, else the desired post's own (without thumbnails).
        let image_url = self.list_serializer().image_url(&topic).await?;
        let page_image = if post_number == 1 {
            if image_url.is_null() {
                self.og_image(topic.id).await?
            } else {
                Ok(PageImage {
                    url: image_url.as_str().map(str::to_string),
                    upload_id: topic.image_upload_id,
                })
            }
        } else {
            match posts
                .iter()
                .find(|p| i64::from(p.post_number) == post_number)
            {
                Some(p) => self.post_image(p.id).await?,
                None => Ok(PageImage::default()),
            }
        };
        out.insert("image_url".into(), image_url);
        out.insert("slow_mode_seconds".into(), json!(extra.slow_mode_seconds));
        if let Some(external_id) = &extra.external_id {
            out.insert("external_id".into(), json!(external_id));
        }
        if let Some(reason) = topic.visibility_reason_id {
            out.insert("visibility_reason_id".into(), json!(reason));
        }
        // `draft` stays nil here: topics#show loads it when it tracks the
        // visit.
        out.insert("draft".into(), Value::Null);
        out.insert("draft_key".into(), json!(format!("topic_{}", topic.id)));
        out.insert("draft_sequence".into(), json!(viewer.draft_sequence));
        if let Some(tu) = &viewer.topic_user {
            out.insert("posted".into(), json!(tu.posted));
        }
        // PinnedCheck with the viewer's topic_user.
        let unpinned = match (
            topic.pinned_at,
            viewer
                .topic_user
                .as_ref()
                .and_then(|tu| tu.cleared_pinned_at),
        ) {
            (Some(pinned_at), Some(cleared)) => Some(cleared > pinned_at),
            _ => None,
        };
        out.insert("unpinned".into(), json!(unpinned));
        out.insert(
            "pinned".into(),
            json!(topic.pinned_at.is_some() && unpinned != Some(true)),
        );
        if let Some(highest) = highest_post_number {
            out.insert(
                "current_post_number".into(),
                json!(post_number.min(i64::from(highest))),
            );
        }
        out.insert("highest_post_number".into(), json!(highest_post_number));
        if let Some(tu) = &viewer.topic_user {
            out.insert(
                "last_read_post_number".into(),
                json!(tu.last_read_post_number),
            );
            // filtered_post_id(last_read_post_number)
            let last_read_post_id: Option<i32> = match tu.last_read_post_number {
                Some(n) => {
                    let sql = format!(
                        "SELECT id FROM posts WHERE {} AND posts.post_number = $4 ORDER BY sort_order LIMIT 1",
                        filter.filtered()
                    );
                    sqlx::query_scalar(&sql)
                        .bind(topic.id)
                        .bind(&self.post_types)
                        .bind(&filter.ignored)
                        .bind(n)
                        .fetch_optional(&mut *self.conn)
                        .await?
                }
                None => None,
            };
            out.insert("last_read_post_id".into(), json!(last_read_post_id));
        }
        let deleted_by = match extra.deleted_by_id {
            Some(id) => {
                let logo_small_url = self.logo_small_url().await?;
                self.basic_user(id, logo_small_url.as_deref()).await?
            }
            None => Value::Null,
        };
        out.insert("deleted_by".into(), deleted_by);
        if let Some(has_deleted) = viewer.has_deleted {
            out.insert("has_deleted".into(), json!(has_deleted));
        }
        let topic_actions = self
            .actions_summary(posts.is_empty(), &viewer, posts.first())
            .await?;
        out.insert("actions_summary".into(), topic_actions.clone());
        // is_warning: a message that is a moderator's warning.
        if pm && topic.subtype.as_deref() == Some("moderator_warning") {
            out.insert("is_warning".into(), json!(true));
        }
        out.insert("chunk_size".into(), json!(self.chunk_size()));
        out.insert("bookmarked".into(), json!(!viewer.bookmarks.is_empty()));
        if pm {
            out.insert(
                "message_archived".into(),
                json!(self.message_archived(topic.id).await?),
            );
        }
        out.insert("topic_timer".into(), self.topic_timer(topic.id).await?);
        if crate::emoji::has_emoji_code(&topic.title) {
            out.insert(
                "unicode_title".into(),
                json!(self.settings.emojis().gsub_to_unicode(&topic.title)),
            );
        }
        // MessageBus.last_id("/topic/:id"): no message bus yet.
        out.insert("message_bus_last_id".into(), json!(0));
        let (participants, participant_count) = self.participants(topic.id, &post_ids).await?;
        out.insert("participant_count".into(), json!(participant_count));
        if pm {
            out.insert(
                "pm_with_non_human_user".into(),
                json!(self.pm_with_non_human_user(topic.id).await?),
            );
        }
        if self.guardian.is_staff() && viewer.queue_enabled {
            // ReviewableQueuedPost.viewable_by(user).where(topic_id:).pending
            let (joins, clause) = match crate::reviewables::viewable_by(
                &mut *self.conn,
                self.settings,
                self.guardian,
            )
            .await?
            {
                Some(v) => (v.joins, v.clause),
                None => ("", "TRUE".to_string()),
            };
            let count: i64 = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM reviewables{joins} WHERE reviewables.type = 'ReviewableQueuedPost' \
                 AND reviewables.topic_id = $1 AND reviewables.status = 0 AND {clause}"
            ))
            .bind(topic.id)
            .fetch_one(&mut *self.conn)
            .await?;
            out.insert("queued_posts_count".into(), json!(count));
        }
        out.insert("show_read_indicator".into(), json!(false));
        // requested_group_name: a membership request's message, named for
        // the owners of the group it asks to join.
        let requested: Option<Option<String>> = sqlx::query_scalar(
            "SELECT tcf.value FROM topic_custom_fields tcf JOIN topics t ON t.id = tcf.topic_id \
             WHERE tcf.topic_id = $1 AND tcf.name = 'requested_group_id' \
               AND t.archetype = 'private_message' ORDER BY tcf.id LIMIT 1",
        )
        .bind(topic.id)
        .fetch_optional(&mut *self.conn)
        .await?;
        if let Some(Some(group_id)) = requested {
            let name: Option<String> = sqlx::query_scalar(
                "SELECT g.name FROM groups g JOIN group_users gu ON gu.group_id = g.id \
                 WHERE g.id = $1 AND gu.user_id = $2 AND gu.owner LIMIT 1",
            )
            .bind(crate::ruby::to_i(&group_id) as i32)
            .bind(self.guardian.user_id().unwrap_or(0))
            .fetch_optional(&mut *self.conn)
            .await?;
            out.insert("requested_group_name".into(), json!(name));
        }
        let thumbnails = self.thumbnails(&topic, true).await?;
        out.insert("thumbnails".into(), thumbnails);
        // include_user_last_posted_at?: a topic user, in slow mode.
        if let Some(tu) = viewer
            .topic_user
            .as_ref()
            .filter(|_| extra.slow_mode_seconds > 0)
        {
            out.insert(
                "user_last_posted_at".into(),
                json!(tu.last_posted_at.map(time_json)),
            );
        }
        let until = match extra.slow_mode_seconds > 0 {
            true => self.slow_mode_enabled_until(topic.id).await?,
            false => Value::Null,
        };
        out.insert("slow_mode_enabled_until".into(), until);
        if extra.slow_mode_seconds > 0 {
            self.slow_mode_rules(topic.id, &mut out).await?;
        }
        out.insert(
            "details".into(),
            self.details(&topic, participants, &viewer, &topic_actions)
                .await?,
        );
        if self.guardian.is_authenticated() && viewer.queue_enabled {
            // TopicPendingPostSerializer: id, the payload's raw, created_at.
            let pending: Vec<(i64, Option<String>, NaiveDateTime)> = sqlx::query_as(
                "SELECT id, payload->>'raw', created_at FROM reviewables \
                 WHERE type = 'ReviewableQueuedPost' AND status = 0 \
                 AND target_created_by_id = $1 AND topic_id = $2 ORDER BY created_at ASC",
            )
            .bind(self.guardian.user_id())
            .bind(topic.id)
            .fetch_all(&mut *self.conn)
            .await?;
            let pending: Vec<Value> = pending
                .into_iter()
                .map(|(id, raw, created_at)| {
                    json!({"id": id, "raw": raw, "created_at": time_json(created_at)})
                })
                .collect();
            out.insert("pending_posts".into(), Value::Array(pending));
        }
        out.insert(
            "bookmarks".into(),
            json!(viewer
                .bookmarks
                .iter()
                .map(|b| json!({
                    "id": b.id, "bookmarkable_id": b.bookmarkable_id, "bookmarkable_type": b.bookmarkable_type,
                    "reminder_at": b.reminder_at.map(time_json), "name": b.name,
                    "auto_delete_preference": b.auto_delete_preference, "post_number": b.post_number,
                }))
                .collect::<Vec<_>>()),
        );
        self.board_memberships(topic.id, &mut out).await?;
        crate::plugins::ai::ai_bot::keys::topic_view_keys(
            &mut *self.conn,
            self.settings,
            self.i18n,
            self.guardian,
            topic.id,
            &mut out,
        )
        .await?;
        if let Some(assign) = crate::plugins::assign::keys::TopicView::load(
            &mut *self.conn,
            self.settings,
            self.guardian,
            topic.id,
            topic.category_id,
            &[],
        )
        .await?
        {
            let logo = self.logo_small_url().await?;
            let cx = crate::plugins::assign::keys::Cx {
                settings: self.settings,
                urls: self.urls,
                logo: logo.as_deref(),
            };
            assign.topic_keys(&cx, self.guardian, &mut out)?;
        }
        if viewer.post_voting.is_some() {
            self.post_voting_topic_keys(topic.id, &mut out).await?;
        }
        if let Some(solved) = &solved {
            self.solved_topic_keys(solved, &slug, &viewer, &mut out)
                .await?;
        }
        if crate::plugins::reactions::enabled(self.settings)? {
            out.insert(
                "valid_reactions".into(),
                crate::plugins::reactions::Reactions::load(self.settings)?.valid_json(),
            );
        }
        if crate::plugins::templates::enabled(self.settings)? {
            crate::plugins::templates::topic_view_keys(
                &mut *self.conn,
                self.settings,
                topic.id,
                self.guardian.user_id(),
                &mut out,
            )
            .await?;
        }
        if let Some(can_vote) = can_vote {
            crate::plugins::topic_voting::topic_view_keys(
                &mut *self.conn,
                self.guardian,
                topic.id,
                can_vote,
                &mut out,
            )
            .await?;
        }
        // The installed plugins' keys (add_to_serializer(:topic_view)).
        let mut ctx = crate::plugin_api::Ctx {
            conn: &mut *self.conn,
            settings: self.settings,
            i18n: self.i18n,
            base_path: self.urls.config.globals.relative_url_root(),
        };
        crate::plugin_api::topic_view_fields(&mut ctx, self.guardian, topic.id, &mut out).await?;

        Ok(Rendered {
            json: Value::Object(out),
            slug,
            page_image,
        })
    }

    /// The guardian's view of the topic and the viewer's rows, loaded
    /// before anything is serialized. Sets `post_types`.
    async fn load_viewer(&mut self, topic_id: i32) -> Result<Viewer, TopicViewError> {
        self.post_types = self.guardian.visible_post_types(self.settings)?;
        let ctx = TopicCtx::load(&mut *self.conn, self.settings, self.guardian, topic_id)
            .await?
            .ok_or(TopicViewError::NotFound)?;
        let secure_category_ids = self
            .guardian
            .secure_category_ids(&mut *self.conn, self.settings)
            .await?;
        let can_see =
            self.guardian
                .can_see_topic(self.settings, &ctx, true, &secure_category_ids)?;
        let action_types = ActionTypes::load(&mut *self.conn).await?;
        let mut viewer = Viewer {
            can_see,
            secure_category_ids,
            topic_user: None,
            read_post_numbers: Vec::new(),
            bookmarks: Vec::new(),
            taken: HashMap::new(),
            can_post_anywhere: false,
            can_create_post: false,
            action_types,
            draft_sequence: None,
            queue_enabled: false,
            has_deleted: None,
            ignored_like_counts: HashMap::new(),
            filter: PostFilter::default(),
            post_voting: None,
            ctx,
        };
        if can_see {
            viewer.filter.scope = crate::plugins::topic_view_post_scope(
                &mut *self.conn,
                self.settings,
                &viewer.ctx,
                self.options.filter.as_deref(),
                self.options.post_ids.is_some(),
            )
            .await?;
        }
        let Some(uid) = self.guardian.user_id() else {
            return Ok(viewer);
        };
        if !can_see {
            return Ok(viewer);
        }
        // setup_filtered_posts: ignored users' replies leave the stream,
        // then (last, so has_deleted? counts only what showing them adds)
        // the deleted replies a staff member didn't ask to see.
        viewer.filter.ignored = sqlx::query_scalar(
            "SELECT ignored_user_id FROM ignored_users ig JOIN users u ON u.id = ig.ignored_user_id \
             WHERE ig.user_id = $1 AND ig.ignored_user_id <> $1 AND NOT u.admin AND NOT u.moderator",
        )
        .bind(uid)
        .fetch_all(&mut *self.conn)
        .await?;
        if self.guardian.can_see_deleted(self.settings)? {
            viewer.filter.see_deleted = true;
            let sql = format!(
                "SELECT EXISTS (SELECT 1 FROM posts WHERE {} AND posts.deleted_at IS NOT NULL \
                 AND posts.post_number > 1)",
                viewer.filter.predelete()
            );
            let has_deleted: bool = sqlx::query_scalar(&sql)
                .bind(topic_id)
                .bind(&self.post_types)
                .bind(&viewer.filter.ignored)
                .fetch_one(&mut *self.conn)
                .await?;
            viewer.filter.hide_deleted = has_deleted && !self.options.show_deleted;
            viewer.has_deleted = Some(has_deleted);
        }
        viewer.topic_user = sqlx::query_as(
            "SELECT posted, last_read_post_number, notification_level, notifications_reason_id, \
                    cleared_pinned_at, last_posted_at \
             FROM topic_users WHERE topic_id = $1 AND user_id = $2 LIMIT 1",
        )
        .bind(topic_id)
        .bind(uid)
        .fetch_optional(&mut *self.conn)
        .await?;
        if viewer.topic_user.is_some() {
            viewer.read_post_numbers = sqlx::query_scalar(
                "SELECT post_number FROM post_timings WHERE topic_id = $1 AND user_id = $2",
            )
            .bind(topic_id)
            .bind(uid)
            .fetch_all(&mut *self.conn)
            .await?;
        }
        viewer.bookmarks = sqlx::query_as(
            "SELECT bookmarks.id, bookmarks.bookmarkable_id, bookmarks.bookmarkable_type, bookmarks.reminder_at, \
                    bookmarks.name, bookmarks.auto_delete_preference, posts.post_number \
             FROM bookmarks \
             LEFT JOIN posts ON posts.id = bookmarks.bookmarkable_id AND bookmarks.bookmarkable_type = 'Post' \
             LEFT JOIN topics ON (topics.id = bookmarks.bookmarkable_id AND bookmarks.bookmarkable_type = 'Topic') \
                              OR (topics.id = posts.topic_id) \
             WHERE bookmarks.user_id = $1 AND (topics.id = $2 OR posts.topic_id = $2) \
               AND posts.deleted_at IS NULL AND topics.deleted_at IS NULL ORDER BY bookmarks.id",
        )
        .bind(i64::from(uid))
        .bind(topic_id)
        .fetch_all(&mut *self.conn)
        .await?;
        viewer.can_post_anywhere = self
            .guardian
            .can_create_post_anywhere(&mut *self.conn, self.settings)
            .await?;
        viewer.can_create_post =
            self.guardian
                .can_create_post(self.settings, &viewer.ctx, viewer.can_post_anywhere)?;
        let sequence: Option<i64> = sqlx::query_scalar(
            "SELECT sequence FROM draft_sequences WHERE user_id = $1 AND draft_key = $2",
        )
        .bind(uid)
        .bind(format!("topic_{topic_id}"))
        .fetch_optional(&mut *self.conn)
        .await?;
        viewer.draft_sequence = Some(sequence.unwrap_or(0));
        viewer.queue_enabled = self.queue_enabled(&viewer.ctx).await?;
        Ok(viewer)
    }

    /// `PostSerializer.new(post, scope: guardian)` outside a topic view: no
    /// `read`; link counts when asked for (update sets
    /// `single_post_link_counts`); `raw` and `draft_sequence` for posts#create
    /// and posts#update (render_post_json with add_raw: false has neither).
    /// `with_viewer_actions`: the viewer's own actions on the post (`acted`,
    /// `can_undo`), as posts#show gives the serializer; without them, as
    /// serialize_data does for a list of posts (the posts feed), the
    /// serializer sees none.
    pub async fn serialize_single_post(
        &mut self,
        post_id: i32,
        with_link_counts: bool,
        with_raw_and_draft_sequence: bool,
        with_viewer_actions: bool,
    ) -> Result<Value, TopicViewError> {
        let sql = format!("{} WHERE id = $1", Self::POST_SQL);
        let post: PostRow = sqlx::query_as(&sql)
            .bind(post_id)
            .fetch_optional(&mut *self.conn)
            .await?
            .ok_or(TopicViewError::NotFound)?;
        let (topic, topic_extra) = self.find_topic(post.topic_id).await?;
        let mut viewer = self.load_viewer(topic.id).await?;
        crate::plugins::post_voting::refuse_trashed_topic(
            self.settings,
            topic_extra.deleted_at.is_some(),
        )?;
        if crate::plugins::post_voting::is_post_voting(
            &mut *self.conn,
            self.settings,
            topic.id,
            &topic.archetype,
            topic.subtype.as_deref(),
        )
        .await?
        {
            viewer.post_voting = Some(crate::plugins::post_voting::Posts::outside_topic_view());
        }
        viewer.ignored_like_counts = self
            .ignored_like_counts(std::slice::from_ref(&post))
            .await?;
        if with_viewer_actions {
            viewer.taken =
                post_actions::taken_actions(&mut *self.conn, &[post.id], self.guardian.user_id())
                    .await?;
        }
        let Some(slug) = topic.slug.clone() else {
            return Err(Unsupported("topics without a stored slug (Slug.for)").into());
        };
        let raw: String = sqlx::query_scalar("SELECT raw FROM posts WHERE id = $1")
            .bind(post_id)
            .fetch_one(&mut *self.conn)
            .await?;
        let solved = self
            .solved_view(&topic, topic_extra.deleted_at.is_some())
            .await?;
        let can_vote = self.topic_can_vote(&topic).await?;
        let mut serialized = self
            .serialize_posts(
                &topic,
                &slug,
                std::slice::from_ref(&post),
                &viewer,
                solved.as_ref(),
                can_vote,
            )
            .await?;
        let Some(Value::Object(mut p)) = serialized.pop() else {
            return Err(TopicViewError::NotFound);
        };
        p.shift_remove("read");
        if !with_link_counts {
            p.shift_remove("link_counts");
        } else if let Some(Value::Array(links)) = p.get_mut("link_counts") {
            // single_post_link_counts: TopicLink.counts_for's rows as they
            // are, a missing title nil (the topic view's leave it out).
            for link in links.iter_mut().filter_map(Value::as_object_mut) {
                link.entry("title").or_insert(Value::Null);
            }
        }
        // Without a topic view the reviewable lookup finds nothing as nil.
        if p.get("reviewable_id") == Some(&json!(0)) {
            p.insert("reviewable_id".into(), Value::Null);
        }
        // include_raw?: a hidden post's raw is for staff and its author.
        let raw_visible = !post.hidden
            || self.guardian.is_staff()
            || (self.guardian.user_id().is_some() && self.guardian.user_id() == post.user_id);
        if with_raw_and_draft_sequence {
            if raw_visible {
                p.insert("raw".into(), json!(raw));
            }
            p.insert("draft_sequence".into(), json!(viewer.draft_sequence));
        }
        Ok(Value::Object(p))
    }

    /// `NewPostManager.queue_enabled? || reply_posting_review_required?`:
    /// the settings and watched words that send posts to review. Plugin
    /// handlers (which also enable it) aren't ported.
    async fn queue_enabled(&mut self, ctx: &TopicCtx) -> Result<bool, TopicViewError> {
        let s = self.settings;
        let tl0 = crate::guardian::auto_groups::TRUST_LEVEL_0;
        if s.get("approve_post_count")?.to_i() > 0
            || !s.group_ids("approve_unless_allowed_groups")?.contains(&tl0)
            || !s
                .group_ids("approve_new_topics_unless_allowed_groups")?
                .contains(&tl0)
            || s.get("approve_unless_staged")?.truthy()
        {
            return Ok(true);
        }
        // WatchedWord.actions[:require_approval] = 3 (4 is flag)
        let watched: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM watched_words WHERE action = 3)")
                .fetch_one(&mut *self.conn)
                .await?;
        if watched {
            return Ok(true);
        }
        // guardian.reply_posting_review_required?(topic.category), for a
        // signed-in viewer (the only kind this is asked for).
        if let Some(category_id) = ctx.category_id {
            return Ok(crate::posting::validate::posting_review_required(
                &mut *self.conn,
                self.guardian,
                category_id,
                crate::posting::validate::REVIEW_REPLY,
            )
            .await?);
        }
        Ok(false)
    }

    /// TopicListSerializer#logo_small_url, read once per view.
    async fn logo_small_url(&mut self) -> Result<Option<String>, TopicListError> {
        if let Some(url) = &self.logo_small_url {
            return Ok(url.clone());
        }
        let url = self.list_serializer().logo_small_url().await?;
        self.logo_small_url = Some(url.clone());
        Ok(url)
    }

    fn list_serializer(&mut self) -> TopicListSerializer<'_> {
        TopicListSerializer {
            conn: &mut *self.conn,
            settings: self.settings,
            i18n: self.i18n,
            guardian: self.guardian,
            urls: self.urls,
            more_topics_url: None,
            category_id: None,
            group_id: None,
            prefetched: Default::default(),
        }
    }

    /// `Post#image_url` (`UrlHelper.cook_url(image_upload.url, local: true)`)
    /// with the post's image upload id; what only the page needs is
    /// refused there.
    /// `og_image_upload` and `og_image_url`: the topic's generated card,
    /// while the setting is on and the topic eligible.
    async fn og_image(
        &mut self,
        topic_id: i32,
    ) -> Result<Result<PageImage, &'static str>, TopicViewError> {
        if !self.settings.get("generate_topic_og_image")?.truthy()
            || crate::og_image::eligible(&mut *self.conn, self.settings, topic_id).await?
                != Some(true)
        {
            return Ok(Ok(PageImage::default()));
        }
        let row: Option<(i64, String, bool)> = sqlx::query_as(
            "SELECT u.id::bigint, u.url, u.secure FROM topics t JOIN uploads u ON u.id = t.og_image_upload_id \
             WHERE t.id = $1",
        )
        .bind(topic_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some((id, url, secure)) = row else {
            return Ok(Ok(PageImage::default()));
        };
        if secure && self.settings.get("secure_uploads")?.truthy() {
            return Ok(Err("secure uploads"));
        }
        if self.urls.config.globals.cdn_url().is_some() {
            return Ok(Err("topic images behind a CDN"));
        }
        Ok(Ok(PageImage {
            url: Some(crate::topic_list::cook_topic_image(self.urls, &url)?),
            upload_id: Some(id),
        }))
    }

    async fn post_image(
        &mut self,
        post_id: i32,
    ) -> Result<Result<PageImage, &'static str>, TopicViewError> {
        let row: Option<(i64, String, bool)> = sqlx::query_as(
            "SELECT u.id::bigint, u.url, u.secure FROM posts p JOIN uploads u ON u.id = p.image_upload_id \
             WHERE p.id = $1",
        )
        .bind(post_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some((id, url, secure)) = row else {
            return Ok(Ok(PageImage::default()));
        };
        if secure && self.settings.get("secure_uploads")?.truthy() {
            return Ok(Err("secure uploads"));
        }
        if self.urls.config.globals.cdn_url().is_some() {
            return Ok(Err("topic images behind a CDN"));
        }
        Ok(Ok(PageImage {
            url: Some(crate::topic_list::cook_topic_image(self.urls, &url)?),
            upload_id: Some(id),
        }))
    }

    /// boards' `add_to_serializer(:topic_view, :board_memberships)`, on by
    /// default since Discourse 7d003898b28 and inherited by
    /// WebHookTopicViewSerializer: the topic's cards
    /// (Boards::TopicBoardMemberships, not ported), so a topic on a board
    /// is refused.
    pub(crate) async fn board_memberships(
        &mut self,
        topic_id: i32,
        out: &mut Map<String, Value>,
    ) -> Result<(), TopicViewError> {
        if !self.settings.get("boards_enabled")?.truthy() {
            return Ok(());
        }
        let carded: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM discourse_kanban_cards WHERE topic_id = $1)",
        )
        .bind(i64::from(topic_id))
        .fetch_one(&mut *self.conn)
        .await?;
        if carded {
            return Err(TopicViewError::Unsupported(crate::Unsupported(
                "a topic's board memberships (boards)",
            )));
        }
        out.insert("board_memberships".into(), json!([]));
        Ok(())
    }

    /// TopicViewSerializer#thumbnails: `topic.thumbnail_info(enqueue_if_missing:
    /// true, extra_sizes:)`, the extra sizes being the request theme's
    /// topic_thumbnail_sizes (the default theme and its components, as
    /// the pages resolve it), refused when there are any. A web hook's
    /// serializer has no request, so `request_theme` false: no extra sizes.
    pub(crate) async fn thumbnails(
        &mut self,
        topic: &TopicRow,
        request_theme: bool,
    ) -> Result<Value, TopicViewError> {
        #[derive(sqlx::FromRow)]
        struct Original {
            url: String,
            filesize: i64,
            width: Option<i32>,
            height: Option<i32>,
            secure: bool,
        }
        #[derive(sqlx::FromRow)]
        struct Record {
            max_width: i32,
            max_height: i32,
            width: Option<i32>,
            height: Option<i32>,
            url: Option<String>,
        }
        let Some(upload_id) = topic.image_upload_id else {
            return Ok(Value::Null);
        };
        let original: Option<Original> = sqlx::query_as(
            "SELECT url, filesize, width, height, secure FROM uploads WHERE id = $1",
        )
        .bind(upload_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some(original) = original else {
            return Ok(Value::Null);
        };
        if original.filesize >= self.settings.get("max_image_size_kb")?.to_i() * 1024 {
            return Ok(Value::Null);
        }
        let (Some(width), Some(height)) = (original.width, original.height) else {
            return Ok(Value::Null);
        };
        if request_theme {
            let theme_ids = crate::svg_sprite::transform_ids(
                &mut *self.conn,
                Some(self.settings.get("default_theme_id")?.to_i()),
            )
            .await?;
            let sized: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM theme_modifier_sets WHERE theme_id = ANY($1) \
                 AND topic_thumbnail_sizes IS NOT NULL AND topic_thumbnail_sizes <> '{}')",
            )
            .bind(&theme_ids)
            .fetch_one(&mut *self.conn)
            .await?;
            if sized {
                return Err(Unsupported("theme topic thumbnail sizes").into());
            }
        }
        if original.secure && self.settings.get("secure_uploads")?.truthy() {
            return Err(Unsupported("secure uploads in topic thumbnails").into());
        }
        let records: Vec<Record> = sqlx::query_as(
            "SELECT tt.max_width, tt.max_height, oi.width, oi.height, oi.url \
             FROM topic_thumbnails tt LEFT JOIN optimized_images oi ON oi.id = tt.optimized_image_id \
             WHERE tt.upload_id = $1 AND tt.max_width = $2 AND tt.max_height = $3 ORDER BY tt.id",
        )
        .bind(upload_id)
        .bind(crate::optimized_images::SHARE_THUMBNAIL_SIZE.0)
        .bind(crate::optimized_images::SHARE_THUMBNAIL_SIZE.1)
        .fetch_all(&mut *self.conn)
        .await?;
        if self.settings.get("create_thumbnails")?.truthy()
            && records.is_empty()
            && crate::owned_schema::set_once(
                &mut *self.conn,
                &format!("generate_topic_thumbnail_enqueue_{}_[]", topic.id),
                60,
            )
            .await?
        {
            crate::jobs::enqueue(
                &mut *self.conn,
                "generate_topic_thumbnails",
                json!({"topic_id": topic.id, "extra_sizes": []}),
            )
            .await?;
        }
        // Always the original, then filtered_topic_thumbnails' successful
        // ones (Topic.thumbnail_sizes: the share size alone).
        let mut infos = vec![(width, height, original.url, json!(null), json!(null))];
        for r in records {
            if let (Some(w), Some(h), Some(url)) = (r.width, r.height, r.url) {
                infos.push((w, h, url, json!(r.max_width), json!(r.max_height)));
            }
        }
        // `sort_by! { -width * height }`
        infos.sort_by_key(|(w, h, ..)| -(i64::from(*w) * i64::from(*h)));
        let mut out = Vec::with_capacity(infos.len());
        for (width, height, url, max_width, max_height) in infos {
            out.push(json!({
                "max_width": max_width,
                "max_height": max_height,
                "width": width,
                "height": height,
                "url": crate::topic_list::cook_topic_image(self.urls, &url)?,
            }));
        }
        Ok(Value::Array(out))
    }

    /// `Topic.with_deleted.find_by(id:)`.
    async fn find_topic(&mut self, id: i32) -> Result<(TopicRow, TopicExtra), TopicViewError> {
        let sql = format!("SELECT {TOPIC_COLUMNS} FROM topics WHERE topics.id = $1");
        let topic: Option<TopicRow> = sqlx::query_as(&sql)
            .bind(id)
            .fetch_optional(&mut *self.conn)
            .await?;
        let Some(topic) = topic else {
            return Err(TopicViewError::NotFound);
        };
        let extra: TopicExtra = sqlx::query_as(
            "SELECT word_count, deleted_at, deleted_by_id, pinned_until, slow_mode_seconds, external_id \
             FROM topics WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&mut *self.conn)
        .await?;
        Ok((topic, extra))
    }

    /// `filtered_post_stream`: every streamed post id with its age in days.
    async fn filtered_post_stream(
        &mut self,
        topic_id: i32,
        filter: &PostFilter,
    ) -> Result<Vec<(i32, i32)>, TopicViewError> {
        let sql = format!(
            "SELECT id, (EXTRACT(EPOCH FROM now() - posts.created_at) / 86400)::INT AS days_ago \
             FROM posts WHERE {} ORDER BY {}",
            filter.filtered(),
            filter.order()
        );
        Ok(sqlx::query_as(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .fetch_all(&mut *self.conn)
            .await?)
    }

    /// `@filtered_posts.last.post_number`: the last post of the order.
    async fn last_filtered_post_number(
        &mut self,
        topic_id: i32,
        filter: &PostFilter,
    ) -> Result<Option<i32>, TopicViewError> {
        let sql = format!(
            "SELECT post_number FROM posts WHERE {} ORDER BY {} LIMIT 1",
            filter.filtered(),
            filter.reverse_order()
        );
        Ok(sqlx::query_scalar(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .fetch_optional(&mut *self.conn)
            .await?)
    }

    /// `highest_post_number`: the filtered posts' largest post number.
    async fn highest_post_number(
        &mut self,
        topic_id: i32,
        filter: &PostFilter,
    ) -> Result<Option<i32>, TopicViewError> {
        let sql = format!(
            "SELECT MAX(post_number) FROM posts WHERE {}",
            filter.filtered()
        );
        Ok(sqlx::query_scalar(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .fetch_one(&mut *self.conn)
            .await?)
    }

    /// `calculate_page`: the page holding post_number, counted over the
    /// unfiltered posts.
    async fn calculate_page(
        &mut self,
        topic_id: i32,
        post_number: i64,
        filter: &PostFilter,
    ) -> Result<i64, TopicViewError> {
        let sql = format!(
            "SELECT count(*) FROM posts WHERE {} AND posts.post_number <= $3",
            filter.unfiltered()
        );
        let count: i64 = sqlx::query_scalar(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(post_number)
            .fetch_one(&mut *self.conn)
            .await?;
        Ok(((count - 1).max(0) / self.chunk_size()) + 1)
    }

    const POST_SQL: &'static str = "SELECT id, user_id, topic_id, post_number, cooked, created_at, updated_at, \
        reply_to_post_number, reply_count, quote_count, incoming_link_count, reads, score, post_type, \
        hidden, hidden_reason_id, user_deleted, reply_to_user_id, edit_reason, wiki, reply_quoted, \
        public_version, action_code, like_count, hidden_at, locked_by_id, deleted_at, deleted_by_id, version, \
        notify_user_count, off_topic_count, inappropriate_count, spam_count, illegal_count, \
        notify_moderators_count, via_email, qa_vote_count FROM posts";

    /// `filter_posts_paged`: chunk `page` of the filtered posts.
    async fn filter_posts_paged(
        &mut self,
        topic_id: i32,
        page: i64,
        filter: &PostFilter,
    ) -> Result<Vec<PostRow>, TopicViewError> {
        let sql = format!(
            "SELECT id FROM posts WHERE {} ORDER BY {} OFFSET $4 LIMIT $5",
            filter.filtered(),
            filter.order()
        );
        let ids: Vec<i32> = sqlx::query_scalar(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .bind(self.chunk_size() * (page - 1).max(0))
            .bind(self.chunk_size())
            .fetch_all(&mut *self.conn)
            .await?;
        self.filter_posts_by_ids(topic_id, &ids, filter).await
    }

    /// `get_sort_order`: the post's, deleted or not, else the nearest
    /// post's.
    async fn get_sort_order(
        &mut self,
        topic_id: i32,
        post_number: i64,
    ) -> Result<Option<i32>, TopicViewError> {
        let exact: Option<i32> = sqlx::query_scalar(
            "SELECT sort_order FROM posts WHERE post_number = $2 AND topic_id = $1 LIMIT 1",
        )
        .bind(topic_id)
        .bind(post_number as i32)
        .fetch_optional(&mut *self.conn)
        .await?
        .flatten();
        if exact.is_some() {
            return Ok(exact);
        }
        Ok(sqlx::query_scalar(
            "SELECT sort_order FROM posts WHERE topic_id = $1 ORDER BY abs(post_number - $2) LIMIT 1",
        )
        .bind(topic_id)
        .bind(post_number as i32)
        .fetch_optional(&mut *self.conn)
        .await?
        .flatten())
    }

    /// `filter_posts_near`: up to 5 posts before the target's sort order,
    /// then forward to fill the chunk, then further back if still short.
    async fn filter_posts_near(
        &mut self,
        topic_id: i32,
        post_number: i64,
        filter: &PostFilter,
    ) -> Result<Vec<PostRow>, TopicViewError> {
        if filter.custom_order() {
            return self
                .filter_posts_near_in_order(topic_id, post_number, filter)
                .await;
        }
        let chunk = self.chunk_size();
        let before = (chunk / 4).max(1);
        let Some(sort_order) = self.get_sort_order(topic_id, post_number).await? else {
            return Ok(Vec::new());
        };

        let ids_where = |cmp: &str, order: &str| {
            format!(
                "SELECT id FROM posts WHERE {} AND posts.sort_order {cmp} $4 \
                 ORDER BY sort_order {order} OFFSET $5 LIMIT $6",
                filter.filtered()
            )
        };
        let mut ids: Vec<i32> = sqlx::query_scalar(&ids_where("<", "DESC"))
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .bind(sort_order)
            .bind(0i64)
            .bind(before)
            .fetch_all(&mut *self.conn)
            .await?;
        let before_len = ids.len() as i64;
        let after: Vec<i32> = sqlx::query_scalar(&ids_where(">=", "ASC"))
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .bind(sort_order)
            .bind(0i64)
            .bind(chunk - before_len)
            .fetch_all(&mut *self.conn)
            .await?;
        ids.extend(after);
        if (ids.len() as i64) < chunk {
            let more: Vec<i32> = sqlx::query_scalar(&ids_where("<", "DESC"))
                .bind(topic_id)
                .bind(&self.post_types)
                .bind(&filter.ignored)
                .bind(sort_order)
                .bind(before_len)
                .bind(chunk - ids.len() as i64)
                .fetch_all(&mut *self.conn)
                .await?;
            ids.extend(more);
        }
        self.filter_posts_by_ids(topic_id, &ids, filter).await
    }

    /// discourse-post-voting's `filter_posts_near` for a plugin's order:
    /// the chunk around the post's row in that order (5 rows before it,
    /// 14 after), shifted to fit at either end; the first rows when the
    /// post isn't in the stream.
    async fn filter_posts_near_in_order(
        &mut self,
        topic_id: i32,
        post_number: i64,
        filter: &PostFilter,
    ) -> Result<Vec<PostRow>, TopicViewError> {
        let sql = format!(
            "SELECT id, post_number FROM posts WHERE {} ORDER BY {}",
            filter.filtered(),
            filter.order()
        );
        let rows: Vec<(i32, i32)> = sqlx::query_as(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .fetch_all(&mut *self.conn)
            .await?;
        let window = near_window(&rows, post_number.max(1), self.chunk_size());
        let ids: Vec<i32> = rows
            .iter()
            .enumerate()
            .filter(|(i, _)| window.contains(&(*i as i64 + 1)))
            .map(|(_, (id, _))| *id)
            .collect();
        self.filter_posts_by_ids(topic_id, &ids, filter).await
    }

    /// `filter_posts_by_post_number`: up to a chunk of the filtered posts
    /// after the post's sort order (`asc`), else before it, nearest last.
    async fn filter_posts_by_post_number(
        &mut self,
        topic_id: i32,
        post_number: i64,
        asc: bool,
        filter: &PostFilter,
    ) -> Result<Vec<PostRow>, TopicViewError> {
        let Some(sort_order) = self.get_sort_order(topic_id, post_number).await? else {
            return Ok(Vec::new());
        };
        let (cmp, order) = if asc {
            (">", filter.order())
        } else {
            ("<", filter.reverse_order())
        };
        let sql = format!(
            "SELECT id FROM posts WHERE {} AND posts.sort_order {cmp} $4 \
             ORDER BY {order} LIMIT $5",
            filter.filtered()
        );
        let ids: Vec<i32> = sqlx::query_scalar(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(&filter.ignored)
            .bind(sort_order)
            .bind(self.chunk_size())
            .fetch_all(&mut *self.conn)
            .await?;
        let mut posts = self.filter_posts_by_ids(topic_id, &ids, filter).await?;
        if !asc {
            posts.reverse();
        }
        Ok(posts)
    }

    /// `filter_posts_by_ids`: the topic's posts among `ids` of the visible
    /// types in sort order, deleted ones for those who may see them.
    async fn filter_posts_by_ids(
        &mut self,
        topic_id: i32,
        ids: &[i32],
        filter: &PostFilter,
    ) -> Result<Vec<PostRow>, TopicViewError> {
        let sql = format!(
            "{} WHERE {}{} AND posts.id = ANY($3) ORDER BY {}",
            Self::POST_SQL,
            filter.unfiltered(),
            filter.scope_condition(),
            filter.order()
        );
        Ok(sqlx::query_as(&sql)
            .bind(topic_id)
            .bind(&self.post_types)
            .bind(ids)
            .fetch_all(&mut *self.conn)
            .await?)
    }

    /// `ignored_user_like_counts`: for the viewer, each post's likes by
    /// users they ignore (`user.ignored_user_ids`, staff among them).
    async fn ignored_like_counts(
        &mut self,
        posts: &[PostRow],
    ) -> Result<HashMap<i32, i64>, TopicViewError> {
        let Some(uid) = self.guardian.user_id() else {
            return Ok(HashMap::new());
        };
        let ids: Vec<i32> = posts.iter().map(|p| p.id).collect();
        let rows: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT pa.post_id, count(*) FROM post_actions pa \
             WHERE pa.post_id = ANY($1) AND pa.post_action_type_id = 2 AND pa.deleted_at IS NULL \
               AND pa.user_id IN (SELECT u.id FROM ignored_users ig JOIN users u ON u.id = ig.ignored_user_id \
                                  WHERE ig.user_id = $2) \
             GROUP BY pa.post_id",
        )
        .bind(&ids)
        .bind(uid)
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// TopicView#actions_summary: every topic flag type with a zero count
    /// and whether the viewer may flag the first post with it.
    async fn actions_summary(
        &mut self,
        no_posts: bool,
        viewer: &Viewer,
        first_loaded: Option<&PostRow>,
    ) -> Result<Value, TopicViewError> {
        if no_posts {
            return Ok(json!([]));
        }
        // topic.first_post: the loaded page may start later.
        let first: Option<PostRow> = match first_loaded {
            Some(p) if p.post_number == 1 => Some(p.clone()),
            _ => {
                let sql = format!(
                    "{} WHERE topic_id = $1 AND post_number = 1 AND deleted_at IS NULL",
                    Self::POST_SQL
                );
                sqlx::query_as(&sql)
                    .bind(viewer.ctx.id)
                    .fetch_optional(&mut *self.conn)
                    .await?
            }
        };
        // The first post as the guardian sees it, for every flag type.
        let first = match (first, self.guardian.is_authenticated()) {
            (Some(post), true) => {
                let ctx = self.post_ctx(&post).await?;
                Some((post, ctx))
            }
            _ => None,
        };
        let mut out = Vec::new();
        for id in &viewer.action_types.topic_flag_ids {
            let key = viewer
                .action_types
                .types
                .iter()
                .find(|(_, i)| i == id)
                .map(|(k, _)| k.as_str())
                .unwrap_or_default();
            let can_act = match &first {
                Some((post, ctx)) => {
                    let can_see_post =
                        self.guardian
                            .can_see_post(self.settings, ctx, viewer.can_see)?;
                    self.guardian.post_can_act(
                        self.settings,
                        &viewer.action_types,
                        (key, *id),
                        &ActOpts {
                            topic: &viewer.ctx,
                            post: ctx,
                            taken: None,
                            can_see_post,
                            author_missing: post.user_id.is_none(),
                        },
                    )?
                }
                _ => false,
            };
            out.push(json!({"id": id, "count": 0, "hidden": false, "can_act": can_act}));
        }
        Ok(Value::Array(out))
    }

    /// The guardian's view of a post row.
    async fn post_ctx(&mut self, post: &PostRow) -> Result<PostCtx, TopicViewError> {
        let author_staff: bool = match post.user_id {
            Some(id) => sqlx::query_scalar("SELECT admin OR moderator FROM users WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *self.conn)
                .await?
                .unwrap_or(false),
            None => false,
        };
        Ok(Self::post_ctx_with(post, author_staff))
    }

    /// post_ctx with the author's staff flag already known.
    fn post_ctx_with(post: &PostRow, author_staff: bool) -> PostCtx {
        PostCtx {
            id: post.id,
            user_id: post.user_id,
            post_number: post.post_number,
            post_type: post.post_type,
            hidden: post.hidden,
            hidden_at: post.hidden_at,
            locked_by_id: post.locked_by_id,
            deleted_at: post.deleted_at,
            user_deleted: post.user_deleted,
            wiki: post.wiki,
            created_at: post.created_at,
            author_staff,
        }
    }

    /// `topic.public_topic_timer` through TopicTimerSerializer; a timer
    /// publishing to a category the viewer can't see is left out.
    async fn topic_timer(&mut self, topic_id: i32) -> Result<Value, TopicViewError> {
        let Some(timer) = crate::topic_timer::public_topic_timer(self.conn, topic_id).await? else {
            return Ok(Value::Null);
        };
        if timer.status_type == crate::topic_timer::types::PUBLISH_TO_CATEGORY {
            let visible = match timer.category_id {
                Some(id) => {
                    crate::onebox::can_see_category(self.conn, self.settings, self.guardian, id)
                        .await?
                }
                None => false,
            };
            if !visible {
                return Ok(Value::Null);
            }
        }
        Ok(timer.serialize())
    }

    /// slow_mode_allowed_groups, slow_mode_notice, its raw for who may
    /// moderate the topic, and slow_mode_restricted.
    async fn slow_mode_rules(
        &mut self,
        topic_id: i32,
        out: &mut Map<String, Value>,
    ) -> Result<(), TopicViewError> {
        let (s, g) = (self.settings, self.guardian);
        let Some(ctx) = TopicCtx::load(&mut *self.conn, s, g, topic_id).await? else {
            return Err(TopicViewError::NotFound);
        };
        let secure = g.secure_category_ids(&mut *self.conn, s).await?;
        let can_see = g.can_see_topic(s, &ctx, true, &secure)?;
        let ids = ctx.slow_mode_groups.as_deref().unwrap_or_default();
        let groups: Vec<Value> = crate::topic_slow_mode::visible_groups(&mut *self.conn, g, ids)
            .await?
            .into_iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect();
        let notice: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT notice, cooked_notice FROM topic_slow_modes WHERE topic_id = $1",
        )
        .bind(topic_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let (raw, cooked) = notice.unwrap_or_default();
        out.insert("slow_mode_allowed_groups".into(), json!(groups));
        out.insert("slow_mode_notice".into(), json!(cooked));
        if g.is_staff() || g.can_perform_action_available_to_group_moderators(s, can_see)? {
            out.insert("slow_mode_notice_raw".into(), json!(raw));
        }
        out.insert(
            "slow_mode_restricted".into(),
            json!(!g.can_reply_in_slow_mode(s, &ctx)?),
        );
        Ok(())
    }

    /// The clear_slow_mode timer's execute_at, if any (status_type 9).
    async fn slow_mode_enabled_until(&mut self, topic_id: i32) -> Result<Value, TopicViewError> {
        let at: Option<NaiveDateTime> = sqlx::query_scalar(
            "SELECT execute_at FROM topic_timers WHERE timerable_id = $1 AND type = 'TopicTimer' AND status_type = 9 AND deleted_at IS NULL \
             ORDER BY id LIMIT 1",
        )
        .bind(topic_id)
        .fetch_optional(&mut *self.conn)
        .await?;
        Ok(json!(at.map(time_json)))
    }

    /// `post_counts_by_user` (top 24 by post count) joined with users, and
    /// `participant_count`.
    async fn participants(
        &mut self,
        topic_id: i32,
        _post_ids: &[i32],
    ) -> Result<(Vec<(PostUser, i64)>, i64), TopicViewError> {
        let counts: Vec<(i32, i64)> = sqlx::query_as(
            "SELECT user_id, count(*) AS count_all FROM posts \
             WHERE topic_id = $1 AND post_type = ANY($2) AND user_id IS NOT NULL \
               AND deleted_at IS NULL AND action_code IS NULL \
             GROUP BY user_id ORDER BY count_all DESC LIMIT 24",
        )
        .bind(topic_id)
        .bind(&self.post_types)
        .fetch_all(&mut *self.conn)
        .await?;
        let ids: Vec<i32> = counts.iter().map(|(id, _)| *id).collect();
        let users: Vec<PostUser> = sqlx::query_as(
            "SELECT id, username, name, uploaded_avatar_id, primary_group_id, flair_group_id, admin, moderator, \
                    trust_level, title, suspended_till FROM users WHERE id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *self.conn)
        .await?;
        let participants: Vec<(PostUser, i64)> = counts
            .iter()
            .filter_map(|(id, n)| users.iter().find(|u| u.id == *id).map(|u| (u.clone(), *n)))
            .collect();
        // participant_count: with a full page of 24, count distinct posters
        // (the topic's cached participant_count only for huge topics).
        let count = if participants.len() == 24 {
            let posts_count: i32 =
                sqlx::query_scalar("SELECT posts_count FROM topics WHERE id = $1")
                    .bind(topic_id)
                    .fetch_one(&mut *self.conn)
                    .await?;
            if posts_count > 500 {
                sqlx::query_scalar::<_, i32>("SELECT participant_count FROM topics WHERE id = $1")
                    .bind(topic_id)
                    .fetch_one(&mut *self.conn)
                    .await? as i64
            } else {
                sqlx::query_scalar::<_, i64>(
                    "SELECT count(DISTINCT user_id) FROM posts WHERE topic_id = $1 AND deleted_at IS NULL AND post_type = ANY($2)",
                )
                .bind(topic_id)
                .bind(&self.post_types)
                .fetch_one(&mut *self.conn)
                .await?
            }
        } else {
            participants.len() as i64
        };
        Ok((participants, count))
    }

    /// TopicViewDetailsSerializer: `can_edit` and `notification_level`,
    /// then every `can_*` the guardian grants (`true` only), participants,
    /// created_by and last_poster.
    async fn details(
        &mut self,
        topic: &TopicRow,
        participants: Vec<(PostUser, i64)>,
        viewer: &Viewer,
        topic_actions: &Value,
    ) -> Result<Value, TopicViewError> {
        let logo_small_url = self.logo_small_url().await?;
        let group_ids: Vec<i32> = participants
            .iter()
            .flat_map(|(u, _)| [u.primary_group_id, u.flair_group_id])
            .flatten()
            .collect();
        let groups = crate::groups::load(&mut *self.conn, &group_ids).await?;
        let enable_names = self.settings.get("enable_names")?.truthy();
        let g = self.guardian;
        let s = self.settings;
        let ctx = &viewer.ctx;
        let can_see = viewer.can_see;
        let mut out = Map::new();
        let can_edit =
            g.is_authenticated() && g.can_edit_topic(s, ctx, can_see, viewer.can_post_anywhere)?;
        out.insert("can_edit".into(), json!(can_edit));
        let tu = viewer.topic_user.as_ref();
        out.insert(
            "notification_level".into(),
            json!(tu.map(|tu| tu.notification_level).unwrap_or(1)),
        );
        if let Some(tu) = tu {
            out.insert(
                "notifications_reason_id".into(),
                json!(tu.notifications_reason_id),
            );
        }
        if g.is_authenticated() {
            let group_mod_action =
                g.can_perform_action_available_to_group_moderators(s, can_see)?;
            let can_create_post_on_topic =
                g.can_create_post_on_topic(s, ctx, viewer.can_post_anywhere)?;
            // can_flag_topic: any topic-level action the viewer may take.
            let can_flag_topic = topic_actions
                .as_array()
                .is_some_and(|a| a.iter().any(|x| x["can_act"] == json!(true)));
            let can_recover = g
                .can_recover_topic(&mut *self.conn, s, ctx, &viewer.secure_category_ids)
                .await?;
            let can_permanently_delete =
                s.get("can_permanently_delete")?.truthy() && g.is_admin() && ctx.trashed();
            let flags: [(&str, bool); 20] = [
                (
                    "can_move_posts",
                    !g.is_silenced()
                        && group_mod_action
                        && (g.is_staff() || !ctx.private_message()),
                ),
                ("can_delete", g.can_delete_topic(s, ctx)?),
                ("can_permanently_delete", can_permanently_delete),
                ("can_recover", can_recover),
                (
                    "can_remove_allowed_users",
                    g.can_remove_allowed_users(ctx, None, 0, can_see),
                ),
                ("can_invite_to", g.can_invite_to(s, ctx, can_see)?),
                (
                    "can_invite_via_email",
                    g.can_invite_via_email(s, ctx, can_see)?,
                ),
                ("can_create_post", can_see && can_create_post_on_topic),
                ("can_reply_as_new_topic", g.can_reply_as_new_topic()),
                ("can_flag_topic", can_flag_topic),
                (
                    "can_convert_topic",
                    g.can_convert_topic(s, ctx, viewer.can_create_post)?,
                ),
                ("can_review_topic", g.can_review_topic(s, can_see)?),
                (
                    "can_edit_tags",
                    !can_edit && g.can_edit_tags(s, ctx, can_edit, viewer.can_create_post)?,
                ),
                ("can_publish_page", g.can_publish_page(s, ctx, can_see)?),
                ("can_close_topic", group_mod_action),
                ("can_archive_topic", group_mod_action),
                ("can_split_merge_topic", group_mod_action),
                ("can_edit_staff_notes", group_mod_action),
                (
                    "can_toggle_topic_visibility",
                    g.can_moderate(can_see) || group_mod_action,
                ),
                ("can_pin_unpin_topic", group_mod_action),
            ];
            for (key, granted) in flags {
                if granted {
                    out.insert(key.into(), json!(true));
                }
            }
            if g.can_banner_topic(ctx) {
                out.insert("can_banner_topic".into(), json!(true));
            }
            if group_mod_action {
                out.insert("can_moderate_category".into(), json!(true));
            }
            // can_remove_allowed_users?(topic, scope.user): staff, TL2
            // creators, or any non-creator participant of a 2+ user PM.
            let can_remove_self = g.can_remove_allowed_users(ctx, None, 0, can_see)
                || (ctx.private_message()
                    && ctx.pm_member
                    && ctx.recipients > 1
                    && ctx.user_id != g.user_id());
            if can_remove_self {
                out.insert("can_remove_self_id".into(), json!(g.user_id()));
            }
        }
        if !participants.is_empty() {
            let mut list = Vec::with_capacity(participants.len());
            for (user, post_count) in &participants {
                let mut p = Map::new();
                p.insert("id".into(), json!(user.id));
                p.insert("username".into(), json!(user.username));
                if enable_names {
                    p.insert("name".into(), json!(user.name));
                }
                // Hash-wrapped users take the class-level template.
                p.insert(
                    "avatar_template".into(),
                    json!(avatar::class_avatar_template(
                        self.urls,
                        &user.username,
                        user.uploaded_avatar_id
                    )?),
                );
                p.insert("post_count".into(), json!(post_count));
                let primary = user.primary_group_id.and_then(|id| groups.get(&id));
                let flair = user.flair_group_id.and_then(|id| groups.get(&id));
                p.insert(
                    "primary_group_name".into(),
                    json!(primary.map(|g| g.name.clone())),
                );
                p.insert("flair_name".into(), json!(flair.map(|g| g.name.clone())));
                p.insert(
                    "flair_url".into(),
                    json!(flair.map(|g| g.flair_url()).transpose()?.flatten()),
                );
                p.insert(
                    "flair_color".into(),
                    json!(flair.and_then(|g| g.flair_color.clone())),
                );
                p.insert(
                    "flair_bg_color".into(),
                    json!(flair.and_then(|g| g.flair_bg_color.clone())),
                );
                p.insert("flair_group_id".into(), json!(user.flair_group_id));
                if user.admin {
                    p.insert("admin".into(), json!(true));
                }
                if user.moderator {
                    p.insert("moderator".into(), json!(true));
                }
                p.insert("trust_level".into(), json!(user.trust_level));
                list.push(Value::Object(p));
            }
            out.insert("participants".into(), Value::Array(list));
        }
        if ctx.private_message() {
            out.insert(
                "allowed_users".into(),
                self.allowed_users(topic.id, logo_small_url.as_deref())
                    .await?,
            );
            out.insert(
                "allowed_groups".into(),
                self.allowed_groups(topic.id).await?,
            );
        }
        let created_by = match topic.user_id {
            Some(id) => self.basic_user(id, logo_small_url.as_deref()).await?,
            None => Value::Null,
        };
        out.insert("created_by".into(), created_by);
        out.insert(
            "last_poster".into(),
            self.basic_user(topic.last_post_user_id, logo_small_url.as_deref())
                .await?,
        );
        let links = self.links(topic.id).await?;
        if !links.is_empty() {
            out.insert("links".into(), Value::Array(links));
        }
        Ok(Value::Object(out))
    }

    /// `TopicLink.topic_map`, by TopicLinkSerializer: the topic's clicked
    /// links, the most clicked first, without those in posts or to topics
    /// the viewer can't see.
    async fn links(&mut self, topic_id: i32) -> Result<Vec<Value>, TopicViewError> {
        let secure = self
            .guardian
            .secure_category_ids(&mut *self.conn, self.settings)
            .await?;
        let post_types = self.guardian.visible_post_types(self.settings)?;
        #[derive(sqlx::FromRow)]
        struct Link {
            url: String,
            title: Option<String>,
            internal: bool,
            reflection: Option<bool>,
            domain: String,
            user_id: Option<i32>,
            clicks: i64,
        }
        let links: Vec<Link> = sqlx::query_as(
            "SELECT ftl.url, COALESCE(ft.title, ftl.title) AS title, ftl.internal, ftl.reflection, \
                    ftl.domain, MIN(ftl.user_id) AS user_id, SUM(ftl.clicks) AS clicks \
             FROM topic_links ftl \
             JOIN posts source_posts ON ftl.post_id = source_posts.id \
             LEFT JOIN topics ft ON ftl.link_topic_id = ft.id \
             LEFT JOIN categories c ON c.id = ft.category_id \
             LEFT JOIN posts target_posts ON ftl.link_post_id = target_posts.id \
             WHERE ftl.topic_id = $1 \
               AND source_posts.deleted_at IS NULL \
               AND source_posts.post_type = ANY($2) \
               AND ($3 OR source_posts.hidden = false) \
               AND ft.deleted_at IS NULL \
               AND (ft.id IS NULL OR ft.visible = true) \
               AND (ft.category_id IS NULL OR c.id IS NOT NULL) \
               AND (ftl.internal = false OR ft.id IS NOT NULL) \
               AND (ftl.link_post_id IS NULL OR (target_posts.id IS NOT NULL AND target_posts.deleted_at IS NULL)) \
               AND (ftl.link_post_id IS NULL OR target_posts.post_type = ANY($2)) \
               AND ($3 OR ftl.link_post_id IS NULL OR target_posts.hidden = false) \
               AND (ftl.extension IS NULL OR ftl.extension NOT IN ('png', 'jpg', 'gif')) \
               AND COALESCE(ft.archetype, 'regular') <> 'private_message' \
               AND ftl.clicks > 0 \
               AND (NOT COALESCE(c.read_restricted, false) OR c.id = ANY($4)) \
             GROUP BY ftl.url, ft.title, ftl.title, ftl.link_topic_id, ftl.reflection, ftl.internal, ftl.domain \
             ORDER BY SUM(ftl.clicks) DESC, count(*) DESC LIMIT 51",
        )
        .bind(topic_id)
        .bind(&post_types)
        .bind(self.guardian.is_staff())
        .bind(&secure)
        .fetch_all(&mut *self.conn)
        .await?;
        if links.is_empty() {
            return Ok(Vec::new());
        }
        let store = crate::file_store::FileStore::for_site(self.urls.config, self.settings)
            .map_err(crate::AppError::from)?;
        let https = self.settings.get("force_https")?.truthy();
        Ok(links
            .into_iter()
            .map(|l| {
                let mut out = Map::new();
                let url = match l.url.strip_prefix("http://") {
                    Some(rest) if l.internal && https => format!("https://{rest}"),
                    _ => l.url.clone(),
                };
                out.insert("url".into(), json!(url));
                out.insert("title".into(), json!(l.title));
                out.insert("internal".into(), json!(l.internal));
                out.insert("attachment".into(), json!(store.has_been_uploaded(&l.url)));
                out.insert("reflection".into(), json!(l.reflection));
                out.insert("clicks".into(), json!(l.clicks));
                if let Some(user_id) = l.user_id {
                    out.insert("user_id".into(), json!(user_id));
                }
                out.insert("domain".into(), json!(l.domain));
                // MiniSuffix.domain
                out.insert("root_domain".into(), json!(psl::domain_str(&l.domain)));
                Value::Object(out)
            })
            .collect())
    }

    fn avatar(
        &self,
        user: &PostUser,
        logo_small_url: Option<&str>,
    ) -> Result<String, TopicViewError> {
        Ok(avatar::avatar_template(
            self.urls,
            user.id,
            &user.username,
            user.uploaded_avatar_id,
            logo_small_url,
        )?)
    }

    /// BasicUserSerializer: id, username, name (enable_names), avatar_template.
    async fn basic_user(
        &mut self,
        id: i32,
        logo_small_url: Option<&str>,
    ) -> Result<Value, TopicViewError> {
        let user: Option<PostUser> = sqlx::query_as(
            "SELECT id, username, name, uploaded_avatar_id, primary_group_id, flair_group_id, admin, moderator, \
                    trust_level, title, suspended_till FROM users WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *self.conn)
        .await?;
        let Some(user) = user else {
            return Ok(Value::Null);
        };
        let mut out = Map::new();
        out.insert("id".into(), json!(user.id));
        out.insert("username".into(), json!(user.username));
        if self.settings.get("enable_names")?.truthy() {
            out.insert("name".into(), json!(user.name));
        }
        out.insert(
            "avatar_template".into(),
            json!(self.avatar(&user, logo_small_url)?),
        );
        Ok(Value::Object(out))
    }

    /// PostSerializer for each post of the chunk.
    async fn serialize_posts(
        &mut self,
        topic: &TopicRow,
        slug: &str,
        posts: &[PostRow],
        viewer: &Viewer,
        solved: Option<&crate::plugins::solved::TopicView>,
        can_vote: Option<bool>,
    ) -> Result<Vec<Value>, TopicViewError> {
        let logo_small_url = self.logo_small_url().await?;
        let enable_names = self.settings.get("enable_names")?.truthy();
        let suppress_reply_when_quoting =
            self.settings.get("suppress_reply_when_quoting")?.truthy();
        let can_permanently_delete = self.settings.get("can_permanently_delete")?.truthy();

        let user_ids: Vec<i32> = posts
            .iter()
            .filter_map(|p| p.user_id)
            .chain(posts.iter().filter_map(|p| p.reply_to_user_id))
            .collect();
        let users: Vec<PostUser> = sqlx::query_as(
            "SELECT id, username, name, uploaded_avatar_id, primary_group_id, flair_group_id, admin, moderator, \
                    trust_level, title, suspended_till FROM users WHERE id = ANY($1)",
        )
        .bind(&user_ids)
        .fetch_all(&mut *self.conn)
        .await?;
        let group_ids: Vec<i32> = users
            .iter()
            .flat_map(|u| [u.primary_group_id, u.flair_group_id])
            .flatten()
            .collect();
        let groups = crate::groups::load(&mut *self.conn, &group_ids).await?;
        let user = |id: Option<i32>| id.and_then(|id| users.iter().find(|u| u.id == id));

        // TopicView#mentioned_users, serialized with enable_user_status: each
        // post's mentions in order, the unknown ones left out.
        let mut mentioned: HashMap<i32, Vec<i32>> = HashMap::new();
        if self.settings.get("enable_user_status")?.truthy() {
            let mut by_post = Vec::with_capacity(posts.len());
            for post in posts {
                by_post.push((post.id, crate::pretty_text::extract_mentions(&post.cooked)?));
            }
            let usernames: Vec<&String> = by_post.iter().flat_map(|(_, m)| m).collect();
            let found: Vec<(i32, String)> = sqlx::query_as(
                "SELECT id, username_lower FROM users WHERE username_lower = ANY($1)",
            )
            .bind(&usernames)
            .fetch_all(&mut *self.conn)
            .await?;
            for (post_id, names) in by_post {
                let users = names
                    .iter()
                    .filter_map(|n| found.iter().find(|(_, u)| u == n).map(|(id, _)| *id))
                    .collect();
                mentioned.insert(post_id, users);
            }
        }

        // PostSerializer#mentioned_users' BasicUserSerializer gets no scope
        // (Guardian.new decides a silenced user's), #user_status the
        // viewer's.
        let mentioned_ids: Vec<i32> = mentioned.values().flatten().copied().collect();
        let mentioned_statuses = crate::users::status::visible(
            &mut *self.conn,
            self.settings,
            &Guardian::anonymous(),
            &mentioned_ids,
        )
        .await?;
        let poster_ids: Vec<i32> = posts.iter().filter_map(|p| p.user_id).collect();
        let poster_statuses = crate::users::status::visible(
            &mut *self.conn,
            self.settings,
            self.guardian,
            &poster_ids,
        )
        .await?;

        // discourse-reactions' preload_post_reactions for the page, with the
        // viewer's likes and whether they may still undo them.
        let reactions = if crate::plugins::reactions::enabled(self.settings)? {
            let settings = crate::plugins::reactions::Reactions::load(self.settings)?;
            let ids: Vec<i32> = posts.iter().map(|p| p.id).collect();
            // post.post_actions, whatever the page loaded for itself.
            let rows: Vec<(i32, i32, chrono::NaiveDateTime)> = match self.guardian.user_id() {
                Some(uid) => {
                    sqlx::query_as(
                        "SELECT post_id, user_id, created_at FROM post_actions \
                         WHERE post_id = ANY($1) AND user_id = $2 AND post_action_type_id = 2 \
                           AND deleted_at IS NULL",
                    )
                    .bind(&ids)
                    .bind(uid)
                    .fetch_all(&mut *self.conn)
                    .await?
                }
                None => Vec::new(),
            };
            let mut likes = HashMap::new();
            for (post_id, user_id, created_at) in rows {
                let can_undo = self.guardian.can_delete_post_action(
                    self.settings,
                    &viewer.ctx,
                    user_id,
                    created_at,
                    crate::post_actions::LIKE,
                )?;
                likes.insert(post_id, crate::plugins::reactions::ViewerLike { can_undo });
            }
            Some(
                crate::plugins::reactions::PostsData::load(
                    &mut *self.conn,
                    &settings,
                    &ids,
                    self.guardian.user_id(),
                    &likes,
                )
                .await?,
            )
        } else {
            None
        };
        // discourse-poll's polls for the page (Poll.preload!).
        let polls = if crate::plugins::poll::enabled(self.settings)? {
            let ids: Vec<i32> = posts.iter().map(|p| p.id).collect();
            Some(
                crate::plugins::poll::PostsData::load(
                    &mut *self.conn,
                    self.urls,
                    &ids,
                    self.guardian.user_id(),
                )
                .await?,
            )
        } else {
            None
        };
        // discourse-cakeday's posters' join dates and birthdays.
        let cakeday = crate::plugins::cakeday::PostsData::load(
            &mut *self.conn,
            self.settings,
            self.guardian,
            &posts.iter().filter_map(|p| p.user_id).collect::<Vec<_>>(),
        )
        .await?;
        // The page's per-post rows, each read once for every post.
        let post_ids: Vec<i32> = posts.iter().map(|p| p.id).collect();
        // discourse-assign's posts' assignments (TopicView.on_preload).
        let assign = crate::plugins::assign::keys::TopicView::load(
            &mut *self.conn,
            self.settings,
            self.guardian,
            topic.id,
            topic.category_id,
            &post_ids,
        )
        .await?;
        // discourse-ai's, of the bots' posts.
        let ai_posts = crate::plugins::ai::ai_bot::keys::PostsData::load(
            &mut *self.conn,
            self.settings,
            &post_ids,
        )
        .await?;
        // discourse-policy's keys for the page.
        let policies = if crate::plugins::policy::enabled(self.settings)? {
            Some(
                crate::plugins::policy::PostsData::load(
                    &mut *self.conn,
                    self.settings,
                    self.urls,
                    self.guardian,
                    &post_ids,
                )
                .await?,
            )
        } else {
            None
        };
        // badges_granted: UserBadge.for_post_header_badges.
        let mut badges_granted = crate::badges_view::BadgesView {
            conn: &mut *self.conn,
            settings: self.settings,
            i18n: self.i18n,
            guardian: self.guardian,
            urls: self.urls,
            base_path: self.urls.config.globals.relative_url_root(),
        }
        .badges_granted(&posts.iter().map(|p| (p.id, p.user_id)).collect::<Vec<_>>())
        .await?;
        let mut link_counts = self.link_counts(&post_ids).await?;
        let custom_fields = PostFields::load(&mut *self.conn, &post_ids).await?;
        // post_notice_created_by_users, for staff: the real users who wrote
        // the posts' staff notices, as BasicUserSerializer has them.
        let mut notice_creators: HashMap<i64, Value> = HashMap::new();
        if self.guardian.is_staff() {
            let mut ids: Vec<i32> = post_ids
                .iter()
                .filter_map(|id| custom_fields.notice(*id))
                .filter_map(|n| n["created_by_user_id"].as_i64())
                .filter_map(|id| i32::try_from(id).ok())
                .collect();
            ids.sort_unstable();
            ids.dedup();
            let real: Vec<i32> = sqlx::query_scalar(
                "SELECT id FROM users WHERE id = ANY($1) AND id > 0 \
                   AND NOT EXISTS (SELECT 1 FROM anonymous_users a WHERE a.user_id = users.id)",
            )
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
            for id in real {
                let user = self.basic_user(id, logo_small_url.as_deref()).await?;
                notice_creators.insert(i64::from(id), user);
            }
        }
        // @user_custom_fields: User.custom_fields_for_ids over the posts'
        // users, for the fields User.allowed_user_custom_fields allows.
        let user_custom_fields = {
            let allowed =
                crate::review_list::allowed_user_custom_fields(self.settings, self.guardian)?;
            let user_ids: Vec<i32> = posts.iter().filter_map(|p| p.user_id).collect();
            let mut by_user: HashMap<i32, Map<String, Value>> = HashMap::new();
            if !allowed.is_empty() {
                let rows: Vec<(i32, String, Option<String>)> = sqlx::query_as(
                    "SELECT user_id, name, value FROM user_custom_fields \
                     WHERE user_id = ANY($1) AND name = ANY($2)",
                )
                .bind(&user_ids)
                .bind(&allowed)
                .fetch_all(&mut *self.conn)
                .await?;
                for (user_id, name, value) in rows {
                    let fields = by_user.entry(user_id).or_default();
                    // append_custom_field: a repeated name becomes a list.
                    match fields.get_mut(&name) {
                        None => {
                            fields.insert(name, json!(value));
                        }
                        Some(Value::Array(list)) => list.push(json!(value)),
                        Some(first) => *first = json!([first.take(), value]),
                    }
                }
            }
            by_user
        };
        let reviewable_counts = if self
            .guardian
            .can_review_topic(self.settings, viewer.can_see)?
        {
            Some(reviewable_counts(&mut *self.conn, &post_ids).await?)
        } else {
            None
        };
        let mut out = Vec::with_capacity(posts.len());
        for post in posts {
            let u = user(post.user_id);
            let g = self.guardian;
            // BasicPostSerializer#cooked_hidden
            let cooked_hidden = post.hidden && !g.is_staff();
            let s = self.settings;
            let ctx = Self::post_ctx_with(post, u.is_some_and(|u| u.admin || u.moderator));
            let yours = match g.user_id() {
                Some(uid) => post.user_id == Some(uid),
                None => post.user_id.is_none(),
            };
            let can_see_post = g.can_see_post(s, &ctx, viewer.can_see)?;
            let taken = viewer.taken.get(&post.id);
            let badges_granted = badges_granted.remove(&post.id).unwrap_or_default();

            let mut p = Map::new();
            p.insert("id".into(), json!(post.id));
            if enable_names {
                p.insert("name".into(), json!(u.and_then(|u| u.name.clone())));
            }
            p.insert("username".into(), json!(u.map(|u| u.username.clone())));
            let avatar = match u {
                Some(u) => Some(self.avatar(u, logo_small_url.as_deref())?),
                None => None,
            };
            p.insert("avatar_template".into(), json!(avatar));
            p.insert("created_at".into(), json!(time_json(post.created_at)));
            if cooked_hidden {
                let mine = g.user_id().is_some() && g.user_id() == post.user_id;
                let message = if mine {
                    self.i18n
                        .t_with("flagging.you_must_edit", &[("path", "/my/messages")])
                } else {
                    self.i18n.t("flagging.user_must_edit").map(str::to_string)
                };
                p.insert("cooked".into(), json!(message));
                p.insert("cooked_hidden".into(), json!(true));
            } else {
                p.insert("cooked".into(), json!(post.cooked));
            }
            p.insert("post_number".into(), json!(post.post_number));
            p.insert("post_type".into(), json!(post.post_type));
            p.insert("posts_count".into(), json!(topic.posts_count));
            p.insert("updated_at".into(), json!(time_json(post.updated_at)));
            p.insert("reply_count".into(), json!(post.reply_count));
            p.insert(
                "reply_to_post_number".into(),
                json!(post.reply_to_post_number),
            );
            p.insert("quote_count".into(), json!(post.quote_count));
            p.insert(
                "incoming_link_count".into(),
                json!(post.incoming_link_count),
            );
            p.insert("reads".into(), json!(post.reads));
            p.insert("readers_count".into(), json!((post.reads - 1).max(0)));
            p.insert(
                "score".into(),
                match post.score {
                    Some(s) => json!(s),
                    None => json!(0),
                },
            );
            p.insert("yours".into(), json!(yours));
            p.insert("topic_id".into(), json!(topic.id));
            p.insert("topic_slug".into(), json!(slug));
            if enable_names {
                p.insert(
                    "display_username".into(),
                    json!(u.and_then(|u| u.name.clone())),
                );
            }
            let primary = u
                .and_then(|u| u.primary_group_id)
                .and_then(|id| groups.get(&id));
            let flair = u
                .and_then(|u| u.flair_group_id)
                .and_then(|id| groups.get(&id));
            p.insert(
                "primary_group_name".into(),
                json!(primary.map(|g| g.name.clone())),
            );
            p.insert("flair_name".into(), json!(flair.map(|g| g.name.clone())));
            p.insert(
                "flair_url".into(),
                json!(flair.map(|g| g.flair_url()).transpose()?.flatten()),
            );
            p.insert(
                "flair_bg_color".into(),
                json!(flair.and_then(|g| g.flair_bg_color.clone())),
            );
            p.insert(
                "flair_color".into(),
                json!(flair.and_then(|g| g.flair_color.clone())),
            );
            p.insert(
                "flair_group_id".into(),
                json!(u.and_then(|u| u.flair_group_id)),
            );
            p.insert("badges_granted".into(), json!(badges_granted));
            p.insert(
                "version".into(),
                // Hidden revisions are for staff (can_view_hidden_post_revisions?).
                json!(if post.hidden && !g.is_staff() {
                    1
                } else if g.is_staff() {
                    post.version
                } else {
                    post.public_version
                }),
            );
            p.insert(
                "can_edit".into(),
                json!(
                    g.is_authenticated()
                        && g.can_edit_post(
                            s,
                            &viewer.ctx,
                            &ctx,
                            viewer.can_see,
                            viewer.can_create_post
                        )?
                ),
            );
            p.insert(
                "can_delete".into(),
                json!(
                    g.is_authenticated()
                        && g.can_delete_post(s, &viewer.ctx, &ctx, can_see_post)?
                ),
            );
            if can_permanently_delete && g.is_admin() && post.deleted_at.is_some() {
                p.insert("can_permanently_delete".into(), json!(true));
            }
            p.insert(
                "can_recover".into(),
                json!(g.can_recover_post(s, &ctx, viewer.can_see)?),
            );
            let can_see_hidden_post = g.can_see_hidden_post(s, &ctx)?;
            p.insert("can_see_hidden_post".into(), json!(can_see_hidden_post));
            p.insert("can_wiki".into(), json!(g.can_wiki(s, &ctx)?));
            let link_counts = if post.hidden && !can_see_hidden_post {
                Vec::new()
            } else {
                link_counts.remove(&post.id).unwrap_or_default()
            };
            if !link_counts.is_empty() {
                p.insert("link_counts".into(), Value::Array(link_counts));
            }
            // read?(post_number): anonymous reads everything; a user only
            // what post_timings recorded, and nothing without a topic_users row.
            let read = match g.user_id() {
                None => true,
                Some(_) => viewer.read_post_numbers.contains(&post.post_number),
            };
            p.insert("read".into(), json!(read));
            p.insert("user_title".into(), json!(u.and_then(|u| u.title.clone())));
            if u.and_then(|u| u.title.as_deref())
                .is_some_and(|t| !t.is_empty())
            {
                return Err(Unsupported("title_is_group").into());
            }
            if let Some(reply_to) = post.reply_to_user_id
                && !(suppress_reply_when_quoting && post.reply_quoted)
                && let Some(ru) = user(Some(reply_to))
            {
                let mut r = Map::new();
                r.insert("id".into(), json!(ru.id));
                r.insert("username".into(), json!(ru.username));
                if enable_names {
                    r.insert("name".into(), json!(ru.name));
                }
                r.insert(
                    "avatar_template".into(),
                    json!(self.avatar(ru, logo_small_url.as_deref())?),
                );
                p.insert("reply_to_user".into(), Value::Object(r));
            }
            let bookmark = viewer
                .bookmarks
                .iter()
                .find(|b| b.bookmarkable_type == "Post" && b.bookmarkable_id == i64::from(post.id));
            p.insert("bookmarked".into(), json!(bookmark.is_some()));
            if let Some(b) = bookmark {
                p.insert(
                    "bookmark_reminder_at".into(),
                    json!(b.reminder_at.map(time_json)),
                );
                p.insert("bookmark_id".into(), json!(b.id));
                p.insert("bookmark_name".into(), json!(b.name));
                p.insert(
                    "bookmark_auto_delete_preference".into(),
                    json!(b.auto_delete_preference),
                );
            }
            let counts: HashMap<i64, i32> = viewer
                .action_types
                .types
                .iter()
                .map(|(key, id)| {
                    let count = match key.as_str() {
                        "like" => {
                            let ignored = viewer
                                .ignored_like_counts
                                .get(&post.id)
                                .copied()
                                .unwrap_or(0);
                            (i64::from(post.like_count) - ignored).max(0) as i32
                        }
                        "notify_user" => post.notify_user_count,
                        "off_topic" => post.off_topic_count,
                        "inappropriate" => post.inappropriate_count,
                        "spam" => post.spam_count,
                        "illegal" => post.illegal_count,
                        "notify_moderators" => post.notify_moderators_count,
                        _ => 0,
                    };
                    (*id, count)
                })
                .collect();
            let actions = g.actions_summary(
                s,
                &viewer.action_types,
                &counts,
                &ActOpts {
                    topic: &viewer.ctx,
                    post: &ctx,
                    taken,
                    can_see_post,
                    author_missing: u.is_none(),
                },
                post.user_id.is_some_and(|id| id < 0),
            )?;
            p.insert("actions_summary".into(), actions);
            p.insert("moderator".into(), json!(u.is_some_and(|u| u.moderator)));
            p.insert("admin".into(), json!(u.is_some_and(|u| u.admin)));
            p.insert(
                "staff".into(),
                json!(u.is_some_and(|u| u.admin || u.moderator)),
            );
            p.insert("user_id".into(), json!(post.user_id));
            p.insert("hidden".into(), json!(post.hidden));
            if let Some(reason) = post.hidden_reason_id {
                p.insert("hidden_reason_id".into(), json!(reason));
            }
            p.insert("trust_level".into(), json!(u.map(|u| u.trust_level)));
            p.insert("deleted_at".into(), json!(post.deleted_at.map(time_json)));
            // include_deleted_by?: staff, and a deleter on record.
            if g.is_staff()
                && let Some(by) = post.deleted_by_id
            {
                let by = self.basic_user(by, logo_small_url.as_deref()).await?;
                if !by.is_null() {
                    p.insert("deleted_by".into(), by);
                }
            }
            p.insert("user_deleted".into(), json!(post.user_deleted));
            p.insert("edit_reason".into(), json!(post.edit_reason));
            p.insert(
                "can_view_edit_history".into(),
                json!(g.can_view_edit_history(s, &ctx, can_see_post)?),
            );
            p.insert("wiki".into(), json!(post.wiki));
            // last_wiki_edit: a wiki first post's latest revision.
            if post.wiki && post.post_number == 1 {
                let edited: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
                    "SELECT updated_at FROM post_revisions WHERE post_id = $1 \
                     ORDER BY number DESC LIMIT 1",
                )
                .bind(post.id)
                .fetch_optional(&mut *self.conn)
                .await?;
                if let Some(at) = edited {
                    p.insert("last_wiki_edit".into(), json!(time_json(at)));
                }
            }
            if let Some(fields) = post.user_id.and_then(|id| user_custom_fields.get(&id)) {
                p.insert("user_custom_fields".into(), Value::Object(fields.clone()));
            }
            // The first post of the ToS, guidelines and privacy topics.
            if post.post_number == 1 && viewer.ctx.static_doc {
                p.insert("static_doc".into(), json!(true));
            }
            if post.via_email {
                p.insert("via_email".into(), json!(true));
                let auto: Option<bool> = sqlx::query_scalar(
                    "SELECT is_auto_generated FROM incoming_emails WHERE post_id = $1 ORDER BY id LIMIT 1",
                )
                .bind(post.id)
                .fetch_optional(&mut *self.conn)
                .await?
                .flatten();
                if auto == Some(true) {
                    p.insert("is_auto_generated".into(), json!(true));
                }
            }
            if let Some(code) = &post.action_code {
                p.insert("action_code".into(), json!(code));
                for key in ["action_code_who", "action_code_path"] {
                    if let Some(value) = custom_fields.first(post.id, key)
                        && !value.is_empty()
                    {
                        p.insert(key.into(), json!(value));
                    }
                }
            }
            // notice: a new/returning-user notice shows to viewers past the
            // notice trust level; custom notices to everyone.
            if let Some(notice) = custom_fields.notice(post.id) {
                let show = match notice["type"].as_str() {
                    Some("custom") => true,
                    Some("new_user") => {
                        g.is_authenticated()
                            && !yours
                            && g.has_trust_level(s.get("new_user_notice_tl")?.to_i() as i32)
                    }
                    Some("returning_user") => {
                        g.is_authenticated()
                            && !yours
                            && g.has_trust_level(s.get("returning_user_notice_tl")?.to_i() as i32)
                    }
                    _ => false,
                };
                // notice_created_by_user: for staff while any of the
                // view's notices has its writer, null but for a custom one.
                if g.is_staff() && !notice_creators.is_empty() {
                    let creator = (notice["type"] == "custom")
                        .then(|| notice["created_by_user_id"].as_i64())
                        .flatten()
                        .and_then(|id| notice_creators.get(&id))
                        .cloned()
                        .unwrap_or(Value::Null);
                    p.insert("notice_created_by_user".into(), creator);
                }
                if show {
                    p.insert("notice".into(), notice);
                }
            }
            if post.locked_by_id.is_some() && (yours || g.is_staff()) {
                p.insert("locked".into(), json!(true));
            }
            if let Some(counts) = &reviewable_counts {
                let (id, total, pending) = counts.get(&post.id).copied().unwrap_or((0, 0, 0));
                p.insert("reviewable_id".into(), json!(id));
                p.insert("reviewable_score_count".into(), json!(total));
                p.insert("reviewable_score_pending_count".into(), json!(pending));
            }
            // include_user_suspended?: object.user&.suspended?
            if u.is_some_and(|u| {
                u.suspended_till
                    .is_some_and(|t| t > crate::clock::now_naive())
            }) {
                p.insert("user_suspended".into(), json!(true));
            }
            // include_user_status?
            if let Some(status) = post.user_id.and_then(|id| poster_statuses.get(&id)) {
                p.insert("user_status".into(), status.clone());
            }
            if let Some(ids) = mentioned.get(&post.id) {
                let mut users = Vec::with_capacity(ids.len());
                for id in ids {
                    users.push(self.basic_user(*id, logo_small_url.as_deref()).await?);
                }
                crate::users::status::decorate(&mut users, &mentioned_statuses);
                p.insert("mentioned_users".into(), Value::Array(users));
            }
            p.insert(
                "post_url".into(),
                json!(format!(
                    "{}/t/{slug}/{}/{}",
                    self.urls.config.globals.relative_url_root(),
                    topic.id,
                    post.post_number
                )),
            );
            // discourse-ai's post keys.
            if let Some(ai_posts) = &ai_posts {
                ai_posts.post_keys(post.id, &mut p);
            }
            // discourse-assign's post keys.
            if let Some(assign) = &assign {
                let cx = crate::plugins::assign::keys::Cx {
                    settings: self.settings,
                    urls: self.urls,
                    logo: logo_small_url.as_deref(),
                };
                assign.post_keys(&cx, g, post.id, &mut p)?;
            }
            // discourse-cakeday's post keys.
            if let Some(cakeday) = &cakeday {
                cakeday.post_keys(post.user_id, &mut p);
            }
            // discourse-policy's post keys.
            if let Some(policies) = &policies {
                policies.post_keys(post.id, &mut p);
            }
            // discourse-post-voting's.
            if let Some(post_voting) = &viewer.post_voting {
                post_voting.post_keys(post.id, post.qa_vote_count, &mut p);
            }
            // discourse-reactions' post keys.
            if let Some(reactions) = &reactions {
                reactions.post_keys(post.id, &mut p);
            }
            // discourse-solved's post keys.
            if let Some(solved) = solved {
                solved.post_keys(g, post.id, post.post_number, post.post_type == 4, &mut p);
            }
            // discourse-topic-voting's, on the first post.
            if let Some(can_vote) = can_vote.filter(|_| post.post_number == 1) {
                p.insert("can_vote".into(), json!(can_vote));
            }
            // discourse-poll's.
            if let Some(polls) = &polls {
                polls.post_keys(g, post.id, &mut p);
            }
            out.push(Value::Object(p));
        }
        Ok(out)
    }

    /// `AcceptedAnswersHelper.serialize(topic, guardian)` on its own (the
    /// answer endpoints' response and live update): the answers, or null
    /// when there are none the viewer can see.
    pub async fn solved_accepted_answers(
        &mut self,
        topic_id: i32,
    ) -> Result<Value, TopicViewError> {
        let (topic, extra) = self.find_topic(topic_id).await?;
        let viewer = self.load_viewer(topic.id).await?;
        let Some(solved) = self.solved_view(&topic, extra.deleted_at.is_some()).await? else {
            return Ok(Value::Null);
        };
        if solved.answers.is_empty() {
            return Ok(Value::Null);
        }
        let slug = topic.slug.clone().unwrap_or_default();
        let answers = self.accepted_answers(&solved, &slug, &viewer).await?;
        Ok(if answers.is_empty() {
            Value::Null
        } else {
            Value::Array(answers)
        })
    }

    /// discourse-solved's state for the topic, when it's on.
    /// discourse-topic-voting's `Topic#can_vote?`, None with the plugin
    /// off.
    async fn post_voting_topic_keys(
        &mut self,
        topic_id: i32,
        out: &mut Map<String, Value>,
    ) -> Result<(), TopicViewError> {
        let facts =
            crate::plugins::post_voting::TopicFacts::load(&mut *self.conn, topic_id).await?;
        facts.topic_view_keys(out);
        // BasicUserSerializer of the last answerer (`User.find`, which a
        // deleted author makes a RecordNotFound).
        let last_answerer = match facts.last_answerer_id {
            Some(Some(id)) => {
                let logo_small_url = self.logo_small_url().await?;
                match self.basic_user(id, logo_small_url.as_deref()).await? {
                    Value::Null => return Err(TopicViewError::NotFound),
                    user => user,
                }
            }
            Some(None) => return Err(TopicViewError::NotFound),
            None => Value::Null,
        };
        out.insert("last_answerer".into(), last_answerer);
        Ok(())
    }

    async fn topic_can_vote(&mut self, topic: &TopicRow) -> Result<Option<bool>, TopicViewError> {
        if !crate::plugins::topic_voting::enabled(self.settings)? {
            return Ok(None);
        }
        let categories = crate::plugins::topic_voting::Categories::load(&mut *self.conn).await?;
        Ok(Some(categories.can_vote(
            topic.id,
            &topic.archetype,
            topic.category_id,
        )))
    }

    async fn solved_view(
        &mut self,
        topic: &TopicRow,
        deleted: bool,
    ) -> Result<Option<crate::plugins::solved::TopicView>, TopicViewError> {
        if !crate::plugins::solved::enabled(self.settings)? {
            return Ok(None);
        }
        let facts = crate::plugins::solved::TopicFacts {
            id: topic.id,
            user_id: topic.user_id,
            category_id: topic.category_id,
            archetype: topic.archetype.clone(),
            closed: topic.closed,
            archived: topic.archived,
            deleted,
        };
        Ok(Some(
            crate::plugins::solved::TopicView::load(
                &mut *self.conn,
                self.settings,
                self.guardian,
                facts,
            )
            .await?,
        ))
    }

    /// discourse-solved's topic view keys: `accepted_answers` (while the
    /// topic has answers), `has_accepted_answer`, then the shared issue
    /// keys.
    async fn solved_topic_keys(
        &mut self,
        solved: &crate::plugins::solved::TopicView,
        slug: &str,
        viewer: &Viewer,
        out: &mut Map<String, Value>,
    ) -> Result<(), TopicViewError> {
        if !solved.answers.is_empty() {
            let answers = self.accepted_answers(solved, slug, viewer).await?;
            out.insert(
                "accepted_answers".into(),
                if answers.is_empty() {
                    Value::Null
                } else {
                    Value::Array(answers)
                },
            );
        }
        out.insert(
            "has_accepted_answer".into(),
            json!(!solved.answers.is_empty()),
        );
        solved
            .shared_issue_keys(&mut *self.conn, self.settings, self.guardian, out)
            .await?;
        Ok(())
    }

    /// AcceptedAnswersHelper.serialize: the answer posts the viewer can
    /// see (deleted ones are gone), oldest first, each an
    /// AcceptedAnswerSerializer (BasicPostSerializer, its post number,
    /// topic and url, and who accepted it).
    async fn accepted_answers(
        &mut self,
        solved: &crate::plugins::solved::TopicView,
        slug: &str,
        viewer: &Viewer,
    ) -> Result<Vec<Value>, TopicViewError> {
        let ids: Vec<i64> = solved.answers.iter().map(|a| a.answer_post_id).collect();
        // TopicAnswer#post is with_deleted: can_see_post decides.
        let sql = format!("{} WHERE id = ANY($1)", Self::POST_SQL);
        let posts: Vec<PostRow> = sqlx::query_as(&sql)
            .bind(&ids)
            .fetch_all(&mut *self.conn)
            .await?;
        let mut visible: Vec<(&crate::plugins::solved::Answer, PostRow)> = Vec::new();
        for answer in &solved.answers {
            let Some(post) = posts
                .iter()
                .find(|p| i64::from(p.id) == answer.answer_post_id)
            else {
                continue;
            };
            let ctx = self.post_ctx(post).await?;
            if self
                .guardian
                .can_see_post(self.settings, &ctx, viewer.can_see)?
            {
                visible.push((answer, post.clone()));
            }
        }
        visible.sort_by_key(|(_, post)| post.created_at);

        let s = self.settings;
        let names = s.get("enable_names")?.truthy() && s.get("display_name_on_posts")?.truthy();
        let show_accepter = s.get("show_who_marked_solved")?.truthy();
        let quote = s.get("solved_quote_length")?.to_i() > 0;
        let logo_small_url = self.logo_small_url().await?;
        let mut out = Vec::with_capacity(visible.len());
        for (answer, post) in visible {
            // answer_user: the post's author, else the system user.
            let author = self.post_user(post.user_id.unwrap_or(-1)).await?;
            let mut a = Map::new();
            a.insert("id".into(), json!(post.id));
            if names {
                a.insert(
                    "name".into(),
                    json!(author.as_ref().and_then(|u| u.name.clone())),
                );
            }
            a.insert(
                "username".into(),
                json!(author.as_ref().map(|u| u.username.clone())),
            );
            let avatar = match &author {
                Some(u) => Some(self.avatar(u, logo_small_url.as_deref())?),
                None => None,
            };
            a.insert("avatar_template".into(), json!(avatar));
            a.insert("created_at".into(), json!(time_json(post.created_at)));
            let cooked_hidden = post.hidden && !self.guardian.is_staff();
            if quote {
                let cooked = if cooked_hidden {
                    let mine = self.guardian.user_id().is_some()
                        && self.guardian.user_id() == post.user_id;
                    if mine {
                        self.i18n
                            .t_with("flagging.you_must_edit", &[("path", "/my/messages")])
                    } else {
                        self.i18n.t("flagging.user_must_edit").map(str::to_string)
                    }
                } else {
                    Some(post.cooked.clone())
                };
                a.insert("cooked".into(), json!(cooked));
            }
            if cooked_hidden {
                a.insert("cooked_hidden".into(), json!(true));
            }
            a.insert("post_number".into(), json!(post.post_number));
            a.insert("topic_id".into(), json!(post.topic_id));
            a.insert(
                "url".into(),
                json!(format!("/t/{slug}/{}/{}", post.topic_id, post.post_number)),
            );
            if show_accepter {
                // accepter_user: who accepted, else the topic's author, else
                // the system user.
                let accepter = match self.post_user(answer.accepter_user_id as i32).await? {
                    Some(u) => Some(u),
                    None => match solved.topic.user_id {
                        Some(id) => self.post_user(id).await?,
                        None => None,
                    },
                };
                let accepter = match accepter {
                    Some(u) => Some(u),
                    None => self.post_user(-1).await?,
                };
                if names {
                    a.insert(
                        "accepter_name".into(),
                        json!(accepter.as_ref().and_then(|u| u.name.clone())),
                    );
                }
                a.insert(
                    "accepter_username".into(),
                    json!(accepter.as_ref().map(|u| u.username.clone())),
                );
            }
            out.push(Value::Object(a));
        }
        Ok(out)
    }

    /// A user's PostUser row, when they exist.
    async fn post_user(&mut self, id: i32) -> Result<Option<PostUser>, TopicViewError> {
        Ok(sqlx::query_as(
            "SELECT id, username, name, uploaded_avatar_id, primary_group_id, flair_group_id, admin, moderator, \
                    trust_level, title, suspended_till FROM users WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&mut *self.conn)
        .await?)
    }

    /// `details.allowed_users`: the PM's direct members (those only
    /// present through an allowed group are left out, the viewer kept),
    /// in the order Rails' unordered join comes back with (its heap scan of
    /// topic_allowed_users: the rows as added).
    async fn allowed_users(
        &mut self,
        topic_id: i32,
        logo_small_url: Option<&str>,
    ) -> Result<Value, TopicViewError> {
        let ids: Vec<i32> = sqlx::query_scalar(
            "SELECT tau.user_id FROM topic_allowed_users tau \
             WHERE tau.topic_id = $1 AND (tau.user_id = $2 OR tau.user_id NOT IN ( \
                 SELECT gu.user_id FROM group_users gu \
                 WHERE gu.group_id IN (SELECT group_id FROM topic_allowed_groups WHERE topic_id = $1))) \
             ORDER BY tau.id",
        )
        .bind(topic_id)
        .bind(self.guardian.user_id().unwrap_or(0))
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            out.push(self.basic_user(id, logo_small_url).await?);
        }
        Ok(Value::Array(out))
    }

    /// `details.allowed_groups`: BasicGroupSerializer for the viewer.
    async fn allowed_groups(&mut self, topic_id: i32) -> Result<Value, TopicViewError> {
        let groups: Vec<crate::groups::BasicGroup> = sqlx::query_as(&format!(
            "SELECT {} FROM topic_allowed_groups tag JOIN groups g ON g.id = tag.group_id \
             LEFT JOIN uploads u ON u.id = g.flair_upload_id WHERE tag.topic_id = $1 ORDER BY tag.id",
            crate::groups::BASIC_GROUP_COLUMNS
        ))
        .bind(topic_id)
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out = Vec::new();
        for g in &groups {
            let membership: Option<bool> = match self.guardian.user_id() {
                Some(uid) => {
                    sqlx::query_scalar(
                        "SELECT owner FROM group_users WHERE group_id = $1 AND user_id = $2",
                    )
                    .bind(g.id)
                    .bind(uid)
                    .fetch_optional(&mut *self.conn)
                    .await?
                }
                None => None,
            };
            out.push(g.json(
                self.i18n,
                self.guardian,
                self.settings,
                membership.map(|o| (true, o)),
            )?);
        }
        Ok(Value::Array(out))
    }

    /// `Topic#message_archived?(user)`: archived by every group of the
    /// viewer's the PM is addressed to, or by the viewer.
    async fn message_archived(&mut self, topic_id: i32) -> Result<bool, TopicViewError> {
        let Some(uid) = self.guardian.user_id() else {
            return Ok(false);
        };
        let rows: Vec<i32> = sqlx::query_scalar(
            "SELECT 1 WHERE (SELECT count(*) FROM topic_allowed_groups tg \
                 JOIN group_archived_messages gm ON gm.topic_id = tg.topic_id AND gm.group_id = tg.group_id \
                 WHERE tg.group_id IN (SELECT g.group_id FROM group_users g WHERE g.user_id = $1) AND tg.topic_id = $2) \
             = (SELECT CASE WHEN count(*) = 0 THEN -1 ELSE count(*) END FROM topic_allowed_groups tg \
                 WHERE tg.group_id IN (SELECT g.group_id FROM group_users g WHERE g.user_id = $1) AND tg.topic_id = $2) \
             UNION ALL \
             SELECT 1 FROM topic_allowed_users tu JOIN user_archived_messages um \
                 ON um.user_id = tu.user_id AND um.topic_id = tu.topic_id \
             WHERE tu.user_id = $1 AND tu.topic_id = $2",
        )
        .bind(uid)
        .bind(topic_id)
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(!rows.is_empty())
    }

    /// `Topic#pm_with_non_human_user?`: a group-less PM with exactly one
    /// human allowed user.
    async fn pm_with_non_human_user(&mut self, topic_id: i32) -> Result<bool, TopicViewError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM topics LEFT JOIN topic_allowed_groups ON topics.id = topic_allowed_groups.topic_id \
             WHERE topic_allowed_groups.topic_id IS NULL AND topics.archetype = 'private_message' AND topics.id = $1 \
             AND (SELECT COUNT(*) FROM topic_allowed_users WHERE topic_allowed_users.topic_id = $1 AND topic_allowed_users.user_id > 0) = 1)",
        )
        .bind(topic_id)
        .fetch_one(&mut *self.conn)
        .await?)
    }

    /// `suggested_group_name`: null for direct members, else the name of
    /// one of the viewer's groups the PM is addressed to.
    async fn suggested_group_name(&mut self, topic: &TopicRow) -> Result<Value, TopicViewError> {
        let uid = self.guardian.user_id().unwrap_or(0);
        let name =
            crate::pm_tracking_state::suggested_group_name(&mut *self.conn, topic.id, uid).await?;
        Ok(json!(name))
    }

    /// `TopicQuery#get_pm_params`: the viewer's groups among the PM's,
    /// every addressed group, and the other addressed users (less those
    /// in the viewer's addressed groups).
    async fn pm_params(&mut self, topic_id: i32) -> Result<PmParams, TopicViewError> {
        let uid = self.guardian.user_id().unwrap_or(0);
        let my_groups: Vec<i32> = sqlx::query_scalar(
            "SELECT tag.group_id FROM topic_allowed_groups tag \
             LEFT JOIN group_users gu ON tag.group_id = gu.group_id AND gu.user_id = $2 \
             WHERE tag.topic_id = $1 AND gu.group_id IS NOT NULL",
        )
        .bind(topic_id)
        .bind(uid)
        .fetch_all(&mut *self.conn)
        .await?;
        let target_groups: Vec<i32> =
            sqlx::query_scalar("SELECT group_id FROM topic_allowed_groups WHERE topic_id = $1")
                .bind(topic_id)
                .fetch_all(&mut *self.conn)
                .await?;
        let target_users: Vec<i32> = sqlx::query_scalar(
            "SELECT tau.user_id FROM topic_allowed_users tau \
             LEFT JOIN group_users gu ON gu.user_id = tau.user_id AND gu.group_id = ANY($3) \
             WHERE tau.topic_id = $1 AND gu.group_id IS NULL AND NOT tau.user_id = $2",
        )
        .bind(topic_id)
        .bind(uid)
        .bind(&my_groups)
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(PmParams {
            my_groups,
            target_groups,
            target_users,
        })
    }

    /// `list_related_for`: the viewer's other messages with the same
    /// people or groups, newest first, as suggested topics
    /// (related_messages_group through the viewer's addressed groups,
    /// related_messages_user otherwise, then allowed_messages).
    async fn related_messages(&mut self, topic: &TopicRow) -> Result<Value, TopicViewError> {
        let params = self.pm_params(topic.id).await?;
        let uid = self.guardian.user_id().unwrap_or(0);
        let user_ids = &params.target_users;
        let group_ids: Vec<i32> = params
            .target_groups
            .iter()
            .copied()
            .filter(|g| !params.my_groups.contains(g))
            .collect();
        // allowed_messages: nothing when there is no one else to match.
        let matched = match (user_ids.is_empty(), group_ids.is_empty()) {
            (false, false) => "(ta2.topic_id IS NOT NULL OR tg2.topic_id IS NOT NULL)",
            (false, true) => "ta2.topic_id IS NOT NULL",
            (true, false) => "tg2.topic_id IS NOT NULL",
            (true, true) => return Ok(json!([])),
        };
        let count = self.settings.get("suggested_topics")?.to_i().max(6);
        let sql = format!(
            "SELECT {TOPIC_COLUMNS} FROM topics \
             LEFT JOIN topic_users tu ON topics.id = tu.topic_id AND tu.user_id = $1 \
             {} \
             LEFT JOIN topic_allowed_users ta2 ON topics.id = ta2.topic_id AND ta2.user_id = ANY($3) \
             LEFT JOIN topic_allowed_groups tg2 ON topics.id = tg2.topic_id AND tg2.group_id = ANY($4) \
             WHERE topics.deleted_at IS NULL AND topics.archetype = 'private_message' AND {} \
             AND {matched} AND topics.id <> $5 AND topics.visible = TRUE \
             AND topics.id NOT IN (SELECT topic_id FROM categories WHERE topic_id IS NOT NULL) \
             ORDER BY topics.bumped_at DESC LIMIT $6",
            messages_join(&params.my_groups),
            messages_where(&params.my_groups),
        );
        let rows: Vec<TopicRow> = sqlx::query_as(&sql)
            .bind(uid)
            .bind(&params.my_groups)
            .bind(user_ids)
            .bind(&group_ids)
            .bind(topic.id)
            .bind(count)
            .fetch_all(&mut *self.conn)
            .await?;
        // Each row once, in order (the joins repeat a topic per match).
        let mut seen = Vec::new();
        let rows: Vec<TopicRow> = rows
            .into_iter()
            .filter(|t| {
                if seen.contains(&t.id) {
                    false
                } else {
                    seen.push(t.id);
                    true
                }
            })
            .collect();
        self.suggested_items(&rows).await
    }

    /// `list_suggested_for` on a PM: new messages, then unread ones, up
    /// to suggested_topics; no random fill. Both come from the viewer's
    /// addressed groups' messages when there are any
    /// (messages_for_groups_or_user), else the viewer's own.
    async fn suggested_messages(&mut self, topic: &TopicRow) -> Result<Value, TopicViewError> {
        let params = self.pm_params(topic.id).await?;
        let uid = self.guardian.user_id().unwrap_or(0);
        let limit = self.settings.get("suggested_topics")?.to_i();
        let min_new =
            chrono::DateTime::from_timestamp(self.settings.get("min_new_topics_time")?.to_i(), 0)
                .map(|t| t.naive_utc())
                .unwrap_or_default();
        let base = format!(
            "SELECT {TOPIC_COLUMNS} FROM topics \
             LEFT JOIN topic_users tu ON topics.id = tu.topic_id AND tu.user_id = $1 \
             {} \
             WHERE topics.deleted_at IS NULL AND topics.archetype = 'private_message' AND {}",
            messages_join(&params.my_groups),
            messages_where(&params.my_groups),
        );
        let new: Vec<TopicRow> = sqlx::query_as(&format!(
            "{base} AND topics.created_at >= $3 AND tu.last_read_post_number IS NULL \
             AND COALESCE(tu.notification_level, 2) >= 2 AND topics.id <> $4 AND topics.visible = TRUE \
             ORDER BY topics.bumped_at DESC LIMIT $5"
        ))
        .bind(uid)
        .bind(&params.my_groups)
        .bind(min_new)
        .bind(topic.id)
        .bind(limit)
        .fetch_all(&mut *self.conn)
        .await?;
        // SuggestedTopicsBuilder#add_results: each topic once.
        let mut rows: Vec<TopicRow> = Vec::new();
        for row in new {
            if !rows.iter().any(|r| r.id == row.id) {
                rows.push(row);
            }
        }
        let left = limit - rows.len() as i64;
        if left > 0 {
            let first_unread: Option<NaiveDateTime> = if params.my_groups.is_empty() {
                sqlx::query_scalar("SELECT first_unread_pm_at FROM user_stats WHERE user_id = $1")
                    .bind(uid)
                    .fetch_optional(&mut *self.conn)
                    .await?
                    .flatten()
            } else {
                sqlx::query_scalar(
                    "SELECT MIN(first_unread_pm_at) FROM group_users \
                     WHERE user_id = $1 AND group_id = ANY($2)",
                )
                .bind(uid)
                .bind(&params.my_groups)
                .fetch_one(&mut *self.conn)
                .await?
            };
            let mut excluded: Vec<i32> = rows.iter().map(|t| t.id).collect();
            excluded.push(topic.id);
            let age = match first_unread {
                Some(at) => format!(
                    " AND topics.updated_at >= '{}'",
                    at.format("%Y-%m-%d %H:%M:%S%.6f")
                ),
                None => String::new(),
            };
            let highest = if self.guardian.is_whisperer(self.settings)? {
                "highest_staff_post_number"
            } else {
                "highest_post_number"
            };
            let unread: Vec<TopicRow> = sqlx::query_as(&format!(
                "{base} AND tu.last_read_post_number < topics.{highest} \
                 AND COALESCE(tu.notification_level, 1) >= 2{age} AND NOT (topics.id = ANY($3)) \
                 AND topics.visible = TRUE ORDER BY topics.bumped_at DESC LIMIT $4"
            ))
            .bind(uid)
            .bind(&params.my_groups)
            .bind(&excluded)
            .bind(left)
            .fetch_all(&mut *self.conn)
            .await?;
            for row in unread {
                if !rows.iter().any(|r| r.id == row.id) {
                    rows.push(row);
                }
            }
        }
        rows.truncate(limit.max(0) as usize);
        self.suggested_items(&rows).await
    }

    /// SuggestedTopicSerializer for a set of rows.
    async fn suggested_items(&mut self, rows: &[TopicRow]) -> Result<Value, TopicViewError> {
        let tagging = self.settings.get("tagging_enabled")?.truthy();
        let mut serializer = self.list_serializer();
        serializer.prefetch(rows).await?;
        let lookup = serializer.user_lookup(rows).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let posters = serializer.posters(row, &lookup);
            out.push(
                serializer
                    .serialize_topic(row, &posters, tagging, Mode::Suggested)
                    .await?,
            );
        }
        Ok(Value::Array(out))
    }
    /// `list_suggested_for` on a regular topic through SuggestedTopicsBuilder:
    /// for a user, unread topics (spliced in at high priority) then new
    /// ones, then the random fill, up to `suggested_topics`.
    async fn suggested_topics(&mut self, topic: &TopicRow) -> Result<Value, TopicViewError> {
        let limit = self.settings.get("suggested_topics")?.to_i();
        if self.settings.get("limit_suggested_to_category")?.truthy() {
            return Err(Unsupported("limit_suggested_to_category").into());
        }
        // Category.topic_ids: the definition topics, never suggested.
        let definitions: Vec<i32> =
            sqlx::query_scalar("SELECT topic_id FROM categories WHERE topic_id IS NOT NULL")
                .fetch_all(&mut *self.conn)
                .await?;
        let mut builder = Suggested {
            results: Vec::new(),
            excluded: vec![topic.id],
            category_id: topic.category_id,
            definitions,
        };
        // One TopicQuery for every list, so the user's scope is read once.
        let mut query = TopicQuery {
            conn: &mut *self.conn,
            settings: self.settings,
            guardian: self.guardian,
            options: Default::default(),
            filter: Default::default(),
            category: Default::default(),
            tags: Default::default(),
            user: Default::default(),
        };
        if self.guardian.is_authenticated() {
            let max_age = self
                .settings
                .get("suggested_topics_unread_max_days_old")?
                .to_i();
            let unified_new = self
                .guardian
                .upcoming_change_enabled(&mut *query.conn, self.settings, "enable_unified_new")
                .await?;
            if unified_new {
                // new_and_unread_results, added at the default priority.
                let rows = query
                    .suggested(
                        Filter::New,
                        topic.category_id,
                        &builder.excluded,
                        max_age,
                        limit - builder.results.len() as i64,
                    )
                    .await?;
                builder.add(rows, false);
            } else {
                let unread = query
                    .suggested(
                        Filter::Unread,
                        topic.category_id,
                        &builder.excluded,
                        max_age,
                        limit - builder.results.len() as i64,
                    )
                    .await?;
                builder.add(unread, true);
            }
            if !unified_new && (builder.results.len() as i64) < limit {
                let same_category = builder
                    .results
                    .iter()
                    .filter(|t| t.category_id == topic.category_id)
                    .count() as i64;
                let new = query
                    .suggested(
                        Filter::New,
                        topic.category_id,
                        &builder.excluded,
                        max_age,
                        limit - same_category,
                    )
                    .await?;
                builder.add(new, false);
            }
        }
        let left = limit - builder.results.len() as i64;
        if left > 0 {
            // `random_suggested`, through TopicQuery's stand-in for it.
            let random = query
                .random_suggested(topic.category_id, &builder.excluded, left)
                .await?;
            builder.add(random, false);
        }
        builder.results.truncate(limit.max(0) as usize);
        self.suggested_items(&builder.results).await
    }
}

/// `TimelineLookup.build`: sampled `[post index, days ago]` pairs, at most
/// `max_values` of them, one per distinct day.
/// The rows (1-based) discourse-post-voting's `filter_posts_near` loads
/// around `post_number` in `rows` (id, post_number) of the view's order.
pub fn near_window(
    rows: &[(i32, i32)],
    post_number: i64,
    limit: i64,
) -> std::ops::RangeInclusive<i64> {
    let row_number = rows
        .iter()
        .position(|(_, n)| i64::from(*n) == post_number)
        .map_or(1, |i| i as i64 + 1);
    let max_row_number = rows.len() as i64;
    let before = (limit / 4).max(1);
    let after = limit - before - 1;
    if row_number - before <= 0 {
        1..=(limit - (row_number - 1))
    } else if max_row_number - row_number < after {
        (max_row_number - limit + 1)..=max_row_number
    } else {
        (row_number - before)..=(row_number + after)
    }
}

pub fn timeline_lookup(stream: &[(i32, i32)], max_values: usize) -> Vec<[i64; 2]> {
    let len = stream.len();
    if len == 0 {
        return Vec::new();
    }
    let every = (len as f64 / max_values as f64).ceil().max(1.0) as usize;
    let mut last = -1;
    let mut out = Vec::new();
    for (idx, (_, days_ago)) in stream.iter().enumerate() {
        if idx != len - 1 && idx % every != 0 {
            continue;
        }
        if *days_ago != last {
            out.push([idx as i64 + 1, i64::from(*days_ago)]);
            last = *days_ago;
        }
    }
    out
}

impl TopicView<'_> {
    /// `TopicLink.counts_for` for a page's source posts, by post id, as
    /// PostSerializer#link_counts shapes it: links whose target topic is
    /// visible and in a category the viewer may read (`secure_category`),
    /// not muted by a logged-in viewer, external links always, `ORDER BY
    /// reflection, clicks DESC`.
    async fn link_counts(
        &mut self,
        post_ids: &[i32],
    ) -> Result<HashMap<i32, Vec<Value>>, TopicViewError> {
        let secure = self
            .guardian
            .secure_category_ids(&mut *self.conn, self.settings)
            .await?;
        // apply_link_visibility_filters: a link to a post the viewer
        // couldn't see (its type, or hidden for non-staff) isn't counted.
        let post_types = self.guardian.visible_post_types(self.settings)?;
        #[derive(sqlx::FromRow)]
        struct Link {
            post_id: i32,
            url: String,
            clicks: i32,
            title: Option<String>,
            internal: bool,
            reflection: Option<bool>,
        }
        let links: Vec<Link> = sqlx::query_as(
            "SELECT l.post_id, l.url, l.clicks, COALESCE(t.title, l.title) AS title, l.internal, l.reflection \
             FROM topic_links l \
             LEFT JOIN topics t ON t.id = l.link_topic_id \
             LEFT JOIN categories c ON c.id = t.category_id \
             LEFT JOIN posts target_posts ON l.link_post_id = target_posts.id \
             LEFT JOIN topic_users tu ON t.id = tu.topic_id AND tu.user_id = $3 \
             WHERE l.post_id = ANY($1) \
               AND t.deleted_at IS NULL \
               AND (t.id IS NULL OR t.visible = true) \
               AND (t.category_id IS NULL OR c.id IS NOT NULL) \
               AND (l.internal = false OR t.id IS NOT NULL) \
               AND (l.link_post_id IS NULL OR (target_posts.id IS NOT NULL AND target_posts.deleted_at IS NULL)) \
               AND (l.link_post_id IS NULL OR target_posts.post_type = ANY($4)) \
               AND ($5 OR l.link_post_id IS NULL OR target_posts.hidden = false) \
               AND COALESCE(t.archetype, 'regular') <> 'private_message' \
               AND ($3::int IS NULL OR COALESCE(tu.notification_level, 1) > 0) \
               AND (NOT COALESCE(c.read_restricted, false) OR c.id = ANY($2)) \
             ORDER BY l.post_id, l.reflection ASC, l.clicks DESC",
        )
        .bind(post_ids)
        .bind(&secure)
        .bind(self.guardian.user_id())
        .bind(&post_types)
        .bind(self.guardian.is_staff())
        .fetch_all(&mut *self.conn)
        .await?;
        let mut out: HashMap<i32, Vec<Value>> = HashMap::new();
        for l in links {
            let mut link = Map::new();
            link.insert("url".into(), json!(l.url));
            link.insert("internal".into(), json!(l.internal));
            link.insert("reflection".into(), json!(l.reflection));
            if let Some(title) = l.title.filter(|t| !t.is_empty()) {
                link.insert("title".into(), json!(title));
            }
            link.insert("clicks".into(), json!(l.clicks));
            out.entry(l.post_id).or_default().push(Value::Object(link));
        }
        Ok(out)
    }
}

/// The custom fields the post serializer reads (`notice`,
/// `action_code_who`, `action_code_path`) for a page's posts, in id order.
struct PostFields(Vec<(i32, String, Option<String>)>);

impl PostFields {
    async fn load(conn: &mut PgConnection, post_ids: &[i32]) -> Result<Self, sqlx::Error> {
        Ok(PostFields(
            sqlx::query_as(
                "SELECT post_id, name, value FROM post_custom_fields WHERE post_id = ANY($1) \
                 AND name IN ('notice', 'action_code_who', 'action_code_path') ORDER BY id",
            )
            .bind(post_ids)
            .fetch_all(conn)
            .await?,
        ))
    }

    /// The post's first field of that name, nil when its value is.
    fn first(&self, post_id: i32, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(id, n, _)| *id == post_id && n == name)
            .and_then(|(_, _, v)| v.as_deref())
    }

    /// The post's `notice` custom field, parsed.
    fn notice(&self, post_id: i32) -> Option<Value> {
        self.first(post_id, "notice")
            .and_then(|v| serde_json::from_str::<Value>(v).ok())
    }
}

/// The reviewable of each post on the page: its id, score count and
/// pending score count, the posts without one left out.
async fn reviewable_counts(
    conn: &mut PgConnection,
    post_ids: &[i32],
) -> Result<HashMap<i32, (i64, i64, i64)>, sqlx::Error> {
    let rows: Vec<(i32, i64, i64, i64)> = sqlx::query_as(
        "SELECT r.target_id, MAX(r.id), COUNT(*), SUM(CASE WHEN s.status = 0 THEN 1 ELSE 0 END) \
         FROM reviewables r JOIN reviewable_scores s ON s.reviewable_id = r.id \
         WHERE r.target_id = ANY($1) AND r.target_type = 'Post' \
           AND r.type IN ('ReviewableFlaggedPost', 'ReviewableQueuedPost', 'ReviewableUser', 'ReviewablePost') \
           AND COALESCE(s.reason, '') <> 'category' GROUP BY r.target_id",
    )
    .bind(post_ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(post_id, id, total, pending)| (post_id, (id, total, pending)))
        .collect())
}

/// SuggestedTopicsBuilder: the results so far and what they exclude.
struct Suggested {
    results: Vec<TopicRow>,
    excluded: Vec<i32>,
    category_id: Option<i32>,
    /// Category.topic_ids
    definitions: Vec<i32>,
}

impl Suggested {
    /// `add_results`: definition topics and repeats out; at high priority
    /// the topic's category goes in before the first other-category
    /// result, the rest at the end.
    fn add(&mut self, rows: Vec<TopicRow>, high: bool) {
        let mut fresh = Vec::new();
        for row in rows {
            if self.definitions.contains(&row.id) || self.excluded.contains(&row.id) {
                continue;
            }
            self.excluded.push(row.id);
            fresh.push(row);
        }
        match self.category_id {
            Some(category_id) if high => {
                let (same, other): (Vec<TopicRow>, Vec<TopicRow>) = fresh
                    .into_iter()
                    .partition(|r| r.category_id == Some(category_id));
                let at = self
                    .results
                    .iter()
                    .position(|r| r.category_id != Some(category_id))
                    .unwrap_or(self.results.len());
                self.results.splice(at..at, same);
                self.results.extend(other);
            }
            _ => self.results.extend(fresh),
        }
    }
}

/// `TopicQuery#get_pm_params`'s result.
struct PmParams {
    my_groups: Vec<i32>,
    target_groups: Vec<i32>,
    target_users: Vec<i32>,
}

/// `messages_for_groups_or_user`'s join, `$1` the viewer and `$2` their
/// addressed groups: messages to those groups when there are any, else
/// the viewer's own (messages_for_user).
fn messages_join(my_groups: &[i32]) -> &'static str {
    if my_groups.is_empty() {
        "LEFT JOIN topic_allowed_users ta ON topics.id = ta.topic_id AND ta.user_id = $1"
    } else {
        "LEFT JOIN (SELECT _tg.topic_id FROM topic_allowed_groups _tg \
         LEFT JOIN group_users gu ON gu.user_id = $1 AND gu.group_id = _tg.group_id \
         WHERE gu.group_id = ANY($2)) tg ON topics.id = tg.topic_id"
    }
}

/// The condition that goes with [`messages_join`].
fn messages_where(my_groups: &[i32]) -> &'static str {
    if my_groups.is_empty() {
        "ta.topic_id IS NOT NULL"
    } else {
        "tg.topic_id IS NOT NULL"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// lib/gaps.rb: a run is keyed by the shown post after it, what
    /// follows the last shown post is `after`.
    #[test]
    fn gaps_key_runs_by_the_post_after_them() {
        let none: GapRuns = Vec::new();
        assert_eq!(gaps(&[1, 2, 3], &[1, 2, 3]), (none.clone(), none.clone()));
        assert_eq!(
            gaps(&[1, 3], &[1, 2, 3]),
            (vec![(3, vec![2])], none.clone())
        );
        assert_eq!(
            gaps(&[1, 2], &[1, 2, 3, 4]),
            (none.clone(), vec![(2, vec![3, 4])])
        );
        assert_eq!(
            gaps(&[2, 4], &[1, 2, 3, 4, 5]),
            (vec![(2, vec![1]), (4, vec![3])], vec![(4, vec![5])])
        );
        assert_eq!(gaps(&[], &[1, 2]), (none.clone(), none));
    }

    #[test]
    fn timeline_lookup_samples_days() {
        assert_eq!(
            timeline_lookup(&[(1, 0), (2, 0), (3, 0), (4, 0)], 300),
            vec![[1, 0]]
        );
        assert_eq!(
            timeline_lookup(&[(1, 5), (2, 5), (3, 2), (4, 0)], 300),
            vec![[1, 5], [3, 2], [4, 0]]
        );
        assert!(timeline_lookup(&[], 300).is_empty());
        // 600 posts sampled every 2, last index always considered.
        let stream: Vec<(i32, i32)> = (0..600).map(|i| (i, 600 - i)).collect();
        let lookup = timeline_lookup(&stream, 300);
        assert_eq!(lookup.len(), 301);
        assert_eq!(lookup[0], [1, 600]);
        assert_eq!(lookup.last().unwrap(), &[600, 1]);
    }

    #[test]
    fn the_window_near_a_post_fits_the_order() {
        // 30 posts in vote order, post numbers reversed after the first.
        let rows: Vec<(i32, i32)> = std::iter::once((1, 1))
            .chain((2..=30).map(|i| (i, 32 - i)))
            .collect();
        // Near the start: the first 20 rows.
        assert_eq!(near_window(&rows, 1, 20), 1..=20);
        // A post that isn't there: from the first row.
        assert_eq!(near_window(&rows, 99, 20), 1..=20);
        // Row 12 (post 20): 5 before, 14 after.
        assert_eq!(near_window(&rows, 20, 20), 7..=26);
        // Row 28 (post 4): the last 20 rows.
        assert_eq!(near_window(&rows, 4, 20), 11..=30);
        // Row 3: still the lower boundary, 20 - 2 rows.
        assert_eq!(near_window(&rows, 29, 20), 1..=18);
    }
}
