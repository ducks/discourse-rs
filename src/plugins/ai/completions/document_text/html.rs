//! `DocumentExtractors::Html`: an HTML file's text as Markdown.

use std::sync::LazyLock;

use markup5ever_rcdom::{Handle, NodeData};
use regex::Regex;

use super::{ConvertError, text};
use crate::pretty_text::cleanup::{attr, element_name, parse_document, text as node_text};
use crate::ruby::strip;

const MAX_INPUT_BYTES: usize = 1024 * 1024;
/// Gumbo's limits, over which Nokogiri raises.
const MAX_TREE_DEPTH: usize = 400;
const MAX_ATTRIBUTES: usize = 400;
const DEFAULT_ALLOWED_SCHEMES: [&str; 3] = ["http", "https", "mailto"];

pub fn convert(bytes: &[u8], schemes: &str, max_chars: usize) -> Result<String, ConvertError> {
    let input = text::force_utf8(&bytes[..bytes.len().min(MAX_INPUT_BYTES)]);
    if text::blank(&input) {
        return Ok(String::new());
    }
    let dom = parse_document(&input);
    let mut body = None;
    let mut stack = vec![(dom.document.clone(), 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_TREE_DEPTH {
            return Err(ConvertError(
                "ArgumentError: Document tree depth limit exceeded".to_string(),
            ));
        }
        if let NodeData::Element { attrs, .. } = &node.data
            && attrs.borrow().len() > MAX_ATTRIBUTES
        {
            return Err(ConvertError(
                "ArgumentError: Attributes per element limit exceeded".to_string(),
            ));
        }
        if body.is_none() && element_name(&node) == Some("body") {
            body = Some(node.clone());
        }
        stack.extend(
            node.children
                .borrow()
                .iter()
                .rev()
                .map(|c| (c.clone(), depth + 1)),
        );
    }
    let mut schemes: Vec<String> = schemes
        .split('|')
        .map(|s| strip(s).to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    schemes.extend(DEFAULT_ALLOWED_SCHEMES.map(str::to_string));
    let text = render_children(&body.unwrap_or(dom.document.clone()), 0, &schemes);
    Ok(text::document(strip(&text), max_chars))
}

fn render_children(node: &Handle, depth: usize, schemes: &[String]) -> String {
    node.children
        .borrow()
        .iter()
        .map(|c| render(c, depth, schemes))
        .collect()
}

fn render(node: &Handle, depth: usize, schemes: &[String]) -> String {
    if let NodeData::Text { contents } = &node.data {
        return text::INLINE_SPACE
            .replace_all(&contents.borrow(), " ")
            .into_owned();
    }
    let Some(name) = element_name(node) else {
        return String::new();
    };
    if attr(node, "hidden").is_some() {
        return String::new();
    }
    let inner = || strip(&render_children(node, depth, schemes)).to_string();
    let wrapped = |text: String, before: &str, after: &str| {
        if text::blank(&text) {
            String::new()
        } else {
            format!("{before}{text}{after}")
        }
    };
    match name {
        "script" | "style" | "noscript" | "template" | "head" | "svg" | "iframe" | "object"
        | "embed" => String::new(),
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let level = usize::from(name.as_bytes()[1] - b'0');
            wrapped(inner(), &format!("\n\n{} ", "#".repeat(level)), "\n\n")
        }
        "br" => "\n".to_string(),
        "i" | "em" => wrapped(inner(), "*", "*"),
        "b" | "strong" => wrapped(inner(), "**", "**"),
        "code" => wrapped(node_text(node), "`", "`"),
        "pre" => wrapped(
            strip(&node_text(node)).to_string(),
            "\n\n```\n",
            "\n```\n\n",
        ),
        "blockquote" => {
            let text = inner();
            if text.is_empty() {
                return text;
            }
            let quoted: Vec<String> = text
                .split('\n')
                .map(|line| format!("> {}", text::rstrip(line)))
                .collect();
            format!("\n\n{}\n\n", quoted.join("\n"))
        }
        "a" => {
            let label = inner();
            let href = attr(node, "href").unwrap_or_default();
            let href = strip(&href);
            if href.is_empty() || !allowed_href(href, schemes) {
                return label;
            }
            let label = if label.is_empty() { href } else { &label };
            format!("[{label}]({href})")
        }
        "ul" | "ol" => render_list(node, name == "ol", depth, schemes),
        "table" => render_table(node, schemes),
        "p" | "div" | "section" | "article" | "main" | "header" | "footer" | "nav" | "aside"
        | "figure" | "figcaption" | "dl" | "dt" | "dd" | "hr" => wrapped(inner(), "\n\n", "\n\n"),
        _ => render_children(node, depth, schemes),
    }
}

fn allowed_href(href: &str, schemes: &[String]) -> bool {
    static SCHEME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A([A-Za-z][A-Za-z0-9+.-]*):").expect("a valid pattern"));
    if href.starts_with(['/', '#', '?']) && !href.starts_with("//") {
        return true;
    }
    SCHEME
        .captures(href)
        .is_some_and(|c| schemes.contains(&c[1].to_lowercase()))
}

fn render_list(node: &Handle, ordered: bool, depth: usize, schemes: &[String]) -> String {
    let lines: Vec<String> = node
        .children
        .borrow()
        .iter()
        .filter(|c| element_name(c) == Some("li"))
        .enumerate()
        .filter_map(|(i, item)| {
            let text = render_children(item, depth + 1, schemes);
            let text = strip(&text);
            let prefix = if ordered {
                format!("{}. ", i + 1)
            } else {
                "- ".to_string()
            };
            (!text.is_empty()).then(|| format!("{}{prefix}{text}", "  ".repeat(depth)))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("\n\n{}\n\n", lines.join("\n"))
}

fn render_table(table: &Handle, schemes: &[String]) -> String {
    let mut rows = Vec::new();
    let mut stack: Vec<Handle> = table.children.borrow().iter().rev().cloned().collect();
    while let Some(node) = stack.pop() {
        if element_name(&node) == Some("tr") {
            let mut cells: Vec<String> = node
                .children
                .borrow()
                .iter()
                .filter(|c| matches!(element_name(c), Some("th" | "td")))
                .map(|cell| text::inline(&render_children(cell, 0, schemes)))
                .collect();
            super::open_document::pop_blank(&mut cells);
            if !cells.is_empty() {
                rows.push(cells.join("\t"));
            }
        }
        stack.extend(node.children.borrow().iter().rev().cloned());
    }
    if rows.is_empty() {
        return String::new();
    }
    format!("\n\n{}\n\n", rows.join("\n"))
}
