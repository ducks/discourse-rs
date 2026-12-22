//! IAM Identity Center (SSO) credentials, as aws-sdk-core 3.269.0 gives
//! them to a shared config profile with `sso_account_id` or
//! `sso_role_name`: `Aws::SSOCredentials` (lib/aws-sdk-core/sso_credentials.rb)
//! with, for an `sso_session` profile, `Aws::SSOTokenProvider`
//! (sso_token_provider.rb, refreshing_token.rb), and the profile and
//! `[sso-session name]` reading of `SharedConfig#sso_credentials_from_profile`
//! (shared_config.rb). SSO's GetRoleCredentials and SSO OIDC's CreateToken
//! are the aws-sdk-sso and aws-sdk-ssooidc clients bundled in that gem
//! (rest-json, no auth).
//!
//! The SDK does not log in: `aws sso login` leaves the access token in
//! `~/.aws/sso/cache/<sha1>.json`, named for the profile's start URL
//! (legacy profiles, read as they are) or its session name (refreshed
//! through SSO OIDC with the cached client registration and refresh
//! token within five minutes of its expiry, and written back).

use std::path::PathBuf;

use serde_json::{Map, Value};
use sha1::{Digest, Sha1};

use super::aws::{
    AwsService, Credentials, REFRESH_BEFORE, client_config, near_expiration, rest_json_call,
    rest_url, service_endpoint,
};
use super::aws_credentials::raised;
use super::aws_shared_config::{Parsed, Profile, string};
use crate::AppError;
use crate::config::Config;

/// `SSO_LOGIN_GUIDANCE`, both classes' wording.
const SSO_LOGIN_GUIDANCE: &str = "The SSO session associated with this profile has expired or is otherwise invalid. To refresh this SSO session run aws sso login with the corresponding profile.";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `Time.parse` / `DateTime.parse` for the timestamps the AWS CLI writes
/// (`2026-01-01T00:00:00Z`, `...UTC`, an offset, fractional seconds); a
/// time without a zone read as UTC.
pub(super) fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp());
    }
    let zoned = s
        .strip_suffix("UTC")
        .map(|t| format!("{}Z", t.trim_end()))
        .unwrap_or_else(|| s.to_string());
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&zoned) {
        return Some(t.timestamp());
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%d %H:%M:%S%.f %z"] {
        if let Ok(t) = chrono::DateTime::parse_from_str(s, f) {
            return Some(t.timestamp());
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, f) {
            return Some(t.and_utc().timestamp());
        }
    }
    None
}

/// Ruby's truthiness for a JSON value: all but null and false (and a key
/// that is not there).
pub(super) fn truthy(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null) | Some(Value::Bool(false)))
}

/// `"Missing required keys: [:a, :b]"`, an ArgumentError.
fn missing_keys(keys: &[&str]) -> AppError {
    let shown: Vec<String> = keys.iter().map(|k| format!(":{k}")).collect();
    raised(
        "ArgumentError",
        &format!("Missing required keys: [{}]", shown.join(", ")),
    )
}

/// `sso_cache_file`: `~/.aws/sso/cache/<sha1 of key>.json`; None without
/// a HOME (Dir.home's ArgumentError, which both readers rescue).
fn sso_cache_file(config: &Config, key: &str) -> Option<PathBuf> {
    let home = config
        .aws_environment
        .var("HOME")
        .filter(|h| !h.is_empty())?;
    let sha1: String = Sha1::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Some(
        PathBuf::from(home)
            .join(".aws")
            .join("sso")
            .join("cache")
            .join(format!("{sha1}.json")),
    )
}

/// The cached token's JSON object, or why it can't be read: a missing
/// file, bad JSON or no HOME is `Err(None)` (rescued by both readers),
/// another read error `Err(Some(_))` (raised as it is).
fn read_cache(path: Option<&PathBuf>) -> Result<Map<String, Value>, Option<AppError>> {
    let path = path.ok_or(None)?;
    let raw = match std::fs::read_to_string(path) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(None),
        Err(e) => return Err(Some(raised("Errno", &e.to_string()))),
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(m)) => Ok(m),
        // `cached_token['accessToken']` on another JSON value: no field.
        Ok(_) => Ok(Map::new()),
        Err(_) => Err(None),
    }
}

/// A string field as the SDK hands it on (a number or another value
/// rendered as text).
fn text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// `Aws::SSOTokenProvider`: the `sso_session`'s cached token, refreshed
/// through SSO OIDC's CreateToken within five minutes of its expiry
/// (another process may have refreshed the file first: it is read
/// again), a token past its expiry raised as InvalidSSOToken.
pub(super) struct SsoTokenProvider {
    session: String,
    region: String,
    token: Option<(String, Option<i64>)>,
}

impl SsoTokenProvider {
    async fn new(config: &Config, session: &str, region: &str) -> Result<Self, AppError> {
        // The SSO OIDC client, built before the first refresh.
        client_config(config, AwsService::SsoOidc, region, None)?;
        let mut p = SsoTokenProvider {
            session: session.to_string(),
            region: region.to_string(),
            token: None,
        };
        p.refresh(config).await?;
        Ok(p)
    }

    /// `near_expiration?`: within five minutes, or no token or expiry.
    fn near(&self) -> bool {
        match &self.token {
            Some((_, Some(e))) => near_expiration(Some(*e), REFRESH_BEFORE),
            _ => true,
        }
    }

    /// `#token`: refreshed first when near its expiry.
    async fn token(&mut self, config: &Config) -> Result<String, AppError> {
        if self.near() {
            self.refresh(config).await?;
        }
        Ok(self
            .token
            .as_ref()
            .map(|(t, _)| t.clone())
            .unwrap_or_default())
    }

    fn cache_file(&self, config: &Config) -> Option<PathBuf> {
        sso_cache_file(config, &self.session)
    }

    /// `read_cached_token`: accessToken and expiresAt required, the
    /// expiry parsed.
    fn read_cached_token(&self, config: &Config) -> Result<(Map<String, Value>, i64), AppError> {
        let guidance = || raised("Aws::Errors::InvalidSSOToken", SSO_LOGIN_GUIDANCE);
        let json =
            read_cache(self.cache_file(config).as_ref()).map_err(|e| e.unwrap_or_else(guidance))?;
        if !truthy(json.get("accessToken")) || !truthy(json.get("expiresAt")) {
            return Err(guidance());
        }
        let expires_at = json["expiresAt"]
            .as_str()
            .and_then(parse_time)
            .ok_or_else(guidance)?;
        Ok((json, expires_at))
    }

    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        // Valid and outside the refresh window: kept.
        if matches!(self.token, Some((_, Some(_)))) && !self.near() {
            return Ok(());
        }
        let (mut json, expires_at) = self.read_cached_token(config)?;
        self.token = Some((text(json.get("accessToken")), Some(expires_at)));
        if !self.near() {
            return Ok(());
        }
        if can_refresh_token(&json)? {
            // A failed refresh is rescued: the token is used while it
            // has not expired.
            let _ = self.create_token(config, &mut json).await;
        }
        match &self.token {
            Some((_, Some(e))) if *e >= now() => Ok(()),
            _ => Err(raised(
                "Aws::Errors::InvalidSSOToken",
                "Token is invalid and failed to refresh.",
            )),
        }
    }

    /// SSO OIDC's CreateToken with the refresh token; the new token kept
    /// and written back to the cache (mode 0600).
    async fn create_token(
        &mut self,
        config: &Config,
        json: &mut Map<String, Value>,
    ) -> Result<(), AppError> {
        let current_time = chrono::Utc::now();
        let endpoint = service_endpoint(config, AwsService::SsoOidc, &self.region, None)?;
        let url = rest_url(&endpoint.url, "/token");
        let mut body = Map::new();
        body.insert("clientId".into(), json["clientId"].clone());
        body.insert("clientSecret".into(), json["clientSecret"].clone());
        body.insert("grantType".into(), "refresh_token".into());
        body.insert("refreshToken".into(), json["refreshToken"].clone());
        let body = Value::Object(body).to_string();
        let resp = rest_json_call(
            config,
            AwsService::SsoOidc,
            reqwest::Method::POST,
            &url,
            &[],
            Some(&body),
        )
        .await?;
        json.insert("accessToken".into(), resp["accessToken"].clone());
        let expires_in = resp["expiresIn"]
            .as_i64()
            .ok_or_else(|| raised("TypeError", "nil can't be coerced into Integer"))?;
        let expires_at = current_time + chrono::Duration::seconds(expires_in);
        self.token = Some((text(resp.get("accessToken")), Some(expires_at.timestamp())));
        match resp.get("refreshToken") {
            Some(t) if !t.is_null() => {
                json.insert("refreshToken".into(), t.clone());
            }
            _ => {
                json.remove("refreshToken");
            }
        }
        // `update_token_cache`: expiresAt as Time#iso8601 writes it.
        let mut cached = json.clone();
        cached.insert(
            "expiresAt".into(),
            expires_at
                .format("%Y-%m-%dT%H:%M:%S+00:00")
                .to_string()
                .into(),
        );
        if let Some(path) = self.cache_file(config) {
            std::fs::write(&path, Value::Object(cached).to_string())
                .map_err(|e| raised("Errno", &e.to_string()))?;
            set_owner_only(&path)?;
        }
        Ok(())
    }
}

/// `File.chmod(0o600, path)`
pub(super) fn set_owner_only(path: &std::path::Path) -> Result<(), AppError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| raised("Errno", &e.to_string()))
}

/// `can_refresh_token?`: a client registration and refresh token, the
/// registration not expired (an unparsable expiry raised, as Time.parse
/// raises it).
fn can_refresh_token(json: &Map<String, Value>) -> Result<bool, AppError> {
    if !(truthy(json.get("clientId"))
        && truthy(json.get("clientSecret"))
        && truthy(json.get("refreshToken")))
    {
        return Ok(false);
    }
    if !truthy(json.get("registrationExpiresAt")) {
        return Ok(true);
    }
    let shown = text(json.get("registrationExpiresAt"));
    let at = parse_time(&shown).ok_or_else(|| {
        raised(
            "ArgumentError",
            &format!("no time information in {shown:?}"),
        )
    })?;
    Ok(at > now())
}

/// `Aws::SSOCredentials`: SSO's GetRoleCredentials for the account and
/// role with the cached access token (the legacy profile's file read at
/// each refresh, a session's through its token provider).
pub struct Sso {
    account_id: String,
    role_name: String,
    region: String,
    /// The legacy profile's start URL, which names its cache file.
    start_url: Option<String>,
    token_provider: Option<SsoTokenProvider>,
    pub credentials: Option<Credentials>,
    pub expiration: Option<i64>,
}

/// What `SSOCredentials.new` is given.
#[derive(Default)]
pub struct SsoOptions {
    pub account_id: Option<String>,
    pub role_name: Option<String>,
    pub session: Option<String>,
    pub region: Option<String>,
    pub start_url: Option<String>,
}

impl Sso {
    pub async fn new(config: &Config, o: SsoOptions) -> Result<Sso, AppError> {
        let missing = |required: &[(&'static str, &Option<String>)]| -> Vec<&'static str> {
            required
                .iter()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| *k)
                .collect()
        };
        let mut p = if let Some(session) = &o.session {
            let m = missing(&[
                ("sso_session", &o.session),
                ("sso_account_id", &o.account_id),
                ("sso_region", &o.region),
                ("sso_role_name", &o.role_name),
            ]);
            if !m.is_empty() {
                return Err(missing_keys(&m));
            }
            let region = o.region.clone().unwrap_or_default();
            let token_provider = SsoTokenProvider::new(config, session, &region).await?;
            client_config(config, AwsService::Sso, &region, None)?;
            Sso {
                account_id: o.account_id.unwrap_or_default(),
                role_name: o.role_name.unwrap_or_default(),
                region,
                start_url: None,
                token_provider: Some(token_provider),
                credentials: None,
                expiration: None,
            }
        } else {
            let m = missing(&[
                ("sso_start_url", &o.start_url),
                ("sso_account_id", &o.account_id),
                ("sso_region", &o.region),
                ("sso_role_name", &o.role_name),
            ]);
            if !m.is_empty() {
                return Err(missing_keys(&m));
            }
            let p = Sso {
                account_id: o.account_id.unwrap_or_default(),
                role_name: o.role_name.unwrap_or_default(),
                region: o.region.unwrap_or_default(),
                start_url: o.start_url,
                token_provider: None,
                credentials: None,
                expiration: None,
            };
            // Validates that the token file reads.
            p.read_legacy_token(config)?;
            client_config(config, AwsService::Sso, &p.region, None)?;
            p
        };
        p.refresh(config).await?;
        Ok(p)
    }

    /// The legacy `read_cached_token`: accessToken and expiresAt
    /// required, the token not expired; any of it InvalidSSOCredentials.
    fn read_legacy_token(&self, config: &Config) -> Result<String, AppError> {
        let guidance = || raised("Aws::Errors::InvalidSSOCredentials", SSO_LOGIN_GUIDANCE);
        let path = sso_cache_file(config, self.start_url.as_deref().unwrap_or_default());
        let json = read_cache(path.as_ref()).map_err(|e| e.unwrap_or_else(guidance))?;
        if !truthy(json.get("accessToken")) || !truthy(json.get("expiresAt")) {
            return Err(guidance());
        }
        let expires_at = json["expiresAt"]
            .as_str()
            .and_then(parse_time)
            .ok_or_else(guidance)?;
        if expires_at < now() {
            return Err(guidance());
        }
        Ok(text(json.get("accessToken")))
    }

    pub async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        let access_token = match self.token_provider.as_mut() {
            Some(t) => t.token(config).await?,
            None => self.read_legacy_token(config)?,
        };
        let endpoint = service_endpoint(config, AwsService::Sso, &self.region, None)?;
        let url = format!(
            "{}?role_name={}&account_id={}",
            rest_url(&endpoint.url, "/federation/credentials"),
            super::aws::uri_escape(&self.role_name),
            super::aws::uri_escape(&self.account_id),
        );
        let resp = rest_json_call(
            config,
            AwsService::Sso,
            reqwest::Method::GET,
            &url,
            &[("x-amz-sso_bearer_token", &access_token)],
            None,
        )
        .await?;
        let c = &resp["roleCredentials"];
        if !c.is_object() {
            return Err(raised(
                "NoMethodError",
                "undefined method `access_key_id' for nil",
            ));
        }
        let Some(expiration_ms) = c["expiration"].as_f64() else {
            return Err(raised("NoMethodError", "undefined method `/' for nil"));
        };
        let field = |k: &str| c[k].as_str().map(str::to_string).unwrap_or_default();
        self.credentials = Some(Credentials {
            access_key_id: field("accessKeyId"),
            secret_access_key: field("secretAccessKey"),
            session_token: c["sessionToken"].as_str().map(str::to_string),
        });
        // `Time.at(c.expiration / 1000.0)`, to the second.
        self.expiration = Some((expiration_ms / 1000.0).floor() as i64);
        Ok(())
    }
}

/// `sso_session`: the `[sso-session name]` section (or `'name'`, which
/// `aws configure sso` writes for a name with whitespace) of the file the
/// profile came from, which must have an `sso_region`.
fn sso_session<'a>(cfg: &'a Parsed, profile: &str, name: &str) -> Result<&'a Profile, AppError> {
    let section = cfg
        .get(&format!("sso-session {name}"))
        .or_else(|| cfg.get(&format!("sso-session '{name}'")))
        .ok_or_else(|| {
            raised(
                "ArgumentError",
                &format!(
                    "sso-session {name} must be defined in the config file. Referenced by profile {profile}"
                ),
            )
        })?;
    if !section.contains_key("sso_region") {
        return Err(raised(
            "ArgumentError",
            &format!("sso-session {name} missing required parameter: sso_region"),
        ));
    }
    Ok(section)
}

/// `sso_credentials_from_profile`: an Sso for a profile of `cfg` (the
/// credentials or the config file, with the config file read at all)
/// that has sso_account_id or sso_role_name.
pub async fn sso_from_profile(
    config: &Config,
    config_read: bool,
    cfg: &Parsed,
    profile: &str,
) -> Result<Option<Sso>, AppError> {
    let Some(prof) = cfg.get(profile) else {
        return Ok(None);
    };
    if !config_read || !(prof.contains_key("sso_account_id") || prof.contains_key("sso_role_name"))
    {
        return Ok(None);
    }
    let get = |p: &Profile, k: &str| string(p, k).map(str::to_string);
    let (region, start_url) = if let Some(name) = get(prof, "sso_session") {
        let session = sso_session(cfg, profile, &name)?;
        let region = get(session, "sso_region");
        let start_url = get(session, "sso_start_url");
        let shown = |v: &Option<String>| v.clone().unwrap_or_default();
        if let Some(r) = get(prof, "sso_region")
            && Some(&r) != region.as_ref()
        {
            return Err(raised(
                "ArgumentError",
                &format!(
                    "sso-session {name}'s sso_region ({}) does not match the profile {profile}'s sso_region ({r}'",
                    shown(&region)
                ),
            ));
        }
        if let Some(u) = get(prof, "sso_start_url")
            && Some(&u) != start_url.as_ref()
        {
            return Err(raised(
                "ArgumentError",
                &format!(
                    "sso-session {name}'s sso_start_url ({}) does not match the profile {profile}'s sso_start_url ({u}'",
                    shown(&start_url)
                ),
            ));
        }
        (region, start_url)
    } else {
        (get(prof, "sso_region"), get(prof, "sso_start_url"))
    };
    let sso = Sso::new(
        config,
        SsoOptions {
            account_id: get(prof, "sso_account_id"),
            role_name: get(prof, "sso_role_name"),
            session: get(prof, "sso_session"),
            region,
            start_url,
        },
    )
    .await?;
    Ok(Some(sso))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_timestamps_the_cli_writes() {
        assert_eq!(parse_time("1970-01-01T00:01:00Z"), Some(60));
        assert_eq!(parse_time("1970-01-01T00:01:00UTC"), Some(60));
        assert_eq!(parse_time("1970-01-01T01:01:00+01:00"), Some(60));
        assert_eq!(parse_time("1970-01-01T00:01:00"), Some(60));
        assert_eq!(parse_time("soon"), None);
    }

    #[test]
    fn missing_keys_read_as_ruby_inspects_them() {
        let e = missing_keys(&["sso_start_url", "sso_region"]).to_string();
        assert!(
            e.contains("ArgumentError: Missing required keys: [:sso_start_url, :sso_region]"),
            "{e}"
        );
    }
}
