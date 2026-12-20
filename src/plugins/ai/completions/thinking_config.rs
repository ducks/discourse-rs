//! `DiscourseAi::Completions::ThinkingConfig` (thinking_config.rb): how an
//! endpoint resolved a call's reasoning, the effort asked for (or the
//! model's provider params) in the provider's terms.

/// `VALUES`
pub const VALUES: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThinkingConfig {
    pub canonical_effort: Option<String>,
    pub provider_effort: Option<String>,
    pub output_effort: Option<String>,
    pub enabled: bool,
    pub explicit_none: bool,
    pub unsupported: bool,
    pub thinking_token_budget: Option<i64>,
    pub visible_output_tokens: Option<i64>,
    pub provider_output_tokens: Option<i64>,
    pub reserved_output_tokens: Option<i64>,
    pub strip_temperature: bool,
    pub strip_top_p: bool,
}

impl ThinkingConfig {
    /// `normalize_effort`: a known effort, stripped; blank and "default"
    /// are none.
    pub fn normalize_effort(value: Option<&str>) -> Option<String> {
        let v = crate::ruby::strip(value?);
        if crate::ruby::is_blank(v) || v == "default" {
            return None;
        }
        VALUES.contains(&v).then(|| v.to_string())
    }

    /// `disabled`
    pub fn disabled() -> ThinkingConfig {
        ThinkingConfig::default()
    }

    /// `explicit_none`
    pub fn explicit_none() -> ThinkingConfig {
        ThinkingConfig {
            canonical_effort: Some("none".into()),
            explicit_none: true,
            ..ThinkingConfig::default()
        }
    }

    /// `unsupported(canonical_effort:)`
    pub fn unsupported(canonical_effort: Option<String>) -> ThinkingConfig {
        ThinkingConfig {
            canonical_effort,
            unsupported: true,
            ..ThinkingConfig::default()
        }
    }
}
