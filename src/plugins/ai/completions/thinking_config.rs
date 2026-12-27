//! `DiscourseAi::Completions::ThinkingConfig` (thinking_config.rb): how an
//! endpoint resolved a call's reasoning, the effort asked for (or the
//! model's provider params) in the provider's terms.

/// `VALUES`
pub const VALUES: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// `RESPONSE_ALLOWANCES`. "none" has one too: some models think anyway.
pub fn response_allowance(effort: &str) -> i64 {
    match effort {
        "minimal" => 1024,
        "none" | "low" => 4096,
        "medium" => 8192,
        "high" => 16_384,
        "xhigh" | "max" => 32_768,
        _ => 0,
    }
}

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

    /// `response_allowance_for(llm_model:, effort:)`: room for thinking on
    /// top of a capped answer, by the call's effort, else the model's params.
    pub fn response_allowance_for(
        custom: &super::endpoints::CustomParams,
        effort: Option<&str>,
    ) -> i64 {
        if let Some(effort) = ThinkingConfig::normalize_effort(effort) {
            return response_allowance(&effort);
        }
        let tokens = custom
            .to_s("reasoning_tokens")
            .map_or(0, |t| crate::ruby::to_i(&t));
        if tokens > 0 {
            return tokens.clamp(1024, 32_768);
        }
        if let Some(effort) =
            ThinkingConfig::normalize_effort(custom.to_s("reasoning_effort").as_deref())
        {
            return response_allowance(&effort);
        }
        let reasons = ["enable_reasoning", "adaptive_thinking", "reasoning_mode"];
        if reasons.iter().any(|p| custom.truthy(p)) {
            response_allowance("medium")
        } else {
            0
        }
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
