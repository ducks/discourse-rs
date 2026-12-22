//! `aws login` sessions, as aws-sdk-core 3.269.0 gives them to a shared
//! config profile with `login_session`: `Aws::LoginCredentials`
//! (lib/aws-sdk-core/login_credentials.rb) and
//! `SharedConfig#login_credentials_from_profile` (shared_config.rb), with
//! Sign-In's CreateOAuth2Token from the aws-sdk-signin client bundled in
//! that gem (rest-json, no auth, a DPoP proof).
//!
//! The SDK does not log in: `aws login` leaves the session's credentials,
//! refresh token and DPoP key in `<AWS_LOGIN_CACHE_DIRECTORY or
//! ~/.aws/login/cache>/<sha256 of the session>.json`. They are read again
//! at each refresh (another process may have refreshed them); within five
//! minutes of their expiry the refresh token is redeemed in the region the
//! token records (`signInRegion`), the answer written back. A failed
//! refresh is warned about and the credentials used until they expire.

use std::path::PathBuf;

use base64::Engine;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::aws::{
    AwsService, Credentials, REFRESH_BEFORE, client_config, near_expiration, rest_json_call,
    rest_url, service_endpoint,
};
use super::aws_credentials::raised;
use super::aws_shared_config::{Parsed, string};
use super::aws_sso::{parse_time, set_owner_only, truthy};
use crate::AppError;
use crate::config::Config;

const B64URL: base64::engine::GeneralPurpose = base64::engine::general_purpose::URL_SAFE_NO_PAD;

/// `Aws::LoginCredentials`
pub struct Login {
    session: String,
    /// The Sign-In client's region.
    region: String,
    pub credentials: Option<Credentials>,
    pub expiration: Option<i64>,
}

impl Login {
    /// `region` is the chain's client region; without one, the Sign-In
    /// client's own default (the environment's, the profile's), else
    /// MissingRegionError, as building the client raises it.
    pub async fn new(
        config: &Config,
        session: &str,
        region: Option<String>,
    ) -> Result<Login, AppError> {
        let region = region.ok_or_else(super::aws_credentials::missing_region)?;
        // The Sign-In client, built before the first refresh.
        client_config(config, AwsService::Signin, &region, None)?;
        let mut p = Login {
            session: session.to_string(),
            region,
            credentials: None,
            expiration: None,
        };
        p.refresh(config).await?;
        Ok(p)
    }

    /// `login_cache_file`
    fn cache_file(&self, config: &Config) -> Option<PathBuf> {
        let env = &config.aws_environment;
        let dir = match env.var("AWS_LOGIN_CACHE_DIRECTORY") {
            Some(d) => PathBuf::from(d),
            None => {
                let home = env.var("HOME").filter(|h| !h.is_empty())?;
                PathBuf::from(home).join(".aws").join("login").join("cache")
            }
        };
        let sha: String = Sha256::digest(self.session.trim().as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(dir.join(format!("{sha}.json")))
    }

    /// `read_cached_token` and `validate_cached_token`.
    fn read_cached_token(&self, config: &Config) -> Result<Map<String, Value>, AppError> {
        let failed = || {
            raised(
                "Aws::Errors::InvalidLoginToken",
                &format!(
                    "Failed to load a Login token for login session {}. Please reauthenticate.",
                    self.session
                ),
            )
        };
        let path = self.cache_file(config).ok_or_else(failed)?;
        let raw = match std::fs::read_to_string(&path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(failed()),
            Err(e) => return Err(raised("Errno", &e.to_string())),
        };
        // JSON.load_file's JSON::ParserError is not the Aws::Json::ParseError
        // the SDK rescues: raised as it is.
        let json: Value =
            serde_json::from_str(&raw).map_err(|e| raised("JSON::ParserError", &e.to_string()))?;
        let Value::Object(json) = json else {
            return Err(raised(
                "NoMethodError",
                "undefined method `[]' for the cached login token",
            ));
        };
        let missing = |obj: &Map<String, Value>, fields: &[&str]| -> Vec<String> {
            fields
                .iter()
                .filter(|f| !truthy(obj.get(**f)))
                .map(|f| format!("{f:?}"))
                .collect()
        };
        let m = missing(
            &json,
            &["accessToken", "clientId", "refreshToken", "dpopKey"],
        );
        if !m.is_empty() {
            return Err(raised(
                "ArgumentError",
                &format!(
                    "Cached login token is missing required field(s): [{}]. Please reauthenticate.",
                    m.join(", ")
                ),
            ));
        }
        let access_token = json["accessToken"].as_object().cloned().unwrap_or_default();
        let m = missing(
            &access_token,
            &[
                "accessKeyId",
                "secretAccessKey",
                "sessionToken",
                "accountId",
                "expiresAt",
            ],
        );
        if !m.is_empty() {
            return Err(raised(
                "ArgumentError",
                &format!(
                    "Access token in cached login token is missing required field(s): [{}]. Please reauthenticate.",
                    m.join(", ")
                ),
            ));
        }
        Ok(json)
    }

    /// `update_creds`
    fn update_creds(&mut self, access_token: &Value) -> Result<(), AppError> {
        let field = |k: &str| access_token[k].as_str().map(str::to_string);
        self.credentials = Some(Credentials {
            access_key_id: field("accessKeyId").unwrap_or_default(),
            secret_access_key: field("secretAccessKey").unwrap_or_default(),
            session_token: field("sessionToken"),
        });
        let shown = field("expiresAt").unwrap_or_default();
        self.expiration = Some(parse_time(&shown).ok_or_else(|| {
            raised(
                "ArgumentError",
                &format!("no time information in {shown:?}"),
            )
        })?);
        Ok(())
    }

    pub async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        let mut json = self.read_cached_token(config)?;
        self.update_creds(&json["accessToken"])?;
        if !near_expiration(self.expiration, REFRESH_BEFORE) {
            return Ok(());
        }
        self.attempt_refresh(config, &mut json).await;
        if self
            .expiration
            .is_none_or(|e| e < chrono::Utc::now().timestamp())
        {
            return Err(raised(
                "Aws::Errors::InvalidLoginToken",
                "Login token is invalid and failed to refresh. Please reauthenticate.",
            ));
        }
        Ok(())
    }

    /// `attempt_refresh`: Sign-In's CreateOAuth2Token; an AccessDenied's
    /// reason, or any other failure, warned about.
    async fn attempt_refresh(&mut self, config: &Config, json: &mut Map<String, Value>) {
        if let Err(e) = self.redeem(config, json).await {
            match e {
                Refresh::AccessDenied(reason) => match reason.as_str() {
                    "TOKEN_EXPIRED" => {
                        tracing::warn!("Your session has expired. Please reauthenticate.")
                    }
                    "USER_CREDENTIALS_CHANGED" => tracing::warn!(
                        "Unable to refresh credentials because of a change in your password. Please reauthenticate with your new password."
                    ),
                    "INSUFFICIENT_PERMISSIONS" => tracing::warn!(
                        "Unable to refresh credentials due to insufficient permissions. You may be missing permission for the `CreateOAuth2Token` action."
                    ),
                    _ => {}
                },
                Refresh::Other(message) => {
                    tracing::warn!("Failed to refresh Login token for LoginCredentials: {message}")
                }
            }
        }
    }

    async fn redeem(
        &mut self,
        config: &Config,
        json: &mut Map<String, Value>,
    ) -> Result<(), Refresh> {
        // `signin_client`: the token's signInRegion when it names another.
        let region = match json.get("signInRegion").and_then(Value::as_str) {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => self.region.clone(),
        };
        let resolved = service_endpoint(config, AwsService::Signin, &region, None)
            .map_err(|e| Refresh::Other(e.message))?;
        let endpoint = rest_url(&resolved.url, "/v1/token");
        let dpop_key = json["dpopKey"].as_str().unwrap_or_default();
        let proof = dpop_proof(dpop_key, &htu(&resolved.url)).map_err(Refresh::Other)?;
        let mut body = Map::new();
        body.insert("clientId".into(), json["clientId"].clone());
        body.insert("grantType".into(), "refresh_token".into());
        body.insert("refreshToken".into(), json["refreshToken"].clone());
        let body = Value::Object(body).to_string();
        let resp = rest_json_call(
            config,
            AwsService::Signin,
            reqwest::Method::POST,
            &endpoint,
            &[("DPoP", &proof)],
            Some(&body),
        )
        .await
        .map_err(|e| {
            if e.class == "Aws::Signin::Errors::AccessDeniedException" {
                Refresh::AccessDenied(e.data["error"].as_str().unwrap_or_default().to_string())
            } else {
                Refresh::Other(e.message)
            }
        })?;
        // `parse_resp`
        let out = &resp["accessToken"];
        let expires_in = resp["expiresIn"]
            .as_i64()
            .ok_or_else(|| Refresh::Other("nil can't be coerced into Time".into()))?;
        let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(expires_in))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string();
        let access_token = json
            .entry("accessToken")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(at) = access_token {
            at.insert("accessKeyId".into(), out["accessKeyId"].clone());
            at.insert("secretAccessKey".into(), out["secretAccessKey"].clone());
            at.insert("sessionToken".into(), out["sessionToken"].clone());
            at.insert("expiresAt".into(), expires_at.into());
        }
        json.insert("refreshToken".into(), resp["refreshToken"].clone());
        let access_token = json["accessToken"].clone();
        self.update_creds(&access_token)
            .map_err(|e| Refresh::Other(e.to_string()))?;
        self.update_token_cache(config, json)
            .map_err(|e| Refresh::Other(e.to_string()))
    }

    /// `update_token_cache`: written to a temporary file and moved into
    /// place, mode 0600.
    fn update_token_cache(
        &self,
        config: &Config,
        json: &Map<String, Value>,
    ) -> Result<(), AppError> {
        let Some(path) = self.cache_file(config) else {
            return Ok(());
        };
        let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        let result = std::fs::write(&temp, Value::Object(json.clone()).to_string())
            .and_then(|_| std::fs::rename(&temp, &path))
            .map_err(|e| raised("Errno", &e.to_string()));
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result?;
        set_owner_only(&path)
    }
}

enum Refresh {
    /// Signin::Errors::AccessDeniedException's `error`.
    AccessDenied(String),
    Other(String),
}

/// The DPoP proof's `htu`: `URI.join(endpoint.url, '/v1/token')`, the
/// operation's absolute path replacing the endpoint's (a configured
/// endpoint's own path is not in it, though the request goes there).
/// CreateOAuth2Token sets neither IsOAuthEndpoint nor IsControlPlane, so
/// the endpoint is the Sign-In ruleset's default for the region.
fn htu(endpoint: &str) -> String {
    match reqwest::Url::parse(endpoint).and_then(|u| u.join("/v1/token")) {
        Ok(u) => u.to_string(),
        Err(_) => format!("{endpoint}/v1/token"),
    }
}

/// `dpop_proof`: an ES256 JWT over the request (POST to `endpoint`, now,
/// a fresh jti) with the DPoP key's public half in its header, signed with
/// that key (a SEC1 or PKCS#8 PEM P-256 key, as OpenSSL::PKey.read reads
/// them).
pub fn dpop_proof(dpop_key: &str, endpoint: &str) -> Result<String, String> {
    use p256::ecdsa::signature::Signer;
    use p256::pkcs8::DecodePrivateKey;
    let key = p256::SecretKey::from_sec1_pem(dpop_key)
        .or_else(|_| p256::SecretKey::from_pkcs8_pem(dpop_key))
        .map_err(|_| "Could not parse PKey".to_string())?;
    let public = key.public_key().to_sec1_bytes();
    let (x, y) = (&public[1..33], &public[33..65]);
    let header = format!(
        "{{\"alg\":\"ES256\",\"jwk\":{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}},\"typ\":\"dpop+jwt\"}}",
        B64URL.encode(x),
        B64URL.encode(y)
    );
    let payload = format!(
        "{{\"jti\":{},\"htm\":\"POST\",\"htu\":{},\"iat\":{}}}",
        Value::from(super::aws::uuid_v4()),
        Value::from(endpoint),
        chrono::Utc::now().timestamp()
    );
    let message = format!("{}.{}", B64URL.encode(header), B64URL.encode(payload));
    let signing = p256::ecdsa::SigningKey::from(&key);
    let signature: p256::ecdsa::Signature = signing.sign(message.as_bytes());
    Ok(format!("{message}.{}", B64URL.encode(signature.to_bytes())))
}

/// `login_credentials_from_profile`: a Login for a profile of `cfg` (the
/// credentials or the config file, with the config file read at all)
/// that has login_session.
pub async fn login_from_profile(
    config: &Config,
    config_read: bool,
    cfg: &Parsed,
    profile: &str,
    region: Option<String>,
) -> Result<Option<Login>, AppError> {
    let Some(prof) = cfg.get(profile) else {
        return Ok(None);
    };
    let Some(session) = string(prof, "login_session").filter(|_| config_read) else {
        return Ok(None);
    };
    Ok(Some(Login::new(config, session, region).await?))
}
