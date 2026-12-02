use crate::error::ServerError;
use crate::state::AppState;
use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
struct Claims {}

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

    let mut validation = Validation::new(Algorithm::HS256);
    validation.algorithms = vec![Algorithm::HS256, Algorithm::HS384, Algorithm::HS512];
    // Static API tokens from the Go README often omit exp/nbf claims.
    validation.required_spec_claims.clear();
    validation.validate_exp = false;

    decode::<Claims>(token, &DecodingKey::from_secret(&secret), &validation)
        .map_err(|err| ServerError::unauthorized(err.to_string()))?;

    Ok(next.run(req).await)
}
