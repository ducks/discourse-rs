//! features/bbcode-block.js and bbcode-inline.js: `[tag attr=value]...[/tag]`
//! as a block around other blocks, or inline. The tags themselves come
//! from the features that register them: quote, code, excerpt, wrap, grid,
//! b/i/u/s, email, img, and the bundled plugins' details and spoiler.
//!
//! A tag that a bundled plugin registers but that is not ported here is
//! refused rather than left as text, since Rails would have rendered it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use markdown_it::common::sourcemap::SourcePos;
use markdown_it::parser::block::{BlockRule, BlockState};
use markdown_it::parser::extset::{InlineRootExtSet, RootExt};
use markdown_it::parser::inline::{InlineRule, InlineState, Text};
use markdown_it::plugins::cmark::block::fence::{CodeFence, FenceScanner};
use markdown_it::plugins::cmark::block::paragraph::Paragraph;
use markdown_it::plugins::cmark::inline::autolink::Autolink;
use markdown_it::plugins::cmark::inline::emphasis::Strong;
use markdown_it::plugins::cmark::inline::image::Image;
use markdown_it::plugins::cmark::inline::link::Link;
use markdown_it::{MarkdownIt, Node, NodeValue, Renderer};
use regex::Regex;

use super::context::Context;
use super::element::{BlockText, Element, Holder, JsBare, JsToken, JsTree, JsWrap, RawHtml};
use super::linkify::Linkified;
use super::{RenderSettings, poll, quotes, untrimmed};

/// `QUOTATION_MARKS`, as opening and closing characters.
const QUOTATION_MARKS: [(char, char); 9] = [
    ('"', '"'),
    ('\'', '\''),
    ('«', '»'),
    ('“', '”'),
    ('”', '”'),
    ('‘', '’'),
    ('„', '“'),
    ('‚', '’'),
    ('‹', '›'),
];

fn all_quotation_marks() -> String {
    QUOTATION_MARKS.iter().flat_map(|(a, b)| [*a, *b]).collect()
}

static CLOSING_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\[/([-0-9A-Za-z_]+)\]").unwrap());

/// The old `[quote=name, post:1]` form, without quotation marks.
static QUOTE_OR_DETAILS_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)^\[(quote|details)=(\s*[^{}].+?)\]",
        regex::escape(&all_quotation_marks())
    ))
    .unwrap()
});

/// A valid opening tag, up to but not including its `]`.
static OPENING_TAG: LazyLock<Regex> = LazyLock::new(|| {
    let quoted: Vec<String> = QUOTATION_MARKS
        .iter()
        .map(|(a, b)| format!("{a}[^{b}]+{b}"))
        .collect();
    Regex::new(&format!(
        r"(?i)\[(?:(?:[-0-9A-Za-z_]+(?:=(?:{}|[^\s\]]+))?)+\s*)+",
        quoted.join("|")
    ))
    .unwrap()
});

/// `key=value` pairs of an opening tag, the value possibly quoted.
static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
    let quoted: Vec<String> = QUOTATION_MARKS
        .iter()
        .map(|(a, b)| format!("{a}([^{b}]+){b}"))
        .collect();
    Regex::new(&format!(
        r"(?i)([-0-9A-Za-z_]+)(?:=(?:{}|([^\s\]]+)))?",
        quoted.join("|")
    ))
    .unwrap()
});

/// What `parseBBCodeTag` returns.
#[derive(Debug, Clone)]
pub struct TagInfo {
    pub tag: String,
    pub closing: bool,
    /// Bytes of source the tag takes, brackets included.
    pub length: usize,
    /// In the order written; the tag's own value under `_default`.
    pub attrs: Vec<(String, String)>,
}

impl TagInfo {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// `trailingSpaceOnly`: nothing but whitespace up to the end of the line.
fn trailing_space_only(rest: &str) -> bool {
    for c in rest.chars() {
        if c == '\n' {
            return true;
        }
        if !c.is_whitespace() {
            return false;
        }
    }
    true
}

/// An opening tag's text up to its `]`. The pattern is not anchored: its
/// first match anywhere is taken, then read as if it started the text.
fn opening_tag(text: &str) -> Option<&str> {
    let bbcode = OPENING_TAG.find(text)?.as_str();
    text.get(bbcode.len()..)
        .is_some_and(|rest| rest.starts_with(']'))
        .then_some(bbcode)
}

/// `parseBBCodeTag(src, start, max, multiline)` on `text = src[start..max]`.
pub fn parse_tag(text: &str, multiline: bool) -> Option<TagInfo> {
    // A closing tag never has attributes.
    if let Some(m) = CLOSING_TAG.captures(text) {
        let whole = m.get(0).unwrap();
        if multiline && !trailing_space_only(&text[whole.end()..]) {
            return None;
        }
        return Some(TagInfo {
            tag: m[1].to_lowercase(),
            closing: true,
            length: whole.end(),
            attrs: Vec::new(),
        });
    }
    if let Some(m) = QUOTE_OR_DETAILS_TAG.captures(text) {
        let whole = m.get(0).unwrap();
        if multiline && !trailing_space_only(&text[whole.end()..]) {
            return None;
        }
        return Some(TagInfo {
            // As written: `[QUOTE=x]` finds no rule.
            tag: m[1].to_string(),
            closing: false,
            length: whole.end(),
            attrs: vec![("_default".to_string(), m[2].to_string())],
        });
    }
    let bbcode = opening_tag(text)?;
    let mut tag: Option<String> = None;
    let mut attrs: Vec<(String, String)> = Vec::new();
    for m in ATTRIBUTE.captures_iter(bbcode) {
        let key = m.get(1)?.as_str();
        let value = (2..m.len()).find_map(|i| m.get(i)).map(|v| v.as_str());
        if tag.is_none() {
            // The tag's name sits right after the bracket.
            if m.get(0).unwrap().start() != 1 {
                return None;
            }
            tag = Some(key.to_lowercase());
            if let Some(value) = value {
                attrs.push(("_default".to_string(), value.trim().to_string()));
            }
        } else {
            let value = value.map(str::trim).unwrap_or("").to_string();
            match attrs.iter_mut().find(|(k, _)| k == key) {
                Some(entry) => entry.1 = value,
                None => attrs.push((key.to_string(), value)),
            }
        }
    }
    let tag = tag?;
    let length = bbcode.len() + 1;
    if multiline && !trailing_space_only(&text[length..]) {
        return None;
    }
    Some(TagInfo {
        tag,
        closing: false,
        length,
        attrs,
    })
}

/// `applyDataAttributes`: the attributes as `data-*`, sorted by key, the
/// tag's own value under `default_name`.
pub fn data_attributes(
    attrs: &[(String, String)],
    default_name: Option<&str>,
) -> Vec<(String, String)> {
    let mut named: Vec<(String, String)> = Vec::new();
    let mut set = |key: String, value: String| match named.iter_mut().find(|(k, _)| *k == key) {
        Some(entry) => entry.1 = value,
        None => named.push((key, value)),
    };
    for (key, value) in attrs.iter().filter(|(k, _)| k != "_default") {
        set(key.clone(), value.clone());
    }
    if let (Some(name), Some((_, value))) = (
        default_name,
        attrs.iter().find(|(k, v)| k == "_default" && !v.is_empty()),
    ) {
        set(name.to_string(), value.clone());
    }
    named.sort_by(|a, b| a.0.cmp(&b.0));
    named
        .into_iter()
        .filter_map(|(key, value)| {
            // `key.replace(/[^a-z0-9-]/gi, "")`, then camelCaseToDash.
            let clean: String = key
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect();
            let mut dashed = String::new();
            let chars: Vec<char> = clean.chars().collect();
            for (i, c) in chars.iter().enumerate() {
                // A dash after any letter that an uppercase one follows.
                if c.is_ascii_uppercase() && i > 0 && chars[i - 1].is_ascii_alphabetic() {
                    dashed.push('-');
                }
                dashed.push(c.to_ascii_lowercase());
            }
            // The value goes through escapeHtml here and again when the
            // attribute is written.
            let value = markdown_it::common::utils::escape_html(&value).into_owned();
            (!value.is_empty() && dashed.len() > 1).then(|| (format!("data-{dashed}"), value))
        })
        .collect()
}

/// The block tags, by who registers them.
enum BlockTag {
    Excerpt,
    Code,
    Quote,
    Wrap,
    Grid,
    Details,
    Spoiler,
    Poll,
    Policy,
    Graphviz,
    ChatTranscript,
}

/// Tags the bundled plugins register and this port does not render.
const UNPORTED_BLOCK_TAGS: [&str; 5] = ["calendar", "timezones", "event", "preview", "hidden"];

fn block_tag(tag: &str, settings: &RenderSettings, ctx: &Context) -> Option<BlockTag> {
    Some(match tag {
        "excerpt" => BlockTag::Excerpt,
        "code" => BlockTag::Code,
        "quote" => BlockTag::Quote,
        "wrap" => BlockTag::Wrap,
        "grid" => BlockTag::Grid,
        "details" if !settings.chat => BlockTag::Details,
        "spoiler" if settings.spoiler => BlockTag::Spoiler,
        "poll" if settings.poll => BlockTag::Poll,
        "policy" if settings.policy => BlockTag::Policy,
        "graphviz" if settings.graphviz && !settings.chat => BlockTag::Graphviz,
        "chat" if settings.chat_transcript => BlockTag::ChatTranscript,
        _ => {
            if UNPORTED_BLOCK_TAGS.contains(&tag) {
                ctx.refuse("a bbcode block of a plugin that is not ported (events)");
            }
            return None;
        }
    })
}

/// Where a block's closing tag is.
#[derive(Debug, Clone)]
struct CloseTag {
    /// The line of a closing tag on its own line.
    line: Option<usize>,
    /// The byte offset in the source of one on the opening line.
    start: usize,
    length: usize,
}

/// `findInlineCloseTag`: a closing tag that ends the opening line, which
/// can only start at its last `[`.
fn find_inline_close(src: &str, tag: &str, start: usize, max: usize) -> Option<CloseTag> {
    let text = src[start..max].trim_end();
    if !text.ends_with(']') {
        return None;
    }
    // `for (j = max - 1; j > start; j--)`
    let at = start + text.rfind('[').filter(|offset| *offset > 0)?;
    let info = parse_tag(&src[at..max], false)?;
    (info.closing && info.tag == tag).then_some(CloseTag {
        line: None,
        start: at,
        length: info.length,
    })
}

/// A block tag that opens on a line of its own.
#[derive(Debug)]
struct OpenTag {
    /// Where the line's text started when it was read: a block quote or a
    /// list item moves it for what it holds.
    start: usize,
    tag: String,
    close: Option<CloseTag>,
}

/// `buildBlockCloseTagMatches`: the closing tag of every block tag in a run
/// of lines, found in one pass.
#[derive(Debug)]
struct CloseTags {
    opens: HashMap<usize, OpenTag>,
}

/// The matches, by the indent and the last line of the blocks being parsed.
/// Those are the same lines read the same way, unless a quote or a list
/// item around them ends on the same line: the opening line then differs.
#[derive(Debug, Default)]
struct CloseTagCache(HashMap<(usize, usize), Arc<CloseTags>>);
impl RootExt for CloseTagCache {}

fn match_close_tags(state: &BlockState, from_line: usize) -> CloseTags {
    let mut opens: HashMap<usize, OpenTag> = HashMap::new();
    let mut stacks: HashMap<String, Vec<usize>> = HashMap::new();
    for line in from_line..state.line_max {
        let offsets = &state.line_offsets[line];
        let (start, max) = (offsets.first_nonspace, offsets.line_end);
        if start < max && state.line_indent(line) < 0 {
            break;
        }
        if !state.src[start..max].starts_with('[') || state.line_indent(line) >= 4 {
            continue;
        }
        let Some(info) = parse_tag(&state.src[start..max], true) else {
            continue;
        };
        if !info.closing {
            stacks.entry(info.tag.clone()).or_default().push(line);
            opens.insert(
                line,
                OpenTag {
                    start,
                    tag: info.tag,
                    close: None,
                },
            );
        } else if let Some(open) = stacks.get_mut(&info.tag).and_then(Vec::pop)
            && let Some(open) = opens.get_mut(&open)
        {
            open.close = Some(CloseTag {
                line: Some(line),
                start,
                length: info.length,
            });
        }
    }
    CloseTags { opens }
}

/// `findBlockCloseTag`: the matching closing tag on a line of its own,
/// counting nested tags of the same name. None when the document ends
/// first.
fn find_block_close(state: &mut BlockState, tag: &str, open_line: usize) -> Option<CloseTag> {
    let key = (state.blk_indent, state.line_max);
    let start = state.line_offsets[open_line].first_nonspace;
    let known = state
        .root_ext
        .get::<CloseTagCache>()
        .and_then(|cache| cache.0.get(&key))
        .filter(|tags| tags.opens.get(&open_line).is_some_and(|o| o.start == start))
        .cloned();
    let tags = match known {
        Some(tags) => tags,
        None => {
            let tags = Arc::new(match_close_tags(state, open_line));
            state
                .root_ext
                .get_or_insert_default::<CloseTagCache>()
                .0
                .insert(key, Arc::clone(&tags));
            tags
        }
    };
    let open = tags.opens.get(&open_line).filter(|o| o.tag == tag)?;
    open.close
        .clone()
        .filter(|close| close.line.is_some_and(|line| line < state.line_max))
}

/// The content of a block between its tags is the same lines, read the
/// same way: the matches found around it still hold.
fn share_close_tags(state: &mut BlockState, content_end: usize) {
    let (indent, line_max) = (state.blk_indent, state.line_max);
    if let Some(cache) = state.root_ext.get_mut::<CloseTagCache>()
        && let Some(tags) = cache.0.get(&(indent, line_max)).cloned()
    {
        cache.0.insert((indent, content_end), tags);
    }
}

struct BlockBbcode;
impl BlockRule for BlockBbcode {
    fn check(state: &mut BlockState) -> Option<()> {
        let line = state.get_line(state.line);
        if !line.starts_with('[') {
            return None;
        }
        let info = parse_tag(line, false)?;
        if info.closing {
            return None;
        }
        let settings = state.md.ext.get::<RenderSettings>()?;
        let ctx = state.md.ext.get::<Context>()?;
        block_tag(&info.tag, settings, ctx).map(|_| ())
    }

    fn run(state: &mut BlockState) -> Option<(Node, usize)> {
        let start_line = state.line;
        let offsets = state.line_offsets[start_line].clone();
        let (start, max) = (offsets.first_nonspace, offsets.line_end);
        let src = state.src;
        if !src[start..max].starts_with('[') {
            return None;
        }
        let info = parse_tag(&src[start..max], false)?;
        if info.closing {
            return None;
        }
        let md = state.md;
        let settings = md.ext.get::<RenderSettings>()?;
        let ctx = md.ext.get::<Context>()?;
        let kind = block_tag(&info.tag, settings, ctx)?;

        // A closing tag at the end of the same line, else one further down.
        let close = match find_inline_close(src, &info.tag, start + info.length, max) {
            Some(close) => close,
            None => {
                if !trailing_space_only(&src[start + info.length..max]) {
                    return None;
                }
                find_block_close(state, &info.tag, start_line)?
            }
        };
        // Content after an inline closing tag: the inline rules' case.
        if close.line.is_none() && close.start + close.length < max {
            return None;
        }
        let next_line = close.line.unwrap_or(start_line);
        let lines = next_line + 1 - start_line;
        // The policy rule's `wrap` declines a policy without a group, after
        // applyBBCode has set `state.lineMax` to the closing line and
        // without setting it back: what follows is parsed one line at a
        // time. The crate's block loop runs on that limit itself, so this
        // is not reproduced.
        if let BlockTag::Policy = kind {
            let present = |key| info.attr(key).is_some_and(|v| !v.is_empty());
            if !present("group") && !present("groups") {
                ctx.refuse("a [policy] without a group");
                return None;
            }
        }

        if let BlockTag::Code = kind {
            let content = if close.line.is_none() {
                src[start + info.length..close.start].to_string()
            } else {
                state.get_lines(start_line + 1, next_line, 0, false).0
            };
            let node = Node::new(CodeFence {
                info: String::new(),
                marker: '`',
                marker_len: 3,
                content,
                lang_prefix: "language-",
            });
            return Some((node, lines));
        }

        // discourse-graphviz's `replace`: the source between the tags, for
        // the client to draw, with an engine it knows or `dot`.
        if let BlockTag::Graphviz = kind {
            const ENGINES: [&str; 6] = ["dot", "neato", "circo", "fdp", "osage", "twopi"];
            let content = if close.line.is_none() {
                src[start + info.length..close.start].to_string()
            } else {
                state.get_lines(start_line + 1, next_line, 0, false).0
            };
            let engine = info
                .attr("engine")
                .filter(|e| ENGINES.contains(e))
                .unwrap_or("dot");
            let html = format!(
                "<div class=\"graphviz is-loading\" data-engine=\"{engine}\">\n{}\n</div>\n",
                markdown_it::common::utils::escape_html(&content)
            );
            // The token the rule pushes, for the editor's tree.
            let mut node = Node::new(RawHtml(html));
            node.ext.insert(JsTree(vec![serde_json::json!({
                "type": "graphviz",
                "tag": "div",
                "attrs": [["data-engine", engine]],
                "content": content,
            })]));
            return Some((node, lines));
        }

        // chat-transcript.js's `replace`: the source between the tags,
        // cooked with chat's rules inside the transcript; declined when the
        // quote is incomplete.
        if let BlockTag::ChatTranscript = kind {
            let content = if close.line.is_none() {
                src[start + info.length..close.start].to_string()
            } else {
                state.get_lines(start_line + 1, next_line, 0, false).0
            };
            let (html, tokens) = super::chat_transcript::build(&info, &content, settings, ctx)?;
            // The tokens the rule pushes, for the editor's tree.
            let mut node = Node::new(RawHtml(html));
            node.ext.insert(JsTree(tokens));
            return Some((node, lines));
        }

        // The content: the lines between the tags as blocks, or what sits
        // between them on the one line as a paragraph.
        // A poll inside a poll stays plain content.
        let nested_poll = if let BlockTag::Poll = kind {
            let depth = state.root_ext.get_or_insert_default::<poll::PollDepth>();
            depth.0 += 1;
            depth.0 > 1
        } else {
            false
        };
        let mut holder = Node::new(Holder);
        if close.line.is_some() {
            let old_node = std::mem::replace(&mut state.node, holder);
            share_close_tags(state, next_line);
            let old_line_max = state.line_max;
            state.line = start_line + 1;
            state.line_max = next_line;
            md.block.tokenize(state);
            state.line = start_line;
            state.line_max = old_line_max;
            holder = std::mem::replace(&mut state.node, old_node);
        } else {
            let content_start = start + info.length;
            // Untrimmed, as JS hands it to the inline parser.
            let mut paragraph = Node::new(Paragraph);
            paragraph.srcmap = Some(SourcePos::new(content_start, close.start));
            paragraph.children = untrimmed::inline(
                src[content_start..close.start].to_string(),
                vec![(0, content_start)],
            );
            holder.children.push(paragraph);
        }
        let children = std::mem::take(&mut holder.children);
        if let BlockTag::Poll = kind {
            state.root_ext.get_or_insert_default::<poll::PollDepth>().0 -= 1;
        }

        let wrap = |tag: &str, attrs: Vec<(String, String)>, children: Vec<Node>| {
            let mut node = Node::new(Element {
                tag: tag.to_string(),
                attrs,
                block: true,
            });
            node.children = children;
            node
        };
        let class = |name: &str| vec![("class".to_string(), name.to_string())];
        let node = match kind {
            BlockTag::Code | BlockTag::Graphviz | BlockTag::ChatTranscript => {
                unreachable!("handled above")
            }
            // `wrap: "div.excerpt"`: a `wrap_bbcode` pair.
            BlockTag::Excerpt | BlockTag::Spoiler => {
                let name = if let BlockTag::Excerpt = kind {
                    "excerpt"
                } else {
                    "spoiler"
                };
                let mut div = wrap("div", class(name), children);
                JsToken::on(&mut div, "wrap_bbcode", "");
                div.ext.insert(JsBare);
                div
            }
            BlockTag::Policy => policy(&info, children),
            BlockTag::Quote => quotes::build(&info, children, settings, ctx),
            BlockTag::Poll => poll::build(&info, children, nested_poll, settings, ctx),
            BlockTag::Wrap => {
                let mut attrs = class("d-wrap");
                attrs.extend(data_attributes(&info.attrs, Some("wrap")));
                let mut div = wrap("div", attrs, children);
                JsToken::on(&mut div, "wrap", "");
                div
            }
            BlockTag::Grid => {
                let mut attrs = class("d-image-grid");
                // Only `mode`, and only grid or carousel.
                if let Some(mode) = info.attr("mode").filter(|m| !m.is_empty()) {
                    let mode = if matches!(mode, "grid" | "carousel") {
                        mode
                    } else {
                        "grid"
                    };
                    attrs.extend(data_attributes(
                        &[("mode".to_string(), mode.to_string())],
                        None,
                    ));
                }
                let mut grid = wrap("div", attrs, children);
                JsToken::on(&mut grid, "bbcode", "");
                grid
            }
            BlockTag::Details => {
                let mut attrs = Vec::new();
                if info.attr("open") == Some("") {
                    attrs.push(("open".to_string(), String::new()));
                }
                let mut summary = Element::block("summary", &[]);
                JsToken::on(&mut summary, "bbcode", "");
                summary.children.push(Node::new(BlockText(
                    info.attr("_default").unwrap_or("").to_string(),
                )));
                let mut all = vec![summary];
                all.extend(children);
                let mut details = wrap("details", attrs, all);
                JsToken::on(&mut details, "bbcode", "");
                details
            }
        };
        Some((node, lines))
    }
}

/// An inline tag that wraps what is between it and its closing tag
/// (`[b]`, `[spoiler]`): a delimiter until the pass below pairs it.
#[derive(Debug)]
struct Delimiter {
    tag: String,
    closing: bool,
    /// The tag as written, which is what an unpaired one stays.
    raw: String,
}

impl NodeValue for Delimiter {
    fn render(&self, _: &Node, fmt: &mut dyn Renderer) {
        fmt.text(&self.raw);
    }
}

/// The class of an inline wrapping tag.
fn inline_wrap(tag: &str, settings: &RenderSettings) -> Option<&'static str> {
    match tag {
        "b" => Some("bbcode-b"),
        "i" => Some("bbcode-i"),
        "u" => Some("bbcode-u"),
        "s" => Some("bbcode-s"),
        "spoiler" if settings.spoiler => Some("spoiler"),
        _ => None,
    }
}

/// The first `close` (in lower case) after `from`, whatever its case.
fn find_raw_close(text: &str, from: usize, close: &str) -> Option<usize> {
    text[from..]
        .match_indices("[/")
        .map(|(at, _)| from + at)
        .find(|at| {
            text.as_bytes()
                .get(*at..at + close.len())
                .is_some_and(|found| found.eq_ignore_ascii_case(close.as_bytes()))
        })
}

/// The name right after the bracket, when there is one: what `parse_tag`
/// would call an opening tag, without reading its attributes.
fn opening_name(text: &str) -> Option<String> {
    let rest = text.strip_prefix('[')?;
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_ascii_lowercase())
}

fn is_raw_tag(tag: &str) -> bool {
    matches!(tag, "code" | "url" | "email" | "img" | "wrap")
}

struct InlineBbcode;
impl InlineRule for InlineBbcode {
    const MARKER: char = '[';

    fn run(state: &mut InlineState) -> Option<(Node, usize)> {
        let text = &state.src[state.pos..state.pos_max];
        if !text.starts_with('[') {
            return None;
        }
        let settings = state.md.ext.get::<RenderSettings>()?;
        // Each `[` on a line may start a tag as long as the line, so its
        // attributes are read only for a tag that uses them.
        if let Some(tag) = opening_name(text) {
            if inline_wrap(&tag, settings).is_some() {
                let length = opening_tag(text)?.len() + 1;
                let raw = text[..length].to_string();
                let node = Node::new(Delimiter {
                    tag,
                    closing: false,
                    raw,
                });
                return Some((node, length));
            }
            if !is_raw_tag(&tag) {
                return None;
            }
        }
        let info = parse_tag(text, false)?;
        let ctx = state.md.ext.get::<Context>()?;

        if inline_wrap(&info.tag, settings).is_some() {
            return Some((
                Node::new(Delimiter {
                    tag: info.tag.clone(),
                    closing: info.closing,
                    raw: text[..info.length].to_string(),
                }),
                info.length,
            ));
        }
        if !is_raw_tag(&info.tag) {
            return None;
        }
        // The rules that take their content raw: everything up to the
        // first closing tag.
        if info.closing {
            return None;
        }
        let close = format!("[/{}]", info.tag);
        let end = find_raw_close(text, info.length, &close)?;
        let content = &text[info.length..end];
        let length = end + close.len();
        let node = match info.tag.as_str() {
            "code" => {
                let mut code = Element::inline("code", &[]);
                JsToken::on(&mut code, "code_inline", "");
                code.children
                    .push(Node::new(BlockText(content.to_string())));
                code
            }
            "wrap" => {
                let mut attrs = vec![("class".to_string(), "d-wrap".to_string())];
                attrs.extend(data_attributes(&info.attrs, Some("wrap")));
                let mut span = Node::new(Element {
                    tag: "span".to_string(),
                    attrs,
                    block: false,
                });
                JsToken::on(&mut span, "wrap", "");
                if !content.is_empty() {
                    span.children.push(Node::new(Text {
                        content: content.to_string(),
                    }));
                }
                span
            }
            "email" => {
                let email = info
                    .attr("_default")
                    .filter(|e| !e.is_empty())
                    .unwrap_or(content);
                let mut link = Element::inline(
                    "a",
                    &[
                        ("href", &format!("mailto:{email}")),
                        ("data-bbcode", "true"),
                    ],
                );
                JsToken::on(&mut link, "link", "");
                link.children.push(Node::new(Text {
                    content: content.to_string(),
                }));
                link
            }
            "img" => {
                if content.starts_with("upload://") {
                    ctx.refuse("[img] bbcode with an upload:// url");
                }
                // An image token without children, its src the content as
                // written: no alt text, so the image renderer (uploads.rs)
                // marks it as presentation, and the rich editor's tree
                // writes it as any image.
                Node::new(Image {
                    url: content.to_string(),
                    title: None,
                })
            }
            "url" => {
                let start = state.pos + info.length;
                let srcmap = state
                    .get_map(start, start + content.len())
                    .map_or(0, |map| map.get_byte_offsets().0);
                let content = content.to_string();
                url_link(state, &info, &content, srcmap, settings)
            }
            _ => return None,
        };
        Some((node, length))
    }
}

/// The policy plugin's `wrap`: `<div class="policy">` with every attribute
/// as `data-<key>` (not dashed or cleaned, as `applyDataAttributes`
/// would), sorted, and `version` 1 unless given. The token is made with
/// `new state.Token`, which is not a block one, so no newline follows the
/// tags: each ends with the table's glue, which takes the newline the next
/// block's `cr()` would write.
fn policy(info: &TagInfo, children: Vec<Node>) -> Node {
    let mut attrs: Vec<(String, String)> = Vec::new();
    for (key, value) in &info.attrs {
        match attrs.iter_mut().find(|(k, _)| k == key) {
            Some(entry) => entry.1 = value.clone(),
            None => attrs.push((key.clone(), value.clone())),
        }
    }
    match attrs.iter_mut().find(|(k, _)| k == "version") {
        Some((_, version)) if version.is_empty() => *version = "1".to_string(),
        Some(_) => {}
        None => attrs.push(("version".to_string(), "1".to_string())),
    }
    attrs.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    let mut open = String::from("<div class=\"policy\"");
    let mut token_attrs = vec![("class".to_string(), "policy".to_string())];
    for (key, value) in attrs {
        token_attrs.push((format!("data-{key}"), value.clone()));
        open.push_str(&format!(
            " data-{}=\"{}\"",
            markdown_it::common::utils::escape_html(&key),
            markdown_it::common::utils::escape_html(&value)
        ));
    }
    open.push('>');
    let mut node = Node::new(Holder);
    node.ext.insert(JsWrap {
        kind: "wrap_bbcode".into(),
        tag: "div".into(),
        attrs: token_attrs,
    });
    node.children
        .push(Node::new(RawHtml(format!("{open}{}", super::table::GLUE))));
    node.children.extend(children);
    node.children
        .push(Node::new(RawHtml(format!("</div>{}", super::table::GLUE))));
    node
}

/// The `url` rule: the content parsed inline, nested links unwrapped, in a
/// link to the tag's url, else the first link or text inside it, when
/// linkify finds a url there (with `https://` in front if need be).
fn url_link(
    state: &mut InlineState,
    info: &TagInfo,
    content: &str,
    srcmap: usize,
    settings: &RenderSettings,
) -> Node {
    let md = state.md;
    let parsed = md.inline.parse(
        content.to_string(),
        vec![(0, srcmap)],
        Node::new(Holder),
        md,
        state.root_ext,
        // A state of its own, as in JS: the link rule caches label scans
        // by position, which mean other places in this content.
        &mut InlineRootExtSet::new(),
    );
    let mut url = info.attr("_default").map(str::to_string);
    if url.as_deref().is_none_or(str::is_empty) {
        url = None;
        parsed.walk(|node, _| {
            if url.is_some() {
                return;
            }
            if let Some(link) = node.cast::<Link>() {
                url = Some(link.url.clone());
            } else if let Some(link) = node.cast::<Linkified>() {
                url = Some(link.url.clone());
            } else if let Some(link) = node.cast::<Autolink>() {
                url = Some(link.url.clone());
            } else if let Some(text) = node.cast::<Text>() {
                url = Some(text.content.clone());
            } else if node.is::<Strong>() {
                // markdown-it's emphasis leaves the outer `*` of a `**`
                // pair as an empty text token before strong_open, and that
                // is the first text: no url.
                url = Some(String::new());
            }
        });
    }
    let url = match &settings.linkify {
        Some(linkify) => url.filter(|u| !u.contains(' ')).and_then(|u| {
            linkify
                .match_at_start(&u)
                .or_else(|| linkify.match_at_start(&format!("https://{u}")))
        }),
        None => url.map(|u| {
            if u.starts_with("http://") || u.starts_with("https://") {
                u
            } else {
                format!("https://{u}")
            }
        }),
    };
    // Nested links give up their tags and keep what they hold.
    fn unwrap_links(nodes: Vec<Node>) -> Vec<Node> {
        let mut out = Vec::new();
        for mut node in nodes {
            if node.is::<Link>() || node.is::<Linkified>() || node.is::<Autolink>() {
                out.extend(unwrap_links(std::mem::take(&mut node.children)));
            } else {
                node.children = unwrap_links(std::mem::take(&mut node.children));
                out.push(node);
            }
        }
        out
    }
    let mut parsed = parsed;
    let mut children = unwrap_links(std::mem::take(&mut parsed.children));
    let mut node = match url {
        Some(url) => {
            let mut link = Element::inline("a", &[("href", &url), ("data-bbcode", "true")]);
            JsToken::on(&mut link, "link", "");
            link
        }
        None => {
            // Without a link the JS pushes the content straight onto the
            // token list, ahead of the pending text written before the
            // tag, which follows it.
            let pending = state.trailing_text_get().to_string();
            state.trailing_text_pop(pending.len());
            if !pending.is_empty() {
                children.push(Node::new(Text { content: pending }));
            }
            Node::new(Holder)
        }
    };
    node.children = children;
    node
}

/// `processBBCode`: pairs the wrapping delimiters among siblings, each
/// closing tag with the nearest open one of its kind, and wraps what is
/// between them. Unpaired ones become the text they were.
pub fn pair(root: &mut Node, settings: &RenderSettings) {
    fn visit(node: &mut Node, settings: &RenderSettings) {
        let mut i = 0;
        while i < node.children.len() {
            let closing = node.children[i]
                .cast::<Delimiter>()
                .filter(|d| d.closing)
                .map(|d| d.tag.clone());
            if let Some(tag) = closing {
                let open = (0..i).rev().find(|&j| {
                    node.children[j]
                        .cast::<Delimiter>()
                        .is_some_and(|d| !d.closing && d.tag == tag)
                });
                if let (Some(open), Some(class)) = (open, inline_wrap(&tag, settings)) {
                    let mut inner: Vec<Node> = node.children.drain(open..=i).collect();
                    inner.pop();
                    let opening = inner.remove(0);
                    let markup = opening.cast::<Delimiter>().map(|d| d.raw.clone());
                    let mut span = Element::inline("span", &[("class", class)]);
                    // processBBCode: the open token becomes `bbcode_<tag>_open`,
                    // its markup the tag as written.
                    JsToken::on(
                        &mut span,
                        &format!("bbcode_{tag}"),
                        &markup.unwrap_or_default(),
                    );
                    span.children = inner;
                    node.children.insert(open, span);
                    i = open + 1;
                    continue;
                }
            }
            i += 1;
        }
        for child in node.children.iter_mut() {
            if let Some(delimiter) = child.cast::<Delimiter>() {
                let content = delimiter.raw.clone();
                child.replace(Text { content });
            } else {
                visit(child, settings);
            }
        }
    }
    visit(root, settings);
}

pub fn add(md: &mut MarkdownIt) {
    md.block.add_rule::<BlockBbcode>().after::<FenceScanner>();
    md.inline.add_rule::<InlineBbcode>();
}

pub fn allow(list: &mut crate::sanitizer::AllowList, settings: &RenderSettings) {
    list.allow(&[
        "span.bbcode-b",
        "span.bbcode-i",
        "span.bbcode-u",
        "span.bbcode-s",
        // d-wrap
        "div.d-wrap",
        "span.d-wrap",
        "span[data-*]",
        // image-grid
        "div.d-image-grid",
        "div.d-image-grid[data-mode]",
        // discourse-details
        "summary",
        "summary[title]",
        "details",
        "details[open]",
        "details.elided",
    ]);
    if settings.spoiler {
        list.allow(&["span.spoiler", "div.spoiler"]);
    }
    if settings.policy {
        list.allow(&["div.policy"]);
    }
    if settings.graphviz {
        list.allow(&[
            "div.graphviz",
            "div[class=graphviz is-loading]",
            "div[data-engine]",
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags() {
        let close = parse_tag("[/quote] rest", false).unwrap();
        assert!(close.closing && close.tag == "quote" && close.length == 8);
        assert!(parse_tag("[/quote] rest", true).is_none());

        let old = parse_tag("[quote=user1, post:2, topic:35]", false).unwrap();
        assert_eq!(old.tag, "quote");
        assert_eq!(old.attr("_default"), Some("user1, post:2, topic:35"));

        let quoted = parse_tag("[quote=\"user1, post:2\"]text", false).unwrap();
        assert_eq!(quoted.attr("_default"), Some("user1, post:2"));
        assert_eq!(quoted.length, "[quote=\"user1, post:2\"]".len());

        let wrap = parse_tag("[wrap=foo bar=1]", false).unwrap();
        assert_eq!(wrap.tag, "wrap");
        assert_eq!(
            wrap.attrs,
            vec![
                ("_default".into(), "foo".into()),
                ("bar".into(), "1".into())
            ]
        );

        assert!(parse_tag("[not closed", false).is_none());
        assert!(parse_tag("[ spaced]", false).is_none());
    }

    #[test]
    fn data_attributes_are_sorted_and_dashed() {
        let attrs = vec![
            ("_default".to_string(), "foo".to_string()),
            ("someKey".to_string(), "1".to_string()),
            ("a".to_string(), "dropped".to_string()),
            ("bar".to_string(), "<x>".to_string()),
        ];
        assert_eq!(
            data_attributes(&attrs, Some("wrap")),
            vec![
                ("data-bar".to_string(), "&lt;x&gt;".to_string()),
                ("data-some-key".to_string(), "1".to_string()),
                ("data-wrap".to_string(), "foo".to_string()),
            ]
        );
    }
}
