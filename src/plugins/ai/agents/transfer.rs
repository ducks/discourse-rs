//! Agents as JSON files: DiscourseAi::AgentExporter and
//! DiscourseAi::AgentImporter (app/services/discourse_ai). Custom tools,
//! subagents and MCP servers go by name, as ids differ between sites.
//!
//! Refused: importing an agent whose MCP servers exist here (the MCP
//! admin, ROADMAP 202f).

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::ai_agent::{self, AiAgent, BotUserContext, Nils, Permitted, Raw, ValidationContext};
use super::ai_tool::{self, AiTool};
use super::catalog::present;
use crate::plugins::ai::llm_model::cast_string;
use crate::plugins::ai::{t, t_count};
use crate::{AppError, Unsupported};

/// The tool id a config names, for `["custom-ID", options, force]`.
fn custom_name(config: &Value) -> Option<&str> {
    config
        .as_array()?
        .first()?
        .as_str()?
        .strip_prefix("custom-")
}

/// `AgentExporter#export`, before it is printed.
pub async fn export(
    conn: &mut PgConnection,
    settings: &crate::site_settings::SiteSettings,
    agent: &AiAgent,
) -> Result<Value, AppError> {
    let configs = agent.tools.as_array().cloned().unwrap_or_default();
    let ids: Vec<i64> = configs
        .iter()
        .filter_map(custom_name)
        .map(crate::ruby::to_i)
        .collect();
    let custom: Vec<AiTool> = sqlx::query_as(&format!(
        "SELECT {} FROM ai_tools WHERE id = ANY($1) ORDER BY id",
        ai_tool::COLUMNS
    ))
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let tools: Vec<Value> = configs
        .into_iter()
        .map(|config| {
            let tool = custom_name(&config)
                .map(crate::ruby::to_i)
                .and_then(|id| custom.iter().find(|t| t.id == id));
            match tool {
                Some(tool) => json!([
                    format!("custom-{}", tool.tool_name),
                    config.get(1),
                    config.get(2)
                ]),
                None => config,
            }
        })
        .collect();
    let servers: Vec<(String, Option<Value>)> = sqlx::query_as(
        "SELECT s.name, a.selected_tool_names FROM ai_agent_mcp_servers a \
         JOIN ai_mcp_servers s ON s.id = a.ai_mcp_server_id WHERE a.ai_agent_id = $1 ORDER BY a.id",
    )
    .bind(agent.id)
    .fetch_all(&mut *conn)
    .await?;
    let mut servers: Vec<Value> = servers
        .into_iter()
        .map(|(name, selected)| match selected.filter(present) {
            Some(selected) => json!({ "name": name, "selected_tool_names": selected }),
            None => json!({ "name": name }),
        })
        .collect();
    servers.sort_by_key(|s| s["name"].as_str().unwrap_or_default().to_lowercase());
    let named: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, name FROM ai_agents WHERE id = ANY($1)")
            .bind(&agent.subagent_ids)
            .fetch_all(&mut *conn)
            .await?;
    let subagents: Vec<&str> = agent
        .subagent_ids
        .iter()
        .filter_map(|id| named.iter().find(|(i, _)| i == id))
        .map(|(_, name)| name.as_str())
        .collect();
    let custom_tools: Vec<Value> = custom
        .iter()
        .map(|t| {
            json!({
                "identifier": t.tool_name,
                "name": t.name,
                "description": t.description,
                "tool_name": t.tool_name,
                "parameters": t.parameters,
                "secret_contracts": t.secret_contracts,
                "summary": t.summary,
                "script": t.script,
            })
        })
        .collect();
    Ok(json!({
        "meta": {
            "version": "1.0",
            "exported_at": crate::clock::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        },
        "agent": {
            "name": agent.name,
            "description": agent.description,
            "system_prompt": agent.system_prompt,
            "allowed_group_ids": agent.effective_allowed_group_ids(settings)?,
            "examples": agent.examples,
            "temperature": agent.temperature,
            "top_p": agent.top_p,
            "thinking_effort": agent.thinking_effort,
            "response_format": agent.response_format,
            "tools": tools,
            "mcp_servers": servers,
            "subagents": subagents,
        },
        "custom_tools": custom_tools,
    }))
}

/// Why an import stopped.
pub enum ImportError {
    /// `AgentImporter::ImportError`, with its conflicts.
    Conflicts(String, Map<String, Value>),
    /// Any other error's message ("Import failed: ...").
    Failed(String),
}

type Imported<T> = Result<Result<T, ImportError>, AppError>;

/// `ActiveRecord::RecordInvalid`'s message.
fn record_invalid(errors: &[String]) -> ImportError {
    ImportError::Failed(format!("Validation failed: {}", errors.join(", ")))
}

fn conflict(message: String, key: &str, names: &[String]) -> ImportError {
    let mut conflicts = Map::new();
    conflicts.insert(key.into(), json!(names));
    ImportError::Conflicts(message, conflicts)
}

/// `params` as Rails parses a JSON body: nils dropped from every list.
fn munge(v: &Value) -> Value {
    match v {
        Value::Array(items) => {
            Value::Array(items.iter().filter(|i| !i.is_null()).map(munge).collect())
        }
        Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), munge(v))).collect()),
        other => other.clone(),
    }
}

/// The file's data (`AgentImporter#initialize`): `persona` read as
/// `agent`, which must be a hash.
pub fn payload(params: &Map<String, Value>) -> Result<Map<String, Value>, ImportError> {
    let mut data = match munge(&Value::Object(params.clone())) {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    if !data.contains_key("agent")
        && let Some(persona) = data.shift_remove("persona")
    {
        data.insert("agent".into(), persona);
    }
    if !data.get("agent").is_some_and(Value::is_object) {
        return Err(ImportError::Failed("Invalid agent export data".into()));
    }
    Ok(data)
}

/// `filter_map { |name| name.to_s.presence }.uniq` of a list.
fn names_of(items: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let name = match item {
            Value::String(s) => s.clone(),
            Value::Bool(b) => b.to_string(),
            other => crate::ruby::inspect_json(other),
        };
        if !crate::ruby::is_blank(&name) && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// The names without a row, in their order.
async fn missing(
    conn: &mut PgConnection,
    table: &str,
    names: &[String],
) -> Result<Vec<String>, AppError> {
    let found: Vec<String> =
        sqlx::query_scalar(&format!("SELECT name FROM {table} WHERE name = ANY($1)"))
            .bind(names)
            .fetch_all(conn)
            .await?;
    Ok(names
        .iter()
        .filter(|n| !found.contains(n))
        .cloned()
        .collect())
}

/// The MCP servers' names, each a string or a hash's `name`.
fn server_names(raw: Option<&Value>) -> Result<Vec<String>, AppError> {
    let Some(raw) = raw.filter(|v| present(v)) else {
        return Ok(Vec::new());
    };
    let items = match raw {
        Value::Array(items) => items.clone(),
        Value::Object(_) => {
            return Err(Unsupported("an import's MCP servers given as a hash").into());
        }
        other => vec![other.clone()],
    };
    Ok(items
        .iter()
        .map(|item| {
            let name = if item.is_object() {
                &item["name"]
            } else {
                item
            };
            cast_string(name).unwrap_or_default()
        })
        .collect())
}

/// `custom_tools`, each a hash.
fn custom_tools(data: &Map<String, Value>) -> Result<Vec<Map<String, Value>>, AppError> {
    let Some(raw) = data.get("custom_tools").filter(|v| present(v)) else {
        return Ok(Vec::new());
    };
    raw.as_array()
        .and_then(|items| items.iter().map(|i| i.as_object().cloned()).collect())
        .ok_or_else(|| Unsupported("an import's custom tools that are not hashes").into())
}

/// `tool_data["tool_name"] || tool_data["identifier"]`
fn tool_name(tool: &Map<String, Value>) -> Option<String> {
    ["tool_name", "identifier"]
        .iter()
        .find_map(|k| {
            tool.get(*k)
                .filter(|v| !matches!(v, Value::Null | Value::Bool(false)))
        })
        .and_then(cast_string)
}

async fn find_tool(conn: &mut PgConnection, name: &str) -> Result<Option<AiTool>, AppError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {} FROM ai_tools WHERE tool_name = $1 ORDER BY id LIMIT 1",
        ai_tool::COLUMNS
    ))
    .bind(name)
    .fetch_optional(conn)
    .await?)
}

/// `AiAgent.find_by(name:)`
pub async fn find_agent(conn: &mut PgConnection, name: &str) -> Result<Option<AiAgent>, AppError> {
    Ok(sqlx::query_as(&format!(
        "SELECT {} FROM ai_agents WHERE name = $1",
        ai_agent::COLUMNS
    ))
    .bind(name)
    .fetch_optional(conn)
    .await?)
}

/// `check_conflicts!`: everything in the way, said at once.
async fn check_conflicts(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    data: &Map<String, Value>,
    agent: &Map<String, Value>,
) -> Imported<()> {
    let e =
        |key: &str, args: &[(&str, &str)]| t(cx.i18n, &format!("discourse_ai.errors.{key}"), args);
    let mut conflicts = Map::new();
    let mut messages = Vec::new();
    if let Some(name) = agent.get("name").and_then(cast_string)
        && find_agent(conn, &name).await?.is_some()
    {
        messages.push(e("agent_already_exists", &[("name", &name)]));
        conflicts.insert("agent".into(), json!(name));
    }
    let mut existing: Vec<String> = Vec::new();
    for tool in custom_tools(data)? {
        if let Some(name) = tool_name(&tool)
            && find_tool(conn, &name).await?.is_some()
        {
            existing.push(name);
        }
    }
    if !existing.is_empty() {
        messages.push(t_count(
            cx.i18n,
            "discourse_ai.errors.custom_tool_exists",
            existing.len() as i64,
            &[("names", &existing.join(", "))],
        ));
        conflicts.insert("custom_tools".into(), json!(existing));
    }
    if let Some(Value::Array(subagents)) = agent.get("subagents") {
        let missing = missing(conn, "ai_agents", &names_of(subagents)).await?;
        if !missing.is_empty() {
            messages.push(e("subagents_missing", &[("names", &missing.join(", "))]));
            conflicts.insert("subagents".into(), json!(missing));
        }
    }
    let mut servers = server_names(agent.get("mcp_servers"))?;
    servers.retain(|n| !crate::ruby::is_blank(n));
    let missing = missing(conn, "ai_mcp_servers", &servers).await?;
    if !missing.is_empty() {
        messages.push(e("mcp_server_missing", &[("names", &missing.join(", "))]));
        conflicts.insert("mcp_servers".into(), json!(missing));
    }
    Ok(if conflicts.is_empty() {
        Ok(())
    } else {
        Err(ImportError::Conflicts(messages.join("\n"), conflicts))
    })
}

/// `import_custom_tools`: each tool created (as the system user), or with
/// `overwrite` written over the one with its tool name. Their ids by tool
/// name.
async fn import_custom_tools(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    tools: &[Map<String, Value>],
    overwrite: bool,
) -> Imported<Vec<(String, i64)>> {
    let mut ids = Vec::new();
    for data in tools {
        let name = tool_name(data);
        let before = match &name {
            Some(name) if overwrite => find_tool(conn, name).await?,
            _ => None,
        };
        let mut tool = before
            .clone()
            .unwrap_or_else(|| AiTool::new(crate::avatar::SYSTEM_USER_ID));
        let mut attrs = Map::new();
        for key in ["name", "description", "parameters", "script", "summary"] {
            attrs.insert(key.into(), data.get(key).cloned().unwrap_or(Value::Null));
        }
        let contracts = data.get("secret_contracts").cloned();
        let contracts = contracts.filter(|v| !matches!(v, Value::Null | Value::Bool(false)));
        attrs.insert("secret_contracts".into(), contracts.unwrap_or(json!([])));
        attrs.insert("tool_name".into(), json!(name));
        let mut draft = tool.draft();
        ai_tool::assign(&mut tool, &mut draft, &ai_tool::Permitted { attrs });
        let errors = ai_tool::validate(conn, cx.i18n, &tool, &draft).await?;
        if !errors.is_empty() {
            return Ok(Err(record_invalid(&errors)));
        }
        if tool.parameters.is_null() {
            return Err(
                Unsupported("importing a custom tool without parameters (Rails raises)").into(),
            );
        }
        ai_tool::save(conn, &mut tool, before.as_ref()).await?;
        if overwrite {
            ai_tool::prune_orphan_bindings(conn, &tool).await?;
        }
        ids.push((tool.tool_name.clone(), tool.id));
    }
    Ok(Ok(ids))
}

/// `transform_tools_for_import`: custom tools' names made ids.
async fn import_tools(
    conn: &mut PgConnection,
    raw: Option<&Value>,
    ids: &[(String, i64)],
) -> Imported<Value> {
    let Some(raw) = raw.filter(|v| present(v)) else {
        return Ok(Ok(json!([])));
    };
    let Some(configs) = raw.as_array() else {
        return Err(Unsupported("an import's agent tools that are not a list").into());
    };
    let mut out = Vec::new();
    for config in configs {
        let Some(name) = custom_name(config) else {
            out.push(config.clone());
            continue;
        };
        // The last one imported under a name wins, as in the map.
        let id = match ids.iter().rev().find(|(n, _)| n == name) {
            Some((_, id)) => Some(*id),
            None => find_tool(conn, name).await?.map(|t| t.id),
        };
        let Some(id) = id else {
            return Ok(Err(ImportError::Failed(format!(
                "Custom tool '{name}' not found"
            ))));
        };
        out.push(json!([
            format!("custom-{id}"),
            config.get(1),
            config.get(2)
        ]));
    }
    Ok(Ok(Value::Array(out)))
}

/// `Array(ids).filter_map { |id| Integer(id, exception: false) }`
fn group_ids(raw: &Value) -> Vec<i64> {
    let items = match raw {
        Value::Null | Value::Object(_) => return Vec::new(),
        Value::Array(items) => items.clone(),
        other => vec![other.clone()],
    };
    items
        .iter()
        .filter_map(|v| match v {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .collect()
}

/// `resolve_subagent_ids`
async fn import_subagents(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    raw: &Value,
) -> Imported<Vec<i64>> {
    let stop = |names: &[String]| {
        let message = t(
            cx.i18n,
            "discourse_ai.errors.subagents_missing",
            &[("names", &names.join(", "))],
        );
        conflict(message, "subagents", names)
    };
    let Some(items) = raw.as_array() else {
        return Ok(Err(stop(&[cast_string(raw).unwrap_or_default()])));
    };
    let names = names_of(items);
    let missing = missing(conn, "ai_agents", &names).await?;
    if !missing.is_empty() {
        return Ok(Err(stop(&missing)));
    }
    let mut ids = Vec::new();
    for name in &names {
        ids.extend(find_agent(conn, name).await?.map(|a| a.id));
    }
    Ok(Ok(ids))
}

/// `import!(overwrite:)` in the caller's transaction, which it rolls back
/// on an error.
pub async fn import(
    conn: &mut PgConnection,
    cx: &BotUserContext<'_>,
    data: &Map<String, Value>,
    overwrite: bool,
) -> Imported<AiAgent> {
    let empty = Map::new();
    let given = data["agent"].as_object().unwrap_or(&empty);
    if !overwrite && let Err(e) = check_conflicts(conn, cx, data, given).await? {
        return Ok(Err(e));
    }
    let name = given.get("name").and_then(cast_string);
    let existing = match &name {
        Some(name) => find_agent(conn, name).await?,
        None => None,
    };
    if let Some(agent) = existing.as_ref().filter(|a| a.external_bot) {
        let message = t(
            cx.i18n,
            "discourse_ai.errors.agent_already_exists",
            &[("name", &agent.name)],
        );
        return Ok(Err(ImportError::Conflicts(message, Map::new())));
    }
    let ids = match import_custom_tools(conn, cx, &custom_tools(data)?, overwrite).await? {
        Ok(ids) => ids,
        Err(e) => return Ok(Err(e)),
    };
    let mut attrs = Map::new();
    for key in [
        "description",
        "system_prompt",
        "temperature",
        "top_p",
        "thinking_effort",
    ] {
        attrs.insert(key.into(), given.get(key).cloned().unwrap_or(Value::Null));
    }
    match import_tools(conn, given.get("tools"), &ids).await? {
        Ok(tools) => attrs.insert("tools".into(), tools),
        Err(e) => return Ok(Err(e)),
    };
    if let Some(groups) = given.get("allowed_group_ids") {
        attrs.insert("allowed_group_ids".into(), json!(group_ids(groups)));
    }
    let servers = server_names(given.get("mcp_servers"))?;
    let missing = missing(conn, "ai_mcp_servers", &servers).await?;
    if !missing.is_empty() {
        let message = t(
            cx.i18n,
            "discourse_ai.errors.mcp_server_missing",
            &[("names", &missing.join(", "))],
        );
        return Ok(Err(conflict(message, "mcp_servers", &missing)));
    }
    if !servers.is_empty() {
        return Err(Unsupported("importing an agent's MCP servers (ROADMAP 202f)").into());
    }
    if let Some(raw) = given.get("subagents") {
        match import_subagents(conn, cx, raw).await? {
            Ok(ids) => attrs.insert("subagent_ids".into(), json!(ids)),
            Err(e) => return Ok(Err(e)),
        };
    }
    let mut agent = match &existing {
        Some(agent) => agent.clone(),
        None => {
            attrs.insert("name".into(), json!(name));
            AiAgent::new()
        }
    };
    let (mut raw, mut nils) = (Raw::new(), Nils::default());
    let permitted = Permitted {
        attrs,
        ..Default::default()
    };
    ai_agent::assign(&mut agent, &permitted, &mut raw, &mut nils);
    let given_json = |key: &str| given.get(key).filter(|v| !v.is_null()).cloned();
    agent.examples = given_json("examples");
    agent.response_format = given_json("response_format");
    let errors = ai_agent::validate(
        conn,
        &ValidationContext {
            i18n: cx.i18n,
            defs: cx.defs,
            settings: cx.settings,
            before: existing.as_ref(),
            raw: &raw,
            nils: &nils,
        },
        &agent,
    )
    .await?;
    if !errors.is_empty() {
        return Ok(Err(record_invalid(&errors)));
    }
    ai_agent::save(conn, cx.settings, &mut agent, existing.as_ref()).await?;
    // sync_mcp_server_assignments with none: an overwritten agent's go.
    sqlx::query("DELETE FROM ai_agent_mcp_servers WHERE ai_agent_id = $1")
        .bind(agent.id)
        .execute(&mut *conn)
        .await?;
    Ok(Ok(agent))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_nils_from_lists_as_rails_params_do() {
        let v = json!({ "a": [["Search", null, false], null], "b": null });
        assert_eq!(munge(&v), json!({ "a": [["Search", false]], "b": null }));
    }

    #[test]
    fn reads_group_ids_as_integers() {
        assert_eq!(group_ids(&json!([10, "11", "x", null, 2.7])), [10, 11, 2]);
        assert_eq!(group_ids(&json!("3")), [3]);
        assert!(group_ids(&Value::Null).is_empty());
    }

    #[test]
    fn reads_the_old_persona_key() {
        let data = json!({ "persona": { "name": "A" } });
        let data = payload(data.as_object().unwrap()).ok().unwrap();
        assert_eq!(data["agent"]["name"], "A");
    }
}
