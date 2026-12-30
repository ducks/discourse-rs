//! `PrettyText.excerpt` and lib/excerpt_parser.rb: a cooked post reduced to
//! `length` characters of escaped text, keeping links (and optionally
//! emoji images, newlines, quotes...), with `&hellip;` at the cut.
//!
//! Rails parses the HTML5 fragment, strips lightbox metadata and oneboxed
//! media, re-serializes, then walks it with a SAX parser. The walk here is
//! over the html5ever tree directly; the cooked HTML Discourse writes is
//! well-formed, so the two agree.

use html5ever::tendril::TendrilSink;
use html5ever::{ParseOpts, local_name, namespace_url, ns, parse_fragment};
use markup5ever_rcdom::{Handle, NodeData, RcDom};

/// `ExcerptParser` options (the `options` hash of PrettyText.excerpt).
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub strip_links: bool,
    pub text_entities: bool,
    pub keep_newlines: bool,
    pub keep_emoji_images: bool,
    pub keep_onebox_source: bool,
    pub keep_onebox_body: bool,
    pub keep_quotes: bool,
    pub keep_svg: bool,
    pub remap_emoji: bool,
    /// `Emoji.denied`, which remapped emoji consult (lookup_unicode).
    pub denied_emojis: Vec<String>,
    pub image_mode: ImageMode,
    /// discourse-ai's reduce_excerpt handler: `details` removed.
    pub strip_details: bool,
    pub plain_hashtags: bool,
    /// `options[:post]`'s url (Post#excerpt passes the post), for the poll
    /// plugin's link.
    pub post_url: Option<String>,
}

/// `IMAGE_MODES`: the default (no option) shows `[alt]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageMode {
    #[default]
    Alt,
    Strip,
    Markdown,
    Keep,
}

/// The bundled plugins' `reduce_excerpt` handlers that run: Plugin#on runs
/// a handler only while its plugin's enabled setting is on
/// (lib/plugin/instance.rb:692).
#[derive(Debug, Clone, Copy)]
pub struct Plugins {
    /// spoiler-alert (`spoiler_enabled`): `.spoiler` removed.
    pub spoiler: bool,
    /// poll (`poll_enabled`): `div.poll` replaced by a link to the post.
    pub poll: bool,
    /// discourse-local-dates (`discourse_local_dates_enabled`): " (UTC)"
    /// after each date.
    pub local_dates: bool,
}

impl Plugins {
    /// Every handler on, as with each plugin's enabled setting at its
    /// default.
    pub const ALL: Plugins = Plugins {
        spoiler: true,
        poll: true,
        local_dates: true,
    };

    pub fn from_settings(
        settings: &crate::site_settings::SiteSettings,
    ) -> Result<Self, crate::site_settings::SettingError> {
        Ok(Plugins {
            spoiler: settings.get("spoiler_enabled")?.truthy(),
            poll: crate::plugins::poll::enabled(settings)?,
            local_dates: crate::plugins::local_dates::enabled(settings)?,
        })
    }
}

/// `PrettyText.excerpt(html, max_length, options)`, with the plugins whose
/// handlers run.
pub fn excerpt(html: &str, max_length: usize, options: &Options, plugins: Plugins) -> String {
    if html.trim().is_empty() {
        return String::new();
    }
    let dom = parse(html);
    // get_excerpt: a custom excerpt span lifts the length limit.
    let length = if html.contains("excerpt") && has_custom_excerpt(html) {
        html.chars().count()
    } else {
        max_length
    };
    let mut parser = Parser {
        length,
        excerpt: String::new(),
        current_length: 0,
        options: options.clone(),
        plugins,
        in_a: false,
        in_quote: false,
        in_details_depth: 0,
        in_summary: false,
        in_svg: false,
        start_excerpt: false,
        start_hashtag_icon: false,
    };
    let _ = parser.walk_children(&dom.document);
    let mut out = crate::ruby::strip(&parser.excerpt).to_string();
    if options.keep_onebox_source || options.keep_onebox_body {
        out = collapse_newlines(&out);
    }
    if options.text_entities {
        out = html_escape::decode_html_entities(&out).into_owned();
    }
    out
}

fn parse(html: &str) -> RcDom {
    let context = html5ever::QualName::new(None, ns!(html), local_name!("body"));
    parse_fragment(RcDom::default(), ParseOpts::default(), context, vec![])
        .from_utf8()
        .read_from(&mut html.as_bytes())
        .expect("reading from a byte slice cannot fail")
}

/// `CUSTOM_EXCERPT_REGEX`: `<span|div ... class="excerpt" ...>`
fn has_custom_excerpt(html: &str) -> bool {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r#"<\s*(span|div)[^>]*class\s*=\s*['"]excerpt['"][^>]*>"#).unwrap()
    })
    .is_match(html)
}

/// `gsub(/\s*\n+\s*/, "\n\n")`
fn collapse_newlines(s: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\s*\n+\s*").unwrap())
        .replace_all(s, "\n\n")
        .into_owned()
}

/// `ERB::Util.html_escape`
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

struct Done;

struct Parser {
    length: usize,
    excerpt: String,
    current_length: usize,
    options: Options,
    plugins: Plugins,
    in_a: bool,
    in_quote: bool,
    in_details_depth: usize,
    in_summary: bool,
    in_svg: bool,
    start_excerpt: bool,
    start_hashtag_icon: bool,
}

type Attrs = Vec<(String, String)>;

fn attr<'a>(attrs: &'a Attrs, name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn class_includes(attrs: &Attrs, class: &str) -> bool {
    attr(attrs, "class").is_some_and(|c| c.contains(class))
}

impl Parser {
    fn walk_children(&mut self, node: &Handle) -> Result<(), Done> {
        let children: Vec<Handle> = node.children.borrow().iter().cloned().collect();
        for child in children {
            self.walk(&child)?;
        }
        Ok(())
    }

    fn walk(&mut self, node: &Handle) -> Result<(), Done> {
        match &node.data {
            NodeData::Text { contents } => {
                // Rails walks doc.to_html with libxml2's SAX parser, which
                // hands each entity the serializer wrote (&amp; &lt; &gt;
                // &nbsp;) to `characters` on its own. Where a text node is
                // cut depends on it: a piece that starts at the limit still
                // gives its first character.
                let text = contents.borrow().to_string();
                let mut start = 0;
                for (i, c) in text.char_indices() {
                    if matches!(c, '&' | '<' | '>' | '\u{a0}') {
                        if start < i {
                            self.characters(&text[start..i], true, true, true)?;
                        }
                        let end = i + c.len_utf8();
                        self.characters(&text[i..end], true, true, true)?;
                        start = end;
                    }
                }
                if start < text.len() {
                    self.characters(&text[start..], true, true, true)?;
                }
                Ok(())
            }
            NodeData::Element { name, attrs, .. } => {
                let tag = name.local.to_string();
                let attrs: Attrs = attrs
                    .borrow()
                    .iter()
                    .map(|a| (a.name.local.to_string(), a.value.to_string()))
                    .collect();
                // The fragment parser wraps everything in an <html> root.
                if tag == "html" {
                    return self.walk_children(node);
                }
                // The bundled plugins' reduce_excerpt handlers. spoiler-alert:
                // `.spoiler` removed.
                if self.plugins.spoiler && has_class(&attrs, "spoiler") {
                    return Ok(());
                }
                // poll: `div.poll` replaced by a link to the post, or by the
                // word alone without one (poll.poll in server.en.yml).
                if self.plugins.poll && tag == "div" && has_class(&attrs, "poll") {
                    let replacement = match &self.options.post_url {
                        Some(url) => format!("<a href='{}'>poll</a>", html_escape(url)),
                        None => "poll".to_string(),
                    };
                    return self.walk_children(&parse(&replacement).document);
                }
                // discourse-local-dates: the date's text with " (UTC)" after.
                if self.plugins.local_dates && has_class(&attrs, "discourse-local-date") {
                    if self.start_element(&tag, &attrs)? {
                        let text = format!("{} (UTC)", text_content(node));
                        self.characters(&text, true, true, true)?;
                    }
                    return self.end_element(&tag);
                }
                if self.options.strip_details && tag == "details" {
                    return Ok(());
                }
                // strip_image_wrapping / strip_oneboxed_media
                if (tag == "div" && class_includes(&attrs, "meta") && inside_lightbox(node))
                    || tag == "audio"
                    || tag == "video"
                    || class_includes(&attrs, "video-onebox")
                {
                    return Ok(());
                }
                // convert_hashtag_links_to_plaintext
                if self.options.plain_hashtags
                    && tag == "a"
                    && class_includes(&attrs, "hashtag-cooked")
                {
                    let slug = attr(&attrs, "data-slug").unwrap_or("");
                    return self.characters(&format!("#{slug}"), true, true, true);
                }
                if self.start_element(&tag, &attrs)? {
                    self.walk_children(node)?;
                }
                self.end_element(&tag)
            }
            NodeData::Document => self.walk_children(node),
            _ => Ok(()),
        }
    }

    fn include_tag(&mut self, name: &str, attrs: &Attrs) -> Result<(), Done> {
        let rendered: Vec<String> = attrs
            .iter()
            .map(|(k, v)| format!("{k}=\"{}\"", escape_attribute(v)))
            .collect();
        self.characters(
            &format!("<{name} {}>", rendered.join(" ")),
            false,
            false,
            false,
        )
    }

    /// Returns whether the element's children should be walked (images
    /// and the like are leaves either way).
    fn start_element(&mut self, name: &str, attrs: &Attrs) -> Result<bool, Done> {
        match name {
            "img" => {
                if class_includes(attrs, "emoji") {
                    if self.options.remap_emoji {
                        let alt = attr(attrs, "alt").unwrap_or("");
                        let title = alt.replace(':', "");
                        let text =
                            crate::emoji::lookup_unicode(&title, &self.options.denied_emojis)
                                .map(str::to_string)
                                .unwrap_or_else(|| alt.to_string());
                        self.characters(&text, true, true, true)?;
                    } else if self.options.keep_emoji_images {
                        self.include_tag(name, attrs)?;
                    } else {
                        let alt = attr(attrs, "alt").unwrap_or("").to_string();
                        self.characters(&alt, true, true, true)?;
                    }
                    return Ok(false);
                }
                match self.options.image_mode {
                    ImageMode::Keep => self.include_tag(name, attrs)?,
                    ImageMode::Strip => {}
                    mode => {
                        if mode == ImageMode::Markdown {
                            self.characters("!", true, true, true)?;
                        }
                        if let Some(alt) = attr(attrs, "alt").filter(|a| !a.is_empty()) {
                            self.characters(&format!("[{alt}]"), true, true, true)?;
                        } else if let Some(title) = attr(attrs, "title").filter(|t| !t.is_empty()) {
                            self.characters(&format!("[{title}]"), true, true, true)?;
                        } else {
                            self.characters("[image]", true, true, true)?;
                        }
                        if mode == ImageMode::Markdown {
                            let src = attr(attrs, "src").unwrap_or("").to_string();
                            self.characters(&format!("({src})"), true, true, true)?;
                        }
                    }
                }
                Ok(false)
            }
            "a" => {
                if !self.options.strip_links {
                    self.include_tag(name, attrs)?;
                    self.in_a = true;
                }
                Ok(true)
            }
            "aside" => {
                if !(self.options.keep_onebox_source || self.options.keep_onebox_body)
                    || !class_includes(attrs, "onebox")
                {
                    self.in_quote = true;
                }
                if class_includes(attrs, "quote")
                    && (self.options.keep_quotes
                        || (self.options.keep_onebox_body
                            && attr(attrs, "data-topic").is_some_and(|t| !t.is_empty())))
                {
                    self.in_quote = false;
                }
                Ok(true)
            }
            "article" => {
                if attr(attrs, "class") == Some("onebox-body") {
                    self.in_quote = !self.options.keep_onebox_body;
                }
                Ok(true)
            }
            "header" => {
                if attr(attrs, "class") == Some("source") {
                    self.in_quote = !self.options.keep_onebox_source;
                }
                Ok(true)
            }
            "div" | "span" => {
                if class_includes(attrs, "excerpt")
                    && !attr(attrs, "class").is_some_and(|c| c.contains("excerpt hidden"))
                {
                    self.excerpt.clear();
                    self.current_length = 0;
                    self.start_excerpt = true;
                } else if class_includes(attrs, "hashtag-icon-placeholder") {
                    self.start_hashtag_icon = true;
                    self.include_tag(name, attrs)?;
                }
                Ok(true)
            }
            "details" => {
                self.in_details_depth += 1;
                Ok(true)
            }
            "summary" => {
                if self.in_details_depth == 1 && !self.in_summary {
                    self.in_summary = true;
                    self.characters("\u{25b6} ", false, false, false)?;
                }
                Ok(true)
            }
            "svg" => {
                if class_includes(attrs, "d-icon") && self.options.keep_svg {
                    self.include_tag(name, attrs)?;
                    self.in_svg = true;
                }
                Ok(true)
            }
            "use" => {
                if self.in_svg && self.options.keep_svg {
                    self.include_tag(name, attrs)?;
                }
                Ok(true)
            }
            _ => Ok(true),
        }
    }

    fn end_element(&mut self, name: &str) -> Result<(), Done> {
        match name {
            "a" => {
                if !self.options.strip_links {
                    self.characters("</a>", false, false, false)?;
                    self.in_a = false;
                }
            }
            "p" | "br" => {
                if self.options.keep_newlines {
                    self.characters("<br>", false, false, false)?;
                } else {
                    self.characters(" ", true, true, true)?;
                }
            }
            "aside" => self.in_quote = false,
            "details" => self.in_details_depth -= 1,
            "summary" => {
                if self.in_details_depth == 1 {
                    self.in_summary = false;
                }
            }
            "div" | "span" => {
                if self.start_excerpt {
                    return Err(Done);
                }
                if self.start_hashtag_icon {
                    self.characters("</span>", false, false, false)?;
                }
            }
            "svg" => {
                if self.options.keep_svg {
                    self.characters("</svg>", false, false, false)?;
                }
                self.in_svg = false;
            }
            "use" if self.options.keep_svg => {
                self.characters("</use>", false, false, false)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn characters(
        &mut self,
        string: &str,
        truncate: bool,
        count_it: bool,
        encode: bool,
    ) -> Result<(), Done> {
        if self.in_quote
            || self.in_details_depth > 1
            || (self.in_details_depth == 1 && !self.in_summary)
        {
            return Ok(());
        }
        let encode = |s: &str| {
            if encode {
                html_escape(s)
            } else {
                s.to_string()
            }
        };
        let len = string.chars().count();
        if count_it && self.current_length + len > self.length {
            let length = self.length.saturating_sub(self.current_length + 1);
            if truncate && !is_emoji(string) {
                // string[0..length] is inclusive of `length`.
                let head: String = string.chars().take(length + 1).collect();
                self.excerpt.push_str(&encode(&head));
            }
            self.excerpt.push_str(if self.options.text_entities {
                "..."
            } else {
                "&hellip;"
            });
            if self.in_a {
                self.excerpt.push_str("</a>");
            }
            return Err(Done);
        }
        self.excerpt.push_str(&encode(string));
        if count_it {
            self.current_length += len;
        }
        Ok(())
    }
}

/// `/\A:\w+:\Z/`
fn is_emoji(s: &str) -> bool {
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.len() > 2
        && s.starts_with(':')
        && s.ends_with(':')
        && s[1..s.len() - 1]
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_')
}

fn escape_attribute(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('"', "&#34;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// `.lightbox-wrapper .meta`: a descendant of a lightbox wrapper.
fn inside_lightbox(node: &Handle) -> bool {
    let mut current: Option<Handle> = node.parent.take().and_then(|w| {
        let strong = w.upgrade();
        node.parent.set(Some(w));
        strong
    });
    while let Some(n) = current {
        if let NodeData::Element { attrs, .. } = &n.data {
            let classes: Vec<String> = attrs
                .borrow()
                .iter()
                .filter(|a| a.name.local.to_string() == "class")
                .map(|a| a.value.to_string())
                .collect();
            if classes
                .iter()
                .any(|c| c.split_whitespace().any(|w| w == "lightbox-wrapper"))
            {
                return true;
            }
        }
        current = n.parent.take().and_then(|w| {
            let strong = w.upgrade();
            n.parent.set(Some(w));
            strong
        });
    }
    false
}

/// Nokogiri's `.css(".name")`: `name` is one of the element's classes.
fn has_class(attrs: &Attrs, class: &str) -> bool {
    attr(attrs, "class").is_some_and(|c| c.split_ascii_whitespace().any(|c| c == class))
}

/// A node's `content`: every text node under it concatenated.
fn text_content(node: &Handle) -> String {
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

/// `Nokogiri::HTML5.fragment(html).text`: every text node concatenated.
pub fn fragment_text(html: &str) -> String {
    text_content(&parse(html).document)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(html: &str, len: usize) -> String {
        excerpt(html, len, &Options::default(), Plugins::ALL)
    }

    #[test]
    fn plain_paragraphs() {
        assert_eq!(plain("<p>hello world</p>", 300), "hello world");
        // The newline between paragraphs is a text node of its own.
        assert_eq!(plain("<p>one</p>\n<p>two</p>", 300), "one \ntwo");
        assert_eq!(plain("", 300), "");
        assert_eq!(plain("<p>a &amp; b &lt; c</p>", 300), "a &amp; b &lt; c");
    }

    #[test]
    fn keeps_no_break_spaces_at_the_ends() {
        // Rails' excerpt.strip leaves U+00A0 (values from PrettyText.excerpt).
        assert_eq!(
            plain("<p>No it doesn’t.&nbsp;</p>", 300),
            "No it doesn’t.\u{a0}"
        );
        assert_eq!(plain("<p>&nbsp;lead</p>", 300), "\u{a0}lead");
        let emoji = "<img src=\"/images/emoji/twitter/wink.png?v=15\" title=\":wink:\" class=\"emoji\" alt=\":wink:\" loading=\"lazy\" width=\"20\" height=\"20\">";
        let options = Options {
            keep_emoji_images: true,
            ..Default::default()
        };
        assert_eq!(
            excerpt(
                &format!("<p>wink {emoji} &nbsp;</p>"),
                300,
                &options,
                Plugins::ALL
            ),
            format!("wink {emoji} \u{a0}")
        );
    }

    #[test]
    fn bundled_plugins_reduce_excerpts() {
        // Values from Rails' PrettyText.excerpt with the plugins loaded.
        assert_eq!(
            plain(
                "<p>before</p>\n<div class=\"spoiler\">\n<p>hidden <a href=\"https://example.com\">link</a></p>\n</div>\n<p>after</p>",
                300
            ),
            "before \n\nafter"
        );
        assert_eq!(
            plain("<p>a <span class=\"spoiler\">secret</span> b</p>", 300),
            "a  b"
        );
        let poll = "<p>before</p>\n<div class=\"poll\" data-poll-status=\"open\" data-poll-name=\"poll\">\n<div class=\"poll-container\">\n<ul>\n<li data-poll-option-id=\"a\">Yes</li>\n</ul>\n</div>\n</div>\n<p>after</p>";
        assert_eq!(plain(poll, 300), "before \npoll\nafter");
        let with_post = Options {
            post_url: Some("/t/a-poll-topic/12/3".into()),
            ..Default::default()
        };
        assert_eq!(
            excerpt(poll, 300, &with_post, Plugins::ALL),
            "before \n<a href=\"/t/a-poll-topic/12/3\">poll</a>\nafter"
        );
        assert_eq!(
            plain(
                "<p>at <span data-date=\"2026-10-07\" data-time=\"10:00:00\" class=\"discourse-local-date\" data-timezone=\"UTC\" data-email-preview=\"2026-10-07T10:00:00Z UTC\">2026-10-07T10:00:00Z</span> ok</p>",
                300
            ),
            "at 2026-10-07T10:00:00Z (UTC) ok"
        );
    }

    #[test]
    fn a_disabled_plugins_markup_is_left_as_it_is() {
        // Plugin#on skips the handler, so the excerpt parser meets the
        // markup as it would any other: the spoiler's text, the poll's
        // options and the date without " (UTC)" stay.
        let off = |plugins: Plugins, html: &str| excerpt(html, 300, &Options::default(), plugins);
        let spoiler = "<p>before</p>\n<div class=\"spoiler\">\n<p>hidden <a href=\"https://example.com\">link</a></p>\n</div>\n<p>after</p>";
        let no_spoiler = Plugins {
            spoiler: false,
            ..Plugins::ALL
        };
        assert_eq!(
            off(no_spoiler, spoiler),
            "before \n\nhidden <a href=\"https://example.com\">link</a> \n\nafter"
        );
        assert_eq!(
            off(
                no_spoiler,
                "<p>a <span class=\"spoiler\">secret</span> b</p>"
            ),
            "a secret b"
        );
        let poll = "<p>before</p>\n<div class=\"poll\" data-poll-status=\"open\" data-poll-name=\"poll\">\n<div class=\"poll-container\">\n<ul>\n<li data-poll-option-id=\"a\">Yes</li>\n</ul>\n</div>\n</div>\n<p>after</p>";
        let no_poll = Plugins {
            poll: false,
            ..Plugins::ALL
        };
        assert_eq!(off(no_poll, poll), "before \n\n\n\nYes\n\n\n\nafter");
        let date = "<p>at <span data-date=\"2026-10-07\" data-time=\"10:00:00\" class=\"discourse-local-date\" data-timezone=\"UTC\" data-email-preview=\"2026-10-07T10:00:00Z UTC\">2026-10-07T10:00:00Z</span> ok</p>";
        let no_dates = Plugins {
            local_dates: false,
            ..Plugins::ALL
        };
        assert_eq!(off(no_dates, date), "at 2026-10-07T10:00:00Z ok");
        // Each switch reaches only its own plugin's markup.
        assert_eq!(off(no_spoiler, poll), off(Plugins::ALL, poll));
        assert_eq!(off(no_poll, date), off(Plugins::ALL, date));
        assert_eq!(off(no_dates, spoiler), off(Plugins::ALL, spoiler));
    }

    #[test]
    fn plugins_follow_their_enabled_settings() {
        use crate::config::GlobalSettings;
        use crate::site_settings::{Definitions, SiteSettings, Value};
        let defs = Definitions::vendored().unwrap();
        let s = SiteSettings::resolve(&defs, vec![], &GlobalSettings::default()).unwrap();
        let on = Plugins::from_settings(&s).unwrap();
        assert!(on.spoiler && on.poll && on.local_dates);
        let off = |name: &str| Plugins::from_settings(&s.with(name, Value::Bool(false))).unwrap();
        let p = off("spoiler_enabled");
        assert!(!p.spoiler && p.poll && p.local_dates);
        let p = off("poll_enabled");
        assert!(p.spoiler && !p.poll && p.local_dates);
        let p = off("discourse_local_dates_enabled");
        assert!(p.spoiler && p.poll && !p.local_dates);
    }

    #[test]
    fn cuts_where_rails_sax_pieces_fall() {
        // An escaped character is a piece of its own, and a piece starting
        // at the limit still gives one character (values from Rails).
        assert_eq!(plain("<p>abcd</p>", 2), "ab&hellip;");
        assert_eq!(plain("<p>ab&lt;cd</p>", 2), "ab&lt;&hellip;");
        assert_eq!(plain("<p>ab&amp;cd</p>", 2), "ab&amp;&hellip;");
        assert_eq!(plain("<p>ab&nbsp;cd</p>", 2), "ab\u{a0}&hellip;");
        assert_eq!(plain("<p>ab&gt;cd</p>", 3), "ab&gt;c&hellip;");
    }

    #[test]
    fn truncates_with_an_ellipsis() {
        assert_eq!(plain("<p>abcdefghij</p>", 5), "abcde&hellip;");
        // The paragraph's trailing space is what crosses the limit.
        assert_eq!(plain("<p>abcde</p>", 5), "abcde &hellip;");
        // Inside a link the closing tag is appended after the cut.
        assert_eq!(
            plain("<p>see <a href=\"/x\">this link</a></p>", 6),
            "see <a href=\"/x\">th&hellip;</a>"
        );
    }

    #[test]
    fn keeps_links_and_images() {
        assert_eq!(
            plain(
                "<p><a href=\"https://x.test/?a=1&b=2\" rel=\"noopener\">x</a></p>",
                300
            ),
            "<a href=\"https://x.test/?a=1&amp;b=2\" rel=\"noopener\">x</a>"
        );
        let opts = Options {
            strip_links: true,
            ..Options::default()
        };
        assert_eq!(
            excerpt("<p><a href=\"/x\">x</a> y</p>", 300, &opts, Plugins::ALL),
            "x y"
        );
        assert_eq!(
            plain("<p><img src=\"/i.png\" alt=\"pic\"></p>", 300),
            "[pic]"
        );
        assert_eq!(plain("<p><img src=\"/i.png\"></p>", 300), "[image]");
        let opts = Options {
            keep_emoji_images: true,
            ..Options::default()
        };
        assert_eq!(
            excerpt(
                "<p>hi <img src=\"/e.png\" title=\":wave:\" class=\"emoji\" alt=\":wave:\"></p>",
                300,
                &opts,
                Plugins::ALL
            ),
            "hi <img src=\"/e.png\" title=\":wave:\" class=\"emoji\" alt=\":wave:\">"
        );
        assert_eq!(
            plain(
                "<p>hi <img src=\"/e.png\" class=\"emoji\" alt=\":wave:\"></p>",
                300
            ),
            "hi :wave:"
        );
    }

    #[test]
    fn quotes_details_and_custom_excerpts() {
        assert_eq!(
            plain(
                "<aside class=\"quote\"><blockquote><p>quoted</p></blockquote></aside><p>mine</p>",
                300
            ),
            "mine"
        );
        let opts = Options {
            keep_quotes: true,
            ..Options::default()
        };
        assert_eq!(
            excerpt(
                "<aside class=\"quote\"><blockquote><p>quoted</p></blockquote></aside><p>mine</p>",
                300,
                &opts,
                Plugins::ALL
            ),
            "quoted mine"
        );
        assert_eq!(
            plain(
                "<details><summary>sum</summary><p>hidden</p></details><p>after</p>",
                300
            ),
            "\u{25b6} sumafter"
        );
        assert_eq!(
            plain(
                "<p>intro</p><div class=\"excerpt\"><p>the excerpt</p></div><p>more</p>",
                5
            ),
            "the excerpt"
        );
        let opts = Options {
            keep_newlines: true,
            ..Options::default()
        };
        assert_eq!(
            excerpt("<p>a</p><p>b</p>", 300, &opts, Plugins::ALL),
            "a<br>b<br>"
        );
    }
}
