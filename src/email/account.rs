//! The account emails of UserNotifications (`signup`, `forgot_password`,
//! `email_login`, ...): `build_user_email_token_by_template`, which gives
//! Email::MessageBuilder a template and the user's token and nothing else.
//! Without an HTML override, Email::Renderer cooks the text into the
//! layout.

use sqlx::PgConnection;

use super::Message;
use super::notification::{Built, layout, t};
use super::sender::Ctx;
use crate::pretty_text::{self, MarkdownOptions};
use crate::url::Urls;
use crate::{AppError, Unsupported};

/// The email types built from a token template, and their template.
pub fn template_for(email_type: &str, has_password: bool) -> Option<&'static str> {
    Some(match email_type {
        "signup" => "user_notifications.signup",
        "activation_reminder" => "user_notifications.activation_reminder",
        "email_login" => "user_notifications.email_login",
        "forgot_password" if has_password => "user_notifications.forgot_password",
        "forgot_password" => "user_notifications.set_password",
        "confirm_old_email" => "user_notifications.confirm_old_email",
        "confirm_old_email_add" => "user_notifications.confirm_old_email_add",
        "confirm_new_email" => "user_notifications.confirm_new_email",
        _ => return None,
    })
}

/// The account emails without a token and the argument their template
/// takes from the job: (type, template, job argument, template argument).
pub fn plain_template(email_type: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match email_type {
        "notify_old_email" => (
            "user_notifications.notify_old_email",
            "new_email",
            "new_email",
        ),
        "notify_old_email_add" => (
            "user_notifications.notify_old_email_add",
            "new_email",
            "new_email",
        ),
        // account_exists' template names the user's own email.
        "account_exists" => ("user_notifications.account_exists", "", "email"),
        // A newly connected account (8dece8319b1).
        "account_associated" => (
            "user_notifications.account_associated",
            "provider_name",
            "provider_name",
        ),
        _ => return None,
    })
}

/// `build_user_email_token_by_template(template, user, email_token)`
pub async fn build(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    user_id: i32,
    email_token: &str,
) -> Result<Built, AppError> {
    build_with(conn, ctx, template, user_id, "email_token", email_token).await
}

/// `build_email(user.email, template:, locale:, <arg>:, recipient_user:)`;
/// an empty `value` names the user's email.
pub async fn build_with(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    user_id: i32,
    arg: &str,
    value: &str,
) -> Result<Built, AppError> {
    build_with_previewed(conn, ctx, template, user_id, arg, value, None).await
}

/// build_with, branded by the theme an admin's email preview picked.
pub async fn build_with_previewed(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    user_id: i32,
    arg: &str,
    value: &str,
    preview_theme_id: Option<i32>,
) -> Result<Built, AppError> {
    let (to, username) = recipient(conn, ctx, user_id).await?;
    let value = if value.is_empty() { to.as_str() } else { value };
    build_template_previewed(
        conn,
        ctx,
        template,
        &to,
        &[(arg, value), ("recipient_username", &username)],
        Some(user_id),
        preview_theme_id,
    )
    .await
}

/// `build_email(user.email, template:, locale:, **args, recipient_user:)`
pub async fn build_with_args(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    user_id: i32,
    args: &[(&str, &str)],
) -> Result<Built, AppError> {
    let (to, username) = recipient(conn, ctx, user_id).await?;
    let mut extra = args.to_vec();
    extra.push(("recipient_username", &username));
    build_template(conn, ctx, template, &to, &extra, Some(user_id)).await
}

/// The user's email and username; a locale of their own is refused.
async fn recipient(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    user_id: i32,
) -> Result<(String, String), AppError> {
    let s = ctx.settings;
    let (email, username, locale): (Option<String>, String, Option<String>) = sqlx::query_as(
        "SELECT (SELECT email FROM user_emails WHERE user_id = u.id AND \"primary\" LIMIT 1), \
                u.username, u.locale FROM users u WHERE u.id = $1",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    if s.effective_locale(locale.as_deref())? != s.get("default_locale")?.to_s() {
        return Err(Unsupported("account emails in a user's own locale").into());
    }
    let to = email.ok_or(Unsupported("a recipient without an email"))?;
    Ok((to, username))
}

/// `build_email(to, template:, **args)` for a template with no HTML
/// override: `extra` are the template's own arguments, `user_id` the user
/// the text is cooked for (Email::Sender's user).
pub async fn build_template(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    to: &str,
    extra: &[(&str, &str)],
    user_id: Option<i32>,
) -> Result<Built, AppError> {
    build_template_previewed(conn, ctx, template, to, extra, user_id, None).await
}

/// build_template branded by a theme the admin's email preview picked.
pub async fn build_template_previewed(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    template: &str,
    to: &str,
    extra: &[(&str, &str)],
    user_id: Option<i32>,
    preview_theme_id: Option<i32>,
) -> Result<Built, AppError> {
    let s = ctx.settings;
    let default_locale = s.get("default_locale")?.to_s();
    let urls = Urls {
        config: ctx.config,
        settings: s,
    };
    let base_url = urls.base_url()?;
    let site_name = s.get("title")?.to_s();
    let email_prefix = s
        .get("email_prefix")?
        .presence()
        .unwrap_or_else(|| site_name.clone());
    let user_preferences_url = format!("{base_url}/my/preferences");
    let hostname = urls.current_hostname()?;
    let mut args: Vec<(&str, &str)> = vec![
        ("site_name", &site_name),
        ("email_prefix", &email_prefix),
        ("base_url", &base_url),
        ("user_preferences_url", &user_preferences_url),
        ("hostname", &hostname),
        ("optional_re", ""),
        ("optional_pm", ""),
        ("optional_cat", ""),
        ("optional_tags", ""),
    ];
    args.extend_from_slice(extra);
    let preview = ctx
        .i18n
        .t(&format!("{template}.preview"))
        .map(|_| t(ctx, &format!("{template}.preview"), &args))
        .transpose()?;
    // MessageBuilder#subject: an overridden subject template gets the
    // email prefix as site_name and an empty topic title (no topic here,
    // so no category or tags either).
    let subject_override = ctx
        .i18n
        .override_of(&format!("{template}.subject_template"))
        .is_some();
    let subject_key = if subject_override {
        format!("{template}.subject_template")
    } else if s.get("simple_email_subject")?.truthy()
        && ctx
            .i18n
            .t(&format!("{template}.subject_template_improved"))
            .is_some()
    {
        format!("{template}.subject_template_improved")
    } else {
        format!("{template}.subject_template")
    };
    let subject = if subject_override {
        // The first of a name wins: the template's own topic_title over
        // the empty one.
        let mut augmented: Vec<(&str, &str)> = vec![("site_name", &email_prefix)];
        augmented.extend(args.iter().filter(|(k, _)| *k != "site_name"));
        augmented.push(("topic_title", ""));
        t(ctx, &subject_key, &augmented)?
    } else {
        t(ctx, &subject_key, &args)?
    };
    let text = t(ctx, &format!("{template}.text_body_template"), &args)?;
    // MessageBuilder#body: the copy cooked as Markdown has the inviter's
    // name and the topic title escaped twice (the text keeps them).
    let escaped: Vec<(&str, String)> = args
        .iter()
        .filter(|(k, _)| matches!(*k, "inviter_name" | "topic_title"))
        .map(|(k, v)| {
            (
                *k,
                super::notification::html_escape(&super::notification::html_escape(v)),
            )
        })
        .collect();
    let html_source = if escaped.is_empty() {
        None
    } else {
        let mut html_args: Vec<(&str, &str)> =
            escaped.iter().map(|(k, v)| (*k, v.as_str())).collect();
        html_args.extend(args.iter().copied());
        Some(t(
            ctx,
            &format!("{template}.text_body_template"),
            &html_args,
        )?)
        .filter(|source| *source != text)
    };

    // Email::Renderer#html without an HTML part: the text (or its escaped
    // copy), unescaped and cooked, in the layout with the preview.
    let unescaped =
        html_escape::decode_html_entities(html_source.as_deref().unwrap_or(&text)).into_owned();
    let cooked = pretty_text::cook(
        ctx.host,
        &unescaped,
        &MarkdownOptions {
            user_id: user_id.map(i64::from),
            ..Default::default()
        },
    )
    .await?;
    let preview_html = match &preview {
        Some(p) if !p.trim().is_empty() => {
            pretty_text::cook(ctx.host, p, &MarkdownOptions::default()).await?
        }
        _ => String::new(),
    };
    let branding = super::theme_renderer::ThemeRenderer::load(
        &mut *conn,
        s,
        &base_url,
        None,
        Some(&default_locale),
        preview_theme_id,
    )
    .await?;
    let html_part = layout(
        &super::notification::email_template(s)?,
        &cooked,
        &default_locale.replacen('_', "-", 1),
        &preview_html,
        &branding,
    );

    // header_args: no unsubscribe, post or topic; Reply-To is the From.
    let notification_email = s.get("notification_email")?.to_s();
    let site_title = s.get("email_site_title")?.presence().unwrap_or(site_name);
    let cleanup = |name: &str| name.replace([':', '<', '>', ',', '"'], "");
    let from = format!("\"{}\" <{notification_email}>", cleanup(&site_title));
    let mut headers = vec![
        ("To".to_string(), to.to_string()),
        ("Subject".to_string(), subject),
        ("From".to_string(), from.clone()),
    ];
    if let Some(p) = preview.filter(|p| !p.trim().is_empty()) {
        headers.push(("X-Discourse-Email-Preview".into(), p));
    }
    headers.push(("X-Auto-Response-Suppress".into(), "All".into()));
    headers.push(("x-ms-reactions".into(), "disallow".into()));
    headers.push(("Reply-To".into(), from));
    for item in s.get("email_custom_headers")?.to_s().split('|') {
        if let Some((name, value)) = item.split_once(':') {
            let (name, value) = (name.trim(), value.trim());
            if !name.is_empty() && !value.is_empty() {
                headers.push((name.to_string(), value.to_string()));
            }
        }
    }
    Ok(Built {
        message: Message {
            headers,
            text,
            html: None,
        },
        html_part,
        view_rendered: false,
        branding,
    })
}

/// `TestMailer.send_template_preview(to, subject:, body:, locale:)`: an
/// email of the subject and body as given (no template, so no preview
/// line), the body cooked into the layout.
pub async fn build_body(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    to: &str,
    subject: &str,
    body: &str,
    preview_theme_id: Option<i32>,
) -> Result<Built, AppError> {
    let s = ctx.settings;
    let default_locale = s.get("default_locale")?.to_s();
    let base_url = Urls {
        config: ctx.config,
        settings: s,
    }
    .base_url()?;
    let unescaped = html_escape::decode_html_entities(body).into_owned();
    let cooked = pretty_text::cook(ctx.host, &unescaped, &MarkdownOptions::default()).await?;
    let branding = super::theme_renderer::ThemeRenderer::load(
        &mut *conn,
        s,
        &base_url,
        None,
        Some(&default_locale),
        preview_theme_id,
    )
    .await?;
    let html_part = layout(
        &super::notification::email_template(s)?,
        &cooked,
        &default_locale.replacen('_', "-", 1),
        "",
        &branding,
    );
    let notification_email = s.get("notification_email")?.to_s();
    let site_title = s
        .get("email_site_title")?
        .presence()
        .unwrap_or(s.get("title")?.to_s());
    let cleanup = |name: &str| name.replace([':', '<', '>', ',', '"'], "");
    let from = format!("\"{}\" <{notification_email}>", cleanup(&site_title));
    let mut headers = vec![
        ("To".to_string(), to.to_string()),
        ("Subject".to_string(), subject.to_string()),
        ("From".to_string(), from.clone()),
        ("X-Auto-Response-Suppress".to_string(), "All".to_string()),
        ("x-ms-reactions".to_string(), "disallow".to_string()),
        ("Reply-To".to_string(), from),
    ];
    for item in s.get("email_custom_headers")?.to_s().split('|') {
        if let Some((name, value)) = item.split_once(':') {
            let (name, value) = (name.trim(), value.trim());
            if !name.is_empty() && !value.is_empty() {
                headers.push((name.to_string(), value.to_string()));
            }
        }
    }
    Ok(Built {
        message: Message {
            headers,
            text: body.to_string(),
            html: None,
        },
        html_part,
        view_rendered: false,
        branding,
    })
}

/// The emails telling a user of a penalty: (type, the users column with
/// its end, the template, the template's argument for that end).
pub fn penalty_template(email_type: &str) -> Option<(&'static str, &'static str, &'static str)> {
    // account_silenced went with the moderator_silence system message
    // (ea0efdc105e).
    Some(match email_type {
        "account_suspended" => (
            "suspended_till",
            "user_notifications.account_suspended",
            "suspended_till",
        ),
        _ => return None,
    })
}

/// A penalty's end in the user's timezone, through `key`'s
/// `date_with_timezone`: `I18n.l(till, format: :long)` and its
/// `formatted_offset`. A timezone ActiveSupport does not know falls back
/// to UTC (f3067bbc7d3, d50426d12dd).
pub fn penalty_end(
    i18n: &crate::i18n::I18n,
    key: &str,
    till: chrono::NaiveDateTime,
    timezone: Option<&str>,
) -> String {
    let zone: chrono_tz::Tz = timezone
        .filter(|z| !z.trim().is_empty())
        .and_then(|z| z.parse().ok())
        .unwrap_or(chrono_tz::UTC);
    let at = chrono::TimeZone::from_utc_datetime(&zone, &till);
    let date = at.format("%B %-d, %Y, %l:%M%P").to_string();
    // `formatted_offset`: +HH:MM.
    let offset = at.format("%:z").to_string();
    i18n.t_with(key, &[("date", &date), ("offset", &offset)])
        .unwrap_or(date)
}

/// `UserNotifications#account_suspended`: nothing
/// without the user history; a penalty past 100 years from now uses the
/// `_forever` template, any other names its end in the user's timezone
/// (`I18n.l(till, format: :long)`). The reason is the history's details.
pub async fn penalty(
    conn: &mut PgConnection,
    ctx: &Ctx<'_>,
    email_type: &str,
    user_id: i32,
    user_history_id: Option<i64>,
) -> Result<Option<Built>, AppError> {
    let (column, template, arg) =
        penalty_template(email_type).ok_or(Unsupported("this email type"))?;
    let Some(history_id) = user_history_id else {
        return Ok(None);
    };
    let details: Option<Option<String>> =
        sqlx::query_scalar("SELECT details FROM user_histories WHERE id = $1")
            .bind(history_id as i32)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(details) = details else {
        return Ok(None);
    };
    let (till, forever, timezone): (Option<chrono::NaiveDateTime>, Option<bool>, Option<String>) =
        sqlx::query_as(&format!(
            "SELECT u.{column}, u.{column} > now() + interval '100 years', o.timezone \
             FROM users u LEFT JOIN user_options o ON o.user_id = u.id WHERE u.id = $1"
        ))
        .bind(user_id)
        .fetch_one(&mut *conn)
        .await?;
    // silenced_forever? on a user no longer penalized raises.
    let (Some(till), Some(forever)) = (till, forever) else {
        return Err(Unsupported("a penalty email for a user no longer penalized").into());
    };
    let reason = details.unwrap_or_default();
    if forever {
        return build_with_args(
            conn,
            ctx,
            &format!("{template}_forever"),
            user_id,
            &[("reason", &reason)],
        )
        .await
        .map(Some);
    }
    let when = penalty_end(
        ctx.i18n,
        &format!("{template}.date_with_timezone"),
        till,
        timezone.as_deref(),
    );
    build_with_args(
        conn,
        ctx,
        template,
        user_id,
        &[("reason", &reason), (arg, &when)],
    )
    .await
    .map(Some)
}
