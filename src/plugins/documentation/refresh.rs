//! Topic mode: the index read from its topic's first post
//! (DocIndexTopicParser) by IndexStructureRefresher, which the
//! documentation_refresh_index job runs; and the events that enqueue it
//! or drop the index (HandlePostChanges, HandleTopicChanges).

use html5ever::tendril::TendrilSink;
use html5ever::{ParseOpts, local_name, namespace_url, ns, parse_fragment};
use markup5ever_rcdom::{Handle, NodeData, RcDom};
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::{Ctx, Index, sidebar_visible};
use crate::AppError;

/// A section the parser found: its heading (None for links before any)
/// and its links' text and href.
#[derive(Debug, Clone, PartialEq)]
pub struct RawSection {
    pub text: Option<String>,
    pub links: Vec<(String, Option<String>)>,
}

fn element_name(node: &Handle) -> Option<&str> {
    match &node.data {
        NodeData::Element { name, .. } => Some(&name.local),
        _ => None,
    }
}

fn attribute(node: &Handle, attr: &str) -> Option<String> {
    match &node.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .find(|a| &*a.name.local == attr)
            .map(|a| a.value.to_string()),
        _ => None,
    }
}

fn text(node: &Handle) -> String {
    fn collect(node: &Handle, out: &mut String) {
        match &node.data {
            NodeData::Text { contents } => out.push_str(&contents.borrow()),
            _ => {
                for child in node.children.borrow().iter() {
                    collect(child, out);
                }
            }
        }
    }
    let mut out = String::new();
    collect(node, &mut out);
    out
}

/// Ruby's `strip` (ASCII whitespace and NUL).
fn strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
}

/// `DocIndexTopicParser.new(cooked).sections`: None when no section has
/// links.
pub fn parse_sections(cooked: &str) -> Option<Vec<RawSection>> {
    let context = html5ever::QualName::new(None, ns!(html), local_name!("body"));
    let dom = parse_fragment(RcDom::default(), ParseOpts::default(), context, vec![])
        .from_utf8()
        .read_from(&mut cooked.as_bytes())
        .expect("reading from a byte slice cannot fail");
    // The fragment's nodes sit under its <html> element.
    let roots: Vec<Handle> = dom
        .document
        .children
        .borrow()
        .iter()
        .flat_map(|html| html.children.borrow().clone())
        .collect();
    let mut sections: Vec<RawSection> = Vec::new();
    for node in roots {
        match element_name(&node) {
            Some("h1" | "h2" | "h3" | "h4" | "h5" | "h6") => sections.push(RawSection {
                text: Some(strip(&text(&node)).to_string()),
                links: Vec::new(),
            }),
            Some("ol" | "ul") => {
                for item in node.children.borrow().iter() {
                    if element_name(item) == Some("li") {
                        add_link(&mut sections, item);
                    }
                }
            }
            _ => {}
        }
    }
    let valid: Vec<RawSection> = sections
        .into_iter()
        .filter(|s| !s.links.is_empty())
        .collect();
    (!valid.is_empty()).then_some(valid)
}

fn add_link(sections: &mut Vec<RawSection>, item: &Handle) {
    let nodes = item.children.borrow();
    let Some(at) = nodes.iter().rposition(|n| element_name(n) == Some("a")) else {
        return;
    };
    let anchor = &nodes[at];
    let before: String = nodes[..at].iter().map(text).collect();
    let before = strip(&before);
    let title = match before.strip_suffix(':') {
        Some(chopped) if !before.is_empty() => chopped.to_string(),
        _ => strip(&text(anchor)).to_string(),
    };
    if crate::ruby::is_blank(&title) {
        return;
    }
    if sections.is_empty() {
        sections.push(RawSection {
            text: None,
            links: Vec::new(),
        });
    }
    if let Some(last) = sections.last_mut() {
        last.links.push((title, attribute(anchor, "href")));
    }
}

/// `IndexStructureRefresher.call(params: {category_id:})`, in the job's
/// transaction. Nothing happens unless the index is in topic mode.
pub async fn refresh_index(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    category_id: i64,
) -> Result<(), AppError> {
    super::lock_categories(&mut *conn, &[category_id]).await?;
    let Some(index) = Index::load(&mut *conn, &ctx.urls, category_id).await? else {
        return Ok(());
    };
    if !index.mode_topic() {
        return Ok(());
    }
    if !index.sidebar_available() {
        super::writes::destroy_index(&mut *conn, index.row.id).await?;
        super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
        return Ok(());
    }
    let topic_id = index.row.index_topic_id.unwrap_or(0);
    let cooked: Option<String> = sqlx::query_scalar(
        "SELECT cooked FROM posts WHERE topic_id = $1::bigint AND post_number = 1 AND deleted_at IS NULL",
    )
    .bind(topic_id)
    .fetch_optional(&mut *conn)
    .await?;
    // require_index_topic_body: a failure, the transaction rolled back.
    let Some(cooked) = cooked.filter(|c| !crate::ruby::is_blank(c)) else {
        return Ok(());
    };
    let raw = parse_sections(&cooked).unwrap_or_default();
    let linked_ids: Vec<i64> = raw
        .iter()
        .flat_map(|s| s.links.iter())
        .filter_map(|(_, href)| href.as_deref().and_then(|h| ctx.urls.topic_id(h)))
        .collect();
    let linked = super::topics(&mut *conn, &linked_ids).await?;
    sqlx::query(
        "DELETE FROM doc_categories_sidebar_links WHERE sidebar_section_id IN \
           (SELECT id FROM doc_categories_sidebar_sections WHERE index_id = $1)",
    )
    .bind(index.row.id)
    .execute(&mut *conn)
    .await?;
    sqlx::query("DELETE FROM doc_categories_sidebar_sections WHERE index_id = $1")
        .bind(index.row.id)
        .execute(&mut *conn)
        .await?;
    let mut position = 0;
    for section in &raw {
        let links: Vec<(String, String, Option<i64>)> = section
            .links
            .iter()
            .filter_map(|(link_text, href)| {
                let href = href.clone().filter(|h| !crate::ruby::is_blank(h))?;
                let target = ctx
                    .urls
                    .topic_id(&href)
                    .and_then(|id| linked.get(&id))
                    .filter(|t| !t.trashed && sidebar_visible(t, category_id));
                let explicit = !crate::ruby::is_blank(link_text) && *link_text != href;
                let text = if explicit {
                    link_text.clone()
                } else {
                    target
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| href.clone())
                };
                Some((text, href, target.map(|t| t.id)))
            })
            .collect();
        if links.is_empty() {
            continue;
        }
        let section_id: i64 = sqlx::query_scalar(
            "INSERT INTO doc_categories_sidebar_sections (index_id, title, position, auto_index, created_at, updated_at) \
             VALUES ($1, $2, $3, false, now(), now()) RETURNING id",
        )
        .bind(index.row.id)
        .bind(&section.text)
        .bind(position)
        .fetch_one(&mut *conn)
        .await?;
        position += 1;
        for (link_position, (text, href, topic_id)) in links.iter().enumerate() {
            sqlx::query(
                "INSERT INTO doc_categories_sidebar_links \
                   (sidebar_section_id, title, href, position, topic_id, auto_indexed, created_at, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, false, now(), now())",
            )
            .bind(section_id)
            .bind(text)
            .bind(href)
            .bind(link_position as i32)
            .bind(topic_id)
            .execute(&mut *conn)
            .await?;
        }
    }
    sqlx::query("UPDATE doc_categories_indexes SET updated_at = now() WHERE id = $1")
        .bind(index.row.id)
        .execute(&mut *conn)
        .await?;
    super::publish_sidebar_changes(&mut *conn, ctx, &[category_id]).await?;
    Ok(())
}

/// The category whose topic-mode index is this topic, if any
/// (`doc_index_topic?`).
async fn index_category_of_topic(
    conn: &mut PgConnection,
    topic_id: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT category_id FROM doc_categories_indexes WHERE index_topic_id = $1 AND index_topic_id > 0",
    )
    .bind(topic_id)
    .fetch_optional(conn)
    .await
}

/// HandlePostChanges, `:post_edited`: a cooked change of an index topic's
/// first post refreshes its index; a topic moved between categories has
/// its auto-indexed links reconsidered and an index topic moved in or out
/// of its category refreshes that index.
pub async fn post_edited(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    topic_id: i64,
    post_number: i32,
    cooked_changed: bool,
    category_change: Option<(Option<i64>, Option<i64>)>,
) -> Result<(), AppError> {
    if !super::enabled(settings)? {
        return Ok(());
    }
    let current: Option<i64> =
        sqlx::query_scalar::<_, Option<i32>>("SELECT category_id FROM topics WHERE id = $1::bigint")
            .bind(topic_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten()
            .map(i64::from);
    let index_category = index_category_of_topic(&mut *conn, topic_id).await?;
    let is_index_of = |category: Option<i64>| category.is_some() && category == index_category;
    if post_number == 1 && cooked_changed && is_index_of(current) {
        return enqueue_refresh(conn, current.unwrap_or(0)).await;
    }
    let Some((previous, next)) = category_change else {
        return Ok(());
    };
    if previous.is_some() {
        enqueue_auto_index(conn, "remove", topic_id).await?;
    }
    if current.is_some() && next == current && is_index_of(current) {
        return enqueue_refresh(conn, current.unwrap_or(0)).await;
    }
    if let Some(previous) = previous
        && is_index_of(Some(previous))
    {
        enqueue_refresh(&mut *conn, previous).await?;
    }
    if next.is_some() {
        enqueue_auto_index(conn, "add", topic_id).await?;
    }
    Ok(())
}

async fn enqueue_refresh(conn: &mut PgConnection, category_id: i64) -> Result<(), AppError> {
    crate::jobs::enqueue(
        conn,
        super::REFRESH_INDEX_JOB,
        json!({ "category_id": category_id }),
    )
    .await?;
    Ok(())
}

pub(crate) async fn enqueue_auto_index(
    conn: &mut PgConnection,
    action: &str,
    topic_id: i64,
) -> Result<(), sqlx::Error> {
    crate::jobs::enqueue(
        conn,
        super::AUTO_INDEX_JOB,
        json!({ "action": action, "topic_id": topic_id }),
    )
    .await?;
    Ok(())
}

/// HandleTopicChanges, `:topic_trashed`: an index topic's index goes
/// (CategoryIndexManager with the topic expected).
pub async fn topic_trashed(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    topic_id: i64,
) -> Result<(), AppError> {
    let Some(category_id) = index_category_of_topic(&mut *conn, topic_id).await? else {
        return Ok(());
    };
    super::writes::manage_index(conn, ctx, category_id, &Value::Null, Some(topic_id), None).await?;
    Ok(())
}

/// `args[name]`, InvalidParameters when blank.
fn required(args: &Value, name: &str) -> Result<i64, AppError> {
    match &args[name] {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| crate::Unsupported("a fractional documentation job argument").into()),
        Value::String(s) if !crate::ruby::is_blank(s) => Ok(crate::ruby::to_i(s)),
        _ => Err(super::Raise::InvalidParameters(name.to_string()).into()),
    }
}

/// The plugin's jobs (and the standalone plugin's names for them).
pub async fn run_job(state: &crate::AppState, name: &str, args: &Value) -> Result<(), AppError> {
    let mut tx = state.pool.begin().await?;
    let settings = crate::site_settings::SiteSettings::load(
        &mut tx,
        &state.site_setting_defs,
        &state.config.globals,
    )
    .await?;
    let ctx = Ctx::of(state, &settings)?;
    match name {
        super::REFRESH_INDEX_JOB | super::LEGACY_REFRESH_INDEX_JOB => {
            let category_id = required(args, "category_id")?;
            refresh_index(&mut tx, &ctx, category_id).await?;
        }
        super::AUTO_INDEX_JOB | super::LEGACY_AUTO_INDEX_JOB => {
            let action = args["action"].as_str().unwrap_or("");
            match action {
                "add" => {
                    let id = required(args, "topic_id")?;
                    super::auto_index::add_topic(&mut tx, &ctx, id).await?;
                }
                "remove" => {
                    let id = required(args, "topic_id")?;
                    super::auto_index::remove_topic(&mut tx, &ctx, id).await?;
                }
                "sync" => {
                    let id = required(args, "index_id")?;
                    super::auto_index::sync(&mut tx, &ctx, id).await?;
                }
                _ => return Err(super::Raise::InvalidParameters("action".into()).into()),
            }
        }
        _ => return Err(crate::Unsupported("an unknown documentation job").into()),
    }
    tx.commit().await?;
    Ok(())
}

pub const JOBS: [&str; 4] = [
    super::REFRESH_INDEX_JOB,
    super::LEGACY_REFRESH_INDEX_JOB,
    super::AUTO_INDEX_JOB,
    super::LEGACY_AUTO_INDEX_JOB,
];

#[cfg(test)]
mod tests {
    use super::*;

    type Links = Vec<(String, Option<String>)>;

    fn links(sections: &[RawSection]) -> Vec<(Option<String>, Links)> {
        sections
            .iter()
            .map(|s| (s.text.clone(), s.links.clone()))
            .collect()
    }

    #[test]
    fn headings_start_sections() {
        let cooked = "<h2>Start</h2>\n<ul>\n<li><a href=\"/t/a/1\">A</a></li>\n<li>Guide: <a href=\"/t/b/2\">b</a></li>\n</ul>\n<h2>Empty</h2>";
        assert_eq!(
            links(&parse_sections(cooked).unwrap()),
            vec![(
                Some("Start".into()),
                vec![
                    ("A".into(), Some("/t/a/1".into())),
                    ("Guide".into(), Some("/t/b/2".into()))
                ]
            )]
        );
    }

    #[test]
    fn links_before_a_heading_get_a_root_section() {
        let cooked = "<ol><li>plain</li><li><a href=\"https://e.com\">E</a></li></ol>";
        assert_eq!(
            links(&parse_sections(cooked).unwrap()),
            vec![(None, vec![("E".into(), Some("https://e.com".into()))])]
        );
    }

    #[test]
    fn no_links_no_sections() {
        assert_eq!(parse_sections("<p>hello</p>"), None);
    }
}
