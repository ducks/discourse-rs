//! `Post#rendering_user_id`: the user whose permissions bound cooking a
//! post's raw, kept in the `rendering_user_id` post custom field (an
//! integer field). PostRevisor sets it on a raw change; ProcessPost gets
//! it in its arguments; cooking and oneboxing prefer it to the last
//! editor (`markdown_options`, CookedProcessorMixin).

use sqlx::PgConnection;

use crate::AppError;
use crate::avatar::SYSTEM_USER_ID;

const FIELD: &str = "rendering_user_id";

/// `post.rendering_user_id`: the field's value as an integer (`to_i`,
/// so a value that is not a number reads as 0), none without a row.
pub async fn get(conn: &mut PgConnection, post_id: i32) -> Result<Option<i32>, AppError> {
    let value: Option<Option<String>> = sqlx::query_scalar(
        "SELECT value FROM post_custom_fields WHERE post_id = $1 AND name = $2 \
         ORDER BY id LIMIT 1",
    )
    .bind(post_id)
    .bind(FIELD)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(value.map(|v| ruby_to_i(v.as_deref().unwrap_or(""))))
}

/// PostRevisor#update_post's choice on a raw change (no caller passes
/// `rendering_user_id:` in its options): the editor, or for the system
/// user the post's rendering user, else its last editor, else its author.
pub fn for_revision(
    editor_id: i32,
    current: Option<i32>,
    last_editor_id: Option<i32>,
    user_id: Option<i32>,
) -> Option<i32> {
    if editor_id == SYSTEM_USER_ID {
        current.or(last_editor_id).or(user_id)
    } else {
        Some(editor_id)
    }
}

/// The field's stored value as read (String#to_i): leading whitespace, an optional sign, then digits.
pub fn ruby_to_i(s: &str) -> i32 {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let n = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i64, |acc, b| {
            (acc * 10 + i64::from(b - b'0')).min(i64::from(i32::MAX))
        });
    let n = n as i32;
    if neg { -n } else { n }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_picks_the_editor_unless_system() {
        assert_eq!(for_revision(5, Some(3), Some(4), Some(2)), Some(5));
        assert_eq!(
            for_revision(SYSTEM_USER_ID, Some(3), Some(4), Some(2)),
            Some(3)
        );
        assert_eq!(
            for_revision(SYSTEM_USER_ID, None, Some(4), Some(2)),
            Some(4)
        );
        assert_eq!(for_revision(SYSTEM_USER_ID, None, None, Some(2)), Some(2));
    }

    #[test]
    fn to_i() {
        assert_eq!(ruby_to_i("3"), 3);
        assert_eq!(ruby_to_i(" -12x"), -12);
        assert_eq!(ruby_to_i("abc"), 0);
    }
}
