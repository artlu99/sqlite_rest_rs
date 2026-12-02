use crate::db::Db;
use crate::error::{AppResult, ServerError};
use crate::query::CompiledQuery;
use crate::token_cache::TokenFileCache;
use serde_json::{Map, Value as JsonValue};
use std::collections::HashSet;
use std::sync::Arc;

pub struct AppState {
    pub db: Db,
    pub allowlist: HashSet<String>,
    pub token_cache: TokenFileCache,
    /// Local-testing opt-in: skips JWT verification entirely.
    pub auth_disabled: bool,
}

impl AppState {
    pub async fn db_execute(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<usize> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.db.execute(&compiled))
            .await
            .map_err(|err| ServerError::internal(format!("db task join: {err}")))?
    }

    pub async fn db_query_maps(
        self: &Arc<Self>,
        compiled: CompiledQuery,
    ) -> AppResult<Vec<Map<String, JsonValue>>> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.db.query_maps(&compiled))
            .await
            .map_err(|err| ServerError::internal(format!("db task join: {err}")))?
    }

    pub async fn db_query_count(self: &Arc<Self>, compiled: CompiledQuery) -> AppResult<i64> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || this.db.query_count(&compiled))
            .await
            .map_err(|err| ServerError::internal(format!("db task join: {err}")))?
    }
}
