//! `available_for_context?` of the agent tools: which of them a
//! conversation may be given, by who asks and who else reads the reply.
//! The tools that ask an MCP tool or the site's appearance whether they can
//! run answer when they are ported (ROADMAP 202b6); they are refused for
//! those who may have them.

use sqlx::PgConnection;

use super::bot_context::BotContext;
use super::catalog::ToolDef;
use crate::guardian::Guardian;
use crate::site_settings::SiteSettings;
use crate::{AppError, Unsupported};

/// `Topic::PRIVATE_MESSAGE` subtype of an official warning
/// (`TopicSubtype.moderator_warning`).
const MODERATOR_WARNING: &str = "moderator_warning";
const SYSTEM_USER_ID: i32 = -1;

/// What the tools ask about a conversation, each asked once.
pub struct Availability<'a> {
    settings: &'a SiteSettings,
    context: &'a BotContext,
    guardian: Option<Guardian>,
    members: Option<Option<Vec<i32>>>,
}

impl<'a> Availability<'a> {
    pub async fn new(
        conn: &mut PgConnection,
        settings: &'a SiteSettings,
        context: &'a BotContext,
    ) -> Result<Availability<'a>, AppError> {
        let guardian = match &context.user {
            Some(user) => Some(Guardian::for_user(conn, user).await?),
            None => None,
        };
        Ok(Availability {
            settings,
            context,
            guardian,
            members: None,
        })
    }

    /// `tool.available_for_context?(context)`
    pub async fn check(
        &mut self,
        conn: &mut PgConnection,
        tool: &ToolDef,
    ) -> Result<bool, AppError> {
        if !tool.restricted && !tool.private_conversation_only {
            return Ok(true);
        }
        // Every one of these needs someone who asks.
        let Some(guardian) = self.guardian.clone() else {
            return match tool.id.as_str() {
                "ListEvents" | "ReadDocumentationIndex" => Err(later()),
                _ => Ok(false),
            };
        };
        let (admin, staff) = (guardian.is_admin(), guardian.is_staff());
        let own = match tool.id.as_str() {
            "GetCurrentUser" => return self.is_requester(conn).await,
            "FindCategory" | "DeleteCategory" | "SetCategoryPermissions" => {
                return Ok(self.manages_categories(&guardian)? && self.only_bots_read(conn).await?);
            }
            "GetCategory" => return self.alone_with_the_bot(conn).await,
            "LoadAdminTools" => return Ok(admin),
            "ListMcpActivity" => return Ok(admin && self.private_conversation(conn).await?),
            "GetPostRevision"
            | "GetReviewQueueCount"
            | "GetReviewable"
            | "ListReviewableTopics" => {
                crate::notifications::feed::can_see_review_queue(conn, self.settings, &guardian)
                    .await?
            }
            "GetTagGroup" | "GetUserModerationSummary" | "ListReports" | "ListTagGroups" => staff,
            "GetTheme" | "GetWebhook" | "ListThemes" | "ListWebhookDeliveries" | "ListWebhooks" => {
                admin
            }
            "GetDraft"
            | "ListBookmarks"
            | "ListGroupMembershipRequests"
            | "ListNotifications"
            | "ListReviewables"
            | "ListUpcomingChanges"
            | "ReadSiteSetting" => true,
            // `mcp_tool.available?`, and what an administrator may change.
            "GetSetupGuide"
            | "GetSourceVersion"
            | "ListAuthoringGuides"
            | "ReadAuthoringGuide"
            | "ReadSource"
            | "SearchSource" => {
                if admin && self.private_conversation(conn).await? {
                    return Err(later());
                }
                return Ok(false);
            }
            "ActivateAppearanceChange"
            | "ConnectAiApp"
            | "EnableMcpThemeAccess"
            | "GenerateAppearanceChange"
            | "InstallPopularTheme"
            | "ListAppearanceChanges"
            | "RevertAppearanceChange"
            | "SaveAppearanceChange"
            | "ThemeAppHandoff" => {
                if admin {
                    return Err(later());
                }
                return Ok(false);
            }
            _ => return Err(later()),
        };
        Ok(own && (!tool.private_conversation_only || self.private_conversation(conn).await?))
    }

    /// `GetCurrentUser`: a person, not an agent running as its own user.
    async fn is_requester(&self, conn: &mut PgConnection) -> Result<bool, AppError> {
        let Some(user) = self.context.user.as_ref().filter(|u| u.id > 0) else {
            return Ok(false);
        };
        Ok(
            sqlx::query_scalar("SELECT NOT EXISTS (SELECT 1 FROM ai_agents WHERE user_id = $1)")
                .bind(user.id)
                .fetch_one(conn)
                .await?,
        )
    }

    /// `can_create_category?`
    fn manages_categories(&self, guardian: &Guardian) -> Result<bool, AppError> {
        Ok(guardian.is_admin()
            || guardian.is_moderator()
                && self.settings.get("moderators_manage_categories")?.truthy())
    }

    /// `FindCategory.private_conversation?`
    async fn only_bots_read(&mut self, conn: &mut PgConnection) -> Result<bool, AppError> {
        let user_id = self.context.user.as_ref().map(|u| u.id);
        Ok(self
            .member_ids(conn)
            .await?
            .is_some_and(|ids| ids.iter().all(|id| Some(*id) == user_id || *id <= 0)))
    }

    /// `McpAppSetup.private_conversation?`: read by the user and the bots
    /// that answer with a model.
    async fn private_conversation(&mut self, conn: &mut PgConnection) -> Result<bool, AppError> {
        let Some(user_id) = self.context.user.as_ref().map(|u| u.id) else {
            return Ok(false);
        };
        let Some(ids) = self.member_ids(&mut *conn).await? else {
            return Ok(false);
        };
        let bots = llm_bot_ids(conn).await?;
        Ok(ids
            .iter()
            .all(|id| *id == user_id || *id == SYSTEM_USER_ID || bots.contains(id)))
    }

    /// `GetCategory.guardian_for`: a manager of categories with one bot.
    async fn alone_with_the_bot(&mut self, conn: &mut PgConnection) -> Result<bool, AppError> {
        let Some(user_id) = self.context.user.as_ref().map(|u| u.id) else {
            return Ok(false);
        };
        let reader = self.context.guardian.as_ref().or(self.guardian.as_ref());
        let manages = match reader {
            Some(g) => g.user_id() == Some(user_id) && self.manages_categories(g)?,
            None => false,
        };
        if !self.context.server_owned_tools || !manages {
            return Ok(false);
        }
        let Some(ids) = self.member_ids(&mut *conn).await? else {
            return Ok(false);
        };
        if ids.len() != 2 || !ids.contains(&user_id) {
            return Ok(false);
        }
        let Some(other) = ids.into_iter().find(|id| *id != user_id) else {
            return Ok(false);
        };
        Ok(other == SYSTEM_USER_ID || llm_bot_ids(conn).await?.contains(&other))
    }

    /// `FindCategory.conversation_member_ids`: who reads a personal message
    /// or a chat between users, None when more people than its members do.
    async fn member_ids(&mut self, conn: &mut PgConnection) -> Result<Option<Vec<i32>>, AppError> {
        if let Some(members) = &self.members {
            return Ok(members.clone());
        }
        let members = self.load_member_ids(conn).await?;
        self.members = Some(members.clone());
        Ok(members)
    }

    async fn load_member_ids(&self, conn: &mut PgConnection) -> Result<Option<Vec<i32>>, AppError> {
        if let Some(channel_id) = self.context.channel_id {
            let direct: Option<i64> = sqlx::query_scalar(
                "SELECT chatable_id FROM chat_channels \
                 WHERE id = $1 AND deleted_at IS NULL AND chatable_type = 'DirectMessage'",
            )
            .bind(channel_id)
            .fetch_optional(&mut *conn)
            .await?;
            let Some(direct) = direct else {
                return Ok(None);
            };
            return Ok(Some(
                sqlx::query_scalar(
                    "SELECT user_id::int FROM direct_message_users \
                     WHERE direct_message_channel_id = $1 ORDER BY id",
                )
                .bind(direct)
                .fetch_all(conn)
                .await?,
            ));
        }
        let Some(topic_id) = self
            .context
            .topic_id
            .filter(|_| self.context.private_message)
        else {
            return Ok(None);
        };
        // Moderators read a message that was flagged or is a warning.
        let min_score = crate::reviewables::min_score(&mut *conn, self.settings).await?;
        let open: Option<bool> = sqlx::query_scalar(
            "SELECT COALESCE(t.subtype = $2, FALSE) \
               OR EXISTS (SELECT 1 FROM topic_allowed_groups g WHERE g.topic_id = t.id) \
               OR EXISTS (SELECT 1 FROM reviewables r WHERE r.topic_id = t.id \
                  AND r.type = 'ReviewableFlaggedPost' AND r.status = 0 AND r.score >= $3) \
             FROM topics t WHERE t.id = $1 AND t.deleted_at IS NULL",
        )
        .bind(topic_id)
        .bind(MODERATOR_WARNING)
        .bind(min_score)
        .fetch_optional(&mut *conn)
        .await?;
        if open != Some(false) {
            return Ok(None);
        }
        Ok(Some(
            sqlx::query_scalar("SELECT user_id FROM topic_allowed_users WHERE topic_id = $1")
                .bind(topic_id)
                .fetch_all(conn)
                .await?,
        ))
    }
}

/// The users of the agents and models that answer with a model.
async fn llm_bot_ids(conn: &mut PgConnection) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT user_id::int FROM ai_agents WHERE NOT external_bot AND user_id IS NOT NULL \
         UNION SELECT user_id::int FROM llm_models WHERE user_id IS NOT NULL",
    )
    .fetch_all(conn)
    .await
}

fn later() -> AppError {
    Unsupported("an agent tool that is not ported yet (ROADMAP 202b6)").into()
}
