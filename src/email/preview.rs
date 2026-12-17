//! Port of lib/email/preview.rb: the admin's email preview. A message of a
//! representative type (or a saved email template) built for a user in a
//! language and maybe branded by a theme, rendered as Email::Renderer
//! renders it or sent as an `email_preview`. Credentials in it are
//! deliberately invalid tokens and codes.

use serde_json::{Value, json};
use sqlx::PgConnection;

use super::notification::Built;
use super::sender::Ctx;
use crate::{AppError, Unsupported};

/// `Email::Preview::TYPES`
pub const TYPES: [&str; 11] = [
    "digest",
    "password_reset",
    "password_reset_code",
    "email_login_code",
    "signup",
    "activation_reminder",
    "email_login",
    "admin_login",
    "account_created",
    "confirm_new_email",
    "test_email",
];
pub const PASSWORD_RESET_TOKEN: &str = "preview-password-reset-token";
pub const EMAIL_TOKEN: &str = "preview-email-token";
pub const LOGIN_CODE: &str = "PREVIEW";

/// `Email::Preview.message_types`
pub fn message_types(i18n: &crate::i18n::I18n) -> Vec<Value> {
    TYPES
        .iter()
        .map(|t| {
            let title = i18n
                .t(&format!("admin_js.admin.email.preview_types.{t}"))
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("Translation missing: en.admin_js.admin.email.preview_types.{t}")
                });
            json!({"id": t, "title": title})
        })
        .collect()
}

/// `Email::Preview.email_templates`: every editable template and its title.
pub fn email_templates(i18n: &crate::i18n::I18n) -> Result<Vec<Value>, AppError> {
    crate::admin::routes::email_templates::EMAIL_KEYS
        .iter()
        .map(|key| {
            Ok(json!({
                "id": key,
                "title": crate::admin::routes::email_templates::title(i18n, key)?,
            }))
        })
        .collect()
}

/// `Email::Preview.branding_themes`
pub async fn branding_themes(conn: &mut PgConnection) -> Result<Vec<Value>, AppError> {
    Ok(super::theme_renderer::branding_themes(conn)
        .await?
        .into_iter()
        .map(|t| json!({"id": t.id, "title": t.name}))
        .collect())
}

/// The user the preview is built for.
pub struct User {
    pub id: i32,
    pub email: String,
    pub has_password: bool,
}

pub struct Preview {
    user: User,
    email_type: String,
    template_key: Option<String>,
    since: Option<chrono::NaiveDateTime>,
    theme_id: Option<i32>,
}

/// Why the preview's parameters were refused: Discourse::InvalidParameters'
/// message.
pub struct Invalid(pub String);

impl Preview {
    /// `Email::Preview.new(user:, email_type:, locale:, since:, theme_id:)`
    pub async fn new(
        conn: &mut PgConnection,
        ctx: &Ctx<'_>,
        user: User,
        email_type: Option<&str>,
        locale: Option<&str>,
        since: Option<&str>,
        theme_id: Option<&str>,
    ) -> Result<Result<Preview, Invalid>, AppError> {
        let t = |key: &str| {
            ctx.i18n
                .t(&format!("email_settings.{key}"))
                .unwrap_or(key)
                .to_string()
        };
        let email_type = email_type
            .filter(|t| !crate::ruby::is_blank(t))
            .unwrap_or("digest")
            .to_string();
        let locale = match locale.filter(|l| !crate::ruby::is_blank(l)) {
            Some(l) => l.to_string(),
            None => {
                let own: Option<String> =
                    sqlx::query_scalar("SELECT locale FROM users WHERE id = $1")
                        .bind(user.id)
                        .fetch_one(&mut *conn)
                        .await?;
                ctx.settings.effective_locale(own.as_deref())?
            }
        };
        let template_key = email_type.strip_prefix("template:").map(str::to_string);
        if !crate::themes::locale_available(&locale) {
            return Ok(Err(Invalid(t("invalid_preview_locale"))));
        }
        let valid_template = template_key
            .as_deref()
            .is_some_and(|k| crate::admin::routes::email_templates::EMAIL_KEYS.contains(&k));
        if !TYPES.contains(&email_type.as_str()) && !valid_template {
            return Ok(Err(Invalid(t("invalid_preview_type"))));
        }
        let since = if email_type == "digest" {
            // Time.zone.parse: nil or an error is the parameter refused.
            let parsed: Option<chrono::NaiveDateTime> = match since {
                Some(text) => sqlx::query_scalar("SELECT ($1::timestamptz AT TIME ZONE 'UTC')")
                    .bind(text)
                    .fetch_one(&mut *conn)
                    .await
                    .ok(),
                None => None,
            };
            match parsed {
                Some(at) => Some(at),
                None => return Ok(Err(Invalid("last_seen_at".into()))),
            }
        } else {
            None
        };
        let theme_id = match theme_id.filter(|id| !crate::ruby::is_blank(id)) {
            None => None,
            Some(id) => {
                static ID: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
                    regex::Regex::new(r"\A[1-9][0-9]{0,9}\z").expect("a valid regex")
                });
                let theme = match id.parse::<i32>() {
                    Ok(n) if ID.is_match(id) => {
                        super::theme_renderer::branding_theme(&mut *conn, n).await?
                    }
                    _ => None,
                };
                match theme {
                    Some(theme) => Some(theme.id),
                    None => return Ok(Err(Invalid(t("invalid_preview_theme")))),
                }
            }
        };
        // Only English strings are vendored.
        if locale != "en" {
            return Err(Unsupported("email previews in locales other than English").into());
        }
        Ok(Ok(Preview {
            user,
            email_type,
            template_key,
            since,
            theme_id,
        }))
    }

    pub fn is_digest(&self) -> bool {
        self.email_type == "digest"
    }

    /// The message (`build_message`), addressed to `to`; None when the
    /// mailer built nothing (`empty?`).
    pub async fn build(
        &self,
        conn: &mut PgConnection,
        ctx: &Ctx<'_>,
        to: &str,
    ) -> Result<Option<Built>, AppError> {
        use super::account;
        let theme = self.theme_id;
        if let Some(key) = &self.template_key {
            let value = |name: &str| -> Result<String, AppError> {
                let key = format!("{key}.{name}");
                ctx.i18n
                    .t(&key)
                    .or_else(|| ctx.i18n.t(&format!("{key}.other")))
                    .map(str::to_string)
                    .ok_or_else(|| Unsupported("an email template without that text").into())
            };
            let subject = value("subject_template")?;
            let body = value("text_body_template")?;
            return Ok(Some(
                account::build_body(conn, ctx, to, &subject, &body, theme).await?,
            ));
        }
        let user_template = |name: &str| format!("user_notifications.{name}");
        let built = match self.email_type.as_str() {
            "digest" => {
                return super::digest::build(
                    conn,
                    ctx,
                    self.user.id,
                    to,
                    &super::digest::Options {
                        since: self.since,
                        skip_unsubscribe_links: true,
                        preview_theme_id: theme,
                    },
                )
                .await;
            }
            "password_reset" => {
                let template = if self.user.has_password {
                    "user_notifications.forgot_password"
                } else {
                    "user_notifications.set_password"
                };
                account::build_with_previewed(
                    conn,
                    ctx,
                    template,
                    self.user.id,
                    "email_token",
                    PASSWORD_RESET_TOKEN,
                    theme,
                )
                .await?
            }
            "password_reset_code" | "email_login_code" => {
                let template = if self.email_type == "password_reset_code" {
                    "password_reset_code_mailer"
                } else {
                    "email_login_code_mailer"
                };
                account::build_template_previewed(
                    conn,
                    ctx,
                    template,
                    to,
                    &[("code", LOGIN_CODE), ("minutes", "10")],
                    None,
                    theme,
                )
                .await?
            }
            "test_email" => {
                account::build_template_previewed(conn, ctx, "test_mailer", to, &[], None, theme)
                    .await?
            }
            other => {
                account::build_with_previewed(
                    conn,
                    ctx,
                    &user_template(other),
                    self.user.id,
                    "email_token",
                    EMAIL_TOKEN,
                    theme,
                )
                .await?
            }
        };
        Ok(Some(built))
    }

    /// `render`: the subject and the HTML and text as Email::Renderer gives
    /// them, with the branding's missing translations.
    pub async fn render(&self, conn: &mut PgConnection, ctx: &Ctx<'_>) -> Result<Value, AppError> {
        let Some(built) = self.build(conn, ctx, &self.user.email).await? else {
            return Ok(json!({"subject": null, "html_content": "", "text_content": ""}));
        };
        let html = super::sender::renderer_html(ctx, &built.html_part)?;
        let text = built.branding.text(&built.message.text);
        let subject = built.message.header("Subject").unwrap_or_default();
        let mut out = json!({
            "subject": subject,
            "html_content": html,
            "text_content": text,
        });
        let missing = built.branding.missing_translations();
        if !missing.is_empty() {
            out["missing_translations"] = json!(missing);
        }
        Ok(out)
    }
}
