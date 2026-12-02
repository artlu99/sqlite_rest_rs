use crate::error::ServerError;
use crate::state::AppState;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Deserialize)]
struct Claims {
    exp: Option<i64>,
}

/// Tolerance when checking `exp`/`nbf`, for clock skew between issuer and server.
pub const JWT_LEEWAY_SECONDS: u64 = 60;

/// Maximum lifetime of an accepted token: one year. Tokens without an `exp`
/// claim are rejected; tokens expiring further out than this are also rejected,
/// so a stolen token cannot grant indefinite access.
pub const MAX_TOKEN_LIFETIME_SECONDS: i64 = 365 * 24 * 60 * 60;

pub async fn require_jwt(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: Request,
    next: Next,
) -> Result<Response, ServerError> {
    if state.auth_disabled {
        return Ok(next.run(req).await);
    }

    let header = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ServerError::unauthorized("missing auth header"))?;

    let mut parts = header.splitn(2, ' ');
    let scheme = parts
        .next()
        .ok_or_else(|| ServerError::unauthorized("invalid auth header"))?;
    let token = parts
        .next()
        .ok_or_else(|| ServerError::unauthorized("invalid auth header"))?;

    if !scheme.eq_ignore_ascii_case("Bearer") {
        return Err(ServerError::unauthorized("invalid auth header"));
    }

    let secret = state.token_cache.read()?;
    // An empty secret is an empty HMAC key: anyone could mint tokens. Startup
    // refuses an empty token file; this covers a file truncated while running.
    if secret.is_empty() {
        tracing::error!("auth token file is empty; refusing requests");
        return Err(ServerError::internal("auth token file is empty"));
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.algorithms = vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512];
    // No claim is mandatory: long-lived static API tokens often carry only `sub`.
    validation.required_spec_claims.clear();
    // A token that does carry `exp`/`nbf` is held to it, with a little slack
    // for clock skew between issuer and server.
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.leeway = JWT_LEEWAY_SECONDS;
    // No audience is configured, so none is required: jsonwebtoken otherwise
    // rejects every token that carries an `aud` claim (IdP-issued tokens do).
    validation.validate_aud = false;

    let token_data = decode::<Claims>(token, &DecodingKey::from_secret(&secret), &validation)
        .map_err(|err| ServerError::unauthorized(jwt_error_hint(&err)))?;

    // A token without `exp` never expires — reject it. A token expiring more
    // than a year out is also refused, so a stolen token has a bounded life.
    let Some(exp) = token_data.claims.exp else {
        return Err(ServerError::unauthorized("token is missing exp claim"));
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    if exp > now.saturating_add(MAX_TOKEN_LIFETIME_SECONDS) {
        return Err(ServerError::unauthorized(
            "token expiry exceeds the one-year maximum",
        ));
    }

    Ok(next.run(req).await)
}

/// Short, stable hint for a rejected token. The library's own error text
/// exposes parser internals (serde messages, the full list of algorithms it
/// knows about), which is noise for clients and wrong for what we accept.
fn jwt_error_hint(err: &jsonwebtoken::errors::Error) -> String {
    use jsonwebtoken::errors::ErrorKind;
    match err.kind() {
        ErrorKind::InvalidSignature => "token signature is invalid".into(),
        ErrorKind::ExpiredSignature => "token has expired".into(),
        ErrorKind::ImmatureSignature => "token is not valid yet".into(),
        ErrorKind::InvalidAlgorithm => "token signing algorithm is not allowed".into(),
        ErrorKind::InvalidAudience => "token audience is not accepted".into(),
        ErrorKind::MissingRequiredClaim(claim) => {
            format!("token is missing required claim {claim}")
        }
        _ => "token is malformed".into(),
    }
}
