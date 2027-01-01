//! A topic's featured link: its domain, as the serializers and the digest
//! name it.

use crate::onebox::uri::{RubyUri, uri_encode};

fn host(link: &str) -> Option<String> {
    RubyUri::parse(link)
        .or_else(|| RubyUri::parse(&uri_encode(link)?))?
        .host
        .filter(|h| !h.is_empty())
}

/// `Topic#featured_link_root_domain` (`MiniSuffix.domain`): None for a host
/// that is a public suffix itself, or a link without one.
pub fn root_domain(link: &str) -> Option<String> {
    psl::domain_str(&host(link)?).map(str::to_string)
}

/// `topic_featured_link_domain`: the host without its www, empty for a link
/// that can't be read.
pub fn digest_domain(link: &str) -> String {
    let host = if link.contains("://") {
        host(link)
    } else {
        host(&format!("http://{link}"))
    };
    let host = host.unwrap_or_default().to_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        let root = |l: &str| root_domain(l);
        assert_eq!(
            root("https://blog.example.co.uk/a?b=c"),
            Some("example.co.uk".into())
        );
        assert_eq!(root("https://me.github.io/"), Some("me.github.io".into()));
        assert_eq!(root("http://localhost:3000/x"), None);
        assert_eq!(
            root("https://example.com/caf\u{e9}"),
            Some("example.com".into())
        );
        assert_eq!(digest_domain("https://www.Example.com/a"), "example.com");
        assert_eq!(digest_domain("blog.example.com/a"), "blog.example.com");
        assert_eq!(digest_domain("http://"), "");
    }
}
