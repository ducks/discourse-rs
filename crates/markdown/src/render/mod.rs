//! The renderer: Discourse's markdown (frontend/discourse-markdown-it) on
//! the markdown-it crate, a Rust port of the library Discourse uses.
//!
//! `setup.js` builds markdown-it with `html: true`, `breaks` unless
//! traditional_markdown_linebreaks, linkify and the typographer by their
//! settings, then adds Discourse's features. The features are ported one
//! by one as rules and node renderers in the modules here;
//! tests/pretty_text.rs lists the recorded corpus entries that do not cook
//! byte-equal to Rails yet.

mod anchor;
mod bbcode;
mod blocks;
mod chat_html;
mod chat_transcript;
mod checklist;
mod code;
pub mod context;
pub mod editor;
mod element;
mod emoji;
mod footnotes;
mod html_img;
mod link_pipes;
pub mod linkify;
pub mod local_dates;
mod math;
mod md_utils;
mod newline;
mod onebox;
mod poll;
mod quotes;
mod references;
mod smartquotes;
mod table;
mod text_join;
mod text_post_process;
mod tight;
mod tree;
mod typographer;
mod untrimmed;
mod uploads;
pub mod watched_words;

use std::sync::Arc;

use markdown_it::parser::extset::MarkdownItExt;
use markdown_it::plugins::cmark::inline::newline::{Hardbreak, Softbreak};
use markdown_it::{MarkdownIt, Node};

use self::context::{Context, Lookups, Needs};
use self::linkify::LinkifyIt;
use crate::Unsupported;
use crate::sanitizer::{AllowList, sanitize};

/// What the rules read: `discourse.limitedSiteSettings`, the feature
/// switches, and the per-cook options. The server builds it from the site
/// settings; the composer's preview receives it as JSON.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RenderSettings {
    /// `breaks`: a newline inside a paragraph is a `<br>`.
    pub breaks: bool,
    /// `markdown_linkify_tlds` when linkify is on (`enable_markdown_linkify`).
    pub linkify_tlds: Option<Vec<String>>,
    /// `linkify`, compiled from linkify_tlds by `compiled`.
    #[serde(skip)]
    pub linkify: Option<Arc<LinkifyIt>>,
    /// `markdown_linkify_tlds` whatever enable_markdown_linkify says: the
    /// engine's `linkify` always has them, and the rich editor finds links
    /// with it as it types (`getLinkify`, docs/rich-editor.md).
    #[serde(default)]
    pub link_matcher_tlds: Vec<String>,
    pub typographer: bool,
    /// `features.mentions`
    pub mentions: bool,
    /// `features.emoji`, `emojiShortcuts` and `inlineEmoji`.
    pub emoji: bool,
    pub emoji_shortcuts: bool,
    pub inline_emoji: bool,
    /// `emojiSet`, and where its images are served from.
    pub emoji_set: String,
    pub emoji_base_path: String,
    /// `customEmoji`: a custom emoji's (lowercase) name to its image url.
    #[serde(default)]
    pub custom_emoji: std::collections::BTreeMap<String, String>,
    /// `emojiDenyList` (`Emoji.denied`): names whose codes are dropped.
    #[serde(default)]
    pub emoji_deny_list: Vec<String>,
    /// `default_code_lang`: the language of a fence that names none.
    pub default_code_lang: String,
    /// `i18n("post.heading_anchor")`
    pub heading_anchor_label: String,
    /// `allowedIframes`: url prefixes an iframe may load.
    pub allowed_iframes: Vec<String>,
    /// `allowedHrefSchemes`: schemes links may use besides http(s).
    pub allowed_href_schemes: Vec<String>,
    /// The checklist plugin's rule (`checklist_enabled`).
    pub checklist: bool,
    /// The footnote plugin (`enable_markdown_footnotes`).
    pub footnotes: bool,
    /// The poll plugin (`poll_enabled`), its option limit and the
    /// `poll.voters` label for no voters.
    pub poll: bool,
    pub poll_maximum_options: i64,
    pub poll_voters_label: String,
    /// The local dates plugin (`discourse_local_dates_enabled`).
    pub local_dates: bool,
    /// `discourse_local_dates_email_format` and `_email_timezone`: the
    /// `data-email-preview` of a date.
    pub local_dates_email_format: String,
    pub local_dates_email_timezone: String,
    /// The spoiler plugin's rules (`spoiler_enabled`).
    pub spoiler: bool,
    /// The policy plugin's `[policy]` (`policy_enabled`).
    pub policy: bool,
    /// discourse-graphviz's `[graphviz]` (`discourse_graphviz_enabled`).
    #[serde(default)]
    pub graphviz: bool,
    /// discourse-math (`discourse_math_enabled`), its `%` asciimath
    /// (`discourse_math_enable_asciimath` with the MathJax provider) and
    /// `\(`, `\[` delimiters (`discourse_math_enable_latex_delimiters`).
    #[serde(default)]
    pub math: bool,
    #[serde(default)]
    pub math_asciimath: bool,
    #[serde(default)]
    pub math_latex_delimiters: bool,
    /// `avatar_sizes`, ascending.
    pub avatar_sizes: Vec<i64>,
    /// `paths.baseUri`
    pub base_path: String,
    /// `limitedSiteSettings.secureUploads`
    pub secure_uploads: bool,
    /// `topicId`: a quote from another topic links to it.
    pub topic_id: Option<i64>,
    /// `forceQuoteLink`
    pub force_quote_link: bool,
    /// `postId`: prefixes heading anchors.
    pub post_id: Option<i64>,
    /// Chat::Message.cook's engine: markdown-it's zero preset with chat's
    /// rules (no headings, rules, references or raw HTML but `kbd` and
    /// `mark`), markdown-it's own replacements for the typographer, and
    /// details off. The other features chat leaves out (poll, checklist,
    /// footnotes, policy) are off in the settings it cooks with.
    pub chat: bool,
    /// chat's `[chat]` transcripts (features["chat-transcript"]:
    /// chat_enabled), with the client strings they write
    /// (`chat.quote.original_channel`, `chat.quote.default_thread_title`).
    #[serde(default)]
    pub chat_transcript: bool,
    #[serde(default)]
    pub chat_quote_original_channel: String,
    #[serde(default)]
    pub chat_quote_default_thread_title: String,
    /// features.onebox: standalone links marked as onebox candidates (off
    /// for tag descriptions, HasCookedTagDescription::COOK_OPTIONS).
    #[serde(default = "onebox_default")]
    pub onebox: bool,
    /// `censoredRegexp` (serialized_regexps_for_action(:censor)).
    #[serde(default)]
    pub censored: Vec<watched_words::Censored>,
    /// `watchedWordsReplace` and `watchedWordsLink` (regexps_for_action),
    /// in the words' order.
    #[serde(default)]
    pub watched_replace: Vec<watched_words::WatchedWord>,
    #[serde(default)]
    pub watched_link: Vec<watched_words::WatchedWord>,
}

impl MarkdownItExt for RenderSettings {}

impl RenderSettings {
    /// Compiles linkify from linkify_tlds, as the settings are received.
    pub fn compiled(mut self) -> Result<Self, Unsupported> {
        self.linkify = match &self.linkify_tlds {
            Some(tlds) => Some(
                LinkifyIt::for_tlds(tlds)
                    .map_err(|_| Unsupported("markdown_linkify_tlds that do not compile"))?,
            ),
            None => None,
        };
        Ok(self)
    }
}

/// What the enabled features put on the allow list (their `allowList`
/// calls), on top of the default one.
fn allow_list(settings: &RenderSettings) -> AllowList {
    let mut list = AllowList::new();
    list.iframes = settings.allowed_iframes.clone();
    list.href_schemes = settings.allowed_href_schemes.clone();
    anchor::allow(&mut list);
    bbcode::allow(&mut list, settings);
    code::allow(&mut list);
    quotes::allow(&mut list);
    table::allow(&mut list);
    text_post_process::allow(&mut list);
    uploads::allow(&mut list);
    if settings.poll {
        poll::allow(&mut list);
    }
    if settings.footnotes {
        footnotes::allow(&mut list);
    }
    if settings.checklist {
        checklist::allow(&mut list);
    }
    if settings.emoji {
        emoji::allow(&mut list);
    }
    if settings.local_dates {
        local_dates::allow(&mut list);
    }
    if settings.math {
        math::allow(&mut list);
    }
    if settings.chat_transcript {
        chat_transcript::allow(&mut list);
    }
    list
}

/// `RenderSettings` as Chat::Message.markdown_options sets them: chat's
/// rules, MARKDOWN_FEATURES leaving out polls, checklists, footnotes and
/// policies while always including inlineEmoji.
pub fn chat_settings(settings: &mut RenderSettings) {
    settings.chat = true;
    settings.poll = false;
    settings.checklist = false;
    settings.footnotes = false;
    settings.policy = false;
    settings.inline_emoji = true;
}

/// chat-transcript.js's `customMarkdownCookFn`: a transcript's messages
/// cooked with chat's limited features (MARKDOWN_FEATURES as given, so no
/// emoji shortcuts and none of the plugins' chat features) and rules plus
/// `image`, which chat's rules have. What it would look up goes to the
/// outer cook; a hashtag, which the chat composer's context would order
/// differently, is refused outside chat.
fn render_chat_fragment(raw: &str, settings: &RenderSettings, ctx: &Context) -> String {
    let mut inner = settings.clone();
    chat_settings(&mut inner);
    inner.emoji_shortcuts = false;
    inner.math = false;
    match render(raw, &inner, ctx.lookups.clone()) {
        Ok((html, needs)) => {
            if !settings.chat && !needs.hashtags.is_empty() {
                ctx.refuse("hashtags in a chat transcript");
            }
            ctx.note_needs(needs);
            html
        }
        Err(Unsupported(what)) => {
            ctx.refuse(what);
            String::new()
        }
    }
}

fn engine(settings: &RenderSettings, lookups: Lookups) -> MarkdownIt {
    let mut md = MarkdownIt::new();
    md.ext.insert(settings.clone());
    md.ext.insert(Context::with(lookups));
    if settings.chat {
        return chat_engine(md);
    }
    markdown_it::plugins::cmark::add(&mut md);
    references::add(&mut md);
    markdown_it::plugins::html::add(&mut md);
    html_img::add(&mut md);
    markdown_it::plugins::extra::strikethrough::add(&mut md);
    markdown_it::plugins::extra::tables::add(&mut md);
    newline::add(&mut md);
    bbcode::add(&mut md);
    checklist::add(&mut md);
    footnotes::add(&mut md);
    math::add(&mut md);
    anchor::add(&mut md);
    link_pipes::add(&mut md);
    blocks::add(&mut md);
    tight::add(&mut md);
    linkify::add(&mut md);
    md
}

/// The parse of `cook`: the parsers, then the core rules in markdown-it's
/// order up to emoji. What follows in `render` is the cook's alone: the
/// censored, heading anchor and watched words rules and the renderer's
/// (breaks, code, tables, tight lists). `uploads` runs upload-protocol,
/// which this port does in one pass with the image and link renderers
/// (images become their HTML), so the rich editor's tree leaves it out.
fn parse(
    md: &MarkdownIt,
    raw: &str,
    settings: &RenderSettings,
    uploads: bool,
) -> Result<Node, Unsupported> {
    let ctx = md.ext.get::<Context>().expect("context");
    let raw = link_pipes::protect(md, raw);
    let mut root: Node = md.parse(&raw);
    untrimmed::restore(&mut root);
    element::seal_inline_code(&mut root);
    footnotes::tail(&mut root);
    bbcode::pair(&mut root, settings);
    if let Some(linkify) = &settings.linkify {
        if let Some(what) = linkify::run(&mut root, linkify, md) {
            return Err(Unsupported(what));
        }
        if settings.onebox {
            onebox::run(&mut root);
        }
    }
    if settings.typographer && settings.chat {
        typographer::markdown_it_apply(&mut root);
    } else if settings.typographer {
        typographer::apply(&mut root);
        smartquotes::run(&mut root, md);
    }
    // markdown-it's text_join, before the core rules Discourse adds.
    text_join::apply(&mut root);
    checklist::run(&mut root, settings);
    if uploads {
        uploads::run(&mut root, settings, ctx);
    }
    text_post_process::apply(&mut root, settings, ctx);
    emoji::run(&mut root, settings).map_err(Unsupported)?;
    Ok(root)
}

/// The rich editor's node tree for `raw` (docs/rich-editor.md): the parse
/// as markdown-it's token stream nests it, built as the rich editor builds
/// its engine: the typographer off, and the onebox, watched words and
/// censored features left out whatever the site's settings say.
pub fn rich_editor_tree(
    raw: &str,
    settings: &RenderSettings,
) -> Result<serde_json::Value, Unsupported> {
    let mut settings = settings.clone();
    settings.typographer = false;
    settings.onebox = false;
    settings.censored.clear();
    settings.watched_replace.clear();
    settings.watched_link.clear();
    // The editor's engine has the site's settings alone: no topic, so a
    // quote names its user rather than linking to another topic.
    settings.topic_id = None;
    settings.force_quote_link = false;
    let md = engine(&settings, Lookups::default());
    let ctx = md.ext.get::<Context>().expect("context");
    let root = parse(&md, raw, &settings, false)?;
    if let Some(what) = ctx.unsupported() {
        return Err(Unsupported(what));
    }
    Ok(tree::doc(&root, &settings.base_path))
}

/// One pass of `cook(raw, options)` of discourse-markdown-it's engine:
/// parse, run the core rules in markdown-it's order, render, sanitize,
/// trim. Returns the HTML and what the pass wanted to look up.
///
/// The crate sorts its core rules by their constraints, which moves
/// unconstrained ones ahead of the inline parser as soon as another rule
/// is pinned before it. So only the parsers run in the crate's chain and
/// the passes over the parsed tree are called here, in order.
pub fn render(
    raw: &str,
    settings: &RenderSettings,
    lookups: Lookups,
) -> Result<(String, Needs), Unsupported> {
    if let Some(what) = table::refuse_glue(raw) {
        return Err(Unsupported(what));
    }
    let md = engine(settings, lookups);
    let ctx = md.ext.get::<Context>().expect("context");
    let mut root = parse(&md, raw, settings, true)?;
    // features/index.js: censored after emoji and code, before anchor.
    watched_words::censor(&mut root, settings).map_err(Unsupported)?;
    anchor::apply(&mut root, settings);
    if settings.breaks {
        root.walk_mut(|node, _| {
            if node.is::<Softbreak>() {
                node.replace(Hardbreak);
            }
        });
    }
    code::apply(&mut root, settings);
    // watched-words: priority 1, after every other feature's rule.
    watched_words::apply(&mut root, settings, &md).map_err(Unsupported)?;
    table::apply(&mut root);
    tight::apply(&mut root);
    let html = sanitize(&table::unglue(&root.render()), &allow_list(settings))
        .trim()
        .to_string();
    if let Some(what) = ctx.unsupported() {
        return Err(Unsupported(what));
    }
    Ok((html, ctx.needs()))
}

/// The engine Chat::Message.markdown_options builds: markdown-it's "zero"
/// preset enabling only chat's rules (autolink, list, backticks, newline,
/// code, fence, image, table, linkify, link, strikethrough, blockquote,
/// emphasis, replacements, escape, entity), with chat's features.
fn chat_engine(mut md: MarkdownIt) -> MarkdownIt {
    use markdown_it::plugins::cmark::{block, inline};
    inline::newline::add(&mut md);
    inline::escape::add(&mut md);
    inline::backticks::add(&mut md);
    inline::emphasis::add(&mut md);
    inline::link::add(&mut md);
    inline::image::add(&mut md);
    inline::autolink::add(&mut md);
    inline::entity::add(&mut md);
    block::code::add(&mut md);
    block::fence::add(&mut md);
    block::blockquote::add(&mut md);
    block::list::add(&mut md);
    block::paragraph::add(&mut md);
    markdown_it::plugins::extra::strikethrough::add(&mut md);
    markdown_it::plugins::extra::tables::add(&mut md);
    newline::add(&mut md);
    bbcode::add(&mut md);
    anchor::add(&mut md);
    link_pipes::add(&mut md);
    blocks::add(&mut md);
    tight::add(&mut md);
    linkify::add(&mut md);
    chat_html::add(&mut md);
    // Chat enables the math features (plugin.rb, enable_markdown_feature).
    math::add(&mut md);
    md
}

fn onebox_default() -> bool {
    true
}

/// PostVotingComment.cook's markdown: markdown-it's "zero" preset
/// (paragraphs and text) enabling only emphasis, backticks, linkify and
/// link, with only the emoji and censored features. Nothing is looked up.
pub fn render_post_voting_comment(
    raw: &str,
    settings: &RenderSettings,
) -> Result<String, Unsupported> {
    use markdown_it::plugins::cmark::{block, inline};
    let mut md = MarkdownIt::new();
    md.ext.insert(settings.clone());
    md.ext.insert(Context::with(Lookups::default()));
    inline::backticks::add(&mut md);
    inline::emphasis::add(&mut md);
    inline::link::add(&mut md);
    block::paragraph::add(&mut md);
    linkify::add(&mut md);
    let ctx = md.ext.get::<Context>().expect("context");
    let mut root: Node = md.parse(raw);
    untrimmed::restore(&mut root);
    element::seal_inline_code(&mut root);
    if let Some(linkify) = &settings.linkify
        && let Some(what) = linkify::run(&mut root, linkify, &md)
    {
        return Err(Unsupported(what));
    }
    text_join::apply(&mut root);
    emoji::run(&mut root, settings).map_err(Unsupported)?;
    watched_words::censor(&mut root, settings).map_err(Unsupported)?;
    let html = sanitize(&root.render(), &allow_list(settings))
        .trim()
        .to_string();
    if let Some(what) = ctx.unsupported() {
        return Err(Unsupported(what));
    }
    Ok(html)
}

/// What follows a class prefix when it is one class: no separator, nor an
/// `&`, which could start a reference to one (the value is still encoded).
fn one_class(rest: &str) -> bool {
    !rest.is_empty() && !rest.contains(|c: char| c.is_whitespace() || c == '&')
}
