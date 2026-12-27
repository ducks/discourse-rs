//! `DiscourseAi::Agents::ToolDiscovery` (lib/agents/tool_discovery.rb): an
//! agent with many tools is given a few, and the names of the others to
//! load by. Looking a tool up is the tool_discovery tool's (ROADMAP 202b6).

use super::catalog;
use super::runtime::RuntimeTool;
use crate::AppError;
use crate::site_settings::SiteSettings;

const MAX_PROMPT_CATALOG_BYTES: usize = 3072;
const MAX_QUERIES: usize = 6;
const MAX_LOADED_TOOLS: usize = 16;

#[derive(Debug, Clone)]
pub struct ToolDiscovery {
    eager: Vec<RuntimeTool>,
    /// Every tool under its function name, downcased.
    catalog: Vec<(String, RuntimeTool)>,
    loaded: Vec<RuntimeTool>,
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
        Ok(Some(ToolDiscovery {
            eager,
            catalog,
            loaded: Vec::new(),
        }))
    }

    /// `active_tools`
    pub fn active_tools(&self) -> Vec<RuntimeTool> {
        self.eager.iter().chain(&self.loaded).cloned().collect()
    }

    fn active(&self, tool: &RuntimeTool) -> bool {
        self.eager.contains(tool) || self.loaded.contains(tool)
    }

    /// `load_requested_tools(names)`: the deferred tools of those names, as
    /// many as may be; whether there was any.
    pub fn load_requested_tools(&mut self, names: &[String]) -> bool {
        let slots = MAX_QUERIES.min(MAX_LOADED_TOOLS.saturating_sub(self.loaded.len()));
        let mut new: Vec<RuntimeTool> = Vec::new();
        for name in names {
            let name = name.to_lowercase();
            if let Some((_, tool)) = self.catalog.iter().find(|(n, _)| *n == name)
                && !self.active(tool)
                && !new.contains(tool)
            {
                new.push(tool.clone());
            }
        }
        new.truncate(slots);
        self.loaded.extend(new.iter().cloned());
        !new.is_empty()
    }

    /// `prompt_catalog`: the deferred tools' names, as many as fit.
    pub fn prompt_catalog(&self) -> String {
        let mut names: Vec<&str> = self
            .catalog
            .iter()
            .filter(|(name, tool)| {
                !self.active(tool)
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
