//! Port of lib/email/theme_renderer.rb: a theme's email header and footer
//! fields around an email's HTML and text, their `%{key}` placeholders
//! filled from the theme's translations (and `unsubscribe_url` from the
//! recipient's link).
//!
//! The branding theme is the preview's, else the default theme when
//! `enable_email_theme_header_and_footer` is on. Only custom themes that
//! are not components, enabled and supported brand an email.

use std::cell::RefCell;
use std::collections::HashMap;

use sqlx::PgConnection;

use super::notification::html_escape;
use crate::site_settings::SiteSettings;
use crate::themes::{Theme, supported_theme};
use crate::{AppError, Unsupported};

/// `Theme.targets[:email]`
pub const EMAIL_TARGET: i32 = 10;

static PLACEHOLDER: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"%\{([a-zA-Z0-9_.-]+)\}").expect("a valid regex")
});

/// `Email::ThemeRenderer.branding_themes`: custom themes, not components,
/// enabled, ordered by name for the preview's picker.
pub async fn branding_themes(conn: &mut PgConnection) -> Result<Vec<Theme>, AppError> {
    let mut out = Vec::new();
    for theme in Theme::select(
        &mut *conn,
        "WHERE id > 0 AND NOT component AND enabled ORDER BY id",
    )
    .await?
    {
        if supported_theme(&mut *conn, &theme).await? {
            out.push(theme);
        }
    }
    Ok(out)
}

/// A branding theme by id: None unless it would brand an email.
pub async fn branding_theme(conn: &mut PgConnection, id: i32) -> Result<Option<Theme>, AppError> {
    if id <= 0 {
        return Ok(None);
    }
    let Some(theme) = Theme::find(&mut *conn, id).await? else {
        return Ok(None);
    };
    if theme.component || !theme.enabled || !supported_theme(&mut *conn, &theme).await? {
        return Ok(None);
    }
    Ok(Some(theme))
}

#[derive(Debug, Default)]
pub struct ThemeRenderer {
    unsubscribe_url: String,
    base_url: String,
    href_schemes: String,
    /// The mailer's locale (`template_args[:locale]`), for the styles' lang.
    pub locale: Option<String>,
    fields: HashMap<String, String>,
    translations: HashMap<String, String>,
    missing: RefCell<Vec<String>>,
}

impl ThemeRenderer {
    /// `ThemeRenderer.new(unsubscribe_url:, locale:, preview_theme_id:)`
    /// with its branding read.
    pub async fn load(
        conn: &mut PgConnection,
        s: &SiteSettings,
        base_url: &str,
        unsubscribe_url: Option<&str>,
        locale: Option<&str>,
        preview_theme_id: Option<i32>,
    ) -> Result<ThemeRenderer, AppError> {
        let theme_id = match preview_theme_id {
            Some(id) => Some(id),
            None if s.get("enable_email_theme_header_and_footer")?.truthy() => {
                i32::try_from(s.get("default_theme_id")?.to_i()).ok()
            }
            None => None,
        };
        let mut renderer = ThemeRenderer {
            unsubscribe_url: unsubscribe_url
                .filter(|u| !crate::ruby::is_blank(u))
                .map(str::to_string)
                .unwrap_or_else(|| format!("{base_url}/my/preferences")),
            base_url: base_url.to_string(),
            href_schemes: s.get("allowed_href_schemes")?.to_s(),
            locale: locale.map(str::to_string),
            ..Default::default()
        };
        let Some(theme_id) = theme_id.filter(|id| *id > 0) else {
            return Ok(renderer);
        };
        if branding_theme(&mut *conn, theme_id).await?.is_none() {
            return Ok(renderer);
        }
        let fields: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, value FROM theme_fields WHERE theme_id = $1 AND target_id = $2",
        )
        .bind(theme_id)
        .bind(EMAIL_TARGET)
        .fetch_all(&mut *conn)
        .await?;
        renderer.fields = fields.into_iter().collect();
        let keys: Vec<String> = renderer
            .fields
            .values()
            .flat_map(|v| PLACEHOLDER.captures_iter(v).map(|c| c[1].to_string()))
            .filter(|k| k != "unsubscribe_url")
            .collect();
        if keys.is_empty() {
            return Ok(renderer);
        }
        // Theme#translations reads the locale's field, and only English
        // is read here.
        if locale.is_some_and(|l| l != "en") {
            return Err(Unsupported("theme email branding in locales other than English").into());
        }
        for entry in crate::site_texts::theme_translations(&mut *conn, theme_id).await? {
            if keys.contains(&entry.key) {
                let value = entry.overridden.unwrap_or(entry.default);
                renderer.translations.insert(entry.key, value);
            }
        }
        Ok(renderer)
    }

    pub fn html_header(&self) -> String {
        self.fragment("header", true)
    }

    pub fn html_footer(&self) -> String {
        self.fragment("footer", true)
    }

    /// `html(content)`: the bare layout's header, content and footer.
    pub fn html(&self, content: &str) -> String {
        format!("{}{content}{}", self.html_header(), self.html_footer())
    }

    /// `text(content)`: the text header and footer around the text, a blank
    /// line between each present part.
    pub fn text(&self, content: &str) -> String {
        let header = self.text_fragment("header");
        let footer = self.text_fragment("footer");
        if crate::ruby::is_blank(&header) && crate::ruby::is_blank(&footer) {
            return content.to_string();
        }
        [header.as_str(), content, footer.as_str()]
            .into_iter()
            .filter(|p| !crate::ruby::is_blank(p))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    /// `missing_translations.uniq`
    pub fn missing_translations(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for key in self.missing.borrow().iter() {
            if !out.contains(key) {
                out.push(key.clone());
            }
        }
        out
    }

    fn fragment(&self, name: &str, escape: bool) -> String {
        let Some(value) = self.fields.get(name) else {
            return String::new();
        };
        PLACEHOLDER
            .replace_all(value, |c: &regex::Captures| {
                let key = &c[1];
                let replacement = if key == "unsubscribe_url" {
                    Some(self.unsubscribe_url.as_str())
                } else {
                    self.translations.get(key).map(String::as_str)
                };
                match replacement {
                    Some(r) if escape => html_escape(r),
                    Some(r) => r.to_string(),
                    None => {
                        self.missing.borrow_mut().push(key.to_string());
                        c[0].to_string()
                    }
                }
            })
            .into_owned()
    }

    /// The `<name>_text` field, else the HTML one as markdown (sectioning
    /// elements as divs, links and images absolute).
    fn text_fragment(&self, name: &str) -> String {
        let explicit = self.fragment(&format!("{name}_text"), false);
        if !crate::ruby::is_blank(&explicit) {
            return explicit;
        }
        let value = self.fragment(name, true);
        if crate::ruby::is_blank(&value) {
            return String::new();
        }
        let html = super::styles::branding_text_html(&value, &format!("{}/", self.base_url));
        super::html_to_markdown::to_markdown(
            &html,
            &super::html_to_markdown::Options::default(),
            &self.href_schemes,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer(fields: &[(&str, &str)], translations: &[(&str, &str)]) -> ThemeRenderer {
        ThemeRenderer {
            unsubscribe_url: "http://test.localhost/email/unsubscribe/k".into(),
            base_url: "http://test.localhost".into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            translations: translations
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn placeholders_are_escaped_and_missing_ones_kept() {
        let r = renderer(
            &[(
                "header",
                "<p>%{greeting} %{nope} <a href='%{unsubscribe_url}'>x</a></p>",
            )],
            &[("greeting", "Hi & <bye>")],
        );
        assert_eq!(
            r.html_header(),
            "<p>Hi &amp; &lt;bye&gt; %{nope} <a href='http://test.localhost/email/unsubscribe/k'>x</a></p>"
        );
        assert_eq!(r.missing_translations(), vec!["nope".to_string()]);
        assert_eq!(r.html("C"), format!("{}C", r.html_header()));
    }

    #[test]
    fn text_prefers_the_text_fields() {
        let r = renderer(
            &[("header_text", "Hello %{who}"), ("footer", "")],
            &[("who", "<you>")],
        );
        assert_eq!(r.text("body"), "Hello <you>\n\nbody");
        assert_eq!(renderer(&[], &[]).text("body"), "body");
    }
}
