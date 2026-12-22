//! What discourse-ai's Bedrock endpoints take from the AWS SDK for Ruby
//! (aws-sdk-core 3.269.0, aws-sigv4 1.12.1): AWS Signature Version 4
//! (aws-sigv4's Signer), the environment the SDK's default credential
//! chain reads (aws_credentials.rs resolves the chain), STS's Query API
//! and a role's temporary credentials from it (`Aws::AssumeRoleCredentials`,
//! which LlmModel#aws_bedrock_credentials and the Converse endpoint build
//! from the `role_arn` param).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use serde_json::Value;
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

/// `SecureRandom.uuid`: a version 4 UUID.
pub fn uuid_v4() -> String {
    use rand::RngCore;
    let mut b = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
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

/// aws-sigv4's `uri_escape` (and Seahorse::Util's): CGI.escape with `%20`
/// for spaces and `~` kept.
pub(crate) fn uri_escape(s: &str) -> String {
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
/// with an expiration are refreshed five minutes before it, the caller
/// waiting.
pub const REFRESH_BEFORE: Duration = Duration::from_secs(5 * 60);
/// `ASYNC_EXPIRATION_LENGTH`: ten minutes before it, a provider that
/// refreshes in the background (`@async_refresh`: assumed roles, web
/// identity, SSO, aws login) starts a refresh and hands out what it has.
pub const REFRESH_IN_BACKGROUND_BEFORE: Duration = Duration::from_secs(10 * 60);

/// `near_expiration?(length)`: within `length` of the expiration (Unix
/// seconds), or no expiration at all.
pub fn near_expiration(expiration: Option<i64>, length: Duration) -> bool {
    expiration.is_none_or(|e| chrono::Utc::now().timestamp() + length.as_secs() as i64 > e)
}

/// What `Aws::Endpoints::Matchers.aws_partition` gives a region: the
/// partition's name and DNS suffix (aws-partitions' regex per partition;
/// the commercial partition for a region no other one claims).
pub fn partition(region: &str) -> (&'static str, &'static str) {
    if region.starts_with("cn-") {
        ("aws-cn", "amazonaws.com.cn")
    } else if region.starts_with("us-gov-") {
        ("aws-us-gov", "amazonaws.com")
    } else {
        ("aws", "amazonaws.com")
    }
}

/// The regions `Aws::STS::EndpointProvider` sends to the global endpoint
/// when `use_global_endpoint` (sts_regional_endpoints = legacy).
const STS_LEGACY_GLOBAL_REGIONS: [&str; 16] = [
    "ap-northeast-1",
    "ap-south-1",
    "ap-southeast-1",
    "ap-southeast-2",
    "aws-global",
    "ca-central-1",
    "eu-central-1",
    "eu-north-1",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "sa-east-1",
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
];

/// An STS client's endpoint and signing region
/// (aws-sdk-sts/plugins/sts_regional_endpoints.rb, endpoint_provider.rb):
/// `sts_regional_endpoints` is AWS_STS_REGIONAL_ENDPOINTS (empty is
/// unset), else the client profile's `sts_regional_endpoints` in the
/// shared files (the SharedConfig profile when the client has none),
/// else `regional`. `legacy` sends the regions STS had before regional
/// endpoints to the global endpoint, signed for us-east-1; `aws-global`
/// always goes there.
pub fn sts_endpoint(
    config: &crate::config::Config,
    region: &str,
    profile: Option<&str>,
) -> (String, String) {
    let env = &config.aws_environment;
    let mode = match env
        .var("AWS_STS_REGIONAL_ENDPOINTS")
        .filter(|m| !m.is_empty())
    {
        Some(m) => Some(m.to_string()),
        None => {
            let shared = super::aws_shared_config::shared_config(env);
            let profile = profile.unwrap_or(&shared.profile_name).to_string();
            shared.config_value(&profile, "sts_regional_endpoints")
        }
    };
    let global = || {
        (
            "https://sts.amazonaws.com/".to_string(),
            "us-east-1".to_string(),
        )
    };
    if mode.as_deref() == Some("legacy") && STS_LEGACY_GLOBAL_REGIONS.contains(&region) {
        return global();
    }
    if region == "aws-global" {
        return global();
    }
    let (_, suffix) = partition(region);
    (
        format!("https://sts.{region}.{suffix}/"),
        region.to_string(),
    )
}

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
/// the endpoint `sts_endpoint` gives the region and the client's profile,
/// signed with `signing` or, for an operation that takes no auth
/// (AssumeRoleWithWebIdentity), unsigned; retried as the SDK's legacy
/// mode retries (networking errors, 5xx, 429 and throttling codes). The
/// answer's XML, or the error the SDK raises.
pub async fn sts_call(
    config: &crate::config::Config,
    region: &str,
    profile: Option<&str>,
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
    let (url, signing_region) = sts_endpoint(config, region, profile);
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
                &signing_region,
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

/// An error a rest-json client (SSO, SSO OIDC, Sign-In) raises:
/// `Aws::<service>::Errors::<code>` with its message and the error's
/// modeled data (Sign-In's `error`), or a networking error.
#[derive(Debug)]
pub struct ServiceError {
    pub class: String,
    pub message: String,
    pub data: serde_json::Value,
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl From<ServiceError> for AppError {
    fn from(e: ServiceError) -> AppError {
        sts_error(e.to_string())
    }
}

/// `Aws::ErrorHandler#http_status_error_code`
fn http_status_error_code(status: u16) -> String {
    match status {
        302 => "MovedTemporarily".into(),
        304 => "NotModified".into(),
        400 => "BadRequest".into(),
        403 => "Forbidden".into(),
        404 => "NotFound".into(),
        412 => "PreconditionFailed".into(),
        413 => "RequestEntityTooLarge".into(),
        _ => format!("Http{status}Error"),
    }
}

/// `Aws::Json::ErrorHandler#extract_error`: the code from `__type`,
/// `code` or the x-amzn-errortype header (namespace and suffix off), the
/// message from `message`, `Message` or `error_description`; the status
/// for an empty or unparsable body.
fn json_error(status: u16, error_type: Option<&str>, body: &str) -> (String, String, Value) {
    if body.is_empty() {
        return (http_status_error_code(status), String::new(), Value::Null);
    }
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        return (http_status_error_code(status), String::new(), Value::Null);
    };
    let code = json["__type"]
        .as_str()
        .or_else(|| json["code"].as_str())
        .or(error_type)
        .map(|c| {
            let c = c.rsplit('#').next().unwrap_or(c);
            c.split(':').next().unwrap_or(c).to_string()
        })
        .unwrap_or_else(|| http_status_error_code(status));
    let message = if code == "RequestEntityTooLarge" {
        "Request body must be less than 1 MB".to_string()
    } else {
        ["message", "Message", "error_description"]
            .iter()
            .find_map(|k| json[k].as_str())
            .unwrap_or_default()
            .to_string()
    };
    (code, message, json)
}

/// A rest-json operation that takes no auth (SSO's GetRoleCredentials,
/// SSO OIDC's CreateToken, Sign-In's CreateOAuth2Token): the request as
/// built, with the client's default timeouts, retried as the SDK's legacy
/// mode retries. The answer's JSON, or the error the client raises.
pub async fn rest_json_call(
    config: &crate::config::Config,
    service: &str,
    method: reqwest::Method,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<Value, ServiceError> {
    let target = crate::plugins::ai::completions::endpoints::base::remap_host(config, url);
    let networking = |e: String| ServiceError {
        class: "Seahorse::Client::NetworkingError".into(),
        message: e,
        data: Value::Null,
    };
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| networking(e.to_string()))?;
    let mut attempt = 0;
    loop {
        let mut request = client.request(method.clone(), &target);
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body.to_string());
        }
        let response = match request.send().await {
            Ok(r) => r,
            Err(_) if attempt < RETRY_LIMIT => {
                attempt += 1;
                retry_wait(attempt).await;
                continue;
            }
            Err(e) => return Err(networking(e.to_string())),
        };
        let status = response.status().as_u16();
        let error_type = response
            .headers()
            .get("x-amzn-errortype")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let text = match response.text().await {
            Ok(t) => t,
            Err(_) if attempt < RETRY_LIMIT => {
                attempt += 1;
                retry_wait(attempt).await;
                continue;
            }
            Err(e) => return Err(networking(e.to_string())),
        };
        if (200..300).contains(&status) {
            if text.is_empty() {
                return Ok(Value::Object(Default::default()));
            }
            return serde_json::from_str(&text).map_err(|e| ServiceError {
                class: "Aws::Json::ParseError".into(),
                message: e.to_string(),
                data: Value::Null,
            });
        }
        let (code, message, data) = json_error(status, error_type.as_deref(), &text);
        let retryable =
            status >= 500 || status == 429 || THROTTLING_ERRORS.contains(&code.as_str());
        if retryable && attempt < RETRY_LIMIT {
            attempt += 1;
            retry_wait(attempt).await;
            continue;
        }
        return Err(ServiceError {
            class: format!("Aws::{service}::Errors::{code}"),
            message,
            data,
        });
    }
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

/// An assumed role: its role, session name, region and the key that
/// assumed it.
type AssumedKey = (String, String, String, String);
/// Assumed roles' credentials and their expiration: what the SDK's
/// credentials object keeps until it refreshes.
type Assumed = HashMap<AssumedKey, (Credentials, Option<i64>)>;
static ASSUMED: LazyLock<Mutex<Assumed>> = LazyLock::new(Mutex::default);
/// The roles a background refresh is under way for (`@mutex.locked?`).
static ASSUMING: LazyLock<Mutex<HashSet<AssumedKey>>> = LazyLock::new(Mutex::default);

/// STS's AssumeRole for `key`, signed with `base`, kept in ASSUMED.
async fn assume(
    config: &crate::config::Config,
    key: &AssumedKey,
    base: &Credentials,
) -> Result<Credentials, AppError> {
    let (role_arn, session_name, region, _) = key;
    let xml = sts_call(
        config,
        region,
        None,
        "AssumeRole",
        &[("RoleArn", role_arn), ("RoleSessionName", session_name)],
        Some(base),
    )
    .await?;
    let (credentials, expiration) = sts_credentials(&xml, "AssumeRole")?;
    if let Ok(mut cache) = ASSUMED.lock() {
        cache.insert(key.clone(), (credentials.clone(), expiration));
    }
    Ok(credentials)
}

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
    let cached = ASSUMED.lock().ok().and_then(|c| c.get(&key).cloned());
    // `refresh_if_near_expiration!`: waited for within five minutes of
    // the expiration; within ten, the kept credentials handed out while
    // a background refresh runs (one at a time).
    if let Some((credentials, expiration)) = cached
        && !near_expiration(expiration, REFRESH_BEFORE)
    {
        if near_expiration(expiration, REFRESH_IN_BACKGROUND_BEFORE)
            && ASSUMING.lock().is_ok_and(|mut a| a.insert(key.clone()))
        {
            let config = config.clone();
            tokio::spawn(async move {
                if let Err(e) = assume(&config, &key, &base).await {
                    tracing::warn!("background refresh of assumed role credentials: {e}");
                }
                if let Ok(mut a) = ASSUMING.lock() {
                    a.remove(&key);
                }
            });
        }
        return Ok(credentials);
    }
    assume(config, &key, &base).await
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
