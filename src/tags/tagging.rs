//! DiscourseTagging's writes (lib/discourse_tagging.rb): tagging a topic
//! with `tag_topic` / `tag_topic_by_names` and the validations
//! TopicCreator runs first (`validate_category_tags`), `tags_for_saving`,
//! `clean_tag`, `filter_allowed_tags`, creating tags (`Tag.create`),
//! TopicTag's counters and TagUser's auto watching and tracking.
//!
//! Tagging is two steps, as `topic.tags = tags` is for a topic Rails has
//! not saved yet: `tag_topic` works out the topic's tags (creating the new
//! ones), and `apply` writes them once the topic row exists, followed by
//! `after_tags_saved` when the topic is saved (Topic's after_save with
//! `tags_changed`). PostRevisor's tag edits (188) call the same three on a
//! saved topic.

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::guardian::Guardian;
use crate::i18n::I18n;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// `TagGroupPermission.permission_types`
pub const PERMISSION_FULL: i32 = 1;
pub const PERMISSION_READONLY: i32 = 3;

/// `Tag::RESERVED_TAGS`
pub const RESERVED_TAGS: [&str; 2] = ["none", "constructor"];

/// A tag object from the composer (`{id, name}`); a missing or blank id
/// marks a new tag.
#[derive(Debug, Clone, PartialEq)]
pub struct TagObject {
    /// `t[:id]&.to_i`
    pub id: Option<i64>,
    /// Whether `t[:id].blank?`
    pub id_blank: bool,
    /// The id TagSelection reads: an integer, or a string of digits.
    pub strict_id: Option<i64>,
    pub name: Option<String>,
}

/// The `tags` param, as names (deprecated) or tag objects.
#[derive(Debug, Clone, PartialEq)]
pub enum TagsParam {
    Names(Vec<String>),
    Objects(Vec<TagObject>),
}

impl TagsParam {
    pub fn is_empty(&self) -> bool {
        match self {
            TagsParam::Names(n) => n.is_empty(),
            TagsParam::Objects(o) => o.is_empty(),
        }
    }

    /// The names for the payload of a queued post (ReviewableQueuedPost
    /// keeps the param as sent).
    pub fn to_value(&self) -> Value {
        match self {
            TagsParam::Names(n) => json!(n),
            TagsParam::Objects(o) => Value::Array(
                o.iter()
                    .map(|t| {
                        let mut m = Map::new();
                        if let Some(id) = t.id {
                            m.insert("id".into(), json!(id));
                        }
                        if let Some(name) = &t.name {
                            m.insert("name".into(), json!(name));
                        }
                        Value::Object(m)
                    })
                    .collect(),
            ),
        }
    }
}

/// `"12abc".to_i`
fn ruby_to_i(s: &str) -> i64 {
    let s = s.trim_start();
    let (sign, digits) = match s.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    let n: String = digits.chars().take_while(char::is_ascii_digit).collect();
    n.parse::<i64>().map(|n| n * sign).unwrap_or(0)
}

/// The `tags` param as Rails reads it, or None when blank. A form hash
/// (`tags[0][name]`), a lone string or a list mixing strings and objects
/// is a NoMethodError in TopicCreator: refused.
pub fn parse_param(value: Option<&Value>) -> Result<Option<TagsParam>, Unsupported> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::Array(items) if items.is_empty() => Ok(None),
        Value::Array(items) => {
            if items.iter().all(Value::is_string) {
                Ok(Some(TagsParam::Names(
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect(),
                )))
            } else if items.iter().all(Value::is_object) {
                let mut out = Vec::new();
                for item in items {
                    let id = item.get("id");
                    let (id, id_blank) = match id {
                        None | Some(Value::Null) => (None, true),
                        Some(Value::Number(n)) => (n.as_i64(), false),
                        Some(Value::String(s)) => (Some(ruby_to_i(s)), s.trim().is_empty()),
                        Some(_) => return Err(Unsupported("a tag object's id of another shape")),
                    };
                    let id = if id_blank && id == Some(0) { None } else { id };
                    let strict_id = strict_tag_id(item.get("id"), false);
                    let name = match item.get("name") {
                        None | Some(Value::Null) => None,
                        Some(Value::String(s)) => Some(s.clone()),
                        Some(_) => return Err(Unsupported("a tag object's name of another shape")),
                    };
                    out.push(TagObject {
                        id,
                        id_blank,
                        strict_id,
                        name,
                    });
                }
                Ok(Some(TagsParam::Objects(out)))
            } else {
                Err(Unsupported("a tags param mixing names and tag objects"))
            }
        }
        Value::Object(map) if map.is_empty() => Ok(None),
        Value::Object(_) => Err(Unsupported(
            "tags as a form hash (a NoMethodError in TopicCreator)",
        )),
        _ => Err(Unsupported("tags as a single value")),
    }
}

/// `tag_param_count`: an array's length or a hash's keys, else 0.
pub fn param_count(value: Option<&Value>) -> usize {
    match value {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(map)) => map.len(),
        _ => 0,
    }
}

/// `reject_too_many_tags!`: the error when the param has more tags than a
/// topic may.
pub fn too_many_tags(
    settings: &SiteSettings,
    i18n: &I18n,
    value: Option<&Value>,
) -> Result<Option<String>, AppError> {
    let max = settings.get("max_tags_per_topic")?.to_i();
    if value.is_some() && param_count(value) as i64 > max {
        return Ok(Some(
            i18n.t_count("tags.too_many_tags_for_topic", max, &[])
                .unwrap_or_default(),
        ));
    }
    Ok(None)
}

/// `Tag.visible(guardian).where(id: ids).pluck(:name)`, in the table's
/// order (87173b82dd7: ids name only the tags the guardian sees).
pub(crate) async fn names_of_visible_ids(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    ids: &[i64],
) -> Result<Vec<String>, AppError> {
    let ids: Vec<i32> = ids
        .iter()
        .filter_map(|id| i32::try_from(*id).ok())
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let visible = crate::tags::visible_tags_where(guardian, settings)?;
    Ok(sqlx::query_scalar(&format!(
        "SELECT name FROM tags WHERE id = ANY($1) AND {visible} ORDER BY ctid"
    ))
    .bind(&ids)
    .fetch_all(conn)
    .await?)
}

/// TopicCreator#setup_tags' names without validations: names as given,
/// or the new names of tag objects then the names of those with ids the
/// guardian sees.
pub async fn names_for_tagging(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    param: &TagsParam,
) -> Result<Vec<String>, AppError> {
    match param {
        TagsParam::Names(n) => Ok(n.clone()),
        TagsParam::Objects(objects) => {
            let ids: Vec<i64> = objects.iter().filter_map(|t| t.id).collect();
            let mut names: Vec<String> = objects
                .iter()
                .filter(|t| t.id_blank)
                .filter_map(|t| t.name.clone().filter(|n| !n.trim().is_empty()))
                .collect();
            names.extend(names_of_visible_ids(conn, settings, guardian, &ids).await?);
            Ok(names)
        }
    }
}

/// TopicCreator#valid?'s names: those of tag objects with ids the
/// guardian sees first, then the new names.
pub async fn names_for_validation(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    param: &TagsParam,
) -> Result<Vec<String>, AppError> {
    match param {
        TagsParam::Names(n) => Ok(n.clone()),
        TagsParam::Objects(objects) => {
            let ids: Vec<i64> = objects.iter().filter_map(|t| t.id).collect();
            let mut names = names_of_visible_ids(conn, settings, guardian, &ids).await?;
            names.extend(
                objects
                    .iter()
                    .filter(|t| t.id_blank)
                    .filter_map(|t| t.name.clone().filter(|n| !n.trim().is_empty())),
            );
            Ok(names)
        }
    }
}

/// An id as TagSelection and the queue read one: an integer, or a string
/// of digits (`positive_only`: `\A[1-9]\d*\z`).
fn strict_tag_id(value: Option<&Value>, positive_only: bool) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s))
            if !s.is_empty()
                && s.chars().all(|c| c.is_ascii_digit())
                && (!positive_only || !s.starts_with('0')) =>
        {
            s.parse().ok()
        }
        _ => None,
    }
}

/// A name the queue keeps: a present string.
fn present_name(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(s)) if !crate::ruby::is_blank(s) => Some(s.clone()),
        _ => None,
    }
}

/// ReviewableQueuedPost#create_options' tags (93a1cd78577): each tag
/// object by its name, else by its id; blank entries dropped. None when
/// none is left.
pub fn queued_param(value: Option<&Value>) -> Option<TagsParam> {
    let Some(Value::Array(items)) = value else {
        return None;
    };
    let mut objects = Vec::new();
    let mut by_id = false;
    for item in items {
        let name = match item {
            Value::Object(map) => match present_name(map.get("name")) {
                Some(name) => Some(name),
                None => {
                    if let Some(id) = strict_tag_id(map.get("id"), false) {
                        by_id = true;
                        objects.push(TagObject {
                            id: Some(id),
                            id_blank: false,
                            strict_id: Some(id),
                            name: None,
                        });
                    }
                    None
                }
            },
            other => present_name(Some(other)),
        };
        if let Some(name) = name {
            objects.push(TagObject {
                id: None,
                id_blank: true,
                strict_id: None,
                name: Some(name),
            });
        }
    }
    if objects.is_empty() {
        return None;
    }
    Some(if by_id {
        TagsParam::Objects(objects)
    } else {
        TagsParam::Names(objects.into_iter().filter_map(|t| t.name).collect())
    })
}

/// ReviewableQueuedPost#current_payload_tag_names (680364e5401): the
/// payload's tags as names (an object by its name, else its id's tag),
/// each the name of the tag it is (in any case) or that tag's synonym
/// target, without duplicates.
pub async fn current_payload_tag_names(
    conn: &mut PgConnection,
    payload: Option<&Value>,
) -> Result<Vec<String>, sqlx::Error> {
    let Some(Value::Array(raw)) = payload.and_then(|p| p.get("tags")) else {
        return Ok(Vec::new());
    };
    let mut names: Vec<String> = Vec::new();
    let mut ids: Vec<i32> = Vec::new();
    for entry in raw {
        match entry {
            Value::Object(map) => match present_name(map.get("name")) {
                Some(name) => names.push(name),
                None => {
                    if let Some(id) = strict_tag_id(map.get("id"), true)
                        && let Ok(id) = i32::try_from(id)
                    {
                        ids.push(id);
                    }
                }
            },
            other => names.extend(present_name(Some(other))),
        }
    }
    if !ids.is_empty() {
        let by_id: Vec<String> = sqlx::query_scalar(
            "SELECT COALESCE(target.name, tags.name) FROM tags \
             LEFT JOIN tags target ON target.id = tags.target_tag_id \
             WHERE tags.id = ANY($1) ORDER BY tags.ctid",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
        names.extend(by_id);
    }
    if names.is_empty() {
        return Ok(names);
    }
    let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let existing: Vec<(String, String)> = sqlx::query_as(
        "SELECT tags.name, COALESCE(target.name, tags.name) FROM tags \
         LEFT JOIN tags target ON target.id = tags.target_tag_id \
         WHERE lower(tags.name) = ANY($1) ORDER BY tags.ctid",
    )
    .bind(&lower)
    .fetch_all(&mut *conn)
    .await?;
    let resolved = names
        .into_iter()
        .map(|name| {
            // index_by { |tag| tag.name.downcase }: the last one wins.
            existing
                .iter()
                .rev()
                .find(|(n, _)| n.to_lowercase() == name.to_lowercase())
                .map(|(_, target)| target.clone())
                .unwrap_or(name)
        })
        .collect();
    Ok(uniq(resolved))
}

/// ReviewableQueuedPost#visible_tag_names(guardian): the payload's tag
/// names less those the guardian can't see.
pub async fn visible_payload_tag_names(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    payload: Option<&Value>,
) -> Result<Vec<String>, AppError> {
    let names = current_payload_tag_names(conn, payload).await?;
    let invisible = invisible_tag_names(conn, settings, Some(guardian), &names).await?;
    Ok(minus(&names, &invisible))
}

/// `DiscourseTagging.clean_tag(tag, truncate:)`
pub fn clean_tag(settings: &SiteSettings, tag: &str) -> Result<String, AppError> {
    clean_tag_with(settings, tag, true)
}

pub fn clean_tag_with(
    settings: &SiteSettings,
    tag: &str,
    truncate: bool,
) -> Result<String, AppError> {
    use std::sync::LazyLock;
    // [^[:word:][:punct:]]+, then TAGS_FILTER_REGEXP. Onigmo's [[:punct:]]
    // takes the ASCII symbols too.
    static NOT_WORD_OR_PUNCT: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[^\w\p{P}$+<=>^`|~]+").expect("a valid regex"));
    static FILTERED: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"[/?#\[\]@!$&'()*+,;=%\\`^\s|{}"<>]+"#).expect("a valid regex")
    });
    static SPACES: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[[:space:]\p{Zs}\u{85}]+").expect("a valid regex"));
    let mut tag = tag.to_string();
    if settings.get("force_lowercase_tags")?.truthy() {
        tag = tag.to_lowercase();
    }
    let tag = tag.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    let tag = SPACES.replace_all(tag, "-");
    let tag = NOT_WORD_OR_PUNCT.replace_all(&tag, "");
    let tag = FILTERED.replace_all(&tag, "");
    let mut squeezed = String::new();
    for c in tag.chars() {
        if c == '-' && squeezed.ends_with('-') {
            continue;
        }
        squeezed.push(c);
    }
    let tag = if truncate {
        let max = settings.get("max_tag_length")?.to_i().max(0) as usize;
        squeezed.chars().take(max).collect()
    } else {
        squeezed
    };
    Ok(tag.trim_matches('.').to_string())
}

/// `permitted_group_ids(guardian)`: everyone, plus the user's groups.
pub fn permitted_group_ids(guardian: &Guardian) -> Vec<i64> {
    let mut ids: Vec<i64> = vec![0];
    if guardian.user_id().is_some() {
        ids.extend(guardian.group_ids().iter().copied().filter(|g| *g != 0));
    }
    ids
}

/// `DiscourseTagging.readonly_tag_names(guardian)`: tags in a group with a
/// read-only permission (for anyone); none for admins.
pub async fn readonly_tag_names(
    conn: &mut PgConnection,
    guardian: Option<&Guardian>,
) -> Result<Vec<String>, sqlx::Error> {
    if guardian.is_some_and(Guardian::is_admin) {
        return Ok(Vec::new());
    }
    sqlx::query_scalar(
        "SELECT tags.name FROM tags \
         JOIN tag_group_memberships tgm ON tgm.tag_id = tags.id \
         JOIN tag_groups tg ON tg.id = tgm.tag_group_id \
         JOIN tag_group_permissions tgp ON tgp.tag_group_id = tg.id \
         WHERE tgp.permission_type = $1 ORDER BY tgp.ctid, tgm.ctid",
    )
    .bind(PERMISSION_READONLY)
    .fetch_all(conn)
    .await
}

/// `DiscourseTagging.permitted_tag_names(guardian)`: tags a full
/// permission lets the user's groups use.
pub async fn permitted_tag_names(
    conn: &mut PgConnection,
    guardian: &Guardian,
) -> Result<Vec<String>, sqlx::Error> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT tags.name FROM tags \
         JOIN tag_group_memberships tgm ON tgm.tag_id = tags.id \
         JOIN tag_groups tg ON tg.id = tgm.tag_group_id \
         JOIN tag_group_permissions tgp ON tgp.tag_group_id = tg.id \
         WHERE tgp.group_id = ANY($1) AND tgp.permission_type = $2 ORDER BY tgp.ctid, tgm.ctid",
    )
    .bind(permitted_group_ids(guardian))
    .bind(PERMISSION_FULL)
    .fetch_all(conn)
    .await?;
    Ok(uniq(names))
}

/// `DiscourseTagging.hidden_tag_names(guardian)`, in the table's order.
pub async fn hidden_tag_names(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
) -> Result<Vec<String>, AppError> {
    let hidden = crate::tags::hidden_tags_where(guardian, settings)?;
    Ok(sqlx::query_scalar(&format!(
        "SELECT name FROM tags WHERE {hidden} ORDER BY ctid"
    ))
    .fetch_all(conn)
    .await?)
}

/// `DiscourseTagging.invisible_tag_names(tag_names, guardian)`: the tags
/// named exactly that the guardian can't see (none for admins), in the
/// table's order.
pub async fn invisible_tag_names(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: Option<&Guardian>,
    names: &[String],
) -> Result<Vec<String>, AppError> {
    if names.is_empty() || guardian.is_some_and(Guardian::is_admin) {
        return Ok(Vec::new());
    }
    let anonymous = Guardian::anonymous();
    let visible = crate::tags::visible_tags_where(guardian.unwrap_or(&anonymous), settings)?;
    Ok(sqlx::query_scalar(&format!(
        "SELECT name FROM tags WHERE name = ANY($1) AND NOT ({visible}) ORDER BY ctid"
    ))
    .bind(names)
    .fetch_all(conn)
    .await?)
}

/// `DiscourseTagging.limited_to_one_tag_from_group_error(tag_names,
/// guardian)`: the conflicting names the guardian sees, or a message
/// without names when only one of them (or none) is visible.
pub async fn limited_to_one_tag_from_group_error(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: Option<&Guardian>,
    tag_names: &[String],
) -> Result<String, AppError> {
    let mut names = uniq(tag_names.to_vec());
    names.sort();
    let invisible = invisible_tag_names(conn, settings, guardian, &names).await?;
    let visible = minus(&names, &invisible);
    Ok(if visible.len() == names.len() || visible.len() > 1 {
        i18n.t_with(
            "tags.limited_to_one_tag_from_group",
            &[("tags", &visible.join(", "))],
        )
        .unwrap_or_default()
    } else {
        i18n.t("tags.limited_to_one_tag_from_group_without_names")
            .unwrap_or_default()
            .to_string()
    })
}

fn uniq<T: PartialEq>(items: Vec<T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::with_capacity(items.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Ruby's `a & b`: a's items in b, without duplicates.
fn intersect(a: &[String], b: &[String]) -> Vec<String> {
    uniq(a.iter().filter(|x| b.contains(x)).cloned().collect())
}

/// Ruby's `a - b`
fn minus(a: &[String], b: &[String]) -> Vec<String> {
    a.iter().filter(|x| !b.contains(x)).cloned().collect()
}

/// `guardian.can_tag?(topic)`
pub fn can_tag(
    guardian: &Guardian,
    settings: &SiteSettings,
    private_message: bool,
) -> Result<bool, AppError> {
    Ok(if private_message {
        guardian.can_tag_pms(settings)?
    } else {
        guardian.can_tag_topics(settings)?
    })
}

/// `DiscourseTagging.tags_for_saving(tags_arg, guardian, unlimited:)`: the
/// existing tags named, then, for those who may create tags, the other
/// names cleaned; at most max_tags_per_topic.
pub async fn tags_for_saving(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: &Guardian,
    names: &[String],
    unlimited: bool,
) -> Result<Vec<String>, AppError> {
    if !guardian.can_tag_topics(settings)? || names.is_empty() {
        return Ok(Vec::new());
    }
    let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let mut tag_names: Vec<String> =
        sqlx::query_scalar("SELECT name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
            .bind(&lower)
            .fetch_all(&mut *conn)
            .await?;
    if guardian.can_create_tag(settings)? {
        let existing = tag_names.clone();
        for name in minus(names, &existing) {
            tag_names.push(clean_tag(settings, &name)?);
        }
        tag_names.retain(|t| !t.trim().is_empty());
        // A cleaned name may be an existing tag's in another case: its
        // stored name.
        let lower: Vec<String> = tag_names.iter().map(|n| n.to_lowercase()).collect();
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
                .bind(&lower)
                .fetch_all(&mut *conn)
                .await?;
        for name in tag_names.iter_mut() {
            // index_by(&:downcase): the last of a case-folded pair wins.
            if let Some(s) = stored
                .iter()
                .rev()
                .find(|s| s.to_lowercase() == name.to_lowercase())
            {
                *name = s.clone();
            }
        }
        tag_names = uniq(tag_names);
    }
    if !unlimited {
        let max = settings.get("max_tags_per_topic")?.to_i().max(0) as usize;
        tag_names.truncate(max);
    }
    Ok(tag_names)
}

/// What filter_allowed_tags and the validations read of a category.
#[derive(Debug, Clone)]
pub struct TagCategory {
    pub id: i32,
    pub name: String,
    pub allow_global_tags: bool,
    pub minimum_required_tags: i32,
    pub tag_count: i64,
    pub tag_group_count: i64,
}

impl TagCategory {
    pub async fn load(conn: &mut PgConnection, id: i32) -> Result<Option<Self>, sqlx::Error> {
        let row: Option<(i32, String, bool, Option<i32>, i64, i64)> = sqlx::query_as(
            "SELECT id, name, allow_global_tags, minimum_required_tags, \
               (SELECT count(*) FROM category_tags WHERE category_id = c.id), \
               (SELECT count(*) FROM category_tag_groups WHERE category_id = c.id) \
             FROM categories c WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(conn)
        .await?;
        Ok(row.map(
            |(id, name, allow_global_tags, min, tag_count, tag_group_count)| TagCategory {
                id,
                name,
                allow_global_tags,
                minimum_required_tags: min.unwrap_or(0),
                tag_count,
                tag_group_count,
            },
        ))
    }

    /// `has_restricted_tags?`
    pub fn has_restricted_tags(&self) -> bool {
        self.tag_count > 0 || self.tag_group_count > 0
    }
}

/// A row of filter_allowed_tags.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AllowedTag {
    pub id: i32,
    pub name: String,
    pub slug: Option<String>,
    pub topic_count: i32,
    pub pm_topic_count: i32,
    pub description: Option<String>,
    pub tgm_id: Option<i32>,
    pub tag_group_id: Option<i32>,
    pub parent_tag_id: Option<i32>,
    pub one_per_topic: Option<bool>,
    pub target_tag_id: Option<i32>,
}

/// `filter_allowed_tags`'s options. `guardian: None` filters as for an
/// admin (the caller doesn't want guardian rules).
#[derive(Default)]
pub struct FilterOpts<'a> {
    pub guardian: Option<&'a Guardian>,
    pub term: Option<String>,
    pub term_starts_with: bool,
    pub limit: Option<i64>,
    pub category: Option<&'a TagCategory>,
    pub for_input: bool,
    pub for_topic: bool,
    /// `selected_tag_ids`, or `selected_tags` looked up by name.
    pub selected_tag_ids: Vec<i32>,
    pub only_tag_names: Option<Vec<String>>,
    pub exclude_synonyms: bool,
    pub exclude_has_synonyms: bool,
    pub order_search_results: bool,
    pub order_popularity: bool,
    pub order_recent_tag_ids: Vec<i32>,
    pub excluded_tag_names: Vec<String>,
    /// Every row, one per tag group a tag is in, as Rails returns them
    /// (filter_tags_violating_one_tag_from_group_per_topic reads each
    /// group); otherwise each tag once.
    pub all_rows: bool,
}

/// `with_context`'s required tag group: its name and min_count.
#[derive(Debug, Clone, PartialEq)]
pub struct RequiredTagGroup {
    pub name: String,
    pub min_count: i32,
}

/// `Tag::TOP_TAG_DESCRIPTION_LENGTH`: one more character than a tag list
/// shows, so it knows the description was cut.
pub const TOP_TAG_DESCRIPTION_LENGTH: usize = 201;

/// A row of `Tag.top_tags`' query (Discourse 6567a7cc13b): the tag, its
/// description cut to [`TOP_TAG_DESCRIPTION_LENGTH`] and its count in
/// the viewer's `topic_count_column`.
#[derive(sqlx::FromRow)]
pub struct TopTagRow {
    pub id: i32,
    pub name: String,
    pub slug: Option<String>,
    pub description: Option<String>,
    pub count: i32,
}

impl TopTagRow {
    /// `Tag.top_tag_row`: the description only when present.
    pub fn into_json(self) -> serde_json::Value {
        let slug = self
            .slug
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{}-tag", self.id));
        let mut out = serde_json::json!({
            "id": self.id,
            "name": self.name,
            "slug": slug,
            "count": self.count,
        });
        if let Some(d) = self.description.filter(|d| !crate::ruby::is_blank(d)) {
            out["description"] = d.into();
        }
        out
    }
}

/// `Tag.topic_count_column(guardian)`
pub fn topic_count_column(
    guardian: Option<&Guardian>,
    settings: &SiteSettings,
) -> Result<&'static str, AppError> {
    Ok(match guardian {
        Some(g) => g.tag_count_column(settings)?,
        None => {
            if settings
                .get("include_secure_categories_in_tag_counts")?
                .truthy()
            {
                "staff_topic_count"
            } else {
                "public_topic_count"
            }
        }
    })
}

fn int_list(ids: &[i32]) -> String {
    ids.iter().map(i32::to_string).collect::<Vec<_>>().join(",")
}

/// `category.category_required_tag_groups` (by their order): each group's
/// id, name and min_count.
async fn required_tag_groups(
    conn: &mut PgConnection,
    category_id: i32,
) -> Result<Vec<(i32, String, i32)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT tg.id, tg.name, crtg.min_count FROM category_required_tag_groups crtg \
         JOIN tag_groups tg ON tg.id = crtg.tag_group_id \
         WHERE crtg.category_id = $1 ORDER BY crtg.\"order\", crtg.id",
    )
    .bind(category_id)
    .fetch_all(conn)
    .await
}

/// `DiscourseTagging.filter_allowed_tags(guardian, opts)`, with its
/// context (the required tag group shown to the chooser).
pub async fn filter_allowed_tags(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    opts: &FilterOpts<'_>,
) -> Result<(Vec<AllowedTag>, Option<RequiredTagGroup>), AppError> {
    let category = opts.category;
    let category_has_tag_groups = category.is_some_and(|c| c.tag_group_count > 0);
    let category_has_restricted_tags =
        category_has_tag_groups || category.is_some_and(|c| c.tag_count > 0);
    let filter_for_non_admin = opts.guardian.is_some_and(|g| !g.is_admin());
    let selected = &opts.selected_tag_ids;
    let selected_sql = int_list(selected);

    let term = opts.term.as_deref().filter(|t| !t.trim().is_empty());
    if term.is_some() && settings.get("content_localization_enabled")?.truthy() {
        return Err(Unsupported("tag search over localized tags").into());
    }
    let name_match = if opts.term_starts_with {
        "starts_with(LOWER(t.name), LOWER($2))"
    } else {
        "position(LOWER($2) IN LOWER(t.name)) <> 0"
    };
    let and_name_like = if term.is_some() {
        format!("AND {name_match}")
    } else {
        String::new()
    };

    let mut sql = format!(
        "WITH tag_group_restrictions AS ( \
           SELECT t.id as tag_id, tgm.id as tgm_id, tg.id as tag_group_id, tg.parent_tag_id as parent_tag_id, \
             tg.one_per_topic as one_per_topic \
           FROM tags t \
           LEFT OUTER JOIN tag_group_memberships tgm ON tgm.tag_id = t.id {and_name_like} \
           LEFT OUTER JOIN tag_groups tg ON tg.id = tgm.tag_group_id \
         ), category_restrictions AS ( \
           SELECT t.id as tag_id, ct.id as ct_id, ct.category_id as category_id, NULL AS category_tag_group_id \
           FROM tags t \
           INNER JOIN category_tags ct ON t.id = ct.tag_id {and_name_like} \
           UNION \
           SELECT t.id as tag_id, ctg.id as ctg_id, ctg.category_id as category_id, ctg.tag_group_id AS category_tag_group_id \
           FROM tags t \
           INNER JOIN tag_group_memberships tgm ON tgm.tag_id = t.id {and_name_like} \
           INNER JOIN category_tag_groups ctg ON tgm.tag_group_id = ctg.tag_group_id \
         )"
    );
    let with_permitted = (opts.for_input || opts.for_topic) && filter_for_non_admin;
    if let (true, Some(g)) = (with_permitted, opts.guardian) {
        let groups = permitted_group_ids(g)
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        sql.push_str(&format!(
            ", permitted_tag_groups AS ( \
               SELECT tg.id as tag_group_id, tgp.group_id as group_id, tgp.permission_type as permission_type \
               FROM tags t \
               INNER JOIN tag_group_memberships tgm ON tgm.tag_id = t.id {and_name_like} \
               INNER JOIN tag_groups tg ON tg.id = tgm.tag_group_id \
               INNER JOIN tag_group_permissions tgp \
               ON tg.id = tgp.tag_group_id AND group_id IN ({groups}) \
               AND tgp.permission_type = {PERMISSION_FULL} \
             )"
        ));
    }

    let outer_join = category.is_none_or(|c| c.allow_global_tags || !category_has_restricted_tags);
    let count_column = topic_count_column(opts.guardian, settings)?;
    let recent = int_list(&opts.order_recent_tag_ids);
    let distinct = if !opts.order_recent_tag_ids.is_empty() {
        format!("DISTINCT ON (array_position(ARRAY[{recent}]::int[], t.id), {count_column}, name)")
    } else if opts.order_popularity {
        format!("DISTINCT ON ({count_column}, name)")
    } else if opts.order_search_results && term.is_some() {
        format!("DISTINCT ON (lower(name) = lower($2), {count_column}, name)")
    } else {
        String::new()
    };
    sql.push_str(&format!(
        " SELECT {distinct} t.id, t.name, t.slug, t.{count_column} AS topic_count, t.pm_topic_count, \
           t.description, tgr.tgm_id as tgm_id, tgr.tag_group_id as tag_group_id, \
           tgr.parent_tag_id as parent_tag_id, tgr.one_per_topic as one_per_topic, t.target_tag_id \
         FROM tags t \
         INNER JOIN tag_group_restrictions tgr ON tgr.tag_id = t.id \
         {} JOIN category_restrictions cr ON t.id = cr.tag_id \
           AND (tgr.tag_group_id = cr.category_tag_group_id OR cr.category_tag_group_id IS NULL)",
        if outer_join { "LEFT OUTER" } else { "INNER" }
    ));

    let mut wheres: Vec<String> = Vec::new();
    if !opts.for_topic && !selected.is_empty() {
        wheres.push(format!("id NOT IN ({selected_sql})"));
    }
    if opts.only_tag_names.is_some() {
        wheres.push("LOWER(name) IN (SELECT unnest($1::text[]))".to_string());
    }
    if opts.for_input {
        wheres.push(if selected.is_empty() {
            "tgm_id IS NULL OR parent_tag_id IS NULL".to_string()
        } else {
            format!("tgm_id IS NULL OR parent_tag_id IS NULL OR parent_tag_id IN ({selected_sql})")
        });
    }
    match category {
        Some(c) if category_has_restricted_tags => wheres.push(if c.allow_global_tags {
            format!("category_id = {} OR category_id IS NULL", c.id)
        } else {
            format!("category_id = {}", c.id)
        }),
        _ if category.is_some() || opts.for_input || opts.for_topic => {
            wheres.push("category_id IS NULL".to_string());
        }
        _ => {}
    }
    if with_permitted {
        wheres.push(
            "tag_group_id IS NULL OR tag_group_id IN (SELECT tag_group_id FROM permitted_tag_groups)"
                .to_string(),
        );
    }
    if term.is_some() {
        wheres.push(name_match.to_string());
    }

    // The required tag group a category asks the chooser to show first.
    let mut required_tag_ids: Option<Vec<i32>> = None;
    let mut required_group: Option<RequiredTagGroup> = None;
    if let Some(c) = category
        && opts.for_input
        && (filter_for_non_admin || term.is_none())
    {
        let groups = required_tag_groups(conn, c.id).await?;
        if let Some((group_id, name, min_count)) = groups.into_iter().next() {
            let group_tags: Vec<i32> = sqlx::query_scalar(
                "SELECT tag_id FROM tag_group_memberships WHERE tag_group_id = $1 ORDER BY ctid",
            )
            .bind(group_id)
            .fetch_all(&mut *conn)
            .await?;
            let chosen = group_tags.iter().filter(|id| selected.contains(id)).count();
            if (chosen as i32) < min_count
                && (filter_for_non_admin || group_tags.len() as i64 >= opts.limit.unwrap_or(0))
            {
                wheres.push(format!("id IN ({})", int_list(&group_tags)));
                let shown = match opts.guardian {
                    Some(g) if filter_for_non_admin => {
                        sqlx::query_scalar(&format!(
                            "SELECT EXISTS (SELECT 1 FROM tag_groups WHERE id = $1 AND {})",
                            crate::tags::visible_tag_groups_where(g, settings)?
                        ))
                        .bind(group_id)
                        .fetch_one(&mut *conn)
                        .await?
                    }
                    _ => true,
                };
                if shown {
                    required_group = Some(RequiredTagGroup { name, min_count });
                }
                required_tag_ids = Some(group_tags);
            }
        }
    }
    if let (true, Some(g)) = (filter_for_non_admin, opts.guardian) {
        wheres.push(format!(
            "t.id IN {}",
            crate::tags::visible_tag_ids_subquery(g, settings)?
        ));
    }
    if !selected.is_empty() && (opts.for_input || opts.for_topic) {
        let mut one_sql = format!(
            "SELECT DISTINCT(tg.id) FROM tag_groups tg \
             INNER JOIN tag_group_memberships tgm ON tg.id = tgm.tag_group_id AND tgm.tag_id IN ({selected_sql}) \
             WHERE tg.one_per_topic"
        );
        if let (true, Some(c)) = (category_has_tag_groups, category) {
            one_sql.push_str(&if c.allow_global_tags {
                format!(
                    " AND (tg.id IN (SELECT tag_group_id FROM category_tag_groups WHERE category_id = {0}) \
                     OR tg.id NOT IN (SELECT tag_group_id FROM category_tag_groups))",
                    c.id
                )
            } else {
                format!(
                    " AND tg.id IN (SELECT tag_group_id FROM category_tag_groups WHERE category_id = {})",
                    c.id
                )
            });
        }
        let one_ids: Vec<i32> = sqlx::query_scalar(&one_sql).fetch_all(&mut *conn).await?;
        if !one_ids.is_empty() {
            wheres.push(format!(
                "t.id NOT IN (SELECT DISTINCT tag_id FROM tag_group_restrictions WHERE tag_group_id IN ({})) \
                 OR id IN ({selected_sql})",
                int_list(&one_ids)
            ));
        }
    }
    if opts.exclude_synonyms {
        wheres.push("target_tag_id IS NULL".to_string());
    }
    if opts.exclude_has_synonyms {
        wheres.push(
            "id NOT IN (SELECT target_tag_id FROM tags WHERE target_tag_id IS NOT NULL)"
                .to_string(),
        );
    }
    if !opts.excluded_tag_names.is_empty() {
        wheres.push("name NOT IN (SELECT unnest($3::text[]))".to_string());
    }
    if !wheres.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(
            &wheres
                .iter()
                .map(|w| format!("({w})"))
                .collect::<Vec<_>>()
                .join(" AND "),
        );
    }
    if !opts.order_recent_tag_ids.is_empty() {
        sql.push_str(&format!(
            " ORDER BY array_position(ARRAY[{recent}]::int[], t.id) ASC NULLS LAST, {count_column} DESC, name"
        ));
    } else if opts.order_popularity {
        sql.push_str(&format!(" ORDER BY {count_column} DESC, name"));
    } else if opts.order_search_results && term.is_some() {
        sql.push_str(&format!(
            " ORDER BY lower(name) = lower($2) DESC, {count_column} DESC, name"
        ));
    }
    if let Some(limit) = opts.limit {
        let limit = match (&required_tag_ids, term) {
            (Some(ids), None) => ids.len() as i64,
            _ => limit,
        };
        sql.push_str(&format!(" LIMIT {limit}"));
    }
    let only: Vec<String> = opts
        .only_tag_names
        .iter()
        .flatten()
        .map(|n| n.to_lowercase())
        .collect();
    let rows: Vec<AllowedTag> = sqlx::query_as(&sql)
        .bind(&only)
        .bind(term.unwrap_or(""))
        .bind(&opts.excluded_tag_names)
        .fetch_all(&mut *conn)
        .await?;
    let mut seen: Vec<i32> = Vec::new();
    let rows = rows
        .into_iter()
        .filter(|r| {
            if opts.all_rows {
                return true;
            }
            if seen.contains(&r.id) {
                false
            } else {
                seen.push(r.id);
                true
            }
        })
        .collect();
    Ok((rows, required_group))
}

/// A tag as tagging holds it: its id (None for a tag Tag.create failed to
/// save) and name.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldTag {
    pub id: Option<i32>,
    pub name: String,
}

/// `filter_tags_violating_one_tag_from_group_per_topic`: the one per
/// topic groups with more than one of the tags, each with its tags by
/// name.
async fn tags_violating_one_per_topic(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    guardian: Option<&Guardian>,
    category: Option<&TagCategory>,
    names: &[String],
) -> Result<Vec<Vec<AllowedTag>>, AppError> {
    if names.len() < 2 {
        return Ok(Vec::new());
    }
    let (allowed, _) = filter_allowed_tags(
        conn,
        settings,
        &FilterOpts {
            guardian,
            category,
            only_tag_names: Some(names.to_vec()),
            for_topic: true,
            order_search_results: true,
            all_rows: true,
            ..Default::default()
        },
    )
    .await?;
    if allowed.len() < 2 {
        return Ok(Vec::new());
    }
    let mut sorted = allowed;
    sorted.sort_by(|a, b| {
        (a.tag_group_id.unwrap_or(-1), &a.name).cmp(&(b.tag_group_id.unwrap_or(-1), &b.name))
    });
    let mut groups: Vec<(Option<i32>, Vec<AllowedTag>)> = Vec::new();
    for tag in sorted {
        if tag.one_per_topic != Some(true) {
            continue;
        }
        match groups.iter_mut().find(|(g, _)| *g == tag.tag_group_id) {
            Some((_, list)) => list.push(tag),
            None => groups.push((tag.tag_group_id, vec![tag])),
        }
    }
    Ok(groups
        .into_iter()
        .filter(|(_, tags)| tags.len() > 1)
        .map(|(_, tags)| tags)
        .collect())
}

/// `validate_one_tag_from_group_per_topic(guardian, model, category, tags,
/// viewer:)`: the conflicts' names redacted for the viewer (87173b82dd7).
#[allow(clippy::too_many_arguments)]
async fn validate_one_tag_from_group_per_topic(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: Option<&Guardian>,
    viewer: Option<&Guardian>,
    category: Option<&TagCategory>,
    names: &[String],
    errors: &mut Vec<String>,
) -> Result<bool, AppError> {
    let groups = tags_violating_one_per_topic(conn, settings, guardian, category, names).await?;
    if groups.is_empty() || guardian.is_some_and(Guardian::is_admin) {
        return Ok(true);
    }
    for tags in groups {
        let names: Vec<String> = tags.iter().map(|t| t.name.clone()).collect();
        errors
            .push(limited_to_one_tag_from_group_error(conn, settings, i18n, viewer, &names).await?);
    }
    Ok(false)
}

/// `validate_min_required_tags_for_category`
fn validate_min_required_tags(
    i18n: &I18n,
    guardian: &Guardian,
    category: Option<&TagCategory>,
    count: usize,
    errors: &mut Vec<String>,
) -> bool {
    match category {
        Some(c)
            if !guardian.is_admin()
                && c.minimum_required_tags > 0
                && (count as i32) < c.minimum_required_tags =>
        {
            errors.push(
                i18n.t_count(
                    "tags.minimum_required_tags",
                    i64::from(c.minimum_required_tags),
                    &[],
                )
                .unwrap_or_default(),
            );
            false
        }
        _ => true,
    }
}

/// `validate_required_tags_from_group`: each of the category's required
/// groups must have min_count of the (saved) tags; the message names the
/// group's tags the guardian sees, or none (87173b82dd7).
async fn validate_required_tags_from_group(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    category: Option<&TagCategory>,
    tags: &[HeldTag],
    errors: &mut Vec<String>,
) -> Result<bool, AppError> {
    let Some(category) = category else {
        return Ok(true);
    };
    if guardian.is_admin() {
        return Ok(true);
    }
    let ids: Vec<i32> = tags.iter().filter_map(|t| t.id).collect();
    let mut success = true;
    for (group_id, name, min_count) in required_tag_groups(conn, category.id).await? {
        let in_group: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tag_group_memberships WHERE tag_group_id = $1 AND tag_id = ANY($2)",
        )
        .bind(group_id)
        .bind(&ids)
        .fetch_one(&mut *conn)
        .await?;
        if (tags.len() as i64) < i64::from(min_count) || in_group < i64::from(min_count) {
            success = false;
            let visible = crate::tags::visible_tags_where(guardian, settings)?;
            let names: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT tags.name FROM tags JOIN tag_group_memberships tgm ON tgm.tag_id = tags.id \
                 WHERE tgm.tag_group_id = $1 AND {visible} ORDER BY tags.id"
            ))
            .bind(group_id)
            .fetch_all(&mut *conn)
            .await?;
            let message = if names.is_empty() {
                i18n.t_count(
                    "tags.required_tags_from_group_without_names",
                    i64::from(min_count),
                    &[("tag_group_name", &name)],
                )
            } else {
                i18n.t_count(
                    "tags.required_tags_from_group",
                    i64::from(min_count),
                    &[("tag_group_name", &name), ("tags", &names.join(", "))],
                )
            };
            errors.push(message.unwrap_or_default());
        }
    }
    Ok(success)
}

/// `restricted_category_ids_by_tag_name`: the categories each named tag is
/// restricted to (through its tag groups, then directly), by name.
async fn restricted_category_ids_by_tag_name(
    conn: &mut PgConnection,
    names: &[String],
) -> Result<Vec<(String, Vec<i32>)>, sqlx::Error> {
    let mut out: Vec<(String, Vec<i32>)> = Vec::new();
    if names.is_empty() {
        return Ok(out);
    }
    let via_groups: Vec<(String, i32)> = sqlx::query_as(
        "SELECT tags.name, categories.id FROM tags \
         JOIN tag_group_memberships tgm ON tgm.tag_id = tags.id \
         JOIN tag_groups tg ON tg.id = tgm.tag_group_id \
         JOIN category_tag_groups ctg ON ctg.tag_group_id = tg.id \
         JOIN categories ON categories.id = ctg.category_id \
         WHERE tags.name = ANY($1) ORDER BY tgm.ctid, ctg.ctid",
    )
    .bind(names)
    .fetch_all(&mut *conn)
    .await?;
    let direct: Vec<(String, i32)> = sqlx::query_as(
        "SELECT tags.name, categories.id FROM tags \
         JOIN category_tags ct ON ct.tag_id = tags.id \
         JOIN categories ON categories.id = ct.category_id \
         WHERE tags.name = ANY($1) ORDER BY ct.ctid",
    )
    .bind(names)
    .fetch_all(&mut *conn)
    .await?;
    for (name, category_id) in via_groups.into_iter().chain(direct) {
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, ids)) => {
                if !ids.contains(&category_id) {
                    ids.push(category_id);
                }
            }
            None => out.push((name, vec![category_id])),
        }
    }
    Ok(out)
}

/// `tag_names_not_allowed_in_category`
pub(crate) async fn tag_names_not_allowed_in_category(
    conn: &mut PgConnection,
    category: Option<&TagCategory>,
    names: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    let Some(category) = category else {
        return Ok(Vec::new());
    };
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let restricted = restricted_category_ids_by_tag_name(conn, names).await?;
    Ok(names
        .iter()
        .filter(|n| {
            restricted
                .iter()
                .any(|(r, ids)| r == *n && !ids.contains(&category.id))
        })
        .cloned()
        .collect())
}

/// `validate_category_restricted_tags`: a generic message when a tag in
/// question is one the guardian can't see (87173b82dd7).
async fn validate_category_restricted_tags(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    category: Option<&TagCategory>,
    names: &[String],
    errors: &mut Vec<String>,
) -> Result<bool, AppError> {
    let Some(category) = category else {
        return Ok(true);
    };
    if names.is_empty() {
        return Ok(true);
    }
    let restricted = restricted_category_ids_by_tag_name(conn, names).await?;
    let mut unallowed: Vec<&str> = restricted
        .iter()
        .filter(|(_, ids)| !ids.contains(&category.id))
        .map(|(n, _)| n.as_str())
        .collect();
    if !unallowed.is_empty() {
        if guardian.is_admin() {
            return Ok(true);
        }
        let count = unallowed.len() as i64;
        let names: Vec<String> = unallowed.iter().map(|n| n.to_string()).collect();
        let message = if invisible_tag_names(conn, settings, Some(guardian), &names)
            .await?
            .is_empty()
        {
            unallowed.sort();
            i18n.t_count(
                "tags.forbidden.restricted_tags_cannot_be_used_in_category",
                count,
                &[
                    ("tags", &unallowed.join(", ")),
                    ("category", &category.name),
                ],
            )
            .unwrap_or_default()
        } else {
            i18n.t("category.errors.disallowed_tags_generic")
                .unwrap_or_default()
                .to_string()
        };
        errors.push(message);
        return Ok(false);
    }
    if !category.allow_global_tags && category.has_restricted_tags() {
        let keys: Vec<String> = restricted.iter().map(|(n, _)| n.clone()).collect();
        let mut unrestricted = minus(names, &keys);
        if !unrestricted.is_empty() {
            if guardian.is_admin() {
                return Ok(true);
            }
            let count = unrestricted.len() as i64;
            let message = if invisible_tag_names(conn, settings, Some(guardian), &unrestricted)
                .await?
                .is_empty()
            {
                unrestricted.sort();
                i18n.t_count(
                    "tags.forbidden.category_does_not_allow_tags",
                    count,
                    &[
                        ("tags", &unrestricted.join(", ")),
                        ("category", &category.name),
                    ],
                )
                .unwrap_or_default()
            } else {
                i18n.t("category.errors.disallowed_tags_generic")
                    .unwrap_or_default()
                    .to_string()
            };
            errors.push(message);
            return Ok(false);
        }
    }
    Ok(true)
}

/// `Tag.where(name: names)` (exact names), in the table's order.
async fn tags_named_exactly(
    conn: &mut PgConnection,
    names: &[String],
) -> Result<Vec<HeldTag>, sqlx::Error> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, name FROM tags WHERE name = ANY($1) ORDER BY ctid")
            .bind(names)
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| HeldTag { id: Some(id), name })
        .collect())
}

/// `DiscourseTagging.validate_category_tags` (TopicCreator#valid?, with
/// a category and a guardian that may tag the topic): the errors, empty
/// when the tags are fine. Stops at the first failing check.
pub async fn validate_category_tags(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    category: &TagCategory,
    names: &[String],
) -> Result<Vec<String>, AppError> {
    let existing = tags_named_exactly(conn, names).await?;
    let can_create = guardian.can_create_tag(settings)?;
    let valid_names: Vec<String> = if can_create {
        names.to_vec()
    } else {
        existing.iter().map(|t| t.name.clone()).collect()
    };
    let mut errors = Vec::new();
    let category = Some(category);
    if !validate_min_required_tags(i18n, guardian, category, valid_names.len(), &mut errors) {
        return Ok(errors);
    }
    if !validate_required_tags_from_group(
        conn,
        settings,
        i18n,
        guardian,
        category,
        &existing,
        &mut errors,
    )
    .await?
    {
        return Ok(errors);
    }
    if !validate_category_restricted_tags(
        conn,
        settings,
        i18n,
        guardian,
        category,
        &valid_names,
        &mut errors,
    )
    .await?
    {
        return Ok(errors);
    }
    validate_one_tag_from_group_per_topic(
        conn,
        settings,
        i18n,
        Some(guardian),
        Some(guardian),
        category,
        &valid_names,
        &mut errors,
    )
    .await?;
    Ok(errors)
}

/// A tag Tag.create saved, with its tag_created payload (TagSerializer of
/// the new row, counts and all at zero), for the web hooks after commit.
#[derive(Debug, Clone)]
pub struct CreatedTag {
    pub id: i32,
    pub payload: Option<String>,
}

/// `Tag.create(name:)`: None when its validations refuse it (a blank or
/// reserved name, or a name another tag has); else the row, its slug
/// (ensure_slug) and search data, and its tag_created payload when a web
/// hook listens.
pub async fn create_tag(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    name: &str,
) -> Result<Option<CreatedTag>, AppError> {
    create_tag_with(conn, settings, name, None).await
}

/// `create_tag` with a description, valid already, and what cooks it.
pub async fn create_tag_with(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    name: &str,
    described: Option<(&crate::pretty_text::Host, &str)>,
) -> Result<Option<CreatedTag>, AppError> {
    if name.trim().is_empty() || RESERVED_TAGS.contains(&name.trim().to_lowercase().as_str()) {
        return Ok(None);
    }
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE lower(name) = lower($1))")
            .bind(name)
            .fetch_one(&mut *conn)
            .await?;
    if taken {
        return Ok(None);
    }
    // ensure_slug: Slug.for(name, ""), none when another tag has it.
    let slug = crate::posting::text::slug_with_default(name, "en", "")?;
    let slug_taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE lower(slug) = lower($1))")
            .bind(&slug)
            .fetch_one(&mut *conn)
            .await?;
    let slug = if slug.is_empty() || slug_taken {
        String::new()
    } else {
        slug
    };
    let cooked = match described {
        Some((host, d)) => Some(crate::pretty_text::cook_without_onebox(host, d).await?),
        None => None,
    };
    let id: i32 = sqlx::query_scalar(
        "INSERT INTO tags (name, slug, description, description_cooked, description_cooked_version, \
                           created_at, updated_at) \
         VALUES ($1, $2, $3, $4, CASE WHEN $3 IS NOT NULL THEN 1 END, \
                 clock_timestamp(), clock_timestamp()) RETURNING id",
    )
    .bind(name)
    .bind(&slug)
    .bind(described.map(|(_, description)| description))
    .bind(&cooked)
    .fetch_one(&mut *conn)
    .await?;
    crate::posting::search_index::index_tag(conn, settings, id, &name.to_lowercase()).await?;
    let payload = if crate::web_hooks::active(conn, "tag_created").await? {
        let tag = crate::tags::Tag::find(conn, id)
            .await?
            .ok_or(Unsupported("a tag that vanished"))?;
        let guardian = crate::web_hooks::system_guardian(conn).await?;
        let serialized = tag.serialize(conn, &guardian, settings).await?;
        Some(crate::web_hooks::to_json(&serialized))
    } else {
        None
    };
    Ok(Some(CreatedTag { id, payload }))
}

/// Why Tag's validations refuse a name, as `errors.full_messages`:
/// presence, uniqueness (ignoring case), then the reserved names.
pub async fn tag_name_errors(
    conn: &mut PgConnection,
    i18n: &I18n,
    name: &str,
) -> Result<Vec<String>, sqlx::Error> {
    let message = |key: &str| {
        format!(
            "Name {}",
            i18n.t(&format!("activerecord.errors.messages.{key}"))
                .or_else(|| i18n.t(&format!("errors.messages.{key}")))
                .unwrap_or(key)
        )
    };
    let mut errors = Vec::new();
    if name.trim().is_empty() {
        errors.push(message("blank"));
        return Ok(errors);
    }
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE lower(name) = lower($1))")
            .bind(name)
            .fetch_one(conn)
            .await?;
    if taken {
        errors.push(message("taken"));
    }
    if RESERVED_TAGS.contains(&name.trim().to_lowercase().as_str()) {
        errors.push(message("invalid"));
    }
    Ok(errors)
}

/// `DiscourseTagging.find_or_create_tags!(names, guardian)`: the tags for
/// the names tags_for_saving keeps, the missing ones created
/// (`Tag.create!`, its tag_created web hooks at once), by `where_name`;
/// Err with the errors of the first tag Tag.create! refuses.
pub async fn find_or_create_tags(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    names: &[String],
) -> Result<Result<Vec<(i32, String)>, Vec<String>>, AppError> {
    let tag_names = tags_for_saving(conn, settings, guardian, names, false).await?;
    if tag_names.is_empty() {
        return Ok(Ok(Vec::new()));
    }
    let lower: Vec<String> = tag_names.iter().map(|n| n.to_lowercase()).collect();
    let existing: Vec<String> =
        sqlx::query_scalar("SELECT name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
            .bind(&lower)
            .fetch_all(&mut *conn)
            .await?;
    for name in minus(&tag_names, &existing) {
        match create_tag(conn, settings, &name).await? {
            Some(tag) => enqueue_tag_created(conn, std::slice::from_ref(&tag)).await?,
            None => return Ok(Err(tag_name_errors(conn, i18n, &name).await?)),
        }
    }
    Ok(Ok(sqlx::query_as(
        "SELECT id, name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid",
    )
    .bind(&lower)
    .fetch_all(&mut *conn)
    .await?))
}

/// `trigger_tag_created_event` after commit: the tag_created web hooks.
pub async fn enqueue_tag_created(
    conn: &mut PgConnection,
    created: &[CreatedTag],
) -> Result<(), AppError> {
    for tag in created {
        if let Some(payload) = &tag.payload {
            let mut opts = Map::new();
            opts.insert("id".into(), json!(tag.id));
            opts.insert("payload".into(), json!(payload));
            crate::web_hooks::enqueue_hooks(conn, "tag", "tag_created", opts).await?;
        }
    }
    Ok(())
}

/// The topic being tagged: a saved one (`id`) or one TopicCreator is
/// about to save, with the category it was given (`topic.category` before
/// the save fills in uncategorized).
#[derive(Debug, Clone)]
pub struct TaggedTopic {
    pub id: Option<i32>,
    pub private_message: bool,
    pub category_id: Option<i32>,
}

/// What tagging a topic settled on: its tags in order, and the tags it
/// created on the way.
#[derive(Debug, Clone, Default)]
pub struct Tagging {
    pub tags: Vec<HeldTag>,
    pub created: Vec<CreatedTag>,
    /// The names before and after (topic_tags_changed's payload).
    pub old_tag_names: Vec<String>,
}

impl Tagging {
    /// A tag Tag.create couldn't save: the topic's save fails with "Tags
    /// is invalid" (its autosaved association).
    pub fn has_invalid_tag(&self) -> bool {
        self.tags.iter().any(|t| t.id.is_none())
    }

    pub fn tag_ids(&self) -> Vec<i32> {
        self.tags.iter().filter_map(|t| t.id).collect()
    }
}

/// Why tagging stopped: the topic's errors, and the tags it had created
/// by then (saved, their web hooks still due).
#[derive(Debug, Clone, Default)]
pub struct Rejected {
    pub errors: Vec<String>,
    pub created: Vec<CreatedTag>,
}

impl Rejected {
    fn new(errors: Vec<String>) -> Self {
        Rejected {
            errors,
            created: Vec::new(),
        }
    }
}

/// `"Tags is invalid"`: the topic's error for an unsaved tag.
pub fn invalid_tags_message(i18n: &I18n) -> String {
    format!(
        "Tags {}",
        i18n.t("activerecord.errors.messages.invalid")
            .or_else(|| i18n.t("errors.messages.invalid"))
            .unwrap_or("is invalid")
    )
}

/// The topic's current tag names, by its topic tags.
async fn current_tag_names(
    conn: &mut PgConnection,
    topic_id: Option<i32>,
) -> Result<Vec<String>, sqlx::Error> {
    let Some(id) = topic_id else {
        return Ok(Vec::new());
    };
    sqlx::query_scalar(
        "SELECT tags.name FROM topic_tags JOIN tags ON tags.id = topic_tags.tag_id \
         WHERE topic_tags.topic_id = $1 ORDER BY topic_tags.id",
    )
    .bind(id)
    .fetch_all(conn)
    .await
}

/// What `DiscourseTagging::TagSelection` is given as `tags:`.
pub enum SelectionInput<'a> {
    /// Names (`tag_topic_by_names`).
    Names(&'a [String]),
    /// The `tags` param: names, or tag objects by id or (new) by name.
    Param(&'a TagsParam),
}

/// `DiscourseTagging::TagSelection.new(topic:, guardian:, tags:,
/// category:, append:, current_tag_names:)`
pub struct SelectionArgs<'a> {
    pub topic: &'a TaggedTopic,
    /// `category:` when it isn't the topic's own (the topic moving there);
    /// `Some(None)` for no category.
    pub category_id: Option<Option<i32>>,
    pub input: SelectionInput<'a>,
    pub append: bool,
    /// `current_tag_names:` in place of the topic's tags.
    pub current_tag_names: Option<Vec<String>>,
}

/// A TagSelection worked out: the topic's errors from `valid?` (empty when
/// valid) and the tags it resolves to (a tag to create has no id).
#[derive(Debug, Clone, Default)]
pub struct Selection {
    pub errors: Vec<String>,
    pub resolved: Vec<HeldTag>,
    pub current_names: Vec<String>,
}

impl Selection {
    pub fn valid(&self) -> bool {
        self.errors.is_empty()
    }

    /// `resolved_tags.map(&:name)`
    pub fn resolved_names(&self) -> Vec<String> {
        self.resolved.iter().map(|t| t.name.clone()).collect()
    }
}

/// `DiscourseTagging.missing_tag_parents(tag_ids, category:)`: for each
/// tag in a group with a parent tag (the category's groups, or the global
/// ones), the parents it wants, unless one of them is among the tags.
async fn missing_tag_parents(
    conn: &mut PgConnection,
    tag_ids: &[i32],
    category: Option<&TagCategory>,
) -> Result<Vec<(i32, Vec<i32>)>, AppError> {
    if tag_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = "SELECT tgm.tag_id, tg.parent_tag_id FROM tag_groups tg \
         INNER JOIN tag_group_memberships tgm ON tgm.tag_group_id = tg.id \
         WHERE tg.parent_tag_id IS NOT NULL AND tgm.tag_id = ANY($1)"
        .to_string();
    if let Some(c) = category {
        sql.push_str(&if c.has_restricted_tags() {
            if c.allow_global_tags {
                format!(
                    " AND (tg.id NOT IN (SELECT tag_group_id FROM category_tag_groups) \
                     OR tg.id IN (SELECT tag_group_id FROM category_tag_groups WHERE category_id = {}))",
                    c.id
                )
            } else {
                format!(
                    " AND tg.id IN (SELECT tag_group_id FROM category_tag_groups WHERE category_id = {})",
                    c.id
                )
            }
        } else {
            " AND tg.id NOT IN (SELECT tag_group_id FROM category_tag_groups)".to_string()
        });
    }
    sql.push_str(" ORDER BY tgm.ctid");
    let rows: Vec<(i32, i32)> = sqlx::query_as(&sql)
        .bind(tag_ids)
        .fetch_all(&mut *conn)
        .await?;
    let mut parents: Vec<(i32, Vec<i32>)> = Vec::new();
    for (tag_id, parent_id) in rows {
        match parents.iter_mut().find(|(t, _)| *t == tag_id) {
            Some((_, list)) => list.push(parent_id),
            None => parents.push((tag_id, vec![parent_id])),
        }
    }
    parents.retain(|(_, list)| !list.iter().any(|p| tag_ids.contains(p)));
    Ok(parents)
}

/// Whether `Tag.new(name:).valid?`: a name, not reserved, no tag's
/// (ignoring case).
async fn new_tag_valid(conn: &mut PgConnection, name: &str) -> Result<bool, sqlx::Error> {
    if name.trim().is_empty() || RESERVED_TAGS.contains(&name.trim().to_lowercase().as_str()) {
        return Ok(false);
    }
    let taken: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tags WHERE lower(name) = lower($1))")
            .bind(name)
            .fetch_one(conn)
            .await?;
    Ok(!taken)
}

/// `Tag.where(id: ids)` as held tags, in the table's order.
async fn held_tags_by_id(
    conn: &mut PgConnection,
    ids: &[i32],
) -> Result<Vec<HeldTag>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, name FROM tags WHERE id = ANY($1) ORDER BY ctid")
            .bind(ids)
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name)| HeldTag { id: Some(id), name })
        .collect())
}

/// `TagSelection#valid?` with `resolved_tags`: permitted?,
/// allowed_in_category?, valid_parent_tags?, valid_groups?,
/// meets_requirements? and valid_selection?, the first that fails giving
/// the errors. Nothing is written.
pub async fn select(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    args: SelectionArgs<'_>,
) -> Result<Selection, AppError> {
    let topic = args.topic;
    let category_id = args.category_id.unwrap_or(topic.category_id);
    let moving = category_id != topic.category_id;
    let category = match category_id {
        Some(id) => TagCategory::load(conn, id).await?,
        None => None,
    };
    let category = category.as_ref();
    let current = match args.current_tag_names {
        Some(names) => names,
        None => current_tag_names(conn, topic.id).await?,
    };
    let rejected = |errors: Vec<String>, current: Vec<String>| Selection {
        errors,
        resolved: Vec::new(),
        current_names: current,
    };

    // input_names: ids resolve only to tags the guardian sees.
    let (input_names, unresolved) = match args.input {
        SelectionInput::Names(names) => (names.to_vec(), 0),
        SelectionInput::Param(TagsParam::Names(names)) => (names.clone(), 0),
        SelectionInput::Param(TagsParam::Objects(objects)) => {
            let mut names = Vec::new();
            let mut ids = Vec::new();
            for t in objects {
                if let Some(id) = t.strict_id {
                    ids.push(id);
                } else if t.id_blank
                    && let Some(name) = t.name.as_ref().filter(|n| !crate::ruby::is_blank(n))
                {
                    names.push(name.clone());
                }
            }
            if ids.is_empty() {
                (names, 0)
            } else {
                let visible = names_of_visible_ids(conn, settings, guardian, &ids).await?;
                let mut unique = ids.clone();
                unique.sort_unstable();
                unique.dedup();
                let unresolved = unique.len().saturating_sub(visible.len());
                names.extend(visible);
                (names, unresolved)
            }
        }
    };

    // submitted_tag_names: saved (new ones cleaned), the proposed ones the
    // topic already has kept, synonyms the guardian sees as their target.
    let mut names = tags_for_saving(conn, settings, guardian, &input_names, false).await?;
    let proposed: Vec<String> = input_names
        .iter()
        .filter(|n| current.contains(n))
        .cloned()
        .collect();
    names.extend(minus(&proposed, &names));
    let synonyms: Vec<(String, String)> = if names.is_empty() {
        Vec::new()
    } else {
        let visible = crate::tags::visible_tags_where(guardian, settings)?;
        sqlx::query_as(&format!(
            "SELECT tags.name, target.name FROM tags JOIN tags target ON target.id = tags.target_tag_id \
             WHERE lower(tags.name) = ANY($1) AND {visible} ORDER BY tags.ctid"
        ))
        .bind(names.iter().map(|n| n.to_lowercase()).collect::<Vec<_>>())
        .fetch_all(&mut *conn)
        .await?
    };
    let submitted = uniq(
        names
            .into_iter()
            .map(|name| {
                synonyms
                    .iter()
                    .find(|(s, _)| *s == name)
                    .map(|(_, target)| target.clone())
                    .unwrap_or(name)
            })
            .collect(),
    );

    // permitted?
    if !can_tag(guardian, settings, topic.private_message)? {
        let message = i18n.t("tags.user_not_permitted").unwrap_or_default();
        return Ok(rejected(vec![message.to_string()], current));
    }
    let added = minus(&submitted, &current);
    let unusable = unresolved
        + invisible_tag_names(conn, settings, Some(guardian), &added)
            .await?
            .len();
    if unusable > 0 {
        let message = i18n
            .t_count("tags.forbidden.invalid", unusable as i64, &[])
            .unwrap_or_default();
        return Ok(rejected(vec![message], current));
    }
    let mut readonly = readonly_tag_names(conn, Some(guardian)).await?;
    if !readonly.is_empty() {
        readonly = minus(&readonly, &permitted_tag_names(conn, guardian).await?);
    }
    let disallowed = intersect(&added, &readonly);
    if !disallowed.is_empty() {
        let message = i18n
            .t_with(
                "tags.restricted_tag_disallowed",
                &[("tag", &disallowed.join(" "))],
            )
            .unwrap_or_default();
        return Ok(rejected(vec![message], current));
    }
    // selected_names: the hidden tags the topic has stay (all of them when
    // appending).
    let kept = if args.append {
        current.clone()
    } else {
        invisible_tag_names(conn, settings, Some(guardian), &current).await?
    };
    let mut selected = submitted.clone();
    selected.extend(kept);
    let selected = uniq(selected);
    let removed = intersect(&minus(&current, &selected), &readonly);
    if !removed.is_empty() {
        let message = i18n
            .t_with(
                "tags.restricted_tag_remove_disallowed",
                &[("tag", &removed.join(" "))],
            )
            .unwrap_or_default();
        return Ok(rejected(vec![message], current));
    }

    // allowed_in_category?: a moving topic's tags in the new category.
    let mut errors = Vec::new();
    if moving
        && !validate_category_restricted_tags(
            conn,
            settings,
            i18n,
            guardian,
            category,
            &submitted,
            &mut errors,
        )
        .await?
    {
        return Ok(rejected(errors, current));
    }

    // existing_tags: those the category allows (guardian nil: the checks
    // above were the editor's), and the topic's own.
    let existing: Vec<HeldTag> = if selected.is_empty() {
        Vec::new()
    } else {
        let lower: Vec<String> = selected.iter().map(|n| n.to_lowercase()).collect();
        let selected_ids: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
                .bind(&lower)
                .fetch_all(&mut *conn)
                .await?;
        let (allowed, _) = filter_allowed_tags(
            conn,
            settings,
            &FilterOpts {
                guardian: None,
                for_topic: true,
                category,
                selected_tag_ids: selected_ids,
                only_tag_names: Some(selected.clone()),
                ..Default::default()
            },
        )
        .await?;
        let allowed_ids: Vec<i32> = allowed.iter().map(|t| t.id).collect();
        let own = intersect(&current, &selected);
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT id, name FROM tags WHERE id = ANY($1) OR name = ANY($2) ORDER BY ctid",
        )
        .bind(&allowed_ids)
        .bind(&own)
        .fetch_all(&mut *conn)
        .await?;
        rows.into_iter()
            .map(|(id, name)| HeldTag { id: Some(id), name })
            .collect()
    };

    // new_tags: the selected names no tag has, unless the category takes
    // only its own tags.
    let new_names: Vec<String> = if existing.len() == selected.len()
        || category.is_some_and(|c| !c.allow_global_tags && c.has_restricted_tags())
    {
        Vec::new()
    } else {
        let lower: Vec<String> = selected.iter().map(|n| n.to_lowercase()).collect();
        let stored: Vec<String> =
            sqlx::query_scalar("SELECT name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
                .bind(&lower)
                .fetch_all(&mut *conn)
                .await?;
        minus(&selected, &stored)
    };

    // parents_by_child, and the parents the editor may add.
    let existing_ids: Vec<i32> = existing.iter().filter_map(|t| t.id).collect();
    let parents_by_child = missing_tag_parents(conn, &existing_ids, category).await?;
    let mut parent_ids: Vec<i32> = Vec::new();
    for (_, parents) in &parents_by_child {
        for p in parents {
            if !parent_ids.contains(p) {
                parent_ids.push(*p);
            }
        }
    }
    let allowed_parent_ids: Vec<i32> = if parent_ids.is_empty() {
        Vec::new()
    } else if guardian.is_admin() {
        held_tags_by_id(conn, &parent_ids)
            .await?
            .iter()
            .filter_map(|t| t.id)
            .collect()
    } else {
        let candidates = held_tags_by_id(conn, &parent_ids).await?;
        let visible = crate::tags::visible_tags_where(guardian, settings)?;
        let visible_ids: Vec<i32> = sqlx::query_scalar(&format!(
            "SELECT id FROM tags WHERE id = ANY($1) AND {visible}"
        ))
        .bind(&parent_ids)
        .fetch_all(&mut *conn)
        .await?;
        let candidate_names: Vec<String> = candidates.iter().map(|t| t.name.clone()).collect();
        let restricted_to = restricted_category_ids_by_tag_name(conn, &candidate_names).await?;
        let mut allowed: Vec<i32> = candidates
            .iter()
            .filter(|t| current.contains(&t.name))
            .filter_map(|t| t.id)
            .collect();
        for tag in &candidates {
            let Some(id) = tag.id else { continue };
            if !visible_ids.contains(&id) || readonly.contains(&tag.name) {
                continue;
            }
            if let Some((_, cats)) = restricted_to.iter().find(|(n, _)| *n == tag.name)
                && category.is_none_or(|c| !cats.contains(&c.id))
            {
                continue;
            }
            if !allowed.contains(&id) {
                allowed.push(id);
            }
        }
        allowed
    };
    let missing_parent_ids: Vec<i32> = parent_ids
        .iter()
        .filter(|p| allowed_parent_ids.contains(p))
        .copied()
        .collect();
    let missing_parents = held_tags_by_id(conn, &missing_parent_ids).await?;
    let mut resolved = existing.clone();
    resolved.extend(new_names.iter().map(|name| HeldTag {
        id: None,
        name: name.clone(),
    }));
    resolved.extend(missing_parents);

    // valid_parent_tags?: a tag whose parent the editor may not add.
    if !parents_by_child.is_empty() {
        let mut blocked: Vec<String> = Vec::new();
        for (child_id, parents) in &parents_by_child {
            let Some(tag) = existing.iter().find(|t| t.id == Some(*child_id)) else {
                continue;
            };
            if !moving && current.contains(&tag.name) {
                continue;
            }
            if !parents.iter().any(|p| allowed_parent_ids.contains(p)) {
                blocked.push(tag.name.clone());
            }
        }
        if !blocked.is_empty() {
            let visible = crate::tags::visible_tags_where(guardian, settings)?;
            let visible_blocked: i64 = sqlx::query_scalar(&format!(
                "SELECT count(*) FROM tags WHERE name = ANY($1) AND {visible}"
            ))
            .bind(&blocked)
            .fetch_one(&mut *conn)
            .await?;
            let message = if visible_blocked as usize == blocked.len() {
                i18n.t_with(
                    "tags.restricted_tag_disallowed",
                    &[("tag", &blocked.join(" "))],
                )
            } else {
                i18n.t_count("tags.forbidden.invalid", blocked.len() as i64, &[])
            };
            return Ok(rejected(vec![message.unwrap_or_default()], current));
        }
    }

    // valid_groups?: one tag per one-per-topic group, naming the child an
    // implicit parent came in for.
    let resolved_names: Vec<String> = resolved.iter().map(|t| t.name.clone()).collect();
    let conflicts =
        tags_violating_one_per_topic(conn, settings, None, category, &resolved_names).await?;
    if !conflicts.is_empty() {
        let mut children: Vec<(i32, String)> = Vec::new();
        for (child_id, parents) in &parents_by_child {
            let Some(child) = existing.iter().find(|t| t.id == Some(*child_id)) else {
                continue;
            };
            for parent_id in parents {
                match children.iter_mut().find(|(p, _)| p == parent_id) {
                    Some((_, name)) => *name = child.name.clone(),
                    None => children.push((*parent_id, child.name.clone())),
                }
            }
        }
        for group in conflicts {
            let names: Vec<String> = group
                .iter()
                .map(|t| {
                    children
                        .iter()
                        .find(|(p, _)| *p == t.id)
                        .map(|(_, c)| c.clone())
                        .unwrap_or_else(|| t.name.clone())
                })
                .collect();
            errors.push(
                limited_to_one_tag_from_group_error(conn, settings, i18n, Some(guardian), &names)
                    .await?,
            );
        }
        return Ok(rejected(errors, current));
    }

    // meets_requirements?
    if !validate_min_required_tags(i18n, guardian, category, resolved.len(), &mut errors)
        || !validate_required_tags_from_group(
            conn,
            settings,
            i18n,
            guardian,
            category,
            &resolved,
            &mut errors,
        )
        .await?
    {
        return Ok(rejected(errors, current));
    }

    // valid_selection?: something to tag with, every new tag valid.
    if !selected.is_empty() {
        let mut new_valid = true;
        for name in &new_names {
            new_valid &= new_tag_valid(conn, name).await?;
        }
        if resolved.is_empty() || !new_valid {
            let not_allowed = tag_names_not_allowed_in_category(conn, category, &added).await?;
            let message = match category {
                Some(c) if !not_allowed.is_empty() => {
                    let mut sorted = not_allowed.clone();
                    sorted.sort();
                    i18n.t_count(
                        "tags.forbidden.tag_not_allowed_in_category",
                        not_allowed.len() as i64,
                        &[("tags", &sorted.join(", ")), ("category", &c.name)],
                    )
                }
                _ => i18n.t_count("tags.forbidden.invalid", added.len() as i64, &[]),
            };
            return Ok(rejected(vec![message.unwrap_or_default()], current));
        }
    }
    Ok(Selection {
        errors: Vec::new(),
        resolved,
        current_names: current,
    })
}

/// `TagSelection#apply` once valid: the new tags saved (Tag#save!, their
/// tag_created web hooks due), the topic's tags as resolved. Nothing
/// about the topic is written: `apply` does that.
pub async fn apply_selection(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    selection: Selection,
) -> Result<Result<Tagging, Rejected>, AppError> {
    if !selection.valid() {
        return Ok(Err(Rejected::new(selection.errors)));
    }
    let mut created = Vec::new();
    let mut tags = Vec::with_capacity(selection.resolved.len());
    for tag in selection.resolved {
        if tag.id.is_some() {
            tags.push(tag);
            continue;
        }
        let Some(new) = create_tag(conn, settings, &tag.name).await? else {
            return Err(Unsupported("a new tag Tag#save! refuses (RecordInvalid)").into());
        };
        tags.push(HeldTag {
            id: Some(new.id),
            name: tag.name,
        });
        created.push(new);
    }
    topic_tags_changed_unsupported(conn, settings).await?;
    Ok(Ok(Tagging {
        tags,
        created,
        old_tag_names: selection.current_names,
    }))
}

/// `DiscourseTagging.tag_topic(topic, guardian, tags_param)`
pub async fn tag_topic(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    topic: &TaggedTopic,
    param: &TagsParam,
) -> Result<Result<Tagging, Rejected>, AppError> {
    let selection = select(
        conn,
        settings,
        i18n,
        guardian,
        SelectionArgs {
            topic,
            category_id: None,
            input: SelectionInput::Param(param),
            append: false,
            current_tag_names: None,
        },
    )
    .await?;
    apply_selection(conn, settings, selection).await
}

/// `DiscourseTagging.tag_topic_by_names(topic, guardian, tag_names, append:)`:
/// the topic's tags (creating new ones where allowed), or the errors that
/// stop them. Nothing about the topic is written: `apply` does that.
pub async fn tag_topic_by_names(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    topic: &TaggedTopic,
    names: &[String],
    append: bool,
) -> Result<Result<Tagging, Rejected>, AppError> {
    let selection = select(
        conn,
        settings,
        i18n,
        guardian,
        SelectionArgs {
            topic,
            category_id: None,
            input: SelectionInput::Names(names),
            append,
            current_tag_names: None,
        },
    )
    .await?;
    apply_selection(conn, settings, selection).await
}

/// `DiscourseTagging.tag_topic_by_ids(topic, guardian, tag_ids, append:)`
/// (87173b82dd7): positive ids only, each one a tag the guardian sees.
pub async fn tag_topic_by_ids(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    i18n: &I18n,
    guardian: &Guardian,
    topic: &TaggedTopic,
    ids: &[i64],
    append: bool,
) -> Result<Result<Tagging, Rejected>, AppError> {
    let ids = uniq(ids.iter().copied().filter(|id| *id > 0).collect());
    if ids.is_empty() {
        return tag_topic_by_names(conn, settings, i18n, guardian, topic, &[], append).await;
    }
    let names = names_of_visible_ids(conn, settings, guardian, &ids).await?;
    if names.len() < ids.len() {
        let message = i18n
            .t_count(
                "tags.forbidden.invalid",
                (ids.len() - names.len()) as i64,
                &[],
            )
            .unwrap_or_default();
        return Ok(Err(Rejected::new(vec![message])));
    }
    tag_topic_by_names(conn, settings, i18n, guardian, topic, &names, append).await
}

/// `DiscourseTagging.add_or_create_tags_by_name(topic, names)` for a topic
/// TopicCreator hasn't saved (no tags yet): as the system user, the tags
/// named, their synonyms, and new tags for the names no tag has.
pub async fn add_or_create_tags_by_name(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    names: &[String],
) -> Result<Tagging, AppError> {
    let system = crate::web_hooks::system_guardian(conn).await?;
    let tag_names = tags_for_saving(conn, settings, &system, names, false).await?;
    let mut tagging = Tagging::default();
    if tag_names.is_empty() {
        return Ok(tagging);
    }
    let lower: Vec<String> = tag_names.iter().map(|n| n.to_lowercase()).collect();
    let found: Vec<(i32, String)> =
        sqlx::query_as("SELECT id, name FROM tags WHERE lower(name) = ANY($1) ORDER BY ctid")
            .bind(&lower)
            .fetch_all(&mut *conn)
            .await?;
    let new_names: Vec<String> = if found.len() < tag_names.len() {
        let found_names: Vec<String> = found.iter().map(|(_, n)| n.clone()).collect();
        minus(&tag_names, &found_names)
    } else {
        Vec::new()
    };
    let ids: Vec<i32> = found.iter().map(|(id, _)| *id).collect();
    let synonyms: Vec<(i32, String)> = sqlx::query_as(
        "SELECT id, name FROM tags WHERE target_tag_id = ANY($1) AND NOT (id = ANY($1)) ORDER BY ctid",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    tagging.tags = found
        .into_iter()
        .chain(synonyms)
        .map(|(id, name)| HeldTag { id: Some(id), name })
        .collect();
    for name in new_names {
        match create_tag(conn, settings, &name).await? {
            Some(tag) => {
                tagging.tags.push(HeldTag {
                    id: Some(tag.id),
                    name,
                });
                tagging.created.push(tag);
            }
            None => tagging.tags.push(HeldTag { id: None, name }),
        }
    }
    Ok(tagging)
}

/// DiscourseEvent :topic_tags_changed's listeners that would act:
/// discourse-automation's automations on it and the boards plugin's sync
/// aren't ported.
async fn topic_tags_changed_unsupported(
    conn: &mut PgConnection,
    settings: &SiteSettings,
) -> Result<(), AppError> {
    let automations: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM discourse_automation_automations \
         WHERE enabled AND trigger = 'topic_tags_changed')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if automations {
        return Err(Unsupported("automations on topic_tags_changed").into());
    }
    if settings.get("boards_enabled").is_ok_and(|v| v.truthy())
        && crate::plugins::boards_to_sync(&mut *conn).await?
    {
        return Err(Unsupported("the boards plugin's topic sync").into());
    }
    Ok(())
}

/// TopicCreator#setup_tags' watched words: the topic's tag names plus the
/// replacements of the tag words in its text, or None when there are no
/// tag words.
pub async fn watched_word_tags(
    conn: &mut PgConnection,
    settings: &SiteSettings,
    text: &str,
    current: &[String],
) -> Result<Option<Vec<String>>, AppError> {
    let words =
        crate::word_watcher::words_for_action(conn, settings, crate::word_watcher::TAG).await?;
    if words.is_empty() {
        return Ok(None);
    }
    let mut names = current.to_vec();
    for w in words {
        let re = crate::word_watcher::ruby_regex(&w.regexp(true), w.case_sensitive, w.regex)?;
        if re
            .is_match(text)
            .map_err(|_| Unsupported("watched word regexp backtracking limit"))?
        {
            names.extend(
                w.replacement
                    .as_deref()
                    .unwrap_or("")
                    .split(',')
                    .map(str::to_string),
            );
        }
    }
    Ok(Some(names))
}

/// The topic as TopicTag's callbacks read it.
pub struct SavedTopic {
    pub id: i32,
    pub private_message: bool,
    pub category_id: Option<i32>,
}

/// `topic.tags = tags`: the topic tags no longer wanted destroyed, then
/// the new ones created, each with TopicTag's counter callbacks.
pub async fn apply(
    conn: &mut PgConnection,
    topic: &SavedTopic,
    tagging: &Tagging,
) -> Result<(), AppError> {
    let wanted = tagging.tag_ids();
    let current: Vec<(i32, i32)> =
        sqlx::query_as("SELECT id, tag_id FROM topic_tags WHERE topic_id = $1 ORDER BY id")
            .bind(topic.id)
            .fetch_all(&mut *conn)
            .await?;
    for (id, tag_id) in &current {
        if !wanted.contains(tag_id) {
            sqlx::query("DELETE FROM topic_tags WHERE id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
            topic_tag_destroyed(conn, topic, *tag_id).await?;
        }
    }
    let mut added: Vec<i32> = Vec::new();
    for tag_id in wanted {
        if current.iter().any(|(_, t)| *t == tag_id) || added.contains(&tag_id) {
            continue;
        }
        added.push(tag_id);
        sqlx::query(
            "INSERT INTO topic_tags (topic_id, tag_id, created_at, updated_at) \
             VALUES ($1, $2, clock_timestamp(), clock_timestamp())",
        )
        .bind(topic.id)
        .bind(tag_id)
        .execute(&mut *conn)
        .await?;
        topic_tag_created(conn, topic, tag_id).await?;
    }
    Ok(())
}

async fn public_category(
    conn: &mut PgConnection,
    category_id: Option<i32>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM categories WHERE id = $1 AND read_restricted = FALSE)",
    )
    .bind(category_id)
    .fetch_one(conn)
    .await
}

/// TopicTag's after_create: the tag's counts and its category stat.
async fn topic_tag_created(
    conn: &mut PgConnection,
    topic: &SavedTopic,
    tag_id: i32,
) -> Result<(), AppError> {
    if topic.private_message {
        sqlx::query(
            "UPDATE tags SET pm_topic_count = COALESCE(pm_topic_count, 0) + 1 WHERE id = $1",
        )
        .bind(tag_id)
        .execute(&mut *conn)
        .await?;
        return Ok(());
    }
    let public = public_category(conn, topic.category_id).await?;
    sqlx::query(
        "UPDATE tags SET staff_topic_count = COALESCE(staff_topic_count, 0) + 1, \
           public_topic_count = COALESCE(public_topic_count, 0) + CASE WHEN $2 THEN 1 ELSE 0 END \
         WHERE id = $1",
    )
    .bind(tag_id)
    .bind(public)
    .execute(&mut *conn)
    .await?;
    let updated = sqlx::query(
        "UPDATE category_tag_stats SET topic_count = COALESCE(topic_count, 0) + 1 \
         WHERE id = (SELECT id FROM category_tag_stats WHERE tag_id = $1 AND category_id IS NOT DISTINCT FROM $2 \
                     ORDER BY id LIMIT 1)",
    )
    .bind(tag_id)
    .bind(topic.category_id)
    .execute(&mut *conn)
    .await?;
    if updated.rows_affected() == 0 {
        sqlx::query(
            "INSERT INTO category_tag_stats (tag_id, category_id, topic_count) VALUES ($1, $2, 1)",
        )
        .bind(tag_id)
        .bind(topic.category_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// TopicTag's after_destroy: its category stat, then the tag's counts.
pub(crate) async fn topic_tag_destroyed(
    conn: &mut PgConnection,
    topic: &SavedTopic,
    tag_id: i32,
) -> Result<(), AppError> {
    if topic.private_message {
        sqlx::query(
            "UPDATE tags SET pm_topic_count = COALESCE(pm_topic_count, 0) - 1 WHERE id = $1",
        )
        .bind(tag_id)
        .execute(&mut *conn)
        .await?;
        return Ok(());
    }
    let stat: Option<(i64, i32)> = sqlx::query_as(
        "SELECT id, topic_count FROM category_tag_stats \
         WHERE tag_id = $1 AND category_id IS NOT DISTINCT FROM $2 ORDER BY id LIMIT 1",
    )
    .bind(tag_id)
    .bind(topic.category_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((id, count)) = stat {
        if count == 1 {
            sqlx::query("DELETE FROM category_tag_stats WHERE id = $1")
                .bind(id)
                .execute(&mut *conn)
                .await?;
        } else {
            sqlx::query(
                "UPDATE category_tag_stats SET topic_count = topic_count - 1 WHERE id = $1",
            )
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
    }
    let public = public_category(conn, topic.category_id).await?;
    sqlx::query(
        "UPDATE tags SET staff_topic_count = COALESCE(staff_topic_count, 0) - 1, \
           public_topic_count = COALESCE(public_topic_count, 0) - CASE WHEN $2 THEN 1 ELSE 0 END \
         WHERE id = $1",
    )
    .bind(tag_id)
    .bind(public)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Topic's after_save with `tags_changed`: its posts queued for a reindex
/// (SearchIndexer.queue_post_reindex), then TagUser.auto_watch and
/// auto_track for the topic.
pub async fn after_tags_saved(conn: &mut PgConnection, topic_id: i32) -> Result<(), AppError> {
    sqlx::query(
        "UPDATE post_search_data SET version = $2 FROM posts \
         WHERE post_search_data.post_id = posts.id AND posts.topic_id = $1",
    )
    .bind(topic_id)
    .bind(REINDEX_VERSION)
    .execute(&mut *conn)
    .await?;
    auto_watch(conn, Some(topic_id), &[]).await?;
    auto_track(conn, Some(topic_id), &[]).await?;
    Ok(())
}

/// `SearchIndexer.queue_tags_posts_reindex` (Discourse 452a0dadea5): the
/// posts of topics carrying the tags (or the tags they are synonyms of)
/// queued for a reindex, their tag weight (C) dropped meanwhile.
pub async fn queue_tags_posts_reindex(
    conn: &mut PgConnection,
    tag_ids: &[i32],
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE post_search_data SET version = $2, search_data = ts_filter(search_data, '{A,B,D}') \
         FROM posts INNER JOIN topic_tags ON topic_tags.topic_id = posts.topic_id \
         WHERE post_search_data.post_id = posts.id \
         AND topic_tags.tag_id IN (SELECT COALESCE(target_tag_id, id) FROM tags WHERE id = ANY($1))",
    )
    .bind(tag_ids)
    .bind(REINDEX_VERSION)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `SearchIndexer::REINDEX_VERSION`
const REINDEX_VERSION: i32 = 0;
/// `NotificationLevels`
const REGULAR: i32 = 1;
const TRACKING: i32 = 2;
const WATCHING: i32 = 3;
use crate::posting::notification_reasons::{AUTO_TRACK_TAG, AUTO_WATCH_TAG, USER_CHANGED};

/// `TagUser.auto_watch(topic_id:, user_ids:)`
pub async fn auto_watch(
    conn: &mut PgConnection,
    topic_id: Option<i32>,
    user_ids: &[i32],
) -> Result<(), sqlx::Error> {
    let mut wheres = vec![
        format!("tu.notification_level IN ({TRACKING}, {REGULAR}, {WATCHING})"),
        format!("COALESCE(tu.notifications_reason_id, 0) != {USER_CHANGED}"),
    ];
    if topic_id.is_some() {
        wheres.push("tu.topic_id = $1".to_string());
    }
    if !user_ids.is_empty() {
        wheres.push("tu.user_id = ANY($2)".to_string());
    }
    let sql = format!(
        "UPDATE topic_users \
            SET notification_level = CASE WHEN should_watch THEN {WATCHING} ELSE {TRACKING} END, \
                notifications_reason_id = CASE WHEN should_watch THEN {AUTO_WATCH_TAG} ELSE NULL END \
           FROM ( \
             SELECT tu.topic_id, tu.user_id, \
                    CASE WHEN MAX(tag_users.notification_level) = {WATCHING} THEN true ELSE false END should_watch, \
                    CASE WHEN MAX(tag_users.notification_level) IS NULL AND tu.notification_level = {WATCHING} \
                         AND tu.notifications_reason_id = {AUTO_WATCH_TAG} THEN true ELSE false END should_track \
               FROM topic_users tu \
          LEFT JOIN topic_tags ON tu.topic_id = topic_tags.topic_id \
          LEFT JOIN tag_users ON tag_users.user_id = tu.user_id AND topic_tags.tag_id = tag_users.tag_id \
                    AND tag_users.notification_level = {WATCHING} \
              WHERE {} \
           GROUP BY tu.topic_id, tu.user_id, tu.notification_level, tu.notifications_reason_id \
           ) AS X \
          WHERE X.topic_id = topic_users.topic_id AND X.user_id = topic_users.user_id \
            AND (should_track OR should_watch)",
        wheres
            .iter()
            .map(|w| format!("({w})"))
            .collect::<Vec<_>>()
            .join(" AND ")
    );
    sqlx::query(&sql)
        .bind(topic_id)
        .bind(user_ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// `TagUser.auto_track(topic_id:, user_ids:)`
pub async fn auto_track(
    conn: &mut PgConnection,
    topic_id: Option<i32>,
    user_ids: &[i32],
) -> Result<(), sqlx::Error> {
    let mut wheres = Vec::new();
    if topic_id.is_some() {
        wheres.push("(tu.topic_id = $1)".to_string());
    }
    if !user_ids.is_empty() {
        wheres.push("(tu.user_id = ANY($2))".to_string());
    }
    let where_sql = if wheres.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", wheres.join(" AND "))
    };
    let sql = format!(
        "UPDATE topic_users SET notification_level = {TRACKING}, notifications_reason_id = {AUTO_TRACK_TAG} \
           FROM ( \
             SELECT DISTINCT tu.topic_id, tu.user_id FROM topic_users tu \
               JOIN topic_tags ON tu.topic_id = topic_tags.topic_id \
               JOIN tag_users ON tag_users.user_id = tu.user_id AND topic_tags.tag_id = tag_users.tag_id \
                    AND tag_users.notification_level = {TRACKING} \
             {where_sql} \
           ) AS X \
          WHERE topic_users.notification_level = {REGULAR} \
            AND COALESCE(topic_users.notifications_reason_id, 0) != {USER_CHANGED} \
            AND topic_users.topic_id = X.topic_id AND topic_users.user_id = X.user_id"
    );
    sqlx::query(&sql)
        .bind(topic_id)
        .bind(user_ids)
        .execute(conn)
        .await?;
    Ok(())
}

/// `notification_level_visible([level])` over the topic's tag users: the
/// users at that level for one of its tags whose tag group lets them see
/// it.
pub async fn tag_watchers(
    conn: &mut PgConnection,
    topic_id: i32,
    level: i32,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT tag_users.user_id FROM tag_users \
         JOIN topic_tags ON topic_tags.tag_id = tag_users.tag_id AND topic_tags.topic_id = $1 \
         LEFT OUTER JOIN tag_group_memberships ON tag_users.tag_id = tag_group_memberships.tag_id \
         LEFT OUTER JOIN tag_group_permissions ON tag_group_memberships.tag_group_id = tag_group_permissions.tag_group_id \
         LEFT OUTER JOIN group_users ON group_users.user_id = tag_users.user_id \
         WHERE (tag_group_permissions.group_id IS NULL \
                OR tag_group_permissions.group_id IN (0, group_users.group_id) \
                OR group_users.group_id = 3) \
           AND tag_users.notification_level = $2 \
         ORDER BY tag_users.user_id",
    )
    .bind(topic_id)
    .bind(level)
    .fetch_all(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_names_and_objects() {
        assert_eq!(parse_param(None).unwrap(), None);
        assert_eq!(parse_param(Some(&json!([]))).unwrap(), None);
        assert_eq!(
            parse_param(Some(&json!(["a", "b"]))).unwrap(),
            Some(TagsParam::Names(vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            parse_param(Some(
                &json!([{"id": 2, "name": "guide"}, {"name": "new"}, {"id": "", "name": "x"}])
            ))
            .unwrap(),
            Some(TagsParam::Objects(vec![
                TagObject {
                    id: Some(2),
                    id_blank: false,
                    strict_id: Some(2),
                    name: Some("guide".into())
                },
                TagObject {
                    id: None,
                    id_blank: true,
                    strict_id: None,
                    name: Some("new".into())
                },
                TagObject {
                    id: None,
                    id_blank: true,
                    strict_id: None,
                    name: Some("x".into())
                },
            ]))
        );
        // TagSelection's ids: integers and digit strings only.
        let Some(TagsParam::Objects(objects)) =
            parse_param(Some(&json!([{"id": "12abc"}, {"id": "7"}, {"id": 0}]))).unwrap()
        else {
            panic!("tag objects");
        };
        let strict: Vec<Option<i64>> = objects.iter().map(|t| t.strict_id).collect();
        assert_eq!(strict, vec![None, Some(7), Some(0)]);
        // The queue keeps a tag object by its name, else by its id.
        assert_eq!(
            queued_param(Some(&json!([{"name": "a", "id": 3}, " ", "b"]))),
            Some(TagsParam::Names(vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            queued_param(Some(&json!([{"id": "5"}, "b", {"id": "x"}]))),
            Some(TagsParam::Objects(vec![
                TagObject {
                    id: Some(5),
                    id_blank: false,
                    strict_id: Some(5),
                    name: None
                },
                TagObject {
                    id: None,
                    id_blank: true,
                    strict_id: None,
                    name: Some("b".into())
                },
            ]))
        );
        assert_eq!(queued_param(Some(&json!([{"id": ""}]))), None);
        assert!(parse_param(Some(&json!({"0": {"name": "a"}}))).is_err());
        assert!(parse_param(Some(&json!(["a", {"name": "b"}]))).is_err());
        assert_eq!(param_count(Some(&json!({"0": {}, "1": {}}))), 2);
        assert_eq!(ruby_to_i("12abc"), 12);
    }
}
