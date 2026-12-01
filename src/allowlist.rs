use crate::error::ServerError;
use crate::state::AppState;
use axum::extract::{Path, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use std::sync::Arc;

pub async fn require_allowlisted_table(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    req: Request,
    next: Next,
) -> Result<Response, ServerError> {
    if !state.allowlist.contains(&table) {
        return Err(ServerError::access_restricted());
    }
    Ok(next.run(req).await)
}
