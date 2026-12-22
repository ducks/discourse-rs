//! What discourse-ai's Bedrock endpoints take from the AWS SDK for Ruby
//! (aws-sdk-core 3.269.0, aws-sigv4 1.12.1): AWS Signature Version 4
//! (aws-sigv4's Signer), the environment the SDK's default credential
//! chain reads (aws_credentials.rs resolves the chain), STS's Query API
//! and a role's temporary credentials from it (`Aws::AssumeRoleCredentials`,
//! which LlmModel#aws_bedrock_credentials and the Converse endpoint build
//! from the `role_arn` param).

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::AppError;

type HmacSha256 = Hmac<Sha256>;

/// `Aws::Credentials`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

/// The process environment the AWS SDK reads (its AWS_ and AMAZON_
/// variables and HOME), taken when the Config is built. Tests give their
/// own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct AwsEnvironment {
    vars: BTreeMap<String, String>,
}

impl AwsEnvironment {
    /// The AWS variables of `vars`.
    pub fn from_vars<I, K, V>(vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        AwsEnvironment {
            vars: vars
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .filter(|(k, _)| k.starts_with("AWS_") || k.starts_with("AMAZON_") || k == "HOME")
                .collect(),
        }
    }

    /// `ENV[name]`
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// `Aws::CredentialProviderChain#env_credentials`: the first of
    /// AWS_ACCESS_KEY_ID, AMAZON_ACCESS_KEY_ID, AWS_ACCESS_KEY that is set
    /// (even empty) and likewise AWS_SECRET_ACCESS_KEY,
    /// AMAZON_SECRET_ACCESS_KEY, AWS_SECRET_KEY and AWS_SESSION_TOKEN,
    /// AMAZON_SESSION_TOKEN; credentials when both keys are non-empty
    /// (`set?`).
    pub fn credentials(&self) -> Option<Credentials> {
        let first = |names: &[&str]| names.iter().find_map(|n| self.var(n)).map(str::to_string);
        let access_key_id = first(&[
            "AWS_ACCESS_KEY_ID",
            "AMAZON_ACCESS_KEY_ID",
            "AWS_ACCESS_KEY",
        ])
        .filter(|k| !k.is_empty())?;
        let secret_access_key = first(&[
            "AWS_SECRET_ACCESS_KEY",
            "AMAZON_SECRET_ACCESS_KEY",
            "AWS_SECRET_KEY",
        ])
        .filter(|k| !k.is_empty())?;
        Some(Credentials {
            access_key_id,
            secret_access_key,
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

/// `Aws::RefreshingCredentials::SYNC_EXPIRATION_LENGTH`: credentials
/// with an expiration are refreshed five minutes before it.
pub const REFRESH_BEFORE: Duration = Duration::from_secs(5 * 60);

/// The SDK's legacy retry mode, as its clients (STS here) retry: three
/// retries, 0.3 s doubling, no jitter.
const RETRY_LIMIT: usize = 3;
const RETRY_BASE_DELAY: f64 = 0.3;
/// The error codes the SDK retries as throttling
/// (lib/aws-sdk-core/plugins/retries/error_inspector.rb).
pub const THROTTLING_ERRORS: [&str; 11] = [
    "Throttling",
    "ThrottlingException",
    "ThrottledException",
    "RequestThrottledException",
    "TooManyRequestsException",
    "ProvisionedThroughputExceededException",
    "TransactionInProgressException",
    "RequestLimitExceeded",
    "BandwidthLimitExceeded",
    "LimitExceededException",
    "RequestThrottled",
];

/// An `Aws::STS::Client` call: the Query API (params sorted by name, as
/// `Aws::Query::ParamList` sends them, with Action and Version) POSTed to
/// the region's endpoint, signed with `signing` or, for an operation that
/// takes no auth (AssumeRoleWithWebIdentity), unsigned; retried as the
/// SDK's legacy mode retries (networking errors, 5xx, 429 and throttling
/// codes). The answer's XML, or the error the SDK raises.
pub async fn sts_call(
    config: &crate::config::Config,
    region: &str,
    action: &str,
    params: &[(&str, &str)],
    signing: Option<&Credentials>,
) -> Result<String, AppError> {
    let mut all: Vec<(&str, &str)> = params.to_vec();
    all.push(("Action", action));
    all.push(("Version", "2011-06-15"));
    all.sort_by(|a, b| a.0.cmp(b.0));
    let body = all
        .iter()
        .map(|(k, v)| format!("{k}={}", form_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    let url = format!("https://sts.{region}.amazonaws.com/");
    let content_type = "application/x-www-form-urlencoded; charset=utf-8";
    let target = crate::plugins::ai::completions::endpoints::base::remap_host(config, &url);
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| sts_error(format!("STS client: {e}")))?;
    let mut attempt = 0;
    loop {
        let mut request = client
            .post(&target)
            .header("content-type", content_type)
            .body(body.clone());
        if let Some(credentials) = signing {
            let signed = sign(
                &url,
                &body,
                &[("content-type", content_type)],
                credentials,
                region,
                "sts",
                false,
                chrono::Utc::now(),
            );
            for (name, value) in signed.iter().filter(|(k, _)| k != "host") {
                request = request.header(name.as_str(), value.as_str());
            }
        }
        let response = match request.send().await {
            Ok(r) => r,
            Err(e) => {
                if attempt < RETRY_LIMIT {
                    attempt += 1;
                    retry_wait(attempt).await;
                    continue;
                }
                return Err(sts_error(format!("Seahorse::Client::NetworkingError: {e}")));
            }
        };
        let status = response.status().as_u16();
        let text = match response.text().await {
            Ok(t) => t,
            Err(e) => {
                if attempt < RETRY_LIMIT {
                    attempt += 1;
                    retry_wait(attempt).await;
                    continue;
                }
                return Err(sts_error(format!("Seahorse::Client::NetworkingError: {e}")));
            }
        };
        if status == 200 {
            return Ok(text);
        }
        let code = xml_text(&text, "Code").unwrap_or_default();
        let message = xml_text(&text, "Message").unwrap_or_default();
        let retryable =
            status >= 500 || status == 429 || THROTTLING_ERRORS.contains(&code.as_str());
        if retryable && attempt < RETRY_LIMIT {
            attempt += 1;
            retry_wait(attempt).await;
            continue;
        }
        return Err(sts_error(format!("Aws::STS::Errors::{code}: {message}")));
    }
}

/// The SDK's legacy backoff: 0.3 s, doubling.
async fn retry_wait(attempt: usize) {
    let delay = RETRY_BASE_DELAY * f64::from(1u32 << (attempt - 1));
    tokio::time::sleep(Duration::from_secs_f64(delay)).await;
}

/// An AssumeRole or AssumeRoleWithWebIdentity answer's credentials and
/// their expiration (Unix seconds).
pub fn sts_credentials(xml: &str, action: &str) -> Result<(Credentials, Option<i64>), AppError> {
    let field = |name: &str| {
        xml_text(xml, name)
            .ok_or_else(|| sts_error(format!("Aws::STS: an {action} answer without {name}")))
    };
    let credentials = Credentials {
        access_key_id: field("AccessKeyId")?,
        secret_access_key: field("SecretAccessKey")?,
        session_token: Some(field("SessionToken")?),
    };
    let expiration = xml_text(xml, "Expiration")
        .and_then(|e| chrono::DateTime::parse_from_rfc3339(&e).ok())
        .map(|at| at.timestamp());
    Ok((credentials, expiration))
}

/// Assumed roles' credentials, by role, session name, region and the
/// credentials that assumed it: what the SDK's credentials object keeps
/// until it refreshes.
type Assumed = HashMap<(String, String, String, String), (Credentials, Instant)>;
static ASSUMED: LazyLock<Mutex<Assumed>> = LazyLock::new(Mutex::default);

/// `Aws::AssumeRoleCredentials.new(role_arn:, role_session_name:, client:
/// Aws::STS::Client.new(region:))`: STS's AssumeRole at the region's
/// endpoint, signed with what the SDK's default credential chain gives
/// the STS client (aws_credentials::resolve). An STS error, a chain
/// provider's error and no credentials at all (the signer's
/// MissingCredentialsError) are raised, as the SDK raises them (Rails
/// rescues none of it).
pub async fn assume_role(
    config: &crate::config::Config,
    role_arn: &str,
    session_name: &str,
    region: &str,
) -> Result<Credentials, AppError> {
    if crate::ruby::is_blank(region) {
        return Err(crate::Unsupported(
            "an STS client without a region (Aws::Errors::MissingRegionError)",
        )
        .into());
    }
    let Some(base) = super::aws_credentials::resolve(config, Some(region)).await? else {
        return Err(super::aws_credentials::missing_credentials());
    };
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
    let xml = sts_call(
        config,
        region,
        "AssumeRole",
        &[("RoleArn", role_arn), ("RoleSessionName", session_name)],
        Some(&base),
    )
    .await?;
    let (credentials, expiration) = sts_credentials(&xml, "AssumeRole")?;
    let expires_in = expiration
        .map(|at| (at - chrono::Utc::now().timestamp()).max(0) as u64)
        .unwrap_or(0);
    let refresh_at =
        Instant::now() + Duration::from_secs(expires_in).saturating_sub(REFRESH_BEFORE);
    if let Ok(mut cache) = ASSUMED.lock() {
        cache.insert(key, (credentials.clone(), refresh_at));
    }
    Ok(credentials)
}

/// An error the SDK raises, as an error the request fails with.
pub(crate) fn sts_error(message: String) -> AppError {
    AppError::from(std::io::Error::other(message))
}

/// The text of the first `<name>` element, entities decoded.
pub(crate) fn xml_text(xml: &str, name: &str) -> Option<String> {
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
        let env = AwsEnvironment::from_vars([
            ("AWS_ACCESS_KEY_ID", "AKID"),
            ("AWS_SECRET_ACCESS_KEY", "sec"),
            ("PATH", "/bin"),
        ]);
        let c = env.credentials().unwrap();
        assert_eq!(c.access_key_id, "AKID");
        assert_eq!(c.session_token, None);
        assert_eq!(env.var("PATH"), None);
        let only = AwsEnvironment::from_vars([("AWS_ACCESS_KEY_ID", "AKID")]);
        assert!(only.credentials().is_none());
        // The first name that is set is the one read, even when empty.
        let empty = AwsEnvironment::from_vars([
            ("AWS_ACCESS_KEY_ID", ""),
            ("AMAZON_ACCESS_KEY_ID", "AKID"),
            ("AWS_SECRET_ACCESS_KEY", "sec"),
        ]);
        assert!(empty.credentials().is_none());
    }

    #[test]
    fn reads_an_assume_role_answer() {
        let xml = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>ASIA1</AccessKeyId><SecretAccessKey>a&amp;b</SecretAccessKey></Credentials></AssumeRoleResult></AssumeRoleResponse>";
        assert_eq!(xml_text(xml, "AccessKeyId").as_deref(), Some("ASIA1"));
        assert_eq!(xml_text(xml, "SecretAccessKey").as_deref(), Some("a&b"));
        assert_eq!(xml_text(xml, "SessionToken"), None);
    }
}
