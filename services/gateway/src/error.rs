//! Errors and how they look to clients.
//!
//! Shapes follow the Python server so the current CLI reads them unchanged:
//! `{"detail": ...}` for request problems and `{"error": ...}` for server
//! errors. Internal details are logged and never sent.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::json;
use tonic::Code;

/// One validation problem, in the shape FastAPI uses.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct FieldError {
    pub loc: Vec<String>,
    pub msg: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

impl FieldError {
    pub fn new(loc: &[&str], msg: impl Into<String>) -> Self {
        let mut full = vec!["body".to_string()];
        full.extend(loc.iter().map(|s| (*s).to_string()));
        Self {
            loc: full,
            msg: msg.into(),
            kind: "value_error",
        }
    }
}

#[derive(Debug)]
pub enum ApiError {
    Validation(Vec<FieldError>),
    Unauthorized,
    Forbidden,
    NotFound(&'static str),
    Conflict(&'static str),
    /// The record is not in a state that allows the request (Phase 4: for
    /// example approving an incident that is not awaiting approval). The
    /// message comes from the service that refused, never from user input.
    Precondition(String),
    PayloadTooLarge,
    BadRequest(&'static str),
    TooManyRequests {
        retry_after_secs: u64,
    },
    Unavailable(&'static str),
    /// The SQL guard refused a question's SQL. The reason is a stable code;
    /// the SQL itself is audited, never returned.
    Refused {
        reason: String,
        message: String,
    },
    Timeout,
    Internal,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            ApiError::Validation(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "detail": errors }),
            ),
            ApiError::Unauthorized => (
                StatusCode::UNAUTHORIZED,
                json!({ "detail": "Invalid API key" }),
            ),
            ApiError::Forbidden => (
                StatusCode::FORBIDDEN,
                json!({ "detail": "This key does not have the scope for this action" }),
            ),
            ApiError::NotFound(what) => (StatusCode::NOT_FOUND, json!({ "detail": what })),
            ApiError::Conflict(what) => (StatusCode::CONFLICT, json!({ "detail": what })),
            ApiError::Precondition(what) => (StatusCode::CONFLICT, json!({ "detail": what })),
            ApiError::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": "Request body too large" }),
            ),
            ApiError::BadRequest(what) => (StatusCode::BAD_REQUEST, json!({ "error": what })),
            ApiError::TooManyRequests { retry_after_secs } => {
                let mut response = (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({ "error": "Too many requests" })),
                )
                    .into_response();
                if let Ok(v) = retry_after_secs.max(1).to_string().parse() {
                    response.headers_mut().insert(http::header::RETRY_AFTER, v);
                }
                return response;
            }
            ApiError::Unavailable(what) => {
                (StatusCode::SERVICE_UNAVAILABLE, json!({ "detail": what }))
            }
            ApiError::Refused { reason, message } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "detail": format!("The question could not be answered safely: {message}"), "reason": reason }),
            ),
            ApiError::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                json!({ "detail": "The request took too long" }),
            ),
            ApiError::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "Internal server error" }),
            ),
        };
        (status, Json(body)).into_response()
    }
}

impl From<tonic::Status> for ApiError {
    fn from(status: tonic::Status) -> Self {
        match status.code() {
            Code::InvalidArgument => {
                ApiError::Validation(vec![FieldError::new(&[], status.message())])
            }
            Code::Unavailable => ApiError::Unavailable("Data is not available"),
            Code::NotFound => ApiError::NotFound("Not found"),
            Code::AlreadyExists => ApiError::Conflict("A record with that name already exists"),
            Code::PermissionDenied => ApiError::Forbidden,
            Code::FailedPrecondition => {
                ApiError::Precondition(status.message().chars().take(300).collect())
            }
            Code::ResourceExhausted => ApiError::TooManyRequests {
                retry_after_secs: 60,
            },
            Code::DeadlineExceeded => ApiError::Timeout,
            code => {
                tracing::error!(?code, message = status.message(), "internal call failed");
                ApiError::Internal
            }
        }
    }
}

/// The body for a panic caught by the panic layer.
pub fn panic_response() -> Response {
    ApiError::Internal.into_response()
}
