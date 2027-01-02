//! `HostnameNormalizer`: hostnames compared as DNS has them, whatever
//! their case, trailing dot or spelling of a Unicode label.

/// `HostnameNormalizer.normalize`
pub fn normalize(hostname: &str) -> String {
    let hostname = hostname.trim().to_lowercase();
    let hostname = hostname.trim_end_matches('.');
    if hostname.is_ascii() {
        return hostname.to_string();
    }
    match url::Host::parse(hostname) {
        Ok(url::Host::Domain(ascii)) => ascii,
        _ => hostname.to_string(),
    }
}

/// `HostnameNormalizer.normalize_list`, of a host_list setting.
pub fn normalize_list(value: &str) -> Vec<String> {
    value
        .split('|')
        .map(normalize)
        .filter(|h| !h.is_empty())
        .collect()
}

/// `HostnameNormalizer.any_equivalent?`, of a host_list setting.
pub fn listed(hostname: &str, list: &str) -> bool {
    normalize_list(list).contains(&normalize(hostname))
}

/// `HostnameNormalizer.within?`: the domain or a subdomain of it.
pub fn within(hostname: &str, domain: &str) -> bool {
    let hostname = normalize(hostname);
    let domain = normalize(domain);
    if hostname.is_empty() || domain.is_empty() {
        return false;
    }
    hostname == domain || hostname.ends_with(&format!(".{domain}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_compared_as_dns_has_them() {
        for host in ["bad.example", "BAD.example.", " a.bad.example.. "] {
            assert!(within(host, "bad.example"), "{host}");
            assert!(within(host, "Bad.Example."), "{host}");
        }
        assert!(!within("notbad.example", "bad.example"));
        assert!(!within("bad.example", ""));
        assert!(!within(".", "."));
        assert!(within("www.b\u{fc}cher.example", "xn--bcher-kva.example"));
        assert!(listed(
            "xn--bcher-kva.example.",
            "a.example|B\u{dc}CHER.example"
        ));
        assert!(!listed("sub.a.example", "a.example"));
        assert_eq!(
            normalize_list("a.example.||B.example"),
            ["a.example", "b.example"]
        );
    }
}
