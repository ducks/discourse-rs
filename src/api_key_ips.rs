//! Source IP allowlists for admin API keys (b5847f48434): ApiKey's
//! `allowed_ips`, `allowed_ips_include_default` and the site-wide
//! `api_key_default_allowed_ips`, IpListSettingValidator, and the
//! request-time check (`ip_allowed?`) the key's authentication runs
//! before its scopes.

use std::net::IpAddr;

use crate::screened::Cidr;
use crate::site_settings::SiteSettings;

/// `ApiKey::DEFAULT_ALLOWED_IPS_TOKEN`
pub const DEFAULT_TOKEN: &str = "default";
/// `IpListSettingValidator::DEFAULT_MAX_ENTRIES` (`ApiKey::MAX_ALLOWED_IPS`)
pub const MAX_ENTRIES: usize = 100;
const SETTING: &str = "api_key_default_allowed_ips";

/// `IPAddr.new(entry)` for an entry without a zone (`%`): an address
/// (IPv6 optionally bracketed) with an optional `/prefix` or IPv4
/// netmask, masked to its network.
pub fn parse(entry: &str) -> Option<Cidr> {
    if entry.contains('%') {
        return None;
    }
    let (addr, prefix) = match entry.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (entry, None),
    };
    let addr = match addr.strip_prefix('[').and_then(|a| a.strip_suffix(']')) {
        Some(inner) => {
            let ip: IpAddr = inner.parse().ok()?;
            if ip.is_ipv4() {
                return None;
            }
            inner
        }
        None => addr,
    };
    let ip: IpAddr = addr.parse().ok()?;
    let prefix = match prefix {
        None => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
            Some(p.parse::<u32>().ok()?.to_string())
        }
        // A netmask: contiguous ones.
        Some(p) => {
            let mask: IpAddr = p.parse().ok()?;
            let bits = match (ip, mask) {
                (IpAddr::V4(_), IpAddr::V4(m)) => {
                    let m = u32::from(m);
                    if m.leading_ones() + m.trailing_zeros() != 32 {
                        return None;
                    }
                    m.leading_ones()
                }
                (IpAddr::V6(_), IpAddr::V6(m)) => {
                    let m = u128::from(m);
                    if m.leading_ones() + m.trailing_zeros() != 128 {
                        return None;
                    }
                    m.leading_ones()
                }
                _ => return None,
            };
            Some(bits.to_string())
        }
    };
    match prefix {
        Some(p) => Cidr::parse(&format!("{ip}/{p}")),
        None => Cidr::parse(&ip.to_string()),
    }
}

/// `IpListSettingValidator.entries`: split on `|`, `,` and newlines,
/// stripped, blanks dropped.
pub fn entries(value: &str) -> Vec<&str> {
    value
        .split(['|', ',', '\n'])
        .map(crate::ruby::strip)
        .filter(|e| !e.is_empty())
        .collect()
}

/// `IpListSettingValidator#valid_value?`, its error message's key and
/// interpolation when it refuses.
pub fn validate_setting(value: &str) -> Option<(&'static str, Option<usize>)> {
    let entries = entries(value);
    if entries.len() > MAX_ENTRIES {
        return Some((
            "site_settings.errors.too_many_ip_addresses",
            Some(MAX_ENTRIES),
        ));
    }
    if entries.is_empty() {
        return (!crate::ruby::is_blank(value))
            .then_some(("site_settings.errors.invalid_ip_address", None));
    }
    (!entries.iter().all(|e| parse(e).is_some()))
        .then_some(("site_settings.errors.invalid_ip_address", None))
}

fn max_prefix(c: &Cidr) -> u8 {
    if c.addr.is_ipv4() { 32 } else { 128 }
}

/// `ApiKey.format_ip`: the address alone for a host, else `addr/prefix`.
pub fn format_ip(c: &Cidr) -> String {
    if c.prefix == max_prefix(c) {
        c.addr.to_string()
    } else {
        format!("{}/{}", c.addr, c.prefix)
    }
}

/// As Postgres' inet takes it.
pub fn to_inet(c: &Cidr) -> String {
    format!("{}/{}", c.addr, c.prefix)
}

/// The inet[] column as text (`allowed_ips::text[]`), as IPAddr reads it.
pub fn from_column(column: Option<&[String]>) -> Vec<Cidr> {
    column
        .unwrap_or_default()
        .iter()
        .filter_map(|s| Cidr::parse(s))
        .collect()
}

/// `ApiKey.format_acl`: the entries, then `default` when included.
pub fn format_acl(ips: &[Cidr], include_default: bool) -> Vec<String> {
    let mut out: Vec<String> = ips.iter().map(format_ip).collect();
    if include_default {
        out.push(DEFAULT_TOKEN.to_string());
    }
    out
}

/// `ApiKey.parsed_default_allowed_ips`
pub struct DefaultAllowed {
    pub ips: Vec<Cidr>,
    /// Entries, none of them parseable.
    pub invalid: bool,
    pub allows_any: bool,
}

/// `ApiKey.ips_allow_any?`: an IPv4 and an IPv6 entry of prefix 0.
pub fn allow_any(ips: &[Cidr]) -> bool {
    ips.iter().any(|c| c.addr.is_ipv4() && c.prefix == 0)
        && ips.iter().any(|c| c.addr.is_ipv6() && c.prefix == 0)
}

impl DefaultAllowed {
    pub fn from_value(raw: &str) -> DefaultAllowed {
        let entries = entries(raw);
        let mut ips: Vec<Cidr> = Vec::new();
        for c in entries.iter().filter_map(|e| parse(e)) {
            if !ips.contains(&c) {
                ips.push(c);
            }
        }
        DefaultAllowed {
            invalid: !entries.is_empty() && ips.is_empty(),
            allows_any: allow_any(&ips),
            ips,
        }
    }

    pub fn load(settings: &SiteSettings) -> Result<DefaultAllowed, crate::AppError> {
        Ok(DefaultAllowed::from_value(&settings.get(SETTING)?.to_s()))
    }

    /// `ApiKey.formatted_default_allowed_ips`
    pub fn formatted(&self) -> Vec<String> {
        self.ips.iter().map(format_ip).collect()
    }
}

/// `ApiKey#effective_allowed_ips`: None for any address.
fn effective(ips: &[Cidr], include_default: bool, default: &DefaultAllowed) -> Option<Vec<Cidr>> {
    if !include_default {
        return Some(ips.to_vec());
    }
    if default.allows_any {
        return None;
    }
    let mut out = ips.to_vec();
    out.extend(default.ips.iter().copied());
    Some(out)
}

/// `ApiKey#ip_access`: "any", "blocked" or "restricted".
pub fn ip_access(ips: &[Cidr], include_default: bool, default: &DefaultAllowed) -> &'static str {
    match effective(ips, include_default, default) {
        None => "any",
        Some(ips) if allow_any(&ips) => "any",
        Some(ips) if ips.is_empty() => "blocked",
        Some(_) => "restricted",
    }
}

/// IPv4-mapped IPv6 addresses as IPv4 (`IPAddr#native`).
fn native(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

fn contains(net: &Cidr, ip: IpAddr) -> bool {
    let net_addr = native(net.addr);
    match (net_addr, ip) {
        (IpAddr::V4(n), IpAddr::V4(a)) => {
            // A mapped network keeps its IPv6 prefix.
            let prefix = if net.addr.is_ipv6() {
                net.prefix.saturating_sub(96)
            } else {
                net.prefix
            };
            let mask = if prefix == 0 {
                0
            } else {
                u32::MAX << (32 - u32::from(prefix))
            };
            u32::from(n) & mask == u32::from(a) & mask
        }
        (IpAddr::V6(n), IpAddr::V6(a)) => {
            let mask = if net.prefix == 0 {
                0
            } else {
                u128::MAX << (128 - u32::from(net.prefix))
            };
            u128::from(n) & mask == u128::from(a) & mask
        }
        _ => false,
    }
}

/// `ApiKey#ip_allowed?(env)` for the request's client address.
pub fn ip_allowed(
    ips: &[Cidr],
    include_default: bool,
    default: &DefaultAllowed,
    client: &str,
) -> bool {
    let Some(ips) = effective(ips, include_default, default) else {
        return true;
    };
    if ips.is_empty() {
        return false;
    }
    let Ok(client) = client.parse::<IpAddr>() else {
        return false;
    };
    let client = native(client);
    ips.iter().any(|net| contains(net, client))
}

/// `ApiKey.active`, as SQL over `api_keys`.
pub const ACTIVE: &str = "api_keys.revoked_at IS NULL \
     AND (api_keys.expires_at IS NULL OR api_keys.expires_at > now())";

/// `ApiKey.default_ip_key_counts`: the active keys including the default,
/// all of them and those not hidden.
pub async fn default_ip_key_counts(
    conn: &mut sqlx::PgConnection,
) -> Result<(i64, i64), sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT count(*), count(*) FILTER (WHERE NOT hidden) FROM api_keys \
         WHERE {ACTIVE} AND allowed_ips_include_default"
    ))
    .fetch_one(conn)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn acl(s: &str) -> Vec<Cidr> {
        entries(s).iter().filter_map(|e| parse(e)).collect()
    }

    #[test]
    fn parses_as_ipaddr_does() {
        assert_eq!(format_ip(&parse("10.0.0.5/24").unwrap()), "10.0.0.0/24");
        assert_eq!(format_ip(&parse("10.0.0.5").unwrap()), "10.0.0.5");
        assert_eq!(
            format_ip(&parse("10.0.0.5/255.255.0.0").unwrap()),
            "10.0.0.0/16"
        );
        assert_eq!(
            format_ip(&parse("2001:db8::1/32").unwrap()),
            "2001:db8::/32"
        );
        assert_eq!(format_ip(&parse("[::1]").unwrap()), "::1");
        assert!(parse("fe80::1%eth0").is_none());
        assert!(parse("10.0.0.1/33").is_none());
        assert!(parse("10.0.0.1/+8").is_none());
        assert!(parse("10.0.0.1/255.0.255.0").is_none());
        assert!(parse("not an ip").is_none());
        assert!(parse("01.2.3.4").is_none());
    }

    #[test]
    fn default_and_access() {
        let any = DefaultAllowed::from_value("0.0.0.0/0|::/0");
        assert!(any.allows_any);
        assert_eq!(any.formatted(), vec!["0.0.0.0/0", "::/0"]);
        let empty = DefaultAllowed::from_value("");
        assert!(!empty.invalid);
        assert!(DefaultAllowed::from_value("junk").invalid);
        assert_eq!(ip_access(&[], true, &any), "any");
        assert_eq!(ip_access(&[], true, &empty), "blocked");
        assert_eq!(ip_access(&[], false, &any), "blocked");
        assert_eq!(ip_access(&acl("10.0.0.0/8"), false, &any), "restricted");
        assert_eq!(ip_access(&acl("10.0.0.0/8"), true, &empty), "restricted");
    }

    #[test]
    fn request_check() {
        let empty = DefaultAllowed::from_value("");
        let ips = acl("10.0.0.0/8, 2001:db8::/32");
        assert!(ip_allowed(&ips, false, &empty, "10.1.2.3"));
        assert!(ip_allowed(&ips, false, &empty, "::ffff:10.1.2.3"));
        assert!(ip_allowed(&ips, false, &empty, "2001:db8::5"));
        assert!(!ip_allowed(&ips, false, &empty, "11.0.0.1"));
        assert!(!ip_allowed(&[], false, &empty, "10.0.0.1"));
        let site = DefaultAllowed::from_value("192.0.2.0/24");
        assert!(ip_allowed(&[], true, &site, "192.0.2.9"));
        assert!(!ip_allowed(&[], true, &site, "192.0.3.9"));
        assert!(ip_allowed(
            &[],
            true,
            &DefaultAllowed::from_value("0.0.0.0/0|::/0"),
            "x"
        ));
    }

    #[test]
    fn setting_validation() {
        assert!(validate_setting("").is_none());
        assert!(validate_setting("0.0.0.0/0|::/0").is_none());
        assert!(validate_setting("junk").is_some());
        let many = (0..101)
            .map(|i| format!("10.0.0.{}", i % 250))
            .collect::<Vec<_>>();
        assert_eq!(
            validate_setting(&many.join("|")).map(|e| e.0),
            Some("site_settings.errors.too_many_ip_addresses")
        );
    }
}
