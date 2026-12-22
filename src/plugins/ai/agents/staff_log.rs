//! `AiStaffActionLogger` for agents and custom tools: each entity's fields
//! as `"#{value}"` writes them, large text cut (on create) or only said to
//! have changed (on update), and the JSON fields only said to have changed.

use sqlx::PgConnection;

use crate::AppError;
use crate::i18n::I18n;

/// `MAX_TEXT_LENGTH`
const MAX_TEXT_LENGTH: usize = 100;

/// A logged field: its name, value as text (None for nil), whether it is
/// large text, and the value to compare an update with.
pub struct Field {
    pub name: &'static str,
    pub text: Option<String>,
    pub large: bool,
    /// Compared for `initial_value != current_value` (defaults to the text).
    pub compare: Option<String>,
}

impl Field {
    pub fn new(name: &'static str, text: Option<String>) -> Field {
        Field {
            name,
            text,
            large: false,
            compare: None,
        }
    }

    pub fn large(name: &'static str, text: Option<String>) -> Field {
        Field {
            name,
            text,
            large: true,
            compare: None,
        }
    }

    /// A value whose `to_s` and comparison differ (a large JSON value's
    /// `inspect`, compared as data).
    pub fn with_compare(mut self, compare: String) -> Field {
        self.compare = Some(compare);
        self
    }

    fn compared(&self) -> Option<&str> {
        self.compare.as_deref().or(self.text.as_deref())
    }
}

/// `String#truncate(100)`: 97 characters and "...".
fn truncate(s: &str) -> String {
    if s.chars().count() <= MAX_TEXT_LENGTH {
        return s.to_string();
    }
    format!(
        "{}...",
        s.chars().take(MAX_TEXT_LENGTH - 3).collect::<String>()
    )
}

/// `log_creation(type, entity, fields, details)`: the details, then each
/// field (large strings cut).
pub async fn log_creation(
    conn: &mut PgConnection,
    acting_user_id: i32,
    entity_type: &str,
    details: Vec<(&str, String)>,
    fields: &[Field],
    subject: &str,
) -> Result<(), AppError> {
    let mut log = details;
    for field in fields {
        let value = match &field.text {
            Some(s) if field.large && field.compare.is_none() => truncate(s),
            Some(s) => s.clone(),
            None => String::new(),
        };
        log.push((field.name, value));
    }
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        &format!("create_ai_{entity_type}"),
        &log,
        Some(subject),
    )
    .await?;
    Ok(())
}

/// `log_update`: nothing unless a field (or JSON field) changed, then the
/// details and each change.
#[allow(clippy::too_many_arguments)]
pub async fn log_update(
    conn: &mut PgConnection,
    i18n: &I18n,
    acting_user_id: i32,
    entity_type: &str,
    details: Vec<(&str, String)>,
    before: &[Field],
    after: &[Field],
    json_fields: &[(&'static str, String, String)],
    subject: &str,
) -> Result<(), AppError> {
    let updated = crate::plugins::ai::t(i18n, "discourse_ai.ai_staff_action_logger.updated", &[]);
    let mut changes: Vec<(&str, String)> = Vec::new();
    for (old, new) in before.iter().zip(after) {
        if old.compared() == new.compared() {
            continue;
        }
        let long = |f: &Field| {
            f.compare.is_none()
                && f.text
                    .as_deref()
                    .is_some_and(|s| s.chars().count() > MAX_TEXT_LENGTH)
        };
        let change = if new.large || long(old) || long(new) {
            updated.clone()
        } else {
            format!(
                "{} → {}",
                old.text.clone().unwrap_or_default(),
                new.text.clone().unwrap_or_default()
            )
        };
        changes.push((new.name, change));
    }
    for (name, old, new) in json_fields {
        if old != new {
            changes.push((name, updated.clone()));
        }
    }
    if changes.is_empty() {
        return Ok(());
    }
    let mut log = details;
    log.extend(changes);
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        &format!("update_ai_{entity_type}"),
        &log,
        Some(subject),
    )
    .await?;
    Ok(())
}

/// `log_deletion(type, details)`
pub async fn log_deletion(
    conn: &mut PgConnection,
    acting_user_id: i32,
    entity_type: &str,
    details: Vec<(&str, String)>,
    subject: &str,
) -> Result<(), AppError> {
    crate::staff_action_logs::log_custom_subject(
        conn,
        acting_user_id,
        &format!("delete_ai_{entity_type}"),
        &details,
        Some(subject),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_as_ruby_does() {
        let s = "a".repeat(150);
        let t = truncate(&s);
        assert_eq!(t.chars().count(), 100);
        assert!(t.ends_with("..."));
        assert_eq!(truncate("short"), "short");
    }
}
