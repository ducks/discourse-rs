//! `Dialects::XmlTools` (dialects/xml_tools.rb): tools described in the
//! system prompt, with their calls and results as XML in the messages,
//! for a model used without native tools.

use serde_json::Value;

use super::tool_definition::{ToolDefinition, rb_to_s};

/// `DONE_MESSAGE`
pub const DONE_MESSAGE: &str = "Regardless of what you think, REPLY IMMEDIATELY, WITHOUT MAKING ANY FURTHER TOOL CALLS, YOU ARE OUT OF TOOL CALL QUOTA!";

/// `translated_tools`
pub fn translated_tools(tools: &[ToolDefinition]) -> String {
    let mut out = String::new();
    for tool in tools {
        let mut parameters = String::new();
        for p in &tool.parameters {
            parameters.push_str(&format!(
                "<parameter>\n<name>{}</name>\n<type>{}</type>\n<description>{}</description>\n<required>{}</required>\n",
                p.name, p.kind.as_str(), p.description, p.required
            ));
            if let Some(item) = p.item_type {
                parameters.push_str(&format!(
                    "<array_item_type>{}</array_item_type>\n",
                    item.as_str()
                ));
            }
            if let Some(options) = &p.options {
                let options: Vec<String> = options.iter().map(rb_to_s).collect();
                parameters.push_str(&format!("<options>{}</options>\n", options.join(",")));
            }
            parameters.push_str("</parameter>\n");
        }
        out.push_str(&format!(
            "<tool_description>\n<tool_name>{}</tool_name>\n<description>{}</description>\n<parameters>\n{parameters}</parameters>\n</tool_description>\n",
            tool.name, tool.description
        ));
    }
    out
}

/// `instructions`: "" without tools.
pub fn instructions(tools: &[ToolDefinition]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    // Rails' tip on arrays is never given: it looks for a type of "array",
    // and the types are symbols.
    let text = format!(
        "\
In this environment you have access to a set of tools you can use to answer the user's question.
You may call them like this.

<function_calls>
<invoke>
<tool_name>$TOOL_NAME</tool_name>
<parameters>
<$PARAMETER_NAME>$PARAMETER_VALUE</$PARAMETER_NAME>
...
</parameters>
</invoke>
</function_calls>

If you wish to call multiple function in one reply, wrap multiple <invoke>
block in a single <function_calls> block.

- Always prefer to lead with tool calls, if you need to execute any.
- Avoid all niceties prior to tool calls, Eg: \"Let me look this up for you..\" etc.
- DO NOT encode HTML entities in tool calls. You may use <![CDATA[...]]> for encoding if required.
Here are the complete list of tools available:

<tools>
{}</tools>",
        translated_tools(tools)
    );
    crate::ruby::strip(&text).to_string()
}

/// `from_raw_tool`: a tool's result; `done` adds that no more calls are
/// allowed (`inject_done`).
pub fn from_raw_tool(name: Option<&str>, id: Option<&str>, content: &str, done: bool) -> String {
    let result = format!(
        "<function_results>\n<result>\n<tool_name>{}</tool_name>\n<json>\n{content}\n</json>\n</result>\n</function_results>",
        name.or(id).unwrap_or_default()
    );
    if done {
        format!("{result}\n\n{DONE_MESSAGE}")
    } else {
        result
    }
}

/// `from_raw_tool_call`: a call, its content `{"arguments": {...}}`.
pub fn from_raw_tool_call(name: Option<&str>, content: &str) -> Result<String, serde_json::Error> {
    let parsed: Value = serde_json::from_str(content)?;
    let mut parameters = String::new();
    if let Some(arguments) = parsed["arguments"].as_object() {
        parameters.push_str("<parameters>\n");
        for (k, v) in arguments {
            parameters.push_str(&format!("<{k}>{}</{k}>\n", rb_to_s(v)));
        }
        parameters.push_str("</parameters>\n");
    }
    let name = name
        .map(str::to_string)
        .unwrap_or_else(|| rb_to_s(&parsed["name"]));
    Ok(format!(
        "<function_calls>\n<invoke>\n<tool_name>{name}</tool_name>\n{parameters}</invoke>\n</function_calls>"
    ))
}
