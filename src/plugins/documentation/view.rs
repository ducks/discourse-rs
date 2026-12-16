//! The docs sidebar panel (DocCategorySidebarPanel, `discourse-docs-sidebar`):
//! while a page shows a category whose index, or its nearest ancestor's,
//! has links, the sidebar shows that index in place of the forum's
//! sections, in separated mode with its header (Back to Forum, the
//! toggle for every section and the links' filter). static/js/
//! docs-sidebar.js filters the links.

use serde_json::Value;

use crate::i18n::I18n;
use crate::topic_list_view::{escape, icon};

/// SIDEBAR_DOCS_PANEL
pub const PANEL_KEY: &str = "discourse-docs-sidebar";

fn t(i18n: &I18n, key: &str) -> String {
    escape(i18n.t(&format!("js.{key}")).unwrap_or(key))
}

/// `unicodeSlugify`
pub fn unicode_slugify(s: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let lowered = s.trim().to_lowercase();
    let stripped: String = lowered
        .nfd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .filter(|c| c.is_alphanumeric() || c.is_whitespace() || *c == '-')
        .collect();
    let mut out = String::new();
    let mut dash = false;
    for c in stripped.chars() {
        let c = if c.is_whitespace() { '-' } else { c };
        if c == '-' {
            if !dash {
                out.push('-');
            }
            dash = true;
        } else {
            out.push(c);
            dash = false;
        }
    }
    out.trim_matches('-').to_string()
}

/// `uniqueName`: the second use of a name gets `--2`, and so on.
fn unique_name(name: String, seen: &mut std::collections::HashMap<String, usize>) -> String {
    let count = seen.entry(name.clone()).or_insert(0);
    *count += 1;
    if *count == 1 {
        name
    } else {
        format!("{name}--{count}")
    }
}

/// DocCategorySidebarSectionLink#currentWhen: the link is the topic the
/// page shows (`/t/slug/id`, `/t/slug` or `/t/id`).
fn current(href: &str, base_path: &str, topic: Option<(&str, i64)>) -> bool {
    let Some((slug, id)) = topic else {
        return false;
    };
    if href.contains("://") || href.starts_with("//") {
        return false;
    }
    let path = href.split(['?', '#']).next().unwrap_or("");
    let path = path.strip_prefix(base_path).unwrap_or(path);
    path == format!("/t/{slug}/{id}") || path == format!("/t/{slug}") || path == format!("/t/{id}")
}

struct Cx<'a> {
    i18n: &'a I18n,
    base_path: &'a str,
    topic: Option<(&'a str, i64)>,
}

fn link_html(
    cx: &Cx,
    section_name: &str,
    data: &Value,
    names: &mut std::collections::HashMap<String, usize>,
) -> (String, bool) {
    let text = data["text"].as_str().unwrap_or("");
    let href = data["href"].as_str().unwrap_or("");
    let name = unique_name(format!("{section_name}___{}", unicode_slugify(text)), names);
    let active = current(href, cx.base_path, cx.topic);
    let keywords = text.to_lowercase();
    let html = format!(
        "<li class=\"sidebar-section-link-wrapper\" data-list-item-name=\"{n}\"><a class=\"{}sidebar-section-link sidebar-row docs-sidebar-nav-link\" title=\"{t}\" data-link-name=\"{n}\" data-keywords=\"{}\" href=\"{}\"><span class=\"sidebar-section-link-content-text\">{t}</span></a></li>",
        if active { "active " } else { "" },
        escape(&keywords),
        escape(href),
        n = escape(&name),
        t = escape(text),
    );
    (html, active)
}

/// A section (prepareDocsSection) and its nested items, `name` its key;
/// whether it holds the page's link.
fn section_html(cx: &Cx, name: &str, config: &Value) -> (String, bool) {
    let text = config["text"].as_str().unwrap_or("");
    let mut content = String::new();
    let mut has_active = false;
    let mut link_names = std::collections::HashMap::new();
    if let Some(items) = config["items"].as_array() {
        let mut child_names = std::collections::HashMap::new();
        for item in items {
            if item["type"] == "section" {
                let child = section_name(item, &mut child_names);
                let (html, active) = section_html(cx, &format!("{name}/{child}"), item);
                has_active |= active;
                content.push_str(&format!("<li class=\"sidebar-section-nested\">{html}</li>"));
            } else {
                let (html, active) = link_html(cx, name, item, &mut link_names);
                has_active |= active;
                content.push_str(&html);
            }
        }
    } else {
        for link in config["links"].as_array().into_iter().flatten() {
            let (html, active) = link_html(cx, name, link, &mut link_names);
            has_active |= active;
            content.push_str(&html);
        }
    }
    // hideSectionHeader without a title; never collapsed by default.
    let header = (!text.is_empty()).then_some(text);
    let html = crate::sidebar::section_html_state(name, header, "", &content, true, "", cx.i18n);
    (html, has_active)
}

fn section_name(config: &Value, seen: &mut std::collections::HashMap<String, usize>) -> String {
    let text = config["text"].as_str().unwrap_or("");
    let base = if text.is_empty() {
        format!("{PANEL_KEY}::root")
    } else {
        format!("{PANEL_KEY}__{}", unicode_slugify(text))
    };
    unique_name(base, seen)
}

/// The panel's sections and footer: the header, then each section.
/// `topic` is the shown topic's slug and id, for the current link.
pub fn panel(
    i18n: &I18n,
    base_path: &str,
    sections: &Value,
    topic: Option<(&str, i64)>,
    color_selector: &str,
    attrs: &str,
) -> String {
    let cx = Cx {
        i18n,
        base_path,
        topic,
    };
    let mut out = format!("<div class=\"sidebar-sections {PANEL_KEY}-panel\"{attrs}>");
    out.push_str("<div class=\"sidebar-panel-header\"><div class=\"sidebar-panel-header__row\">");
    out.push_str(&format!(
        "<a class=\"sidebar-sections__back-to-forum\" href=\"{base_path}/\">{}<span>{}</span></a>",
        icon("arrow-left", None),
        t(i18n, "sidebar.back_to_forum")
    ));
    out.push_str(&format!(
        "<button class=\"btn no-text btn-icon btn-transparent sidebar-toggle-all-sections\" title=\"{c}\" type=\"button\" data-expand-title=\"{e}\" data-collapse-title=\"{c}\">{}<span aria-hidden=\"true\"> &#8203; </span></button>",
        icon("angles-up", None),
        e = t(i18n, "sidebar.expand_all_sections"),
        c = t(i18n, "sidebar.collapse_all_sections"),
    ));
    out.push_str("</div><div class=\"sidebar-panel-header__row\">");
    out.push_str(&format!(
        "<div class=\"sidebar-filter\"><div class=\"sidebar-filter__input-container\"><input class=\"sidebar-filter__input\" enterkeyhint=\"done\" placeholder=\"{}\" type=\"text\" value=\"\"></div></div>",
        t(i18n, "sidebar.filter_links")
    ));
    out.push_str("</div>");
    // FilterNoResults, shown by docs-sidebar.js.
    out.push_str(&format!(
        "<div class=\"sidebar-no-results docs-sidebar-no-results\" hidden><h4 class=\"sidebar-no-results__title\">{}</h4><p class=\"sidebar-no-results__description\"></p></div>",
        t(i18n, "sidebar.no_results.title")
    ));
    out.push_str("</div>");
    let mut names = std::collections::HashMap::new();
    for config in sections.as_array().into_iter().flatten() {
        let name = section_name(config, &mut names);
        out.push_str(&section_html(&cx, &name, config).0);
    }
    out.push_str("</div>");
    out.push_str(&crate::sidebar::footer(i18n, false, color_selector));
    out
}

/// The no-results description's template (`filter.no_results.description`
/// with the category's search filter), for docs-sidebar.js to fill.
pub fn no_results_attrs(
    i18n: &I18n,
    base_path: &str,
    category: &Value,
    parent: Option<&Value>,
) -> String {
    let filter = match parent {
        Some(p) => format!(
            "#{}:{}",
            p["slug"].as_str().unwrap_or(""),
            category["slug"].as_str().unwrap_or("")
        ),
        None => format!("#{}", category["slug"].as_str().unwrap_or("")),
    };
    format!(
        " data-category-filter=\"{}\" data-search-path=\"{base_path}/search\" data-no-results=\"{}\"",
        escape(&filter),
        escape(
            i18n.t("js.documentation.sidebar.filter.no_results.description")
                .unwrap_or("")
        )
    )
}

/// The category editor's Documentation tab (DocCategoryIndexSettings with
/// DocCategoryIndexTab): the sidebar structure's mode (disabled, an index
/// topic or the editor) and, in the editor, its sections and links.
/// static/js/doc-index-editor.js draws and edits it from the data here
/// and category-edit.js sends it with the category.
pub fn editor_tab(i18n: &I18n, category: &Value, admin: bool, editor_enabled: bool) -> String {
    if !admin {
        return format!(
            "<div class=\"doc-category-index-tab\"><p>{}</p></div>",
            t(i18n, "documentation.setup.admin_only")
        );
    }
    let sections = if category["doc_index_editor_sections"].is_null() {
        category["doc_category_index"].clone()
    } else {
        category["doc_index_editor_sections"].clone()
    };
    let key = "documentation.category_settings.sidebar_structure_editor";
    let s = |k: &str| i18n.t(&format!("js.{key}.{k}")).unwrap_or(k).to_string();
    let strings = serde_json::json!({
        "select_mode": s("select_mode"),
        "mode_none": s("mode_none"),
        "mode_none_description": s("mode_none_description"),
        "mode_topic": s("mode_topic"),
        "mode_topic_description": s("mode_topic_description"),
        "mode_direct": s("mode_direct"),
        "mode_direct_description": s("mode_direct_description"),
        "none_mode_help": s("none_mode_help"),
        "topic_mode_help": s("topic_mode_help"),
        "switch_to_direct_warning": s("switch_to_direct_warning"),
        "add_section": s("add_section"),
        "add_topic": s("add_menu.topic"),
        "add_subsection": s("add_menu.subsection"),
        "add_link": s("add_menu.link"),
        "remove_section": s("remove_section"),
        "optional_section_title": s("optional_section_title"),
        "section_title_placeholder": s("section_title_placeholder"),
        "select_topic": s("select_topic"),
        "link_title_placeholder": s("link_title_placeholder"),
        "link_url_placeholder": s("link_url_placeholder"),
        "add_missing_topics": s("add_missing_topics"),
        "confirm_remove_section": s("confirm_remove_section"),
        "empty": s("empty"),
        "all_topics_section": s("all_topics_section"),
        "section_depth_limit": s("section_depth_limit"),
        "section_limit": s("section_limit"),
        "link_limit": s("link_limit"),
        "validation_empty_section": s("validation_empty_section"),
        "validation_empty_section_title": s("validation_empty_section_title"),
        "validation_empty_link_title": s("validation_empty_link_title"),
        "validation_empty_link_url": s("validation_empty_link_url"),
        "unindexed_none_found": s("unindexed_topics.none_found"),
        "unindexed_topics_title": s("unindexed_topics.topics_title"),
        "unindexed_add_none": s("unindexed_topics.add_none"),
        "unindexed_section_field": s("unindexed_topics.section_field"),
        "move_up": i18n.t("js.up").unwrap_or("Up").to_string(),
        "move_down": i18n.t("js.down").unwrap_or("Down").to_string(),
        "remove": i18n.t("js.remove").unwrap_or("Remove").to_string(),
        "index_topic_label": i18n
            .t("js.documentation.category_settings.index_topic.label")
            .unwrap_or("Index Topic")
            .to_string(),
        "topic_not_found": i18n
            .t("js.documentation.category_settings.index_topic.errors.topic_not_found")
            .unwrap_or("")
            .to_string(),
    });
    let data = serde_json::json!({
        "category_id": category["id"],
        "has_children": category["has_children"],
        "index_topic_id": category["doc_index_topic_id"],
        "revision": category["doc_index_revision"],
        "auto_section_id": category["doc_index_auto_section_id"],
        "hidden_link_counts": category["doc_index_hidden_link_counts"],
        "sections": sections,
        "editor_enabled": editor_enabled,
        "strings": strings,
    });
    format!(
        "<div class=\"doc-category-index-tab\" data-doc-index=\"{}\"><h3>{}</h3><div class=\"doc-category-index-tab__body\"></div></div>",
        escape(&data.to_string()),
        t(i18n, "documentation.category_settings.tab_title")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_follows_unicode_slugify() {
        assert_eq!(unicode_slugify("  Getting Started!  "), "getting-started");
        assert_eq!(unicode_slugify("Café -- au  lait"), "cafe-au-lait");
    }

    #[test]
    fn current_link_matches_the_topic_routes() {
        let topic = Some(("hello", 5));
        assert!(current("/t/hello/5", "", topic));
        assert!(current("/forum/t/5", "/forum", topic));
        assert!(!current("/t/hello/6", "", topic));
        assert!(!current("https://example.com/t/hello/5", "", topic));
    }
}
