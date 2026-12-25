//! `DiscourseSolved::CategorySetting`: a category's solved options, a row
//! of `discourse_solved_category_settings` each, the defaults without one
//! (`AcceptedAnswerCache.settings_for`). They were category custom fields
//! until e7a19de216a; what is left of those is ignored.

use std::collections::HashMap;

use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::plugins::documentation::writes::cast_bool;
use crate::{AppError, Unsupported};

/// `LEGACY_CATEGORY_CUSTOM_FIELDS`
pub const LEGACY_CUSTOM_FIELDS: [&str; 5] = [
    ENABLE_ACCEPTED_ANSWERS,
    "notify_on_staff_accept_solved",
    "empty_box_on_unsolved",
    "enable_shared_issues",
    "solved_topics_auto_close_hours",
];

pub const ENABLE_ACCEPTED_ANSWERS: &str = "enable_accepted_answers";

/// `DiscourseSolved::MAX_AUTO_CLOSE_HOURS` (20.years in hours, of
/// 365.2425 days each).
pub const MAX_AUTO_CLOSE_HOURS: i64 = 20 * 31_556_952 / 3600;

/// The Support type's keys of `category_type_settings`; its schema leaves
/// some out (`configuration_schema_keys(:category_settings)`).
pub const AUTO_CLOSE_HOURS_KEY: &str = "solved_topics_auto_close_hours";
pub const NOTIFY_KEY: &str = "notify_on_staff_accept_solved";
pub const EMPTY_BOX_KEY: &str = "empty_box_on_unsolved";
pub const SHARED_ISSUES_KEY: &str = "shared_issues_enabled";
pub const TYPE_SETTING_KEYS: [&str; 4] = [
    AUTO_CLOSE_HOURS_KEY,
    NOTIFY_KEY,
    EMPTY_BOX_KEY,
    SHARED_ISSUES_KEY,
];

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct CategorySettings {
    pub enable_accepted_answers: bool,
    pub notify_on_staff_accept_solved: bool,
    pub empty_box_on_unsolved: bool,
    pub shared_issues_enabled: bool,
    pub auto_close_hours: i32,
}

/// `AcceptedAnswerCache::DEFAULT_SETTINGS`, and the columns' defaults.
impl Default for CategorySettings {
    fn default() -> Self {
        CategorySettings {
            enable_accepted_answers: false,
            notify_on_staff_accept_solved: false,
            empty_box_on_unsolved: false,
            shared_issues_enabled: true,
            auto_close_hours: 0,
        }
    }
}

const COLUMNS: &str = "enable_accepted_answers, notify_on_staff_accept_solved, \
     empty_box_on_unsolved, shared_issues_enabled, auto_close_hours";

impl CategorySettings {
    async fn find(conn: &mut PgConnection, category_id: i32) -> Result<Option<Self>, sqlx::Error> {
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM discourse_solved_category_settings WHERE category_id = $1"
        ))
        .bind(category_id)
        .fetch_optional(conn)
        .await
    }

    /// `AcceptedAnswerCache.settings_for`
    pub async fn load(
        conn: &mut PgConnection,
        category_id: Option<i32>,
    ) -> Result<Self, sqlx::Error> {
        match category_id {
            Some(id) => Ok(Self::find(conn, id).await?.unwrap_or_default()),
            None => Ok(Self::default()),
        }
    }

    /// `Support.read_category_settings`
    pub fn type_settings(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert(AUTO_CLOSE_HOURS_KEY.into(), json!(self.auto_close_hours));
        out.insert(NOTIFY_KEY.into(), json!(self.notify_on_staff_accept_solved));
        out.insert(EMPTY_BOX_KEY.into(), json!(self.empty_box_on_unsolved));
        out.insert(SHARED_ISSUES_KEY.into(), json!(self.shared_issues_enabled));
        out
    }
}

/// The settings of many categories, read once.
#[derive(Debug, Default)]
pub struct SettingsByCategory(HashMap<i32, CategorySettings>);

impl SettingsByCategory {
    /// Those of the topics' categories.
    pub async fn for_topics(
        conn: &mut PgConnection,
        topic_ids: &[i32],
    ) -> Result<Self, sqlx::Error> {
        #[derive(sqlx::FromRow)]
        struct Row {
            category_id: i32,
            #[sqlx(flatten)]
            settings: CategorySettings,
        }
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT category_id, {COLUMNS} FROM discourse_solved_category_settings \
             WHERE category_id IN (SELECT category_id FROM topics WHERE id = ANY($1))"
        ))
        .bind(topic_ids)
        .fetch_all(conn)
        .await?;
        Ok(SettingsByCategory(
            rows.into_iter()
                .map(|r| (r.category_id, r.settings))
                .collect(),
        ))
    }

    pub fn get(&self, category_id: Option<i32>) -> CategorySettings {
        category_id
            .and_then(|id| self.0.get(&id))
            .cloned()
            .unwrap_or_default()
    }
}

/// The categories among `category_ids` taking accepted answers.
pub async fn enabled_among(
    conn: &mut PgConnection,
    category_ids: &[i32],
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT category_id FROM discourse_solved_category_settings \
         WHERE category_id = ANY($1) AND enable_accepted_answers",
    )
    .bind(category_ids)
    .fetch_all(conn)
    .await
}

/// `CategorySetting.where(enable_accepted_answers: true).exists?`
pub async fn any_enabled(conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM discourse_solved_category_settings \
         WHERE enable_accepted_answers)",
    )
    .fetch_one(conn)
    .await
}

/// What solved adds to BasicCategorySerializer while it is on: the key,
/// and the custom field themes read before (BasicCategorySerializerExtension).
pub fn category_keys(enabled: bool, out: &mut Map<String, Value>) {
    if enabled {
        out.insert(
            "custom_fields".into(),
            json!({ ENABLE_ACCEPTED_ANSWERS: "true" }),
        );
    }
    out.insert(ENABLE_ACCEPTED_ANSWERS.into(), json!(enabled));
}

/// The custom field in a web hook's category, whose serializer has
/// BasicCategorySerializerExtension too.
pub fn web_hook_keys(category: &mut Map<String, Value>) {
    if category.get(ENABLE_ACCEPTED_ANSWERS) == Some(&json!(true))
        && let Some(Value::Object(fields)) = category.get_mut("custom_fields")
    {
        fields.insert(ENABLE_ACCEPTED_ANSWERS.into(), json!("true"));
    }
}

/// `value.to_i.clamp(0, MAX_AUTO_CLOSE_HOURS)`
fn cast_hours(value: &Value) -> Result<i32, AppError> {
    let hours = match value {
        Value::Null => 0,
        Value::String(s) => crate::ruby::to_i(s),
        Value::Number(n) => n
            .as_i64()
            .unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Value::Bool(_) | Value::Array(_) | Value::Object(_) => {
            return Err(Unsupported("auto close hours without a to_i (a 500 in Rails)").into());
        }
    };
    Ok(hours.clamp(0, MAX_AUTO_CLOSE_HOURS) as i32)
}

/// `Support.configure_category`: accepted answers on, and each field of
/// the schema (`fields`: its key and default) at its given value, else as
/// stored for a category already of the type, else the default. A field
/// the schema leaves out keeps what is stored.
pub async fn configure(
    conn: &mut PgConnection,
    category_id: i32,
    fields: &[(&'static str, Value)],
    values: &Map<String, Value>,
) -> Result<(), AppError> {
    let stored = CategorySettings::find(&mut *conn, category_id).await?;
    let configured = stored.as_ref().is_some_and(|s| s.enable_accepted_answers);
    let mut new = stored.clone().unwrap_or_default();
    new.enable_accepted_answers = true;
    for (key, default) in fields {
        let value = match values.get(*key) {
            Some(value) => value,
            None if configured => continue,
            None => default,
        };
        match *key {
            AUTO_CLOSE_HOURS_KEY => new.auto_close_hours = cast_hours(value)?,
            NOTIFY_KEY => new.notify_on_staff_accept_solved = cast_bool(value),
            EMPTY_BOX_KEY => new.empty_box_on_unsolved = cast_bool(value),
            SHARED_ISSUES_KEY => new.shared_issues_enabled = cast_bool(value),
            _ => {}
        }
    }
    // has_changes_to_save?
    if stored.as_ref() == Some(&new) {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO discourse_solved_category_settings \
           (category_id, enable_accepted_answers, notify_on_staff_accept_solved, \
            empty_box_on_unsolved, shared_issues_enabled, auto_close_hours, created_at, updated_at) \
         VALUES ($1, $2, $3, $4, $5, $6, now(), now()) \
         ON CONFLICT (category_id) DO UPDATE SET \
           enable_accepted_answers = EXCLUDED.enable_accepted_answers, \
           notify_on_staff_accept_solved = EXCLUDED.notify_on_staff_accept_solved, \
           empty_box_on_unsolved = EXCLUDED.empty_box_on_unsolved, \
           shared_issues_enabled = EXCLUDED.shared_issues_enabled, \
           auto_close_hours = EXCLUDED.auto_close_hours, updated_at = EXCLUDED.updated_at",
    )
    .bind(category_id)
    .bind(new.enable_accepted_answers)
    .bind(new.notify_on_staff_accept_solved)
    .bind(new.empty_box_on_unsolved)
    .bind(new.shared_issues_enabled)
    .bind(new.auto_close_hours)
    .execute(conn)
    .await?;
    Ok(())
}

/// `Support.unconfigure_category`: the category's other options stay.
pub async fn unconfigure(conn: &mut PgConnection, category_id: i32) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE discourse_solved_category_settings \
         SET enable_accepted_answers = false, updated_at = now() \
         WHERE category_id = $1 AND enable_accepted_answers",
    )
    .bind(category_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// `discard_legacy_solved_custom_fields`: a save drops the old custom
/// fields from what it was given, unless the category has rows of them.
pub async fn discard_legacy_custom_fields(
    conn: &mut PgConnection,
    category_id: i32,
    fields: &mut Map<String, Value>,
) -> Result<(), sqlx::Error> {
    if !LEGACY_CUSTOM_FIELDS.iter().any(|k| fields.contains_key(*k)) {
        return Ok(());
    }
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM category_custom_fields WHERE category_id = $1 AND name = ANY($2)",
    )
    .bind(category_id)
    .bind(&LEGACY_CUSTOM_FIELDS[..])
    .fetch_all(conn)
    .await?;
    fields.retain(|k, _| !LEGACY_CUSTOM_FIELDS.contains(&k.as_str()) || stored.contains(k));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_are_clamped() {
        assert_eq!(cast_hours(&json!("24")).unwrap(), 24);
        assert_eq!(cast_hours(&json!(6.9)).unwrap(), 6);
        assert_eq!(cast_hours(&json!(-3)).unwrap(), 0);
        assert_eq!(cast_hours(&json!("999999999")).unwrap(), 175_316);
        assert_eq!(cast_hours(&Value::Null).unwrap(), 0);
        assert!(cast_hours(&json!([1])).is_err());
    }
}
