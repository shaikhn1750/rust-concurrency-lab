use serde::Serialize;

use crate::http::Response;

#[derive(Serialize)]
pub struct ErrorBody {
    pub error: &'static str,
}

/// Every error the API returns, rendered as `{"error":"<message>"}`.
#[derive(Debug)]
pub enum AppError {
    NotFound,
    InvalidPostId,
    PostNotFound,
    MissingBearerToken,
    InvalidToken,
    InvalidTokenPayload,
    MalformedJson,
    BodyRequired,
    BodyTooLong,
    /// Database or other unexpected failure: 500, message logged.
    Internal(String),
}

impl AppError {
    pub fn into_response(self) -> Response {
        let (status, message) = match self {
            AppError::NotFound => (404, "not found"),
            AppError::InvalidPostId => (400, "invalid post id"),
            AppError::PostNotFound => (404, "post not found"),
            AppError::MissingBearerToken => (401, "missing bearer token"),
            AppError::InvalidToken => (401, "invalid or expired token"),
            AppError::InvalidTokenPayload => (401, "invalid token payload"),
            AppError::MalformedJson => (400, "malformed JSON body"),
            AppError::BodyRequired => (400, "body is required"),
            AppError::BodyTooLong => (400, "body must be at most 500 characters"),
            AppError::Internal(err) => {
                eprintln!("[error] {err}");
                (500, "internal server error")
            }
        };
        Response::json(status, &ErrorBody { error: message })
    }
}

impl From<sqlx::Error> for AppError {
    fn from(err: sqlx::Error) -> Self {
        AppError::Internal(err.to_string())
    }
}

impl From<crate::pg::DbError> for AppError {
    fn from(err: crate::pg::DbError) -> Self {
        AppError::Internal(err.to_string())
    }
}
