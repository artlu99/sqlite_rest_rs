use crate::error::ServerError;
use crate::state::AppState;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct Claims {
    // Present for documentation; validation of `exp` is the library's job.
    #[allow(dead_code)]
    exp: Option<i64>,
}

/// Contract parity with the Go implementation: a `golang-jwt/v5` parser built
/// with `WithValidMethods` only. No claim is required — static tokens carrying
/// only `sub` are accepted — `exp`/`nbf` are validated when present with zero
/// leeway, and `aud`/`iss`/`sub`/`iat` are never compared against expected
/// values. `--require-exp` is the opt-in divergence: it makes `exp` required.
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
    // The cache refuses an empty file when it reads it; this covers a file
    // truncated between that stat and the read that follows.
    if secret.is_empty() {
        tracing::error!("auth token file is empty; refusing requests");
        return Err(ServerError::internal("auth token file is empty"));
    }

    let mut validation = Validation::new(Algorithm::HS256);
    validation.algorithms = vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512];
    // Mirror jwt/v5's zero-value validator: `exp` and `nbf` are optional but
    // checked when present, leeway is zero (an expired token is rejected
    // immediately), and no audience/issuer/subject is expected.
    validation.required_spec_claims.clear();
    // `--require-exp` opts out of the static-token workflow: a token that
    // carries no `exp` is then refused instead of living forever.
    if state.require_exp {
        validation.required_spec_claims.insert("exp".to_string());
    }
    validation.validate_exp = true;
    validation.validate_nbf = true;
    validation.leeway = 0;
    // jsonwebtoken's default rejects every token carrying an `aud` claim
    // (IdP-issued tokens do); Go never compares the audience.
    validation.validate_aud = false;

    decode::<Claims>(token, &DecodingKey::from_secret(&secret), &validation)
        .map_err(|err| ServerError::unauthorized(jwt_error_hint(&err)))?;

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
