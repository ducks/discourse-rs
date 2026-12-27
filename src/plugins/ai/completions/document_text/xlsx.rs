//! `DocumentExtractors::Xlsx`: a workbook's sheets, a line a row.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;

use super::open_document::pop_blank;
use super::xml::{self, Element};
use super::zip_reader::ZipReader;
use super::{ConvertError, text};
use crate::ruby::to_i;

const MAX_SHEETS: usize = 50;
const MAX_ROWS_PER_SHEET: usize = 10_000;
const MAX_COLUMNS: usize = 200;

struct Sheet {
    name: String,
    path: String,
}

pub fn convert(bytes: &[u8], max_chars: usize) -> Result<String, ConvertError> {
    let mut zip = ZipReader::open(bytes)?;
    let shared: Vec<String> = zip
        .find("xl/sharedStrings.xml")?
        .as_deref()
        .and_then(xml::parse)
        .map(|root| {
            root.all_under("sst", "si")
                .into_iter()
                .map(|si| text::inline(&string_item(si)))
                .collect()
        })
        .unwrap_or_default();
    let mut texts = Vec::new();
    let mut extracted = 0;
    for sheet in sheets(&mut zip)?.into_iter().take(MAX_SHEETS) {
        let Some(xml) = zip.find(&sheet.path)? else {
            continue;
        };
        let rows = sheet_text(&xml, &shared, max_chars);
        if text::blank(&rows) {
            continue;
        }
        let block = format!("Sheet: {}\n\n{rows}", sheet.name);
        extracted += block.chars().count() + 2;
        texts.push(block);
        if extracted > max_chars {
            break;
        }
    }
    Ok(text::document(&texts.join("\n\n"), max_chars))
}

fn sheets(zip: &mut ZipReader<'_>) -> Result<Vec<Sheet>, ConvertError> {
    if let Some(workbook) = zip.find("xl/workbook.xml")? {
        let mut paths = HashMap::new();
        if let Some(root) = zip
            .find("xl/_rels/workbook.xml.rels")?
            .as_deref()
            .and_then(xml::parse)
        {
            for r in root.descendants_or_self() {
                if r.name == "Relationship"
                    && let Some(id) = r.attr("Id").filter(|i| !text::blank(i))
                    && let Some(target) = r.attr("Target").filter(|t| !text::blank(t))
                {
                    paths.insert(id.to_string(), target_path(target));
                }
            }
        }
        let found: Vec<Sheet> = xml::parse(&workbook)
            .iter()
            .flat_map(|root| root.all_under("sheets", "sheet"))
            .filter_map(|sheet| {
                let path = paths.get(sheet.attr("id")?)?.clone();
                let base = path.rsplit('/').next().unwrap_or(&path);
                let name = sheet
                    .attr("name")
                    .filter(|n| !text::blank(n))
                    .unwrap_or_else(|| base.strip_suffix(".xml").unwrap_or(base));
                Some(Sheet {
                    name: name.to_string(),
                    path,
                })
            })
            .collect();
        if !found.is_empty() {
            return Ok(found);
        }
    }
    // The worksheets themselves, by number.
    let mut found: Vec<(i64, String)> = zip
        .files()
        .filter_map(|name| {
            let number = name
                .strip_prefix("xl/worksheets/sheet")?
                .strip_suffix(".xml")?;
            (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
                .then(|| (to_i(number), name.to_string()))
        })
        .collect();
    found.sort_by_key(|(n, _)| *n);
    Ok(found
        .into_iter()
        .enumerate()
        .map(|(i, (_, path))| Sheet {
            name: format!("Sheet{}", i + 1),
            path,
        })
        .collect())
}

/// `workbook_target_path`: under `xl/`, with its `.` and `..` resolved.
fn target_path(target: &str) -> String {
    let target = target.strip_prefix('/').unwrap_or(target);
    let full = if target.starts_with("xl/") {
        target.to_string()
    } else {
        format!("xl/{target}")
    };
    let mut out: Vec<&str> = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => {}
            ".." if out.last().is_some_and(|p| *p != "..") => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out.join("/")
}

fn sheet_text(xml: &str, shared: &[String], max_chars: usize) -> String {
    let Some(root) = xml::parse(xml) else {
        return String::new();
    };
    let mut rows = Vec::new();
    let mut extracted = 0;
    for row in root
        .all_under("sheetData", "row")
        .into_iter()
        .take(MAX_ROWS_PER_SHEET)
    {
        let line = row_text(row, shared);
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

fn row_text(row: &Element, shared: &[String]) -> String {
    let mut values: Vec<String> = Vec::new();
    let mut next = 0usize;
    for cell in row.named("c") {
        let index = cell.attr("r").and_then(column_index).unwrap_or(next);
        next = index.saturating_add(1);
        if index >= MAX_COLUMNS {
            continue;
        }
        if index >= values.len() {
            values.resize(index + 1, String::new());
        }
        values[index] = cell_text(cell, shared);
    }
    pop_blank(&mut values);
    values.join("\t")
}

fn cell_text(cell: &Element, shared: &[String]) -> String {
    let value = cell.first("v").map(Element::text);
    let present = value.as_deref().filter(|v| !text::blank(v));
    let text = match cell.attr("t") {
        Some("s") => present.and_then(|v| {
            // Ruby counts a negative index from the end.
            let i = to_i(v);
            let i = if i < 0 { i + shared.len() as i64 } else { i };
            shared.get(usize::try_from(i).ok()?).cloned()
        }),
        Some("inlineStr") => cell.first("is").map(string_item),
        Some("b") => present.map(|v| if v == "1" { "TRUE" } else { "FALSE" }.to_string()),
        Some("str" | "e") => value,
        _ => present.map(str::to_string).or_else(|| {
            cell.first("f")
                .map(Element::text)
                .filter(|f| !text::blank(f))
                .map(|f| format!("={f}"))
        }),
    };
    text::inline(&text.unwrap_or_default())
}

fn string_item(node: &Element) -> String {
    let direct: String = node.named("t").map(Element::text).collect();
    if !text::blank(&direct) {
        return direct;
    }
    node.named("r")
        .flat_map(|r| r.named("t"))
        .map(Element::text)
        .collect()
}

/// `column_index_for`: "B3" is 1.
fn column_index(reference: &str) -> Option<usize> {
    static LETTERS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\A[A-Za-z]+").expect("a valid pattern"));
    let letters = LETTERS.find(reference)?.as_str();
    let index = letters.bytes().fold(0usize, |i, b| {
        i.saturating_mul(26)
            .saturating_add((b.to_ascii_uppercase() - b'A') as usize + 1)
    });
    Some(index - 1)
}
