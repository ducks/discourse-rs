//! `AiBot::TopicAgentValidator` (lib/ai_bot/topic_agent_validator.rb): the
//! agent and model a new topic asks for, and the bots a new message goes
//! to.

use sqlx::PgConnection;

use super::conversation_route::{agents_for, external_for_conversation};
use super::{FIELD_ID_MAX_LENGTH, TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD};
use crate::AppError;
use crate::guardian::Guardian;
use crate::plugins::ai::agents::ai_agent::AiAgent;
use crate::plugins::ai::llm_model::LlmModel;
use crate::plugins::ai::usage::enabled_chat_bot_ids;
use crate::plugins::ai::{enabled, t};
use crate::posting::Ctx;

/// The topic custom fields the composer may set
/// (`register_editable_topic_custom_field`).
pub const EDITABLE_FIELDS: [&str; 2] = [TOPIC_AI_AGENT_ID_FIELD, TOPIC_AI_LLM_MODEL_ID_FIELD];

struct Validator<'a> {
    ctx: &'a Ctx<'a>,
    user: &'a Guardian,
    private_message: bool,
    errors: Vec<String>,
}

/// `validate`: the topic's errors. `fields` are the new topic's custom
/// fields and `recipients` the lowercase names a message is sent to.
pub async fn validate(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    user: &Guardian,
    private_message: bool,
    fields: &[(String, String)],
    recipients: &[String],
) -> Result<Vec<String>, AppError> {
    if !enabled(ctx.settings)? {
        return Ok(Vec::new());
    }
    let mut v = Validator {
        ctx,
        user,
        private_message,
        errors: Vec::new(),
    };
    let field = |name: &str| {
        fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, value)| value.as_str())
            .filter(|value| !crate::ruby::is_blank(value))
    };
    let agent = v
        .agent_field(&mut *conn, field(TOPIC_AI_AGENT_ID_FIELD))
        .await?;
    v.model_field(
        &mut *conn,
        field(TOPIC_AI_LLM_MODEL_ID_FIELD),
        agent.as_ref(),
    )
    .await?;
    if private_message {
        v.recipients(conn, recipients, agent.as_ref()).await?;
    }
    Ok(v.errors)
}

/// `parse_id`: the id, or the key of what is wrong with it.
fn parse_id<'k>(raw: &str, invalid: &'k str) -> Result<i64, Option<&'k str>> {
    if raw.len() > FIELD_ID_MAX_LENGTH {
        return Err(None);
    }
    super::conversation_route::parse_id(raw).ok_or(Some(invalid))
}

impl Validator<'_> {
    fn error(&mut self, key: &str) {
        let message = t(
            self.ctx.i18n,
            &format!("discourse_ai.ai_bot.errors.{key}"),
            &[],
        );
        self.errors.push(message);
    }

    fn id(&mut self, raw: &str, invalid: &str) -> Option<i64> {
        match parse_id(raw, invalid) {
            Ok(id) => Some(id),
            Err(Some(key)) => {
                self.error(key);
                None
            }
            Err(None) => {
                let max = FIELD_ID_MAX_LENGTH.to_string();
                self.errors.push(t(
                    self.ctx.i18n,
                    "custom_fields.validations.max_value_length",
                    &[("max_value_length", &max)],
                ));
                None
            }
        }
    }

    /// `accessible_agent`
    async fn accessible(
        &self,
        conn: &mut PgConnection,
        id: i64,
    ) -> Result<Option<AiAgent>, AppError> {
        let settings = self.ctx.settings;
        let external = external_for_conversation(&mut *conn, settings, self.user, id).await?;
        if external.is_some() {
            return Ok(external);
        }
        Ok(agents_for(conn, settings, self.user)
            .await?
            .into_iter()
            .find(|a| a.id == id))
    }

    async fn agent_field(
        &mut self,
        conn: &mut PgConnection,
        raw: Option<&str>,
    ) -> Result<Option<AiAgent>, AppError> {
        let Some(id) = raw.and_then(|raw| self.id(raw, "invalid_agent_id")) else {
            return Ok(None);
        };
        let agent = self.accessible(conn, id).await?.filter(|a| {
            if self.private_message {
                a.allow_personal_messages
            } else {
                a.allow_topic_mentions
            }
        });
        if agent.is_none() {
            self.error("invalid_agent_id");
        }
        Ok(agent)
    }

    async fn model_field(
        &mut self,
        conn: &mut PgConnection,
        raw: Option<&str>,
        agent: Option<&AiAgent>,
    ) -> Result<(), AppError> {
        let Some(raw) = raw else {
            return Ok(());
        };
        if agent.is_some_and(|a| a.external_bot) {
            self.error("model_not_selectable");
            return Ok(());
        }
        let Some(id) = self.id(raw, "invalid_model_id") else {
            return Ok(());
        };
        let default = agent.and_then(|a| a.default_llm_id);
        let configured = match default {
            Some(id) => id,
            None => self.ctx.settings.get("ai_default_llm_model")?.to_i(),
        };
        if LlmModel::find(conn, id).await?.is_none()
            || configured != id && !enabled_chat_bot_ids(self.ctx.settings)?.contains(&id)
        {
            self.error("model_not_selectable");
        } else if agent.is_some_and(|a| a.force_default_llm) && default != Some(id) {
            self.error("model_conflicts_with_agent");
        }
        Ok(())
    }

    /// `validate_agent_recipients`
    async fn recipients(
        &mut self,
        conn: &mut PgConnection,
        names: &[String],
        selected: Option<&AiAgent>,
    ) -> Result<(), AppError> {
        let names: Vec<&str> = names.iter().map(|n| n.trim()).collect();
        let ids: Vec<i32> =
            sqlx::query_scalar("SELECT id FROM users WHERE username_lower = ANY($1)")
                .bind(&names)
                .fetch_all(&mut *conn)
                .await?;
        let to_model: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM llm_models WHERE user_id = ANY($1))")
                .bind(&ids)
                .fetch_one(&mut *conn)
                .await?;
        if to_model {
            self.error("cannot_send_pm_to_model");
            return Ok(());
        }
        if selected.is_some_and(|a| a.user_id.is_none_or(|id| !ids.contains(&id))) {
            self.error("agent_recipient_mismatch");
            return Ok(());
        }
        // An external bot enforces its own access.
        let targeted: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM ai_agents WHERE user_id = ANY($1) AND NOT external_bot ORDER BY id",
        )
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
        for id in targeted {
            let agent = self.accessible(&mut *conn, id).await?;
            if !agent.is_some_and(|a| a.allow_personal_messages) {
                self.error("cannot_send_pm_to_agent");
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_too_long_is_told_apart_from_one_that_is_not_a_number() {
        assert_eq!(parse_id("-3", "k"), Ok(-3));
        assert_eq!(parse_id("0", "k"), Err(Some("k")));
        assert_eq!(parse_id("three", "k"), Err(Some("k")));
        assert_eq!(parse_id("123456789012345678901", "k"), Err(None));
    }
}
