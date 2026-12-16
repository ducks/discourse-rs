//! `Email.extract_parts` (lib/email.rb) and `Email::HtmlPreview`
//! (lib/email/html_preview.rb): the text and HTML parts of a post's
//! stored raw email for the incoming email viewer, and the HTML part as
//! the standalone preview document, with its `cid:` images inlined.

use base64::Engine;
use markup5ever_rcdom::{Handle, NodeData};

use super::incoming::{Entity, parse_mime};
use crate::Unsupported;
use crate::sanitize::config::ParserOptions;
use crate::sanitize::dom;

/// `MAX_REPEATED_IMAGE_BYTES`: the extra bytes repeated references to one
/// MIME part may add before they share a CSS variable instead.
const MAX_REPEATED_IMAGE_BYTES: usize = 16 * 1024 * 1024;

/// `Email.extract_parts(raw, for_preview:)`: the decoded text and HTML
/// parts. A multipart message gives its first text/plain and text/html
/// parts (the gem's `find_first_mime_type`, a preorder walk); a single
/// part is the HTML part when its type says text/html, else the text part.
pub fn extract_parts(
    raw: Option<&str>,
    for_preview: bool,
) -> Result<(Option<String>, Option<String>), Unsupported> {
    let mail = parse_mime(raw.unwrap_or(""))?;
    let (text, html) = if mail.multipart() {
        (
            find_first(&mail, "text/plain"),
            find_first(&mail, "text/html"),
        )
    } else if mail
        .field("Content-Type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/html"))
    {
        (None, Some(&mail))
    } else {
        (Some(&mail), None)
    };
    let text = text.map(decoded).transpose()?;
    let mut html = html.map(decoded).transpose()?;
    if for_preview
        && let Some(h) = &html
        && !h.trim().is_empty()
    {
        html = Some(render(h, &mail)?);
    }
    Ok((text, html))
}

/// `all_parts.detect { |p| p.mime_type == mt && !p.attachment? }`
fn find_first<'a>(entity: &'a Entity, mime_type: &str) -> Option<&'a Entity> {
    for part in &entity.parts {
        if part.mime_type() == mime_type && !part.attachment() {
            return Some(part);
        }
        if let Some(found) = find_first(part, mime_type) {
            return Some(found);
        }
    }
    None
}

/// `mail.all_parts`: every descendant part, in preorder.
fn all_parts<'a>(entity: &'a Entity, out: &mut Vec<&'a Entity>) {
    for part in &entity.parts {
        out.push(part);
        all_parts(part, out);
    }
}

/// `part.decoded` for a text part: the transfer encoding undone, read as
/// UTF-8. The gem transcodes other charsets; that is refused.
fn decoded(part: &Entity) -> Result<String, Unsupported> {
    let bytes = part.decoded()?;
    let charset = part.charset().map(|c| c.to_ascii_lowercase());
    if !matches!(
        charset.as_deref(),
        None | Some("utf-8") | Some("utf8") | Some("us-ascii")
    ) {
        return Err(Unsupported(
            "viewing an email part in a charset other than UTF-8",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| Unsupported("viewing an email part that is not valid UTF-8"))
}

/// `Email::HtmlPreview.render(html, mail)`: the HTML as a whole document
/// with a keyboard stop on its body and, for a multipart message that
/// mentions `cid:`, its inline images as data URLs. HTML past the parser's
/// limits is kept as the sender wrote it.
pub fn render(html: &str, mail: &Entity) -> Result<String, Unsupported> {
    let Ok(document) = dom::parse_document(html, &ParserOptions::default()) else {
        return Ok(html.to_string());
    };
    if let Some(body) = find_element(&document, "body") {
        dom::set_attr(&body, "tabindex", "0");
    }
    if mail.multipart() && html.to_ascii_lowercase().contains("cid:") {
        resolve_inline_images(&document, mail, MAX_REPEATED_IMAGE_BYTES)?;
    }
    Ok(dom::to_html(&document))
}

fn local_name(node: &Handle) -> Option<String> {
    match &node.data {
        NodeData::Element { name, .. } => Some(name.local.to_string()),
        _ => None,
    }
}

/// `document.at_css(name)`: the first such element in document order.
fn find_element(node: &Handle, name: &str) -> Option<Handle> {
    for child in dom::children(node) {
        if local_name(&child).as_deref() == Some(name) {
            return Some(child);
        }
        if let Some(found) = find_element(&child, name) {
            return Some(found);
        }
    }
    None
}

/// An attribute the preview may point at an inline image: an img's src
/// or any element's background.
struct Reference {
    element: Handle,
    name: &'static str,
}

/// `document.xpath("//img/@src | //@background")`, in document order (an
/// element's attributes in their order).
fn references(node: &Handle, out: &mut Vec<(Reference, String)>) {
    for child in dom::children(node) {
        if let NodeData::Element { name, attrs, .. } = &child.data {
            for a in attrs.borrow().iter() {
                let attr = &*a.name.local;
                let wanted = if attr == "src" && &*name.local == "img" {
                    Some("src")
                } else if attr == "background" {
                    Some("background")
                } else {
                    None
                };
                if let Some(wanted) = wanted
                    && a.name.ns.is_empty()
                {
                    out.push((
                        Reference {
                            element: child.clone(),
                            name: wanted,
                        },
                        a.value.to_string(),
                    ));
                }
            }
        }
        references(&child, out);
    }
}

/// `attribute.value.strip[/\Acid:(.+)\z/i, 1]`, then
/// `URI::DEFAULT_PARSER.unescape`: the content id the value names.
fn cid(value: &str) -> Option<Vec<u8>> {
    let stripped =
        value.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0' || c == '\x0b');
    let prefix = stripped.get(..4)?;
    if !prefix.eq_ignore_ascii_case("cid:") {
        return None;
    }
    let id = &stripped[4..];
    if id.is_empty() || id.contains('\n') {
        return None;
    }
    let bytes = id.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Some(out)
}

/// `part.content_id` without its angle brackets.
fn content_id(part: &Entity) -> Option<String> {
    let value = part.field("Content-ID")?.trim();
    let value = value.strip_prefix('<').unwrap_or(value);
    let value = value.strip_suffix('>').unwrap_or(value);
    Some(value.to_string())
}

/// `image/[a-z0-9.+-]+`, any case.
fn image_type(mime_type: &str) -> bool {
    mime_type.strip_prefix("image/").is_some_and(|sub| {
        !sub.is_empty()
            && sub
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
    })
}

/// `resolve_inline_images`: each image part a reference names becomes a
/// data URL, the first reference set to it and the rest too while the
/// repeated bytes fit the budget; past it they share a CSS variable on
/// :root, as the image an img shows (`content`) or an element's
/// background-image.
fn resolve_inline_images(
    document: &Handle,
    mail: &Entity,
    mut budget: usize,
) -> Result<(), Unsupported> {
    let mut found = Vec::new();
    references(document, &mut found);
    // group_by: keys in order of first appearance.
    let mut groups: Vec<(Vec<u8>, Vec<Reference>)> = Vec::new();
    for (reference, value) in found {
        let Some(id) = cid(&value) else {
            continue;
        };
        match groups.iter_mut().find(|(k, _)| *k == id) {
            Some((_, list)) => list.push(reference),
            None => groups.push((id, vec![reference])),
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    let mut styles: Vec<String> = Vec::new();
    let mut parts = Vec::new();
    all_parts(mail, &mut parts);
    for part in parts {
        let Some(id) = content_id(part) else {
            continue;
        };
        let mime_type = part.mime_type();
        if !image_type(&mime_type) {
            continue;
        }
        let Some(index) = groups
            .iter()
            .position(|(k, _)| k.as_slice() == id.as_bytes())
        else {
            continue;
        };
        let (_, mut attributes) = groups.remove(index);
        let url = format!(
            "data:{mime_type};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(part.decoded()?)
        );
        let first = attributes.remove(0);
        dom::set_attr(&first.element, first.name, &url);
        let repeat = url.len() * attributes.len();
        if repeat <= budget {
            budget -= repeat;
            for a in &attributes {
                dom::set_attr(&a.element, a.name, &url);
            }
        } else {
            let variable = format!("--discourse-email-image-{}", styles.len());
            styles.push(format!("{variable}:url({url})"));
            for a in &attributes {
                let property = if a.name == "src" {
                    "content"
                } else {
                    "background-image"
                };
                let style = dom::attr(&a.element, "style").unwrap_or_default();
                dom::set_attr(
                    &a.element,
                    "style",
                    &format!("{style};{property}:var({variable})"),
                );
                dom::remove_attr(&a.element, a.name);
            }
        }
    }
    if !styles.is_empty()
        && let Some(head) = find_element(document, "head")
    {
        let style = dom::new_element("style", &[]);
        dom::append(
            &style,
            dom::new_text(&format!(":root{{{}}}", styles.join(";"))),
        );
        dom::append(&head, style);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nsmallest";

    fn inline_mail(html: &str) -> String {
        let image = base64::engine::general_purpose::STANDARD.encode(PNG);
        format!(
            "Content-Type: multipart/related; boundary=b\r\n\r\n--b\r\n\
             Content-Type: text/html; charset=UTF-8\r\n\r\n{html}\r\n--b\r\n\
             Content-Type: image/png\r\nContent-ID: <map@example.test>\r\n\
             Content-Transfer-Encoding: base64\r\n\r\n{image}\r\n--b--\r\n"
        )
    }

    #[test]
    fn previews_a_single_html_part_with_a_keyboard_stop() {
        let raw = "Content-Type: text/html; charset=UTF-8\r\n\r\n<p>Received by email.</p>";
        let (text, html) = extract_parts(Some(raw), true).unwrap();
        assert_eq!(text, None);
        assert_eq!(
            html.unwrap(),
            "<html><head></head><body tabindex=\"0\"><p>Received by email.</p></body></html>"
        );
    }

    #[test]
    fn keeps_the_attribute_order_and_drops_a_leading_pre_newline() {
        let raw = "Content-Type: text/html\r\n\r\n<!DOCTYPE html><html><body tabindex=1 class=x><pre>\nx</pre>";
        let (_, html) = extract_parts(Some(raw), true).unwrap();
        assert_eq!(
            html.unwrap(),
            "<!DOCTYPE html><html><head></head><body tabindex=\"0\" class=\"x\"><pre>x</pre></body></html>"
        );
    }

    #[test]
    fn missing_email_has_an_empty_text_part() {
        assert_eq!(
            extract_parts(None, false).unwrap(),
            (Some(String::new()), None)
        );
        let (text, html) = extract_parts(Some("Content-Type: image/png\r\n\r\nxx"), false).unwrap();
        assert_eq!((text.as_deref(), html), (Some("xx"), None));
    }

    #[test]
    fn inlines_cid_images_only_in_the_preview() {
        let raw = inline_mail("<img src=\"CID:map%40example.test\"><img src=\"cid:missing\">");
        let (_, plain) = extract_parts(Some(&raw), false).unwrap();
        assert_eq!(
            plain.unwrap(),
            "<img src=\"CID:map%40example.test\"><img src=\"cid:missing\">"
        );
        let (_, preview) = extract_parts(Some(&raw), true).unwrap();
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG)
        );
        assert_eq!(
            preview.unwrap(),
            format!(
                "<html><head></head><body tabindex=\"0\"><img src=\"{url}\"><img src=\"cid:missing\"></body></html>"
            )
        );
    }

    #[test]
    fn shares_large_repeated_images_through_a_css_variable() {
        let raw = inline_mail(
            "<img src=\"cid:map@example.test\"><img src=\"cid:map@example.test\"><table background=\"cid:map@example.test\"></table>",
        );
        let mail = parse_mime(&raw).unwrap();
        let (_, html) = extract_parts(Some(&raw), false).unwrap();
        let document = dom::parse_document(&html.unwrap(), &ParserOptions::default()).unwrap();
        resolve_inline_images(&document, &mail, 0).unwrap();
        let url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(PNG)
        );
        assert_eq!(
            dom::to_html(&document),
            format!(
                "<html><head><style>:root{{--discourse-email-image-0:url({url})}}</style></head><body>\
                 <img src=\"{url}\"><img style=\";content:var(--discourse-email-image-0)\">\
                 <table style=\";background-image:var(--discourse-email-image-0)\"></table></body></html>"
            )
        );
    }

    #[test]
    fn nested_parts_are_found_in_preorder() {
        let raw = "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\
                   Content-Type: multipart/alternative; boundary=c\r\n\r\n--c\r\n\
                   Content-Type: text/plain\r\n\r\ninner\r\n--c--\r\n--b\r\n\
                   Content-Type: text/plain\r\n\r\nouter\r\n--b--\r\n";
        let (text, _) = extract_parts(Some(raw), false).unwrap();
        assert_eq!(text.as_deref(), Some("inner"));
    }

    #[test]
    fn cid_matches_rubys_pattern() {
        assert_eq!(cid(" cid:a%40b "), Some(b"a@b".to_vec()));
        assert_eq!(cid("cid:"), None);
        assert_eq!(cid("cid:a\nb"), None);
        assert_eq!(cid("http://x"), None);
    }
}
