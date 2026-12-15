//! The index's writes: IndexSaver (with Action::WriteSidebarSections),
//! CategoryIndexManager, Sidebar::AddMissingCategoryTopics (with
//! Action::AddAllTopicsSections), UnindexedTopicsList and
//! TopicCandidatesQuery, and the Documentation category type's
//! configure_category.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::{
    Ctx, DIRECT, Index, LinkRow, MAX_HREF_LENGTH, MAX_LINKS_PER_SECTION, MAX_SECTION_DEPTH,
    MAX_SECTIONS, MAX_TITLE_LENGTH, Raise,
};
use crate::guardian::Guardian;
use crate::{AppError, Unsupported};

/// A section of the tree the editor sent, as IndexSaver builds it.
#[derive(Debug, Clone, PartialEq)]
pub struct BuiltSection {
    pub id: Option<i64>,
    pub title: String,
    pub items: Vec<BuiltItem>,
    pub auto_index: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BuiltItem {
    Section(BuiltSection),
    Link {
        title: Option<String>,
        href: String,
        topic_id: Option<i64>,
    },
}

/// Ruby's `value.to_s` for a param.
fn to_s(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// `ActiveModel::Type::Boolean.new.cast(value)` as a condition.
pub fn cast_bool(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::Null => false,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => crate::ruby::cast_boolean(Some(s)).unwrap_or(false),
        _ => true,
    }
}

/// `str.strip.first(n)`
fn strip_first(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

fn get<'a>(h: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    h.get(key)
}

/// `section_items`: `items`, or the `links` (hashes only) as links.
fn section_items(section: &Map<String, Value>) -> Option<Vec<Value>> {
    if section.contains_key("items") {
        return section["items"].as_array().cloned();
    }
    let links = match section.get("links") {
        None | Some(Value::Null) => return Some(Vec::new()),
        Some(Value::Array(links)) => links,
        Some(_) => return None,
    };
    if !links.iter().all(Value::is_object) {
        return None;
    }
    Some(
        links
            .iter()
            .map(|l| {
                let mut l = l.as_object().cloned().unwrap_or_default();
                l.insert("type".into(), json!("link"));
                Value::Object(l)
            })
            .collect(),
    )
}

/// What validating and building read besides the params.
pub struct Plan<'a> {
    pub ctx: &'a Ctx<'a>,
    pub auto_index_section_id: Option<i64>,
    /// Every section's hidden links, by its id as a string.
    pub hidden_links: &'a HashMap<String, Vec<LinkRow>>,
}

impl Plan<'_> {
    fn invalid(&self) -> String {
        self.ctx.t("documentation.errors.invalid_sections")
    }

    fn id_s(v: Option<&Value>) -> String {
        v.map(to_s).unwrap_or_default()
    }

    /// `sections_error`
    pub fn sections_error(&self, sections: &Value) -> Option<String> {
        if sections.is_null() {
            return None;
        }
        let Some(sections) = sections.as_array() else {
            return Some(self.invalid());
        };
        let mut count = 0;
        let mut ids = HashSet::new();
        self.validate(sections, 1, &mut count, &mut ids)
    }

    fn validate(
        &self,
        sections: &[Value],
        depth: usize,
        count: &mut usize,
        ids: &mut HashSet<String>,
    ) -> Option<String> {
        if depth > MAX_SECTION_DEPTH {
            return Some(self.ctx.t_with(
                "documentation.errors.section_depth_limit",
                &[("max", &MAX_SECTION_DEPTH.to_string())],
            ));
        }
        for raw in sections {
            let Some(section) = raw.as_object() else {
                return Some(self.invalid());
            };
            *count += 1;
            if *count > MAX_SECTIONS {
                return Some(self.ctx.t_with(
                    "documentation.errors.too_many_sections",
                    &[("max", &MAX_SECTIONS.to_string())],
                ));
            }
            let id = get(section, "id").filter(|v| !v.is_null());
            if let Some(id) = id {
                let key = to_s(id);
                if !self.hidden_links.contains_key(&key) || !ids.insert(key) {
                    return Some(self.invalid());
                }
            }
            let Some(items) = section_items(section) else {
                return Some(self.invalid());
            };
            if !items.iter().all(Value::is_object) {
                return Some(self.invalid());
            }
            if !items
                .iter()
                .all(|i| matches!(i["type"].as_str(), Some("link") | Some("section")))
            {
                return Some(self.invalid());
            }
            let (children, links): (Vec<&Value>, Vec<&Value>) =
                items.iter().partition(|i| i["type"] == "section");
            if let Some(auto) = self.auto_index_section_id
                && Self::id_s(get(section, "id")) == auto.to_string()
            {
                if depth > 1 {
                    return Some(
                        self.ctx
                            .t("documentation.errors.auto_index_section_must_be_at_root"),
                    );
                }
                if !children.is_empty() {
                    return Some(
                        self.ctx
                            .t("documentation.errors.auto_index_section_cannot_have_subsections"),
                    );
                }
            }
            let hidden = self.hidden_links.get(&Self::id_s(id)).map_or(0, Vec::len);
            if links.len() + hidden > MAX_LINKS_PER_SECTION {
                return Some(self.ctx.t_with(
                    "documentation.errors.too_many_links",
                    &[("max", &MAX_LINKS_PER_SECTION.to_string())],
                ));
            }
            let title = to_s(get(section, "title").unwrap_or(&Value::Null));
            if (depth > 1 || !children.is_empty()) && crate::ruby::is_blank(&title) {
                return Some(self.invalid());
            }
            if !children.is_empty() {
                let children: Vec<Value> = children.into_iter().cloned().collect();
                if let Some(e) = self.validate(&children, depth + 1, count, ids) {
                    return Some(e);
                }
            }
        }
        None
    }

    /// `built_sections`
    pub fn built_sections(&self, sections: &Value) -> Vec<BuiltSection> {
        let roots: Vec<&Map<String, Value>> = sections
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .collect();
        let auto_position = self.auto_index_section_id.and_then(|auto| {
            roots
                .iter()
                .position(|s| Self::id_s(get(s, "id")) == auto.to_string())
        });
        roots
            .iter()
            .enumerate()
            .filter_map(|(position, s)| {
                self.build_section(s, position == 0, Some(position) == auto_position)
            })
            .collect()
    }

    fn build_section(
        &self,
        section: &Map<String, Value>,
        allow_untitled: bool,
        auto_index: bool,
    ) -> Option<BuiltSection> {
        let title = strip_first(
            &to_s(get(section, "title").unwrap_or(&Value::Null)),
            MAX_TITLE_LENGTH,
        );
        if title.is_empty() && !allow_untitled {
            return None;
        }
        let raw_items = section_items(section).unwrap_or_default();
        let items: Vec<BuiltItem> = raw_items
            .iter()
            .filter_map(|raw| {
                let item = raw.as_object()?;
                if item.get("type").and_then(Value::as_str) == Some("section") {
                    self.build_section(item, false, false)
                        .map(BuiltItem::Section)
                } else {
                    self.build_link(item)
                }
            })
            .collect();
        let id_key = Self::id_s(get(section, "id"));
        let has_hidden = self
            .hidden_links
            .get(&id_key)
            .is_some_and(|l| !l.is_empty());
        if items.is_empty()
            && !auto_index
            && !has_hidden
            && !(!title.is_empty() && raw_items.is_empty())
        {
            return None;
        }
        let id = get(section, "id")
            .filter(|v| !v.is_null())
            .map(|v| match v {
                Value::Number(n) => n.as_i64().unwrap_or(0),
                other => crate::ruby::to_i(&to_s(other)),
            });
        Some(BuiltSection {
            id,
            title,
            items,
            auto_index,
        })
    }

    fn build_link(&self, link: &Map<String, Value>) -> Option<BuiltItem> {
        let title = strip_first(
            &to_s(get(link, "title").unwrap_or(&Value::Null)),
            MAX_TITLE_LENGTH,
        );
        let title = (!crate::ruby::is_blank(&title)).then_some(title);
        let href = strip_first(
            &to_s(get(link, "href").unwrap_or(&Value::Null)),
            MAX_HREF_LENGTH,
        );
        if href.is_empty() {
            return None;
        }
        // `link[:topic_id].presence&.to_i`
        let given = match get(link, "topic_id") {
            None | Some(Value::Null) | Some(Value::Bool(false)) => None,
            Some(Value::String(s)) if crate::ruby::is_blank(s) => None,
            Some(Value::Number(n)) => n.as_i64(),
            Some(other) => Some(crate::ruby::to_i(&to_s(other))),
        };
        let topic_id = given.or_else(|| self.ctx.urls.topic_id(&href));
        if title.is_none() && topic_id.is_none() {
            return None;
        }
        Some(BuiltItem::Link {
            title,
            href,
            topic_id,
        })
    }
}

/// `referenced_topic_ids`: each link's topic, and the topic its href routes to.
fn referenced_topic_ids(ctx: &Ctx, sections: &[BuiltSection]) -> Vec<i64> {
    fn walk(ctx: &Ctx, items: &[BuiltItem], out: &mut Vec<i64>) {
        for item in items {
            match item {
                BuiltItem::Section(s) => walk(ctx, &s.items, out),
                BuiltItem::Link { href, topic_id, .. } => {
                    out.extend(*topic_id);
                    out.extend(ctx.urls.topic_id(href));
                }
            }
        }
    }
    let mut out = Vec::new();
    for s in sections {
        walk(ctx, &s.items, &mut out);
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Every topic id the built tree's links carry (`section_topic_ids`).
fn section_topic_ids(sections: &[BuiltSection]) -> Vec<i64> {
    let mut out = Vec::new();
    fn walk(items: &[BuiltItem], out: &mut Vec<i64>) {
        for item in items {
            match item {
                BuiltItem::Section(s) => walk(&s.items, out),
                BuiltItem::Link { topic_id, .. } => out.extend(*topic_id),
            }
        }
    }
    for s in sections {
        walk(&s.items, &mut out);
    }
    out
}

/// IndexSaver's failures the callers tell apart.
#[derive(Debug, Clone, PartialEq)]
pub enum SaveFailure {
    /// model :category
    CategoryNotFound,
    /// policy :not_topic_managed
    TopicManaged,
    /// step :parse_and_validate_sections
    InvalidSections(String),
    /// step :validate_topic_visibility
    PrivateTopic(String),
}

/// `Documentation::IndexSaver.call(params: {category_id:, sections:,
/// force_direct:})`, inside the caller's transaction. Ok(Ok(structure))
/// is the saved index as the editor reads it (`index_structure`).
pub async fn save_index(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    category_id: i64,
    sections: &Value,
    force_direct: bool,
) -> Result<Result<Option<Value>, SaveFailure>, AppError> {
    if super::lock_categories(&mut *conn, &[category_id])
        .await?
        .is_empty()
    {
        return Ok(Err(SaveFailure::CategoryNotFound));
    }
    let index = Index::load(&mut *conn, &ctx.urls, category_id).await?;
    if let Some(index) = &index
        && index.mode_topic()
        && !force_direct
    {
        return Ok(Err(SaveFailure::TopicManaged));
    }
    let auto_index_section_id = index
        .as_ref()
        .filter(|i| i.mode_direct())
        .and_then(|i| i.auto_index_section().map(|s| s.id));
    let hidden_links = index
        .as_ref()
        .map(Index::hidden_links_by_section)
        .unwrap_or_default();
    let plan = Plan {
        ctx,
        auto_index_section_id,
        hidden_links: &hidden_links,
    };
    if let Some(error) = plan.sections_error(sections) {
        return Ok(Err(SaveFailure::InvalidSections(error)));
    }
    let built = plan.built_sections(sections);
    let referenced = referenced_topic_ids(ctx, &built);
    let topics = super::topics(&mut *conn, &referenced).await?;
    if !topics.values().all(|t| super::allowed(t, category_id)) {
        return Ok(Err(SaveFailure::PrivateTopic(
            ctx.t("documentation.errors.private_topic"),
        )));
    }
    let mut changed = false;
    if built.is_empty() {
        if let Some(index) = &index {
            destroy_index(&mut *conn, index.row.id).await?;
            changed = true;
        }
    } else {
        let index_id = save_direct_index(&mut *conn, category_id, index.as_ref()).await?;
        write_sidebar_sections(&mut *conn, index_id, &built, &hidden_links).await?;
        changed = true;
    }
    if changed {
        super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
    }
    let saved = Index::load(&mut *conn, &ctx.urls, category_id).await?;
    Ok(Ok(saved
        .and_then(|i| i.serialized_sections(true))
        .map(Value::from)))
}

/// `Index.create(category:, index_topic_id: -1)`, or the index switched
/// to the editor: its id.
async fn save_direct_index(
    conn: &mut PgConnection,
    category_id: i64,
    index: Option<&Index>,
) -> Result<i64, sqlx::Error> {
    match index {
        None => {
            sqlx::query_scalar(
                "INSERT INTO doc_categories_indexes (category_id, index_topic_id, created_at, updated_at) \
                 VALUES ($1, $2, now(), now()) RETURNING id",
            )
            .bind(category_id)
            .bind(DIRECT)
            .fetch_one(conn)
            .await
        }
        Some(index) => {
            if index.row.index_topic_id != Some(DIRECT) {
                sqlx::query(
                    "UPDATE doc_categories_indexes SET index_topic_id = $2, updated_at = now() WHERE id = $1",
                )
                .bind(index.row.id)
                .bind(DIRECT)
                .execute(conn)
                .await?;
            }
            Ok(index.row.id)
        }
    }
}

/// `index.destroy!`: its sections and their links go with it.
pub async fn destroy_index(conn: &mut PgConnection, index_id: i64) -> Result<(), sqlx::Error> {
    destroy_sections(&mut *conn, index_id, None).await?;
    sqlx::query("DELETE FROM doc_categories_indexes WHERE id = $1")
        .bind(index_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// `sidebar_sections.destroy_all` (or the ones not in `keep`), each with
/// its links, in position order.
async fn destroy_sections(
    conn: &mut PgConnection,
    index_id: i64,
    keep: Option<&[i64]>,
) -> Result<(), sqlx::Error> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM doc_categories_sidebar_sections WHERE index_id = $1 ORDER BY position, id",
    )
    .bind(index_id)
    .fetch_all(&mut *conn)
    .await?;
    for id in ids {
        if keep.is_some_and(|k| k.contains(&id)) {
            continue;
        }
        sqlx::query("DELETE FROM doc_categories_sidebar_links WHERE sidebar_section_id = $1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
        sqlx::query("DELETE FROM doc_categories_sidebar_sections WHERE id = $1")
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// `Action::WriteSidebarSections`: sections updated in place (they keep
/// their ids), the visible links written anew, the hidden ones kept where
/// they were, the sections the editor dropped destroyed.
async fn write_sidebar_sections(
    conn: &mut PgConnection,
    index_id: i64,
    sections: &[BuiltSection],
    hidden_links: &HashMap<String, Vec<LinkRow>>,
) -> Result<(), AppError> {
    let ids = section_topic_ids(sections);
    let titles: HashMap<i64, String> = sqlx::query_as::<_, (i64, String)>(
        "SELECT id::bigint, title FROM topics WHERE id = ANY($1) AND deleted_at IS NULL",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let auto_indexed: HashSet<i64> = if sections.iter().any(|s| s.auto_index) {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT l.topic_id FROM doc_categories_sidebar_links l \
             JOIN doc_categories_sidebar_sections s ON s.id = l.sidebar_section_id \
             WHERE s.index_id = $1 AND l.auto_indexed",
        )
        .bind(index_id)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .flatten()
        .collect()
    } else {
        HashSet::new()
    };
    let hidden_ids: Vec<i64> = hidden_links.values().flatten().map(|l| l.id).collect();
    sqlx::query(
        "DELETE FROM doc_categories_sidebar_links WHERE sidebar_section_id IN \
           (SELECT id FROM doc_categories_sidebar_sections WHERE index_id = $1) \
         AND NOT (id = ANY($2))",
    )
    .bind(index_id)
    .bind(&hidden_ids)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE doc_categories_sidebar_sections SET position = -position - 1 WHERE index_id = $1",
    )
    .bind(index_id)
    .execute(&mut *conn)
    .await?;
    let existing: HashSet<i64> =
        sqlx::query_scalar("SELECT id FROM doc_categories_sidebar_sections WHERE index_id = $1")
            .bind(index_id)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect();
    let mut writer = Writer {
        index_id,
        existing,
        written: Vec::new(),
        titles,
        auto_indexed,
        hidden_links,
    };
    for (position, section) in sections.iter().enumerate() {
        writer
            .write_section(&mut *conn, section, None, position as i32)
            .await?;
    }
    let written = writer.written.clone();
    destroy_sections(&mut *conn, index_id, Some(&written)).await?;
    sqlx::query("UPDATE doc_categories_indexes SET updated_at = now() WHERE id = $1")
        .bind(index_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

struct Writer<'a> {
    index_id: i64,
    existing: HashSet<i64>,
    written: Vec<i64>,
    titles: HashMap<i64, String>,
    auto_indexed: HashSet<i64>,
    hidden_links: &'a HashMap<String, Vec<LinkRow>>,
}

enum Slot<'a> {
    Hidden(&'a LinkRow),
    Item(&'a BuiltItem),
}

impl Writer<'_> {
    async fn write_section(
        &mut self,
        conn: &mut PgConnection,
        section: &BuiltSection,
        parent: Option<i64>,
        position: i32,
    ) -> Result<(), AppError> {
        let id = match section.id.filter(|id| self.existing.contains(id)) {
            Some(id) => {
                sqlx::query(
                    "UPDATE doc_categories_sidebar_sections SET title = $2, parent_section_id = $3, \
                     position = $4, auto_index = $5, updated_at = now() WHERE id = $1",
                )
                .bind(id)
                .bind(&section.title)
                .bind(parent)
                .bind(position)
                .bind(section.auto_index)
                .execute(&mut *conn)
                .await?;
                id
            }
            None => {
                sqlx::query_scalar(
                    "INSERT INTO doc_categories_sidebar_sections \
                       (index_id, title, position, auto_index, parent_section_id, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $5, now(), now()) RETURNING id",
                )
                .bind(self.index_id)
                .bind(&section.title)
                .bind(position)
                .bind(section.auto_index)
                .bind(parent)
                .fetch_one(&mut *conn)
                .await?
            }
        };
        self.written.push(id);
        // items_with_hidden_links: hidden links back in their old slot, or
        // at the end of a shorter section.
        let hidden = self.hidden_links.get(&id.to_string());
        let mut slots: Vec<Slot> = section.items.iter().map(Slot::Item).collect();
        for link in hidden.into_iter().flatten() {
            let at = (link.position.max(0) as usize).min(slots.len());
            slots.insert(at, Slot::Hidden(link));
        }
        for (position, slot) in slots.into_iter().enumerate() {
            let position = position as i32;
            match slot {
                Slot::Hidden(link) => {
                    if link.position != position {
                        sqlx::query(
                            "UPDATE doc_categories_sidebar_links SET position = $2, updated_at = now() WHERE id = $1",
                        )
                        .bind(link.id)
                        .bind(position)
                        .execute(&mut *conn)
                        .await?;
                    }
                }
                Slot::Item(BuiltItem::Section(child)) => {
                    Box::pin(self.write_section(&mut *conn, child, Some(id), position)).await?;
                }
                Slot::Item(BuiltItem::Link {
                    title,
                    href,
                    topic_id,
                }) => {
                    let title = match (topic_id, title) {
                        (Some(t), Some(title)) if self.titles.get(t) == Some(title) => None,
                        (_, title) => title.clone(),
                    };
                    let trashed: bool = match topic_id {
                        Some(t) => sqlx::query_scalar(
                            "SELECT EXISTS (SELECT 1 FROM topics WHERE id = $1 AND deleted_at IS NOT NULL)",
                        )
                        .bind(t)
                        .fetch_one(&mut *conn)
                        .await?,
                        None => false,
                    };
                    if trashed {
                        // topic_not_deleted: create! raises RecordInvalid.
                        return Err(Unsupported(
                            "a sidebar link to a deleted topic (RecordInvalid in Rails)",
                        )
                        .into());
                    }
                    sqlx::query(
                        "INSERT INTO doc_categories_sidebar_links \
                           (sidebar_section_id, title, href, position, topic_id, auto_indexed, created_at, updated_at) \
                         VALUES ($1, $2, $3, $4, $5, $6, now(), now())",
                    )
                    .bind(id)
                    .bind(title)
                    .bind(href)
                    .bind(position)
                    .bind(*topic_id)
                    .bind(topic_id.is_some_and(|t| self.auto_indexed.contains(&t)))
                    .execute(&mut *conn)
                    .await?;
                }
            }
        }
        Ok(())
    }
}

/// CategoryIndexManager's `normalized_topic_id`: a positive topic id, the
/// editor's -1, or None.
pub fn normalized_topic_id(v: &Value) -> Option<i64> {
    let value = match v {
        Value::Null | Value::Bool(false) => return None,
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?,
        Value::String(s) if crate::ruby::is_blank(s) => return None,
        other => crate::ruby::to_i(&to_s(other)),
    };
    (value > 0 || value == DIRECT).then_some(value)
}

/// CategoryIndexManager's outcome.
#[derive(Debug, Clone, PartialEq)]
pub enum ManagerOutcome {
    Changed,
    Unchanged,
    /// policy :index_editor_enabled
    EditorDisabled,
    /// Any other failure (no category, no topic, an invalid topic): the
    /// transaction's writes rolled back, nothing raised.
    Failed,
}

/// `Documentation::CategoryIndexManager.call(params: {category_id:,
/// topic_id:}, options: {expected_index_topic_id:})`, in the caller's
/// transaction (its savepoint undoes a failure's writes).
/// `deferred_refresh` takes the refresh job a topic index schedules after
/// the commit, for a caller with after-commit work of its own to come first.
pub async fn manage_index(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    category_id: i64,
    topic_id: &Value,
    expected_index_topic_id: Option<i64>,
    deferred_refresh: Option<&mut Vec<i64>>,
) -> Result<ManagerOutcome, AppError> {
    let topic_id = normalized_topic_id(topic_id);
    if super::lock_categories(&mut *conn, &[category_id])
        .await?
        .is_empty()
    {
        return Ok(ManagerOutcome::Failed);
    }
    let index = Index::load(&mut *conn, &ctx.urls, category_id).await?;
    if topic_id == Some(DIRECT)
        && !super::index_editor(ctx.settings)?
        && !index.as_ref().is_some_and(Index::mode_direct)
    {
        return Ok(ManagerOutcome::EditorDisabled);
    }
    let topic_mode = topic_id.is_some_and(|id| id > 0);
    if let Some(id) = topic_id.filter(|_| topic_mode) {
        let topics = super::topics(&mut *conn, &[id]).await?;
        let valid = topics.get(&id).is_some_and(|t| {
            !t.trashed
                && t.category_id.map(i64::from) == Some(category_id)
                && !t.private_message()
                && !t.shared_draft
        });
        if !valid {
            return Ok(ManagerOutcome::Failed);
        }
    }
    let current = index.as_ref().and_then(|i| i.row.index_topic_id);
    if expected_index_topic_id.is_some() && current != expected_index_topic_id {
        return Ok(ManagerOutcome::Unchanged);
    }
    match (topic_id, &index) {
        (None, Some(index)) => {
            destroy_index(&mut *conn, index.row.id).await?;
        }
        (t, _) if t != current => {
            // The topic's index elsewhere fails the uniqueness validation.
            if let Some(t) = t.filter(|t| *t > 0) {
                let taken: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM doc_categories_indexes WHERE index_topic_id = $1 AND category_id <> $2)",
                )
                .bind(t)
                .bind(category_id)
                .fetch_one(&mut *conn)
                .await?;
                if taken {
                    return Ok(ManagerOutcome::Failed);
                }
            }
            if topic_mode && index.as_ref().is_some_and(Index::mode_direct) {
                destroy_sections(&mut *conn, index.as_ref().map_or(0, |i| i.row.id), None).await?;
            }
            match &index {
                None => {
                    sqlx::query(
                        "INSERT INTO doc_categories_indexes (category_id, index_topic_id, created_at, updated_at) \
                         VALUES ($1, $2, now(), now())",
                    )
                    .bind(category_id)
                    .bind(t)
                    .execute(&mut *conn)
                    .await?;
                }
                Some(index) => {
                    sqlx::query(
                        "UPDATE doc_categories_indexes SET index_topic_id = $2, updated_at = now() WHERE id = $1",
                    )
                    .bind(index.row.id)
                    .bind(t)
                    .execute(&mut *conn)
                    .await?;
                }
            }
            if topic_mode {
                match deferred_refresh {
                    Some(deferred) => deferred.push(category_id),
                    None => enqueue_refresh(&mut *conn, category_id).await?,
                }
            }
        }
        _ => return Ok(ManagerOutcome::Unchanged),
    }
    super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
    Ok(ManagerOutcome::Changed)
}

/// `TopicCandidatesQuery#scope` as SQL over `topics` (with its binds: the
/// category ids, the excluded topic ids, the search), ordered by title.
async fn candidates_sql(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    category_id: i64,
    include_subcategories: bool,
) -> Result<(String, Vec<i64>), AppError> {
    let ids = if include_subcategories {
        super::subcategory_ids(&mut *conn, category_id).await?
    } else {
        vec![category_id]
    };
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id::bigint FROM categories WHERE id = ANY($1) AND (id = $2 OR NOT read_restricted)",
    )
    .bind(&ids)
    .bind(category_id)
    .fetch_all(&mut *conn)
    .await?;
    let allowed = guardian
        .allowed_category_ids(&mut *conn, ctx.settings)
        .await?;
    let secured = guardian.category_clause(&allowed, "topics.category_id");
    Ok((
        format!(
            "FROM topics WHERE topics.deleted_at IS NULL AND {secured} \
               AND topics.category_id = ANY($1) AND topics.visible AND topics.archetype = 'regular' \
               AND topics.id NOT IN (SELECT topic_id FROM shared_drafts WHERE topic_id IS NOT NULL) \
               AND topics.id NOT IN (SELECT topic_id FROM categories WHERE id = ANY($1) AND topic_id IS NOT NULL) \
               AND NOT (topics.id = ANY($2)) \
               AND ($3 = '' OR topics.title ILIKE '%' || $3 || '%')"
        ),
        ids,
    ))
}

/// `Topic.sanitize_sql_like`
fn sanitize_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

#[derive(Debug, sqlx::FromRow)]
pub struct Candidate {
    pub id: i64,
    pub title: String,
    pub slug: Option<String>,
    pub category_id: Option<i32>,
}

/// `TopicCandidatesQuery`: the topics an index can still take, by title.
#[allow(clippy::too_many_arguments)]
pub async fn candidates(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    category_id: i64,
    include_subcategories: bool,
    excluded: &[i64],
    search: &str,
    offset: i64,
    limit: Option<i64>,
) -> Result<(i64, Vec<Candidate>), AppError> {
    let (from, ids) = candidates_sql(
        &mut *conn,
        ctx,
        guardian,
        category_id,
        include_subcategories,
    )
    .await?;
    let search = sanitize_like(search);
    let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) {from}"))
        .bind(&ids)
        .bind(excluded)
        .bind(&search)
        .fetch_one(&mut *conn)
        .await?;
    let rows: Vec<Candidate> = match limit {
        Some(0) => Vec::new(),
        _ => sqlx::query_as(&format!(
            "SELECT topics.id::bigint AS id, topics.title, topics.slug, topics.category_id {from} \
             ORDER BY topics.title, topics.id OFFSET $4 LIMIT $5"
        ))
        .bind(&ids)
        .bind(excluded)
        .bind(&search)
        .bind(offset)
        .bind(limit)
        .fetch_all(&mut *conn)
        .await?,
    };
    Ok((total, rows))
}

/// `Sidebar::AddMissingCategoryTopics`: the category's topics the index
/// lacks, put into "All topics" sections. Raises as the type's
/// configure_category does.
pub async fn add_missing_category_topics(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    category_id: i64,
    publish: bool,
) -> Result<(), AppError> {
    if super::lock_categories(&mut *conn, &[category_id])
        .await?
        .is_empty()
    {
        return Err(Raise::NotFound.into());
    }
    // policy :can_edit_index
    if !guardian.is_admin() {
        return Err(Raise::InvalidAccess(None).into());
    }
    let index = Index::load(&mut *conn, &ctx.urls, category_id).await?;
    let removed = super::removed_from(&mut *conn, category_id).await?;
    // policy :visual_index_active
    let Some(index) = index
        .filter(|i| super::enabled(ctx.settings).unwrap_or(false) && i.mode_direct() && !removed)
    else {
        return Err(Raise::InvalidParameters(
            ctx.t("documentation.errors.index_editor_unavailable"),
        )
        .into());
    };
    let free = MAX_SECTIONS.saturating_sub(index.sections.len());
    let limit = (free * MAX_LINKS_PER_SECTION + 1) as i64;
    let (_, missing) = candidates(
        &mut *conn,
        ctx,
        guardian,
        category_id,
        false,
        &index.indexed_topic_ids(),
        "",
        0,
        Some(limit),
    )
    .await?;
    if missing.is_empty() {
        return Ok(());
    }
    if missing.len() > free * MAX_LINKS_PER_SECTION {
        return Err(Raise::InvalidParameters(ctx.t_with(
            "documentation.errors.too_many_sections",
            &[("max", &MAX_SECTIONS.to_string())],
        ))
        .into());
    }
    // Action::AddAllTopicsSections
    let taken: HashSet<String> = index
        .sections
        .iter()
        .filter_map(|s| s.title.as_ref().map(|t| t.to_lowercase()))
        .collect();
    let base = ctx.t("documentation.all_topics");
    let mut titles = (1..).map(|n: usize| {
        if n == 1 {
            base.clone()
        } else {
            ctx.t_with(
                "documentation.numbered_section",
                &[("title", &base), ("number", &n.to_string())],
            )
        }
    });
    for batch in missing.chunks(MAX_LINKS_PER_SECTION) {
        let title = loop {
            let t = titles.next().unwrap_or_default();
            if !taken.contains(&t.to_lowercase()) {
                break t;
            }
        };
        let section_id = append_root_section(&mut *conn, index.row.id, &title).await?;
        for (offset, topic) in batch.iter().enumerate() {
            insert_topic_link(
                &mut *conn,
                section_id,
                &ctx.urls
                    .topic_url(topic.slug.as_deref().unwrap_or(""), topic.id),
                topic.id,
                offset as i32,
                false,
            )
            .await?;
        }
    }
    if publish {
        super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
    }
    Ok(())
}

/// `Index#append_root_section!`: a top-level section at the end.
pub async fn append_root_section(
    conn: &mut PgConnection,
    index_id: i64,
    title: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO doc_categories_sidebar_sections (index_id, title, position, auto_index, created_at, updated_at) \
         VALUES ($1, $2, COALESCE((SELECT max(position) FROM doc_categories_sidebar_sections \
                   WHERE index_id = $1 AND parent_section_id IS NULL), -1) + 1, false, now(), now()) \
         RETURNING id",
    )
    .bind(index_id)
    .bind(title)
    .fetch_one(conn)
    .await
}

/// `sidebar_links.create!(topic:, href:, position:, auto_indexed:)`
pub async fn insert_topic_link(
    conn: &mut PgConnection,
    section_id: i64,
    href: &str,
    topic_id: i64,
    position: i32,
    auto_indexed: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO doc_categories_sidebar_links \
           (sidebar_section_id, href, position, topic_id, auto_indexed, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, now(), now())",
    )
    .bind(section_id)
    .bind(href)
    .bind(position)
    .bind(topic_id)
    .bind(auto_indexed)
    .execute(conn)
    .await?;
    Ok(())
}

/// The Documentation type's `configure_category`, with the values the
/// type's configuration was asked with.
pub async fn configure_category(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    cx: &crate::category_writes::Cx<'_>,
    guardian: &Guardian,
    category_id: i64,
    values: &Map<String, Value>,
    commit_callbacks: bool,
) -> Result<(), AppError> {
    super::lock_categories(&mut *conn, &[category_id]).await?;
    let fields = crate::category_serializer::custom_fields(&mut *conn, category_id as i32).await?;
    let matches = super::index_editor(ctx.settings)?
        && super::enabled(ctx.settings)?
        && fields.get(super::CUSTOM_FIELD) == Some(&Value::Bool(true));
    let mut activated = false;
    if !matches || values.is_empty() || values.contains_key(super::CUSTOM_FIELD) {
        crate::category_type_config::save_custom_field(
            &mut *conn,
            cx,
            category_id as i32,
            super::CUSTOM_FIELD,
            json!(true),
            commit_callbacks,
        )
        .await?;
        let index = Index::load(&mut *conn, &ctx.urls, category_id).await?;
        if index.as_ref().and_then(|i| i.row.index_topic_id).is_none() {
            let sections = values.get("doc_initial_index").unwrap_or(&Value::Null);
            let empty = sections.is_null() || sections.as_array().is_some_and(Vec::is_empty);
            if empty {
                // CategoryIndexManager.call!: a failure raises.
                match manage_index(&mut *conn, ctx, category_id, &json!(DIRECT), None, None).await?
                {
                    ManagerOutcome::Changed | ManagerOutcome::Unchanged => {}
                    ManagerOutcome::EditorDisabled | ManagerOutcome::Failed => {
                        return Err(Unsupported(
                            "a failed CategoryIndexManager.call! (Service::Base::Failure in Rails)",
                        )
                        .into());
                    }
                }
            } else {
                if !guardian.is_admin() {
                    return Err(Raise::InvalidAccess(None).into());
                }
                match save_index(&mut *conn, ctx, category_id, sections, false).await? {
                    Ok(_) => {}
                    Err(SaveFailure::InvalidSections(e)) | Err(SaveFailure::PrivateTopic(e)) => {
                        return Err(Raise::InvalidParameters(e).into());
                    }
                    Err(_) => return Err(Raise::InvalidAccess(None).into()),
                }
            }
            activated = true;
        }
    }
    let include_topics = values.get("doc_include_topics").is_some_and(cast_bool);
    if include_topics {
        add_missing_category_topics(&mut *conn, ctx, guardian, category_id, !activated).await?;
    }
    Ok(())
}

/// `UnindexedTopicsList`'s contract, refused as InvalidParameters naming
/// the first failing attribute.
pub struct UnindexedParams {
    pub include_subcategories: bool,
    pub excluded: Vec<i64>,
    pub limit_zero: bool,
    pub page: i64,
    pub search: String,
}

/// UnindexedTopicsList::PAGE_SIZE
pub const PAGE_SIZE: i64 = 50;

impl UnindexedParams {
    pub fn parse(ctx: &Ctx, p: &Map<String, Value>) -> Result<Self, &'static str> {
        let max_excluded = MAX_SECTIONS * MAX_LINKS_PER_SECTION;
        let limit = p
            .get("limit")
            .map(to_s)
            .unwrap_or_else(|| PAGE_SIZE.to_string());
        if limit != "0" && limit != PAGE_SIZE.to_string() {
            return Err("limit");
        }
        let page = p.get("page").map(to_s).unwrap_or_else(|| "0".into());
        if page.is_empty() || page.len() > 6 || !page.bytes().all(|b| b.is_ascii_digit()) {
            return Err("page");
        }
        let ids = match p.get("exclude_topic_ids") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err("exclude_topic_ids"),
        };
        let valid_id = |v: &Value| {
            let s = to_s(v);
            !s.is_empty()
                && s.len() <= 19
                && !s.starts_with('0')
                && s.bytes().all(|b| b.is_ascii_digit())
        };
        if ids.len() > max_excluded || !ids.iter().all(valid_id) {
            return Err("exclude_topic_ids");
        }
        let hrefs = match p.get("exclude_hrefs") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(a)) => a.clone(),
            Some(_) => return Err("exclude_hrefs"),
        };
        if hrefs.len() > max_excluded
            || !hrefs.iter().all(|h| {
                h.as_str()
                    .is_some_and(|s| s.chars().count() <= MAX_HREF_LENGTH)
            })
        {
            return Err("exclude_hrefs");
        }
        let search = p
            .get("search")
            .map(to_s)
            .unwrap_or_default()
            .trim()
            .to_string();
        if search.chars().count() > 200 {
            return Err("search");
        }
        let mut excluded: Vec<i64> = ids.iter().map(|v| crate::ruby::to_i(&to_s(v))).collect();
        excluded.extend(
            hrefs
                .iter()
                .filter_map(|h| ctx.urls.topic_id(h.as_str().unwrap_or(""))),
        );
        Ok(UnindexedParams {
            include_subcategories: p.get("include_subcategories").is_some_and(cast_bool),
            excluded,
            limit_zero: limit == "0",
            page: page.parse().unwrap_or(0),
            search,
        })
    }
}

/// `UnindexedTopicsList` (with `exclude_saved_index` false): the page and
/// the total, as indexes#unindexed_topics renders them.
pub async fn unindexed_topics(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    guardian: &Guardian,
    category_id: i64,
    params: &UnindexedParams,
) -> Result<Value, AppError> {
    let (total, topics) = candidates(
        &mut *conn,
        ctx,
        guardian,
        category_id,
        params.include_subcategories,
        &params.excluded,
        &params.search,
        params.page * PAGE_SIZE,
        Some(if params.limit_zero { 0 } else { PAGE_SIZE }),
    )
    .await?;
    Ok(json!({
        "topics": topics.iter().map(|t| json!({
            "id": t.id,
            "title": t.title,
            "slug": t.slug,
            "category_id": t.category_id,
        })).collect::<Vec<_>>(),
        "total_count": total,
        "page": params.page,
        "per_page": PAGE_SIZE,
    }))
}

/// `Jobs.enqueue(:documentation_refresh_index, category_id:)`
pub async fn enqueue_refresh(conn: &mut PgConnection, category_id: i64) -> Result<(), sqlx::Error> {
    crate::jobs::enqueue(
        conn,
        super::REFRESH_INDEX_JOB,
        json!({ "category_id": category_id }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_topic_ids() {
        assert_eq!(normalized_topic_id(&json!("12")), Some(12));
        assert_eq!(normalized_topic_id(&json!(-1)), Some(-1));
        assert_eq!(normalized_topic_id(&json!("-1")), Some(-1));
        assert_eq!(normalized_topic_id(&json!(0)), None);
        assert_eq!(normalized_topic_id(&json!("")), None);
        assert_eq!(normalized_topic_id(&json!(-5)), None);
        assert_eq!(normalized_topic_id(&Value::Null), None);
    }

    #[test]
    fn section_items_take_links_as_links() {
        let s = json!({"links": [{"href": "/x"}]});
        assert_eq!(
            section_items(s.as_object().unwrap()),
            Some(vec![json!({"href": "/x", "type": "link"})])
        );
        let bad = json!({"links": ["x"]});
        assert_eq!(section_items(bad.as_object().unwrap()), None);
    }
}
