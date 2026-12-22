//! The AWS SDK for Ruby's shared credentials and config files, as
//! aws-sdk-core 3.269.0 reads them: `Aws::IniParser`
//! (lib/aws-sdk-core/ini_parser.rb) and the parts of `Aws::SharedConfig`
//! (lib/aws-sdk-core/shared_config.rb) the default credential chain uses.
//!
//! `Aws.shared_config` is built once per process (lib/aws-sdk-core.rb):
//! the credentials file (AWS_SHARED_CREDENTIALS_FILE, else
//! `~/.aws/credentials`) and, unless AWS_SDK_CONFIG_OPT_OUT is set, the
//! config file (AWS_CONFIG_FILE, else `~/.aws/config`), each read if it
//! exists and is readable. Here it is kept per pair of paths, which is the
//! same for a process whose environment does not change.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use super::aws::AwsEnvironment;

/// A profile key's value: a string, or the keys nested under it (`s3 =`
/// followed by indented lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IniValue {
    Str(String),
    Nested(HashMap<String, String>),
}

pub type Profile = HashMap<String, IniValue>;
pub type Parsed = HashMap<String, Profile>;

/// `Aws::IniParser.ini_parse`
pub fn ini_parse(raw: &str) -> Parsed {
    let mut acc: Parsed = HashMap::new();
    let mut current_profile: Option<String> = None;
    let mut current_prefix: Option<String> = None;
    let mut item: Option<(String, String)> = None;
    let mut previous_item: Option<(String, String)>;
    for full in raw.split_inclusive('\n') {
        // `line.split(/^|\s;/).first`: a comment after whitespace and `;`
        // removed.
        let line = strip_comment(full);
        let content = line.strip_suffix('\n').unwrap_or(line);
        if let Some(profile) = profile_header(content) {
            current_profile = Some(match named_profile(&profile) {
                Some(named) => named,
                None => profile,
            });
            continue;
        }
        let Some(profile) = current_profile.clone() else {
            continue;
        };
        previous_item = item.take();
        item = key_value(content);
        let prefix = key_only(content);
        match &item {
            Some((key, _)) if key.starts_with(char::is_whitespace) => {
                if current_prefix.is_none()
                    && previous_item
                        .as_ref()
                        .is_some_and(|(_, v)| v.trim().is_empty())
                {
                    let p = previous_item.as_ref().unwrap().0.clone();
                    acc.entry(profile.clone())
                        .or_default()
                        .insert(p.clone(), IniValue::Nested(HashMap::new()));
                    current_prefix = Some(p);
                }
                if let Some((k, v)) = nested_key_value(content) {
                    let section = acc.entry(profile).or_default();
                    let slot = section
                        .entry(current_prefix.clone().unwrap_or_default())
                        .or_insert_with(|| IniValue::Nested(HashMap::new()));
                    if let IniValue::Str(_) = slot {
                        *slot = IniValue::Nested(HashMap::new());
                    }
                    if let IniValue::Nested(map) = slot {
                        map.insert(k, v);
                    }
                }
            }
            Some((key, value)) => {
                current_prefix = None;
                acc.entry(profile)
                    .or_default()
                    .insert(key.clone(), IniValue::Str(value.clone()));
            }
            None => {
                if let Some(p) = prefix {
                    current_prefix = Some(p);
                }
            }
        }
    }
    acc
}

/// The line up to the first whitespace character followed by `;`.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    for i in 0..bytes.len().saturating_sub(1) {
        if bytes[i + 1] == b';' && (bytes[i] as char).is_ascii_whitespace() {
            return &line[..i];
        }
    }
    line
}

/// `/^\[([^\[\]]+)\]\s*(#.+)?$/`
fn profile_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix('[')?;
    let close = rest.find(']')?;
    let name = &rest[..close];
    if name.is_empty() || name.contains('[') {
        return None;
    }
    let after = rest[close + 1..].trim_start();
    if after.is_empty() || (after.starts_with('#') && after.len() > 1) {
        Some(name.to_string())
    } else {
        None
    }
}

/// `/^profile\s+(.+?)$/`
fn named_profile(name: &str) -> Option<String> {
    let rest = name.strip_prefix("profile")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim_start();
    (!rest.is_empty()).then(|| rest.to_string())
}

/// `/^(.+?)\s*=\s*(.+?)\s*$/`: a key of at least one character (leading
/// whitespace kept) and a value of at least one, both trimmed on the
/// right of the `=` they meet first.
fn key_value(line: &str) -> Option<(String, String)> {
    // The lazy key stops at the first `=`; nothing after it but
    // whitespace leaves no value.
    let (key, value) = split_key(line)?;
    let value = value.trim();
    (!value.is_empty()).then(|| (key, value.to_string()))
}

/// `/^(.+?)\s*=\s*$/`
fn key_only(line: &str) -> Option<String> {
    let (key, value) = split_key(line)?;
    value.trim().is_empty().then_some(key)
}

/// The key before the first `=` (at least one character, trailing
/// whitespace off unless that is all there is) and what follows it.
fn split_key(line: &str) -> Option<(String, &str)> {
    let i = line.find('=').filter(|i| *i > 0)?;
    let k = line[..i].trim_end();
    let key = if k.is_empty() { &line[..1] } else { k };
    Some((key.to_string(), &line[i + 1..]))
}

/// `/^\s*(.+?)\s*=\s*(.+?)\s*$/`
fn nested_key_value(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_start();
    key_value(trimmed).map(|(k, v)| (k.trim_start().to_string(), v))
}

/// `Aws::SharedConfig`, as `Aws.shared_config` builds it.
#[derive(Debug, Default)]
pub struct SharedConfig {
    pub credentials_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub config_enabled: bool,
    /// `@profile_name`: AWS_PROFILE, else `default`.
    pub profile_name: String,
    pub parsed_credentials: Parsed,
    /// `@parsed_config`: nil when the config file is off or unreadable.
    pub parsed_config: Option<Parsed>,
}

type Shared = HashMap<(Option<PathBuf>, Option<PathBuf>, bool, String), Arc<SharedConfig>>;
static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Mutex::default);

/// `File.expand_path`: a leading `~` is HOME.
fn expand(path: &str, env: &AwsEnvironment) -> Option<PathBuf> {
    if path == "~" || path.starts_with("~/") {
        let home = env.var("HOME").filter(|h| !h.is_empty())?;
        return Some(Path::new(home).join(path.trim_start_matches('~').trim_start_matches('/')));
    }
    Some(PathBuf::from(path))
}

/// `default_shared_config_path`: `~/.aws/<file>`, nil without a home.
fn default_path(file: &str, env: &AwsEnvironment) -> Option<PathBuf> {
    let home = env.var("HOME").filter(|h| !h.is_empty())?;
    Some(Path::new(home).join(".aws").join(file))
}

/// `loadable?` and the read: the file's text when it exists and reads.
fn load(path: &Option<PathBuf>) -> Option<Parsed> {
    let path = path.as_ref()?;
    let raw = std::fs::read_to_string(path).ok()?;
    Some(ini_parse(&raw))
}

/// `Aws.shared_config`
pub fn shared_config(env: &AwsEnvironment) -> Arc<SharedConfig> {
    let config_enabled = env.var("AWS_SDK_CONFIG_OPT_OUT").is_none();
    let credentials_path = match env.var("AWS_SHARED_CREDENTIALS_FILE") {
        Some(p) => expand(p, env),
        None => default_path("credentials", env),
    };
    let config_path = if config_enabled {
        match env.var("AWS_CONFIG_FILE") {
            Some(p) => expand(p, env),
            None => default_path("config", env),
        }
    } else {
        None
    };
    let profile_name = env.var("AWS_PROFILE").unwrap_or("default").to_string();
    let key = (
        credentials_path.clone(),
        config_path.clone(),
        config_enabled,
        profile_name.clone(),
    );
    if let Ok(cache) = SHARED.lock()
        && let Some(found) = cache.get(&key)
    {
        return found.clone();
    }
    let built = Arc::new(SharedConfig {
        parsed_credentials: load(&credentials_path).unwrap_or_default(),
        parsed_config: if config_enabled {
            load(&config_path)
        } else {
            None
        },
        credentials_path,
        config_path,
        config_enabled,
        profile_name,
    });
    if let Ok(mut cache) = SHARED.lock() {
        cache.insert(key, built.clone());
    }
    built
}

/// A string value of a profile.
pub fn string<'a>(profile: &'a Profile, key: &str) -> Option<&'a str> {
    match profile.get(key) {
        Some(IniValue::Str(s)) => Some(s.as_str()),
        _ => None,
    }
}

impl SharedConfig {
    /// A profile of the credentials file.
    pub fn in_credentials(&self, profile: &str) -> Option<&Profile> {
        self.parsed_credentials.get(profile)
    }

    /// A profile of the config file, when it was read.
    pub fn in_config(&self, profile: &str) -> Option<&Profile> {
        self.parsed_config.as_ref()?.get(profile)
    }

    /// `validate_profile_exists`: Aws::Errors::NoSuchProfileError's
    /// message when neither file has the profile.
    pub fn validate_profile_exists(&self, profile: &str) -> Result<(), String> {
        if self.in_credentials(profile).is_some() || self.in_config(profile).is_some() {
            return Ok(());
        }
        let shown = |p: &Option<PathBuf>| {
            p.as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default()
        };
        let mut msg = format!(
            "Profile `{profile}' not found in {}",
            shown(&self.credentials_path)
        );
        if self.config_path.is_some() {
            msg.push_str(&format!(" or {}", shown(&self.config_path)));
        }
        Err(msg)
    }

    /// `credentials(profile:)`: the profile's static keys, the credentials
    /// file's before the config file's (Err: NoSuchProfileError).
    pub fn credentials(&self, profile: &str) -> Result<Option<super::aws::Credentials>, String> {
        self.validate_profile_exists(profile)?;
        Ok(self
            .in_credentials(profile)
            .and_then(credentials_from_profile)
            .or_else(|| self.in_config(profile).and_then(credentials_from_profile)))
    }

    /// `get_config_value`: the credentials file's value, else the config
    /// file's.
    pub fn config_value(&self, profile: &str, key: &str) -> Option<String> {
        self.in_credentials(profile)
            .and_then(|p| string(p, key))
            .or_else(|| {
                if self.config_enabled {
                    self.in_config(profile).and_then(|p| string(p, key))
                } else {
                    None
                }
            })
            .map(str::to_string)
    }

    /// `configured_endpoint(profile:, service_id:)`: the config file only;
    /// the profile's `services` section's `endpoint_url` for the service
    /// (its id lowercased, spaces as underscores), else the profile's own
    /// `endpoint_url`.
    pub fn configured_endpoint(&self, profile: &str, service_id: &str) -> Option<String> {
        let parsed = self.parsed_config.as_ref()?;
        let prof_config = parsed.get(profile)?;
        let key = service_id.replace(' ', "_").to_lowercase();
        let services_name = string(prof_config, "services").unwrap_or_default();
        if let Some(services) = parsed.get(&format!("services {services_name}"))
            && let Some(IniValue::Nested(service)) = services.get(&key)
            && let Some(url) = service.get("endpoint_url")
        {
            return Some(url.clone());
        }
        string(prof_config, "endpoint_url").map(str::to_string)
    }
}

/// `credentials_from_profile`: the keys when both are there.
fn credentials_from_profile(profile: &Profile) -> Option<super::aws::Credentials> {
    let access_key_id = string(profile, "aws_access_key_id")?;
    let secret_access_key = string(profile, "aws_secret_access_key")?;
    if access_key_id.is_empty() || secret_access_key.is_empty() {
        return None;
    }
    Some(super::aws::Credentials {
        access_key_id: access_key_id.to_string(),
        secret_access_key: secret_access_key.to_string(),
        session_token: string(profile, "aws_session_token").map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(p: &Profile, k: &str) -> Option<String> {
        string(p, k).map(str::to_string)
    }

    #[test]
    fn parses_profiles_comments_and_nesting() {
        let parsed = ini_parse(
            "[default]\naws_access_key_id = AKID ;a comment\naws_secret_access_key=se;cret\n\
             # not a key\n[profile dev]  # trailing\nrole_arn = arn:aws:iam::1:role/r\n\
             s3 =\n  max_concurrent_requests = 10\nsource_profile = default\n[empty]\n",
        );
        let default = &parsed["default"];
        assert_eq!(s(default, "aws_access_key_id").as_deref(), Some("AKID"));
        assert_eq!(
            s(default, "aws_secret_access_key").as_deref(),
            Some("se;cret")
        );
        let dev = &parsed["dev"];
        assert_eq!(s(dev, "role_arn").as_deref(), Some("arn:aws:iam::1:role/r"));
        assert_eq!(s(dev, "source_profile").as_deref(), Some("default"));
        assert_eq!(
            dev.get("s3"),
            Some(&IniValue::Nested(HashMap::from([(
                "max_concurrent_requests".to_string(),
                "10".to_string()
            )])))
        );
        // A section without keys is not a profile.
        assert!(!parsed.contains_key("empty"));
    }

    #[test]
    fn a_value_keeps_later_equals_signs() {
        let parsed = ini_parse("[a]\nk = v=w\n");
        assert_eq!(s(&parsed["a"], "k").as_deref(), Some("v=w"));
    }
}
