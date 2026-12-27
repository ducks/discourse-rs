//! `DocumentExtractors::Odt` and `Ods`: an OpenDocument text's paragraphs,
//! lists and tables, and a spreadsheet's sheets.

use super::xml::{self, Child, Element};
use super::zip_reader::ZipReader;
use super::{ConvertError, text};
use crate::ruby::{strip, to_i};

const MAX_PARAGRAPHS: usize = 20_000;
const MAX_LIST_DEPTH: usize = 20;
const MAX_SHEETS: usize = 50;
const MAX_ROWS_PER_SHEET: usize = 10_000;
const MAX_COLUMNS: usize = 200;

fn content(bytes: &[u8]) -> Result<Option<Element>, ConvertError> {
    Ok(ZipReader::open(bytes)?
        .find("content.xml")?
        .as_deref()
        .and_then(xml::parse))
}

pub fn odt(bytes: &[u8], max_chars: usize) -> Result<String, ConvertError> {
    let Some(root) = content(bytes)? else {
        return Ok(String::new());
    };
    let body = root
        .all_under("body", "text")
        .first()
        .copied()
        .or_else(|| {
            root.descendants_or_self()
                .into_iter()
                .find(|e| e.name == "body")
        })
        .unwrap_or(&root);
    let mut walker = Walker {
        max_chars,
        lines: Vec::new(),
        extracted: 0,
    };
    walker.walk(body, 0);
    Ok(text::document(&walker.lines.join("\n"), max_chars))
}

struct Walker {
    max_chars: usize,
    lines: Vec<String>,
    extracted: usize,
}

impl Walker {
    fn full(&self) -> bool {
        self.lines.len() >= MAX_PARAGRAPHS || self.extracted > self.max_chars
    }

    fn walk(&mut self, node: &Element, list_depth: usize) {
        for child in node.elements() {
            if self.full() {
                break;
            }
            match child.name.as_str() {
                "p" | "h" => self.push_paragraph(child, ""),
                "list" => {
                    if list_depth < MAX_LIST_DEPTH {
                        self.walk_list(child, list_depth);
                    }
                }
                "table" => self.walk_table(child),
                _ => self.walk(child, list_depth),
            }
        }
    }

    fn walk_list(&mut self, list: &Element, depth: usize) {
        for item in list.named("list-item") {
            if self.full() {
                break;
            }
            for child in item.elements() {
                match child.name.as_str() {
                    "p" | "h" => {
                        self.push_paragraph(child, &format!("{}- ", "  ".repeat(depth)));
                    }
                    "list" => {
                        if depth + 1 < MAX_LIST_DEPTH {
                            self.walk_list(child, depth + 1);
                        }
                    }
                    _ => self.walk(child, depth + 1),
                }
            }
        }
    }

    fn walk_table(&mut self, table: &Element) {
        for row in table
            .descendants_or_self()
            .into_iter()
            .skip(1)
            .filter(|e| e.name == "table-row")
        {
            if self.full() {
                break;
            }
            let mut cells: Vec<String> = row
                .named("table-cell")
                .map(|cell| normalize_inline(&inline_text(cell, self.max_chars)))
                .collect();
            pop_blank(&mut cells);
            if !cells.is_empty() {
                self.push_line(cells.join("\t"));
            }
        }
    }

    fn push_paragraph(&mut self, node: &Element, prefix: &str) {
        let text = text::paragraph(&inline_text(node, self.max_chars));
        if !text::blank(&text) {
            self.push_line(format!("{prefix}{text}"));
        }
    }

    fn push_line(&mut self, line: String) {
        self.extracted += line.chars().count() + 1;
        self.lines.push(line);
    }
}

pub fn pop_blank(cells: &mut Vec<String>) {
    while cells.last().is_some_and(|c| text::blank(c)) {
        cells.pop();
    }
}

fn normalize_inline(s: &str) -> String {
    let s = s.replace('\u{a0}', " ");
    strip(&text::INLINE_SPACE.replace_all(&s, " ")).to_string()
}

fn inline_text(node: &Element, max_chars: usize) -> String {
    let mut out = String::new();
    collect_inline(node, max_chars, &mut out);
    out
}

fn collect_inline(node: &Element, max_chars: usize, out: &mut String) {
    for child in &node.children {
        let e = match child {
            Child::Text(t) => {
                out.push_str(t);
                continue;
            }
            Child::Cdata(_) => continue,
            Child::Element(e) => e,
        };
        match e.name.as_str() {
            "tab" => out.push('\t'),
            "s" => {
                let count = usize::try_from(e.attr("c").map_or(0, to_i))
                    .unwrap_or(0)
                    .max(1);
                let remaining = max_chars.saturating_sub(out.chars().count());
                out.push_str(&" ".repeat(count.min(remaining)));
            }
            "line-break" => out.push('\n'),
            _ => collect_inline(e, max_chars, out),
        }
    }
}

pub fn ods(bytes: &[u8], max_chars: usize) -> Result<String, ConvertError> {
    let Some(root) = content(bytes)? else {
        return Ok(String::new());
    };
    let mut sheets = Vec::new();
    let mut extracted = 0;
    let tables = root
        .all_under("body", "spreadsheet")
        .into_iter()
        .flat_map(|s| s.named("table"))
        .take(MAX_SHEETS);
    for (i, table) in tables.enumerate() {
        let rows = sheet_rows(table, max_chars);
        if text::blank(&rows) {
            continue;
        }
        let fallback = format!("Sheet{}", i + 1);
        let name = table
            .attr("name")
            .filter(|n| !text::blank(n))
            .unwrap_or(&fallback);
        let block = format!("Sheet: {name}\n\n{rows}");
        extracted += block.chars().count() + 2;
        sheets.push(block);
        if extracted > max_chars {
            break;
        }
    }
    Ok(text::document(&sheets.join("\n\n"), max_chars))
}

fn sheet_rows(sheet: &Element, max_chars: usize) -> String {
    let mut rows = Vec::new();
    let mut extracted = 0;
    for row in sheet.named("table-row").take(MAX_ROWS_PER_SHEET) {
        let line = row_line(row, max_chars);
        if text::blank(&line) {
            continue;
        }
        extracted += line.chars().count() + 1;
        rows.push(line);
        if extracted > max_chars {
            break;
        }
    }
    rows.join("\n")
}

fn row_line(row: &Element, max_chars: usize) -> String {
    let mut values: Vec<String> = Vec::new();
    for cell in row
        .elements()
        .filter(|e| matches!(e.name.as_str(), "table-cell" | "covered-table-cell"))
    {
        if values.len() >= MAX_COLUMNS {
            break;
        }
        let text = if cell.name == "covered-table-cell" {
            String::new()
        } else {
            cell_text(cell, max_chars)
        };
        // Repeated empty cells count once.
        let repeat = if text::blank(&text) {
            1
        } else {
            usize::try_from(cell.attr("number-columns-repeated").map_or(0, to_i))
                .unwrap_or(0)
                .clamp(1, MAX_COLUMNS - values.len())
        };
        values.extend(std::iter::repeat_n(text, repeat));
    }
    pop_blank(&mut values);
    values.join("\t")
}

fn cell_text(cell: &Element, max_chars: usize) -> String {
    let paragraphs: Vec<String> = cell.named("p").map(|p| inline_text(p, max_chars)).collect();
    if !paragraphs.is_empty() {
        return normalize_inline(&paragraphs.join("\n"));
    }
    let attr = |name| normalize_inline(cell.attr(name).unwrap_or(""));
    match cell.attr("value-type") {
        Some("boolean") if cell.attr("boolean-value") == Some("true") => "TRUE".to_string(),
        Some("boolean") => "FALSE".to_string(),
        Some("date") => attr("date-value"),
        Some("time") => attr("time-value"),
        _ => attr("value"),
    }
}
