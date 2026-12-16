//! The documentation plugin (Discourse b64927e043c moved
//! discourse-doc-categories into core as `plugins/documentation`): a
//! category's sidebar index, its sections and links in the
//! doc_categories_* tables, shown as the docs sidebar panel while
//! browsing the category or its topics.
//!
//! An index is in one of three modes, by `index_topic_id`: none (no row
//! or NULL), the visual editor (-1, "direct") or a topic whose first post
//! lists the links (a positive topic id). This module is
//! Documentation::Index and its serializers (IndexSerializer,
//! SidebarSectionSerializer, SidebarLinkSerializer), the category keys
//! SerializeIndexStructure and AddCategoryExtensions add, and the
//! eligibility rules (TopicEligibility, Documentation::Url).

pub mod auto_index;
pub mod refresh;
pub mod view;
pub mod writes;

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::site_settings::{SettingError, SiteSettings};

pub const PLUGIN_NAME: &str = "documentation";
/// Documentation::Categories::Types::Documentation::CUSTOM_FIELD
pub const CUSTOM_FIELD: &str = "doc_categories_documentation";
/// Index::INDEX_TOPIC_ID_DIRECT: the visual editor's mode.
pub const DIRECT: i64 = -1;
pub const MAX_SECTION_DEPTH: usize = 3;
pub const MAX_SECTIONS: usize = 50;
pub const MAX_LINKS_PER_SECTION: usize = 200;
/// SidebarSection::MAX_TITLE_LENGTH and SidebarLink::MAX_TITLE_LENGTH
pub const MAX_TITLE_LENGTH: usize = 255;
/// SidebarLink::MAX_HREF_LENGTH
pub const MAX_HREF_LENGTH: usize = 2000;

/// The jobs' Sidekiq names (`Jobs.enqueue(:documentation_*)`), and the
/// standalone plugin's, which old queues may still hold.
pub const AUTO_INDEX_JOB: &str = "documentation_auto_index";
pub const REFRESH_INDEX_JOB: &str = "documentation_refresh_index";
pub const LEGACY_AUTO_INDEX_JOB: &str = "doc_categories_auto_index";
pub const LEGACY_REFRESH_INDEX_JOB: &str = "doc_categories_refresh_index";

pub fn enabled(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("documentation_enabled")?.truthy())
}

pub fn index_editor(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("documentation_index_editor")?.truthy())
}

/// `Documentation.legacy_mode?` (the old discourse-docs plugin is not
/// bundled, so only the setting decides).
pub fn legacy_mode(settings: &SiteSettings) -> Result<bool, SettingError> {
    Ok(settings.get("documentation_docs_legacy_enabled")?.truthy())
}

/// The plugin's refusals, as its services and controllers raise them;
/// the routes answer them as Rails' exceptions.
#[derive(Debug, Clone, PartialEq)]
pub enum Raise {
    /// Discourse::InvalidParameters with its message.
    InvalidParameters(String),
    /// Discourse::InvalidAccess, with a custom message's key.
    InvalidAccess(Option<&'static str>),
    NotFound,
}

impl std::fmt::Display for Raise {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Raise::InvalidParameters(m) => write!(f, "Discourse::InvalidParameters: {m}"),
            Raise::InvalidAccess(_) => write!(f, "Discourse::InvalidAccess"),
            Raise::NotFound => write!(f, "Discourse::NotFound"),
        }
    }
}

impl std::error::Error for Raise {}

/// What resolving a link's href to a topic needs (`Discourse.route_for`).
#[derive(Debug, Clone)]
pub struct UrlCx {
    pub hostname: String,
    pub base_path: String,
}

impl UrlCx {
    pub fn new(
        config: &crate::config::Config,
        settings: &SiteSettings,
    ) -> Result<Self, crate::url::UrlError> {
        let urls = crate::url::Urls { config, settings };
        Ok(UrlCx {
            hostname: urls.current_hostname()?,
            base_path: config.globals.relative_url_root().to_string(),
        })
    }

    /// `Documentation::Url.extract_topic_id_from_url`
    pub fn topic_id(&self, href: &str) -> Option<i64> {
        crate::search::uri::topic_id_for(href, &self.hostname, &self.base_path).filter(|id| *id > 0)
    }

    /// `Topic.relative_url(id, slug)`
    pub fn topic_url(&self, slug: &str, id: i64) -> String {
        if slug.is_empty() {
            format!("{}/t/{id}", self.base_path)
        } else {
            format!("{}/t/{slug}/{id}", self.base_path)
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct IndexRow {
    pub id: i64,
    pub category_id: i64,
    pub index_topic_id: Option<i64>,
    pub auto_index_include_subcategories: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SectionRow {
    pub id: i64,
    pub index_id: i64,
    pub title: Option<String>,
    pub position: i32,
    pub auto_index: bool,
    pub parent_section_id: Option<i64>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct LinkRow {
    pub id: i64,
    pub sidebar_section_id: i64,
    pub title: Option<String>,
    pub href: String,
    pub position: i32,
    pub topic_id: Option<i64>,
    pub auto_indexed: bool,
}

/// What the sidebar rules read of a topic (with deleted ones).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct TopicInfo {
    pub id: i64,
    pub title: String,
    pub slug: Option<String>,
    pub category_id: Option<i32>,
    pub archetype: String,
    pub trashed: bool,
    pub visible: bool,
    pub shared_draft: bool,
    /// The topic's category's read_restricted, None without a category.
    pub category_read_restricted: Option<bool>,
}

impl TopicInfo {
    pub fn private_message(&self) -> bool {
        self.archetype == "private_message"
    }

    pub fn relative_url(&self, urls: &UrlCx) -> String {
        urls.topic_url(self.slug.as_deref().unwrap_or(""), self.id)
    }
}

const TOPIC_INFO_SQL: &str = "SELECT t.id::bigint AS id, t.title, t.slug, t.category_id, t.archetype, \
       t.deleted_at IS NOT NULL AS trashed, t.visible, \
       EXISTS (SELECT 1 FROM shared_drafts sd WHERE sd.topic_id = t.id) AS shared_draft, \
       c.read_restricted AS category_read_restricted \
     FROM topics t LEFT JOIN categories c ON c.id = t.category_id";

/// Topics by id, deleted ones too (`Topic.with_deleted`).
pub async fn topics(
    conn: &mut PgConnection,
    ids: &[i64],
) -> Result<HashMap<i64, TopicInfo>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<TopicInfo> = sqlx::query_as(&format!("{TOPIC_INFO_SQL} WHERE t.id = ANY($1)"))
        .bind(ids)
        .fetch_all(conn)
        .await?;
    Ok(rows.into_iter().map(|t| (t.id, t)).collect())
}

/// `TopicEligibility.allowed?`: sidebar structures are shared without a
/// reader's guardian, so a topic is linkable only from its own category
/// or a public one.
pub fn allowed(topic: &TopicInfo, category_id: i64) -> bool {
    !topic.private_message()
        && !topic.shared_draft
        && (topic.category_id.map(i64::from) == Some(category_id)
            || topic.category_read_restricted == Some(false))
}

/// `Index#valid_topic`, then `allowed`: `sidebar_visible_topic`.
pub fn sidebar_visible(topic: &TopicInfo, category_id: i64) -> bool {
    !topic.private_message() && !topic.trashed && topic.visible && allowed(topic, category_id)
}

/// A category's index with its sections (by position) and links (by
/// position within their section), and the topics they reference.
#[derive(Debug, Clone)]
pub struct Index {
    pub row: IndexRow,
    pub sections: Vec<SectionRow>,
    pub links: Vec<LinkRow>,
    /// The links' topics and the topics their hrefs route to.
    pub topics: HashMap<i64, TopicInfo>,
    /// `href_topics`: hrefs of links without their topic's own URL, to the
    /// topic they route to.
    pub href_topic_ids: HashMap<String, i64>,
    /// The index topic in topic mode.
    pub index_topic: Option<TopicInfo>,
    pub urls: UrlCx,
}

impl Index {
    pub async fn load(
        conn: &mut PgConnection,
        urls: &UrlCx,
        category_id: i64,
    ) -> Result<Option<Index>, sqlx::Error> {
        Ok(Self::load_many(conn, urls, &[category_id])
            .await?
            .remove(&category_id))
    }

    /// The indexes of these categories, by category id.
    pub async fn load_many(
        conn: &mut PgConnection,
        urls: &UrlCx,
        category_ids: &[i64],
    ) -> Result<HashMap<i64, Index>, sqlx::Error> {
        let rows: Vec<IndexRow> = sqlx::query_as(
            "SELECT id, category_id, index_topic_id, auto_index_include_subcategories \
             FROM doc_categories_indexes WHERE category_id = ANY($1)",
        )
        .bind(category_ids)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            return Ok(HashMap::new());
        }
        let index_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let sections: Vec<SectionRow> = sqlx::query_as(
            "SELECT id, index_id, title, position, auto_index, parent_section_id \
             FROM doc_categories_sidebar_sections WHERE index_id = ANY($1) ORDER BY position, id",
        )
        .bind(&index_ids)
        .fetch_all(&mut *conn)
        .await?;
        let section_ids: Vec<i64> = sections.iter().map(|s| s.id).collect();
        let links: Vec<LinkRow> = sqlx::query_as(
            "SELECT id, sidebar_section_id, title, href, position, topic_id, auto_indexed \
             FROM doc_categories_sidebar_links WHERE sidebar_section_id = ANY($1) \
             ORDER BY position, id",
        )
        .bind(&section_ids)
        .fetch_all(&mut *conn)
        .await?;
        let mut topic_ids: Vec<i64> = links.iter().filter_map(|l| l.topic_id).collect();
        let mut href_ids = HashMap::new();
        for l in &links {
            if let Some(id) = urls.topic_id(&l.href) {
                href_ids.insert(l.href.clone(), id);
                topic_ids.push(id);
            }
        }
        topic_ids.extend(
            rows.iter()
                .filter_map(|r| r.index_topic_id.filter(|id| *id > 0)),
        );
        topic_ids.sort_unstable();
        topic_ids.dedup();
        let all_topics = topics(&mut *conn, &topic_ids).await?;
        let mut out = HashMap::new();
        for row in rows {
            let own_sections: Vec<SectionRow> = sections
                .iter()
                .filter(|s| s.index_id == row.id)
                .cloned()
                .collect();
            let ids: HashSet<i64> = own_sections.iter().map(|s| s.id).collect();
            let own_links: Vec<LinkRow> = links
                .iter()
                .filter(|l| ids.contains(&l.sidebar_section_id))
                .cloned()
                .collect();
            let mut own_topics = HashMap::new();
            let mut own_hrefs = HashMap::new();
            for l in &own_links {
                if let Some(t) = l.topic_id.and_then(|id| all_topics.get(&id)) {
                    own_topics.insert(t.id, t.clone());
                }
                // href_topics: links whose href isn't their topic's URL.
                let own_url = l
                    .topic_id
                    .and_then(|id| all_topics.get(&id))
                    .is_some_and(|t| t.relative_url(urls) == l.href);
                if own_url {
                    continue;
                }
                if let Some(id) = href_ids.get(&l.href)
                    && let Some(t) = all_topics.get(id)
                {
                    own_topics.insert(t.id, t.clone());
                    own_hrefs.insert(l.href.clone(), *id);
                }
            }
            let index_topic = row
                .index_topic_id
                .filter(|id| *id > 0)
                .and_then(|id| all_topics.get(&id).cloned());
            out.insert(
                row.category_id,
                Index {
                    row,
                    sections: own_sections,
                    links: own_links,
                    topics: own_topics,
                    href_topic_ids: own_hrefs,
                    index_topic,
                    urls: urls.clone(),
                },
            );
        }
        Ok(out)
    }

    pub fn mode_none(&self) -> bool {
        self.row.index_topic_id.is_none()
    }

    pub fn mode_direct(&self) -> bool {
        self.row.index_topic_id == Some(DIRECT)
    }

    pub fn mode_topic(&self) -> bool {
        self.row.index_topic_id.is_some_and(|id| id > 0)
    }

    pub fn category_id(&self) -> i64 {
        self.row.category_id
    }

    /// `sidebar_available?`
    pub fn sidebar_available(&self) -> bool {
        if !self.mode_topic() {
            return true;
        }
        self.index_topic.as_ref().is_some_and(|t| {
            !t.trashed
                && !t.private_message()
                && !t.shared_draft
                && t.category_id.map(i64::from) == Some(self.category_id())
        })
    }

    pub fn auto_index_section(&self) -> Option<&SectionRow> {
        self.sections.iter().find(|s| s.auto_index)
    }

    fn section_links(&self, section_id: i64) -> impl Iterator<Item = &LinkRow> {
        self.links
            .iter()
            .filter(move |l| l.sidebar_section_id == section_id)
    }

    fn children(&self, parent: Option<i64>) -> Vec<&SectionRow> {
        self.sections
            .iter()
            .filter(|s| s.parent_section_id == parent)
            .collect()
    }

    /// `hidden_link?`: its topic, or the one its href routes to, can't show.
    pub fn hidden_link(&self, link: &LinkRow) -> bool {
        let own = link.topic_id.and_then(|id| self.topics.get(&id));
        let by_href = self
            .href_topic_ids
            .get(&link.href)
            .and_then(|id| self.topics.get(id));
        [own, by_href]
            .into_iter()
            .flatten()
            .any(|t| !sidebar_visible(t, self.category_id()))
    }

    /// `hidden_links_by_section`: every section's hidden links, by the
    /// section id as a string.
    pub fn hidden_links_by_section(&self) -> HashMap<String, Vec<LinkRow>> {
        self.sections
            .iter()
            .map(|s| {
                (
                    s.id.to_string(),
                    self.section_links(s.id)
                        .filter(|l| self.hidden_link(l))
                        .cloned()
                        .collect(),
                )
            })
            .collect()
    }

    /// `indexed_topic_ids`: the topics the links point to, by id or href.
    pub fn indexed_topic_ids(&self) -> Vec<i64> {
        if !self.sidebar_available() {
            return Vec::new();
        }
        let mut ids: Vec<i64> = self.links.iter().filter_map(|l| l.topic_id).collect();
        for l in self.links.iter().filter(|l| l.topic_id.is_none()) {
            if let Some(id) = self.urls.topic_id(&l.href) {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// `sidebar_topic_linked?`
    pub fn topic_linked(&self, topic_id: i64) -> bool {
        self.sidebar_available() && self.indexed_topic_ids().contains(&topic_id)
    }

    /// `sidebar_structure(include_empty:)`
    pub fn sidebar_structure(&self, include_empty: bool) -> Vec<Value> {
        self.serialize_sections(None, include_empty, false)
            .into_iter()
            .map(|(_, v)| v)
            .collect()
    }

    fn serialize_sections(
        &self,
        parent: Option<i64>,
        include_empty: bool,
        nested: bool,
    ) -> Vec<(i32, Value)> {
        let mut out = Vec::new();
        for section in self.children(parent) {
            let children = self.serialize_sections(Some(section.id), include_empty, true);
            let raw_links: Vec<&LinkRow> = self.section_links(section.id).collect();
            let links: Vec<(i32, Value)> = raw_links
                .iter()
                .filter_map(|l| {
                    self.serialize_link(l, !children.is_empty())
                        .map(|v| (l.position, v))
                })
                .collect();
            let title = section.title.clone().unwrap_or_default();
            let planned = self.mode_direct()
                && !crate::ruby::is_blank(&title)
                && raw_links.is_empty()
                && self.children(Some(section.id)).is_empty();
            if children.is_empty()
                && links.is_empty()
                && !section.auto_index
                && !include_empty
                && !planned
            {
                continue;
            }
            let mut data = Map::new();
            data.insert("id".into(), json!(section.id));
            data.insert("text".into(), json!(title));
            if nested {
                data.insert("type".into(), json!("section"));
            }
            if children.is_empty() {
                data.insert(
                    "links".into(),
                    Value::Array(links.into_iter().map(|(_, v)| v).collect()),
                );
            } else {
                let mut items: Vec<(i32, Value)> = links.into_iter().chain(children).collect();
                items.sort_by_key(|(p, _)| *p);
                data.insert(
                    "items".into(),
                    Value::Array(items.into_iter().map(|(_, v)| v).collect()),
                );
            }
            if raw_links.len() >= MAX_LINKS_PER_SECTION {
                data.insert("full".into(), json!(true));
            }
            out.push((section.position, Value::Object(data)));
        }
        out
    }

    /// SidebarLinkSerializer, None for a hidden link or one without text
    /// or href.
    fn serialize_link(&self, link: &LinkRow, nested: bool) -> Option<Value> {
        if self.hidden_link(link) {
            return None;
        }
        let topic = link.topic_id.and_then(|id| self.topics.get(&id));
        let text = link
            .title
            .clone()
            .filter(|t| !crate::ruby::is_blank(t))
            .or_else(|| topic.map(|t| t.title.clone()));
        let href = Some(link.href.clone())
            .filter(|h| !crate::ruby::is_blank(h))
            .or_else(|| topic.map(|t| t.relative_url(&self.urls)));
        let (text, href) = match (text, href) {
            (Some(t), Some(h)) if !crate::ruby::is_blank(&t) && !crate::ruby::is_blank(&h) => {
                (t, h)
            }
            _ => return None,
        };
        let mut data = Map::new();
        data.insert("text".into(), json!(text));
        data.insert("href".into(), json!(href));
        if let Some(topic_id) = link.topic_id {
            data.insert("topic_id".into(), json!(topic_id));
            data.insert("topic_title".into(), json!(topic.map(|t| t.title.clone())));
            data.insert(
                "custom_title".into(),
                json!(
                    link.title
                        .as_deref()
                        .is_some_and(|t| !crate::ruby::is_blank(t))
                ),
            );
        }
        if nested {
            data.insert("type".into(), json!("link"));
        }
        Some(Value::Object(data))
    }

    /// IndexSerializer's `sections`, None when the sidebar isn't available.
    pub fn serialized_sections(&self, include_empty: bool) -> Option<Vec<Value>> {
        self.sidebar_available()
            .then(|| self.sidebar_structure(include_empty))
    }
}

/// `Documentation::Categories::Types::Documentation.removed_from?`: the
/// custom field stored and not true.
pub async fn removed_from(conn: &mut PgConnection, category_id: i64) -> Result<bool, sqlx::Error> {
    Ok(removed_ids(conn, &[category_id])
        .await?
        .contains(&category_id))
}

async fn removed_ids(
    conn: &mut PgConnection,
    category_ids: &[i64],
) -> Result<HashSet<i64>, sqlx::Error> {
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT DISTINCT ON (category_id) category_id::bigint, value FROM category_custom_fields \
         WHERE name = $1 AND category_id = ANY($2) ORDER BY category_id, id DESC",
    )
    .bind(CUSTOM_FIELD)
    .bind(category_ids)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .filter(|(_, v)| {
            v.as_deref()
                .is_some_and(|v| !matches!(v, "1" | "t" | "true" | "T" | "True" | "TRUE"))
        })
        .map(|(id, _)| id)
        .collect())
}

/// What the category serializers add for one category.
pub struct CategoryState {
    pub index: Option<Index>,
    pub removed: bool,
}

impl CategoryState {
    /// `documentation_visual_index_active?`
    pub fn visual_index_active(&self) -> bool {
        self.index.as_ref().is_some_and(Index::mode_direct) && !self.removed
    }

    /// The `doc_category_index` key.
    pub fn doc_category_index(&self) -> Value {
        if self.removed {
            return json!([]);
        }
        let Some(index) = &self.index else {
            return Value::Null;
        };
        match index.serialized_sections(false) {
            Some(sections) if index.mode_direct() || !sections.is_empty() => json!(sections),
            _ => Value::Null,
        }
    }

    /// BasicCategorySerializer's keys, in the order the plugin adds them.
    pub fn basic_keys(&self, out: &mut Map<String, Value>) {
        out.insert(
            "doc_index_topic_id".into(),
            json!(self.index.as_ref().and_then(|i| i.row.index_topic_id)),
        );
        out.insert("doc_category_index".into(), self.doc_category_index());
        out.insert(
            "doc_sidebar_placement_enabled".into(),
            json!(self.visual_index_active()),
        );
        if let Some(index) = self.index.as_ref().filter(|i| i.mode_direct()) {
            out.insert(
                "doc_index_section_limit_reached".into(),
                json!(index.sections.len() >= MAX_SECTIONS),
            );
        }
    }

    /// CategorySerializer's keys: `doc_index_sections` for everyone, the
    /// editor's for admins.
    pub fn category_keys(&self, admin: bool, out: &mut Map<String, Value>) {
        out.insert("doc_index_sections".into(), Value::Null);
        if !admin {
            return;
        }
        let auto_section_id = self
            .index
            .as_ref()
            .filter(|i| i.mode_direct())
            .and_then(|i| i.auto_index_section().map(|s| s.id));
        out.insert("doc_index_auto_section_id".into(), json!(auto_section_id));
        let category_index = self.doc_category_index();
        let editor_sections = match &self.index {
            Some(index)
                if self.visual_index_active()
                    && index.sections.len() > section_count(&category_index) =>
            {
                json!(index.sidebar_structure(true))
            }
            _ => Value::Null,
        };
        out.insert("doc_index_editor_sections".into(), editor_sections.clone());
        if let Some(index) = self
            .index
            .as_ref()
            .filter(|i| i.sidebar_available() && !self.removed)
        {
            let counts: Map<String, Value> = index
                .hidden_links_by_section()
                .into_iter()
                .filter(|(_, links)| !links.is_empty())
                .map(|(id, links)| (id, json!(links.len())))
                .collect();
            out.insert("doc_index_hidden_link_counts".into(), Value::Object(counts));
        }
        let items = if editor_sections.is_null() {
            &category_index
        } else {
            &editor_sections
        };
        out.insert(
            "doc_index_revision".into(),
            json!(revision(
                self.index.as_ref().and_then(|i| i.row.index_topic_id),
                auto_section_id,
                items
            )),
        );
    }
}

/// `SerializeIndexStructure.section_count`
fn section_count(items: &Value) -> usize {
    items
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i.get("id").is_some())
        .map(|i| 1 + section_count(&i["items"]))
        .sum()
}

/// `SerializeIndexStructure.revision_items`: what an editor change is
/// (a linked topic's own title can change without one).
fn revision_items(items: &Value) -> Value {
    let Some(items) = items.as_array() else {
        return Value::Null;
    };
    Value::Array(
        items
            .iter()
            .map(|item| {
                if item.get("id").is_some() {
                    let inner = if item.get("items").is_some_and(|v| !v.is_null()) {
                        &item["items"]
                    } else {
                        &item["links"]
                    };
                    json!([item["id"], item["text"], revision_items(inner)])
                } else {
                    let topic_id = &item["topic_id"];
                    let custom = item["custom_title"].as_bool().unwrap_or(false);
                    let title = if topic_id.is_null() || custom {
                        item["text"].clone()
                    } else {
                        Value::Null
                    };
                    json!([topic_id, item["href"], title])
                }
            })
            .collect(),
    )
}

/// `doc_index_revision`: a digest of the index mode, the automatic
/// section and the structure as the editor shows it.
pub fn revision(
    index_topic_id: Option<i64>,
    auto_section_id: Option<i64>,
    items: &Value,
) -> String {
    use sha2::Digest;
    let doc = json!([index_topic_id, auto_section_id, revision_items(items)]);
    sha2::Sha256::digest(crate::web_hooks::to_json(&doc).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The plugin's category state for these categories, None while the
/// plugin is off (its serializer keys are left out).
pub async fn category_states(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    urls: &UrlCx,
    category_ids: &[i64],
) -> Result<Option<HashMap<i64, CategoryState>>, crate::categories::CategoriesError> {
    if !enabled(settings)? {
        return Ok(None);
    }
    let mut indexes = Index::load_many(&mut *conn, urls, category_ids).await?;
    let removed = removed_ids(&mut *conn, category_ids).await?;
    Ok(Some(
        category_ids
            .iter()
            .map(|id| {
                (
                    *id,
                    CategoryState {
                        index: indexes.remove(id),
                        removed: removed.contains(id),
                    },
                )
            })
            .collect(),
    ))
}

/// BasicCategorySerializer's plugin keys on categories serialized as JSON
/// (the site's, a category list's), each by its `id`.
pub async fn add_basic_keys(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    urls: &UrlCx,
    categories: &mut [Value],
) -> Result<(), crate::categories::CategoriesError> {
    let ids: Vec<i64> = categories.iter().filter_map(|c| c["id"].as_i64()).collect();
    let Some(states) = category_states(conn, settings, urls, &ids).await? else {
        return Ok(());
    };
    for c in categories.iter_mut() {
        if let (Some(id), Some(obj)) = (c["id"].as_i64(), c.as_object_mut())
            && let Some(state) = states.get(&id)
        {
            state.basic_keys(obj);
        }
    }
    Ok(())
}

/// One category's state, None while the plugin is off.
pub async fn category_state(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    urls: &UrlCx,
    category_id: i64,
) -> Result<Option<CategoryState>, crate::categories::CategoriesError> {
    Ok(category_states(conn, settings, urls, &[category_id])
        .await?
        .and_then(|mut m| m.remove(&category_id)))
}

/// `Index.lock_categories`: the categories' rows locked in id order.
pub async fn lock_categories(
    conn: &mut PgConnection,
    category_ids: &[i64],
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id::bigint FROM categories WHERE id = ANY($1) ORDER BY id FOR UPDATE",
    )
    .bind(category_ids)
    .fetch_all(conn)
    .await
}

/// `Category.subcategory_ids`: the category and its descendants.
pub async fn subcategory_ids(
    conn: &mut PgConnection,
    category_id: i64,
) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH RECURSIVE subcategories AS ( \
           SELECT $1::bigint AS id, 1 AS depth \
           UNION \
           SELECT categories.id::bigint, (subcategories.depth + 1) AS depth \
           FROM categories JOIN subcategories ON subcategories.id = categories.parent_category_id \
           WHERE subcategories.depth < 3 \
         ) SELECT DISTINCT id FROM subcategories",
    )
    .bind(category_id)
    .fetch_all(conn)
    .await
}

/// `Index#matching_category_ids`: the auto-index's categories (with its
/// subcategories when asked), public ones only besides its own.
pub async fn matching_category_ids(
    conn: &mut PgConnection,
    index: &IndexRow,
) -> Result<Vec<i64>, sqlx::Error> {
    let ids = if index.auto_index_include_subcategories {
        subcategory_ids(&mut *conn, index.category_id).await?
    } else {
        vec![index.category_id]
    };
    sqlx::query_scalar(
        "SELECT id::bigint FROM categories WHERE id = ANY($1) AND (id = $2 OR NOT read_restricted)",
    )
    .bind(&ids)
    .bind(index.category_id)
    .fetch_all(conn)
    .await
}

/// `Category.doc_category_ids`
pub async fn doc_category_ids(conn: &mut PgConnection) -> Result<Vec<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT category_id FROM doc_categories_indexes ORDER BY id")
        .fetch_all(conn)
        .await
}

/// The category whose index covers a category: itself or its nearest
/// ancestor with a doc_category_index that has links
/// (DocCategorySidebarService#resolveActiveIndex over the site's
/// categories as serialized).
pub fn active_index(categories: &[Value], category_id: i64) -> Option<&Value> {
    let mut id = Some(category_id);
    let mut seen = 0;
    while let Some(current) = id {
        seen += 1;
        if seen > 10 {
            return None;
        }
        let category = categories
            .iter()
            .find(|c| c["id"].as_i64() == Some(current))?;
        let index = &category["doc_category_index"];
        if !index.is_null() && index.as_array().is_some() {
            return has_sidebar_links(index).then_some(category);
        }
        id = category["parent_category_id"].as_i64();
    }
    None
}

/// doc-index-tree.js `hasSidebarLinks`
pub fn has_sidebar_links(items: &Value) -> bool {
    items.as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["type"] == "link"
                || item["links"].as_array().is_some_and(|l| !l.is_empty())
                || has_sidebar_links(&item["items"])
        })
    })
}

/// What the plugin's writes read and publish with.
pub struct Ctx<'a> {
    pub config: &'a crate::config::Config,
    pub i18n: &'a crate::i18n::I18n,
    pub defs: &'a crate::site_settings::Definitions,
    pub bus: &'a pg_bus::Bus,
    pub settings: &'a SiteSettings,
    pub urls: UrlCx,
}

impl<'a> Ctx<'a> {
    pub fn of(
        state: &'a crate::AppState,
        settings: &'a SiteSettings,
    ) -> Result<Self, crate::AppError> {
        Ok(Ctx {
            config: &state.config,
            i18n: &state.i18n,
            defs: &state.site_setting_defs,
            bus: &state.bus,
            settings,
            urls: UrlCx::new(&state.config, settings)?,
        })
    }

    pub fn from_writes(cx: &'a crate::category_writes::Cx<'a>) -> Result<Self, crate::AppError> {
        Ok(Ctx {
            config: &cx.host.config,
            i18n: &cx.host.i18n,
            defs: &cx.host.site_setting_defs,
            bus: cx.bus,
            settings: cx.settings,
            urls: UrlCx::new(&cx.host.config, cx.settings)?,
        })
    }

    pub fn from_posting(cx: &'a crate::posting::Ctx<'a>) -> Result<Self, crate::AppError> {
        Ok(Ctx {
            config: cx.config,
            i18n: cx.i18n,
            defs: &cx.host.site_setting_defs,
            bus: cx.bus,
            settings: cx.settings,
            urls: UrlCx::new(cx.config, cx.settings)?,
        })
    }

    /// A server locale string.
    pub fn t(&self, key: &str) -> String {
        self.i18n.t(key).unwrap_or(key).to_string()
    }

    pub fn t_with(&self, key: &str, args: &[(&str, &str)]) -> String {
        self.i18n
            .t_with(key, args)
            .unwrap_or_else(|| key.to_string())
    }
}

/// `PublishSidebarChanges`: the categories published on /categories once
/// the transaction commits (the caller's), the site cache cleared.
pub async fn publish_sidebar_changes(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    category_ids: &[i64],
) -> Result<(), crate::AppError> {
    let cx = crate::category_serializer::Cx {
        config: ctx.config,
        i18n: ctx.i18n,
        defs: ctx.defs,
    };
    let (state_bus, settings) = (ctx.bus, ctx.settings);
    let ids: Vec<i32> =
        sqlx::query_scalar("SELECT id FROM categories WHERE id = ANY($1::bigint[]) ORDER BY id")
            .bind(category_ids)
            .fetch_all(&mut *conn)
            .await?;
    for id in ids {
        let pre = crate::category_serializer::Preloaded::default();
        crate::category_serializer::publish_category(
            &mut *conn, &cx, state_bus, settings, id, &pre,
        )
        .await?;
    }
    Ok(())
}

/// The plugin's `:topic_trashed` listeners, while it is enabled:
/// HandleTopicChanges (an index topic's index goes) and HandleAutoIndex
/// (its auto-indexed links go, in a job).
pub async fn topic_trashed(
    conn: &mut PgConnection,
    cx: &crate::posting::Ctx<'_>,
    topic_id: i32,
) -> Result<(), crate::AppError> {
    if !enabled(cx.settings)? {
        return Ok(());
    }
    let ctx = Ctx::from_posting(cx)?;
    refresh::topic_trashed(&mut *conn, &ctx, i64::from(topic_id)).await?;
    Ok(auto_index::topic_removed(conn, cx.settings, i64::from(topic_id)).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_count_counts_nested_sections() {
        let items = json!([
            {"id": 1, "text": "", "links": []},
            {"id": 2, "text": "A", "items": [
                {"text": "x", "href": "/x", "type": "link"},
                {"id": 3, "text": "B", "type": "section", "links": []}
            ]}
        ]);
        assert_eq!(section_count(&items), 3);
    }

    #[test]
    fn revision_items_keep_only_custom_titles() {
        let items = json!([{"id": 1, "text": "S", "links": [
            {"text": "T", "href": "/t/a/1", "topic_id": 1, "topic_title": "T", "custom_title": false},
            {"text": "C", "href": "/t/a/2", "topic_id": 2, "topic_title": "T2", "custom_title": true},
            {"text": "E", "href": "https://e.com"}
        ]}]);
        assert_eq!(
            revision_items(&items),
            json!([[
                1,
                "S",
                [
                    [1, "/t/a/1", null],
                    [2, "/t/a/2", "C"],
                    [null, "https://e.com", "E"]
                ]
            ]])
        );
    }

    #[test]
    fn has_sidebar_links_looks_into_nested_items() {
        assert!(!has_sidebar_links(
            &json!([{"id": 1, "text": "A", "links": []}])
        ));
        assert!(has_sidebar_links(&json!([{"id": 1, "text": "A", "items": [
            {"id": 2, "type": "section", "links": [{"text": "x", "href": "/x"}]}
        ]}])));
    }
}
