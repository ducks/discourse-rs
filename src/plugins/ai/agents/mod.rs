//! discourse-ai's agents and custom tools (ROADMAP 202b): the built-in
//! tool catalog, custom tools (AiTool), agents (AiAgent) and the admin's
//! model code, and the prompt a running agent makes of a conversation.

pub mod ai_agent;
pub mod ai_tool;
pub mod approvals;
pub mod bot;
pub mod bot_context;
pub mod builtin;
pub mod catalog;
pub mod date_placeholders;
pub mod errors;
pub mod external_bot;
pub mod features;
pub mod rag;
pub mod runtime;
pub mod staff_log;
pub mod tool_availability;
pub mod tool_discovery;
pub mod transfer;
