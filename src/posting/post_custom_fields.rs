//! `HasCustomFields#save_custom_fields` for a post: the post's fields as
//! loaded (`refresh_custom_fields_from_db`, by id), the caller's changes
//! applied, and, when that makes them differ from what was loaded (or the
//! save is forced), every key walked as Rails walks it. A key's rows stay
//! when one already holds its value as serialized again, so a stored value
//! that does not survive the round trip (a `:json` field that is not JSON
//! reads as `{}`) is replaced even when the change was to another key.

use serde_json::Value;
use sqlx::PgConnection;

use crate::AppError;

/// The types registered for post custom fields (Post's own and the
/// bundled plugins', which register them enabled or not); others are
/// strings.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Json,
    Integer,
    Boolean,
    String,
}

fn kind(name: &str) -> Kind {
    match name {
        "missing uploads"
        | "notice"
        | "discourse_automation_ids_json"
        | "group-timezones"
        | "local_dates"
        | "vote_history" => Kind::Json,
        "rendering_user_id" | "vote_count" => Kind::Integer,
        "missing uploads ignored" | "has_polls" => Kind::Boolean,
        _ => Kind::String,
    }
}

/// A field's value as `FieldDescriptor#deserialize` reads it.
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    Bool(bool),
    Int(i64),
    Json(Value),
    Str(String),
    /// More than one row of a name (`append_field`).
    Many(Vec<Field>),
}

/// A change to one key.
#[derive(Clone)]
pub enum Change {
    Set(Field),
    Delete,
}

fn deserialize(kind: Kind, value: Option<&str>) -> Field {
    let value = value.unwrap_or("");
    match kind {
        Kind::Boolean => Field::Bool(crate::user_fields::CUSTOM_FIELD_TRUE.contains(&value)),
        Kind::Integer => Field::Int(i64::from(super::rendering_user::ruby_to_i(value))),
        // parse_json_value: what is not JSON is ignored as `{}`.
        Kind::Json => Field::Json(
            serde_json::from_str(value).unwrap_or_else(|_| Value::Object(Default::default())),
        ),
        Kind::String => Field::Str(value.to_string()),
    }
}

fn as_json(field: &Field) -> Value {
    match field {
        Field::Bool(b) => Value::Bool(*b),
        Field::Int(i) => Value::from(*i),
        Field::Json(v) => v.clone(),
        Field::Str(s) => Value::String(s.clone()),
        Field::Many(items) => Value::Array(items.iter().map(as_json).collect()),
    }
}

/// `FieldDescriptor#serialize`.
fn serialize(kind: Kind, field: &Field) -> String {
    match (kind, field) {
        (Kind::Json, f) => crate::plugins::local_dates::active_support_json(&as_json(f)),
        (Kind::Integer, Field::Int(i)) => i.to_string(),
        (Kind::Integer, Field::Bool(_)) => "0".into(),
        (Kind::Integer, Field::Str(s)) => super::rendering_user::ruby_to_i(s).to_string(),
        (Kind::Boolean, Field::Bool(b)) | (Kind::String, Field::Bool(b)) => {
            if *b { "t" } else { "f" }.into()
        }
        (Kind::Boolean, Field::Str(s)) => {
            if crate::user_fields::CUSTOM_FIELD_TRUE.contains(&s.as_str()) {
                "t"
            } else {
                "f"
            }
            .into()
        }
        (Kind::Boolean, _) => "t".into(),
        (_, Field::Str(s)) => s.clone(),
        (_, Field::Int(i)) => i.to_string(),
        (_, f) => as_json(f).to_string(),
    }
}

/// `post.custom_fields[name] = ...` for each change, then
/// `save_custom_fields(force)`. Returns whether it wrote.
pub async fn save(
    conn: &mut PgConnection,
    post_id: i32,
    changes: &[(&str, Change)],
    force: bool,
) -> Result<bool, AppError> {
    let rows: Vec<(i32, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, value FROM post_custom_fields WHERE post_id = $1 ORDER BY id",
    )
    .bind(post_id)
    .fetch_all(&mut *conn)
    .await?;
    // refresh_custom_fields_from_db: keys in the order their first rows came.
    let mut loaded: Vec<(String, Field)> = Vec::new();
    for (_, name, value) in &rows {
        let field = deserialize(kind(name), value.as_deref());
        match loaded.iter_mut().find(|(k, _)| k == name) {
            Some((_, Field::Many(items))) => items.push(field),
            Some((_, existing)) => {
                let first = existing.clone();
                *existing = Field::Many(vec![first, field]);
            }
            None => loaded.push((name.clone(), field)),
        }
    }
    let mut dirty = loaded.clone();
    for (name, change) in changes {
        let at = dirty.iter().position(|(k, _)| k == name);
        match (change, at) {
            (Change::Set(f), Some(i)) => dirty[i].1 = f.clone(),
            (Change::Set(f), None) => dirty.push((name.to_string(), f.clone())),
            (Change::Delete, Some(i)) => {
                dirty.remove(i);
            }
            (Change::Delete, None) => {}
        }
    }
    if !force && dirty == loaded {
        return Ok(false);
    }
    let mut keys: Vec<&str> = dirty.iter().map(|(k, _)| k.as_str()).collect();
    for (_, name, _) in &rows {
        if !keys.contains(&name.as_str()) {
            keys.push(name);
        }
    }
    for key in keys {
        let k = kind(key);
        let fields: Vec<(i32, Option<&str>)> = rows
            .iter()
            .filter(|(_, n, _)| n == key)
            .map(|(id, _, v)| (*id, v.as_deref()))
            .collect();
        let value = dirty.iter().find(|(n, _)| n == key).map(|(_, f)| f);
        match value {
            // An Array for a field that is not :json: a row per value, all
            // replaced unless they already are the values in order.
            Some(Field::Many(items)) if k != Kind::Json => {
                let values: Vec<String> = items.iter().map(|f| serialize(k, f)).collect();
                let current: Vec<&str> = fields.iter().map(|(_, v)| v.unwrap_or("")).collect();
                if values
                    .iter()
                    .map(String::as_str)
                    .ne(current.iter().copied())
                {
                    for (id, _) in &fields {
                        delete(conn, *id).await?;
                    }
                    for v in &values {
                        insert(conn, post_id, key, v).await?;
                    }
                }
            }
            None => {
                for (id, _) in &fields {
                    delete(conn, *id).await?;
                }
            }
            Some(f) => {
                let v = serialize(k, f);
                let kept = fields.iter().find(|(_, s)| *s == Some(v.as_str()));
                for (id, _) in &fields {
                    if Some(*id) != kept.map(|(i, _)| *i) {
                        delete(conn, *id).await?;
                    }
                }
                if kept.is_none() {
                    insert(conn, post_id, key, &v).await?;
                }
            }
        }
    }
    Ok(true)
}

async fn delete(conn: &mut PgConnection, id: i32) -> Result<(), AppError> {
    sqlx::query("DELETE FROM post_custom_fields WHERE id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn insert(
    conn: &mut PgConnection,
    post_id: i32,
    name: &str,
    value: &str,
) -> Result<(), AppError> {
    sqlx::query(
        "INSERT INTO post_custom_fields (post_id, name, value, created_at, updated_at) \
         VALUES ($1, $2, $3, clock_timestamp(), clock_timestamp())",
    )
    .bind(post_id)
    .bind(name)
    .bind(value)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_that_is_not_json_reads_as_an_empty_hash() {
        let f = deserialize(Kind::Json, Some("not json"));
        assert_eq!(serialize(Kind::Json, &f), "{}");
    }

    #[test]
    fn scalars_round_trip() {
        assert_eq!(
            serialize(Kind::Integer, &deserialize(Kind::Integer, Some("3"))),
            "3"
        );
        assert_eq!(
            serialize(Kind::Boolean, &deserialize(Kind::Boolean, Some("true"))),
            "t"
        );
        assert_eq!(
            serialize(
                Kind::Json,
                &deserialize(Kind::Json, Some(r#"[{"a":"<b>"}]"#))
            ),
            "[{\"a\":\"\\u003cb\\u003e\"}]"
        );
    }
}
