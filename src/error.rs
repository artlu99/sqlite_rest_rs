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

    /// The request outran the server's time budget for it.
    pub fn request_timeout() -> Self {
        Self::new(StatusCode::REQUEST_TIMEOUT, "Request Timeout")
    }
}

/// What every `5xx` response says, whatever went wrong.
const INTERNAL_ERROR_MESSAGE: &str = "Internal Server Error";

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let status = self.status;
        let mut headers = axum::http::HeaderMap::new();
        crate::routes::security_headers(&mut headers);
        // A server fault is not the client's to act on, and its text names
        // files, drivers and I/O errors: log it, and answer generically.
        let body = if status.is_server_error() {
            tracing::error!(
                status = status.as_u16(),
                message = %self.message,
                hint = ?self.hint,
                "request failed"
            );
            Self::new(status, INTERNAL_ERROR_MESSAGE)
        } else {
            self
        };
        (status, headers, Json(body)).into_response()
    }
}

pub type AppResult<T> = Result<T, ServerError>;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;
    use http_body_util::BodyExt;

    async fn rendered(err: ServerError) -> (StatusCode, HeaderMap, String) {
        let resp = err.into_response();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn server_errors_answer_a_fixed_body_whatever_their_text() {
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::NOT_IMPLEMENTED,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let err = ServerError::new(
                status,
                "/etc/sqlite_rest_rs/test.token: No such file or directory (os error 2)",
            )
            .with_hint("sqlite3_prepare_v2: driver internals");
            let (got, headers, body) = rendered(err).await;
            assert_eq!(got, status);
            assert_eq!(body, r#"{"message":"Internal Server Error"}"#);
            assert_eq!(headers.get("content-type").unwrap(), "application/json");
            assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        }
    }

    #[tokio::test]
    async fn client_errors_keep_their_message_and_hint() {
        let (status, _, body) = rendered(ServerError::bad_request("no such column: x")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"message":"Bad Request","hint":"no such column: x"}"#
        );

        let (status, _, body) = rendered(ServerError::request_timeout()).await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body, r#"{"message":"Request Timeout"}"#);
    }
}
