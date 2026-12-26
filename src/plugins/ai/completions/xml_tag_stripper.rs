//! `DiscourseAi::Completions::XmlTagStripper` (xml_tag_stripper.rb):
//! hides the named tags and what they hold (a model's inline `<thinking>`)
//! from a text that arrives in pieces.

pub struct XmlTagStripper {
    tags: Vec<String>,
    longest_tag: usize,
    open_tag: Option<String>,
    hidden: String,
    /// The start of what may be a tag, waiting for the rest.
    maybe_tag: Option<String>,
}

impl XmlTagStripper {
    pub fn new(tags: &[&str]) -> XmlTagStripper {
        XmlTagStripper {
            tags: tags.iter().map(|t| t.to_string()).collect(),
            longest_tag: tags.iter().map(|t| t.chars().count()).max().unwrap_or(0),
            open_tag: None,
            hidden: String::new(),
            maybe_tag: None,
        }
    }

    /// `<<(text)`: what of it shows, none for nothing.
    pub fn push(&mut self, text: &str) -> Option<String> {
        let mut joined = self.maybe_tag.take().unwrap_or_default();
        joined.push_str(text);
        let mut rest = joined.as_str();
        let mut output = String::new();
        while !rest.is_empty() {
            let Some(lt) = rest.find('<') else {
                self.emit(&mut output, rest);
                break;
            };
            self.emit(&mut output, &rest[..lt]);
            rest = &rest[lt..];
            let Some(gt) = rest.find('>') else {
                let tag = &rest[1..];
                let name = tag.strip_prefix('/').unwrap_or(tag);
                if name.chars().count() <= self.longest_tag
                    && self.tags.iter().any(|t| t.starts_with(name))
                    || tag.is_empty()
                {
                    self.maybe_tag = Some(rest.to_string());
                } else {
                    self.emit(&mut output, rest);
                }
                break;
            };
            let raw = &rest[..=gt];
            let tag = &rest[1..gt];
            let (name, end) = match tag.strip_prefix('/') {
                Some(name) => (name, true),
                None => (tag, false),
            };
            if !self.tags.iter().any(|t| t == name) {
                self.emit(&mut output, raw);
            } else if !end {
                self.open_tag.get_or_insert_with(|| name.to_string());
                self.hidden.push_str(raw);
            } else if self.open_tag.as_deref() == Some(name) {
                self.open_tag = None;
                self.hidden.clear();
            } else {
                self.emit(&mut output, raw);
            }
            rest = &rest[gt + 1..];
        }
        (!output.is_empty()).then_some(output)
    }

    fn emit(&mut self, output: &mut String, text: &str) {
        if self.open_tag.is_some() {
            self.hidden.push_str(text);
        } else {
            output.push_str(text);
        }
    }

    /// `finish`: what is still held back, hidden text included.
    pub fn finish(&self) -> String {
        format!(
            "{}{}",
            self.hidden,
            self.maybe_tag.as_deref().unwrap_or_default()
        )
    }

    /// `finish_visible`: the same without the hidden text.
    pub fn finish_visible(&self) -> String {
        if self.open_tag.is_some() {
            return String::new();
        }
        self.maybe_tag.clone().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip(chunks: &[&str]) -> (String, String, String) {
        let mut s = XmlTagStripper::new(&["thinking", "output"]);
        let shown: String = chunks.iter().filter_map(|c| s.push(c)).collect();
        (shown, s.finish(), s.finish_visible())
    }

    #[test]
    fn tags_are_hidden_across_chunks() {
        let (shown, held, _) = strip(&["hello <thin", "king>sec", "ret</think", "ing> world"]);
        assert_eq!(shown, "hello  world");
        assert_eq!(held, "");
        // Any tag inside the open one stays hidden with it.
        assert_eq!(strip(&["<thinking>a</output>b</thinking>c"]).0, "c");
    }

    #[test]
    fn other_tags_and_loose_ends_stay() {
        assert_eq!(
            strip(&["a <b>c</b> </thinking>"]).0,
            "a <b>c</b> </thinking>"
        );
        assert_eq!(strip(&["1 < 2", " ok"]).0, "1 < 2 ok");
        let (shown, held, visible) = strip(&["a <"]);
        assert_eq!((shown.as_str(), held.as_str()), ("a ", "<"));
        assert_eq!(visible, "<");
    }

    #[test]
    fn an_unclosed_tag_is_held_but_never_visible() {
        let (shown, held, visible) = strip(&["a<thinking>secret"]);
        assert_eq!(shown, "a");
        assert_eq!(held, "<thinking>secret");
        assert_eq!(visible, "");
    }
}
