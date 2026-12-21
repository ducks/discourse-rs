//! What discourse-ai's Bedrock endpoints take from the AWS SDK for Ruby:
//! AWS Signature Version 4 (aws-sigv4's Signer), credentials from the
//! environment (the SDK's default chain, its ENV provider) and a role's
//! temporary credentials from STS (`Aws::AssumeRoleCredentials`, which
//! LlmModel#aws_bedrock_credentials and the Converse endpoint build from
//! the `role_arn` param).
//!
//! The rest of the SDK's default chain (the shared credentials file, web
//! identity, ECS and the EC2 instance metadata service) is not ported: a
//! role with no credentials in the environment to assume it with is
//! refused.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::{AppError, Unsupported};

type HmacSha256 = Hmac<Sha256>;

/// `Aws::Credentials`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl Credentials {
    /// `Aws::CredentialProviderChain`'s ENV provider: AWS_ACCESS_KEY_ID
    /// (or AMAZON_ACCESS_KEY_ID, AWS_ACCESS_KEY) and AWS_SECRET_ACCESS_KEY
    /// (or AMAZON_SECRET_ACCESS_KEY, AWS_SECRET_KEY), with
    /// AWS_SESSION_TOKEN (or AMAZON_SESSION_TOKEN); both keys or none.
    pub fn from_env<'a>(var: impl Fn(&str) -> Option<&'a str>) -> Option<Credentials> {
        let first = |names: &[&str]| {
            names
                .iter()
                .find_map(|n| var(n).filter(|v| !v.is_empty()))
                .map(str::to_string)
        };
        Some(Credentials {
            access_key_id: first(&[
                "AWS_ACCESS_KEY_ID",
                "AMAZON_ACCESS_KEY_ID",
                "AWS_ACCESS_KEY",
            ])?,
            secret_access_key: first(&[
                "AWS_SECRET_ACCESS_KEY",
                "AMAZON_SECRET_ACCESS_KEY",
                "AWS_SECRET_KEY",
            ])?,
            session_token: first(&["AWS_SESSION_TOKEN", "AMAZON_SESSION_TOKEN"]),
        })
    }
}

/// `URI.encode_www_form_component`
pub fn form_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(b as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// aws-sigv4's `uri_escape`: CGI.escape with `%20` for spaces and `~`
/// kept.
fn uri_escape(s: &str) -> String {
    form_encode(s).replace('+', "%20").replace("%7E", "~")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes any key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// `Aws::Sigv4::Signer#sign_request` for a POST: the request's own
/// `headers` (lowercased) signed with host, x-amz-date, the session token
/// (x-amz-security-token) when the credentials have one and, when
/// `checksum_header`, x-amz-content-sha256; the path's segments escaped as
/// they are (an escaped ARN escaped again). The headers it adds, the
/// Authorization header last.
#[allow(clippy::too_many_arguments)]
pub fn sign(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
    credentials: &Credentials,
    region: &str,
    service: &str,
    checksum_header: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<(String, String)> {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed
        .as_ref()
        .map(|u| {
            let h = u.host_str().unwrap_or_default().to_string();
            match (u.port(), u.scheme()) {
                (None, _) | (Some(443), "https") | (Some(80), "http") => h,
                (Some(p), _) => format!("{h}:{p}"),
            }
        })
        .unwrap_or_default();
    let raw_path = parsed
        .as_ref()
        .map(|u| u.path().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/".into());
    let path = raw_path
        .split('/')
        .map(uri_escape)
        .collect::<Vec<_>>()
        .join("/");
    let query = parsed
        .as_ref()
        .and_then(|u| u.query().map(str::to_string))
        .unwrap_or_default();
    let datetime = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = now.format("%Y%m%d").to_string();
    let body_digest = hex(&Sha256::digest(body.as_bytes()));

    let mut added: Vec<(String, String)> = vec![
        ("host".into(), host),
        ("x-amz-date".into(), datetime.clone()),
    ];
    if let Some(token) = &credentials.session_token {
        added.push(("x-amz-security-token".into(), token.clone()));
    }
    if checksum_header {
        added.push(("x-amz-content-sha256".into(), body_digest.clone()));
    }
    let mut signed: Vec<(String, String)> = headers
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), crate::ruby::strip(v).to_string()))
        .collect();
    signed.extend(added.iter().cloned());
    signed.sort_by(|a, b| a.0.cmp(&b.0));
    signed.dedup_by(|a, b| a.0 == b.0);
    let canonical_headers: String = signed.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed_headers = signed
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical =
        format!("POST\n{path}\n{query}\n{canonical_headers}\n{signed_headers}\n{body_digest}");
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{datetime}\n{scope}\n{}",
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let k_date = hmac(
        format!("AWS4{}", credentials.secret_access_key).as_bytes(),
        &date,
    );
    let k_region = hmac(&k_date, region);
    let k_service = hmac(&k_region, service);
    let k_signing = hmac(&k_service, "aws4_request");
    let signature = hex(&hmac(&k_signing, &string_to_sign));
    added.push((
        "authorization".into(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    ));
    added
}

/// `Aws::AssumeRoleCredentials`' refresh: the SDK takes new credentials
/// five minutes before the old expire.
const REFRESH_BEFORE: Duration = Duration::from_secs(5 * 60);

/// Assumed roles' credentials, by role, session name, region and the
/// credentials that assumed it: what the SDK's credentials object keeps
/// until it refreshes.
type Assumed = HashMap<(String, String, String, String), (Credentials, Instant)>;
static ASSUMED: LazyLock<Mutex<Assumed>> = LazyLock::new(Mutex::default);

/// `Aws::AssumeRoleCredentials.new(role_arn:, role_session_name:, client:
/// Aws::STS::Client.new(region:))`: STS's AssumeRole (the Query API, at
/// the region's endpoint), signed with the environment's credentials.
/// An STS error is raised, as the SDK raises it (Rails rescues none of
/// it).
pub async fn assume_role(
    config: &crate::config::Config,
    role_arn: &str,
    session_name: &str,
    region: &str,
) -> Result<Credentials, AppError> {
    let Some(base) = config.aws_environment_credentials.as_ref() else {
        return Err(Unsupported(
            "a Bedrock role (role_arn) without AWS credentials in the environment to assume it with (the SDK's shared file, ECS and instance profile providers)",
        )
        .into());
    };
    if crate::ruby::is_blank(region) {
        return Err(Unsupported(
            "an STS client without a region (Aws::Errors::MissingRegionError)",
        )
        .into());
    }
    let key = (
        role_arn.to_string(),
        session_name.to_string(),
        region.to_string(),
        base.access_key_id.clone(),
    );
    if let Ok(cache) = ASSUMED.lock()
        && let Some((credentials, refresh_at)) = cache.get(&key)
        && Instant::now() < *refresh_at
    {
        return Ok(credentials.clone());
    }
    let url = format!("https://sts.{region}.amazonaws.com/");
    let body = format!(
        "Action=AssumeRole&RoleArn={}&RoleSessionName={}&Version=2011-06-15",
        form_encode(role_arn),
        form_encode(session_name)
    );
    let content_type = "application/x-www-form-urlencoded; charset=utf-8";
    let signed = sign(
        &url,
        &body,
        &[("content-type", content_type)],
        base,
        region,
        "sts",
        false,
        chrono::Utc::now(),
    );
    let target = crate::plugins::ai::completions::endpoints::base::remap_host(config, &url);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| sts_error(format!("STS client: {e}")))?;
    let mut request = client
        .post(&target)
        .header("content-type", content_type)
        .body(body);
    for (name, value) in signed.iter().filter(|(k, _)| k != "host") {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request
        .send()
        .await
        .map_err(|e| sts_error(format!("Aws::STS: {e}")))?;
    let status = response.status().as_u16();
    let text = response
        .text()
        .await
        .map_err(|e| sts_error(format!("Aws::STS: {e}")))?;
    if status != 200 {
        let code = xml_text(&text, "Code").unwrap_or_default();
        let message = xml_text(&text, "Message").unwrap_or_default();
        return Err(sts_error(format!("Aws::STS::Errors::{code}: {message}")));
    }
    let field = |name: &str| {
        xml_text(&text, name)
            .ok_or_else(|| sts_error(format!("Aws::STS: an AssumeRole answer without {name}")))
    };
    let credentials = Credentials {
        access_key_id: field("AccessKeyId")?,
        secret_access_key: field("SecretAccessKey")?,
        session_token: Some(field("SessionToken")?),
    };
    let expires_in = xml_text(&text, "Expiration")
        .and_then(|e| chrono::DateTime::parse_from_rfc3339(&e).ok())
        .map(|at| (at.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
        .unwrap_or(0);
    let refresh_at =
        Instant::now() + Duration::from_secs(expires_in).saturating_sub(REFRESH_BEFORE);
    if let Ok(mut cache) = ASSUMED.lock() {
        cache.insert(key, (credentials.clone(), refresh_at));
    }
    Ok(credentials)
}

/// An error the SDK raises, as an error the request fails with.
fn sts_error(message: String) -> AppError {
    AppError::from(std::io::Error::other(message))
}

/// The text of the first `<name>` element, entities decoded.
fn xml_text(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some(
        xml[start..end]
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&amp;", "&"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339(s)
            .unwrap()
            .with_timezone(&chrono::Utc)
    }

    /// AWS's documented example (the sigv4 test suite's post-vanilla):
    /// the same signature for the same request.
    #[test]
    fn signs_as_aws_documents() {
        let credentials = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let headers = sign(
            "https://example.amazonaws.com/",
            "",
            &[],
            &credentials,
            "us-east-1",
            "service",
            true,
            at("2015-08-30T12:36:00Z"),
        );
        let auth = &headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .unwrap()
            .1;
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));
    }

    /// The sigv4 suite's post-vanilla without the checksum header: its
    /// published signature.
    #[test]
    fn matches_the_published_signature() {
        let credentials = Credentials {
            access_key_id: "AKIDEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
        };
        let headers = sign(
            "https://example.amazonaws.com/",
            "",
            &[],
            &credentials,
            "us-east-1",
            "service",
            false,
            at("2015-08-30T12:36:00Z"),
        );
        assert_eq!(
            headers.last().unwrap().1,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, SignedHeaders=host;x-amz-date, Signature=5da7c1a2acd57cee7505fc6676e4e544621c30862966e37dddb68e92efbe5d6b"
        );
    }

    #[test]
    fn a_session_token_is_sent_and_signed() {
        let credentials = Credentials {
            access_key_id: "ASIA".into(),
            secret_access_key: "s".into(),
            session_token: Some("tok".into()),
        };
        let headers = sign(
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/x/invoke",
            "{}",
            &[],
            &credentials,
            "us-east-1",
            "bedrock",
            true,
            at("2026-01-01T00:00:00Z"),
        );
        assert!(headers.contains(&("x-amz-security-token".into(), "tok".into())));
        assert!(
            headers.last().unwrap().1.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token,"
            )
        );
    }

    #[test]
    fn environment_credentials_need_both_keys() {
        let vars = [
            ("AWS_ACCESS_KEY_ID", "AKID"),
            ("AWS_SECRET_ACCESS_KEY", "sec"),
        ];
        let var = |k: &str| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
        let c = Credentials::from_env(var).unwrap();
        assert_eq!(c.access_key_id, "AKID");
        assert_eq!(c.session_token, None);
        let only = |k: &str| (k == "AWS_ACCESS_KEY_ID").then_some("AKID");
        assert!(Credentials::from_env(only).is_none());
    }

    #[test]
    fn reads_an_assume_role_answer() {
        let xml = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIA1</AccessKeyId><SecretAccessKey>a&amp;b</SecretAccessKey></Credentials></AssumeRoleResult></AssumeRoleResponse>";
        assert_eq!(xml_text(xml, "AccessKeyId").as_deref(), Some("ASIA1"));
        assert_eq!(xml_text(xml, "SecretAccessKey").as_deref(), Some("a&b"));
        assert_eq!(xml_text(xml, "SessionToken"), None);
    }
}
