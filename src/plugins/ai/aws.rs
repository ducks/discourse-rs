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

/// A partition's outputs in aws-partitions 1.1312.0's
/// partitions-metadata.json: what `Aws::Endpoints::Matchers.aws_partition`
/// gives the endpoint rulesets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub name: &'static str,
    pub dns_suffix: &'static str,
    pub dual_stack_dns_suffix: &'static str,
    pub implicit_global_region: &'static str,
    pub supports_fips: bool,
    pub supports_dual_stack: bool,
}

/// A partition of partitions-metadata.json: the regions it names, its
/// regionRegex and its outputs, in the file's order.
struct PartitionEntry {
    regions: &'static [&'static str],
    region_regex: &'static str,
    outputs: Partition,
}

const fn outputs(
    name: &'static str,
    dns_suffix: &'static str,
    dual_stack_dns_suffix: &'static str,
    implicit_global_region: &'static str,
) -> Partition {
    // Every partition in 1.1312.0 supports both.
    Partition {
        name,
        dns_suffix,
        dual_stack_dns_suffix,
        implicit_global_region,
        supports_fips: true,
        supports_dual_stack: true,
    }
}

const PARTITIONS: [PartitionEntry; 8] = [
    PartitionEntry {
        regions: &[
            "af-south-1",
            "ap-east-1",
            "ap-east-2",
            "ap-northeast-1",
            "ap-northeast-2",
            "ap-northeast-3",
            "ap-south-1",
            "ap-south-2",
            "ap-southeast-1",
            "ap-southeast-2",
            "ap-southeast-3",
            "ap-southeast-4",
            "ap-southeast-5",
            "ap-southeast-6",
            "ap-southeast-7",
            "aws-global",
            "ca-central-1",
            "ca-west-1",
            "eu-central-1",
            "eu-central-2",
            "eu-north-1",
            "eu-south-1",
            "eu-south-2",
            "eu-west-1",
            "eu-west-2",
            "eu-west-3",
            "il-central-1",
            "me-central-1",
            "me-south-1",
            "me-west-1",
            "mx-central-1",
            "sa-east-1",
            "sa-west-1",
            "us-east-1",
            "us-east-2",
            "us-west-1",
            "us-west-2",
        ],
        region_regex: r"^(us|eu|ap|sa|ca|me|af|il|mx)\-\w+\-\d+$",
        outputs: outputs("aws", "amazonaws.com", "api.aws", "us-east-1"),
    },
    PartitionEntry {
        regions: &["aws-cn-global", "cn-north-1", "cn-northwest-1"],
        region_regex: r"^cn\-\w+\-\d+$",
        outputs: outputs(
            "aws-cn",
            "amazonaws.com.cn",
            "api.amazonwebservices.com.cn",
            "cn-northwest-1",
        ),
    },
    PartitionEntry {
        regions: &["eusc-de-east-1"],
        region_regex: r"^eusc\-(de)\-\w+\-\d+$",
        outputs: outputs(
            "aws-eusc",
            "amazonaws.eu",
            "api.amazonwebservices.eu",
            "eusc-de-east-1",
        ),
    },
    PartitionEntry {
        regions: &["aws-iso-global", "us-iso-east-1", "us-iso-west-1"],
        region_regex: r"^us\-iso\-\w+\-\d+$",
        outputs: outputs("aws-iso", "c2s.ic.gov", "api.aws.ic.gov", "us-iso-east-1"),
    },
    PartitionEntry {
        regions: &["aws-iso-b-global", "us-isob-east-1", "us-isob-west-1"],
        region_regex: r"^us\-isob\-\w+\-\d+$",
        outputs: outputs(
            "aws-iso-b",
            "sc2s.sgov.gov",
            "api.aws.scloud",
            "us-isob-east-1",
        ),
    },
    PartitionEntry {
        regions: &["aws-iso-e-global", "eu-isoe-west-1"],
        region_regex: r"^eu\-isoe\-\w+\-\d+$",
        outputs: outputs(
            "aws-iso-e",
            "cloud.adc-e.uk",
            "api.cloud-aws.adc-e.uk",
            "eu-isoe-west-1",
        ),
    },
    PartitionEntry {
        regions: &["aws-iso-f-global", "us-isof-east-1", "us-isof-south-1"],
        region_regex: r"^us\-isof\-\w+\-\d+$",
        outputs: outputs(
            "aws-iso-f",
            "csp.hci.ic.gov",
            "api.aws.hci.ic.gov",
            "us-isof-south-1",
        ),
    },
    PartitionEntry {
        regions: &["aws-us-gov-global", "us-gov-east-1", "us-gov-west-1"],
        region_regex: r"^us\-gov\-\w+\-\d+$",
        outputs: outputs("aws-us-gov", "amazonaws.com", "api.aws", "us-gov-west-1"),
    },
];

/// The regionRegexes as Ruby matches them: `\w` and `\d` ASCII, `^` and
/// `$` at line boundaries.
static PARTITION_REGEXES: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    PARTITIONS
        .iter()
        .map(|p| {
            regex::RegexBuilder::new(p.region_regex)
                .unicode(false)
                .multi_line(true)
                .build()
                .expect("partitions-metadata.json's regionRegex")
        })
        .collect()
});

/// `Aws::Endpoints::Matchers.aws_partition` (aws-partitions'
/// `Aws::Partitions::Metadata.partition`): the partition that names the
/// region, else the first whose regionRegex matches it, else `aws`.
pub fn aws_partition(region: &str) -> Option<Partition> {
    PARTITIONS
        .iter()
        .find(|p| p.regions.contains(&region))
        .or_else(|| {
            PARTITIONS
                .iter()
                .zip(PARTITION_REGEXES.iter())
                .find(|(_, re)| re.is_match(region))
                .map(|(p, _)| p)
        })
        .or_else(|| PARTITIONS.iter().find(|p| p.outputs.name == "aws"))
        .map(|p| p.outputs)
}

/// The clients of aws-sdk-core 3.269.0 the credential chain calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwsService {
    Sts,
    Sso,
    SsoOidc,
    Signin,
}

impl AwsService {
    /// The API's `serviceId` (client_api.rb), which names its configured
    /// endpoint.
    pub fn service_id(self) -> &'static str {
        match self {
            AwsService::Sts => "STS",
            AwsService::Sso => "SSO",
            AwsService::SsoOidc => "SSO OIDC",
            AwsService::Signin => "Signin",
        }
    }

    /// The error namespace, `Aws::<module>::Errors`.
    pub fn module(self) -> &'static str {
        match self {
            AwsService::Sts => "STS",
            AwsService::Sso => "SSO",
            AwsService::SsoOidc => "SSOOIDC",
            AwsService::Signin => "Signin",
        }
    }
}

/// A client's `EndpointParameters` (each service's endpoint_parameters.rb;
/// `use_global_endpoint` is STS's, the last two Sign-In's).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndpointParams {
    pub region: Option<String>,
    pub use_fips: bool,
    pub use_dual_stack: bool,
    pub endpoint: Option<String>,
    pub use_global_endpoint: bool,
    pub is_control_plane: Option<bool>,
    pub is_o_auth_endpoint: Option<bool>,
}

/// What an endpoint ruleset gives: the URL and, when its authSchemes name
/// one, the region to sign for (the client's region otherwise).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub url: String,
    pub signing_region: Option<String>,
}

impl Endpoint {
    fn plain(url: String) -> Endpoint {
        Endpoint {
            url,
            signing_region: None,
        }
    }

    fn signed(url: String, region: &str) -> Endpoint {
        Endpoint {
            url,
            signing_region: Some(region.to_string()),
        }
    }
}

const FIPS_CUSTOM: &str = "Invalid Configuration: FIPS and custom endpoint are not supported";
const DUAL_STACK_CUSTOM: &str =
    "Invalid Configuration: Dualstack and custom endpoint are not supported";
const FIPS_AND_DUAL_STACK_UNSUPPORTED: &str =
    "FIPS and DualStack are enabled, but this partition does not support one or both";
const FIPS_UNSUPPORTED: &str = "FIPS is enabled but this partition does not support FIPS";
const DUAL_STACK_UNSUPPORTED: &str =
    "DualStack is enabled but this partition does not support DualStack";
const MISSING_REGION: &str = "Invalid Configuration: Missing Region";

/// `<Service>::EndpointProvider#resolve_endpoint` (aws-sdk-sts, aws-sdk-sso,
/// aws-sdk-ssooidc and aws-sdk-signin's endpoint_provider.rb in
/// aws-sdk-core 3.269.0): the endpoint, or the ArgumentError's message.
pub fn resolve_endpoint(service: AwsService, params: &EndpointParams) -> Result<Endpoint, String> {
    resolve_endpoint_with(service, params, &aws_partition)
}

/// `resolve_endpoint` with its own partition lookup (tests give one that
/// lacks FIPS or dual-stack, which no partition does today).
pub fn resolve_endpoint_with(
    service: AwsService,
    params: &EndpointParams,
    partition: &dyn Fn(&str) -> Option<Partition>,
) -> Result<Endpoint, String> {
    match service {
        AwsService::Sts => sts_rules(params, partition),
        AwsService::Sso => standard_rules(params, partition, "portal.sso", "portal.sso-fips"),
        AwsService::SsoOidc => standard_rules(params, partition, "oidc", "oidc-fips"),
        AwsService::Signin => signin_rules(params, partition),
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

/// `Aws::STS::EndpointProvider`
fn sts_rules(
    params: &EndpointParams,
    partition: &dyn Fn(&str) -> Option<Partition>,
) -> Result<Endpoint, String> {
    let global = || Endpoint::signed("https://sts.amazonaws.com".into(), "us-east-1");
    if params.use_global_endpoint
        && params.endpoint.is_none()
        && let Some(region) = &params.region
        && let Some(p) = partition(region)
        && !params.use_fips
        && !params.use_dual_stack
    {
        if STS_LEGACY_GLOBAL_REGIONS.contains(&region.as_str()) {
            return Ok(global());
        }
        return Ok(Endpoint::signed(
            format!("https://sts.{region}.{}", p.dns_suffix),
            region,
        ));
    }
    standard_rules(params, partition, "sts", "sts-fips")
}

/// The ruleset SSO and SSO OIDC have, and STS's after its global endpoint
/// rules: a custom endpoint as it is (neither FIPS nor dual-stack with
/// one), else the region's partition's FIPS, dual-stack or plain host
/// (aws-us-gov's FIPS host is the plain name on amazonaws.com); STS sends
/// `aws-global` to the global endpoint.
fn standard_rules(
    params: &EndpointParams,
    partition: &dyn Fn(&str) -> Option<Partition>,
    name: &str,
    fips_name: &str,
) -> Result<Endpoint, String> {
    if let Some(endpoint) = &params.endpoint {
        if params.use_fips {
            return Err(FIPS_CUSTOM.into());
        }
        if params.use_dual_stack {
            return Err(DUAL_STACK_CUSTOM.into());
        }
        return Ok(Endpoint::plain(endpoint.clone()));
    }
    if let Some(region) = &params.region
        && let Some(p) = partition(region)
    {
        if params.use_fips && params.use_dual_stack {
            if p.supports_fips && p.supports_dual_stack {
                return Ok(Endpoint::plain(format!(
                    "https://{fips_name}.{region}.{}",
                    p.dual_stack_dns_suffix
                )));
            }
            return Err(FIPS_AND_DUAL_STACK_UNSUPPORTED.into());
        }
        if params.use_fips {
            if p.supports_fips {
                if p.name == "aws-us-gov" {
                    return Ok(Endpoint::plain(format!(
                        "https://{name}.{region}.amazonaws.com"
                    )));
                }
                return Ok(Endpoint::plain(format!(
                    "https://{fips_name}.{region}.{}",
                    p.dns_suffix
                )));
            }
            return Err(FIPS_UNSUPPORTED.into());
        }
        if params.use_dual_stack {
            if p.supports_dual_stack {
                return Ok(Endpoint::plain(format!(
                    "https://{name}.{region}.{}",
                    p.dual_stack_dns_suffix
                )));
            }
            return Err(DUAL_STACK_UNSUPPORTED.into());
        }
        if name == "sts" && region == "aws-global" {
            return Ok(Endpoint::signed(
                "https://sts.amazonaws.com".into(),
                "us-east-1",
            ));
        }
        return Ok(Endpoint::plain(format!(
            "https://{name}.{region}.{}",
            p.dns_suffix
        )));
    }
    Err(MISSING_REGION.into())
}

/// The Sign-In hosts of a partition, without FIPS or dual-stack.
const SIGNIN_HOSTS: [(&str, &str); 8] = [
    ("aws", "signin.aws.amazon.com"),
    ("aws-cn", "signin.amazonaws.cn"),
    ("aws-us-gov", "signin.amazonaws-us-gov.com"),
    ("aws-iso", "signin.c2shome.ic.gov"),
    ("aws-iso-b", "signin.sc2shome.sgov.gov"),
    ("aws-iso-f", "signin.csphome.hci.ic.gov"),
    ("aws-iso-e", "signin.csphome.adc-e.uk"),
    ("aws-eusc", "signin.amazonaws-eusc.eu"),
];

/// `Aws::Signin::EndpointProvider`
fn signin_rules(
    params: &EndpointParams,
    partition: &dyn Fn(&str) -> Option<Partition>,
) -> Result<Endpoint, String> {
    let region = params.region.as_deref();
    let custom = params.endpoint.is_some();
    let (fips, dual_stack) = (params.use_fips, params.use_dual_stack);
    if params.is_control_plane == Some(true)
        && let Some(region) = region
        && let Some(p) = partition(region)
    {
        let url = match p.name {
            "aws" => format!("https://signin.{region}.api.aws"),
            "aws-cn" => format!("https://signin.{region}.api.amazonwebservices.com.cn"),
            _ => format!("https://signin.{region}.{}", p.dual_stack_dns_suffix),
        };
        return Ok(Endpoint::signed(url, region));
    }
    if params.is_o_auth_endpoint == Some(true) && fips {
        return Err(
            "FIPS endpoints are not supported for OAuth operations. Disable FIPS or use a non-OAuth operation."
                .into(),
        );
    }
    if params.is_o_auth_endpoint == Some(true)
        && let Some(region) = region
        && !custom
        && let Some(p) = partition(region)
        && p.name == "aws"
    {
        return Ok(Endpoint::signed(
            format!("https://{region}.oauth.signin.aws"),
            region,
        ));
    }
    if let Some(region) = region
        && !custom
    {
        if !fips
            && !dual_stack
            && let Some(p) = partition(region)
            && let Some((_, host)) = SIGNIN_HOSTS.iter().find(|(n, _)| *n == p.name)
        {
            return Ok(Endpoint::plain(format!("https://{region}.{host}")));
        }
        if fips && !dual_stack && region == "us-gov-west-1" {
            return Ok(Endpoint::plain(
                "https://signin-fips.amazonaws-us-gov.com".into(),
            ));
        }
        if fips
            && !dual_stack
            && let Some(p) = partition(region)
            && p.name == "aws-us-gov"
        {
            return Ok(Endpoint::plain(format!(
                "https://{region}.signin-fips.amazonaws-us-gov.com"
            )));
        }
        if !fips
            && !dual_stack
            && let Some(p) = partition(region)
        {
            return Ok(Endpoint::plain(format!(
                "https://{region}.signin.{}",
                p.dns_suffix
            )));
        }
    }
    if let Some(endpoint) = &params.endpoint {
        if fips {
            return Err(FIPS_CUSTOM.into());
        }
        if dual_stack {
            return Err(DUAL_STACK_CUSTOM.into());
        }
        return Ok(Endpoint::plain(endpoint.clone()));
    }
    if let Some(region) = region
        && let Some(p) = partition(region)
    {
        // The plain hosts of aws, aws-cn and aws-us-gov again (unreachable
        // after the rules above, kept as the ruleset has them).
        if !fips && !dual_stack {
            match p.name {
                "aws" => {
                    return Ok(Endpoint::plain(format!(
                        "https://{region}.signin.aws.amazon.com"
                    )));
                }
                "aws-cn" => {
                    return Ok(Endpoint::plain(format!(
                        "https://{region}.signin.amazonaws.cn"
                    )));
                }
                "aws-us-gov" => {
                    return Ok(Endpoint::plain(format!(
                        "https://{region}.signin.amazonaws-us-gov.com"
                    )));
                }
                _ => {}
            }
        }
        if fips && dual_stack {
            if p.supports_fips && p.supports_dual_stack {
                return Ok(Endpoint::plain(format!(
                    "https://signin-fips.{region}.{}",
                    p.dual_stack_dns_suffix
                )));
            }
            return Err(FIPS_AND_DUAL_STACK_UNSUPPORTED.into());
        }
        if fips {
            if p.supports_fips {
                return Ok(Endpoint::plain(format!(
                    "https://signin-fips.{region}.{}",
                    p.dns_suffix
                )));
            }
            return Err(FIPS_UNSUPPORTED.into());
        }
        if dual_stack {
            if p.supports_dual_stack {
                return Ok(Endpoint::plain(format!(
                    "https://signin.{region}.{}",
                    p.dual_stack_dns_suffix
                )));
            }
            return Err(DUAL_STACK_UNSUPPORTED.into());
        }
        return Ok(Endpoint::plain(format!(
            "https://signin.{region}.{}",
            p.dns_suffix
        )));
    }
    Err(MISSING_REGION.into())
}

/// `Aws::Util.str_2_bool`: exactly `true` or `false`.
fn str_2_bool(s: Option<&str>) -> Option<bool> {
    match s {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

/// `Seahorse::Util.host_label?`: `/^(?!-)[a-zA-Z0-9-]{1,63}(?<!-)$/`
fn host_label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `Aws::Errors::InvalidRegionError`'s message: `Aws.partitions`' region
/// names, the partitions in partitions.json's order, each one's regions
/// those of partitions-metadata.json (`PartitionList#merge_metadata`).
fn invalid_region_message() -> String {
    let order = [
        "aws",
        "aws-cn",
        "aws-us-gov",
        "aws-iso",
        "aws-iso-b",
        "aws-iso-e",
        "aws-iso-f",
        "aws-eusc",
    ];
    let regions: Vec<&str> = order
        .iter()
        .filter_map(|name| PARTITIONS.iter().find(|p| p.outputs.name == *name))
        .flat_map(|p| p.regions.iter().copied())
        .collect();
    format!(
        "Invalid `:region` option was provided.\n\n* Not every service is available in every region.\n\n* Never suffix region names with availability zones.\n  Use \"us-east-1\", not \"us-east-1a\"\n\nKnown AWS regions include (not specific to this service):\n\n{}\n",
        regions.join("\n")
    )
}

/// What a client's `Aws::Plugins::RegionalEndpoint` options come to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub region: String,
    pub use_fips: bool,
    pub use_dual_stack: bool,
    /// A configured endpoint (`regional_endpoint` false).
    pub endpoint: Option<String>,
}

/// The client config a client of `service` in `region` gets
/// (lib/aws-sdk-core/plugins/regional_endpoint.rb), `profile` its
/// `:profile` (the shared config's own when None):
///
/// - `use_fips_endpoint`: AWS_USE_FIPS_ENDPOINT, else the profile's
///   `use_fips_endpoint`, `true` only when exactly that;
///   `use_dualstack_endpoint` likewise from AWS_USE_DUALSTACK_ENDPOINT;
/// - a configured endpoint unless AWS_IGNORE_CONFIGURED_ENDPOINT_URLS or
///   `ignore_configured_endpoint_urls` is `true` (any case):
///   AWS_ENDPOINT_URL_<SERVICE ID>, AWS_ENDPOINT_URL, the profile's
///   `services` section's `endpoint_url` for the service, the profile's
///   `endpoint_url`;
/// - without one, the region must be a host label (InvalidRegionError)
///   and a legacy FIPS pseudo region (`fips-` or `-fips`) is the region
///   without it, with use_fips_endpoint true, warned about;
/// - an empty region raises MissingRegionError (`after_initialize`).
pub fn client_config(
    config: &crate::config::Config,
    service: AwsService,
    region: &str,
    profile: Option<&str>,
) -> Result<ClientConfig, AppError> {
    let env = &config.aws_environment;
    let shared = super::aws_shared_config::shared_config(env);
    let profile = profile.unwrap_or(&shared.profile_name).to_string();
    let setting = |var: &str, key: &str| {
        env.var(var)
            .map(str::to_string)
            .or_else(|| shared.config_value(&profile, key))
    };
    let mut use_fips =
        str_2_bool(setting("AWS_USE_FIPS_ENDPOINT", "use_fips_endpoint").as_deref()) == Some(true);
    let use_dual_stack =
        str_2_bool(setting("AWS_USE_DUALSTACK_ENDPOINT", "use_dualstack_endpoint").as_deref())
            == Some(true);
    let ignore = setting(
        "AWS_IGNORE_CONFIGURED_ENDPOINT_URLS",
        "ignore_configured_endpoint_urls",
    )
    .map(|v| v.to_lowercase())
    .as_deref()
        == Some("true");
    let endpoint = if ignore {
        None
    } else {
        let env_id = service.service_id().replace(' ', "_").to_uppercase();
        env.var(&format!("AWS_ENDPOINT_URL_{env_id}"))
            .or_else(|| env.var("AWS_ENDPOINT_URL"))
            .map(str::to_string)
            .or_else(|| shared.configured_endpoint(&profile, service.service_id()))
    };
    let mut region = region.to_string();
    if endpoint.is_none() && !region.is_empty() {
        if !host_label(&region) {
            return Err(sts_error(format!(
                "Aws::Errors::InvalidRegionError: {}",
                invalid_region_message()
            )));
        }
        let normalized = region.replace("fips-", "").replace("-fips", "");
        if normalized != region {
            tracing::warn!(
                "Legacy region {region} was transformed to {normalized}.`use_fips_endpoint` config was set to true."
            );
            use_fips = true;
            region = normalized;
        }
    }
    if region.is_empty() {
        return Err(sts_error(
            "Aws::Errors::MissingRegionError: No region was provided. Configure the `:region` option or export the region name to ENV['AWS_REGION']".into(),
        ));
    }
    Ok(ClientConfig {
        region,
        use_fips,
        use_dual_stack,
        endpoint,
    })
}

/// Where a client call goes: the endpoint's URL and the region it is
/// signed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEndpoint {
    pub url: String,
    pub signing_region: String,
}

/// The endpoint a call of `service` resolves to
/// (`<Service>::Plugins::Endpoints::Handler`: `EndpointParameters.create`
/// from the client config, the operation's own parameters, the ruleset),
/// signed for the authSchemes' region or the client's. For STS,
/// `use_global_endpoint` is `sts_regional_endpoints == 'legacy'`
/// (aws-sdk-sts/plugins/sts_regional_endpoints.rb):
/// AWS_STS_REGIONAL_ENDPOINTS (empty is unset), else the profile's.
/// A ruleset's error is the ArgumentError the handler raises.
pub fn service_endpoint(
    config: &crate::config::Config,
    service: AwsService,
    region: &str,
    profile: Option<&str>,
) -> Result<ResolvedEndpoint, ServiceError> {
    let as_service_error = |e: AppError| {
        let text = e.to_string();
        let (class, message) = text.split_once(": ").unwrap_or(("", text.as_str()));
        ServiceError {
            class: class.to_string(),
            message: message.to_string(),
            data: Value::Null,
        }
    };
    let client = client_config(config, service, region, profile).map_err(as_service_error)?;
    let use_global_endpoint = service == AwsService::Sts && {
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
        mode.as_deref() == Some("legacy")
    };
    let params = EndpointParams {
        region: Some(client.region.clone()),
        use_fips: client.use_fips,
        use_dual_stack: client.use_dual_stack,
        endpoint: client.endpoint.clone(),
        use_global_endpoint,
        ..EndpointParams::default()
    };
    let endpoint = resolve_endpoint(service, &params).map_err(|message| ServiceError {
        class: "ArgumentError".into(),
        message,
        data: Value::Null,
    })?;
    Ok(ResolvedEndpoint {
        url: endpoint.url,
        signing_region: endpoint.signing_region.unwrap_or(client.region),
    })
}

/// A rest-json operation's URL (`Aws::Rest::Request::Endpoint`): the
/// endpoint's path without its trailing slash, the operation's path
/// after it.
pub fn rest_url(endpoint: &str, path: &str) -> String {
    match reqwest::Url::parse(endpoint) {
        Ok(mut u) => {
            let base = u.path().strip_suffix('/').unwrap_or(u.path()).to_string();
            u.set_path(&format!("{base}{path}"));
            u.to_string()
        }
        Err(_) => format!("{}{path}", endpoint.strip_suffix('/').unwrap_or(endpoint)),
    }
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
/// the endpoint `service_endpoint` gives the region and the client's
/// profile,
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
    let endpoint = service_endpoint(config, AwsService::Sts, region, profile)?;
    // Net::HTTP's request_uri: `/` for an endpoint without a path.
    let url = reqwest::Url::parse(&endpoint.url)
        .map(|u| u.to_string())
        .unwrap_or(endpoint.url);
    let signing_region = endpoint.signing_region;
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
    service: AwsService,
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
            class: format!("Aws::{}::Errors::{code}", service.module()),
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

    #[test]
    fn regions_find_their_partitions_as_aws_partitions_does() {
        let name = |r: &str| aws_partition(r).unwrap().name;
        // Named regions first.
        assert_eq!(name("us-east-1"), "aws");
        assert_eq!(name("aws-global"), "aws");
        assert_eq!(name("cn-north-1"), "aws-cn");
        assert_eq!(name("aws-cn-global"), "aws-cn");
        assert_eq!(name("us-gov-west-1"), "aws-us-gov");
        assert_eq!(name("us-iso-east-1"), "aws-iso");
        assert_eq!(name("us-isob-east-1"), "aws-iso-b");
        assert_eq!(name("eu-isoe-west-1"), "aws-iso-e");
        assert_eq!(name("us-isof-south-1"), "aws-iso-f");
        assert_eq!(name("eusc-de-east-1"), "aws-eusc");
        // Then the regionRegexes, in the file's order.
        assert_eq!(name("ap-future-9"), "aws");
        assert_eq!(name("cn-future-9"), "aws-cn");
        assert_eq!(name("us-gov-future-9"), "aws-us-gov");
        assert_eq!(name("us-iso-future-9"), "aws-iso");
        assert_eq!(name("us-isob-future-9"), "aws-iso-b");
        assert_eq!(name("eu-isoe-future-9"), "aws-iso-e");
        assert_eq!(name("us-isof-future-9"), "aws-iso-f");
        assert_eq!(name("eusc-de-future-9"), "aws-eusc");
        // `\w` is ASCII; a region none claims is aws's.
        assert_eq!(name("cn-n\u{e9}-1"), "aws");
        assert_eq!(name("mars-1"), "aws");
        let iso_e = aws_partition("eu-isoe-west-1").unwrap();
        assert_eq!(iso_e.dns_suffix, "cloud.adc-e.uk");
        assert_eq!(iso_e.dual_stack_dns_suffix, "api.cloud-aws.adc-e.uk");
        assert_eq!(iso_e.implicit_global_region, "eu-isoe-west-1");
    }

    fn params(region: &str, fips: bool, dual_stack: bool) -> EndpointParams {
        EndpointParams {
            region: Some(region.into()),
            use_fips: fips,
            use_dual_stack: dual_stack,
            ..EndpointParams::default()
        }
    }

    fn url(service: AwsService, p: &EndpointParams) -> String {
        resolve_endpoint(service, p).unwrap().url
    }

    /// Each partition with FIPS and dual-stack off and on: the host each
    /// service's ruleset gives (plain, FIPS, dual-stack, both).
    #[test]
    fn each_partitions_hosts_with_fips_and_dual_stack() {
        use AwsService::*;
        let table: &[(&str, AwsService, [&str; 4])] = &[
            (
                "us-east-1",
                Sts,
                [
                    "https://sts.us-east-1.amazonaws.com",
                    "https://sts-fips.us-east-1.amazonaws.com",
                    "https://sts.us-east-1.api.aws",
                    "https://sts-fips.us-east-1.api.aws",
                ],
            ),
            (
                "us-east-1",
                Sso,
                [
                    "https://portal.sso.us-east-1.amazonaws.com",
                    "https://portal.sso-fips.us-east-1.amazonaws.com",
                    "https://portal.sso.us-east-1.api.aws",
                    "https://portal.sso-fips.us-east-1.api.aws",
                ],
            ),
            (
                "us-east-1",
                SsoOidc,
                [
                    "https://oidc.us-east-1.amazonaws.com",
                    "https://oidc-fips.us-east-1.amazonaws.com",
                    "https://oidc.us-east-1.api.aws",
                    "https://oidc-fips.us-east-1.api.aws",
                ],
            ),
            (
                "us-east-1",
                Signin,
                [
                    "https://us-east-1.signin.aws.amazon.com",
                    "https://signin-fips.us-east-1.amazonaws.com",
                    "https://signin.us-east-1.api.aws",
                    "https://signin-fips.us-east-1.api.aws",
                ],
            ),
            (
                "cn-north-1",
                Sts,
                [
                    "https://sts.cn-north-1.amazonaws.com.cn",
                    "https://sts-fips.cn-north-1.amazonaws.com.cn",
                    "https://sts.cn-north-1.api.amazonwebservices.com.cn",
                    "https://sts-fips.cn-north-1.api.amazonwebservices.com.cn",
                ],
            ),
            (
                "cn-north-1",
                Signin,
                [
                    "https://cn-north-1.signin.amazonaws.cn",
                    "https://signin-fips.cn-north-1.amazonaws.com.cn",
                    "https://signin.cn-north-1.api.amazonwebservices.com.cn",
                    "https://signin-fips.cn-north-1.api.amazonwebservices.com.cn",
                ],
            ),
            // aws-us-gov's FIPS hosts are the plain names (Sign-In's its own).
            (
                "us-gov-east-1",
                Sts,
                [
                    "https://sts.us-gov-east-1.amazonaws.com",
                    "https://sts.us-gov-east-1.amazonaws.com",
                    "https://sts.us-gov-east-1.api.aws",
                    "https://sts-fips.us-gov-east-1.api.aws",
                ],
            ),
            (
                "us-gov-east-1",
                Sso,
                [
                    "https://portal.sso.us-gov-east-1.amazonaws.com",
                    "https://portal.sso.us-gov-east-1.amazonaws.com",
                    "https://portal.sso.us-gov-east-1.api.aws",
                    "https://portal.sso-fips.us-gov-east-1.api.aws",
                ],
            ),
            (
                "us-gov-east-1",
                SsoOidc,
                [
                    "https://oidc.us-gov-east-1.amazonaws.com",
                    "https://oidc.us-gov-east-1.amazonaws.com",
                    "https://oidc.us-gov-east-1.api.aws",
                    "https://oidc-fips.us-gov-east-1.api.aws",
                ],
            ),
            (
                "us-gov-east-1",
                Signin,
                [
                    "https://us-gov-east-1.signin.amazonaws-us-gov.com",
                    "https://us-gov-east-1.signin-fips.amazonaws-us-gov.com",
                    "https://signin.us-gov-east-1.api.aws",
                    "https://signin-fips.us-gov-east-1.api.aws",
                ],
            ),
            (
                "us-gov-west-1",
                Signin,
                [
                    "https://us-gov-west-1.signin.amazonaws-us-gov.com",
                    "https://signin-fips.amazonaws-us-gov.com",
                    "https://signin.us-gov-west-1.api.aws",
                    "https://signin-fips.us-gov-west-1.api.aws",
                ],
            ),
            (
                "us-iso-east-1",
                Sts,
                [
                    "https://sts.us-iso-east-1.c2s.ic.gov",
                    "https://sts-fips.us-iso-east-1.c2s.ic.gov",
                    "https://sts.us-iso-east-1.api.aws.ic.gov",
                    "https://sts-fips.us-iso-east-1.api.aws.ic.gov",
                ],
            ),
            (
                "us-iso-east-1",
                Signin,
                [
                    "https://us-iso-east-1.signin.c2shome.ic.gov",
                    "https://signin-fips.us-iso-east-1.c2s.ic.gov",
                    "https://signin.us-iso-east-1.api.aws.ic.gov",
                    "https://signin-fips.us-iso-east-1.api.aws.ic.gov",
                ],
            ),
            (
                "us-isob-east-1",
                Sso,
                [
                    "https://portal.sso.us-isob-east-1.sc2s.sgov.gov",
                    "https://portal.sso-fips.us-isob-east-1.sc2s.sgov.gov",
                    "https://portal.sso.us-isob-east-1.api.aws.scloud",
                    "https://portal.sso-fips.us-isob-east-1.api.aws.scloud",
                ],
            ),
            (
                "us-isob-east-1",
                Signin,
                [
                    "https://us-isob-east-1.signin.sc2shome.sgov.gov",
                    "https://signin-fips.us-isob-east-1.sc2s.sgov.gov",
                    "https://signin.us-isob-east-1.api.aws.scloud",
                    "https://signin-fips.us-isob-east-1.api.aws.scloud",
                ],
            ),
            (
                "eu-isoe-west-1",
                SsoOidc,
                [
                    "https://oidc.eu-isoe-west-1.cloud.adc-e.uk",
                    "https://oidc-fips.eu-isoe-west-1.cloud.adc-e.uk",
                    "https://oidc.eu-isoe-west-1.api.cloud-aws.adc-e.uk",
                    "https://oidc-fips.eu-isoe-west-1.api.cloud-aws.adc-e.uk",
                ],
            ),
            (
                "eu-isoe-west-1",
                Signin,
                [
                    "https://eu-isoe-west-1.signin.csphome.adc-e.uk",
                    "https://signin-fips.eu-isoe-west-1.cloud.adc-e.uk",
                    "https://signin.eu-isoe-west-1.api.cloud-aws.adc-e.uk",
                    "https://signin-fips.eu-isoe-west-1.api.cloud-aws.adc-e.uk",
                ],
            ),
            (
                "us-isof-south-1",
                Sts,
                [
                    "https://sts.us-isof-south-1.csp.hci.ic.gov",
                    "https://sts-fips.us-isof-south-1.csp.hci.ic.gov",
                    "https://sts.us-isof-south-1.api.aws.hci.ic.gov",
                    "https://sts-fips.us-isof-south-1.api.aws.hci.ic.gov",
                ],
            ),
            (
                "us-isof-south-1",
                Signin,
                [
                    "https://us-isof-south-1.signin.csphome.hci.ic.gov",
                    "https://signin-fips.us-isof-south-1.csp.hci.ic.gov",
                    "https://signin.us-isof-south-1.api.aws.hci.ic.gov",
                    "https://signin-fips.us-isof-south-1.api.aws.hci.ic.gov",
                ],
            ),
            (
                "eusc-de-east-1",
                Sts,
                [
                    "https://sts.eusc-de-east-1.amazonaws.eu",
                    "https://sts-fips.eusc-de-east-1.amazonaws.eu",
                    "https://sts.eusc-de-east-1.api.amazonwebservices.eu",
                    "https://sts-fips.eusc-de-east-1.api.amazonwebservices.eu",
                ],
            ),
            (
                "eusc-de-east-1",
                Sso,
                [
                    "https://portal.sso.eusc-de-east-1.amazonaws.eu",
                    "https://portal.sso-fips.eusc-de-east-1.amazonaws.eu",
                    "https://portal.sso.eusc-de-east-1.api.amazonwebservices.eu",
                    "https://portal.sso-fips.eusc-de-east-1.api.amazonwebservices.eu",
                ],
            ),
            (
                "eusc-de-east-1",
                Signin,
                [
                    "https://eusc-de-east-1.signin.amazonaws-eusc.eu",
                    "https://signin-fips.eusc-de-east-1.amazonaws.eu",
                    "https://signin.eusc-de-east-1.api.amazonwebservices.eu",
                    "https://signin-fips.eusc-de-east-1.api.amazonwebservices.eu",
                ],
            ),
        ];
        for (region, service, expected) in table {
            let got = [
                url(*service, &params(region, false, false)),
                url(*service, &params(region, true, false)),
                url(*service, &params(region, false, true)),
                url(*service, &params(region, true, true)),
            ];
            assert_eq!(&got, expected, "{service:?} in {region}");
        }
        // Only the rules with authSchemes name a signing region.
        let e = resolve_endpoint(Sso, &params("us-isob-east-1", true, false)).unwrap();
        assert_eq!(e.signing_region, None);
    }

    #[test]
    fn sts_global_endpoint_rules() {
        let legacy = |region: &str, fips: bool, dual_stack: bool| EndpointParams {
            use_global_endpoint: true,
            ..params(region, fips, dual_stack)
        };
        let global = Endpoint {
            url: "https://sts.amazonaws.com".into(),
            signing_region: Some("us-east-1".into()),
        };
        // Legacy: STS's original regions to the global endpoint.
        for region in STS_LEGACY_GLOBAL_REGIONS {
            assert_eq!(
                resolve_endpoint(AwsService::Sts, &legacy(region, false, false)).unwrap(),
                global
            );
        }
        // Others to their own, signed for themselves.
        assert_eq!(
            resolve_endpoint(AwsService::Sts, &legacy("af-south-1", false, false)).unwrap(),
            Endpoint {
                url: "https://sts.af-south-1.amazonaws.com".into(),
                signing_region: Some("af-south-1".into()),
            }
        );
        assert_eq!(
            url(AwsService::Sts, &legacy("cn-north-1", false, false)),
            "https://sts.cn-north-1.amazonaws.com.cn"
        );
        // FIPS or dual-stack leave the legacy rules.
        assert_eq!(
            resolve_endpoint(AwsService::Sts, &legacy("us-east-1", true, false)).unwrap(),
            Endpoint {
                url: "https://sts-fips.us-east-1.amazonaws.com".into(),
                signing_region: None,
            }
        );
        assert_eq!(
            url(AwsService::Sts, &legacy("eu-west-1", false, true)),
            "https://sts.eu-west-1.api.aws"
        );
        // aws-global is global in regional mode too, but not with FIPS.
        assert_eq!(
            resolve_endpoint(AwsService::Sts, &params("aws-global", false, false)).unwrap(),
            global
        );
        assert_eq!(
            url(AwsService::Sts, &params("aws-global", true, false)),
            "https://sts-fips.aws-global.amazonaws.com"
        );
        // A custom endpoint wins over legacy.
        let custom = EndpointParams {
            endpoint: Some("http://localhost:4566".into()),
            ..legacy("us-east-1", false, false)
        };
        assert_eq!(
            resolve_endpoint(AwsService::Sts, &custom).unwrap(),
            Endpoint {
                url: "http://localhost:4566".into(),
                signing_region: None,
            }
        );
    }

    #[test]
    fn signin_control_plane_and_oauth_rules() {
        let with =
            |region: &str, fips: bool, control: Option<bool>, oauth: Option<bool>| EndpointParams {
                is_control_plane: control,
                is_o_auth_endpoint: oauth,
                ..params(region, fips, false)
            };
        let signin = |p: &EndpointParams| resolve_endpoint(AwsService::Signin, p);
        assert_eq!(
            signin(&with("us-east-1", false, Some(true), None)).unwrap(),
            Endpoint {
                url: "https://signin.us-east-1.api.aws".into(),
                signing_region: Some("us-east-1".into()),
            }
        );
        assert_eq!(
            signin(&with("cn-north-1", true, Some(true), None))
                .unwrap()
                .url,
            "https://signin.cn-north-1.api.amazonwebservices.com.cn"
        );
        assert_eq!(
            signin(&with("us-iso-east-1", false, Some(true), None))
                .unwrap()
                .url,
            "https://signin.us-iso-east-1.api.aws.ic.gov"
        );
        assert_eq!(
            signin(&with("us-west-2", false, None, Some(true))).unwrap(),
            Endpoint {
                url: "https://us-west-2.oauth.signin.aws".into(),
                signing_region: Some("us-west-2".into()),
            }
        );
        // OAuth outside aws: the partition's plain host.
        assert_eq!(
            signin(&with("cn-north-1", false, None, Some(true)))
                .unwrap()
                .url,
            "https://cn-north-1.signin.amazonaws.cn"
        );
        assert_eq!(
            signin(&with("us-west-2", true, None, Some(true))).unwrap_err(),
            "FIPS endpoints are not supported for OAuth operations. Disable FIPS or use a non-OAuth operation."
        );
        // false is not true.
        assert_eq!(
            signin(&with("us-west-2", false, Some(false), Some(false)))
                .unwrap()
                .url,
            "https://us-west-2.signin.aws.amazon.com"
        );
    }

    #[test]
    fn the_rulesets_errors() {
        use AwsService::*;
        for service in [Sts, Sso, SsoOidc, Signin] {
            let custom = |fips: bool, dual_stack: bool| EndpointParams {
                endpoint: Some("https://example.test".into()),
                ..params("us-east-1", fips, dual_stack)
            };
            assert_eq!(
                resolve_endpoint(service, &custom(true, false)).unwrap_err(),
                "Invalid Configuration: FIPS and custom endpoint are not supported"
            );
            assert_eq!(
                resolve_endpoint(service, &custom(false, true)).unwrap_err(),
                "Invalid Configuration: Dualstack and custom endpoint are not supported"
            );
            assert_eq!(
                resolve_endpoint(service, &custom(true, true)).unwrap_err(),
                "Invalid Configuration: FIPS and custom endpoint are not supported"
            );
            assert_eq!(url(service, &custom(false, false)), "https://example.test");
            assert_eq!(
                resolve_endpoint(service, &EndpointParams::default()).unwrap_err(),
                "Invalid Configuration: Missing Region"
            );

            // A partition without FIPS or dual-stack (none today).
            let lacking = |r: &str| {
                aws_partition(r).map(|p| Partition {
                    name: "aws-test",
                    supports_fips: false,
                    supports_dual_stack: false,
                    ..p
                })
            };
            let resolve = |fips, dual_stack| {
                resolve_endpoint_with(service, &params("us-east-1", fips, dual_stack), &lacking)
            };
            assert_eq!(
                resolve(true, true).unwrap_err(),
                "FIPS and DualStack are enabled, but this partition does not support one or both"
            );
            assert_eq!(
                resolve(true, false).unwrap_err(),
                "FIPS is enabled but this partition does not support FIPS"
            );
            assert_eq!(
                resolve(false, true).unwrap_err(),
                "DualStack is enabled but this partition does not support DualStack"
            );
            // Without either, the partition's plain host.
            assert!(
                resolve(false, false)
                    .unwrap()
                    .url
                    .ends_with(".amazonaws.com")
            );
        }
        // No partition at all.
        let none = |_: &str| None;
        assert_eq!(
            resolve_endpoint_with(Sso, &params("us-east-1", false, false), &none).unwrap_err(),
            "Invalid Configuration: Missing Region"
        );
    }

    #[test]
    fn rest_paths_join_the_endpoints() {
        assert_eq!(
            rest_url("https://oidc.us-east-1.amazonaws.com", "/token"),
            "https://oidc.us-east-1.amazonaws.com/token"
        );
        assert_eq!(
            rest_url("http://localhost:4566/prefix/", "/v1/token"),
            "http://localhost:4566/prefix/v1/token"
        );
    }

    #[test]
    fn region_host_labels() {
        assert!(host_label("us-east-1"));
        assert!(!host_label("-us-east-1"));
        assert!(!host_label("us-east-1-"));
        assert!(!host_label("us_east_1"));
        assert!(!host_label(""));
        assert!(!host_label(&"a".repeat(64)));
        let message = invalid_region_message();
        assert!(message.starts_with("Invalid `:region` option was provided.\n"));
        assert!(message.contains("\nus-west-2\naws-cn-global\ncn-north-1\n"));
        assert!(
            message
                .ends_with("aws-iso-f-global\nus-isof-east-1\nus-isof-south-1\neusc-de-east-1\n")
        );
    }
}
