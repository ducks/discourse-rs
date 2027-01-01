//! `Discourse::InvalidParameters` raised below the handlers: it travels as
//! an error to `AppError`, and `readonly::gate` answers it as
//! ApplicationController's `rescue_from` does.

use axum::response::Response;

use crate::AppState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidParameters {
    /// The name of the parameter refused.
    Named(&'static str),
    /// `I18n.t("search.term_too_long")`
    TermTooLong,
}

impl InvalidParameters {
    pub fn response(self, state: &AppState) -> Response {
        let message = match self {
            InvalidParameters::Named(name) => name,
            InvalidParameters::TermTooLong => state
                .i18n
                .t("search.term_too_long")
                .unwrap_or("Your search query is too long. Please shorten it and try again."),
        };
        crate::routes::search::invalid_parameters(state, message)
    }
}

impl std::fmt::Display for InvalidParameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvalidParameters::Named(name) => write!(f, "invalid parameters: {name}"),
            InvalidParameters::TermTooLong => write!(f, "invalid parameters: search term too long"),
        }
    }
}

impl std::error::Error for InvalidParameters {}

/// The queries' own error type carries it through the callers that only
/// know of database errors.
impl From<InvalidParameters> for sqlx::Error {
    fn from(e: InvalidParameters) -> Self {
        sqlx::Error::AnyDriverError(Box::new(e))
    }
}
