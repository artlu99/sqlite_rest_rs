use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct ServerError {
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(skip)]
    pub status: StatusCode,
}

impl std::fmt::Display for ServerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(hint) = &self.hint {
            write!(f, "{} - {}", self.message, hint)
        } else {
            write!(f, "{}", self.message)
        }
    }
}

impl std::error::Error for ServerError {}

impl ServerError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            hint: None,
            status,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn bad_request(hint: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "Bad Request").with_hint(hint)
    }

    pub fn unauthorized(hint: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Unauthorized").with_hint(hint)
    }

    pub fn access_restricted() -> Self {
        Self::new(StatusCode::FORBIDDEN, "Access Restricted")
    }

    pub fn unsupported_media_type() -> Self {
        Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Unsupported Media Type")
    }

    pub fn payload_too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "Payload Too Large")
    }

    pub fn unsupported_operator(op: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "Unsupported Operator")
            .with_hint(format!("operator \"{}\" is unsupported", op.into()))
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let status = self.status;
        // Go's responseHeader() sets `Server` on error responses too.
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::SERVER, crate::routes::server_header());
        (status, headers, Json(self)).into_response()
    }
}

pub type AppResult<T> = Result<T, ServerError>;
