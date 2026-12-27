//! `DocumentExtractors::Docx`: a Word document's paragraphs, with their
//! list numbers and their pictures' descriptions.

use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;

use regex::Regex;

use super::xml::{self, Element};
use super::zip_reader::ZipReader;
use super::{ConvertError, text};
use crate::ruby::{strip, to_i};

const MAX_PARAGRAPHS: usize = 20_000;
const SUPPORTED_PARTS: [&str; 4] = [
    "word/document.xml",
    "word/footnotes.xml",
    "word/endnotes.xml",
    "word/comments.xml",
];
const IMAGE_ALT_ATTRIBUTES: [&str; 3] = ["descr", "title", "alt"];
const IMAGE_ALT_NODES: [&str; 4] = ["docPr", "cNvPr", "shape", "imagedata"];
/// No list is this deep or counts this far; Rails' process would run out of
/// memory writing it.
const MAX_LIST_VALUE: i64 = 1_000_000;

pub fn convert(bytes: &[u8], max_chars: usize) -> Result<String, ConvertError> {
    let mut zip = ZipReader::open(bytes)?;
    let mut numbering = Numbering::default();
    if let Some(root) = zip
        .find("word/numbering.xml")?
        .as_deref()
        .and_then(xml::parse)
    {
        numbering.parse(&root);
    }
    let mut parts: Vec<((u8, i64), String)> = zip
        .files()
        .filter_map(|name| Some((part_sort_key(name)?, name.to_string())))
        .collect();
    parts.sort();
    let mut texts = Vec::new();
    let mut extracted = 0;
    for (_, name) in parts {
        let xml = zip.read(&name)?;
        let text = extract(&xml, &mut numbering, max_chars)?;
        if text::blank(&text) {
            continue;
        }
        extracted += text.chars().count() + 2;
        texts.push(text);
        if extracted > max_chars {
            break;
        }
    }
    Ok(text::document(&texts.join("\n\n"), max_chars))
}

/// Where a part's text goes; None for a part without any.
fn part_sort_key(name: &str) -> Option<(u8, i64)> {
    static NUMBERED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\Aword/(header|footer)([0-9]+)\.xml\z").expect("a valid pattern")
    });
    if let Some(i) = SUPPORTED_PARTS.iter().position(|p| *p == name) {
        return Some(([0, 3, 4, 5][i], 0));
    }
    let c = NUMBERED.captures(name)?;
    Some((if &c[1] == "header" { 1 } else { 2 }, to_i(&c[2])))
}

fn extract(xml: &str, numbering: &mut Numbering, max_chars: usize) -> Result<String, ConvertError> {
    let Some(root) = xml::parse(xml) else {
        return Ok(String::new());
    };
    let mut nodes: Vec<&Element> = root
        .descendants_or_self()
        .into_iter()
        .filter(|e| e.name == "p")
        .collect();
    if nodes.is_empty() {
        nodes.push(&root);
    }
    let mut parts = Vec::new();
    let mut extracted = 0;
    for node in nodes.into_iter().take(MAX_PARAGRAPHS) {
        let mut raw = String::new();
        node_text(node, &mut raw);
        let text = text::paragraph(&raw);
        if text::blank(&text) {
            continue;
        }
        let text = format!("{}{text}", numbering.prefix_for(node)?.unwrap_or_default());
        extracted += text.chars().count() + 1;
        parts.push(text);
        if extracted > max_chars {
            break;
        }
    }
    Ok(parts.join("\n"))
}

/// `text_for_node`: `traverse` visits an element after those in it.
fn node_text(node: &Element, out: &mut String) {
    for child in node.elements() {
        node_text(child, out);
    }
    match node.name.as_str() {
        "t" => out.push_str(&node.text()),
        "tab" => out.push('\t'),
        "br" | "cr" => out.push('\n'),
        "drawing" | "pict" => {
            let alt = image_alt_text(node);
            if !text::blank(&alt) {
                out.push_str(&format!("[Image: {alt}]"));
            }
        }
        _ => {}
    }
}

fn image_alt_text(node: &Element) -> String {
    let mut alts: Vec<String> = Vec::new();
    for e in node.descendants_or_self().into_iter().skip(1) {
        if !IMAGE_ALT_NODES.contains(&e.name.as_str()) {
            continue;
        }
        for alt in IMAGE_ALT_ATTRIBUTES.iter().filter_map(|a| e.attr(a)) {
            let alt = text::inline(alt);
            if !alt.is_empty() && !alts.contains(&alt) {
                alts.push(alt);
            }
        }
    }
    alts.join(" - ")
}

#[derive(Debug, Clone)]
struct Level {
    num_format: String,
    level_text: Option<String>,
    start: i64,
}

impl Level {
    fn from_node(node: &Element) -> Level {
        let val = |name: &str| node.first(name).and_then(|n| n.attr("val"));
        Level {
            num_format: val("numFmt").unwrap_or("decimal").to_string(),
            level_text: val("lvlText").map(str::to_string),
            start: integer(val("start")).unwrap_or(1),
        }
    }

    fn is_bullet(&self) -> bool {
        self.num_format == "bullet"
    }

    fn bullet(&self) -> String {
        let bullet = strip(self.level_text.as_deref().unwrap_or(""));
        let mut chars = bullet.chars();
        // A character of a symbol font, which means nothing in another.
        let symbol = matches!(
            (chars.next(), chars.next()),
            (Some('\u{f000}'..='\u{f8ff}'), None)
        );
        if bullet.is_empty() || symbol || PLACEHOLDER.is_match(bullet) {
            return "•".to_string();
        }
        bullet.to_string()
    }
}

static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"%([0-9]+)").expect("a valid pattern"));

/// `integer_value(value, nil)`
fn integer(value: Option<&str>) -> Option<i64> {
    value.filter(|v| !text::blank(v)).map(to_i)
}

/// `Docx::Numbering`: the document's lists, and how far each has counted.
#[derive(Default)]
struct Numbering {
    abstract_levels: HashMap<String, HashMap<i64, Level>>,
    abstract_ids: HashMap<String, String>,
    overrides: HashMap<String, HashMap<i64, Level>>,
    counters: HashMap<String, BTreeMap<i64, i64>>,
}

impl Numbering {
    fn parse(&mut self, root: &Element) {
        let all = root.descendants_or_self();
        for node in all.iter().filter(|e| e.name == "abstractNum") {
            let Some(id) = node.attr("abstractNumId").filter(|i| !text::blank(i)) else {
                continue;
            };
            let levels = self.abstract_levels.entry(id.to_string()).or_default();
            for lvl in node.named("lvl") {
                levels.insert(
                    integer(lvl.attr("ilvl")).unwrap_or(0),
                    Level::from_node(lvl),
                );
            }
        }
        for num in all.iter().filter(|e| e.name == "num") {
            let Some(id) = num.attr("numId").filter(|i| !text::blank(i)) else {
                continue;
            };
            if let Some(abstract_id) = num
                .first("abstractNumId")
                .and_then(|a| a.attr("val"))
                .filter(|v| !text::blank(v))
            {
                self.abstract_ids
                    .insert(id.to_string(), abstract_id.to_string());
            }
            for node in num.named("lvlOverride") {
                let ilvl = integer(node.attr("ilvl")).unwrap_or(0);
                let mut level = match node.first("lvl") {
                    Some(lvl) => Level::from_node(lvl),
                    None => self.level(id, ilvl).cloned().unwrap_or_else(|| Level {
                        num_format: "decimal".to_string(),
                        level_text: Some(format!("%{}.", ilvl.saturating_add(1))),
                        start: 1,
                    }),
                };
                if let Some(start) =
                    integer(node.first("startOverride").and_then(|s| s.attr("val")))
                {
                    level.start = start;
                }
                self.overrides
                    .entry(id.to_string())
                    .or_default()
                    .insert(ilvl, level);
            }
        }
    }

    fn level(&self, num_id: &str, ilvl: i64) -> Option<&Level> {
        self.overrides
            .get(num_id)
            .and_then(|o| o.get(&ilvl))
            .or_else(|| {
                self.abstract_levels
                    .get(self.abstract_ids.get(num_id)?)?
                    .get(&ilvl)
            })
    }

    fn prefix_for(&mut self, paragraph: &Element) -> Result<Option<String>, ConvertError> {
        let Some(num_pr) = paragraph.named("pPr").find_map(|p| p.first("numPr")) else {
            return Ok(None);
        };
        let Some(num_id) = num_pr
            .first("numId")
            .and_then(|n| n.attr("val"))
            .filter(|v| !text::blank(v))
        else {
            return Ok(None);
        };
        let ilvl = integer(num_pr.first("ilvl").and_then(|n| n.attr("val"))).unwrap_or(0);
        let Some(level) = self.level(num_id, ilvl).cloned() else {
            return Ok(None);
        };
        if !(0..=MAX_LIST_VALUE).contains(&ilvl) {
            return Err(ConvertError("a list level out of range".to_string()));
        }
        let indent = "  ".repeat(ilvl as usize);
        if level.is_bullet() {
            self.reset_deeper(num_id, ilvl);
            return Ok(Some(format!("{indent}{} ", level.bullet())));
        }
        self.increment(num_id, ilvl, &level);
        Ok(Some(format!(
            "{indent}{} ",
            self.render(num_id, ilvl, &level)?
        )))
    }

    fn increment(&mut self, num_id: &str, ilvl: i64, level: &Level) {
        let parents: Vec<(i64, i64)> = (0..ilvl)
            .filter_map(|p| {
                let parent = self.level(num_id, p).filter(|l| !l.is_bullet())?;
                Some((p, parent.start))
            })
            .collect();
        let counters = self.counters.entry(num_id.to_string()).or_default();
        for (parent, start) in parents {
            counters.entry(parent).or_insert(start);
        }
        counters
            .entry(ilvl)
            .and_modify(|c| *c = c.saturating_add(1))
            .or_insert(level.start);
        self.reset_deeper(num_id, ilvl);
    }

    fn reset_deeper(&mut self, num_id: &str, ilvl: i64) {
        if let Some(counters) = self.counters.get_mut(num_id) {
            counters.retain(|level, _| *level <= ilvl);
        }
    }

    fn render(&self, num_id: &str, ilvl: i64, level: &Level) -> Result<String, ConvertError> {
        let own = format!("%{}.", ilvl + 1);
        let template = level
            .level_text
            .as_deref()
            .filter(|t| !text::blank(t))
            .unwrap_or(&own);
        let mut out = String::new();
        let mut last = 0;
        for c in PLACEHOLDER.captures_iter(template) {
            let m = c.get(0).expect("the whole match");
            out.push_str(&template[last..m.start()]);
            last = m.end();
            let referenced = to_i(&c[1]).saturating_sub(1);
            let level = self.level(num_id, referenced);
            let value = self
                .counters
                .get(num_id)
                .and_then(|c| c.get(&referenced).copied())
                .or(level.map(|l| l.start))
                .unwrap_or(1);
            out.push_str(&format_counter(
                value,
                level.map_or("decimal", |l| &l.num_format),
            )?);
        }
        out.push_str(&template[last..]);
        Ok(out)
    }
}

fn format_counter(value: i64, num_format: &str) -> Result<String, ConvertError> {
    Ok(match num_format {
        "decimalZero" => format!("{value:02}"),
        "lowerLetter" => alphabetic(value),
        "upperLetter" => alphabetic(value).to_uppercase(),
        "lowerRoman" => roman(value)?.to_lowercase(),
        "upperRoman" => roman(value)?,
        "ordinal" => {
            let suffix = match (value.rem_euclid(100), value.rem_euclid(10)) {
                (11..=13, _) => "th",
                (_, 1) => "st",
                (_, 2) => "nd",
                (_, 3) => "rd",
                _ => "th",
            };
            format!("{value}{suffix}")
        }
        _ => value.to_string(),
    })
}

fn alphabetic(mut value: i64) -> String {
    if value < 1 {
        return value.to_string();
    }
    let mut letters = Vec::new();
    while value > 0 {
        value -= 1;
        letters.push(char::from(b'a' + (value % 26) as u8));
        value /= 26;
    }
    letters.iter().rev().collect()
}

fn roman(mut value: i64) -> Result<String, ConvertError> {
    const NUMERALS: [(i64, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if value < 1 {
        return Ok(value.to_string());
    }
    if value > MAX_LIST_VALUE {
        return Err(ConvertError("a list number out of range".to_string()));
    }
    let mut out = String::new();
    for (number, numeral) in NUMERALS {
        while value >= number {
            out.push_str(numeral);
            value -= number;
        }
    }
    Ok(out)
}
