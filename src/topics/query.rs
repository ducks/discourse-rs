//! Port of lib/topic_query.rb: the `list_*` methods, `default_results`
//! and `remove_muted` for anonymous and logged-in users, ordering, paging
//! and pinned prioritization.

use chrono::NaiveDateTime;
use sqlx::PgConnection;

use crate::Unsupported;
use crate::guardian::Guardian;
use crate::site_settings::{SettingError, SiteSettings};

/// `TopTopic.periods`
pub const PERIODS: [&str; 6] = ["all", "yearly", "quarterly", "monthly", "weekly", "daily"];

/// `TopicQuery::DEFAULT_PER_PAGE_COUNT`
pub const DEFAULT_PER_PAGE: i64 = 30;

/// The `topics` columns the list serializers read.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TopicRow {
    pub id: i32,
    pub title: String,
    pub fancy_title: Option<String>,
    pub slug: Option<String>,
    pub posts_count: i32,
    pub reply_count: i32,
    pub highest_post_number: i32,
    pub highest_staff_post_number: i32,
    pub image_upload_id: Option<i64>,
    pub created_at: NaiveDateTime,
    pub last_posted_at: Option<NaiveDateTime>,
    pub bumped_at: NaiveDateTime,
    pub archetype: String,
    pub pinned_at: Option<NaiveDateTime>,
    pub pinned_globally: bool,
    pub excerpt: Option<String>,
    pub visible: bool,
    pub closed: bool,
    pub archived: bool,
    pub views: i32,
    pub like_count: i32,
    pub has_summary: bool,
    pub user_id: Option<i32>,
    pub last_post_user_id: i32,
    pub featured_user1_id: Option<i32>,
    pub featured_user2_id: Option<i32>,
    pub featured_user3_id: Option<i32>,
    pub featured_user4_id: Option<i32>,
    pub category_id: Option<i32>,
    pub featured_link: Option<String>,
    pub visibility_reason_id: Option<i32>,
    pub subtype: Option<String>,
}

pub const TOPIC_COLUMNS: &str = "topics.id, topics.title, topics.fancy_title, topics.slug, topics.posts_count, \
    topics.reply_count, topics.highest_post_number, topics.highest_staff_post_number, topics.image_upload_id, topics.created_at, \
    topics.last_posted_at, topics.bumped_at, topics.archetype, topics.pinned_at, \
    topics.pinned_globally, \
    CASE WHEN topics.excerpt <> '' AND EXISTS (SELECT 1 FROM posts first_posts \
      WHERE first_posts.topic_id = topics.id AND first_posts.post_number = 1 \
        AND first_posts.deleted_at IS NULL AND first_posts.hidden) \
    THEN NULL ELSE topics.excerpt END AS excerpt, topics.visible, topics.closed, topics.archived, \
    topics.views, topics.like_count, topics.has_summary, topics.user_id, topics.last_post_user_id, \
    topics.featured_user1_id, topics.featured_user2_id, topics.featured_user3_id, \
    topics.featured_user4_id, topics.category_id, topics.featured_link, topics.visibility_reason_id, \
    topics.subtype";

/// The list options a request can set (TopicQuery.public_valid_options
/// subset ported so far), already validated.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub page: i64,
    pub per_page: Option<i64>,
    pub order: Option<String>,
    pub ascending: bool,
    /// ListController sets this for /latest without a category.
    pub no_definitions: bool,
    /// `options[:category]` resolved to an id: the list is scoped to it and
    /// its subcategories.
    pub category_id: Option<i32>,
    /// `options[:category]` as the request gave it (an id or a top-level
    /// slug), resolved by `get_category_id` when no route set category_id.
    pub category: Option<String>,
    pub no_subcategories: bool,
    /// `options[:tags]`: tag names the topics must all carry
    /// (`match_all_tags`, which TagsController always sets).
    pub tags: Vec<String>,
    /// `options[:no_tags]`: only untagged topics (`/tag/none`).
    pub no_tags: bool,
    /// `options[:state]`
    pub state: Option<String>,
    /// `options[:subset]`: the new list's topics or replies, with unified
    /// new.
    pub subset: Option<String>,
    /// `options[:match_all_tags]`: every tag (TagsController always) rather
    /// than any of them.
    pub match_all_tags: bool,
    /// `opts[:tags].first`, the name remove_muted_tags looks for among the
    /// user's muted tags (for a `tags` string, its first word).
    pub first_tag: Option<String>,
    /// `options[:exclude_tag]`
    pub exclude_tag: Option<String>,
    /// `options[:before]`: created more than this many days ago.
    pub before: Option<i64>,
    /// `options[:bumped_before]`: bumped more than this many days ago.
    pub bumped_before: Option<i64>,
    /// `param_to_integer_list(:topic_ids)`
    pub topic_ids: Option<Vec<i64>>,
    /// `options[:min_posts]`
    pub min_posts: Option<i64>,
    /// `options[:max_posts]`
    pub max_posts: Option<i64>,
    /// `options[:status]`: TopicsFilter#filter_status.
    pub status: Option<String>,
    /// `options[:filter] || options[:f]`: liked or tracked topics.
    pub filter: Option<String>,
    /// `options[:search]`: topics with a post matching the term.
    pub search: Option<String>,
    /// discourse-solved's `solved` list param (yes or no).
    pub solved: Option<String>,
    /// discourse-assign's `assigned` list param: a username, a group's
    /// name, `me`, `nobody` or `*`.
    pub assigned: Option<String>,
    /// `assigned` as a clause, resolved by `list` (it reads users and
    /// groups).
    pub assigned_clause: Option<String>,
}

#[derive(Debug)]
pub enum TopicQueryError {
    Db(sqlx::Error),
    Setting(SettingError),
    Unsupported(Unsupported),
}

impl std::fmt::Display for TopicQueryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TopicQueryError::Db(e) => write!(f, "querying topics: {e}"),
            TopicQueryError::Setting(e) => e.fmt(f),
            TopicQueryError::Unsupported(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for TopicQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            TopicQueryError::Db(e) => Some(e),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for TopicQueryError {
    fn from(e: sqlx::Error) -> Self {
        TopicQueryError::Db(e)
    }
}

impl From<SettingError> for TopicQueryError {
    fn from(e: SettingError) -> Self {
        TopicQueryError::Setting(e)
    }
}

impl From<Unsupported> for TopicQueryError {
    fn from(e: Unsupported) -> Self {
        TopicQueryError::Unsupported(e)
    }
}

impl From<crate::guardian::GuardianError> for TopicQueryError {
    fn from(e: crate::guardian::GuardianError) -> Self {
        match e {
            crate::guardian::GuardianError::Db(e) => TopicQueryError::Db(e),
            crate::guardian::GuardianError::Setting(e) => TopicQueryError::Setting(e),
            crate::guardian::GuardianError::Unsupported(e) => TopicQueryError::Unsupported(e),
        }
    }
}

pub struct TopicQuery<'a> {
    pub conn: &'a mut PgConnection,
    pub settings: &'a SiteSettings,
    pub guardian: &'a Guardian,
    pub options: Options,
    /// Set by `list`.
    pub filter: Filter,
    /// Set by `list` from `options.category_id`.
    pub category: CategoryScope,
    /// Set by `list` from `options.tags` (filter_by_tags).
    pub tags: TagScope,
    /// Set by `list` for a logged-in user.
    pub user: UserScope,
}

/// `filter_by_tags`: the WHERE clause and the resolved ids that become
/// `options[:tag_ids]` (TopicList#tags).
#[derive(Debug, Clone, Default)]
pub struct TagScope {
    clauses: Vec<String>,
    /// Any of the tags: the topics joined to topic_tags and tags.
    joins_tags: bool,
    pub tag_ids: Vec<i32>,
    /// The list is of a tag the user muted (remove_muted_tags keeps it).
    viewing_muted: bool,
}

/// The per-user inputs `default_results`, `remove_muted` and the
/// login-only filters read, fetched once per list.
#[derive(Debug, Clone, Default)]
pub struct UserScope {
    /// Read for this query's user: the lists run after it reuse it.
    loaded: bool,
    /// `TopicUser.notification_levels[:muted]` tag_users rows.
    muted_tag_ids: Vec<i32>,
    watched_precedence_over_muted: bool,
    treat_as_new_topic_start_date: Option<NaiveDateTime>,
    /// `user_stats.first_unread_at`
    first_unread_at: Option<NaiveDateTime>,
    first_seen_at: Option<NaiveDateTime>,
    whisperer: bool,
    unified_new: bool,
}

/// Which list is being built: changes joins, filters, order and pinning.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    Latest,
    /// `list_top_for(period)`
    Top(String),
    /// `list_hot`
    Hot,
    /// `list_unread`, logged in only
    Unread,
    /// `list_new`, logged in only
    New,
    /// `list_unseen`, logged in only
    Unseen,
    /// `list_read`, logged in only
    Read,
    /// `list_posted`, logged in only
    Posted,
    /// `list_bookmarks`, logged in only
    Bookmarks,
    /// discourse-topic-voting's `list_votes`
    Votes,
    /// discourse-topic-voting's `list_voted_by(user)`: the topics the user
    /// holds an active vote on (`create_list(:user_topics)`).
    VotedBy(i32),
    /// `list_topics_by(user)`: the topics the user created
    /// (`create_list(:user_topics)`, `filtered_to_user`).
    TopicsBy(i32),
    /// discourse-assign's `list_messages_assigned(user)` and
    /// `list_group_topics_assigned(group)` (`create_list(:assigned)`,
    /// messages included): `direct` leaves out the group's or the user's
    /// groups' side.
    Assigned(crate::plugins::assign::lists::AssignedList),
}

impl Filter {
    /// `TopicList#filter`
    pub fn name(&self) -> &'static str {
        match self {
            Filter::Latest => "latest",
            Filter::Top(_) => "top",
            Filter::Hot => "hot",
            Filter::Unread => "unread",
            Filter::New => "new",
            Filter::Unseen => "unseen",
            Filter::Read => "read",
            Filter::Posted => "posted",
            Filter::Bookmarks => "bookmarks",
            Filter::Votes => "votes",
            Filter::VotedBy(_) | Filter::TopicsBy(_) => "user_topics",
            Filter::Assigned(_) => "assigned",
        }
    }

    /// Whether `default_results` gets `unordered: true`, so the default
    /// order adds no ORDER BY of its own (create_list's unordered lists,
    /// and unread_results/new_results; unseen_results is ordered).
    fn ordering_unordered(&self) -> bool {
        matches!(
            self,
            Filter::Top(_)
                | Filter::Hot
                | Filter::Votes
                | Filter::Unread
                | Filter::New
                | Filter::Read
        )
    }

    /// Whether `default_results` takes `filter` from the request
    /// (`@options[:filter] || @options[:f]`): the lists built from
    /// latest_results, unseen_results, unread_results and new_results,
    /// which pass it no filter of their own. The rest pass create_list's.
    fn filter_from_request(&self) -> bool {
        matches!(
            self,
            Filter::Latest | Filter::Unseen | Filter::Unread | Filter::New
        )
    }

    /// `Discourse.filters - Discourse.anonymous_filters`: ListController's
    /// `ensure_logged_in` lists.
    pub fn requires_login(&self) -> bool {
        !matches!(
            self,
            Filter::Latest
                | Filter::Top(_)
                | Filter::Hot
                | Filter::Votes
                | Filter::VotedBy(_)
                | Filter::TopicsBy(_)
        )
    }

    /// Lists that go through `remove_muted`.
    fn removes_muted(&self) -> bool {
        matches!(
            self,
            Filter::Latest | Filter::Top(_) | Filter::Hot | Filter::New | Filter::Unseen
        )
    }
}

/// The result of `create_list`: the page of topics plus what TopicList
/// carries for the serializer.
pub struct TopicList {
    pub filter: &'static str,
    pub topics: Vec<TopicRow>,
    pub per_page: i64,
    /// `options[:tag_ids]` after filter_by_tags.
    pub tag_ids: Vec<i32>,
    /// discourse-assign's `assigned` option, for the list's
    /// `assigned_messages_count`.
    pub assigned: Option<String>,
}

impl TopicQuery<'_> {
    fn per_page(&self) -> i64 {
        self.options.per_page.unwrap_or(DEFAULT_PER_PAGE)
    }

    fn user_id(&self) -> Option<i32> {
        self.guardian.user_id()
    }

    /// `list_<filter>` -> `create_list`: resolve the scopes, run the
    /// filter's query, page it.
    pub async fn list(&mut self, filter: Filter) -> Result<TopicList, TopicQueryError> {
        if let Filter::Top(period) = &filter {
            // The period names a column; only TopTopic.periods may reach the SQL.
            if !PERIODS.contains(&period.as_str()) {
                return Err(Unsupported("unknown top period").into());
            }
        }
        if filter.requires_login() && self.guardian.is_anonymous() {
            return Err(Unsupported("login-only list for anonymous").into());
        }
        self.check_unported_filters()?;
        if let Some(term) = &self.options.search {
            let config = crate::search::ts_config(&self.settings.get("default_locale")?.to_s());
            crate::search::limits::check(&mut *self.conn, config, term).await?;
        }
        self.options.assigned_clause = self.assigned_clause().await?;
        self.filter = filter;
        self.category = self.category_scope().await?;
        self.tags = self.tag_scope().await?;
        self.load_user_scope().await?;
        self.tags.viewing_muted = self.viewing_muted_tag().await?;
        let per_page = self.per_page();
        let offset = self.options.page * per_page;
        let topics = match &self.filter {
            Filter::Top(_) | Filter::Unseen | Filter::Votes | Filter::Assigned(_) => {
                let order = self.order_clause(None)?;
                self.fetch("TRUE", &order, per_page, offset).await?
            }
            Filter::Unread => {
                let clause = format!("{} AND {}", self.unread_filter(), self.max_age_clause());
                let order = self.order_clause(Some(
                    "CASE WHEN topics.user_id = tu.user_id THEN 1 ELSE 2 END, topics.bumped_at DESC",
                ))?;
                self.fetch(&clause, &order, per_page, offset).await?
            }
            Filter::New => {
                let new = format!(
                    "{} AND {} AND dismissed_topic_users.id IS NULL",
                    self.new_filter(),
                    self.remove_muted_clause(true)?
                );
                let own_first = "CASE WHEN topics.user_id = tu.user_id THEN 1 ELSE 2 END, topics.bumped_at DESC";
                let unread = || format!("{} AND {}", self.unread_filter(), self.max_age_clause());
                // list_new: with unified new, the `subset` picks new_results
                // (topics), unread_results (replies) or both.
                let (clause, order) = match self.options.subset.as_deref() {
                    _ if !self.user.unified_new => (new, "topics.bumped_at DESC"),
                    Some("topics") => (new, "topics.bumped_at DESC"),
                    Some("replies") => (unread(), own_first),
                    _ => (format!("(({new}) OR ({}))", unread()), own_first),
                };
                let order = self.order_clause(Some(order))?;
                self.fetch(&clause, &order, per_page, offset).await?
            }
            Filter::Read => {
                let order = self.order_clause(Some("tu.last_visited_at DESC"))?;
                self.fetch("tu.last_visited_at IS NOT NULL", &order, per_page, offset)
                    .await?
            }
            Filter::Latest
            | Filter::Hot
            | Filter::Posted
            | Filter::Bookmarks
            | Filter::VotedBy(_)
            | Filter::TopicsBy(_) => self.prioritize_pinned_topics().await?,
        };
        Ok(TopicList {
            filter: self.filter.name(),
            topics,
            per_page,
            tag_ids: self.tags.tag_ids.clone(),
            assigned: self.options.assigned.clone(),
        })
    }

    /// discourse-assign's `assigned` custom filter as a clause: nothing for
    /// a viewer who may neither assign anywhere nor see assignments
    /// (assigns_public), nor for a name that is no user or visible group.
    /// Rails joins the assignments, repeating a topic with several; here
    /// each topic comes once.
    async fn assigned_clause(&mut self) -> Result<Option<String>, TopicQueryError> {
        use crate::plugins::PluginError;
        let Some(name) = self
            .options
            .assigned
            .clone()
            .filter(|n| !crate::ruby::is_blank(n))
        else {
            return Ok(None);
        };
        let permissions =
            match crate::plugins::assign::Permissions::load(&mut *self.conn, self.settings).await {
                Ok(p) => p,
                Err(PluginError::Db(e)) => return Err(e.into()),
                Err(PluginError::Setting(e)) => return Err(e.into()),
                Err(PluginError::Unsupported(e)) => return Err(e.into()),
            };
        if !permissions.can_assign_globally(self.guardian)
            && !crate::plugins::assign::public(self.settings)?
        {
            return Ok(None);
        }
        let active = |condition: &str| {
            format!(
                "EXISTS (SELECT 1 FROM assignments a WHERE a.topic_id = topics.id AND a.active{condition})"
            )
        };
        match name.as_str() {
            "nobody" => return Ok(Some(format!("NOT {}", active("")))),
            "*" => return Ok(Some(active(""))),
            _ => {}
        }
        let user_id = if name == "me" {
            Some(
                self.user_id()
                    .ok_or(Unsupported("assigned=me without a user (a 500)"))?,
            )
        } else {
            sqlx::query_scalar("SELECT id FROM users WHERE username_lower = $1")
                .bind(name.to_lowercase())
                .fetch_optional(&mut *self.conn)
                .await?
        };
        if let Some(id) = user_id {
            return Ok(Some(active(&format!(
                " AND a.assigned_to_id = {id} AND a.assigned_to_type = 'User'"
            ))));
        }
        let group_id: Option<i32> = sqlx::query_scalar(&format!(
            "SELECT groups.id FROM groups WHERE {} AND {} AND groups.name = $1 \
             ORDER BY groups.name LIMIT 1",
            crate::user_search::visible_groups_where(self.guardian),
            crate::groups::members_visible_groups_where(self.guardian, "groups"),
        ))
        .bind(name.to_lowercase())
        .fetch_optional(&mut *self.conn)
        .await?;
        Ok(group_id.map(|id| {
            active(&format!(
                " AND a.assigned_to_id = {id} AND a.assigned_to_type = 'Group'"
            ))
        }))
    }

    /// Settings that add filters `default_results` doesn't port yet.
    fn check_unported_filters(&self) -> Result<(), TopicQueryError> {
        let s = self.settings;
        if s.get("mute_all_categories_by_default")?.truthy() {
            return Err(Unsupported("mute_all_categories_by_default in topic lists").into());
        }
        if s.get("default_categories_muted")?.presence().is_some() {
            return Err(Unsupported("default_categories_muted in topic lists").into());
        }
        if self.guardian.is_anonymous()
            && s.get("tagging_enabled")?.truthy()
            && s.get("remove_muted_tags_from_latest")?.to_s() != "never"
            && s.get("default_tags_muted")?.presence().is_some()
        {
            return Err(Unsupported("default_tags_muted in topic lists").into());
        }
        if self.options.search.is_some() && s.get("search_ignore_accents")?.truthy() {
            return Err(Unsupported("the search list filter with search_ignore_accents").into());
        }
        if s.get("shared_drafts_category")?.presence().is_some() {
            return Err(Unsupported("shared_drafts_category in topic lists").into());
        }
        if s.get("max_category_nesting")?.to_i() > 2 && self.guardian.is_authenticated() {
            return Err(
                Unsupported("three-level category nesting in muted category checks").into(),
            );
        }
        Ok(())
    }

    /// The category clauses of `default_results`, computed up front since
    /// they need the subcategory ids and the category's default sort.
    async fn category_scope(&mut self) -> Result<CategoryScope, TopicQueryError> {
        if self.options.category_id.is_none()
            && let Some(param) = self.options.category.clone()
        {
            self.options.category_id = self.get_category_id(&param).await?;
        }
        let Some(category_id) = self.options.category_id else {
            return Ok(CategoryScope::default());
        };
        // discourse-events' order_by_event_date custom filter reorders a
        // category's lists by its topics' event dates.
        if self
            .settings
            .get("sort_categories_by_event_start_date_enabled")?
            .truthy()
        {
            let sorted: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM category_custom_fields WHERE category_id = $1 \
                 AND name = 'sort_topics_by_event_start_date')",
            )
            .bind(category_id)
            .fetch_one(&mut *self.conn)
            .await?;
            if sorted {
                return Err(Unsupported("discourse-events' sort by event start date").into());
            }
        }
        let ids: Vec<i32> = if self.options.no_subcategories {
            vec![category_id]
        } else {
            // Category.subcategory_ids: descendants up to max_category_nesting.
            let nesting = self.settings.get("max_category_nesting")?.to_i();
            sqlx::query_scalar(
                "WITH RECURSIVE subcategories AS ( \
                     SELECT $1::int AS id, 1 AS depth \
                     UNION \
                     SELECT categories.id, subcategories.depth + 1 \
                     FROM categories JOIN subcategories ON subcategories.id = categories.parent_category_id \
                     WHERE subcategories.depth < $2) \
                 SELECT id FROM subcategories",
            )
            .bind(category_id)
            .bind(nesting as i32)
            .fetch_all(&mut *self.conn)
            .await?
        };
        let mut clauses = vec![format!(
            "topics.category_id IN ({})",
            ids.iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )];
        // Subcategory definition topics are hidden, the category's own shown.
        if !self.options.no_subcategories
            && !self
                .settings
                .get("show_category_definitions_in_topic_lists")?
                .truthy()
        {
            clauses.push(format!(
                "(categories.topic_id IS DISTINCT FROM topics.id OR topics.category_id = {category_id})"
            ));
        }
        // The category's default sort applies when no order was given and
        // default_results' `filter` is blank, default, latest or unseen:
        // the lists that take it from the request (latest, unseen, unread,
        // new) unless it names another. Otherwise apply_ordering gets
        // "default", descending.
        let mut order = None;
        let sorts_by_category = self.filter.filter_from_request()
            && matches!(
                self.options.filter.as_deref(),
                None | Some("default") | Some("latest") | Some("unseen")
            );
        if self.options.order.is_none() && sorts_by_category {
            let sort: Option<(Option<String>, Option<bool>)> =
                sqlx::query_as("SELECT sort_order, sort_ascending FROM categories WHERE id = $1")
                    .bind(category_id)
                    .fetch_optional(&mut *self.conn)
                    .await?;
            if let Some((Some(sort_order), ascending)) = sort {
                order = Some((sort_order, ascending.unwrap_or(false)));
            }
        }
        let voting_hot = self.filter == Filter::Hot
            && crate::plugins::topic_voting::enabled(self.settings)?
            && crate::plugins::topic_voting::category_votes(&mut *self.conn, category_id).await?;
        Ok(CategoryScope {
            clauses,
            order,
            pinned_clause: Some(format!(
                "topics.category_id = {category_id} AND pinned_at IS NOT NULL"
            )),
            voting_hot,
        })
    }

    /// `get_category_id`: a number (Ruby's to_i of it), else the id of the
    /// top-level category with that slug, if any.
    async fn get_category_id(&mut self, param: &str) -> Result<Option<i32>, TopicQueryError> {
        if crate::ruby::is_blank(param) {
            return Ok(None);
        }
        let id = crate::ruby::to_i(param);
        if id != 0 {
            // A to_i past the int column matches no category.
            return Ok(Some(i32::try_from(id).unwrap_or(-1)));
        }
        Ok(sqlx::query_scalar(
            "SELECT id FROM categories WHERE slug = $1 AND parent_category_id IS NULL ORDER BY id LIMIT 1",
        )
        .bind(param)
        .fetch_optional(&mut *self.conn)
        .await?)
    }

    /// `filter_by_tags`, run when tagging is enabled. Tag names resolve to
    /// visible tags (synonyms to their target). With `match_all_tags`
    /// every named tag must exist, else the list is empty (`result.none`);
    /// without it, `joins(:tags)` keeps topics with any of them. `no_tags`
    /// keeps untagged topics only, and `exclude_tag` drops the topics with
    /// that tag unless it is hidden from the viewer.
    async fn tag_scope(&mut self) -> Result<TagScope, TopicQueryError> {
        if !self.settings.get("tagging_enabled")?.truthy() {
            return Ok(TagScope::default());
        }
        let mut scope = self.tags_clause().await?;
        // exclude_tag: the visible tags it names, synonyms as their target
        // (65db4f605a3); a tag the viewer can't see excludes nothing.
        if let Some(exclude) = self.options.exclude_tag.clone() {
            let ids = crate::tags::resolve_tag_ids(
                &mut *self.conn,
                self.guardian,
                self.settings,
                std::slice::from_ref(&exclude),
            )
            .await?;
            if !ids.is_empty() {
                let ids = ids.iter().map(i32::to_string).collect::<Vec<_>>().join(",");
                scope.clauses.push(format!(
                    "topics.id NOT IN (SELECT topic_tags.topic_id FROM topic_tags \
                     WHERE topic_tags.tag_id IN ({ids}))"
                ));
            }
        }
        Ok(scope)
    }

    /// `DiscourseTagging.visible_tags(guardian)`'s ids, as a subquery.
    fn visible_tag_ids(&self) -> Result<String, TopicQueryError> {
        Ok(crate::tags::visible_tag_ids_subquery(
            self.guardian,
            self.settings,
        )?)
    }

    /// `filter_by_tags`' tags and no_tags clauses.
    async fn tags_clause(&mut self) -> Result<TagScope, TopicQueryError> {
        if self.options.tags.is_empty() {
            if self.options.no_tags {
                // Untagged as far as the viewer sees: a topic with only tags
                // they can't see counts (visible_topic_tags, 65db4f605a3).
                return Ok(TagScope {
                    clauses: vec![format!(
                        "NOT EXISTS (SELECT 1 FROM topic_tags WHERE topic_tags.topic_id = topics.id \
                         AND topic_tags.tag_id IN {})",
                        crate::tags::visible_tag_ids_subquery(self.guardian, self.settings)?
                    )],
                    ..TagScope::default()
                });
            }
            return Ok(TagScope::default());
        }
        let tag_ids = crate::tags::resolve_tag_ids(
            &mut *self.conn,
            self.guardian,
            self.settings,
            &self.options.tags,
        )
        .await?;
        if !self.options.match_all_tags {
            let ids = tag_ids
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            return Ok(TagScope {
                clauses: vec![if ids.is_empty() {
                    "FALSE".to_string()
                } else {
                    format!("tags.id IN ({ids})")
                }],
                joins_tags: true,
                tag_ids,
                viewing_muted: false,
            });
        }
        let clause = if tag_ids.len() == self.options.tags.len() {
            let mut joined = String::new();
            for (index, id) in tag_ids.iter().enumerate() {
                let subquery =
                    format!("(SELECT topic_id FROM topic_tags WHERE tag_id = {id}) t{index}");
                if index == 0 {
                    joined = subquery;
                } else {
                    joined = format!(
                        "{joined} INNER JOIN {subquery} ON t{index}.topic_id = t0.topic_id"
                    );
                }
            }
            format!("topics.id IN (SELECT t0.topic_id FROM {joined})")
        } else {
            "FALSE".to_string()
        };
        Ok(TagScope {
            clauses: vec![clause],
            tag_ids,
            ..TagScope::default()
        })
    }

    /// remove_muted_tags' check for a list of a tag the user muted: whether
    /// the first tag asked for, as a visible tag (a synonym its target,
    /// `visible_tag_ids_resolving_synonyms` since Discourse 65db4f605a3),
    /// is among the muted ones (not with no_tags).
    async fn viewing_muted_tag(&mut self) -> Result<bool, TopicQueryError> {
        let (Some(_), Some(first)) = (self.user_id(), self.options.first_tag.as_deref()) else {
            return Ok(false);
        };
        if self.options.no_tags || self.user.muted_tag_ids.is_empty() {
            return Ok(false);
        }
        let viewed: Vec<i32> = sqlx::query_scalar(&format!(
            "SELECT COALESCE(tags.target_tag_id, tags.id) FROM tags \
             WHERE lower(tags.name) = $1 AND {}",
            crate::tags::visible_tags_where(self.guardian, self.settings)?
        ))
        .bind(first.to_lowercase())
        .fetch_all(&mut *self.conn)
        .await?;
        Ok(viewed.iter().any(|id| self.user.muted_tag_ids.contains(id)))
    }

    /// user_scope once per TopicQuery: a topic's suggested lists run
    /// several queries for the same user.
    async fn load_user_scope(&mut self) -> Result<(), TopicQueryError> {
        if !self.user.loaded {
            self.user = self.user_scope().await?;
        }
        Ok(())
    }

    /// The user's muting, new-topic and tracking inputs, in two queries.
    async fn user_scope(&mut self) -> Result<UserScope, TopicQueryError> {
        let Some(uid) = self.user_id() else {
            return Ok(UserScope::default());
        };
        let row: (Option<bool>, Option<NaiveDateTime>, Option<NaiveDateTime>) = sqlx::query_as(
            "SELECT uo.watched_precedence_over_muted, us.first_unread_at, u.first_seen_at \
             FROM users u LEFT JOIN user_options uo ON uo.user_id = u.id \
             LEFT JOIN user_stats us ON us.user_id = u.id WHERE u.id = $1",
        )
        .bind(uid)
        .fetch_one(&mut *self.conn)
        .await?;
        let muted_tag_ids = if self.settings.get("tagging_enabled")?.truthy()
            && self.settings.get("remove_muted_tags_from_latest")?.to_s() != "never"
        {
            // TagUser.lookup(user, :muted): visible_for, the tags the user
            // sees (65db4f605a3).
            sqlx::query_scalar(&format!(
                "SELECT tag_id FROM tag_users WHERE user_id = $1 AND notification_level = 0 \
                 AND tag_id IN {} ORDER BY tag_id",
                self.visible_tag_ids()?
            ))
            .bind(uid)
            .fetch_all(&mut *self.conn)
            .await?
        } else {
            Vec::new()
        };
        Ok(UserScope {
            loaded: true,
            muted_tag_ids,
            watched_precedence_over_muted: row.0.unwrap_or(false),
            treat_as_new_topic_start_date: self
                .guardian
                .treat_as_new_topic_start_date(&mut *self.conn, self.settings)
                .await?,
            first_unread_at: row.1,
            first_seen_at: row.2,
            whisperer: self.guardian.is_whisperer(self.settings)?,
            unified_new: self
                .guardian
                .upcoming_change_enabled(&mut *self.conn, self.settings, "enable_unified_new")
                .await?,
        })
    }

    /// The joins after `categories`: `tu` for a user, `category_users`
    /// when muting applies, `dismissed_topic_users` for new, then the
    /// filter's own table.
    fn joins(&self) -> String {
        let mut joins = String::new();
        if let Some(uid) = self.user_id() {
            joins.push_str(&format!(
                " LEFT OUTER JOIN topic_users AS tu ON (topics.id = tu.topic_id AND tu.user_id = {uid})"
            ));
            if self.filter.removes_muted() {
                joins.push_str(&format!(
                    " LEFT JOIN category_users ON category_users.category_id = topics.category_id AND category_users.user_id = {uid}"
                ));
            }
            if self.filter == Filter::New {
                joins.push_str(&format!(
                    " LEFT JOIN dismissed_topic_users ON dismissed_topic_users.topic_id = topics.id AND dismissed_topic_users.user_id = {uid}"
                ));
            }
        }
        // filter_by_tags without match_all_tags: `joins(:tags)`.
        if self.tags.joins_tags {
            joins.push_str(
                " INNER JOIN topic_tags ON topic_tags.topic_id = topics.id \
                 INNER JOIN tags ON tags.id = topic_tags.tag_id",
            );
        }
        match &self.filter {
            Filter::Top(_) => {
                joins.push_str(" INNER JOIN top_topics ON top_topics.topic_id = topics.id")
            }
            Filter::Hot if !self.category.voting_hot => {
                joins.push_str(" JOIN topic_hot_scores ON topics.id = topic_hot_scores.topic_id")
            }
            _ => {}
        }
        joins
    }

    /// The WHERE clause of `default_results`: not deleted, category
    /// readable (or none; admins skip this), not a PM, not a category
    /// definition topic (no_definitions), the category and tag scopes,
    /// visible unless the user may see unlisted topics; then the filter's
    /// own clause and `remove_muted` where the list applies it.
    fn where_clause(&self) -> Result<String, TopicQueryError> {
        // status=deleted swaps the deleted_at scope for its opposite, or
        // finds nothing for those who may not see deleted topics.
        let deleted = self.options.status.as_deref() == Some("deleted");
        let show_deleted = deleted && self.guardian.can_see_deleted(self.settings)?;
        let mut clauses = vec![if show_deleted {
            "topics.deleted_at IS NOT NULL".to_string()
        } else {
            "topics.deleted_at IS NULL".to_string()
        }];
        if deleted && !show_deleted {
            clauses.push("FALSE".to_string());
        }
        let admin_sees_all = self.guardian.is_admin()
            && !self
                .settings
                .get("suppress_secured_categories_from_admin")?
                .truthy();
        if !admin_sees_all {
            clauses.push(format!(
                "(topics.category_id IS NULL OR categories.id IN ({}))",
                self.guardian.allowed_category_ids_sql(self.settings)?
            ));
        }
        // default_results(include_pms: true) for discourse-assign's lists.
        if !matches!(self.filter, Filter::Assigned(_)) {
            clauses.push("topics.archetype <> 'private_message'".to_string());
        }
        if self.options.no_definitions {
            clauses.push("COALESCE(categories.topic_id, 0) <> topics.id".to_string());
        }
        clauses.extend(self.category.clauses.iter().cloned());
        clauses.extend(self.tags.clauses.iter().cloned());
        // default_results: unlisted topics for those who may see them, and
        // in a list of one's own topics.
        let viewing_own = matches!(self.filter, Filter::TopicsBy(id) if self.user_id() == Some(id));
        if !self.guardian.can_see_unlisted_topics() && !viewing_own {
            clauses.push("topics.visible = TRUE".to_string());
        }
        clauses.extend(self.request_clauses()?);
        match &self.filter {
            Filter::Top(period) => clauses.push(format!("top_topics.{period}_score > 0")),
            Filter::Unseen => {
                let col = self.highest_column();
                clauses.push(match self.user.first_seen_at {
                    Some(t) => format!("topics.bumped_at >= '{}'", sql_time(t)),
                    None => "FALSE".to_string(),
                });
                clauses.push(format!(
                    "(tu.last_read_post_number IS NULL OR tu.last_read_post_number < topics.{col})"
                ));
            }
            Filter::Posted => clauses.push("tu.posted".to_string()),
            Filter::Bookmarks => clauses.push("tu.bookmarked".to_string()),
            Filter::VotedBy(user_id) => clauses.push(format!(
                "topics.id IN (SELECT topic_id FROM topic_voting_votes WHERE user_id = {user_id} AND NOT archive)"
            )),
            Filter::TopicsBy(user_id) => clauses.push(format!("topics.user_id = {user_id}")),
            Filter::Assigned(list) => clauses.push(list.clause()),
            _ => {}
        }
        // discourse-topic-voting's results filter callback: state=my_votes
        // keeps the user's active votes. Only latest_results and
        // unseen_results hand it the request's options; unread_results and
        // new_results pass their own, empty ones.
        if let Some(uid) = self.user_id()
            && self.options.state.as_deref() == Some("my_votes")
            && matches!(self.filter, Filter::Latest | Filter::Unseen)
            && crate::plugins::topic_voting::enabled(self.settings)?
        {
            clauses.push(format!(
                "topics.id IN (SELECT topic_id FROM topic_voting_votes WHERE user_id = {uid} AND NOT archive)"
            ));
        }
        // New applies remove_muted inside its own (possibly OR'd) clause.
        if self.filter.removes_muted() && self.filter != Filter::New {
            clauses.push(self.remove_muted_clause(false)?);
        }
        Ok(clauses.join(" AND "))
    }

    /// The rest of `default_results`: the request's topic_ids, search,
    /// state, before, bumped_before, status, filter, max_posts and
    /// min_posts, then the custom filters (discourse-solved's `solved`).
    fn request_clauses(&self) -> Result<Vec<String>, TopicQueryError> {
        let o = &self.options;
        let uid = self.user_id();
        let mut clauses = Vec::new();
        if let Some(ids) = &o.topic_ids {
            clauses.push(if ids.is_empty() {
                "FALSE".to_string()
            } else {
                format!("topics.id IN ({})", join_ids(ids))
            });
        }
        let min_length = self.settings.get("min_search_term_length")?.to_i();
        if let Some(term) = &o.search
            && term.chars().count() as i64 >= min_length
        {
            let config = crate::search::ts_config(&self.settings.get("default_locale")?.to_s());
            let ts_query = format!(
                "REGEXP_REPLACE(TO_TSQUERY('{config}', {})::text, '<->|<\\d+>', '&', 'g')::tsquery",
                crate::user_search::quote(&crate::search::ts_query_value(term, "", true))
            );
            clauses.push(format!(
                "topics.id IN (SELECT pp.topic_id FROM post_search_data pd \
                 JOIN posts pp ON pp.id = pd.post_id WHERE pd.search_data @@ {ts_query} \
                 AND NOT pp.hidden AND pp.deleted_at IS NULL AND pp.post_type IN ({}))",
                self.guardian
                    .visible_post_types(self.settings)?
                    .iter()
                    .map(i32::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        match (o.state.as_deref(), uid) {
            // A category or tag notification level, not a topic's.
            (Some("watching_first_post"), None) => clauses.push("FALSE".to_string()),
            (Some("watching_first_post"), Some(uid)) => {
                let categories = format!(
                    "topics.category_id IN (SELECT category_id FROM category_users \
                     WHERE user_id = {uid} AND notification_level = 4)"
                );
                clauses.push(if self.settings.get("tagging_enabled")?.truthy() {
                    // TagUser.lookup(user, :watching_first_post): visible tags.
                    format!(
                        "(({categories}) OR (topics.id IN (SELECT topic_id FROM topic_tags \
                         WHERE tag_id IN (SELECT tag_id FROM tag_users \
                         WHERE user_id = {uid} AND notification_level = 4 AND tag_id IN {}))))",
                        self.visible_tag_ids()?
                    )
                } else {
                    categories
                });
            }
            (Some(state), Some(uid)) => {
                if let Some(level) = topic_notification_level(state) {
                    clauses.push(format!(
                        "topics.id IN (SELECT topic_id FROM topic_users \
                         WHERE user_id = {uid} AND notification_level = {level})"
                    ));
                }
            }
            _ => {}
        }
        let now = crate::clock::now_naive();
        for (days, column) in [(o.before, "created_at"), (o.bumped_before, "bumped_at")] {
            if let Some(days) = days.filter(|d| *d > 0) {
                let since = chrono::Duration::try_days(days)
                    .and_then(|d| now.checked_sub_signed(d))
                    .filter(|t| chrono::Datelike::year(t) >= 1)
                    .ok_or(Unsupported(
                        "a before or bumped_before reaching back past year 1",
                    ))?;
                clauses.push(format!("topics.{column} < '{}'", sql_time(since)));
            }
        }
        if let Some(status) = o.status.as_deref() {
            clauses.extend(self.status_clause(status)?);
        }
        if let (Some(filter), Some(uid)) = (o.filter.as_deref(), uid) {
            match filter {
                "liked" => clauses.push(format!(
                    "topics.id IN (SELECT pp.topic_id FROM post_actions pa \
                     JOIN posts pp ON pp.id = pa.post_id \
                     WHERE pa.user_id = {uid} AND pa.post_action_type_id = 2 \
                     AND pa.deleted_at IS NULL)"
                )),
                "tracked" => clauses.push(self.tracked_clause(uid)?),
                _ => {}
            }
        }
        if let Some(max) = o.max_posts {
            clauses.push(format!("topics.posts_count <= {max}"));
        }
        if let Some(min) = o.min_posts {
            clauses.push(format!("topics.posts_count >= {min}"));
        }
        // discourse-assign's TopicQuery custom filter, enabled or not.
        if let Some(clause) = &o.assigned_clause {
            clauses.push(clause.clone());
        }
        // discourse-solved's TopicQuery custom filter, enabled or not.
        match o.solved.as_deref() {
            Some("yes") => clauses.push(solved_clause()),
            Some("no") => clauses.push(self.unsolved_clause()?),
            _ => {}
        }
        Ok(clauses)
    }

    /// `TopicsFilter#filter_status`; deleted is where_clause's. An unknown
    /// status is an invalid filter, which leaves the list as it is.
    fn status_clause(&self, status: &str) -> Result<Vec<String>, TopicQueryError> {
        Ok(match status {
            "open" => vec!["NOT topics.closed AND NOT topics.archived".to_string()],
            "closed" => vec!["topics.closed".to_string()],
            "archived" => vec!["topics.archived".to_string()],
            "listed" => vec!["topics.visible".to_string()],
            "unlisted" => vec!["NOT topics.visible".to_string()],
            // joins(:category): topics in a category, which is public.
            "public" => {
                vec!["categories.id IS NOT NULL AND NOT categories.read_restricted".to_string()]
            }
            "noreplies" => vec!["topics.posts_count = 1".to_string()],
            "single_user" | "single-user" => vec!["topics.participant_count = 1".to_string()],
            "scheduled" => vec![format!(
                "topics.id IN (SELECT topic_timers.timerable_id FROM topic_timers \
                 WHERE topic_timers.type = 'TopicTimer' AND topic_timers.deleted_at IS NULL \
                 AND topic_timers.status_type = {})",
                crate::topic_timer::types::PUBLISH_TO_CATEGORY
            )],
            // discourse-solved's status filters, while it is enabled.
            "solved" if crate::plugins::solved::enabled(self.settings)? => vec![solved_clause()],
            "unsolved" if crate::plugins::solved::enabled(self.settings)? => {
                vec![self.unsolved_clause()?]
            }
            _ => Vec::new(),
        })
    }

    /// discourse-solved's unsolved callback: no accepted answer, and, unless
    /// solved is allowed on all topics, in a category with accepted answers
    /// or tagged with one of enable_solved_tags.
    fn unsolved_clause(&self) -> Result<String, TopicQueryError> {
        let mut clause = "topics.id NOT IN (SELECT topic_id FROM discourse_solved_solved_topics) \
             AND topics.archetype <> 'private_message'"
            .to_string();
        if !self.settings.get("allow_solved_on_all_topics")?.truthy() {
            let names = self.settings.get("enable_solved_tags")?.to_s();
            let names: Vec<String> = names.split('|').map(crate::user_search::quote).collect();
            clause.push_str(&format!(
                " AND (topics.category_id IN (SELECT category_id FROM discourse_solved_category_settings \
                 WHERE enable_accepted_answers) \
                 OR topics.id IN (SELECT topic_id FROM topic_tags WHERE tag_id IN \
                 (SELECT id FROM tags WHERE name IN ({}))))",
                names.join(",")
            ));
        }
        Ok(clause)
    }

    /// `TopicQuery.tracked_filter`: topics in a category the user tracks or
    /// watches (or whose parent they do), or with such a tag.
    fn tracked_clause(&self, uid: i32) -> Result<String, TopicQueryError> {
        let tracked = format!(
            "SELECT cd.category_id FROM category_users cd \
             WHERE cd.user_id = {uid} AND cd.notification_level >= 2"
        );
        let mut sql = format!(
            "topics.category_id IN (SELECT c.id FROM categories c \
             WHERE (c.id IN ({tracked})) OR c.parent_category_id IN ({tracked}))"
        );
        if self.settings.get("tagging_enabled")?.truthy() {
            // TagUser.visible_for(user): the tags the user sees (65db4f605a3).
            sql.push_str(&format!(
                " OR topics.id IN (SELECT tt.topic_id FROM topic_tags tt WHERE tt.tag_id IN \
                 (SELECT tu.tag_id FROM tag_users tu \
                 WHERE tu.user_id = {uid} AND tu.notification_level >= 2 AND tu.tag_id IN {}))",
                self.visible_tag_ids()?
            ));
        }
        Ok(format!("({sql})"))
    }

    fn highest_column(&self) -> &'static str {
        if self.user.whisperer {
            "highest_staff_post_number"
        } else {
            "highest_post_number"
        }
    }

    /// `TopicQuery.unread_filter`
    fn unread_filter(&self) -> String {
        format!(
            "(tu.last_read_post_number < topics.{}) AND (COALESCE(tu.notification_level, 1) >= 2)",
            self.highest_column()
        )
    }

    /// `TopicQuery.new_filter`
    fn new_filter(&self) -> String {
        let start = match self.user.treat_as_new_topic_start_date {
            Some(t) => format!("topics.created_at >= '{}'", sql_time(t)),
            None => "FALSE".to_string(),
        };
        format!(
            "({start}) AND (tu.last_read_post_number IS NULL) AND (COALESCE(tu.notification_level, 2) >= 2)"
        )
    }

    /// `apply_max_age_limit` without `max_age`: `topics.updated_at >=
    /// user_stats.first_unread_at`, which with no stat compares against
    /// NULL and matches nothing.
    fn max_age_clause(&self) -> String {
        match self.user.first_unread_at {
            Some(t) => format!("(topics.updated_at >= '{}')", sql_time(t)),
            None => "FALSE".to_string(),
        }
    }

    /// `remove_muted` for a user: muted topics, muted categories (unless
    /// the list is scoped to one, watched tags take precedence, or the
    /// topic is tracked/watched) and muted tags. Anonymous lists have
    /// nothing to remove (the default_* settings are refused up front).
    ///
    /// `new_results` passes remove_muted its own options, not the
    /// request's: no category to exclude, no state, no tags.
    fn remove_muted_clause(&self, new_results: bool) -> Result<String, TopicQueryError> {
        let Some(uid) = self.user_id() else {
            return Ok("TRUE".to_string());
        };
        let mut clauses = Vec::new();
        // remove_muted_topics, unless the list asks for muted topics.
        if new_results || self.options.state.as_deref() != Some("muted") {
            clauses.push("(COALESCE(tu.notification_level,1) > 0)".to_string());
        }
        let category_id = if new_results {
            -1
        } else {
            self.options.category_id.unwrap_or(-1)
        };
        let watched = if self.user.watched_precedence_over_muted {
            // TagUser.visible_for(user): watched tags the user sees.
            format!(
                " OR EXISTS (SELECT 1 FROM topic_tags watched_topic_tags \
                 WHERE watched_topic_tags.topic_id = topics.id AND watched_topic_tags.tag_id IN \
                 (SELECT tag_id FROM tag_users WHERE user_id = {uid} AND notification_level >= 3 \
                  AND tag_id IN {}))",
                self.visible_tag_ids()?
            )
        } else {
            String::new()
        };
        // indirectly_muted_category_ids: subcategories with no row of their
        // own whose parent the user muted (two nesting levels).
        let indirectly_muted = format!(
            "SELECT categories.id FROM categories \
             LEFT JOIN categories categories2 ON categories2.id = categories.parent_category_id \
             LEFT JOIN category_users ON category_users.category_id = categories.id AND category_users.user_id = {uid} \
             LEFT JOIN category_users category_users2 ON category_users2.category_id = categories2.id AND category_users2.user_id = {uid} \
             WHERE categories.parent_category_id IS NOT NULL \
             AND (category_users.id IS NULL AND COALESCE(category_users2.notification_level, 1) = 0)"
        );
        clauses.push(format!(
            "(topics.category_id = {category_id} \
             OR (COALESCE(category_users.notification_level, 1) <> 0 \
             AND (topics.category_id IS NULL OR topics.category_id NOT IN ({indirectly_muted}))){watched} \
             OR tu.notification_level > 1)"
        ));
        if let Some(muted_tags) = self.muted_tags_clause(new_results)? {
            clauses.push(muted_tags);
        }
        Ok(clauses.join(" AND "))
    }

    /// `TopicQuery.remove_muted_tags` for a user.
    fn muted_tags_clause(&self, new_results: bool) -> Result<Option<String>, TopicQueryError> {
        if self.user.muted_tag_ids.is_empty() {
            return Ok(None);
        }
        // A list filtered by a tag the user muted shows it anyway.
        if !new_results && self.tags.viewing_muted {
            return Ok(None);
        }
        Ok(crate::tags::remove_muted_tags_condition(
            self.guardian,
            self.settings,
            &self.user.muted_tag_ids,
            self.user.watched_precedence_over_muted,
        )?)
    }

    /// The list's ORDER BY: `apply_ordering`'s (the request's order, else
    /// the category's default sort or "default"), then the list's own
    /// order (`list_order`, or top's, hot's and votes' blocks).
    fn order_clause(&self, list_order: Option<&str>) -> Result<String, TopicQueryError> {
        // discourse-topic-voting's results filter callback reorders the
        // latest and unseen lists (TopicQuery.results_filter_callbacks).
        if self.options.order.as_deref() == Some("votes")
            && matches!(self.filter, Filter::Latest | Filter::Unseen)
            && crate::plugins::topic_voting::enabled(self.settings)?
        {
            return Ok(crate::plugins::topic_voting::votes_order(
                self.options.ascending,
            ));
        }
        let block = match &self.filter {
            _ if list_order.is_some() => list_order.map(str::to_string),
            Filter::Top(period) => Some(format!(
                "COALESCE(top_topics.{period}_score, 0) DESC, topics.bumped_at DESC"
            )),
            // discourse-topic-voting's list_hot for a voting category.
            Filter::Hot if self.category.voting_hot => Some(format!(
                "{} DESC, COALESCE((SELECT votes_count FROM topic_voting_topic_vote_count v \
                 WHERE v.topic_id = topics.id), 0) DESC, topics.bumped_at DESC",
                crate::plugins::topic_voting::TRENDING_SCORE_SQL
            )),
            Filter::Hot => Some("topic_hot_scores.score DESC".to_string()),
            Filter::Votes => Some(crate::plugins::topic_voting::votes_order(false)),
            _ => None,
        };
        match (self.apply_ordering()?, block) {
            (Some(ordered), Some(block)) => Ok(format!("{ordered}, {block}")),
            (Some(ordered), None) => Ok(ordered),
            (None, Some(block)) => Ok(block),
            (None, None) => Err(Unsupported("a topic list without an order").into()),
        }
    }

    /// `apply_ordering` as default_results runs it: the request's order and
    /// ascending; with a category and no order, the category's sort when
    /// it applies, else "default" descending. An order outside
    /// SORTABLE_MAPPING is "default", which adds nothing descending on an
    /// unordered list and is bumped_at otherwise.
    fn apply_ordering(&self) -> Result<Option<String>, TopicQueryError> {
        let (order, ascending) = match (&self.options.order, &self.category.order) {
            (Some(order), _) => (Some(order.as_str()), self.options.ascending),
            (None, Some((order, ascending))) => (Some(order.as_str()), *ascending),
            (None, None) if self.options.category_id.is_some() => (None, false),
            (None, None) => (None, self.options.ascending),
        };
        let dir = if ascending { "ASC" } else { "DESC" };
        match sort_column(order, self.settings)? {
            Some(column) => Ok(Some(format!("{column} {dir}"))),
            None if !ascending && self.filter.ordering_unordered() => Ok(None),
            None => Ok(Some(format!("topics.bumped_at {dir}"))),
        }
    }

    /// `unread_results` / `new_results` as `list_suggested_for` runs them
    /// for a logged-in user: unordered default_results, `suggested_ordering`
    /// (the topic's category first, then bumped_at), and the builder's
    /// exclusions (the topic, those already suggested, unlisted ones)
    /// applied before the limit. Unread uses `max_age` days on bumped_at.
    pub async fn suggested(
        &mut self,
        filter: Filter,
        topic_category_id: Option<i32>,
        exclude: &[i32],
        max_age_days: i64,
        per_page: i64,
    ) -> Result<Vec<TopicRow>, TopicQueryError> {
        if self.guardian.is_anonymous() {
            return Err(Unsupported("suggested unread or new for anonymous").into());
        }
        self.check_unported_filters()?;
        self.filter = filter.clone();
        self.category = self.category_scope().await?;
        self.tags = self.tag_scope().await?;
        self.load_user_scope().await?;
        let category_first = topic_category_id
            .map(|id| format!("CASE WHEN topics.category_id = {id} THEN 0 ELSE 1 END, "))
            .unwrap_or_default();
        let excluded = exclude
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let builder = format!("topics.id <> ALL(ARRAY[{excluded}]::int[]) AND topics.visible");
        // apply_max_age_limit: the later of first_unread_at and max_age
        // days ago.
        let max_age = crate::clock::now_naive() - chrono::Duration::days(max_age_days);
        let since = self
            .user
            .first_unread_at
            .map_or(max_age, |t| t.max(max_age));
        let unread = format!(
            "{} AND topics.bumped_at >= '{}'",
            self.unread_filter(),
            sql_time(since)
        );
        let new = format!(
            "{} AND {} AND dismissed_topic_users.id IS NULL",
            self.new_filter(),
            self.remove_muted_clause(true)?
        );
        let own_first = "CASE WHEN topics.user_id = tu.user_id THEN 1 ELSE 2 END, ";
        let (clause, order) = match filter {
            Filter::Unread => (
                format!("{unread} AND {builder}"),
                format!("{own_first}{category_first}topics.bumped_at DESC"),
            ),
            // new_and_unread_results, with unified new.
            Filter::New if self.user.unified_new => (
                format!("(({new}) OR ({unread})) AND {builder}"),
                format!("{own_first}{category_first}topics.bumped_at DESC"),
            ),
            Filter::New => (
                format!("{new} AND {builder}"),
                format!("{category_first}topics.bumped_at DESC"),
            ),
            _ => return Err(Unsupported("suggested topics from other lists").into()),
        };
        self.fetch(&clause, &order, per_page, 0).await
    }

    /// A deterministic stand-in for `random_suggested`: default_results
    /// (with remove_muted) of open, unarchived, visible topics not
    /// excluded, the topic's category first, then by bumped_at. Never
    /// matches Rails' random pick.
    ///
    /// The candidates are RandomTopicSelector's: its global cache is filled
    /// anonymously (public categories only), its cache for the topic's
    /// category as the system user (that category and its subcategories,
    /// restricted or not), both from topics younger than
    /// suggested_topics_max_days_old.
    pub async fn random_suggested(
        &mut self,
        topic_category_id: Option<i32>,
        exclude: &[i32],
        count: i64,
    ) -> Result<Vec<TopicRow>, TopicQueryError> {
        self.check_unported_filters()?;
        self.filter = Filter::Latest;
        self.options.no_definitions = true;
        self.category = self.category_scope().await?;
        self.tags = self.tag_scope().await?;
        self.load_user_scope().await?;
        let excluded = exclude
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let max_age = crate::clock::now_naive()
            - chrono::Duration::days(self.settings.get("suggested_topics_max_days_old")?.to_i());
        let category = topic_category_id.unwrap_or(-1);
        let clause = format!(
            "topics.id <> ALL(ARRAY[{excluded}]::int[]) AND topics.visible \
             AND NOT topics.closed AND NOT topics.archived \
             AND topics.created_at > '{}' \
             AND (topics.category_id IS NULL OR NOT categories.read_restricted \
                  OR categories.id IN (WITH RECURSIVE own(id) AS ( \
                    SELECT id FROM categories WHERE id = {category} \
                    UNION SELECT c.id FROM categories c JOIN own ON c.parent_category_id = own.id) \
                  SELECT id FROM own))",
            sql_time(max_age)
        );
        let order = format!(
            "CASE WHEN topics.category_id = {category} THEN 0 ELSE 1 END, topics.bumped_at DESC"
        );
        self.fetch(&clause, &order, count, 0).await
    }

    /// The ids of `new_results`, `unread_results` or
    /// `new_and_unread_results` without a limit, narrowed by `extra`
    /// (TopicsController#reset_new's scopes).
    pub async fn new_and_unread_ids(
        &mut self,
        new: bool,
        unread: bool,
        extra: &str,
    ) -> Result<Vec<i32>, TopicQueryError> {
        self.check_unported_filters()?;
        self.filter = Filter::New;
        self.category = self.category_scope().await?;
        self.tags = self.tag_scope().await?;
        self.load_user_scope().await?;
        let new_clause = format!(
            "{} AND {} AND dismissed_topic_users.id IS NULL",
            self.new_filter(),
            self.remove_muted_clause(true)?
        );
        let unread_clause = format!("{} AND {}", self.unread_filter(), self.max_age_clause());
        let clause = match (new, unread) {
            (true, true) => format!("(({new_clause}) OR ({unread_clause}))"),
            (true, false) => new_clause,
            (false, true) => unread_clause,
            (false, false) => return Ok(Vec::new()),
        };
        let sql = format!(
            "SELECT topics.id FROM topics \
             LEFT OUTER JOIN categories ON categories.id = topics.category_id{joins} \
             WHERE {} AND ({clause}) AND ({extra})",
            self.where_clause()?,
            joins = self.joins(),
        );
        Ok(sqlx::query_scalar(&sql).fetch_all(&mut *self.conn).await?)
    }

    async fn fetch(
        &mut self,
        extra_where: &str,
        order: &str,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TopicRow>, TopicQueryError> {
        let sql = format!(
            "SELECT {TOPIC_COLUMNS} FROM topics \
             LEFT OUTER JOIN categories ON categories.id = topics.category_id{joins} \
             WHERE {} AND ({extra_where}) ORDER BY {order} LIMIT $1 OFFSET $2",
            self.where_clause()?,
            joins = self.joins(),
        );
        let mut topics: Vec<TopicRow> = sqlx::query_as(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(&mut *self.conn)
            .await?;
        // `joins(:tags)` repeats a topic per matching tag; the eager load of
        // the category keeps one record per topic, at its first row.
        if self.tags.joins_tags {
            let mut seen = std::collections::HashSet::new();
            topics.retain(|t| seen.insert(t.id));
        }
        Ok(topics)
    }

    /// `prioritize_pinned_topics`: pinned topics (globally, or in the
    /// category; not ones the user cleared) first, newest pin first, then
    /// the rest in list order.
    async fn prioritize_pinned_topics(&mut self) -> Result<Vec<TopicRow>, TopicQueryError> {
        let per_page = self.per_page();
        let page = self.options.page;
        let order = self.order_clause(None)?;
        // apply_pinning: only with the default/activity order (the request's,
        // not the category's default sort).
        let apply_pinning = matches!(
            self.options.order.as_deref(),
            None | Some("activity") | Some("default")
        );
        if !apply_pinning {
            return self.fetch("TRUE", &order, per_page, page * per_page).await;
        }
        let mut pinned_clause = self
            .category
            .pinned_clause
            .clone()
            .unwrap_or_else(|| "pinned_globally AND pinned_at IS NOT NULL".to_string());
        if self.user_id().is_some() {
            pinned_clause.push_str(
                " AND (topics.pinned_at > tu.cleared_pinned_at OR tu.cleared_pinned_at IS NULL)",
            );
        }
        let pinned_clause = pinned_clause.as_str();
        let unpinned_clause = format!("NOT ({pinned_clause})");

        if page == 0 {
            let mut topics = self
                .fetch(pinned_clause, "topics.pinned_at DESC", per_page, 0)
                .await?;
            let unpinned = self.fetch(&unpinned_clause, &order, per_page, 0).await?;
            topics.extend(unpinned);
            topics.truncate(per_page as usize);
            Ok(topics)
        } else {
            let pinned_count: i64 = self
                .fetch(pinned_clause, "topics.pinned_at DESC", per_page, 0)
                .await?
                .len() as i64;
            let offset = (page * per_page - pinned_count).max(0);
            self.fetch(&unpinned_clause, &order, per_page, offset).await
        }
    }
}

/// `apply_ordering`'s SORTABLE_MAPPING for a requested order: the column
/// and direction, bumped_at for "default" and orders it doesn't map.
pub fn sortable_order(
    order: Option<&str>,
    ascending: bool,
    settings: &SiteSettings,
) -> Result<String, TopicQueryError> {
    let column = sort_column(order, settings)?.unwrap_or_else(|| "topics.bumped_at".to_string());
    let dir = if ascending { "ASC" } else { "DESC" };
    Ok(format!("{column} {dir}"))
}

/// SORTABLE_MAPPING's column for an order, None for "default" (no order,
/// or one it doesn't map).
fn sort_column(
    order: Option<&str>,
    settings: &SiteSettings,
) -> Result<Option<String>, TopicQueryError> {
    Ok(Some(match order {
        Some("activity") => "topics.bumped_at".to_string(),
        Some("likes") => "topics.like_count".to_string(),
        Some("op_likes") => {
            "(SELECT like_count FROM posts p3 WHERE p3.topic_id = topics.id AND p3.post_number = 1)"
                .to_string()
        }
        Some("views") => "topics.views".to_string(),
        Some("posts") => "topics.posts_count".to_string(),
        Some("posters") => "topics.participant_count".to_string(),
        Some("created") => "topics.created_at".to_string(),
        Some("category") => {
            let uncategorized = settings.get("uncategorized_category_id")?.to_i();
            format!("CASE WHEN categories.id = {uncategorized} THEN '' ELSE categories.name END")
        }
        _ => return Ok(None),
    }))
}

/// `TopicUser.notification_levels` by name.
fn topic_notification_level(name: &str) -> Option<i32> {
    match name {
        "muted" => Some(0),
        "regular" => Some(1),
        "tracking" => Some(2),
        "watching" => Some(3),
        _ => None,
    }
}

/// discourse-solved's solved callback: topics with an accepted answer.
fn solved_clause() -> String {
    "topics.id IN (SELECT topic_id FROM discourse_solved_solved_topics) \
     AND topics.archetype <> 'private_message'"
        .to_string()
}

fn join_ids(ids: &[i64]) -> String {
    ids.iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// A timestamp as a Postgres literal (UTC, microseconds).
fn sql_time(t: NaiveDateTime) -> String {
    t.format("%Y-%m-%d %H:%M:%S%.6f").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn per_page_defaults_to_thirty() {
        assert_eq!(DEFAULT_PER_PAGE, 30);
        let o = Options::default();
        assert_eq!(o.per_page.unwrap_or(DEFAULT_PER_PAGE), 30);
        assert!(!o.ascending);
    }
}

/// `Topic#fancy_title`: the title HTML-escaped when title_fancy_entities
/// is off, else the stored column, else `Topic.fancy_title(title)`
/// computed and written back so later reads find it.
pub async fn fancy_title(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    topic_id: i32,
    title: &str,
    stored: Option<&str>,
) -> Result<String, TopicQueryError> {
    if !settings.get("title_fancy_entities")?.truthy() {
        return Ok(crate::category_badge::html_escape(title));
    }
    if let Some(f) = stored {
        return Ok(f.to_string());
    }
    let fancy = crate::posting::text::fancy_title(
        title,
        crate::posting::text::EmojiEscape::from_settings(settings)?,
    );
    // `if !new_record? && !Discourse.readonly_mode?`
    if crate::readonly::mode(&mut *conn).await?.site_readonly() {
        return Ok(fancy);
    }
    sqlx::query("UPDATE topics SET fancy_title = $2 WHERE id = $1")
        .bind(topic_id)
        .bind(&fancy)
        .execute(&mut *conn)
        .await?;
    Ok(fancy)
}

/// What a category adds to the query.
#[derive(Debug, Clone, Default)]
pub struct CategoryScope {
    clauses: Vec<String>,
    /// The category's `sort_order`/`sort_ascending`, when it has one and
    /// the request gave no order.
    order: Option<(String, bool)>,
    pinned_clause: Option<String>,
    /// discourse-topic-voting's list_hot: the hot list of a voting
    /// category ranks by recent votes instead of hot scores.
    voting_hot: bool,
}
