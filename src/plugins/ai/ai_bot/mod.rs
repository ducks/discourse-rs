//! `DiscourseAi::AiBot` (lib/ai_bot): the bot on the site, answering
//! private messages and mentions with its agents.

pub mod conversation_route;
pub mod conversation_titler;
pub mod conversations;
pub mod docked;
pub mod external_title;
pub mod job;
pub mod keys;
pub mod page;
pub mod playground;
pub mod reply_lock;
pub mod schedule;
pub mod sharing;
pub mod stream_reply;
pub mod stream_reply_tools;
pub mod tool_approval;
pub mod topic_agent_validator;
pub mod view;

/// The custom fields the bot keeps on its topics and posts.
pub const TOPIC_AI_BOT_PM_FIELD: &str = "is_ai_bot_pm";
pub const TOPIC_AI_AGENT_ID_FIELD: &str = "ai_agent_id";
pub const TOPIC_AI_LLM_MODEL_ID_FIELD: &str = "ai_llm_model_id";
pub const POST_AI_LLM_NAME_FIELD: &str = "ai_llm_name";
pub const POST_AI_LLM_MODEL_ID_FIELD: &str = "ai_llm_model_id";
pub const POST_AI_AGENT_ID_FIELD: &str = "ai_agent_id";
pub const POST_AI_AGENT_AUTHORIZATION_USER_ID_FIELD: &str = "ai_agent_authorization_user_id";
pub const BYPASS_AI_REPLY_CUSTOM_FIELD: &str = "discourse_ai_bypass_ai_reply";
pub const BOT_USER_PREF_ID_CUSTOM_FIELD: &str = "discourse_ai_bot_user_pref_id";
/// `TOPIC_AI_FIELD_ID_MAX_LENGTH`
pub const FIELD_ID_MAX_LENGTH: usize = 20;
