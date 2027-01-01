//! The categories page as the Ember app renders it for each
//! `desktop_category_page_style`: `categories_and_latest_topics` and
//! `categories_and_top_topics` (categories-and-latest-topics.gjs,
//! categories-and-top-topics.gjs), the categories table (categories-only.gjs,
//! parent-category-row.gjs) beside the latest or top topics
//! (categories-topic-list.gjs, latest-topic-list-item.gjs);
//! `categories_only` and `categories_with_featured_topics`, the table alone,
//! the second with each category's featured topics (featured-topic.gjs);
//! `subcategories_with_featured_topics`, a table of each category's
//! subcategories (subcategories-with-featured-topics.gjs); and
//! `categories_boxes` and `categories_boxes_with_topics`, the boxes
//! (categories-boxes.gjs, categories-boxes-with-topics.gjs).
//!
//! With a third level (max_category_nesting 3), a row whose subcategories
//! have their own draws them as SubCategoryRow's in its
//! subcategories-with-subcategories table, and a box draws each
//! subcategory as a box of its own children.
//!
//! Not drawn yet: category logos.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::Unsupported;
use crate::topic_list_view::{
    ListCategory, ListContext, category_badge, category_badge_html, escape, relative_age_tiny, t,
    t_count, t_with, tags_html, topic_statuses,
};
use crate::topic_tracking_report::{Kind, Tracking};

fn s(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn date(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Utc))
}

/// `number(n)` for the counts here (below a thousand in practice).
fn number(n: i64) -> String {
    n.to_string()
}

/// `Category#notificationLevelString`
fn notification_level(level: i64) -> &'static str {
    match level {
        0 => "muted",
        2 => "tracking",
        3 => "watching",
        4 => "watching_first_post",
        _ => "regular",
    }
}

/// CategoryUnread: the category's unread and new topic counts
/// (Category#unreadTopicsCount, #newTopicsCount, the member's
/// topicTrackingState.countUnread and countNew), each a link to the
/// category's list of them; nothing inside for a visitor.
fn category_unread(
    cx: &ListContext,
    tracking: Option<&Tracking>,
    category: &ListCategory,
    tag: &str,
    class: &str,
) -> String {
    let mut out = format!("<{tag} class=\"category__badges{class}\">");
    if let Some(tracking) = tracking {
        let id = category.id as i32;
        let url = crate::topic_list_view::category_url(cx, category);
        for (kind, filter, title) in [
            (Kind::Unread, "unread", "topic.unread_topics"),
            (Kind::New, "new", "topic.new_topics"),
        ] {
            let count = tracking.count(kind, Some(id), None);
            if count > 0 {
                out.push_str(&format!(
                    "<a class=\"badge new-posts badge-notification\" href=\"{url}/l/{filter}\" title=\"{}\">{}</a>",
                    escape(&t_count(cx, title, count, &[])),
                    escape(&t_count(
                        cx,
                        &format!("filters.{filter}.lower_title_with_count"),
                        count,
                        &[]
                    ))
                ));
            }
        }
    }
    out.push_str(&format!("</{tag}>"));
    out
}

/// The topics column beside the categories table: CategoriesTopicList's
/// `@filter`.
#[derive(Clone, Copy, PartialEq)]
pub enum TopicsColumn {
    Latest,
    /// `categories_and_latest_topics_created_date`: the latest, whose
    /// More link keeps the created order.
    LatestCreated,
    Top,
}

impl TopicsColumn {
    fn filter(self) -> &'static str {
        match self {
            TopicsColumn::Latest | TopicsColumn::LatestCreated => "latest",
            TopicsColumn::Top => "top",
        }
    }
}

/// The viewer's side of the categories: Site#categories as they get them,
/// by position (what Category#subcategories reads), and the ids they muted.
pub struct Site<'a> {
    pub categories: &'a [Value],
    pub muted: &'a [i64],
}

/// CategoriesAndLatestTopics or CategoriesAndTopTopics, from the category
/// list and topic list documents; `tracking`, a member's topic tracking
/// state.
pub fn render(
    cx: &ListContext,
    category_list: &Value,
    topic_list: &Value,
    site: &Site,
    tracking: Option<&Tracking>,
    column: TopicsColumn,
) -> Result<String, Unsupported> {
    let categories = top_level(category_list);
    let mut out = format!(
        "<div class=\"categories-and-{}\"><div class=\"column categories\">",
        column.filter()
    );
    out.push_str(&categories_only(cx, &categories, site, tracking, false)?);
    out.push_str("</div><div class=\"column\">");
    out.push_str(&topics_column(cx, topic_list, column));
    out.push_str("</div></div>");
    Ok(out)
}

/// CategoryList.categoriesFrom: the top level only.
fn top_level(category_list: &Value) -> Vec<&Value> {
    category_list["category_list"]["categories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["parent_category_id"].is_null())
        .collect()
}

/// CategoriesOnly (`categories_only`), or with `show_topics`
/// CategoriesWithFeaturedTopics, its table with each category's featured
/// topics in a Latest column.
pub fn render_only(
    cx: &ListContext,
    category_list: &Value,
    site: &Site,
    tracking: Option<&Tracking>,
    show_topics: bool,
) -> Result<String, Unsupported> {
    let categories = top_level(category_list);
    let table = categories_only(cx, &categories, site, tracking, show_topics)?;
    Ok(if show_topics {
        format!("<div>{table}</div>")
    } else {
        table
    })
}

/// SubcategoriesWithFeaturedTopics: for each category, a table headed by
/// its title link and topic stat whose rows are its subcategories (each
/// with its featured topics), or the category itself when it has none.
pub fn render_subcategories(
    cx: &ListContext,
    category_list: &Value,
    site: &Site,
    tracking: Option<&Tracking>,
) -> Result<String, Unsupported> {
    let categories = top_level(category_list);
    let muting = Muting { cx, site };
    let period = stat_period(&categories);
    let mut out = String::from("<div>");
    for c in &categories {
        let Some(category) = c["id"].as_i64().and_then(|id| cx.categories.get(&id)) else {
            continue;
        };
        if c["uploaded_logo"].is_object() {
            return Err(Unsupported("category logos on the categories page"));
        }
        let (stat, title) = topic_stat(cx, c, period);
        out.push_str(&format!(
            "<table class=\"category-list subcategory-list with-topics\"><thead><tr><th class=\"parent-category\">{} <span class=\"stat\" title=\"{}\">{stat}</span></th>\
             <th class=\"topics\">{}</th><th class=\"latest\">{}</th></tr></thead><tbody aria-labelledby=\"categories-only-category\">",
            title_link(cx, category),
            escape(&title),
            escape(&t(cx, "categories.topics")),
            escape(&t(cx, "categories.latest")),
        ));
        // Category#serializedSubcategories: Category.create of the
        // subcategory_list, which skips CategoryList's stat, so their rows
        // have none.
        let subs: Vec<&Value> = c["subcategory_list"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        if subs.is_empty() {
            out.push_str(&row(
                cx,
                &muting,
                tracking,
                c,
                Some(period),
                ListType::Normal,
                true,
            )?);
        }
        for sub in subs {
            out.push_str(&row(
                cx,
                &muting,
                tracking,
                sub,
                None,
                ListType::Normal,
                true,
            )?);
        }
        out.push_str("</tbody></table>");
    }
    out.push_str("</div>");
    Ok(out)
}

/// CategoryList.list's `statPeriod`: week, else month, when two thirds of
/// the categories have topics in it; else all time.
fn stat_period(categories: &[&Value]) -> &'static str {
    for period in ["week", "month"] {
        let with = categories
            .iter()
            .filter(|c| c[format!("topics_{period}")].as_i64().unwrap_or(0) > 0)
            .count();
        if with as f64 >= categories.len() as f64 * 0.66 {
            return period;
        }
    }
    "all"
}

/// Which list a row is drawn in (ParentCategoryRow's `listType`).
#[derive(Clone, Copy, PartialEq)]
enum ListType {
    Normal,
    Muted,
}

/// The site's categories and the viewer's muted ones, for
/// Category#subcategories, #isMuted, #isHidden and #hasMuted.
struct Muting<'a> {
    cx: &'a ListContext<'a>,
    site: &'a Site<'a>,
}

impl<'a> Muting<'a> {
    /// Category#subcategories (categoryListSubcategories): the site's
    /// children of the category, by position.
    fn children(&self, id: i64) -> Vec<&'a Value> {
        self.site
            .categories
            .iter()
            .filter(|c| c["parent_category_id"].as_i64() == Some(id))
            .filter(|c| {
                c["id"]
                    .as_i64()
                    .is_some_and(|id| self.cx.categories.contains_key(&id))
            })
            .collect()
    }

    fn subs(&self, c: &Value) -> Vec<i64> {
        self.children(c["id"].as_i64().unwrap_or(0))
            .into_iter()
            .filter_map(|s| s["id"].as_i64())
            .collect()
    }

    fn is_muted(&self, id: i64) -> bool {
        self.site.muted.contains(&id)
    }

    /// Muted, and so are its subcategories, all the way down.
    fn is_hidden_id(&self, id: i64) -> bool {
        self.is_muted(id)
            && self
                .children(id)
                .iter()
                .all(|s| self.is_hidden_id(s["id"].as_i64().unwrap_or(0)))
    }

    fn has_muted_id(&self, id: i64) -> bool {
        self.is_muted(id)
            || self
                .children(id)
                .iter()
                .any(|s| self.has_muted_id(s["id"].as_i64().unwrap_or(0)))
    }

    fn is_hidden(&self, c: &Value) -> bool {
        self.is_hidden_id(c["id"].as_i64().unwrap_or(0))
    }

    fn has_muted(&self, c: &Value) -> bool {
        self.has_muted_id(c["id"].as_i64().unwrap_or(0))
    }

    /// CategoryListItem#showsGrandchildren (hasGrandchildren): a
    /// subcategory has children of its own.
    fn shows_grandchildren(&self, id: i64) -> bool {
        self.children(id).iter().any(|s| !self.subs(s).is_empty())
    }

    /// CategoryListItem#isHidden in `list`.
    fn hidden_in(&self, id: i64, list: ListType) -> bool {
        (self.is_hidden_id(id) && list == ListType::Normal)
            || (!self.has_muted_id(id) && list == ListType::Muted)
    }

    /// The muted styling in a list: muted ones in the normal list, the
    /// others in the muted list.
    fn styled_muted(&self, id: i64, list: ListType) -> bool {
        (self.is_muted(id) && list == ListType::Normal)
            || (!self.is_muted(id) && list == ListType::Muted)
    }
}

/// CategoriesOnly: the categories table, then the muted ones behind their
/// toggle; with `show_topics`, each category's featured topics in a Latest
/// column.
fn categories_only(
    cx: &ListContext,
    categories: &[&Value],
    site: &Site,
    tracking: Option<&Tracking>,
    show_topics: bool,
) -> Result<String, Unsupported> {
    if categories.is_empty() {
        return Ok(String::new());
    }
    let muting = Muting { cx, site };
    let period = stat_period(categories);
    let filtered: Vec<&&Value> = categories.iter().filter(|c| !muting.is_hidden(c)).collect();
    let mut out = String::new();
    let rows = |list: ListType| -> Result<String, Unsupported> {
        let mut rows = String::new();
        for c in categories {
            rows.push_str(&row(
                cx,
                &muting,
                tracking,
                c,
                Some(period),
                list,
                show_topics,
            )?);
        }
        Ok(rows)
    };
    let (with_topics, latest_th) = if show_topics {
        (
            " with-topics",
            format!(
                "<th class=\"latest\">{}</th>",
                escape(&t(cx, "categories.latest"))
            ),
        )
    } else {
        ("", String::new())
    };
    if !filtered.is_empty() {
        out.push_str(&format!(
            "<table class=\"category-list{with_topics}\"><thead class=\"category-list-header\"><tr>\
             <th class=\"category topic-list-data default\"><span aria-level=\"2\" id=\"categories-only-category\" role=\"heading\">{}</span></th>\
             <th class=\"topics topic-list-data num\">{}</th>{latest_th}</tr></thead>\
             <tbody aria-labelledby=\"categories-only-category\">{}</tbody></table>",
            escape(&t(cx, "categories.category")),
            escape(&t(cx, "categories.topics")),
            rows(ListType::Normal)?
        ));
    }
    let any_muted = categories[0]["parent_category_id"].is_null()
        && categories.iter().any(|c| muting.has_muted(c));
    if any_muted {
        // showMutedCategories: only when nothing else is listed.
        let show = filtered.is_empty();
        let toggle = if filtered.is_empty() {
            String::new()
        } else {
            crate::topic_list_view::icon("plus", None)
        };
        out.push_str(&format!(
            "<div class=\"muted-categories\"><a class=\"muted-categories-link\" href><h3 class=\"muted-categories-heading\">{}</h3>{toggle}</a>\
             <table class=\"category-list{with_topics}{}\"><thead><tr><th class=\"category\"><span aria-level=\"2\" id=\"categories-only-category-muted\" role=\"heading\">{}</span></th>\
             <th class=\"topics\">{}</th>{latest_th}</tr></thead><tbody aria-labelledby=\"categories-only-category-muted\">{}</tbody></table></div>",
            escape(&t(cx, "categories.muted")),
            if show { "" } else { " hidden" },
            escape(&t(cx, "categories.category")),
            escape(&t(cx, "categories.topics")),
            rows(ListType::Muted)?
        ));
    }
    Ok(out)
}

/// CategoryTitleLink: the category's unlinked badge in its h3 link.
fn title_link(cx: &ListContext, category: &ListCategory) -> String {
    title_link_in(cx, category, "h3")
}

/// CategoryTitleLink with its `@tagName` (allowUncategorized: the
/// uncategorized category's badge too).
fn title_link_in(cx: &ListContext, category: &ListCategory, tag: &str) -> String {
    format!(
        "<{tag}><a class=\"category-title-link\" href=\"{}\"><div class=\"category-text-title\"><span class=\"category-name\"><span>{}</span></span></div></a></{tag}>",
        crate::topic_list_view::category_url(cx, category),
        crate::topic_list_view::category_badge_any(cx, category, false, false)
    )
}

/// CategoryList._buildCategoryResult's `stat` and `statTitle`: the
/// period's count unless it fell back to all time.
fn topic_stat(cx: &ListContext, c: &Value, period: &str) -> (String, String) {
    let stat = c[format!("topics_{period}")].as_i64().unwrap_or(0);
    if period != "all" && stat > 0 {
        let unit = t(cx, &format!("categories.topic_stat_unit.{period}"));
        (
            t_count(
                cx,
                "categories.topic_stat",
                stat,
                &[
                    (
                        "number",
                        &format!("<span class=\"value\">{}</span>", number(stat)),
                    ),
                    (
                        "unit",
                        &format!("<span class=\"unit\">{}</span>", escape(&unit)),
                    ),
                ],
            ),
            t_count(
                cx,
                &format!("categories.topic_stat_sentence_{period}"),
                stat,
                &[],
            ),
        )
    } else {
        let all = c["topics_all_time"].as_i64().unwrap_or(0);
        (
            format!("<span class=\"value\">{}</span>", number(all)),
            t_count(cx, "categories.topic_sentence", all, &[]),
        )
    }
}

/// ParentCategoryRow on desktop; `period`, the list's stat period, none
/// for a category built without CategoryList's stat; `show_topics`, the
/// category's featured topics in the Latest cell.
fn row(
    cx: &ListContext,
    muting: &Muting,
    tracking: Option<&Tracking>,
    c: &Value,
    period: Option<&str>,
    list: ListType,
    show_topics: bool,
) -> Result<String, Unsupported> {
    let Some(category) = c["id"].as_i64().and_then(|id| cx.categories.get(&id)) else {
        return Ok(String::new());
    };
    if muting.hidden_in(category.id, list) {
        return Ok(String::new());
    }
    if c["uploaded_logo"].is_object() {
        return Err(Unsupported("category logos on the categories page"));
    }
    let mut out = String::new();
    let excerpt = c["description_excerpt"].as_str().filter(|e| !e.is_empty());
    out.push_str(&format!(
        "<tr class=\"{} no-logo\" data-category-id=\"{}\" data-notification-level=\"{}\">",
        if excerpt.is_some() {
            "has-description"
        } else {
            "no-description"
        },
        category.id,
        notification_level(c["notification_level"].as_i64().unwrap_or(1))
    ));
    // categoryColorVariable
    out.push_str(&format!(
        "<td class=\"category{}\" style=\"--category-badge-color: #{};\">",
        if muting.styled_muted(category.id, list) {
            " muted"
        } else {
            ""
        },
        category.color
    ));
    out.push_str(&title_link(cx, category));
    if let Some(e) = excerpt {
        out.push_str(&format!(
            "<div class=\"category-description\"><div><span>{e}</span></div></div>"
        ));
    }
    if muting.shows_grandchildren(category.id) {
        out.push_str("<table class=\"category-list subcategories-with-subcategories\"><tbody>");
        for sub in muting.children(category.id) {
            out.push_str(&sub_category_row(cx, muting, sub, list)?);
        }
        out.push_str("</tbody></table>");
    } else if !muting.subs(c).is_empty() {
        out.push_str(&subcategory_items(cx, muting, tracking, false, c, list));
    }
    out.push_str("</td>");
    let stat = match period {
        Some(period) => {
            let (stat, title) = topic_stat(cx, c, period);
            format!("<div title=\"{}\">{stat}</div>", escape(&title))
        }
        None => "<div></div>".to_string(),
    };
    out.push_str(&format!(
        "<td class=\"topics topic-list-data num\">{stat}{}</td>",
        category_unread(cx, tracking, category, "div", " unread-new")
    ));
    if show_topics && !muting.styled_muted(category.id, list) {
        out.push_str("<td class=\"latest\">");
        for topic in featured_topics(c) {
            out.push_str(&featured_topic(cx, topic));
        }
        out.push_str("</td>");
    }
    out.push_str("</tr>");
    Ok(out)
}

/// The desktop SubCategoryItems of `c`'s subcategories in their div, but
/// the ones muted for this list; each with its CategoryUnread unless
/// `hide_unread`.
fn subcategory_items(
    cx: &ListContext,
    muting: &Muting,
    tracking: Option<&Tracking>,
    hide_unread: bool,
    c: &Value,
    list: ListType,
) -> String {
    let items: Vec<String> = muting
        .subs(c)
        .into_iter()
        .filter(|id| !muting.styled_muted(*id, list))
        .filter_map(|id| cx.categories.get(&id))
        .map(|sub| {
            let badge = category_badge_html(cx, sub, true, true);
            if hide_unread {
                format!("<span class=\"subcategory\">{badge}</span>")
            } else {
                format!(
                    "<span class=\"subcategory\">{badge} {}</span>",
                    category_unread(cx, tracking, sub, "span", "")
                )
            }
        })
        .collect();
    format!("<div class=\"subcategories\">{}</div>", items.join(" "))
}

/// SubCategoryRow on desktop: a subcategory's row in its parent's
/// subcategories-with-subcategories table, its h4 title link, description
/// and its own subcategories' links without their unread counts.
fn sub_category_row(
    cx: &ListContext,
    muting: &Muting,
    sub: &Value,
    list: ListType,
) -> Result<String, Unsupported> {
    let Some(category) = sub["id"].as_i64().and_then(|id| cx.categories.get(&id)) else {
        return Ok(String::new());
    };
    if muting.hidden_in(category.id, list) {
        return Ok(String::new());
    }
    if sub["uploaded_logo"].is_object() {
        return Err(Unsupported("category logos on the categories page"));
    }
    let excerpt = sub["description_excerpt"]
        .as_str()
        .filter(|e| !e.is_empty());
    let mut out = format!(
        "<tr class=\"{} no-logo\" data-category-id=\"{}\" data-notification-level=\"{}\"><td class=\"category{}\" style=\"border-color: #{} \">{}",
        if excerpt.is_some() {
            "has-description"
        } else {
            "no-description"
        },
        category.id,
        notification_level(sub["notification_level"].as_i64().unwrap_or(1)),
        if muting.styled_muted(category.id, list) {
            " muted"
        } else {
            ""
        },
        category.color,
        title_link_in(cx, category, "h4")
    );
    if let Some(e) = excerpt {
        out.push_str(&format!(
            "<div class=\"category-description subcategory-description\"><div>{}</div></div>",
            dir_span(cx, e)
        ));
    }
    if !muting.subs(sub).is_empty() {
        out.push_str(&subcategory_items(cx, muting, None, true, sub, list));
    }
    out.push_str("</td></tr>");
    Ok(out)
}

/// Category#featuredTopics: the first num_featured_topics (2 when unset).
fn featured_topics(c: &Value) -> impl Iterator<Item = &Value> {
    let featured = c["num_featured_topics"]
        .as_u64()
        .filter(|n| *n > 0)
        .unwrap_or(2) as usize;
    c["topics"].as_array().into_iter().flatten().take(featured)
}

/// Topic#fancyTitle: the emoji unescaped, in a dir span with
/// support_mixed_text_direction.
fn fancy_title(cx: &ListContext, topic: &Value) -> String {
    let title = crate::topic_list_view::emoji_unescape(
        s(&topic["fancy_title"]),
        &cx.settings.emojis,
        cx.base_path,
    );
    if cx.settings.support_mixed_text_direction {
        format!("<span dir=\"auto\">{title}</span>")
    } else {
        title
    }
}

/// FeaturedTopic (topic-list/featured-topic.gjs): the statuses, the title
/// to the first unread post, the post badges, and the last post's age
/// linked to it.
fn featured_topic(cx: &ListContext, topic: &Value) -> String {
    let id = topic["id"].as_i64().unwrap_or(0);
    let url = crate::topic_list_view::last_unread_url(cx, topic);
    // Topic#lastPostUrl
    let slug = match s(&topic["slug"]).trim() {
        "" => "topic",
        slug => slug,
    };
    let last_post_url = match topic["highest_post_number"].as_i64().filter(|n| *n > 0) {
        Some(n) => format!("{}/t/{slug}/{id}/{n}", cx.base_path),
        None => format!("{}/t/{slug}/{id}", cx.base_path),
    };
    let age = date(&topic["last_posted_at"])
        .map(|at| crate::viewer_dates::tiny_span(cx, at))
        .unwrap_or_default();
    format!(
        "<div class=\"featured-topic --glimmer\" data-topic-id=\"{id}\"><span class=\"topic-statuses\">{}</span> <a class=\"title\" href=\"{url}\">{}</a> {} <a class=\"last-posted-at\" href=\"{last_post_url}\">{age}</a></div>",
        topic_statuses(cx, topic),
        fancy_title(cx, topic),
        crate::topic_list_view::topic_post_badges(cx, topic, &url),
    )
}

/// The mobile view's categories (`mobile_category_page_style`):
/// CategoriesWithFeaturedTopics (`show_topics`) or CategoriesOnly, each a
/// list of ParentCategoryRow's mobile cards, then the muted ones behind
/// their toggle.
pub fn render_mobile(
    cx: &ListContext,
    category_list: &Value,
    site: &Site,
    show_topics: bool,
) -> Result<String, Unsupported> {
    let categories: Vec<&Value> = category_list["category_list"]["categories"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let inner = mobile_categories_only(cx, &categories, site, show_topics)?;
    Ok(if show_topics {
        format!("<div>{inner}</div>")
    } else {
        inner
    })
}

fn mobile_categories_only(
    cx: &ListContext,
    categories: &[&Value],
    site: &Site,
    show_topics: bool,
) -> Result<String, Unsupported> {
    if categories.is_empty() {
        return Ok(String::new());
    }
    let muting = Muting { cx, site };
    let period = stat_period(categories);
    let with_topics = if show_topics { " with-topics" } else { "" };
    let filtered: Vec<&&Value> = categories.iter().filter(|c| !muting.is_hidden(c)).collect();
    let mut out = String::new();
    if !filtered.is_empty() {
        out.push_str(&format!("<div class=\"category-list{with_topics}\">"));
        for c in &filtered {
            out.push_str(&mobile_card(
                cx,
                &muting,
                c,
                period,
                ListType::Normal,
                show_topics,
            )?);
        }
        out.push_str("</div>");
    }
    let muted_categories: Vec<&&Value> = if categories[0]["parent_category_id"].is_null() {
        categories.iter().filter(|c| muting.has_muted(c)).collect()
    } else {
        Vec::new()
    };
    if !muted_categories.is_empty() {
        let show = filtered.is_empty();
        let toggle = if filtered.is_empty() {
            String::new()
        } else {
            crate::topic_list_view::icon("plus", None)
        };
        out.push_str(&format!(
            "<div class=\"muted-categories\"><a class=\"muted-categories-link\" href><h3 class=\"muted-categories-heading\">{}</h3>{toggle}</a><div class=\"category-list{with_topics}{}\">",
            escape(&t(cx, "categories.muted")),
            if show { "" } else { " hidden" },
        ));
        for c in muted_categories {
            out.push_str(&mobile_card(
                cx,
                &muting,
                c,
                period,
                ListType::Muted,
                show_topics,
            )?);
        }
        out.push_str("</div></div>");
    }
    Ok(out)
}

/// ParentCategoryRow in the mobile view: the category's card.
fn mobile_card(
    cx: &ListContext,
    muting: &Muting,
    c: &Value,
    period: &str,
    list: ListType,
    show_topics: bool,
) -> Result<String, Unsupported> {
    let Some(category) = c["id"].as_i64().and_then(|id| cx.categories.get(&id)) else {
        return Ok(String::new());
    };
    if c["uploaded_logo"].is_object() {
        return Err(Unsupported("category logos on the categories page"));
    }
    let is_muted = muting.styled_muted(category.id, list);
    let mut out = format!(
        "<div class=\"category-list-item category {}\" data-category-id=\"{}\" data-notification-level=\"{}\" style=\"border-color: #{} \"><table class=\"topic-list\"><tbody>",
        if is_muted { "muted" } else { "" },
        category.id,
        notification_level(c["notification_level"].as_i64().unwrap_or(1)),
        category.color
    );
    let url = crate::topic_list_view::category_url(cx, category);
    out.push_str(&format!(
        "<tr><th class=\"main-link\">{}</th></tr>",
        title_link(cx, category)
    ));
    if let Some(e) = c["description_excerpt"].as_str().filter(|e| !e.is_empty()) {
        out.push_str(&format!(
            "<tr class=\"category-description\"><td colspan=\"3\"><div><span>{e}</span></div></td></tr>"
        ));
    }
    if show_topics && !is_muted {
        for topic in featured_topics(c) {
            out.push_str(&mobile_category_topic(cx, topic));
        }
    }
    if muting.shows_grandchildren(category.id) {
        for sub in muting.children(category.id) {
            out.push_str(&mobile_sub_category_row(cx, muting, sub, list)?);
        }
    } else if !muting.subs(c).is_empty() {
        out.push_str(&format!(
            "<tr class=\"subcategories-list\"><td>{}</td></tr>",
            mobile_subcategory_items(cx, muting, c, list)
        ));
    }
    out.push_str("</tbody></table>");
    // statTotal, then the period's stat unless it fell back to all time.
    let all = c["topics_all_time"].as_i64().unwrap_or(0);
    let total = t_count(
        cx,
        "categories.topic_stat_all_time",
        all,
        &[(
            "number",
            &format!("<span class=\"value\">{}</span>", number(all)),
        )],
    );
    out.push_str(&format!(
        "<footer class=\"clearfix category-topics-count\"><div class=\"category-stat\"><a href=\"{url}\">{total}</a></div>"
    ));
    let stat = c[format!("topics_{period}")].as_i64().unwrap_or(0);
    if period != "all" && stat > 0 {
        let unit = t(cx, &format!("categories.topic_stat_unit.{period}"));
        let stat_html = t_count(
            cx,
            "categories.topic_stat",
            stat,
            &[
                (
                    "number",
                    &format!("<span class=\"value\">{}</span>", number(stat)),
                ),
                (
                    "unit",
                    &format!("<span class=\"unit\">{}</span>", escape(&unit)),
                ),
            ],
        );
        out.push_str(&format!(
            "<div class=\"category-stat\"><a href=\"{url}\">{stat_html}</a></div>"
        ));
    }
    out.push_str("</footer></div>");
    Ok(out)
}

/// The mobile SubCategoryItems of `c`'s subcategories in their div, but
/// the ones muted for this list.
fn mobile_subcategory_items(
    cx: &ListContext,
    muting: &Muting,
    c: &Value,
    list: ListType,
) -> String {
    let items: String = muting
        .subs(c)
        .into_iter()
        .filter(|id| !muting.styled_muted(*id, list))
        .filter_map(|id| cx.categories.get(&id))
        .map(|sub| category_badge(cx, sub))
        .collect();
    format!("<div class=\"subcategories\">{items}</div>")
}

/// SubCategoryRow in the mobile view: a subcategory's row in its parent's
/// card, its h4 title link and its own subcategories' links.
fn mobile_sub_category_row(
    cx: &ListContext,
    muting: &Muting,
    sub: &Value,
    list: ListType,
) -> Result<String, Unsupported> {
    let Some(category) = sub["id"].as_i64().and_then(|id| cx.categories.get(&id)) else {
        return Ok(String::new());
    };
    if muting.hidden_in(category.id, list) {
        return Ok(String::new());
    }
    if sub["uploaded_logo"].is_object() {
        return Err(Unsupported("category logos on the categories page"));
    }
    let items = if muting.subs(sub).is_empty() {
        String::new()
    } else {
        mobile_subcategory_items(cx, muting, sub, list)
    };
    Ok(format!(
        "<tr class=\"subcategory-list-item category {}\" data-category-id=\"{}\" style=\"border-color: #{} \"><td>{}<div class=\"subcategories-list\">{items}</div></td></tr>",
        if muting.styled_muted(category.id, list) {
            "muted"
        } else {
            ""
        },
        category.id,
        category.color,
        title_link_in(cx, category, "h4")
    ))
}

/// MobileCategoryTopic: a featured topic's row in a category card.
fn mobile_category_topic(cx: &ListContext, topic: &Value) -> String {
    let id = topic["id"].as_i64().unwrap_or(0);
    let mut classes = String::from("category-topic-link");
    if topic["archived"] == true {
        classes.push_str(" archived");
    }
    // Topic#visited
    let highest = topic["highest_post_number"].as_i64().unwrap_or(0);
    if topic["last_read_post_number"]
        .as_i64()
        .is_some_and(|read| read >= highest)
    {
        classes.push_str(" visited");
    }
    let url = crate::topic_list_view::last_unread_url(cx, topic);
    // topicLinkHTML
    let title = crate::topic_list_view::emoji_unescape(
        s(&topic["fancy_title"]),
        &cx.settings.emojis,
        cx.base_path,
    );
    let unseen = if topic["unseen"] == true {
        " <span class=\"badge-notification new-topic\"></span>"
    } else {
        ""
    };
    // coldAgeClass and ageWithTooltip of last_posted_at
    let age = match date(&topic["last_posted_at"]) {
        Some(at) => {
            let days = (cx.now - at).num_milliseconds() as f64 / 86_400_000.0;
            let [low, medium, high] = cx.settings.cold_age_days;
            let cold = if days > high {
                " coldmap-high"
            } else if days > medium {
                " coldmap-med"
            } else if days > low {
                " coldmap-low"
            } else {
                ""
            };
            format!(
                "<span class=\"age{cold}\"><span class=\"relative-date\"{} data-time=\"{}\" data-format=\"tiny\">{}</span></span>",
                crate::viewer_dates::long_title(cx, at),
                at.timestamp_millis(),
                escape(&relative_age_tiny(cx, at))
            )
        }
        None => "<span class=\"age\"></span>".to_string(),
    };
    // PostCountOrBadges, badges enabled
    let count = if topic["unread_posts"].as_i64().unwrap_or(0) > 0 {
        crate::topic_list_view::topic_post_badges(cx, topic, &url)
    } else {
        crate::topic_list_view::replies_div(cx, topic)
    };
    format!(
        "<tr class=\"{classes}\"><td class=\"main-link\"><div class=\"topic-inset\"><span class=\"topic-statuses\">{}</span> <a href=\"{url}\" class=\"title\" data-topic-id=\"{id}\">{title}</a>{unseen} {age}</div></td><td class=\"num posts\">{count}</td></tr>",
        crate::topic_list_view::topic_statuses_with(cx, topic, true)
    )
}

/// `dDirSpan` of trusted HTML.
fn dir_span(cx: &ListContext, html: &str) -> String {
    if cx.settings.support_mixed_text_direction {
        format!("<span dir=\"auto\">{html}</span>")
    } else {
        format!("<span>{html}</span>")
    }
}

/// CategoriesBoxes, or with `with_topics` CategoriesBoxesWithTopics, from
/// the category list document; `with_logo`, the ids of categories with an
/// uploaded logo.
pub fn render_boxes(
    cx: &ListContext,
    category_list: &Value,
    site: &Site,
    with_logo: &[i64],
    with_topics: bool,
) -> Result<String, Unsupported> {
    // CategoryList.categoriesFrom: the top level only.
    let categories: Vec<(&Value, &ListCategory)> = category_list["category_list"]["categories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["parent_category_id"].is_null())
        .filter_map(|c| Some((c, cx.categories.get(&c["id"].as_i64()?)?)))
        .collect();
    let muting = Muting { cx, site };
    let logo = |id: i64| -> Result<(), Unsupported> {
        if with_logo.contains(&id) {
            return Err(Unsupported("category logos on the categories page"));
        }
        Ok(())
    };
    let mut boxes = String::new();
    let mut any_subcategories = false;
    for (c, category) in &categories {
        logo(category.id)?;
        let is_muted = muting.is_muted(category.id);
        let url = crate::topic_list_view::category_url(cx, category);
        let level = notification_level(c["notification_level"].as_i64().unwrap_or(1));
        let heading = format!(
            "<div class=\"category-box-heading\"><a class=\"parent-box-link\" href=\"{url}\"><h3>{}</h3></a></div>",
            crate::topic_list_view::category_badge_any(cx, category, false, false)
        );
        let class = format!(
            "category category-box category-box-{}{}",
            escape(&category.slug),
            if is_muted { " muted" } else { "" }
        );
        let style = format!("--category-badge-color: #{};", category.color);
        if with_topics {
            boxes.push_str(&format!(
                "<div class=\"{class}\" data-notification-level=\"{level}\" style=\"{style}\"><div class=\"category-box-inner\">{heading}"
            ));
            if !is_muted {
                boxes.push_str("<div class=\"featured-topics\">");
                let topics: Vec<&Value> = c["topics"].as_array().into_iter().flatten().collect();
                if !topics.is_empty() {
                    boxes.push_str("<ul>");
                    for topic in topics {
                        boxes.push_str(&boxes_topic(cx, topic));
                    }
                    boxes.push_str("</ul>");
                }
                boxes.push_str("</div>");
            }
            boxes.push_str("</div></div>");
            continue;
        }
        let subs: Vec<&ListCategory> = muting
            .subs(c)
            .into_iter()
            .filter_map(|id| cx.categories.get(&id))
            .collect();
        any_subcategories |= !subs.is_empty();
        boxes.push_str(&format!(
            "<div class=\"{class}\" data-category-id=\"{}\" data-notification-level=\"{level}\" data-url=\"{url}\" style=\"{style}\"><div class=\"category-box-inner\">",
            category.id
        ));
        if !is_muted {
            boxes.push_str("<div class=\"category-logo\"></div>");
        }
        boxes.push_str(&format!("<div class=\"category-details\">{heading}"));
        if !is_muted {
            boxes.push_str(&format!(
                "<div class=\"description\"><div>{}</div></div>",
                dir_span(cx, s(&c["description_excerpt"]))
            ));
            if muting.shows_grandchildren(category.id) {
                // hasGrandchildren: each subcategory a box of its own, its
                // children's links but the muted ones.
                for sub in muting.children(category.id) {
                    let Some(sub_category) =
                        sub["id"].as_i64().and_then(|id| cx.categories.get(&id))
                    else {
                        continue;
                    };
                    logo(sub_category.id)?;
                    boxes.push_str(&format!(
                        "<div class=\"subcategory with-subcategories no-logo\" data-category-id=\"{}\" data-notification-level=\"{}\" style=\"border-color: #{} \"><div class=\"subcategory-box-inner\">{}",
                        sub_category.id,
                        notification_level(sub["notification_level"].as_i64().unwrap_or(1)),
                        sub_category.color,
                        title_link_in(cx, sub_category, "h4")
                    ));
                    let grandchildren = muting.subs(sub);
                    if !grandchildren.is_empty() {
                        boxes.push_str("<div class=\"subcategories\">");
                        for g in grandchildren {
                            if muting.is_muted(g) {
                                continue;
                            }
                            if let Some(g) = cx.categories.get(&g) {
                                boxes.push_str(&format!(
                                    "<span class=\"subcategory\">{}</span>",
                                    category_badge_html(cx, g, true, true)
                                ));
                            }
                        }
                        boxes.push_str("</div>");
                    }
                    boxes.push_str("</div></div>");
                }
            } else if !subs.is_empty() {
                // `a.subcategory` holds the linked badge, an a inside an a
                // that the parser would split: categories.html moves the
                // badge in.
                boxes.push_str("<div class=\"subcategories\">");
                for sub in subs {
                    logo(sub.id)?;
                    boxes.push_str(&format!(
                        "<a class=\"subcategory\" href=\"{}\"></a>{}",
                        crate::topic_list_view::category_url(cx, sub),
                        category_badge_html(cx, sub, true, true)
                    ));
                }
                boxes.push_str("</div>");
            }
        }
        boxes.push_str("</div></div></div>");
    }
    Ok(if with_topics {
        format!("<section class=\"category-boxes-with-topics no-logos\">{boxes}</section>")
    } else {
        format!(
            "<section class=\"category-boxes no-logos{}\">{boxes}</section>",
            if any_subcategories {
                " with-subcategories"
            } else {
                ""
            }
        )
    })
}

/// CategoriesBoxesTopic: the topic's status icon and its link.
fn boxes_topic(cx: &ListContext, topic: &Value) -> String {
    let icon = if topic["pinned"] == true {
        "thumbtack"
    } else if topic["closed"] == true || topic["archived"] == true {
        // `category.restricted`
        "lock"
    } else {
        "far-file-lines"
    };
    format!(
        "<li data-topic-id=\"{}\">{} <a class=\"title\" href=\"{}\">{}</a></li>",
        topic["id"].as_i64().unwrap_or(0),
        crate::topic_list_view::icon(icon, None),
        crate::topic_list_view::last_unread_url(cx, topic),
        fancy_title(cx, topic)
    )
}

/// CategoriesTopicList for the column's filter.
fn topics_column(cx: &ListContext, doc: &Value, column: TopicsColumn) -> String {
    let filter = column.filter();
    let topics: Vec<&Value> = doc["topic_list"]["topics"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let users: Vec<&Value> = doc["users"].as_array().into_iter().flatten().collect();
    let mut out = format!(
        "<div class=\"{filter}-topic-list\"><div aria-level=\"2\" class=\"table-heading\" role=\"heading\">{}</div>",
        escape(&t(cx, &format!("filters.{filter}.title")))
    );
    if topics.is_empty() {
        out.push_str(&format!(
            "<div class=\"no-topics\"><h3>{}</h3></div></div>",
            escape(&t(cx, &format!("topics.none.{filter}")))
        ));
        return out;
    }
    for topic in topics {
        out.push_str(&latest_item(cx, topic, &users));
    }
    let order = if column == TopicsColumn::LatestCreated {
        "?order=created"
    } else {
        ""
    };
    out.push_str(&format!(
        "<div class=\"more-topics\"><a class=\"btn btn-default pull-right\" href=\"{}/{filter}{order}\">{}</a></div></div>",
        cx.base_path,
        escape(&t(cx, "more"))
    ));
    out
}

/// LatestTopicListItem
fn latest_item(cx: &ListContext, topic: &Value, users: &[&Value]) -> String {
    let base = cx.base_path;
    let id = topic["id"].as_i64().unwrap_or(0);
    let slug = match s(&topic["slug"]).trim() {
        "" => "topic",
        slug => slug,
    };
    let url = format!("{base}/t/{slug}/{id}");
    let flag = |name: &str| topic[name] == true;
    let category = topic["category_id"]
        .as_i64()
        .and_then(|cid| cx.categories.get(&cid));

    let mut classes = vec!["latest-topic-list-item".to_string()];
    for tag in topic["tags"].as_array().into_iter().flatten() {
        let name = tag
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| s(&tag["name"]).to_string());
        classes.push(format!("tag-{name}"));
    }
    if let Some(c) = category {
        // fullSlug: the parent's slug first.
        let full = match c.parent_id.and_then(|p| cx.categories.get(&p)) {
            Some(p) => format!("{}-{}", p.slug, c.slug),
            None => c.slug.clone(),
        };
        classes.push(format!("category-{full}"));
    }
    for (name, class) in [
        ("liked", "liked"),
        ("archived", "archived"),
        ("bookmarked", "bookmarked"),
        ("pinned", "pinned"),
        ("closed", "closed"),
    ] {
        if flag(name) {
            classes.push(class.to_string());
        }
    }
    // Topic#visited: >= for deleted posts at the end of the topic.
    let highest = topic["highest_post_number"].as_i64().unwrap_or(1);
    let visited = topic["last_read_post_number"]
        .as_i64()
        .is_some_and(|read| read >= highest);
    if visited {
        classes.push("visited".to_string());
    }

    // lastPosterUser: the poster marked "latest", else the first.
    let posters: Vec<&Value> = topic["posters"].as_array().into_iter().flatten().collect();
    let last = posters
        .iter()
        .find(|p| s(&p["extras"]).split(' ').any(|e| e == "latest"))
        .or(posters.first())
        .and_then(|p| {
            let uid = p["user_id"].as_i64()?;
            users
                .iter()
                .find(|u| u["id"].as_i64() == Some(uid))
                .copied()
        });
    let poster = last
        .map(|u| {
            let username = s(&u["username"]);
            let template = s(&u["avatar_template"]);
            let src = if template.starts_with('/') && !template.starts_with("//") {
                format!("{base}{}", template.replace("{size}", "48"))
            } else {
                template.replace("{size}", "48")
            };
            format!(
                "<a aria-label=\"{}\" data-user-card=\"{user}\" href=\"{base}/u/{}\" tabindex=\"0\"><img alt=\"\" width=\"48\" height=\"48\" src=\"{}\" class=\"avatar\" title=\"{user}\"></a>",
                escape(&t_with(cx, "user.profile_possessive", &[("username", username)])),
                escape(&username.to_lowercase()),
                escape(&src),
                user = escape(username),
            )
        })
        .unwrap_or_default();

    // dTopicLink: to the first unread post, saying a visited topic is
    // read to screen readers; then TopicPostBadges to the same post.
    let last_unread_url = crate::topic_list_view::last_unread_url(cx, topic);
    let mut title_html =
        crate::topic_list_view::emoji_unescape(s(&topic["fancy_title"]), &cx.settings.emojis, base);
    if visited {
        title_html.push_str(&format!(
            "<span class=\"sr-only\">&nbsp;{}</span>",
            escape(&t(cx, "topic.sr_read"))
        ));
    }
    let featured = match crate::topic_list_view::featured_link(cx, topic) {
        link if link.is_empty() => link,
        link => format!(" &nbsp;{link} "),
    };
    let badges = crate::topic_list_view::topic_post_badges(cx, topic, &last_unread_url);
    let tags = tags_html(
        cx,
        topic,
        s(&topic["title"]),
        &crate::topic_list_view::tags_callbacks(cx, topic),
    );
    let category_link = category.map(|c| category_badge(cx, c)).unwrap_or_default();

    // ItemRepliesCell
    let posts_count = topic["posts_count"].as_i64().unwrap_or(0);
    let replies = posts_count - 1;
    // lastPostUrl and bumpedAtTitle
    let created = date(&topic["created_at"]);
    let bumped = date(&topic["bumped_at"]).or(created);
    let bumped_title = match (created, bumped) {
        (Some(c), Some(b)) => crate::topic_list_view::bumped_at_title(cx, c, b),
        _ => " title=\"\"".to_string(),
    };
    let age = bumped
        .map(|b| {
            format!(
                "<span class=\"relative-date\" data-time=\"{}\" data-format=\"tiny\">{}</span>",
                b.timestamp_millis(),
                escape(&relative_age_tiny(cx, b))
            )
        })
        .unwrap_or_default();

    format!(
        "<div class=\"{}\" data-topic-id=\"{id}\"><div class=\"topic-poster\">{poster}</div>\
         <div class=\"main-link\"><div class=\"top-row\"><span class=\"topic-statuses\">{}</span> <a href=\"{last_unread_url}\" class=\"title\" data-topic-id=\"{id}\">{title_html}</a>{featured}{badges}</div>\
         <div class=\"bottom-row\">{category_link}{tags}</div></div>\
         <div class=\"topic-stats\"><div class=\"num posts-map posts topic-list-data\"><a aria-label=\"{}\" class=\"badge-posts\" href=\"{url}/1\"><span class=\"number\">{}</span></a></div>\
         <div class=\"topic-last-activity\"><a href=\"{url}/{highest}\"{bumped_title}>{age}</a></div></div></div>",
        classes.join(" "),
        topic_statuses(cx, topic),
        escape(&t_count(cx, "topic.reply_count_link", replies, &[])),
        number(replies),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stat_period_needs_two_thirds() {
        let a = json!({"topics_week": 3, "topics_month": 3});
        let b = json!({"topics_week": 1, "topics_month": 1});
        let c = json!({"topics_week": 0, "topics_month": 0});
        assert_eq!(stat_period(&[&a, &b, &c]), "week");
        assert_eq!(stat_period(&[&a, &c, &c]), "all");
    }
}
