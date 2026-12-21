//! `DiscourseAi::Utils::DnsSrv` (lib/utils/dns_srv.rb): the server an
//! `srv://` URL names, picked from the domain's DNS SRV records as RFC
//! 2782 says (the lowest priority, then at random by weight), a candidate
//! that fails its `/health` check passed over for the next, the choice
//! cached five minutes (`Discourse.cache`, here the owned cache table).
//!
//! The records come from the system's nameservers (/etc/resolv.conf, as
//! Resolv::DNS reads it) over UDP; `Config::dns_srv_records` answers in
//! their place in tests. A truncated answer is not retried over TCP.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{AppError, Unsupported};

/// `Resolv::DNS::Resource::IN::SRV`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    /// The target's name, without the root's dot (Resolv::DNS::Name#to_s).
    pub target: String,
}

/// `expires_in: 5.minutes`
const CACHE_SECONDS: i64 = 5 * 60;
/// Resolv::DNS's first timeout.
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);

/// `DnsSrv.lookup(domain)`: the elected server, none when the domain has
/// no records.
pub async fn lookup(
    pool: &sqlx::PgPool,
    config: &crate::config::Config,
    settings: &crate::site_settings::SiteSettings,
    domain: &str,
) -> Result<Option<SrvRecord>, AppError> {
    let key = format!("dns_srv_lookup:{domain}");
    {
        let mut conn = pool.acquire().await?;
        if let Some(cached) = crate::owned_schema::cached_get(&mut conn, &key).await? {
            return Ok(serde_json::from_str(&cached)?);
        }
    }
    let resources = resources_for(config, domain).await?;
    let elected = server_election(config, settings, resources).await?;
    let mut conn = pool.acquire().await?;
    crate::owned_schema::cached_setex(
        &mut conn,
        &key,
        CACHE_SECONDS,
        &serde_json::to_string(&elected)?,
    )
    .await?;
    Ok(elected)
}

/// `dns_srv_lookup_for_domain`: `Resolv::DNS.new.getresources(domain, SRV)`.
async fn resources_for(
    config: &crate::config::Config,
    domain: &str,
) -> Result<Vec<SrvRecord>, AppError> {
    if let Some((_, records)) = config.dns_srv_records.iter().find(|(d, _)| d == domain) {
        return Ok(records.clone());
    }
    if !config.dns_srv_records.is_empty() {
        // Tests answer every lookup: a name they do not know has none.
        return Ok(Vec::new());
    }
    for server in nameservers() {
        match query(&server, domain).await {
            Ok(records) => return Ok(records),
            Err(e) => tracing::warn!("DnsSrv: {server}: {e}"),
        }
    }
    Ok(Vec::new())
}

/// The nameservers /etc/resolv.conf names, else the local one.
fn nameservers() -> Vec<String> {
    let conf = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let mut servers: Vec<String> = conf
        .lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            (words.next() == Some("nameserver"))
                .then(|| words.next())
                .flatten()
        })
        .map(|ip| match ip.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(v6)) => format!("[{v6}]:53"),
            _ => format!("{ip}:53"),
        })
        .collect();
    if servers.is_empty() {
        servers.push("127.0.0.1:53".into());
    }
    servers
}

/// One SRV query over UDP.
async fn query(server: &str, domain: &str) -> Result<Vec<SrvRecord>, String> {
    let id: u16 = rand::random();
    let packet = encode_query(id, domain)?;
    let bind = if server.starts_with('[') {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = tokio::net::UdpSocket::bind(bind)
        .await
        .map_err(|e| e.to_string())?;
    socket
        .send_to(&packet, server)
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(QUERY_TIMEOUT, socket.recv(&mut buf))
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    decode_answer(id, &buf[..n])
}

/// A query for the name's SRV records (class IN), recursion desired.
fn encode_query(id: u16, domain: &str) -> Result<Vec<u8>, String> {
    let mut p = Vec::with_capacity(512);
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&0x0100u16.to_be_bytes());
    p.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]);
    for label in domain.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(format!("not a domain name: {domain}"));
        }
        p.push(label.len() as u8);
        p.extend_from_slice(label.as_bytes());
    }
    p.push(0);
    p.extend_from_slice(&33u16.to_be_bytes());
    p.extend_from_slice(&1u16.to_be_bytes());
    Ok(p)
}

/// A name at `pos` (compression pointers followed), and where the name
/// ends in the message.
fn read_name(msg: &[u8], mut pos: usize) -> Result<(String, usize), String> {
    let mut labels: Vec<String> = Vec::new();
    let mut end = None;
    for _ in 0..128 {
        let len = *msg.get(pos).ok_or("a name past the end")? as usize;
        if len == 0 {
            return Ok((labels.join("."), end.unwrap_or(pos + 1)));
        }
        if len & 0xC0 == 0xC0 {
            let low = *msg.get(pos + 1).ok_or("a pointer past the end")? as usize;
            end.get_or_insert(pos + 2);
            pos = ((len & 0x3F) << 8) | low;
            continue;
        }
        let label = msg
            .get(pos + 1..pos + 1 + len)
            .ok_or("a label past the end")?;
        labels.push(String::from_utf8_lossy(label).into_owned());
        pos += 1 + len;
    }
    Err("a name that loops".into())
}

fn u16_at(msg: &[u8], pos: usize) -> Result<u16, String> {
    msg.get(pos..pos + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| "a message cut short".to_string())
}

/// The SRV records of an answer to query `id`.
fn decode_answer(id: u16, msg: &[u8]) -> Result<Vec<SrvRecord>, String> {
    if u16_at(msg, 0)? != id {
        return Err("an answer to another query".into());
    }
    let rcode = u16_at(msg, 2)? & 0x000F;
    // NXDOMAIN: no records.
    if rcode == 3 {
        return Ok(Vec::new());
    }
    if rcode != 0 {
        return Err(format!("the server answered rcode {rcode}"));
    }
    let questions = u16_at(msg, 4)?;
    let answers = u16_at(msg, 6)?;
    let mut pos = 12;
    for _ in 0..questions {
        pos = read_name(msg, pos)?.1 + 4;
    }
    let mut out = Vec::new();
    for _ in 0..answers {
        pos = read_name(msg, pos)?.1;
        let kind = u16_at(msg, pos)?;
        let class = u16_at(msg, pos + 2)?;
        let rdlength = u16_at(msg, pos + 8)? as usize;
        let rdata = pos + 10;
        if kind == 33 && class == 1 {
            out.push(SrvRecord {
                priority: u16_at(msg, rdata)?,
                weight: u16_at(msg, rdata + 2)?,
                port: u16_at(msg, rdata + 4)?,
                target: read_name(msg, rdata + 6)?.0,
            });
        }
        pos = rdata + rdlength;
    }
    Ok(out)
}

/// `URI("https://#{target}:#{port}#{path}")` as Ruby prints it: 443, https's
/// own port, left out.
fn https_url(server: &SrvRecord, path: &str) -> String {
    if server.port == 443 {
        format!("https://{}{path}", server.target)
    } else {
        format!("https://{}:{}{path}", server.target, server.port)
    }
}

/// `select_server`: among the lowest priority, one at random by weight.
fn select_server(resources: &[SrvRecord]) -> SrvRecord {
    let priority = resources.iter().map(|r| r.priority).min().unwrap_or(0);
    let candidates: Vec<&SrvRecord> = resources
        .iter()
        .filter(|r| r.priority == priority)
        .collect();
    let total: u32 = candidates.iter().map(|r| u32::from(r.weight)).sum();
    // Rails' `rand(0)` is a float below one when every weight is 0, and no
    // candidate is ever picked (it recurses until the stack overflows):
    // the first is taken instead.
    if total == 0 {
        return candidates[0].clone();
    }
    let mut random = i64::from(rand::Rng::gen_range(&mut rand::thread_rng(), 0..total));
    for r in &candidates {
        random -= i64::from(r.weight);
        if random < 0 {
            return (*r).clone();
        }
    }
    candidates[candidates.len() - 1].clone()
}

/// `server_available?`: `GET https://target:port/health` answers 2xx,
/// through FinalDestination (its SSRF check), any error a no.
async fn server_available(
    config: &crate::config::Config,
    settings: &crate::site_settings::SiteSettings,
    server: &SrvRecord,
) -> bool {
    let url = crate::plugins::ai::completions::endpoints::base::remap_host(
        config,
        &https_url(server, "/health"),
    );
    let fetcher = crate::final_destination::Fetcher {
        settings,
        urls: crate::url::Urls { config, settings },
    };
    let client = match fetcher
        .http_client(&url, Duration::from_secs(10), Duration::from_secs(30))
        .await
    {
        Ok(crate::final_destination::HttpClient::Ready(c)) => c,
        _ => return false,
    };
    matches!(client.get(&url).send().await, Ok(r) if r.status().is_success())
}

/// `server_election`: the selected server when it is healthy, else the
/// election among the others; a lone record without a check.
async fn server_election(
    config: &crate::config::Config,
    settings: &crate::site_settings::SiteSettings,
    mut resources: Vec<SrvRecord>,
) -> Result<Option<SrvRecord>, AppError> {
    loop {
        match resources.len() {
            0 => return Ok(None),
            1 => return Ok(resources.pop()),
            _ => {}
        }
        let candidate = select_server(&resources);
        if server_available(config, settings, &candidate).await {
            return Ok(Some(candidate));
        }
        resources.retain(|r| *r != candidate);
    }
}

/// OpenAiShared's `model_uri` for an `srv://` URL: the elected server over
/// https, the URL's path (`fallback_path` when it has none) and query.
pub async fn endpoint_url(
    pool: &sqlx::PgPool,
    config: &crate::config::Config,
    settings: &crate::site_settings::SiteSettings,
    url: &str,
    fallback_path: &str,
) -> Result<String, AppError> {
    let rest = url.strip_prefix("srv://").unwrap_or(url);
    let (host, path_and_query) = match rest.find(['/', '?']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    // Rails' `service.target` on the nil of a domain without records
    // raises NoMethodError.
    let Some(service) = lookup(pool, config, settings, host).await? else {
        return Err(Unsupported("an srv:// URL whose domain has no SRV records").into());
    };
    let mut path = if path.is_empty() || path == "/" {
        fallback_path.to_string()
    } else {
        path.to_string()
    };
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        path = format!("{path}?{q}");
    }
    Ok(https_url(&service, &path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srv(priority: u16, weight: u16, target: &str) -> SrvRecord {
        SrvRecord {
            priority,
            weight,
            port: 443,
            target: target.into(),
        }
    }

    #[test]
    fn the_lowest_priority_is_picked() {
        let records = [
            srv(1, 1, "service1.example.com"),
            srv(2, 2, "service2.example.com"),
            srv(3, 1, "service4.example.com"),
        ];
        for _ in 0..20 {
            assert_eq!(select_server(&records).target, "service1.example.com");
        }
        let tied = [srv(2, 2, "a"), srv(2, 2, "b")];
        assert!(["a", "b"].contains(&select_server(&tied).target.as_str()));
        assert_eq!(select_server(&[srv(1, 0, "z"), srv(1, 0, "y")]).target, "z");
    }

    #[test]
    fn decodes_an_answer_with_compressed_names() {
        let mut msg = encode_query(7, "_llm._tcp.example.com").unwrap();
        // The header: a response with one answer.
        msg[2] = 0x81;
        msg[3] = 0x80;
        msg[7] = 1;
        // The answer's name points at the question's (offset 12).
        msg.extend_from_slice(&[0xC0, 12, 0, 33, 0, 1, 0, 0, 0, 60]);
        let mut rdata = vec![0, 10, 0, 5, 0x1F, 0x90];
        rdata.extend_from_slice(&[4]);
        rdata.extend_from_slice(b"node");
        // ".example.com" from the question: _llm(5) _tcp(5) then example.
        rdata.extend_from_slice(&[0xC0, 12 + 5 + 5]);
        msg.extend_from_slice(&(rdata.len() as u16).to_be_bytes());
        msg.extend_from_slice(&rdata);
        let records = decode_answer(7, &msg).unwrap();
        assert_eq!(
            records,
            vec![SrvRecord {
                priority: 10,
                weight: 5,
                port: 8080,
                target: "node.example.com".into()
            }]
        );
        assert!(decode_answer(8, &msg).is_err());
    }
}
