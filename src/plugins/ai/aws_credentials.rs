//! The AWS SDK for Ruby's default credential chain, as aws-sdk-core
//! 3.269.0 resolves it for the clients discourse-ai builds without
//! credentials (the STS client that assumes a Bedrock `role_arn`, and a
//! Converse model with neither keys nor an API key):
//! `Aws::CredentialProviderChain` (lib/aws-sdk-core/credential_provider_chain.rb)
//! with no `profile` or static keys in the client config, so in order:
//!
//! 1. the environment (AWS_ACCESS_KEY_ID ...; aws::AwsEnvironment),
//! 2. web identity: AWS_ROLE_ARN with AWS_WEB_IDENTITY_TOKEN_FILE, else
//!    the profile's `role_arn` with `web_identity_token_file` in the
//!    config file (`Aws::AssumeRoleWebIdentityCredentials`,
//!    assume_role_web_identity_credentials.rb: STS's unsigned
//!    AssumeRoleWithWebIdentity),
//! 3. IAM Identity Center (SSO): the profile's `sso_account_id` or
//!    `sso_role_name` (`Aws::SSOCredentials`, aws_sso.rs),
//! 4. the profile's role (`role_arn` with `source_profile` or
//!    `credential_source`, `SharedConfig#assume_role_credentials_from_config`
//!    in shared_config.rb, source profiles chained),
//! 5. the profile's static keys (`Aws::SharedCredentials`,
//!    shared_credentials.rb),
//! 6. `aws login` sessions: the profile's `login_session`
//!    (`Aws::LoginCredentials`, aws_login.rs),
//! 7. the profile's `credential_process` (`Aws::ProcessCredentials`,
//!    process_credentials.rb),
//! 8. ECS container credentials when AWS_CONTAINER_CREDENTIALS_RELATIVE_URI
//!    or _FULL_URI is set (`Aws::ECSCredentials`, ecs_credentials.rb), else
//!    the EC2 instance metadata service unless AWS_EC2_METADATA_DISABLED
//!    is `true` (`Aws::InstanceProfileCredentials`,
//!    instance_profile_credentials.rb), both with the chain's one second
//!    timeouts and no retries.
//!
//! The profile is AWS_PROFILE, else AWS_DEFAULT_PROFILE, else `default`;
//! the files are aws_shared_config.rs's. A provider is taken when it has
//! credentials (`set?`); the errors the SDK raises while building one (a
//! missing web identity token file, an STS error, a profile that names a
//! missing source profile, a bad credential process, an expired SSO
//! token) are raised here too, and no provider at all leaves the client
//! without credentials, which its signer refuses
//! (`Aws::Errors::MissingCredentialsError`).
//!
//! Rails builds a client, and so a chain, for each request (for each
//! LlmModel instance with a role). Here the provider the chain settles on
//! is kept per environment and region and refreshes itself as the SDK's
//! object does (`Aws::RefreshingCredentials`, refreshing_credentials.rb):
//! five minutes before an expiration (every time when there is none) the
//! caller waits for the refresh; ten minutes before, a provider that
//! refreshes in the background (web identity, an assumed role, SSO, aws
//! login) hands out what it has while one refresh runs on its own task.
//! A profile role's source provider is kept the same way, so when the
//! role refreshes and its source is inside its own ten minute window, the
//! source's background refresh starts too, as the STS client's signer
//! starts it. So the instance metadata service and STS are not asked on
//! every request; a kept provider left without credentials is dropped and
//! the chain resolved again, as Rails' next client would.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::aws::{
    AwsEnvironment, Credentials, REFRESH_BEFORE, REFRESH_IN_BACKGROUND_BEFORE, near_expiration,
    sts_call, sts_credentials,
};
use super::aws_login::{Login, login_from_profile};
use super::aws_shared_config::{SharedConfig, shared_config, string};
use super::aws_sso::{Sso, sso_from_profile};
use crate::AppError;
use crate::config::Config;

/// `CORE_GEM_VERSION`, in the metadata service's User-Agent.
const CORE_GEM_VERSION: &str = "3.269.0";
const METADATA_PATH_BASE: &str = "/latest/meta-data/iam/security-credentials/";
const METADATA_TOKEN_PATH: &str = "/latest/api/token";
const TOKEN_TTL: u64 = 21_600;

/// An error the SDK raises, by its class.
pub(super) fn raised(class: &str, message: &str) -> AppError {
    AppError::from(std::io::Error::other(format!("{class}: {message}")))
}

/// `Aws::Errors::MissingCredentialsError`, what the signer raises for a
/// client the chain left without credentials.
pub fn missing_credentials() -> AppError {
    raised(
        "Aws::Errors::MissingCredentialsError",
        "unable to sign request without credentials set",
    )
}

/// `Aws::Errors::MissingRegionError`
pub fn missing_region() -> AppError {
    raised(
        "Aws::Errors::MissingRegionError",
        "No region was provided. Configure the `:region` option or export the region name to ENV['AWS_REGION']",
    )
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// `Time.iso8601`
fn iso8601(s: &str) -> Result<i64, AppError> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| t.timestamp())
        .map_err(|_| raised("ArgumentError", &format!("invalid xmlschema format: {s:?}")))
}

/// `Kernel.sleep(1.2**num_failures)`, the metadata providers' backoff.
async fn backoff(failures: u32) {
    tokio::time::sleep(Duration::from_secs_f64(1.2f64.powi(failures as i32))).await;
}

/// `rand(300..360)` seconds from now: how long the metadata service's
/// last credentials are kept when it gives none.
fn extension() -> Instant {
    use rand::Rng;
    Instant::now() + Duration::from_secs(rand::thread_rng().gen_range(300..=360))
}

fn warn_expired_credentials() {
    tracing::warn!(
        "Attempting credential expiration extension due to a credential service availability issue. A refresh of these credentials will be attempted again in 5 minutes."
    );
}

/// `Base64.strict_encode64(SecureRandom.uuid)`, the web identity's session
/// name when none is given.
fn session_name() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(super::aws::uuid_v4())
}

/// The profile the chain reads: AWS_PROFILE, AWS_DEFAULT_PROFILE or
/// `default` (`determine_profile_name`).
fn profile_name(env: &AwsEnvironment) -> String {
    env.var("AWS_PROFILE")
        .or_else(|| env.var("AWS_DEFAULT_PROFILE"))
        .unwrap_or("default")
        .to_string()
}

/// An STS client's region when none is given (`RegionalEndpoint`'s
/// `resolve_region`): AWS_REGION, AMAZON_REGION, AWS_DEFAULT_REGION (the
/// first set; empty is none), else the profile's `region`.
pub(super) fn default_region(
    env: &AwsEnvironment,
    shared: &SharedConfig,
    profile: Option<&str>,
) -> Option<String> {
    let from_env = ["AWS_REGION", "AMAZON_REGION", "AWS_DEFAULT_REGION"]
        .iter()
        .find_map(|k| env.var(k))
        .filter(|r| !r.is_empty());
    from_env
        .map(str::to_string)
        .or_else(|| shared.config_value(profile.unwrap_or(&shared.profile_name), "region"))
}

/// A provider the chain settled on, with what it keeps between calls.
enum Provider {
    /// The profile's static keys, or `credential_source = Environment`'s.
    Static(Option<Credentials>),
    WebIdentity(WebIdentity),
    AssumeRole(Box<AssumeRole>),
    Sso(Box<Sso>),
    Login(Box<Login>),
    Process(Process),
    Ecs(Ecs),
    Imds(Imds),
}

impl Provider {
    /// The credentials it holds now, when `set?`.
    fn current(&self) -> Option<Credentials> {
        match self {
            Provider::Static(c) => c.clone(),
            Provider::WebIdentity(p) => p.credentials.clone(),
            Provider::AssumeRole(p) => p.credentials.clone(),
            Provider::Sso(p) => p.credentials.clone(),
            Provider::Login(p) => p.credentials.clone(),
            Provider::Process(p) => p.credentials.clone(),
            Provider::Ecs(p) => p.credentials.clone(),
            Provider::Imds(p) => p.credentials.clone(),
        }
        .filter(|c| !c.access_key_id.is_empty() && !c.secret_access_key.is_empty())
    }

    fn expiration(&self) -> Option<i64> {
        match self {
            Provider::Static(_) => None,
            Provider::WebIdentity(p) => p.expiration,
            Provider::AssumeRole(p) => p.expiration,
            Provider::Sso(p) => p.expiration,
            Provider::Login(p) => p.expiration,
            Provider::Process(p) => p.expiration,
            Provider::Ecs(p) => p.expiration,
            Provider::Imds(p) => p.expiration,
        }
    }

    /// `@async_refresh`: the providers that refresh in the background
    /// ten minutes before their expiration.
    fn async_refresh(&self) -> bool {
        matches!(
            self,
            Provider::WebIdentity(_)
                | Provider::AssumeRole(_)
                | Provider::Sso(_)
                | Provider::Login(_)
        )
    }

    /// Whether `#credentials` refreshes before handing them out: within
    /// five minutes of the expiration, or always without one (a process's
    /// never without one; static keys never).
    fn sync_due(&self) -> bool {
        match self {
            Provider::Static(_) => false,
            Provider::Process(p) => p
                .expiration
                .is_some_and(|e| now() + REFRESH_BEFORE.as_secs() as i64 > e),
            p => near_expiration(p.expiration(), REFRESH_BEFORE),
        }
    }

    /// Whether a background refresh is due: a provider that refreshes in
    /// the background, within ten minutes of its expiration.
    fn background_due(&self) -> bool {
        self.async_refresh() && near_expiration(self.expiration(), REFRESH_IN_BACKGROUND_BEFORE)
    }

    /// `#refresh`
    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        match self {
            Provider::Static(_) => Ok(()),
            Provider::WebIdentity(p) => p.refresh(config).await,
            Provider::AssumeRole(p) => Box::pin(p.refresh(config)).await,
            Provider::Sso(p) => p.refresh(config).await,
            Provider::Login(p) => p.refresh(config).await,
            Provider::Process(p) => p.refresh().await,
            Provider::Ecs(p) => p.refresh(config).await,
            Provider::Imds(p) => p.refresh(config).await,
        }
    }

    /// `#credentials`: refreshed first when near its expiration.
    async fn credentials(&mut self, config: &Config) -> Result<Option<Credentials>, AppError> {
        if self.sync_due() {
            self.refresh(config).await?;
        }
        Ok(self.current())
    }
}

/// The provider kept for an environment and region.
#[derive(Default)]
struct Kept {
    provider: tokio::sync::Mutex<Option<Provider>>,
    /// A provider that refreshes in the background: its credentials and
    /// expiration, handed out without waiting on a refresh under way.
    handed_out: Mutex<Option<(Credentials, Option<i64>)>>,
    /// A background refresh is under way (`@mutex.locked?`).
    refreshing: AtomicBool,
}

type Slot = Arc<Kept>;
/// The provider kept per environment and region.
type KeptBy = HashMap<(u64, Option<String>), Slot>;
static KEPT: LazyLock<Mutex<KeptBy>> = LazyLock::new(Mutex::default);

impl Kept {
    /// A provider just built, kept.
    fn holding(provider: Provider) -> Arc<Kept> {
        let mut kept = Kept::default();
        kept.note(&provider);
        *kept.provider.get_mut() = Some(provider);
        Arc::new(kept)
    }

    /// `refresh_if_near_expiration!`'s fast branch: outside the five
    /// minute window, a background provider's credentials, handed out
    /// without waiting on its lock (a refresh started inside the ten).
    fn handed_out(self: &Arc<Self>, config: &Config) -> Option<Credentials> {
        let (credentials, expiration) = self.handed_out.lock().ok().and_then(|h| h.clone())?;
        if near_expiration(expiration, REFRESH_BEFORE) {
            return None;
        }
        if near_expiration(expiration, REFRESH_IN_BACKGROUND_BEFORE) {
            self.refresh_in_background(config);
        }
        Some(credentials)
    }

    /// `#credentials` of the held provider: refreshed first within five
    /// minutes of its expiration, a background refresh started within ten.
    async fn credentials_of(
        self: &Arc<Self>,
        provider: &mut Provider,
        config: &Config,
    ) -> Result<Option<Credentials>, AppError> {
        let credentials = provider.credentials(config).await?;
        self.note(provider);
        if credentials.is_some() && provider.background_due() && !provider.sync_due() {
            self.refresh_in_background(config);
        }
        Ok(credentials)
    }

    /// `#credentials`, as a client signing with the provider asks for
    /// them (an assumed role's STS client, of its source).
    async fn credentials(
        self: &Arc<Self>,
        config: &Config,
    ) -> Result<Option<Credentials>, AppError> {
        if let Some(credentials) = self.handed_out(config) {
            return Ok(Some(credentials));
        }
        let mut held = self.provider.lock().await;
        match held.as_mut() {
            Some(provider) => self.credentials_of(provider, config).await,
            None => Ok(None),
        }
    }

    /// What the provider holds now, for the callers that don't wait.
    fn note(&self, provider: &Provider) {
        let shown = provider
            .async_refresh()
            .then(|| provider.current().map(|c| (c, provider.expiration())))
            .flatten();
        if let Ok(mut h) = self.handed_out.lock() {
            *h = shown;
        }
    }

    /// `refresh_if_near_expiration!`'s background branch: one refresh on
    /// its own task, the credentials handed out meanwhile; a failure
    /// logged (Ruby's thread dies with it), the next call trying again.
    fn refresh_in_background(self: &Arc<Self>, config: &Config) {
        if self.refreshing.swap(true, Ordering::SeqCst) {
            return;
        }
        let slot = self.clone();
        let config = config.clone();
        tokio::spawn(async move {
            {
                let mut held = slot.provider.lock().await;
                if let Some(provider) = held.as_mut()
                    && provider.background_due()
                    && !provider.sync_due()
                {
                    match provider.refresh(&config).await {
                        Ok(()) => slot.note(provider),
                        Err(e) => tracing::warn!("background refresh of AWS credentials: {e}"),
                    }
                }
            }
            slot.refreshing.store(false, Ordering::SeqCst);
        });
    }
}

/// The credentials the SDK's default chain gives a client in `region`:
/// None when no provider has any (the client's signer then raises
/// MissingCredentialsError); a provider's error as the SDK raises it.
pub async fn resolve(
    config: &Config,
    region: Option<&str>,
) -> Result<Option<Credentials>, AppError> {
    let env = &config.aws_environment;
    if let Some(credentials) = env.credentials() {
        return Ok(Some(credentials));
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    env.hash(&mut hasher);
    let key = (hasher.finish(), region.map(str::to_string));
    let slot = KEPT
        .lock()
        .map(|mut kept| kept.entry(key).or_default().clone())
        .unwrap_or_default();
    if let Some(credentials) = slot.handed_out(config) {
        return Ok(Some(credentials));
    }
    let mut held = slot.provider.lock().await;
    if let Some(provider) = held.as_mut() {
        if let Some(credentials) = slot.credentials_of(provider, config).await? {
            return Ok(Some(credentials));
        }
        *held = None;
    }
    let Some(provider) = chain(config, region).await? else {
        slot.note(&Provider::Static(None));
        return Ok(None);
    };
    let credentials = provider.current();
    slot.note(&provider);
    if provider.background_due() && !provider.sync_due() {
        slot.refresh_in_background(config);
    }
    *held = Some(provider);
    Ok(credentials)
}

/// `CredentialProviderChain#resolve` after the environment's provider:
/// the first provider with credentials.
async fn chain(config: &Config, region: Option<&str>) -> Result<Option<Provider>, AppError> {
    let env = &config.aws_environment;
    let shared = shared_config(env);
    let profile = profile_name(env);
    let take = |p: Provider| p.current().is_some().then_some(p);

    // assume_role_web_identity_credentials
    if let (Some(role_arn), Some(token_file)) = (
        env.var("AWS_ROLE_ARN"),
        env.var("AWS_WEB_IDENTITY_TOKEN_FILE"),
    ) {
        let p = WebIdentity::new(
            config,
            &shared,
            role_arn,
            token_file,
            env.var("AWS_ROLE_SESSION_NAME"),
            region,
        )
        .await?;
        if let Some(p) = take(Provider::WebIdentity(p)) {
            return Ok(Some(p));
        }
    } else if shared.config_enabled {
        // With no profile in the client config, SharedConfig's own
        // (AWS_PROFILE or `default`).
        let own = shared.profile_name.clone();
        if let Some(p) = web_identity_from_config(config, &shared, &own, region).await?
            && let Some(p) = take(Provider::WebIdentity(p))
        {
            return Ok(Some(p));
        }
    }

    // sso_credentials
    if shared.config_enabled
        && let Some(p) = sso_from_config(config, &shared, &profile).await?
        && let Some(p) = take(p)
    {
        return Ok(Some(p));
    }

    // assume_role_credentials
    if shared.config_enabled {
        let mut opts = RoleOpts {
            region: region.map(str::to_string),
            ..RoleOpts::default()
        };
        if let Some(p) = assume_role_from_config(config, &shared, &profile, &mut opts).await?
            && let Some(p) = take(p)
        {
            return Ok(Some(p));
        }
    }

    // shared_credentials (NoSuchProfileError rescued)
    if let Ok(Some(c)) = shared.credentials(&profile) {
        return Ok(Some(Provider::Static(Some(c))));
    }

    // login_credentials
    if shared.config_enabled
        && let Some(p) = login_from_config(config, &shared, &profile, region).await?
        && let Some(p) = take(p)
    {
        return Ok(Some(p));
    }

    // process_credentials
    if shared.config_enabled
        && let Some(command) = shared.config_value(&profile, "credential_process")
    {
        let p = Process::new(command).await?;
        if let Some(p) = take(Provider::Process(p)) {
            return Ok(Some(p));
        }
    }

    // instance_profile_credentials
    if env.var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
        || env.var("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some()
    {
        let p = Ecs::new(config, Ecs::CHAIN).await?;
        return Ok(take(Provider::Ecs(p)));
    }
    let disabled = env
        .var("AWS_EC2_METADATA_DISABLED")
        .unwrap_or("false")
        .eq_ignore_ascii_case("true");
    if !disabled {
        let p = Imds::new(config, &shared, &profile).await?;
        return Ok(take(Provider::Imds(p)));
    }
    Ok(None)
}

/// `sso_credentials_from_config`: the credentials file's profile, then
/// the config file's (a profile is only read for SSO when the config file
/// was).
async fn sso_from_config(
    config: &Config,
    shared: &SharedConfig,
    profile: &str,
) -> Result<Option<Provider>, AppError> {
    let read = shared.parsed_config.is_some();
    if let Some(p) = sso_from_profile(config, read, &shared.parsed_credentials, profile).await? {
        return Ok(Some(Provider::Sso(Box::new(p))));
    }
    if let Some(parsed) = &shared.parsed_config
        && let Some(p) = sso_from_profile(config, read, parsed, profile).await?
    {
        return Ok(Some(Provider::Sso(Box::new(p))));
    }
    Ok(None)
}

/// `login_credentials_from_config`: the credentials file's profile, then
/// the config file's, with the client's region (the Sign-In client's own
/// default without one).
async fn login_from_config(
    config: &Config,
    shared: &SharedConfig,
    profile: &str,
    region: Option<&str>,
) -> Result<Option<Provider>, AppError> {
    let read = shared.parsed_config.is_some();
    let region = region
        .map(str::to_string)
        .or_else(|| default_region(&config.aws_environment, shared, None));
    let files = std::iter::once(&shared.parsed_credentials).chain(shared.parsed_config.as_ref());
    for parsed in files {
        if let Some(p) = login_from_profile(config, read, parsed, profile, region.clone()).await? {
            return Ok(Some(Provider::Login(Box::new(p))));
        }
    }
    Ok(None)
}

/// `assume_role_web_identity_credentials_from_config`: the config file's
/// profile with `role_arn` and `web_identity_token_file`.
async fn web_identity_from_config(
    config: &Config,
    shared: &SharedConfig,
    profile: &str,
    region: Option<&str>,
) -> Result<Option<WebIdentity>, AppError> {
    let Some(entry) = shared.in_config(profile) else {
        return Ok(None);
    };
    let (Some(file), Some(role_arn)) = (
        string(entry, "web_identity_token_file"),
        string(entry, "role_arn"),
    ) else {
        return Ok(None);
    };
    let p = WebIdentity::new(
        config,
        shared,
        role_arn,
        file,
        string(entry, "role_session_name"),
        region,
    )
    .await?;
    Ok(Some(p))
}

/// `Aws::AssumeRoleWebIdentityCredentials`: STS's AssumeRoleWithWebIdentity
/// (unsigned) with the token file's contents, read at each refresh.
struct WebIdentity {
    role_arn: String,
    token_file: String,
    session_name: String,
    region: String,
    credentials: Option<Credentials>,
    expiration: Option<i64>,
}

impl WebIdentity {
    async fn new(
        config: &Config,
        shared: &SharedConfig,
        role_arn: &str,
        token_file: &str,
        session_name: Option<&str>,
        region: Option<&str>,
    ) -> Result<WebIdentity, AppError> {
        let region = match region {
            Some(r) => r.to_string(),
            None => {
                default_region(&config.aws_environment, shared, None).ok_or_else(missing_region)?
            }
        };
        let mut p = WebIdentity {
            role_arn: role_arn.to_string(),
            token_file: token_file.to_string(),
            session_name: session_name
                .map(str::to_string)
                .unwrap_or_else(self::session_name),
            region,
            credentials: None,
            expiration: None,
        };
        p.refresh(config).await?;
        Ok(p)
    }

    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        // `_token_from_file`: the whole file, as it is.
        let token = match std::fs::read_to_string(&self.token_file) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(raised(
                    "Aws::Errors::MissingWebIdentityTokenFile",
                    "Missing :web_identity_token_file parameter or invalid file path provided for Aws::AssumeRoleWebIdentityCredentials provider",
                ));
            }
            Err(e) => return Err(raised("Errno", &e.to_string())),
        };
        let xml = sts_call(
            config,
            &self.region,
            None,
            "AssumeRoleWithWebIdentity",
            &[
                ("RoleArn", &self.role_arn),
                ("RoleSessionName", &self.session_name),
                ("WebIdentityToken", &token),
            ],
            None,
        )
        .await?;
        let (credentials, expiration) = sts_credentials(&xml, "AssumeRoleWithWebIdentity")?;
        self.credentials = Some(credentials);
        self.expiration = expiration;
        Ok(())
    }
}

/// What `assume_role_from_profile` carries between the files and down a
/// chain of source profiles.
#[derive(Default)]
struct RoleOpts {
    source_profile: Option<String>,
    region: Option<String>,
    visited: Option<HashSet<String>>,
}

/// `assume_role_credentials_from_config`: the credentials file's profile,
/// then the config file's.
async fn assume_role_from_config(
    config: &Config,
    shared: &SharedConfig,
    profile: &str,
    opts: &mut RoleOpts,
) -> Result<Option<Provider>, AppError> {
    if let Some(p) = Box::pin(assume_role_from_profile(
        config,
        shared,
        shared.in_credentials(profile),
        profile,
        opts,
    ))
    .await?
    {
        return Ok(Some(p));
    }
    if shared.parsed_config.is_some() {
        return Box::pin(assume_role_from_profile(
            config,
            shared,
            shared.in_config(profile),
            profile,
            opts,
        ))
        .await;
    }
    Ok(None)
}

/// `assume_role_from_profile`
async fn assume_role_from_profile(
    config: &Config,
    shared: &SharedConfig,
    prof_cfg: Option<&super::aws_shared_config::Profile>,
    profile: &str,
    opts: &mut RoleOpts,
) -> Result<Option<Provider>, AppError> {
    let Some(prof_cfg) = prof_cfg else {
        return Ok(None);
    };
    if opts.source_profile.is_none() {
        opts.source_profile = string(prof_cfg, "source_profile").map(str::to_string);
    }
    let credential_source = string(prof_cfg, "credential_source");
    let source = match (&opts.source_profile, credential_source) {
        (Some(_), Some(_)) => {
            return Err(raised(
                "Aws::Errors::CredentialSourceConflictError",
                &format!(
                    "Profile {profile} has a source_profile, and a credential_source. For assume role credentials, must provide only source_profile or credential_source, not both."
                ),
            ));
        }
        (Some(source_profile), None) => {
            let source_profile = source_profile.clone();
            opts.visited.get_or_insert_with(HashSet::new);
            match resolve_source_profile(config, shared, &source_profile, opts).await? {
                Some(provider) => {
                    opts.visited = None;
                    (provider, Some(source_profile))
                }
                None => {
                    return Err(raised(
                        "Aws::Errors::NoSourceProfileError",
                        &format!(
                            "Profile {profile} has a role_arn, and source_profile, but the source_profile does not have credentials."
                        ),
                    ));
                }
            }
        }
        (None, Some(credential_source)) => {
            let provider = credentials_from_source(config, shared, credential_source).await?;
            // The STS client has no profile of its own: SharedConfig's.
            (provider, None)
        }
        (None, None) => {
            if string(prof_cfg, "role_arn").is_some() {
                return Err(raised(
                    "Aws::Errors::NoSourceProfileError",
                    &format!("Profile {profile} has a role_arn, but no source_profile."),
                ));
            }
            return Ok(None);
        }
    };
    let (source, sts_profile) = source;
    opts.source_profile = None;
    let region = match &opts.region {
        Some(r) => r.clone(),
        None => default_region(&config.aws_environment, shared, sts_profile.as_deref())
            .ok_or_else(missing_region)?,
    };
    let mut params = Vec::new();
    let mut put = |name: &str, key: &str, default: Option<&str>| {
        if let Some(v) = string(prof_cfg, key).or(default) {
            params.push((name.to_string(), v.to_string()));
        }
    };
    put("RoleArn", "role_arn", None);
    put(
        "RoleSessionName",
        "role_session_name",
        Some("default_session"),
    );
    put("DurationSeconds", "duration_seconds", None);
    put("ExternalId", "external_id", None);
    put("SerialNumber", "mfa_serial", None);
    if !params.iter().any(|(k, _)| k == "RoleArn") {
        return Err(raised(
            "ArgumentError",
            "missing required parameter params[:role_arn]",
        ));
    }
    let mut p = AssumeRole {
        source: Kept::holding(source),
        params,
        region,
        sts_profile,
        credentials: None,
        expiration: None,
    };
    p.refresh(config).await?;
    Ok(Some(Provider::AssumeRole(Box::new(p))))
}

/// `resolve_source_profile`: the source profile's static keys, its own
/// role, its web identity, its credential process, its IAM Identity
/// Center role.
async fn resolve_source_profile(
    config: &Config,
    shared: &SharedConfig,
    profile: &str,
    opts: &mut RoleOpts,
) -> Result<Option<Provider>, AppError> {
    if let Some(visited) = opts.visited.as_mut() {
        if visited.contains(profile) {
            return Err(raised(
                "Aws::Errors::SourceProfileCircularReferenceError",
                "Aws::Errors::SourceProfileCircularReferenceError",
            ));
        }
        visited.insert(profile.to_string());
    }
    let profile_config = shared.in_credentials(profile).or_else(|| {
        if shared.config_enabled {
            shared.in_config(profile)
        } else {
            None
        }
    });
    let no_such_profile = |m: String| raised("Aws::Errors::NoSuchProfileError", &m);
    if let Some(c) = shared.credentials(profile).map_err(no_such_profile)? {
        return Ok(Some(Provider::Static(Some(c))));
    }
    if profile_config.is_some_and(|p| string(p, "source_profile").is_some()) {
        opts.source_profile = None;
        let mut nested = RoleOpts {
            source_profile: None,
            region: opts.region.clone(),
            visited: opts.visited.take(),
        };
        let found = assume_role_from_config(config, shared, profile, &mut nested).await?;
        opts.visited = nested.visited;
        return Ok(found);
    }
    let region = opts.region.as_deref();
    if let Some(p) = web_identity_from_config(config, shared, profile, region).await? {
        let p = Provider::WebIdentity(p);
        return Ok(p.current().is_some().then_some(p));
    }
    shared
        .validate_profile_exists(profile)
        .map_err(no_such_profile)?;
    if let Some(command) = shared.config_value(profile, "credential_process") {
        let p = Provider::Process(Process::new(command).await?);
        return Ok(p.current().is_some().then_some(p));
    }
    if let Some(p) = Box::pin(sso_from_config(config, shared, profile)).await? {
        return Ok(p.current().is_some().then_some(p));
    }
    Ok(None)
}

/// `credentials_from_source`: a role's `credential_source`.
async fn credentials_from_source(
    config: &Config,
    shared: &SharedConfig,
    credential_source: &str,
) -> Result<Provider, AppError> {
    let env = &config.aws_environment;
    match credential_source {
        "Ec2InstanceMetadata" => Ok(Provider::Imds(
            Imds::new(config, shared, &profile_name(env)).await?,
        )),
        "EcsContainer" => Ok(Provider::Ecs(Ecs::new(config, Ecs::DEFAULT).await?)),
        "Environment" => {
            // Only the AWS_ names, unlike the chain's provider.
            let key = env.var("AWS_ACCESS_KEY_ID").filter(|k| !k.is_empty());
            let secret = env.var("AWS_SECRET_ACCESS_KEY").filter(|k| !k.is_empty());
            Ok(Provider::Static(key.zip(secret).map(|(k, s)| {
                Credentials {
                    access_key_id: k.to_string(),
                    secret_access_key: s.to_string(),
                    session_token: env.var("AWS_SESSION_TOKEN").map(str::to_string),
                }
            })))
        }
        other => Err(raised(
            "Aws::Errors::InvalidCredentialSourceError",
            &format!("Unsupported credential_source: {other}"),
        )),
    }
}

/// `Aws::AssumeRoleCredentials` built from a profile: STS's AssumeRole
/// signed with the source's credentials, refreshed as they near expiry.
/// The source is asked as the STS client's signer asks it
/// (`credentials_provider.credentials`): refreshed first within five
/// minutes of its expiration and, when it refreshes in the background
/// (web identity, an assumed role, SSO, aws login), handed out within
/// ten while a refresh of its own runs.
struct AssumeRole {
    source: Arc<Kept>,
    params: Vec<(String, String)>,
    region: String,
    /// The STS client's profile: the source profile, when there is one.
    sts_profile: Option<String>,
    credentials: Option<Credentials>,
    expiration: Option<i64>,
}

impl AssumeRole {
    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        let Some(base) = Box::pin(self.source.credentials(config)).await? else {
            return Err(missing_credentials());
        };
        let params: Vec<(&str, &str)> = self
            .params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let xml = sts_call(
            config,
            &self.region,
            self.sts_profile.as_deref(),
            "AssumeRole",
            &params,
            Some(&base),
        )
        .await?;
        let (credentials, expiration) = sts_credentials(&xml, "AssumeRole")?;
        self.credentials = Some(credentials);
        self.expiration = expiration;
        Ok(())
    }
}

/// `Aws::ProcessCredentials`: the profile's `credential_process` run (as
/// `system` runs a command line, through the shell), its standard output
/// the credentials (format version 1).
struct Process {
    command: String,
    credentials: Option<Credentials>,
    expiration: Option<i64>,
}

impl Process {
    async fn new(command: String) -> Result<Process, AppError> {
        let mut p = Process {
            command,
            credentials: None,
            expiration: None,
        };
        p.refresh().await?;
        Ok(p)
    }

    async fn refresh(&mut self) -> Result<(), AppError> {
        let invalid = |m: &str| raised("Aws::Errors::InvalidProcessCredentialsPayload", m);
        let output = tokio::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&self.command)
            .stdin(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .output()
            .await;
        let output = match output {
            Ok(o) if o.status.success() => o,
            _ => {
                return Err(invalid(
                    "credential_process provider failure, the credential process had non zero exit status and failed to provide credentials",
                ));
            }
        };
        let json: Value =
            serde_json::from_slice(&output.stdout).map_err(|_| invalid("Invalid JSON response"))?;
        let version = &json["Version"];
        if version != 1 {
            let shown = match version {
                Value::Null => String::new(),
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            return Err(invalid(&format!(
                "Invalid version {shown} for credentials payload"
            )));
        }
        let field = |k: &str| json[k].as_str().map(str::to_string);
        let expiration = match json["Expiration"].as_str() {
            Some(e) => Some(iso8601(e)?),
            None => None,
        };
        let credentials = match (field("AccessKeyId"), field("SecretAccessKey")) {
            (Some(k), Some(s)) if !k.is_empty() && !s.is_empty() => Credentials {
                access_key_id: k,
                secret_access_key: s,
                session_token: field("SessionToken"),
            },
            _ => return Err(invalid("Invalid payload for JSON credentials version 1")),
        };
        self.credentials = Some(credentials);
        self.expiration = expiration;
        Ok(())
    }
}

/// An HTTP client with the providers' open and read timeouts.
fn http_client(open: u64, read: u64) -> Result<reqwest::Client, AppError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(open))
        .read_timeout(Duration::from_secs(read))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| raised("Aws::Errors", &e.to_string()))
}

/// `host[:port]` for a URL, the port left out when it is the scheme's.
fn authority(host: &str, port: u16, scheme: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    match (scheme, port) {
        ("http", 80) | ("https", 443) => host,
        _ => format!("{host}:{port}"),
    }
}

/// What an ECS credentials request ends in, before `get_credentials`
/// rescues it.
enum EcsFailure {
    /// TokenFileReadError, InvalidTokenError: raised.
    Raised(AppError),
    /// NETWORK_ERRORS (timeouts, refused connections, a non-200): retried.
    Network(String),
    /// Anything else: rescued at once.
    Other(String),
}

/// `Aws::ECSCredentials`
struct Ecs {
    url: String,
    retries: u32,
    open_timeout: u64,
    read_timeout: u64,
    credentials: Option<Credentials>,
    expiration: Option<i64>,
}

/// An ECSCredentials' options: retries and timeouts.
#[derive(Clone, Copy)]
struct EcsOptions {
    retries: u32,
    timeout: u64,
}

impl Ecs {
    /// The chain's: `instance_profile_credentials_retries` (0) and
    /// `_timeout` (1 s).
    const CHAIN: EcsOptions = EcsOptions {
        retries: 0,
        timeout: 1,
    };
    /// `ECSCredentials.new` with no options (`credential_source =
    /// EcsContainer`): five retries, five second timeouts.
    const DEFAULT: EcsOptions = EcsOptions {
        retries: 5,
        timeout: 5,
    };

    async fn new(config: &Config, options: EcsOptions) -> Result<Ecs, AppError> {
        let env = &config.aws_environment;
        let url = if let Some(path) = env.var("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI") {
            format!("http://169.254.170.2{path}")
        } else if let Some(endpoint) = env.var("AWS_CONTAINER_CREDENTIALS_FULL_URI") {
            full_uri(endpoint).await?
        } else {
            return Err(raised(
                "ArgumentError",
                "Cannot instantiate an ECS Credential Provider without a credential path or endpoint.",
            ));
        };
        let mut p = Ecs {
            url,
            retries: options.retries,
            open_timeout: options.timeout,
            read_timeout: options.timeout,
            credentials: None,
            expiration: None,
        };
        p.refresh(config).await?;
        Ok(p)
    }

    /// `refresh`: the answer parsed, a bad one fetched again three times.
    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        let mut failures = 0;
        let c = loop {
            let body = self.get_credentials(config).await?;
            match serde_json::from_str::<Value>(&body) {
                Ok(v) if v.is_object() => break v,
                _ if failures < 3 => {
                    backoff(failures).await;
                    failures += 1;
                }
                _ => {
                    return Err(raised(
                        "Aws::Errors::MetadataParserError",
                        "Failed to parse metadata service response.",
                    ));
                }
            }
        };
        let field = |k: &str| c[k].as_str().map(str::to_string);
        self.credentials = match (field("AccessKeyId"), field("SecretAccessKey")) {
            (Some(k), Some(s)) => Some(Credentials {
                access_key_id: k,
                secret_access_key: s,
                session_token: field("Token"),
            }),
            _ => None,
        };
        self.expiration = match c["Expiration"].as_str() {
            Some(e) => Some(iso8601(e)?),
            None => None,
        };
        Ok(())
    }

    /// `get_credentials`: the answer's body, `{}` when it failed (after
    /// the retries for network errors); a bad authorization token raised.
    async fn get_credentials(&self, config: &Config) -> Result<String, AppError> {
        let mut failures = 0;
        loop {
            match self.http_get(config).await {
                Ok(body) => return Ok(body),
                Err(EcsFailure::Raised(e)) => return Err(e),
                Err(EcsFailure::Network(_)) if failures < self.retries => {
                    backoff(failures).await;
                    failures += 1;
                }
                Err(EcsFailure::Network(m) | EcsFailure::Other(m)) => {
                    tracing::warn!("Error retrieving ECS Credentials: {m}");
                    return Ok("{}".into());
                }
            }
        }
    }

    async fn http_get(&self, config: &Config) -> Result<String, EcsFailure> {
        let client = http_client(self.open_timeout, self.read_timeout)
            .map_err(|e| EcsFailure::Other(e.to_string()))?;
        let target =
            crate::plugins::ai::completions::endpoints::base::remap_host(config, &self.url);
        let mut request = client.get(&target);
        if let Some(token) = authorization_token(&config.aws_environment)? {
            request = request.header("Authorization", token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| EcsFailure::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| EcsFailure::Network(e.to_string()))?;
        if status != 200 {
            let mut m = format!("HTTP {status}");
            if !body.is_empty() {
                m.push_str(&format!(": {body}"));
            }
            return Err(EcsFailure::Network(m));
        }
        Ok(body)
    }
}

/// `fetch_authorization_token`: AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE's
/// contents (stripped), else AWS_CONTAINER_AUTHORIZATION_TOKEN; one with
/// a CRLF refused.
fn authorization_token(env: &AwsEnvironment) -> Result<Option<String>, EcsFailure> {
    let token = if let Some(path) = env.var("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE") {
        match std::fs::read_to_string(path) {
            Ok(t) => Some(t.trim().to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(EcsFailure::Raised(raised(
                    "Aws::ECSCredentials::TokenFileReadError",
                    &format!(
                        "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE is set but the file doesn't exist: {path}"
                    ),
                )));
            }
            Err(e) => return Err(EcsFailure::Other(e.to_string())),
        }
    } else {
        env.var("AWS_CONTAINER_AUTHORIZATION_TOKEN")
            .map(str::to_string)
    };
    if token.as_deref().is_some_and(|t| t.contains("\r\n")) {
        return Err(EcsFailure::Raised(raised(
            "Aws::ECSCredentials::InvalidTokenError",
            "Invalid Authorization token: token contains a newline and carriage return character.",
        )));
    }
    Ok(token)
}

/// `initialize_full_uri`: an http or https URL; over http only to a
/// loopback, ECS or EKS address (a host name's every address).
async fn full_uri(endpoint: &str) -> Result<String, AppError> {
    let invalid = || {
        raised(
            "ArgumentError",
            &format!("'{endpoint}' must be a valid HTTP or HTTPS URI"),
        )
    };
    let uri = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
    if !matches!(uri.scheme(), "http" | "https") {
        return Err(invalid());
    }
    let host = uri.host_str().unwrap_or_default().to_string();
    let port = uri.port_or_known_default().unwrap_or(80);
    if uri.scheme() == "http" {
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let allowed = match bare.parse::<std::net::IpAddr>() {
            Ok(ip) => valid_ip_address(ip),
            // Resolv.getaddresses: none found is no address refused.
            Err(_) => tokio::net::lookup_host((bare, port))
                .await
                .map(|addrs| addrs.map(|a| a.ip()).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .all(valid_ip_address),
        };
        if !allowed {
            return Err(raised(
                "ArgumentError",
                "AWS_CONTAINER_CREDENTIALS_FULL_URI must use a local loopback or an ECS or EKS link-local address when using the http scheme.",
            ));
        }
    }
    // `request_uri`: the path (at least `/`) and query.
    let mut path = uri.path().to_string();
    if path.is_empty() {
        path.push('/');
    }
    if let Some(q) = uri.query() {
        path.push('?');
        path.push_str(q);
    }
    Ok(format!(
        "{}://{}{path}",
        uri.scheme(),
        authority(&host, port, uri.scheme())
    ))
}

/// `valid_ip_address?`: loopback (127/8, ::1), ECS's 169.254.170.2, EKS's
/// 169.254.170.23 and fd00:ec2::23.
fn valid_ip_address(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.octets()[0] == 127
                || v4 == std::net::Ipv4Addr::new(169, 254, 170, 2)
                || v4 == std::net::Ipv4Addr::new(169, 254, 170, 23)
        }
        std::net::IpAddr::V6(v6) => {
            v6 == std::net::Ipv6Addr::LOCALHOST
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x23)
        }
    }
}

/// What a metadata service request ends in, before `retrieve_credentials`
/// rescues it.
enum ImdsFailure {
    /// NETWORK_ERRORS: a connection that failed, timed out, or a non-200.
    Network(String),
    /// Anything else (TokenRetrivalError, an empty role list).
    Other(String),
}

/// `Aws::InstanceProfileCredentials`: IMDSv2's session token (IMDSv1 when
/// the token can't be had, unless that is disabled), the instance's role
/// name, its credentials; the last good ones kept five to six minutes
/// when the service gives none or expired ones.
struct Imds {
    /// `http://host[:port]`
    base: String,
    disable_v1: bool,
    retries: u32,
    open_timeout: u64,
    read_timeout: u64,
    /// The session token, its TTL in seconds and when it was asked for.
    token: Option<(String, u64, Instant)>,
    v1_fallback: bool,
    no_refresh_until: Option<Instant>,
    credentials: Option<Credentials>,
    expiration: Option<i64>,
}

impl Imds {
    /// With the chain's options: no retries, one second timeouts.
    async fn new(config: &Config, shared: &SharedConfig, profile: &str) -> Result<Imds, AppError> {
        let env = &config.aws_environment;
        let endpoint = match env
            .var("AWS_EC2_METADATA_SERVICE_ENDPOINT")
            .map(str::to_string)
            .or_else(|| shared.config_value(profile, "ec2_metadata_service_endpoint"))
        {
            Some(e) => e,
            None => {
                let mode = env
                    .var("AWS_EC2_METADATA_SERVICE_ENDPOINT_MODE")
                    .map(str::to_string)
                    .or_else(|| shared.config_value(profile, "ec2_metadata_service_endpoint_mode"))
                    .unwrap_or_else(|| "IPv4".into());
                match mode.to_lowercase().as_str() {
                    "ipv4" => "http://169.254.169.254".into(),
                    "ipv6" => "http://[fd00:ec2::254]".into(),
                    _ => {
                        return Err(raised(
                            "ArgumentError",
                            &format!(
                                ":endpoint_mode is not valid, expected IPv4 or IPv6, got: {mode}"
                            ),
                        ));
                    }
                }
            }
        };
        let disable_v1 = env
            .var("AWS_EC2_METADATA_V1_DISABLED")
            .map(str::to_string)
            .or_else(|| shared.config_value(profile, "ec2_metadata_v1_disabled"))
            .unwrap_or_else(|| "false".into())
            .to_lowercase()
            == "true";
        // `open_connection`: Net::HTTP to the endpoint's host and port,
        // plain HTTP whatever its scheme.
        let base = match reqwest::Url::parse(&endpoint) {
            Ok(u) => format!(
                "http://{}",
                authority(
                    u.host_str().unwrap_or_default(),
                    u.port_or_known_default().unwrap_or(80),
                    "http"
                )
            ),
            Err(_) => format!("http://{endpoint}"),
        };
        let mut p = Imds {
            base,
            disable_v1,
            retries: 0,
            open_timeout: 1,
            read_timeout: 1,
            token: None,
            v1_fallback: false,
            no_refresh_until: None,
            credentials: None,
            expiration: None,
        };
        p.refresh(config).await?;
        Ok(p)
    }

    async fn refresh(&mut self, config: &Config) -> Result<(), AppError> {
        if self.no_refresh_until.is_some_and(|t| t > Instant::now()) {
            warn_expired_credentials();
            return Ok(());
        }
        let mut failures = 0;
        let new_creds = loop {
            let body = self.retrieve_credentials(config).await;
            match serde_json::from_str::<Value>(&body) {
                Ok(v) if v.is_object() => break v,
                _ if failures < 3 => {
                    backoff(failures).await;
                    failures += 1;
                }
                _ => {
                    return Err(raised(
                        "Aws::Errors::MetadataParserError",
                        "Failed to parse metadata service response.",
                    ));
                }
            }
        };
        let field = |k: &str| new_creds[k].as_str().map(str::to_string);
        let empty = field("AccessKeyId").is_none_or(|k| k.is_empty());
        let had = self
            .credentials
            .as_ref()
            .is_some_and(|c| !c.access_key_id.is_empty() && !c.secret_access_key.is_empty());
        if had && empty {
            self.no_refresh_until = Some(extension());
            warn_expired_credentials();
            return Ok(());
        }
        self.credentials = match (field("AccessKeyId"), field("SecretAccessKey")) {
            (Some(k), Some(s)) => Some(Credentials {
                access_key_id: k,
                secret_access_key: s,
                session_token: field("Token"),
            }),
            _ => None,
        };
        self.expiration = match new_creds["Expiration"].as_str() {
            Some(e) => Some(iso8601(e)?),
            None => None,
        };
        if self.expiration.is_some_and(|e| e < now()) {
            self.no_refresh_until = Some(extension());
            warn_expired_credentials();
        }
        Ok(())
    }

    /// `retrieve_credentials`: the credentials' JSON, `{}` when it failed.
    async fn retrieve_credentials(&mut self, config: &Config) -> String {
        let mut failures = 0;
        loop {
            match self.attempt(config).await {
                Ok(body) => return body,
                Err(ImdsFailure::Network(_)) if failures < self.retries => {
                    backoff(failures).await;
                    failures += 1;
                }
                Err(ImdsFailure::Network(m) | ImdsFailure::Other(m)) => {
                    tracing::warn!("Error retrieving instance profile credentials: {m}");
                    return "{}".into();
                }
            }
        }
    }

    /// One `open_connection` block: the token when there is none, then the
    /// role name and its credentials.
    async fn attempt(&mut self, config: &Config) -> Result<String, ImdsFailure> {
        let client = http_client(self.open_timeout, self.read_timeout)
            .map_err(|e| ImdsFailure::Other(e.to_string()))?;
        let token_valid = self
            .token
            .as_ref()
            .is_some_and(|(_, ttl, at)| at.elapsed().as_secs_f64() <= *ttl as f64);
        if !(self.v1_fallback || token_valid) {
            self.fetch_token(config, &client).await?;
        }
        if self.token.is_none() && self.disable_v1 {
            return Err(ImdsFailure::Other(
                "Aws::InstanceProfileCredentials::TokenRetrivalError".into(),
            ));
        }
        let metadata = self.http_get(config, &client, METADATA_PATH_BASE).await?;
        let Some(profile_name) = metadata.lines().next().map(str::trim) else {
            return Err(ImdsFailure::Other(
                "undefined method `strip' for nil".into(),
            ));
        };
        self.http_get(
            config,
            &client,
            &format!("{METADATA_PATH_BASE}{profile_name}"),
        )
        .await
    }

    /// `fetch_token`: PUT for a session token; a refused connection is the
    /// connection's failure, a 400 raised, another status or a timeout
    /// falls back to IMDSv1.
    async fn fetch_token(
        &mut self,
        config: &Config,
        client: &reqwest::Client,
    ) -> Result<(), ImdsFailure> {
        let url = format!("{}{METADATA_TOKEN_PATH}", self.base);
        let target = crate::plugins::ai::completions::endpoints::base::remap_host(config, &url);
        let created = Instant::now();
        let response = client
            .put(&target)
            .header("User-Agent", format!("aws-sdk-ruby3/{CORE_GEM_VERSION}"))
            .header(
                "x-aws-ec2-metadata-token-ttl-seconds",
                TOKEN_TTL.to_string(),
            )
            .send()
            .await;
        let response = match response {
            Ok(r) => r,
            // Net::HTTP#start failing: the connection never opened.
            Err(e) if e.is_connect() => return Err(ImdsFailure::Network(e.to_string())),
            Err(_) => {
                self.v1_fallback = true;
                return Ok(());
            }
        };
        let status = response.status().as_u16();
        let ttl = response
            .headers()
            .get("x-aws-ec2-metadata-token-ttl-seconds")
            .and_then(|v| v.to_str().ok())
            .map(ruby_to_i)
            .unwrap_or(0);
        match status {
            200 => match response.text().await {
                Ok(value) => {
                    self.token = Some((value, ttl, created));
                    Ok(())
                }
                Err(_) => {
                    self.v1_fallback = true;
                    Ok(())
                }
            },
            400 => Err(ImdsFailure::Other(
                "Aws::InstanceProfileCredentials::TokenRetrivalError".into(),
            )),
            _ => {
                self.v1_fallback = true;
                Ok(())
            }
        }
    }

    /// `http_get`: a 401 drops the token (TokenExpiredError, then retried
    /// as a non-200).
    async fn http_get(
        &mut self,
        config: &Config,
        client: &reqwest::Client,
        path: &str,
    ) -> Result<String, ImdsFailure> {
        let url = format!("{}{path}", self.base);
        let target = crate::plugins::ai::completions::endpoints::base::remap_host(config, &url);
        let mut request = client
            .get(&target)
            .header("User-Agent", format!("aws-sdk-ruby3/{CORE_GEM_VERSION}"));
        if let Some((token, _, _)) = &self.token {
            request = request.header("x-aws-ec2-metadata-token", token);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ImdsFailure::Network(e.to_string()))?;
        let status = response.status().as_u16();
        let body = response
            .text()
            .await
            .map_err(|e| ImdsFailure::Network(e.to_string()))?;
        match status {
            200 => Ok(body),
            401 => {
                self.token = None;
                self.v1_fallback = false;
                Err(ImdsFailure::Network("HTTP 401: Token expired".into()))
            }
            _ => {
                let mut m = format!("HTTP {status}");
                if !body.is_empty() {
                    m.push_str(&format!(": {body}"));
                }
                Err(ImdsFailure::Network(m))
            }
        }
    }
}

/// `String#to_i` for a TTL header: the leading digits, else 0.
fn ruby_to_i(s: &str) -> u64 {
    let digits: String = s
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_uri_hosts_over_http_are_local_only() {
        let ok = |s: &str| valid_ip_address(s.parse().unwrap());
        assert!(ok("127.0.0.1"));
        assert!(ok("127.8.9.10"));
        assert!(ok("::1"));
        assert!(ok("169.254.170.2"));
        assert!(ok("169.254.170.23"));
        assert!(ok("fd00:ec2::23"));
        assert!(!ok("169.254.169.254"));
        assert!(!ok("10.0.0.1"));
    }

    #[test]
    fn the_session_name_is_a_base64_uuid() {
        use base64::Engine;
        let name = session_name();
        let uuid = base64::engine::general_purpose::STANDARD
            .decode(&name)
            .unwrap();
        let uuid = String::from_utf8(uuid).unwrap();
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
    }

    #[test]
    fn ttl_headers_read_as_ruby_reads_them() {
        assert_eq!(ruby_to_i("21600"), 21600);
        assert_eq!(ruby_to_i("12abc"), 12);
        assert_eq!(ruby_to_i("x"), 0);
    }
}
