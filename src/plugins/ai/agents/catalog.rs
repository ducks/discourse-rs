//! discourse-ai's built-in agent tools as the admin sees them: the classes
//! under `DiscourseAi::Agents::Tools` with their signatures, options and
//! help (recorded from the reference into tools.json by
//! scripts/record-ai-tools, as the signatures are Ruby code), which of
//! them `Agent.all_available_tools` offers under the site's settings, the
//! names custom tools may not take (`AiTool.reserved_tool_names`), the
//! provider-native tools (`Completions::NativeTools`) and AiToolSerializer.
//!
//! What a tool does when invoked is the AI bot's (ROADMAP 202b5).

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppError;
use crate::i18n::I18n;
use crate::site_settings::{Definitions, SiteSettings};

/// A tool class's recorded metadata.
#[derive(Debug, Deserialize)]
pub struct ToolDef {
    /// The class name's last segment (`AiToolSerializer#id`).
    pub id: String,
    /// The full class name.
    pub class: String,
    /// The class's `name` (the function name for most).
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub signature: Option<Value>,
    /// What raised reading the class's name or signature (Tool, Custom,
    /// Mcp: classes that are not tools on their own).
    #[serde(default)]
    pub error: Option<String>,
    /// The full i18n key `help` reads.
    #[serde(default)]
    help_key: Option<String>,
    /// A tool's own help text, when its `help` names no key.
    #[serde(default)]
    help_text: Option<String>,
    #[serde(default)]
    catalog_key: Option<String>,
    #[serde(default)]
    catalog_default: Option<String>,
    #[serde(default)]
    pub options: Vec<OptionDef>,
    #[serde(default)]
    pub deferable: bool,
    /// `custom_system_message`
    #[serde(default)]
    pub system_message: Option<String>,
    /// `PrivateConversationOnly`
    #[serde(default)]
    pub private_conversation_only: bool,
    /// It has an `available_for_context?` of its own.
    #[serde(default)]
    pub restricted: bool,
    /// It has an `inject_prompt` of its own.
    #[serde(default)]
    pub injects_prompt: bool,
    /// For a tool another plugin registers: the plugin.
    #[serde(default)]
    pub plugin: Option<String>,
    /// "agent" (a registered feature's agent's tool, listed whatever the
    /// plugin's state) or "standalone" (only while the plugin is enabled).
    #[serde(default)]
    pub via: Option<String>,
}

/// `Tools::Option`
#[derive(Debug, Deserialize)]
pub struct OptionDef {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub values: Option<Value>,
    pub default: Option<Value>,
}

#[derive(Deserialize)]
struct Recorded {
    builtin: Vec<ToolDef>,
    researcher_assign_signature: Option<Value>,
    external: Vec<ToolDef>,
    tool_discovery_minimum: i64,
    subagent_max_prompt_length: i64,
    language_names: std::collections::HashMap<String, Option<String>>,
}

static RECORDED: LazyLock<Recorded> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("agents/tools.json is JSON")
});

/// `ToolDiscovery::MINIMUM_SELECTED_TOOLS`
pub fn tool_discovery_minimum() -> i64 {
    RECORDED.tool_discovery_minimum
}

/// `SubagentRunner::MAX_PROMPT_LENGTH`
pub fn subagent_max_prompt_length() -> i64 {
    RECORDED.subagent_max_prompt_length
}

/// `LocaleSiteSetting.language_names[locale]["name"]`
pub fn language_name(locale: &str) -> Option<&'static str> {
    RECORDED.language_names.get(locale)?.as_deref()
}

/// A recorded class by its full name.
pub fn by_class(class: &str) -> Option<&'static ToolDef> {
    let mut all = RECORDED.builtin.iter().chain(&RECORDED.external);
    all.find(|t| t.class == class)
}

/// A built-in class by its last segment.
pub fn builtin(id: &str) -> Option<&'static ToolDef> {
    RECORDED.builtin.iter().find(|t| t.id == id)
}

fn must(id: &str) -> &'static ToolDef {
    builtin(id).unwrap_or_else(|| panic!("agents/tools.json lacks {id}"))
}

impl ToolDef {
    /// `signature`, refused for a class that has none.
    pub fn signature(&self, settings: &SiteSettings) -> Result<&Value, AppError> {
        if self.class == "DiscourseAi::Agents::Tools::Researcher"
            && assign_enabled(settings)
            && let Some(sig) = RECORDED.researcher_assign_signature.as_ref()
        {
            return Ok(sig);
        }
        self.signature.as_ref().ok_or_else(|| {
            crate::Unsupported("an agent tool class that is not a tool on its own (Rails raises)")
                .into()
        })
    }

    /// `signature[:name]`
    pub fn function_name(&self, settings: &SiteSettings) -> Result<String, AppError> {
        Ok(self
            .signature(settings)?
            .get("name")
            .map(value_to_s)
            .unwrap_or_default())
    }

    /// `OpenAiCl100kTokenizer.size(signature.to_json)`
    pub fn token_count(&self, settings: &SiteSettings) -> Result<usize, AppError> {
        Ok(signature_tokens(self.signature(settings)?))
    }

    /// `help`: `Tool.help` reads `discourse_ai.ai_bot.tool_help.<translation
    /// key or name>`; a plugin's tool may read a key of its own.
    pub fn help(&self, i18n: &I18n) -> String {
        match (&self.help_key, &self.help_text) {
            (Some(key), _) => t_or_missing(i18n, key),
            (None, Some(text)) => text.clone(),
            (None, None) => String::new(),
        }
    }
}

/// `"#{value}"` of a JSON scalar.
fn value_to_s(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// `SiteSetting.respond_to?(:assign_enabled) && SiteSetting.assign_enabled`
fn assign_enabled(settings: &SiteSettings) -> bool {
    settings
        .get("assign_enabled")
        .is_ok_and(crate::site_settings::Value::truthy)
}

/// `I18n.t(key)`: Rails answers a missing key with its "translation
/// missing" text.
pub fn t_or_missing(i18n: &I18n, key: &str) -> String {
    i18n.t(key)
        .map(str::to_string)
        .unwrap_or_else(|| format!("Translation missing: en.{key}"))
}

/// The token count of a signature (`to_json` as ActiveSupport encodes it).
pub fn signature_tokens(signature: &Value) -> usize {
    crate::plugins::ai::tokenizer::cl100k_size(&crate::web_hooks::to_json(signature))
}

/// `Agent.builtin_tool_by_name(name)`: "Tool" dropped from the name, and
/// Categories, Tags and Users as their List tools.
pub fn builtin_tool_by_name(name: &str) -> Option<&'static ToolDef> {
    let mut normalized = name.replace("Tool", "");
    if ["Categories", "Tags", "Users"].contains(&normalized.as_str()) {
        normalized = format!("List{normalized}");
    }
    builtin(&normalized)
}

/// `Agent.external_tools`, keyed by the class's last segment: the tools of
/// registered features' agents (whatever their plugin's state), then the
/// standalone ones of enabled plugins; a built-in class registered again
/// is not external.
pub fn external_tools(defs: &Definitions, settings: &SiteSettings) -> Vec<&'static ToolDef> {
    let mut out: Vec<&'static ToolDef> = Vec::new();
    for tool in &RECORDED.external {
        if tool.via.as_deref() == Some("standalone")
            && !tool
                .plugin
                .as_deref()
                .is_some_and(|p| defs.plugin_enabled(p, settings))
        {
            continue;
        }
        if builtin(&tool.id).is_some_and(|b| b.class == tool.class) {
            continue;
        }
        if out.iter().any(|t| t.id == tool.id) {
            continue;
        }
        out.push(tool);
    }
    out
}

/// `Agent.external_tool_by_name(name)`
pub fn external_tool_by_name(
    defs: &Definitions,
    settings: &SiteSettings,
    name: &str,
) -> Option<&'static ToolDef> {
    external_tools(defs, settings)
        .into_iter()
        .find(|t| t.id == name)
}

/// The built-in tools every site has, in `all_available_tools`' order.
const ALWAYS: [&str; 93] = [
    "ListCategories",
    "FindCategory",
    "GetCategory",
    "ListUsers",
    "GetCurrentUser",
    "ListBookmarks",
    "ListNotifications",
    "GetDraft",
    "GetUser",
    "GetUserSummary",
    "ListUserPosts",
    "ListUserActions",
    "ListDirectoryItems",
    "Time",
    "Search",
    "SearchUploadedDocuments",
    "Read",
    "ReadPost",
    "GetPostReplies",
    "GetTopicViewStats",
    "ListLatestPosts",
    "ListTopics",
    "FlagPost",
    "CloseTopic",
    "SuspendUser",
    "SilenceUser",
    "UnlistTopic",
    "LockPost",
    "DeleteTopic",
    "EditPost",
    "CreateCategory",
    "EditCategory",
    "SetCategoryPermissions",
    "DeleteCategory",
    "ChangeTopicCategory",
    "ListTagGroups",
    "GetTagGroup",
    "SetTopicTimer",
    "SetSlowMode",
    "MovePosts",
    "GrantBadge",
    "ListGroups",
    "GetGroup",
    "ListGroupMembers",
    "ListGroupMembershipRequests",
    "ListGroupPosts",
    "ListReviewables",
    "GetReviewQueueCount",
    "GetReviewable",
    "ListReviewableTopics",
    "GetPostRevision",
    "GetUserModerationSummary",
    "PerformReviewableAction",
    "AddReviewableNote",
    "DbSchema",
    "SearchSettings",
    "SearchDiscourseNavigation",
    "SettingContext",
    "ReadSiteSetting",
    "GetSetupGuide",
    "ListReports",
    "GetSourceVersion",
    "ReadSource",
    "SearchSource",
    "ListAuthoringGuides",
    "ReadAuthoringGuide",
    "ListUpcomingChanges",
    "ListMcpActivity",
    "ConnectAiApp",
    "ListWebhooks",
    "GetWebhook",
    "ListWebhookDeliveries",
    "LoadAdminTools",
    "ChangeSiteSetting",
    "GenerateAppearanceChange",
    "SaveAppearanceChange",
    "ActivateAppearanceChange",
    "RevertAppearanceChange",
    "ListAppearanceChanges",
    "InstallPopularTheme",
    "ListThemes",
    "GetTheme",
    "ThemeAppHandoff",
    "EnableMcpThemeAccess",
    "RandomPicker",
    "LoadDiscourseWebsitePage",
    "DiscourseMetaSearch",
    "GithubFileContent",
    "GithubDiff",
    "GithubSearchFiles",
    "WebBrowser",
    "JavascriptEvaluator",
    "Researcher",
];

fn setting_present(settings: &SiteSettings, name: &str) -> Result<bool, AppError> {
    Ok(!crate::ruby::is_blank(&settings.get(name)?.to_s()))
}

/// `Tools::Tool.available_custom_image_tools.present?`
pub async fn custom_image_tools_exist(conn: &mut sqlx::PgConnection) -> Result<bool, AppError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM ai_tools WHERE enabled AND is_image_generation_tool)",
    )
    .fetch_one(conn)
    .await?)
}

/// `Agent.all_available_tools`: the tools the site's settings offer, the
/// registered plugins' after the built-in ones. Assign and MarkAsSolved
/// come with their plugins' code, which the bundle always loads.
pub fn all_available_tools(
    defs: &Definitions,
    settings: &SiteSettings,
    custom_image_tools: bool,
) -> Result<Vec<&'static ToolDef>, AppError> {
    let mut ids: Vec<&str> = ALWAYS.to_vec();
    let security = settings.get("ai_artifact_security")?.to_s();
    if ["lax", "hybrid", "strict"].contains(&security.as_str()) {
        ids.extend(["CreateArtifact", "UpdateArtifact", "ReadArtifact"]);
    }
    if setting_present(settings, "ai_bot_github_access_token")? {
        ids.push("GithubSearchCode");
    }
    if settings.get("tagging_enabled")?.truthy() {
        ids.extend([
            "ListTags",
            "CreateTag",
            "EditTag",
            "ChangeTopicTags",
            "SearchTagGroups",
        ]);
    }
    if custom_image_tools {
        ids.extend(["Image", "CreateImage", "EditImage"]);
    }
    if setting_present(settings, "ai_google_custom_search_api_key")?
        && setting_present(settings, "ai_google_custom_search_cx")?
    {
        ids.push("Google");
    }
    ids.extend(["Assign", "MarkAsSolved"]);
    let mut tools: Vec<&'static ToolDef> = Vec::new();
    for id in ids {
        let tool = must(id);
        if !tools.iter().any(|t| std::ptr::eq(*t, tool)) {
            tools.push(tool);
        }
    }
    for tool in external_tools(defs, settings) {
        if !tools.iter().any(|t| t.class == tool.class) {
            tools.push(tool);
        }
    }
    Ok(tools)
}

/// `AiTool.reserved_tool_names`: every available or optional built-in
/// tool's function name, downcased, and the native tools' ids.
pub fn reserved_tool_names(
    defs: &Definitions,
    settings: &SiteSettings,
    custom_image_tools: bool,
) -> Result<Vec<String>, AppError> {
    let mut tools = all_available_tools(defs, settings, custom_image_tools)?;
    for id in [
        "ViewImage",
        "SpawnAgent",
        "CreateArtifact",
        "UpdateArtifact",
        "ReadArtifact",
        "GithubSearchCode",
        "ListTags",
        "CreateTag",
        "EditTag",
        "ChangeTopicTags",
        "Image",
        "CreateImage",
        "EditImage",
        "Google",
    ] {
        let tool = must(id);
        if !tools.iter().any(|t| t.class == tool.class) {
            tools.push(tool);
        }
    }
    let mut names: Vec<String> = Vec::new();
    for tool in tools {
        let name = if tool.id == "SpawnAgent" {
            // SpawnAgent's signature reads its catalog; its name does not.
            "spawn_agent".to_string()
        } else {
            tool.function_name(settings)?.to_lowercase()
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    for native in NATIVE_TOOLS {
        if !names.iter().any(|n| n == native.id) {
            names.push(native.id.to_string());
        }
    }
    Ok(names)
}

/// `ActiveSupport::Inflector.underscore` of a class name segment.
fn underscore(s: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() {
            let prev = i.checked_sub(1).map(|j| chars[j]);
            let next = chars.get(i + 1);
            let boundary = match prev {
                Some(p) if p.is_ascii_lowercase() || p.is_ascii_digit() => true,
                Some(p) if p.is_ascii_uppercase() => next.is_some_and(|n| n.is_ascii_lowercase()),
                _ => false,
            };
            if boundary {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(*c);
        }
    }
    out
}

/// AiToolSerializer: options (when the tool takes any), id, name, help,
/// token_count, deferable.
pub fn serialize_tool(
    tool: &ToolDef,
    settings: &SiteSettings,
    i18n: &I18n,
) -> Result<Value, AppError> {
    let function = tool.function_name(settings)?;
    let mut out = Map::new();
    if !tool.options.is_empty() {
        let mut options = Map::new();
        for option in &tool.options {
            let key = |part: &str| {
                format!(
                    "discourse_ai.ai_bot.tool_options.{function}.{}.{part}",
                    option.name
                )
            };
            let mut o = Map::new();
            o.insert("name".into(), json!(t_or_missing(i18n, &key("name"))));
            o.insert(
                "description".into(),
                json!(t_or_missing(i18n, &key("description"))),
            );
            o.insert("type".into(), json!(option.kind));
            if let Some(values) = option.values.as_ref().filter(|v| present(v)) {
                o.insert("values".into(), values.clone());
            }
            if let Some(default) = option.default.as_ref().filter(|v| present(v)) {
                o.insert("default".into(), default.clone());
            }
            options.insert(option.name.clone(), Value::Object(o));
        }
        out.insert("options".into(), Value::Object(options));
    }
    let catalog_key = tool
        .catalog_key
        .clone()
        .unwrap_or_else(|| format!("discourse_ai.tools.catalog_names.{}", underscore(&tool.id)));
    let name = i18n
        .t(&catalog_key)
        .map(str::to_string)
        .unwrap_or_else(|| tool.catalog_default.clone().unwrap_or_default());
    out.insert("id".into(), json!(tool.id));
    out.insert("name".into(), json!(name));
    out.insert("help".into(), json!(tool.help(i18n)));
    out.insert("token_count".into(), json!(tool.token_count(settings)?));
    out.insert("deferable".into(), json!(tool.deferable));
    Ok(Value::Object(out))
}

/// `Object#present?` of a JSON value.
pub fn present(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !crate::ruby::is_blank(s),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    }
}

/// `Completions::NativeTools::Definition`
pub struct NativeTool {
    pub id: &'static str,
    providers: &'static [&'static str],
}

/// `NativeTools::PREFIX`
pub const NATIVE_PREFIX: &str = "native-";

/// `NativeTools::DEFINITIONS`
pub const NATIVE_TOOLS: [NativeTool; 4] = [
    NativeTool {
        id: "web_search",
        providers: &[
            "google",
            "gemini_interactions",
            "anthropic",
            "open_ai",
            "azure",
        ],
    },
    NativeTool {
        id: "web_fetch",
        providers: &["google", "gemini_interactions", "anthropic"],
    },
    NativeTool {
        id: "google_maps",
        providers: &["gemini_interactions"],
    },
    NativeTool {
        id: "code_execution",
        providers: &["gemini_interactions"],
    },
];

impl NativeTool {
    pub fn name(&self, i18n: &I18n) -> String {
        t_or_missing(
            i18n,
            &format!("discourse_ai.ai_bot.native_tools.{}.name", self.id),
        )
    }

    pub fn help(&self, i18n: &I18n) -> String {
        t_or_missing(
            i18n,
            &format!("discourse_ai.ai_bot.native_tools.{}.help", self.id),
        )
    }

    /// `supported?(llm_model)`: OpenAI and Azure only through the
    /// Responses API.
    pub fn supported(&self, provider: &str, url: Option<&str>) -> bool {
        if !self.providers.contains(&provider) {
            return false;
        }
        if ["open_ai", "azure"].contains(&provider) {
            return url.unwrap_or_default().contains("/v1/responses");
        }
        true
    }
}

/// `NativeTools.valid?(id)`
pub fn native_valid(id: &str) -> bool {
    NATIVE_TOOLS.iter().any(|t| t.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn underscores_class_names() {
        assert_eq!(underscore("DbSchema"), "db_schema");
        assert_eq!(underscore("ListMcpActivity"), "list_mcp_activity");
        assert_eq!(underscore("ConnectAiApp"), "connect_ai_app");
        assert_eq!(underscore("GithubSearchCode"), "github_search_code");
    }

    #[test]
    fn finds_builtin_tools_by_name() {
        assert_eq!(
            builtin_tool_by_name("Categories").unwrap().id,
            "ListCategories"
        );
        assert_eq!(builtin_tool_by_name("SearchTool").unwrap().id, "Search");
        assert!(builtin_tool_by_name("Nope").is_none());
    }

    #[test]
    fn every_listed_tool_is_recorded() {
        for id in ALWAYS {
            assert!(must(id).signature.is_some(), "{id}");
        }
    }
}
