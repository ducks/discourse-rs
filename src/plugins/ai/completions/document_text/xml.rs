//! A small XML reader that, like libxml2 told to recover, makes what tree
//! it can of a broken document. Namespaces are dropped
//! (`remove_namespaces!`), so names are local names.

/// libxml2's `xmlParserMaxDepth`: deeper, it stops reading.
const MAX_DEPTH: usize = 256;

#[derive(Debug, Default)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Child>,
}

#[derive(Debug)]
pub enum Child {
    Element(Element),
    Text(String),
    Cdata(String),
}

impl Element {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|c| match c {
            Child::Element(e) => Some(e),
            _ => None,
        })
    }

    /// `xpath("./name")`
    pub fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.elements().filter(move |e| e.name == name)
    }

    /// `at_xpath("./name")`
    pub fn first(&self, name: &str) -> Option<&Element> {
        self.elements().find(|e| e.name == name)
    }

    /// The element and those under it, in document order.
    pub fn descendants_or_self(&self) -> Vec<&Element> {
        let mut out = Vec::new();
        let mut stack = vec![self];
        while let Some(e) = stack.pop() {
            out.push(e);
            let from = stack.len();
            stack.extend(e.elements());
            stack[from..].reverse();
        }
        out
    }

    /// `xpath("//parent/child")` from the root.
    pub fn all_under<'a>(&'a self, parent: &str, child: &'a str) -> Vec<&'a Element> {
        self.descendants_or_self()
            .into_iter()
            .filter(|e| e.name == parent)
            .flat_map(|e| e.named(child))
            .collect()
    }

    /// `text`: all the text under it.
    pub fn text(&self) -> String {
        let mut out = String::new();
        self.collect_text(&mut out);
        out
    }

    fn collect_text(&self, out: &mut String) {
        for child in &self.children {
            match child {
                Child::Element(e) => e.collect_text(out),
                Child::Text(t) | Child::Cdata(t) => out.push_str(t),
            }
        }
    }
}

/// The document's root element, None when it has none.
pub fn parse(xml: &str) -> Option<Element> {
    let xml = xml.replace("\r\n", "\n").replace('\r', "\n");
    let mut rest = xml.as_str();
    let mut stack: Vec<Element> = Vec::new();
    while !rest.is_empty() {
        let Some(markup) = rest.strip_prefix('<') else {
            let end = rest.find('<').unwrap_or(rest.len());
            if let Some(top) = stack.last_mut() {
                let text = unescape(&rest[..end]);
                if !text.is_empty() {
                    top.children.push(Child::Text(text));
                }
            }
            rest = &rest[end..];
            continue;
        };
        if let Some(comment) = markup.strip_prefix("!--") {
            rest = after(comment, "-->");
        } else if let Some(cdata) = markup.strip_prefix("![CDATA[") {
            let end = cdata.find("]]>").unwrap_or(cdata.len());
            if let Some(top) = stack.last_mut() {
                top.children.push(Child::Cdata(cdata[..end].to_string()));
            }
            rest = after(cdata, "]]>");
        } else if markup.starts_with('?') {
            rest = after(markup, "?>");
        } else if markup.starts_with('!') {
            rest = after_doctype(markup);
        } else if markup.starts_with('/') {
            // Whatever name it gives, it ends the element that is open.
            rest = after(markup, ">");
            if stack.len() <= 1 {
                break;
            }
            close(&mut stack);
        } else {
            let Some((element, empty, after)) = start_tag(markup) else {
                // A `<` that opens nothing: libxml2 passes over it.
                rest = markup;
                continue;
            };
            rest = after;
            if stack.len() >= MAX_DEPTH {
                break;
            }
            stack.push(element);
            if empty {
                if stack.len() == 1 {
                    break;
                }
                close(&mut stack);
            }
        }
    }
    while stack.len() > 1 {
        close(&mut stack);
    }
    stack.pop()
}

fn close(stack: &mut Vec<Element>) {
    if let Some(done) = stack.pop()
        && let Some(parent) = stack.last_mut()
    {
        parent.children.push(Child::Element(done));
    }
}

fn after<'a>(s: &'a str, end: &str) -> &'a str {
    s.find(end).map_or("", |i| &s[i + end.len()..])
}

/// Past a DOCTYPE, its internal subset included.
fn after_doctype(s: &str) -> &str {
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            '>' if depth <= 0 => return &s[i + 1..],
            _ => {}
        }
    }
    ""
}

fn is_name(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | ':' | '-' | '.')
}

fn local(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, l)| l)
}

fn start_tag(s: &str) -> Option<(Element, bool, &str)> {
    let end = s.find(|c| !is_name(c)).unwrap_or(s.len());
    let name = &s[..end];
    if !name.starts_with(|c: char| c.is_alphabetic() || c == '_' || c == ':') {
        return None;
    }
    let mut element = Element {
        name: local(name).to_string(),
        ..Element::default()
    };
    let mut rest = &s[end..];
    loop {
        rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("/>") {
            return Some((element, true, r));
        }
        if let Some(r) = rest.strip_prefix('>') {
            return Some((element, false, r));
        }
        let end = rest.find(|c| !is_name(c)).unwrap_or(rest.len());
        let attr = &rest[..end];
        let value = rest[end..]
            .trim_start()
            .strip_prefix('=')
            .map(str::trim_start);
        let quoted = value.and_then(|v| {
            let quote = v.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            v[1..].split_once(quote)
        });
        let (false, Some((value, r))) = (attr.is_empty(), quoted) else {
            // A malformed attribute: the rest of the tag is skipped.
            return Some((element, false, after(rest, ">")));
        };
        if attr != "xmlns" && !attr.starts_with("xmlns:") {
            let value = value.replace(['\n', '\t'], " ");
            element
                .attrs
                .push((local(attr).to_string(), unescape(&value)));
        }
        rest = r;
    }
}

/// The predefined entities and character references; any other reference
/// has no text.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i + 1..];
        let end = rest
            .find(|c: char| !is_name(c) && c != '#')
            .unwrap_or(rest.len());
        if !rest[end..].starts_with(';') {
            continue;
        }
        let c = match &rest[..end] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            r => r
                .strip_prefix("#x")
                .map(|hex| u32::from_str_radix(hex, 16))
                .or_else(|| r.strip_prefix('#').map(str::parse))
                .and_then(Result::ok)
                .and_then(char::from_u32)
                .filter(|c| *c >= ' ' || matches!(c, '\t' | '\n' | '\r')),
        };
        out.extend(c);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}
