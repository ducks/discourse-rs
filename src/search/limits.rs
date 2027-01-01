//! `Search::MAX_SEARCH_TERM_LENGTH` and `MAX_SEARCH_TERM_WORDS` over the
//! terms handed to TO_TSQUERY: a term over either is refused before any
//! query ranks posts by it.

use sqlx::PgConnection;

use super::{ts_query_sql, ts_query_value};
use crate::invalid_parameters::InvalidParameters;

const MAX_SEARCH_TERM_LENGTH: usize = 500;
const MAX_SEARCH_TERM_WORDS: usize = 50;

/// `max_ascii_tsquery_operands`: no more operands than this, when it can
/// be told without asking Postgres.
fn max_ascii_operands(term: &str) -> Option<usize> {
    if !term.is_ascii() {
        return None;
    }
    let words = term
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .count();
    Some(words + term.matches('-').count())
}

/// `ts_query_operand_count` of a TO_TSQUERY value.
async fn operand_count(
    conn: &mut PgConnection,
    config: &str,
    value: &str,
) -> Result<usize, sqlx::Error> {
    let nodes: i32 = sqlx::query_scalar(&format!("SELECT NUMNODE({})", ts_query_sql(config, 1)))
        .bind(value)
        .fetch_one(conn)
        .await?;
    Ok(usize::try_from(nodes + 1).unwrap_or_default() / 2)
}

/// `ensure_bounded_tsquery!`
pub(crate) fn check_length(term: &str) -> Result<(), InvalidParameters> {
    if term.chars().count() > MAX_SEARCH_TERM_LENGTH {
        return Err(InvalidParameters::TermTooLong);
    }
    Ok(())
}

/// `validate_tsquery_operands!`, after the length: `term` already
/// unaccented where the site does that.
pub(crate) async fn check(
    conn: &mut PgConnection,
    config: &str,
    term: &str,
) -> Result<(), sqlx::Error> {
    check_length(term)?;
    check_operands(conn, config, term).await
}

pub(crate) async fn check_operands(
    conn: &mut PgConnection,
    config: &str,
    term: &str,
) -> Result<(), sqlx::Error> {
    if max_ascii_operands(term).is_some_and(|n| n <= MAX_SEARCH_TERM_WORDS) {
        return Ok(());
    }
    if operand_count(conn, config, &ts_query_value(term, "", true)).await? > MAX_SEARCH_TERM_WORDS {
        return Err(InvalidParameters::TermTooLong.into());
    }
    Ok(())
}

/// `bound_tsquery_term`
pub(crate) fn bound(term: &str) -> String {
    term.replace('?', " ")
        .chars()
        .take(MAX_SEARCH_TERM_LENGTH)
        .collect()
}

/// `append_bounded_tsquery_term`: the TO_TSQUERY value for `base` (weight
/// A) and as many of `extra`'s words (weight B) as the limit leaves room
/// for. Both are unaccented already.
pub(crate) async fn append(
    conn: &mut PgConnection,
    config: &str,
    base: &str,
    extra: &str,
) -> Result<String, sqlx::Error> {
    let weighted = ts_query_value(base, "A", true);
    let extra = bound(extra);
    if extra.trim().is_empty() {
        return Ok(weighted);
    }
    let with = |words: &str| format!("{weighted} & {}", ts_query_value(words, "B", true));

    if let (Some(used), Some(wanted)) = (max_ascii_operands(base), max_ascii_operands(&extra)) {
        let budget = MAX_SEARCH_TERM_WORDS.saturating_sub(used);
        if budget >= wanted {
            return Ok(with(&extra));
        }
        let mut used = 0;
        let kept: Vec<&str> = extra
            .split_whitespace()
            .take_while(|word| {
                used += max_ascii_operands(word).unwrap_or_default();
                used <= budget
            })
            .collect();
        if budget > 0 && !kept.is_empty() {
            return Ok(with(&kept.join(" ")));
        }
    }

    let all = with(&extra);
    let count = operand_count(&mut *conn, config, &all).await?;
    if count <= MAX_SEARCH_TERM_WORDS {
        return Ok(all);
    }
    let words: Vec<&str> = extra.split_whitespace().collect();
    let Some(keep) = words
        .len()
        .checked_sub(count - MAX_SEARCH_TERM_WORDS)
        .filter(|n| *n > 0)
    else {
        return Ok(weighted);
    };
    let trimmed = with(&words[..keep].join(" "));
    Ok(
        if operand_count(conn, config, &trimmed).await? <= MAX_SEARCH_TERM_WORDS {
            trimmed
        } else {
            weighted
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operands_of_ascii_terms() {
        assert_eq!(max_ascii_operands(""), Some(0));
        assert_eq!(max_ascii_operands("word1-part1 it's"), Some(5));
        assert_eq!(max_ascii_operands("caf\u{e9}"), None);
    }

    #[test]
    fn length_counts_characters() {
        assert!(check_length(&"\u{e9}".repeat(500)).is_ok());
        assert!(check_length(&"a".repeat(501)).is_err());
    }
}
