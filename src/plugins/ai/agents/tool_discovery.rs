//! `DiscourseAi::Agents::ToolDiscovery` (lib/agents/tool_discovery.rb): an
//! agent with many tools is given a few, and the names of the others to
//! load by. Looking a tool up is the tool_discovery tool's (ROADMAP 202b6).

use super::catalog;
use super::runtime::RuntimeTool;
use crate::AppError;
use crate::site_settings::SiteSettings;

const MAX_PROMPT_CATALOG_BYTES: usize = 3072;

#[derive(Debug, Clone)]
pub struct ToolDiscovery {
    eager: Vec<RuntimeTool>,
    /// Every tool under its function name, downcased.
    catalog: Vec<(String, RuntimeTool)>,
}

impl ToolDiscovery {
    /// `ToolDiscovery.for(available_tools, forced_tools:)`: None when every
    /// tool is one to be given anyway.
    pub fn new(
        available: &[RuntimeTool],
        forced: &[RuntimeTool],
        settings: &SiteSettings,
    ) -> Result<Option<ToolDiscovery>, AppError> {
        let own = catalog::builtin("ToolDiscovery")
            .map(RuntimeTool::Recorded)
            .ok_or(crate::Unsupported("tool discovery without its tool"))?;
        let (deferred, mut eager): (Vec<_>, Vec<_>) = available
            .iter()
            .cloned()
            .partition(|t| !t.upfront() && !forced.contains(t));
        if deferred.is_empty() {
            return Ok(None);
        }
        let mut catalog: Vec<(String, RuntimeTool)> = Vec::new();
        for tool in available {
            let name = tool.function_name(settings)?.to_lowercase();
            match catalog.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 = tool.clone(),
                None => catalog.push((name, tool.clone())),
            }
        }
        if catalog.iter().any(|(name, _)| name == "tool_discovery") {
            return Ok(None);
        }
        eager.push(own);
        Ok(Some(ToolDiscovery { eager, catalog }))
    }

    /// `active_tools`
    pub fn active_tools(&self) -> &[RuntimeTool] {
        &self.eager
    }

    /// `prompt_catalog`: the deferred tools' names, as many as fit.
    pub fn prompt_catalog(&self) -> String {
        let mut names: Vec<&str> = self
            .catalog
            .iter()
            .filter(|(name, tool)| {
                !self.eager.contains(tool)
                    && !name.is_empty()
                    && name.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                    })
            })
            .map(|(name, _)| name.as_str())
            .collect();
        names.sort_unstable();
        let mut bytes = 0;
        let fitting = names.iter().take_while(|name| {
            bytes += name.len() + 2;
            bytes <= MAX_PROMPT_CATALOG_BYTES
        });
        fitting.copied().collect::<Vec<_>>().join(", ")
    }
}
